use async_trait::async_trait;
use bks_core::{
    Author, Badge, Color, Message, MessageAnimation, MessageEffect, MessageElement, Platform,
    ReplyParent, plural,
};
use bks_platform::{ChannelMeta, ChatEvent, ChatSource, ChatStream, EventDetails, EventKind};
use std::sync::Mutex;

use crate::builder::build_privmsg_elements;
use crate::irc_manager::{self, Registration};

/// Login info for authenticated chat: the IRC nick + `oauth:<token>` pass.
#[derive(Clone)]
pub struct TwitchAuth {
    pub login: String,
    pub oauth_pass: String,
}

/// Twitch IRC connector. Anonymous by default (read-only); with [`TwitchAuth`]
/// the joined connection is logged in and can send.
///
/// This is now a thin handle over the app-wide shared IRC connection
/// ([`crate::irc_manager`]): every tab's `TwitchSource`
/// registers its channel onto **one shared read + one shared write socket** per
/// logged-in user, instead of opening its own socket. `join` registers the
/// channel and returns its event stream; `send`/`send_reply` enqueue onto the
/// shared write client; [`cancel`](Self::cancel) drops the registration (PARTs
/// the channel) — used when swapping connections on login/logout.
pub struct TwitchSource {
    auth: Option<TwitchAuth>,
    /// The live registration on the shared connection, set on `join`. Dropping it
    /// PARTs the channel; `cancel` clears it explicitly.
    registration: Mutex<Option<Registration>>,
}

impl Default for TwitchSource {
    fn default() -> Self {
        Self {
            auth: None,
            registration: Mutex::new(None),
        }
    }
}

impl TwitchSource {
    pub fn new() -> Self {
        Self::default()
    }

    /// An authenticated connector that can send messages as `auth.login`.
    pub fn authenticated(auth: TwitchAuth) -> Self {
        Self {
            auth: Some(auth),
            ..Default::default()
        }
    }

    /// Tears the connection down: drops this tab's registration on the shared
    /// connection, which PARTs the channel. Used when swapping connections on
    /// login/logout so no channel stays joined for a gone tab.
    pub fn cancel(&self) {
        *self.registration.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[async_trait]
impl ChatSource for TwitchSource {
    async fn join(&self, channel: &str) -> anyhow::Result<ChatStream> {
        let channel = normalize_channel(channel);
        let (tx, rx) = bks_platform::chat_channel();
        let reg = irc_manager::register(self.auth.clone(), channel, tx);
        *self.registration.lock().unwrap_or_else(|e| e.into_inner()) = Some(reg);
        Ok(rx)
    }

    async fn send(
        &self,
        _channel: &str,
        text: &str,
        reply_parent_id: Option<&str>,
    ) -> anyhow::Result<()> {
        self.enqueue(text, reply_parent_id.map(str::to_string))
    }
}

impl TwitchSource {
    /// Sends a reply that threads under `reply_parent_id`. The threaded PRIVMSG
    /// comes back on the read connection with its reply tags (Twitch delivers our
    /// own sent messages to the separate read session), so the "replying to" line
    /// renders from the real message — no local echo. `_reply_parent` is accepted
    /// for API symmetry with the Kick path but no longer needed here.
    pub async fn send_reply(
        &self,
        _channel: &str,
        text: &str,
        reply_parent_id: &str,
        _reply_parent: bks_core::ReplyParent,
    ) -> anyhow::Result<()> {
        self.enqueue(text, Some(reply_parent_id.to_string()))
    }

    /// Hands a message to the shared write client via this tab's registration.
    fn enqueue(&self, text: &str, reply_parent_id: Option<String>) -> anyhow::Result<()> {
        let guard = self.registration.lock().unwrap_or_else(|e| e.into_inner());
        let reg = guard
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("not connected"))?;
        if self.auth.is_none() {
            anyhow::bail!("not logged in (log in via Settings → Account)");
        }
        reg.send(text.to_string(), reply_parent_id);
        Ok(())
    }
}

/// Twitch channels are joined as `#name`, lowercased.
fn normalize_channel(channel: &str) -> String {
    format!("#{}", bks_core::channel_login(channel))
}

/// Builds a [`ChannelMeta`] from a channel name (`#name` or `name`) and its
/// numeric room id, shared by the manager's ROOMSTATE/PRIVMSG handlers.
pub(crate) fn build_channel_meta(channel: &str, id: &str) -> ChannelMeta {
    ChannelMeta {
        platform: Platform::Twitch,
        id: id.to_string(),
        name: bks_core::strip_channel(channel).to_string(),
    }
}

/// Converts a CLEARCHAT (a ban/timeout that clears a user's messages, or a whole
/// chat clear) into a [`ChatEvent::ClearChat`]. Shared by the live loop
/// (`historical = false`) and the history backfill (`true` — fades the backlog
/// silently, no notice for a timeout that predates this session).
pub(crate) fn clearchat_event(cc: &tmi::msg::ClearChat<'_>, historical: bool) -> ChatEvent {
    ChatEvent::ClearChat {
        platform: Platform::Twitch,
        user: cc.target().map(|u| u.to_string()),
        historical,
        timestamp: Some(cc.timestamp()),
    }
}

/// Converts a USERNOTICE (sub/resub/gift/raid/announcement) into a highlighted
/// [`ChatEvent::Event`]. Twitch ships a ready-made `system-msg` (the exact text
/// twitch.tv shows); it's public, so we surface it as the event's `text`. For
/// multi-month advance subs/resubs (`msg-param-multimonth-tenure=0` and
/// `msg-param-multimonth-duration > 1`), Twitch omits the upfront duration from
/// `system-msg`, so we format the notice from the IRC tags to include
/// "for X months in advance". On a sub/resub or watch streak the chatter can
/// attach a chat message — that becomes a full [`Message`] (author, badges,
/// timestamp, elements built through the same path as a PRIVMSG, so its native
/// emotes render inline) shown under the system text like a normal chat line.
/// `None` when there's no system-msg (nothing to show). Shared by the live loop
/// and history backfill.
///
/// `irc` supplies raw tags that `tmi` drops during typed parsing (such as
/// `msg-param-multimonth-duration`/`msg-param-multimonth-tenure`,
/// `msg-param-should-share-streak`, `msg-param-value`, and raw sender tags on
/// `Event::Unknown` notices like `viewermilestone`/`modiversary`).
pub(crate) fn usernotice_event(
    un: &tmi::msg::UserNotice<'_>,
    irc: &tmi::IrcMessageRef<'_>,
) -> Option<ChatEvent> {
    // Shared Chat relays wrap the originating event type inside `source-msg-id`
    // while setting `msg-id=sharedchatnotice`. Rewrite the tag in-place before
    // typed parsing so subs, gifts, raids, announcements, and attached messages
    // parse with their true event kind while keeping all source origin tags.
    if un.event_id() == "sharedchatnotice"
        && let Some(orig_msg_id) = irc.tag("source-msg-id").filter(|s| !s.is_empty())
        && let Some(patched_raw) = rewrite_shared_chat_msg_id(irc.raw(), orig_msg_id)
        && let Some(patched_irc) = tmi::IrcMessageRef::parse(&patched_raw)
        && let Ok(patched_un) =
            <tmi::msg::UserNotice<'_> as tmi::FromIrc>::from_irc(patched_irc.clone())
    {
        return usernotice_event_inner(&patched_un, &patched_irc);
    }
    usernotice_event_inner(un, irc)
}

fn rewrite_shared_chat_msg_id(raw: &str, orig_msg_id: &str) -> Option<String> {
    let tags = raw.strip_prefix('@')?;
    let (tag_str, rest) = tags.split_once(' ')?;
    let mut replaced = false;
    let updated: Vec<String> = tag_str
        .split(';')
        .map(|kv| {
            if kv == "msg-id=sharedchatnotice" {
                replaced = true;
                format!("msg-id={orig_msg_id}")
            } else {
                kv.to_string()
            }
        })
        .collect();
    replaced.then(|| format!("@{} {rest}", updated.join(";")))
}

fn usernotice_event_inner(
    un: &tmi::msg::UserNotice<'_>,
    irc: &tmi::IrcMessageRef<'_>,
) -> Option<ChatEvent> {
    let source = crate::shared_chat::source_from_tags(
        irc.tag("room-id").unwrap_or_default(),
        irc.tag("source-room-id"),
    );
    // An announcement (`/announce`) ships NO system-msg — the announcement IS
    // the chatter's message, decorated with `msg-param-color` — so it must be
    // handled before the system-msg bail below (which silently dropped them).
    if let tmi::msg::user_notice::Event::Announcement(a) = un.event() {
        return Some(ChatEvent::Event(Box::new(bks_platform::EventPayload {
            platform: Platform::Twitch,
            kind: EventKind::Announcement,
            text: "📢 Announcement".to_string(),
            timestamp: un.timestamp(),
            // No text = nothing to announce (shouldn't happen, but an empty
            // highlighted row would just be noise).
            message: Some(usernotice_message(un, irc, None, source.clone())?),
            details: EventDetails {
                actor: sender_display_name(un),
                compact: Some("made an announcement".to_string()),
                accent: announcement_accent(a.highlight_color()),
                source,
                ..Default::default()
            },
        })));
    }
    let milestone_sender = irc
        .tag("login")
        .zip(irc.tag("display-name"))
        .zip(irc.tag("user-id"))
        .map(|((login, name), id)| (login, name, id));
    let mut text = un.system_message()?.to_string();
    let mut details = usernotice_details(un, irc);
    details.source = source.clone();
    if let tmi::msg::user_notice::Event::SubOrResub(sub) = un.event() {
        if let Some(advance_months) = multimonth_advance(irc)
            && !text.to_ascii_lowercase().contains("in advance")
            && let Some(formatted) = format_multimonth_sub_text(un, sub, irc, advance_months)
        {
            text = formatted;
        }
    } else if matches!(un.event(), tmi::msg::user_notice::Event::Unknown) {
        // For USERNOTICE types tmi doesn't have a dedicated variant for (like
        // `modiversary`, treasure chests, or emote unlocks), tmi drops the
        // sender and Twitch's `system-msg` often omits the username. Pull it
        // from the raw IRC tags so the event is never shown nameless.
        if details.actor.is_none()
            && let Some((login, name, _)) = milestone_sender
        {
            let name = if name.is_empty() {
                login.to_string()
            } else {
                tmi::maybe_unescape(name).into_owned()
            };
            if !name.is_empty() {
                let trimmed = text.trim();
                let lower = trimmed.to_ascii_lowercase();
                let starts_with_name = lower.starts_with(&name.to_ascii_lowercase())
                    || (!login.is_empty() && lower.starts_with(&login.to_ascii_lowercase()));
                details.actor = Some(name.clone());
                if !starts_with_name {
                    details.compact = Some(trimmed.to_string());
                    text = format!("{name} {trimmed}");
                }
            }
        }
    }
    Some(ChatEvent::Event(Box::new(bks_platform::EventPayload {
        platform: Platform::Twitch,
        kind: usernotice_kind(un),
        text,
        timestamp: un.timestamp(),
        message: usernotice_message(un, irc, milestone_sender, source),
        details,
    })))
}

/// The chat message attached to a USERNOTICE (a sub/resub's optional line, an
/// watch streak's optional line, or announcement's body) as a full [`Message`] — author, badges, timestamp, and
/// elements built through the same path as a PRIVMSG so its native emotes
/// render inline. The USERNOTICE `emotes` tag is indexed against the raw text,
/// so it's passed un-trimmed (trimming would shift those positions).
fn usernotice_message(
    un: &tmi::msg::UserNotice<'_>,
    irc: &tmi::IrcMessageRef<'_>,
    milestone_sender: Option<(&str, &str, &str)>,
    source: Option<bks_core::MessageSource>,
) -> Option<std::sync::Arc<Message>> {
    let user_msg = un.text().filter(|s| !s.trim().is_empty())?;
    // tmi treats unknown event types as anonymous, including viewermilestone.
    // Recover its identity from the raw tags without affecting anonymous gifts.
    let (login, display_name, user_id) = if let Some(sender) = un.sender() {
        (sender.login(), sender.name(), sender.id())
    } else if matches!(un.event_id(), "viewermilestone" | "modiversary") {
        let (login, name, id) = milestone_sender?;
        (login, tmi::maybe_unescape(name), id)
    } else {
        return None;
    };
    let badges = match (&source, irc.tag("source-badges")) {
        (Some(_), Some(raw)) => {
            crate::shared_chat::badges_from_tag_with_info(raw, irc.tag("source-badge-info"))
        }
        _ => {
            let info_pairs = crate::shared_chat::parse_badge_info(irc.tag("badge-info"));
            un.badges()
                .map(|b| badge_from_irc_with_info(b, &info_pairs))
                .collect()
        }
    };
    Some(std::sync::Arc::new(Message {
        id: un.message_id().to_string(),
        platform: Platform::Twitch,
        channel: bks_core::strip_channel(un.channel()).to_string(),
        timestamp: un.timestamp(),
        author: Author {
            login: login.to_string(),
            display_name: display_name.to_string(),
            color: un.color().and_then(Color::from_hex),
            badges,
            user_id: user_id.to_string(),
        },
        elements: build_privmsg_elements(user_msg, un.raw_emotes(), None),
        raw_text: user_msg.to_string(),
        reply: None,
        first_message: false,
        highlighted: false,
        historical: false,
        is_action: false,
        returning_chatter: false,
        effect: None,
        reward_id: None,
        source,
    }))
}

/// Twitch's announcement highlight colors (`msg-param-color`). `PRIMARY` is
/// the channel's own profile accent, which anonymous chat can't see → `None`
/// (the UI falls back to the event kind's default highlight).
fn announcement_accent(color: &str) -> Option<u32> {
    match color {
        "BLUE" => Some(0x1E69FF),
        "GREEN" => Some(0x00C7AC),
        "ORANGE" => Some(0xFA8C16),
        "PURPLE" => Some(0x9147FF),
        _ => None,
    }
}

/// The login key anonymous gifters share, so an anonymous mass gift's
/// announcement and its per-recipient events still group together.
const ANON_GIFTER: &str = "ananonymousgifter";

/// Display name of a USERNOTICE sender, falling back to their login if
/// `display-name` is empty.
fn sender_display_name(un: &tmi::msg::UserNotice<'_>) -> Option<String> {
    let sender = un.sender()?;
    let name = sender.name();
    if name.is_empty() {
        Some(sender.login().to_string())
    } else {
        Some(name.into_owned())
    }
}

/// Returns the number of months purchased in advance for a multi-month
/// `sub`/`resub` USERNOTICE (e.g. 3, 6, 12), or `None` for single-month subs,
/// subsequent months of an already-running multi-month/continuing sub, or
/// gifted subs.
///
/// Twitch omits the upfront duration from `system-msg`, carrying it only in
/// `msg-param-multimonth-duration` + `msg-param-multimonth-tenure`. On later
/// months of a continuing or multi-month sub Twitch sends `tenure > 0` (e.g.
/// `duration=33;tenure=32` or `duration=6;tenure=5`), so `tenure == 0` is
/// required to identify a new multi-month advance purchase.
fn multimonth_advance(irc: &tmi::IrcMessageRef<'_>) -> Option<u64> {
    if irc.tag("msg-param-was-gifted") == Some("true") {
        return None;
    }
    let tenure: u64 = irc.tag("msg-param-multimonth-tenure")?.parse().ok()?;
    if tenure != 0 {
        return None;
    }
    let duration: u64 = irc.tag("msg-param-multimonth-duration")?.parse().ok()?;
    (duration > 1).then_some(duration)
}

/// " at Tier N" / " with Twitch Prime" for a `msg-param-sub-plan` value, empty
/// when unrecognized.
fn plan_phrase(plan: &str) -> &'static str {
    match plan {
        "1000" => " at Tier 1",
        "2000" => " at Tier 2",
        "3000" => " at Tier 3",
        "Prime" => " with Twitch Prime",
        _ => "",
    }
}

/// Builds the full notice text for a multi-month advance `sub` or `resub`,
/// matching Twitch's native wording while adding `for N months in advance!`
/// and preserving cumulative months + shared streak.
fn format_multimonth_sub_text(
    un: &tmi::msg::UserNotice<'_>,
    sub: &tmi::msg::user_notice::SubOrResub<'_>,
    irc: &tmi::IrcMessageRef<'_>,
    advance_months: u64,
) -> Option<String> {
    let name = sender_display_name(un)?;
    let plan = plan_phrase(sub.sub_plan());
    let mut out = format!(
        "{name} subscribed{plan} for {advance_months} {} in advance!",
        plural(advance_months, "month", "months")
    );
    if sub.is_resub() {
        let cumulative = sub.cumulative_months().max(1);
        out.push_str(&format!(
            " They've subscribed for {cumulative} {}",
            plural(cumulative, "month", "months")
        ));
        let shared_streak = (irc.tag("msg-param-should-share-streak") == Some("1"))
            .then(|| sub.streak_months())
            .flatten();
        if let Some(streak) = shared_streak {
            out.push_str(&format!(", currently on a {streak} month streak"));
        }
        out.push('!');
    }
    Some(out)
}

/// Builds the structured [`EventDetails`] for a USERNOTICE from tmi's parsed
/// event data: a condensed line for the events panel ("resubbed · 12 mo ·
/// Tier 1") plus the gifter/recipient/count fields that let the store tie a
/// mass gift's individual events to their announcement. Events without
/// structured data (announcements, rituals, …) get only the actor — the panel
/// falls back to the full `system-msg` text.
fn usernotice_details(un: &tmi::msg::UserNotice<'_>, irc: &tmi::IrcMessageRef<'_>) -> EventDetails {
    use tmi::msg::user_notice::Event;
    let actor = sender_display_name(un);
    if un.event_id() == "viewermilestone" {
        // tmi has no structured watch-streak variant (it parses as
        // `Event::Unknown`, which tmi treats as anonymous — `sender()` is
        // None), so the streak length comes from the raw `msg-param-value` tag.
        // Parsing "the first number" out of the system text was wrong — for a
        // chatter like `user67` it grabbed the digits in the name, not the
        // streak (80 → 67). The chatter name is the leading token of the system
        // text. No value → the panel falls back to the full text.
        let milestone_value: Option<u64> = irc
            .tag(tmi::Tag::from("msg-param-value"))
            .and_then(|v| v.parse().ok());
        let sys = un.system_message().unwrap_or_default();
        let compact = milestone_value
            .map(|n| format!("watch streak · {n} {}", plural(n, "stream", "streams")));
        let actor = compact
            .is_some()
            .then(|| sys.split_whitespace().next().map(str::to_string))
            .flatten();
        return EventDetails {
            actor,
            compact,
            ..Default::default()
        };
    }
    let gifter_key = || {
        Some(
            un.sender()
                .map(|s| s.login().to_lowercase())
                .unwrap_or_else(|| ANON_GIFTER.to_string()),
        )
    };
    let batch_id = || gift_batch_id(irc);
    match un.event() {
        Event::SubOrResub(sub) => {
            let advance = multimonth_advance(irc)
                .map(|m| format!(" · {m} mo in advance"))
                .unwrap_or_default();
            let compact = if sub.is_resub() {
                format!(
                    "resubbed · {} mo{advance}{}",
                    sub.cumulative_months().max(1),
                    tier_suffix(sub.sub_plan())
                )
            } else {
                format!("subscribed{advance}{}", tier_suffix(sub.sub_plan()))
            };
            EventDetails {
                actor,
                compact: Some(compact),
                ..Default::default()
            }
        }
        Event::SubGift(gift) => EventDetails {
            actor: actor.or_else(|| Some("An anonymous user".to_string())),
            compact: Some(format!(
                "gifted a sub to {}{}",
                gift.recipient().name(),
                tier_suffix(gift.sub_plan())
            )),
            gift_batch_id: batch_id(),
            gifter: gifter_key(),
            recipient: Some(gift.recipient().name().to_string()),
            ..Default::default()
        },
        Event::SubMysteryGift(gift) => {
            let mut compact = format!(
                "gifted {} {}{}",
                gift.count(),
                if gift.count() == 1 { "sub" } else { "subs" },
                tier_suffix(gift.sub_plan())
            );
            // The gifter's channel-lifetime gift count rides the same notice.
            if let Some(total) = gift.sender_total_gifts() {
                compact.push_str(&format!(
                    " · {} total",
                    bks_core::format_count(u64::from(total))
                ));
            }
            EventDetails {
                actor,
                compact: Some(compact),
                gift_count: Some(gift.count() as u32),
                gift_batch_id: batch_id(),
                gifter: gifter_key(),
                ..Default::default()
            }
        }
        Event::AnonSubMysteryGift(gift) => EventDetails {
            actor: Some("An anonymous user".to_string()),
            compact: Some(format!(
                "gifted {} {}{}",
                gift.count(),
                if gift.count() == 1 { "sub" } else { "subs" },
                tier_suffix(gift.sub_plan())
            )),
            gift_count: Some(gift.count() as u32),
            gift_batch_id: batch_id(),
            gifter: Some(ANON_GIFTER.to_string()),
            ..Default::default()
        },
        Event::Raid(raid) => EventDetails {
            actor,
            compact: Some(format!(
                "raided · {} viewers",
                bks_core::format_count(raid.viewer_count())
            )),
            ..Default::default()
        },
        Event::GiftPaidUpgrade(_) | Event::AnonGiftPaidUpgrade(_) => EventDetails {
            actor,
            compact: Some("continued their gifted sub".to_string()),
            ..Default::default()
        },
        Event::BitsBadgeTier(tier) => EventDetails {
            actor,
            compact: Some(format!(
                "unlocked the {} bits badge",
                bks_core::format_count(tier.tier())
            )),
            ..Default::default()
        },
        _ => EventDetails {
            actor,
            ..Default::default()
        },
    }
}

/// Extracts Twitch's community-gift correlation id (`msg-param-community-gift-id`)
/// when present and non-empty. Direct single gifts omit it (or send empty/`0`).
fn gift_batch_id(irc: &tmi::IrcMessageRef<'_>) -> Option<String> {
    irc.tag("msg-param-community-gift-id")
        .filter(|v| !v.is_empty() && *v != "0")
        .map(str::to_string)
}

/// " · Tier N" / " · Prime" for a `msg-param-sub-plan` value, empty when
/// unrecognized.
fn tier_suffix(plan: &str) -> &'static str {
    match plan {
        "1000" => " · Tier 1",
        "2000" => " · Tier 2",
        "3000" => " · Tier 3",
        "Prime" => " · Prime",
        _ => "",
    }
}

/// Classifies a USERNOTICE into an [`EventKind`] so the UI can filter events.
/// tmi's `Event` enum splits the common cases; the watch-streak milestone has no
/// tmi variant (it parses as `Unknown`), so we key it off the raw `event_id`
/// (`viewermilestone`). Gift variants fold into `Gift`, raid into `Raid`,
/// bits-badge tiers into `Bits`, and everything else into `Other`.
fn usernotice_kind(un: &tmi::msg::UserNotice<'_>) -> EventKind {
    use tmi::msg::user_notice::Event;
    let id = un.event_id();
    if id == "viewermilestone" {
        return EventKind::WatchStreak;
    }
    if id == "modiversary" {
        return EventKind::Modiversary;
    }
    if is_unlock_usernotice(id, un.system_message().as_deref()) {
        return EventKind::Unlock;
    }
    match un.event() {
        Event::SubOrResub(_) => EventKind::Sub,
        Event::SubGift(_) | Event::SubMysteryGift(_) | Event::AnonSubMysteryGift(_) => {
            EventKind::Gift
        }
        Event::Raid(_) => EventKind::Raid,
        Event::BitsBadgeTier(_) => EventKind::Bits,
        Event::Announcement(_) => EventKind::Announcement,
        _ => EventKind::Other,
    }
}

/// Identifies chest / emote-unlock USERNOTICEs (e.g. Twitch treasure chests,
/// `rewardgift`, or random emote unlocks) so they can be toggled independently
/// in the Events panel filter.
fn is_unlock_usernotice(event_id: &str, system_msg: Option<&str>) -> bool {
    let id = event_id.to_ascii_lowercase();
    if id == "rewardgift" || id.contains("chest") || id.contains("unlock") {
        return true;
    }
    if let Some(msg) = system_msg {
        let lower = msg.to_ascii_lowercase();
        if lower.contains("chest") || (lower.contains("unlocked") && lower.contains("emote")) {
            return true;
        }
    }
    false
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PrivmsgExtras<'a> {
    pub first_message: bool,
    pub returning_chatter: bool,
    pub raw_gifs: &'a str,
    pub badge_info: Option<&'a str>,
    pub animation_id: Option<&'a str>,
    pub shared: crate::shared_chat::SharedChatTags<'a>,
}

fn parse_animation_id(id: Option<&str>) -> MessageAnimation {
    match id {
        Some("simmer") => MessageAnimation::Simmer,
        Some("rainbow-eclipse") => MessageAnimation::RainbowEclipse,
        Some("cosmic-abyss") => MessageAnimation::CosmicAbyss,
        _ => MessageAnimation::Other,
    }
}

fn upgrade_gigantified_emote(elements: &mut [MessageElement]) {
    if let Some(MessageElement::Emote(emote)) = elements
        .iter_mut()
        .rfind(|el| matches!(el, MessageElement::Emote(_)))
        && emote
            .url
            .starts_with("https://static-cdn.jtvnw.net/emoticons/v2/")
        && emote.url.ends_with("/2.0")
    {
        let upgraded = format!("{}/3.0", emote.url.trim_end_matches("/2.0"));
        std::sync::Arc::make_mut(emote).url = upgraded;
    }
}

pub(crate) fn privmsg_to_message(
    channel: &str,
    pm: &tmi::msg::Privmsg<'_>,
    extras: PrivmsgExtras<'_>,
) -> Message {
    let color = pm.color().and_then(Color::from_hex);

    // The IRC tag gives each badge as `set-id/version` (e.g. `subscriber/6`,
    // `vip/1`). We store that as the badge `id`; the image `url` is filled in
    // later by the bridge from the channel's badge map (fetched without auth).
    // A message relayed from another shared-chat channel shows the chatter's
    // badges in *that* channel (`source-badges`), resolved later against the
    // source channel's badge set.
    let source = crate::shared_chat::source_from_tags(pm.channel_id(), extras.shared.room_id);
    let badges = match (&source, extras.shared.badges) {
        (Some(_), Some(raw)) => {
            crate::shared_chat::badges_from_tag_with_info(raw, extras.shared.badge_info)
        }
        _ => {
            let info_pairs = crate::shared_chat::parse_badge_info(extras.badge_info);
            pm.badges()
                .map(|b| badge_from_irc_with_info(b, &info_pairs))
                .collect()
        }
    };

    let author = Author {
        login: pm.sender().login().to_string(),
        display_name: pm.sender().name().to_string(),
        color,
        badges,
        user_id: pm.sender().id().to_string(),
    };

    // On a reply, Twitch prepends `@ParentName ` to the body; carry the parent's
    // author + text as a `ReplyParent` so the UI can show a "replying to" line.
    let reply = pm.reply_to().map(|r| {
        Box::new(ReplyParent {
            author: r.sender().name().to_string(),
            text: r.text().to_string(),
            elements: Vec::new(),
            // `message_id` is the message replied to directly; `thread_parent_message_id`
            // is the thread root — both let the UI reconstruct the whole chain.
            parent_id: Some(r.message_id().to_string()),
            thread_root_id: Some(r.thread_parent_message_id().to_string()),
        })
    });

    // Twitch message bodies carry no per-run color; the whole run is uncolored.
    // The `@mention ` reply prefix is left in the body: Twitch's native `emotes`
    // tag positions are indexed against the full text *including* that prefix, so
    // stripping it here would misalign every emote range. The reply context above
    // it is the cue; the leading mention is harmless.
    let mut elements: Vec<MessageElement> = crate::builder::build_privmsg_elements_with_gifs(
        pm.text(),
        pm.raw_emotes(),
        extras.raw_gifs,
        None,
    );

    let msg_id = pm.msg_id();
    let effect = match msg_id {
        Some("gigantified-emote-message") => {
            upgrade_gigantified_emote(&mut elements);
            Some(MessageEffect::GigantifiedEmote)
        }
        Some("animated-message") => Some(MessageEffect::Animated(parse_animation_id(
            extras.animation_id,
        ))),
        _ => None,
    };

    Message {
        id: pm.id().to_string(),
        platform: Platform::Twitch,
        channel: bks_core::strip_channel(channel).to_string(),
        // The IRC `tmi-sent-ts` tag carries the real send time (so history shows
        // when each message was sent, not "now"); fall back to now if absent.
        timestamp: pm.timestamp(),
        author,
        elements,
        raw_text: pm.text().to_string(),
        reply,
        first_message: extras.first_message,
        // Twitch's built-in "Highlight My Message" reward marks the PRIVMSG with
        // `msg-id=highlighted-message` (unlike text-input custom rewards, which
        // instead carry a `custom-reward-id`); the UI highlights the row for it.
        highlighted: msg_id == Some("highlighted-message"),
        historical: false,
        is_action: pm.is_action(),
        returning_chatter: extras.returning_chatter,
        effect,
        // A non-empty `custom-reward-id` marks a message sent by redeeming a
        // text-requiring channel-point reward; the UI pairs it with the pubsub
        // "X redeemed …" event and shows it under that header.
        reward_id: pm
            .custom_reward_id()
            .filter(|id| !id.is_empty())
            .map(str::to_string),
        // Shared chat: a message relayed from another channel in the session.
        source,
    }
}

/// Our own channel-specific identity, captured from USERSTATE. Now only used to
/// derive our moderator status (the read connection delivers our sent messages
/// back with full identity, so no local echo needs our badges/name/color).
pub(crate) struct SelfState {
    badges: Vec<std::sync::Arc<Badge>>,
}

impl SelfState {
    pub(crate) fn from_userstate(us: &tmi::msg::UserState<'_>) -> Self {
        Self {
            badges: us.badges().map(badge_from_irc).collect(),
        }
    }

    /// Whether we can moderate this channel: our badges include broadcaster or
    /// moderator. The badge id is `set/version` (e.g. `moderator/1`).
    pub(crate) fn is_moderator(&self) -> bool {
        self.badges.iter().any(|b| {
            let set = b.id.split('/').next().unwrap_or("");
            set == "broadcaster" || set == "moderator"
        })
    }

    /// Whether we own this channel (broadcaster badge). Only the broadcaster can
    /// grant/revoke mod + VIP, so the UI gates those buttons on this.
    pub(crate) fn is_broadcaster(&self) -> bool {
        self.badges
            .iter()
            .any(|b| b.id.split('/').next().unwrap_or("") == "broadcaster")
    }
}

fn badge_from_irc_with_info(
    b: &tmi::Badge<'_>,
    info_pairs: &[(&str, String)],
) -> std::sync::Arc<Badge> {
    let data = b.as_badge_data();
    let id = format!("{}/{}", data.name(), data.version());
    let info = crate::shared_chat::info_for_badge(info_pairs, &id).map(str::to_string);
    std::sync::Arc::new(Badge {
        id,
        url: String::new(),
        title: None,
        info,
    })
}

/// Converts one tmi badge into our `set-id/version` keyed [`Badge`] (url filled
/// in later). Kept separate so the id format can be unit-tested against the
/// badge map's keys.
#[cfg_attr(not(test), allow(dead_code))]
fn badge_from_irc(b: &tmi::Badge<'_>) -> std::sync::Arc<Badge> {
    badge_from_irc_with_info(b, &[])
}

#[cfg(test)]
mod tests {
    use super::*;
    use tmi::{FromIrc, IrcMessageRef};

    fn badge_ids(raw: &str) -> Vec<String> {
        let irc = IrcMessageRef::parse(raw).unwrap();
        let pm = tmi::msg::Privmsg::from_irc(irc).unwrap();
        pm.badges()
            .map(badge_from_irc)
            .map(|b| b.id.clone())
            .collect()
    }

    fn parse_privmsg(raw: &str) -> tmi::msg::Privmsg<'_> {
        let irc = IrcMessageRef::parse(raw).unwrap();
        tmi::msg::Privmsg::from_irc(irc).unwrap()
    }

    #[test]
    fn action_message_gif_ranges_follow_the_stripped_action_prefix() {
        let raw = "@badge-info=;badges=;color=;display-name=Chatter;emotes=25:5-9;\
                   gifs=0-3|hi|https://media.giphy.com/hi.gif?cid=keep;id=gif-action;\
                   mod=0;room-id=1;subscriber=1;tmi-sent-ts=1783632907018;user-id=2 \
                   :chatter!chatter@chatter.tmi.twitch.tv PRIVMSG #test :\x01ACTION [Hi] Kappa\x01";
        let irc = IrcMessageRef::parse(raw).unwrap();
        let gifs = irc.tag("gifs").unwrap();
        let message = privmsg_to_message(
            "test",
            &parse_privmsg(raw),
            PrivmsgExtras {
                raw_gifs: gifs,
                ..Default::default()
            },
        );
        assert!(message.is_action);
        assert_eq!(message.raw_text, "[Hi] Kappa");
        assert!(matches!(&message.elements[..], [
            MessageElement::Gif(gif), MessageElement::Text { .. }, MessageElement::Emote(emote)
        ] if gif.text == "[Hi]" && gif.url.ends_with("?cid=keep") && emote.name == "Kappa"));
    }

    #[test]
    fn reply_parent_is_captured() {
        // Real-shape reply line (from tmi's own snapshot tests).
        let raw = "@badge-info=;badges=;client-nonce=cd56193132f934ac71b4d5ac488d4bd6;\
                   color=;display-name=Qaixx;emotes=;first-msg=0;flags=;\
                   id=5b4f63a9-776f-4fce-bf3c-d9707f52e32d;mod=0;\
                   reply-parent-display-name=Posty;reply-parent-msg-body=hello;\
                   reply-parent-msg-id=6b13e51b-7ecb-43b5-ba5b-2bb5288df696;\
                   reply-parent-user-id=37940952;reply-parent-user-login=posty;\
                   reply-thread-parent-msg-id=6b13e51b-7ecb-43b5-ba5b-2bb5288df696;\
                   reply-thread-parent-user-login=posty;returning-chatter=0;\
                   room-id=37940952;subscriber=0;tmi-sent-ts=1673925983585;turbo=0;\
                   user-id=133651738;user-type= \
                   :qaixx!qaixx@qaixx.tmi.twitch.tv PRIVMSG #posty :@Posty yes";
        let msg = privmsg_to_message("#posty", &parse_privmsg(raw), PrivmsgExtras::default());
        let reply = msg.reply.expect("reply parent");
        assert_eq!(reply.author, "Posty");
        assert_eq!(reply.text, "hello");
        assert_eq!(
            reply.parent_id.as_deref(),
            Some("6b13e51b-7ecb-43b5-ba5b-2bb5288df696")
        );
        assert_eq!(
            reply.thread_root_id.as_deref(),
            Some("6b13e51b-7ecb-43b5-ba5b-2bb5288df696")
        );
    }

    #[test]
    fn custom_reward_id_tags_message() {
        let raw = "@badge-info=;badges=;color=#8A2BE2;\
                   custom-reward-id=be22f712-8fd9-426a-90df-c13eae6cc6dc;\
                   display-name=vesdeg;emotes=;first-msg=0;flags=;id=abc;mod=0;\
                   room-id=164774298;subscriber=0;tmi-sent-ts=1709298826724;\
                   turbo=0;user-id=164774298;user-type= \
                   :vesdeg!vesdeg@vesdeg.tmi.twitch.tv PRIVMSG #vesdeg :my message";
        let msg = privmsg_to_message("#vesdeg", &parse_privmsg(raw), PrivmsgExtras::default());
        assert_eq!(
            msg.reward_id.as_deref(),
            Some("be22f712-8fd9-426a-90df-c13eae6cc6dc")
        );
    }

    #[test]
    fn highlighted_message_reward_is_flagged() {
        let raw = "@badge-info=;badges=;color=#8A2BE2;display-name=vesdeg;emotes=;\
                   first-msg=0;flags=;id=abc;mod=0;msg-id=highlighted-message;\
                   room-id=164774298;subscriber=0;tmi-sent-ts=1709298826724;\
                   turbo=0;user-id=164774298;user-type= \
                   :vesdeg!vesdeg@vesdeg.tmi.twitch.tv PRIVMSG #vesdeg :look at me";
        let msg = privmsg_to_message("#vesdeg", &parse_privmsg(raw), PrivmsgExtras::default());
        assert!(msg.highlighted);
        assert!(msg.reward_id.is_none());
    }

    #[test]
    fn normal_message_is_not_highlighted() {
        let raw = "@badge-info=;badges=;color=;display-name=qaixx;emotes=;id=abc;\
                   mod=0;room-id=11148817;subscriber=0;tmi-sent-ts=1594555275886;\
                   turbo=0;user-id=40286300;user-type= \
                   :qaixx!qaixx@qaixx.tmi.twitch.tv PRIVMSG #lonanche :hi";
        assert!(
            !privmsg_to_message("#lonanche", &parse_privmsg(raw), PrivmsgExtras::default())
                .highlighted
        );
    }

    #[test]
    fn normal_message_has_no_reward_id() {
        let raw = "@badge-info=;badges=;color=;display-name=qaixx;emotes=;id=abc;\
                   mod=0;room-id=11148817;subscriber=0;tmi-sent-ts=1594555275886;\
                   turbo=0;user-id=40286300;user-type= \
                   :qaixx!qaixx@qaixx.tmi.twitch.tv PRIVMSG #lonanche :hi";
        let msg = privmsg_to_message("#lonanche", &parse_privmsg(raw), PrivmsgExtras::default());
        assert!(msg.reward_id.is_none());
    }

    #[test]
    fn non_reply_has_no_parent() {
        let raw = "@badge-info=;badges=;color=#19E6E6;display-name=qaixx;emotes=;\
                   id=abc;mod=0;room-id=11148817;subscriber=0;\
                   tmi-sent-ts=1594555275886;turbo=0;user-id=40286300;user-type= \
                   :qaixx!qaixx@qaixx.tmi.twitch.tv PRIVMSG #lonanche :just chatting";
        let msg = privmsg_to_message("#lonanche", &parse_privmsg(raw), PrivmsgExtras::default());
        assert!(msg.reply.is_none());
    }

    /// `first-msg=1` flags a chatter's first-ever message in the channel; reading
    /// it (in `run_client`) is by raw tag since tmi doesn't surface it.
    fn first_msg_flag(raw: &str) -> bool {
        IrcMessageRef::parse(raw).unwrap().tag(tmi::Tag::FirstMsg) == Some("1")
    }

    #[test]
    fn first_message_tag_is_read() {
        let with = "@badge-info=;badges=;color=;display-name=newbie;emotes=;first-msg=1;\
                    flags=;id=abc;mod=0;room-id=11148817;subscriber=0;\
                    tmi-sent-ts=1594555275886;turbo=0;user-id=40286300;user-type= \
                    :newbie!newbie@newbie.tmi.twitch.tv PRIVMSG #oilrats :hello";
        let without = with.replace("first-msg=1", "first-msg=0");
        assert!(first_msg_flag(with));
        assert!(!first_msg_flag(&without));
    }

    #[test]
    fn subscriber_and_other_badge_ids_match_irc_versions() {
        // Real-shape line: a moderator + 12-month subscriber.
        let raw = "@badge-info=subscriber/14;badges=moderator/1,subscriber/12;\
                   color=#19E6E6;display-name=qaixx;emotes=;id=abc;mod=1;\
                   room-id=11148817;subscriber=1;tmi-sent-ts=1594555275886;\
                   turbo=0;user-id=40286300;user-type=mod \
                   :qaixx!qaixx@qaixx.tmi.twitch.tv PRIVMSG #trausi :hi";
        assert_eq!(badge_ids(raw), vec!["moderator/1", "subscriber/12"]);
    }

    fn self_state(badge_ids: &[&str]) -> SelfState {
        SelfState {
            badges: badge_ids
                .iter()
                .map(|id| {
                    std::sync::Arc::new(Badge {
                        id: id.to_string(),
                        url: String::new(),
                        title: None,
                        info: None,
                    })
                })
                .collect(),
        }
    }

    #[test]
    fn is_moderator_detects_mod_and_broadcaster() {
        assert!(self_state(&["moderator/1"]).is_moderator());
        assert!(self_state(&["broadcaster/1"]).is_moderator());
        assert!(self_state(&["subscriber/12", "moderator/1"]).is_moderator());
        assert!(!self_state(&["subscriber/12", "vip/1"]).is_moderator());
        assert!(!self_state(&[]).is_moderator());
    }

    #[test]
    fn is_broadcaster_only_for_channel_owner() {
        assert!(self_state(&["broadcaster/1"]).is_broadcaster());
        assert!(!self_state(&["moderator/1"]).is_broadcaster());
        assert!(!self_state(&["subscriber/12", "vip/1"]).is_broadcaster());
        assert!(!self_state(&[]).is_broadcaster());
    }

    fn parse_usernotice(raw: &str) -> tmi::msg::UserNotice<'_> {
        let irc = IrcMessageRef::parse(raw).unwrap();
        tmi::msg::UserNotice::from_irc(irc).unwrap()
    }

    /// `usernotice_event` driven from a raw line the way the live loop does.
    fn usernotice_event_raw(raw: &str) -> Option<ChatEvent> {
        let irc = IrcMessageRef::parse(raw)?;
        let un = tmi::msg::UserNotice::from_irc(irc.clone()).ok()?;
        usernotice_event(&un, &irc)
    }

    /// `usernotice_details` driven from a raw line the way the live loop does.
    fn usernotice_details_raw(raw: &str) -> EventDetails {
        let irc = IrcMessageRef::parse(raw).unwrap();
        let un = tmi::msg::UserNotice::from_irc(irc.clone()).unwrap();
        usernotice_details(&un, &irc)
    }

    #[test]
    fn watch_streak_milestone_classifies_as_watch_streak() {
        // A `viewermilestone` USERNOTICE has no dedicated tmi event (it parses as
        // `Unknown`), so the kind must come from the raw `event_id`.
        let raw = "@badge-info=subscriber/3;badges=subscriber/3;color=;\
                   display-name=viewer;emotes=;flags=;id=abc;login=viewer;mod=0;\
                   msg-id=viewermilestone;msg-param-category=watch-streak;\
                   msg-param-value=7;msg-param-id=xyz;room-id=11148817;subscriber=1;\
                   system-msg=viewer\\swatched\\s7\\sconsecutive\\sstreams\\sthis\\smonth\\sand\\ssparked\\sa\\swatch\\sstreak!;\
                   tmi-sent-ts=1594555275886;user-id=40286300;user-type= \
                   :tmi.twitch.tv USERNOTICE #posty :hi";
        let un = parse_usernotice(raw);
        assert_eq!(usernotice_kind(&un), EventKind::WatchStreak);
        let ChatEvent::Event(ev) = usernotice_event_raw(raw).unwrap() else {
            panic!("watch streak should retain its attached message");
        };
        let Some(message) = ev.message else {
            panic!("watch streak should retain its attached message");
        };
        assert_eq!(message.raw_text, "hi");
        assert_eq!(message.author.login, "viewer");
        assert_eq!(message.author.display_name, "viewer");
        assert_eq!(message.author.user_id, "40286300");
        assert_eq!(message.author.badges.len(), 1);
        assert!(matches!(
            usernotice_event_raw(&raw.replace(" :hi", "")),
            Some(ChatEvent::Event(ev)) if ev.message.is_none()
        ));
    }

    #[test]
    fn modiversary_includes_the_moderators_name() {
        let raw = "@badge-info=;badges=moderator/1;color=#123456;\
                   display-name=ModViewer;emotes=;id=mod-event;login=modviewer;\
                   msg-id=modiversary;room-id=11148817;\
                   system-msg=has\\sbeen\\sa\\smoderator\\sfor\\s78\\smonths!;\
                   tmi-sent-ts=1594555275886;user-id=40286300 \
                   :tmi.twitch.tv USERNOTICE #posty";
        let Some(ChatEvent::Event(ev)) = usernotice_event_raw(raw) else {
            panic!("expected a modiversary event");
        };
        assert_eq!(ev.kind, EventKind::Modiversary);
        assert_eq!(ev.text, "ModViewer has been a moderator for 78 months!");
        assert_eq!(ev.details.actor.as_deref(), Some("ModViewer"));
        assert_eq!(
            ev.details.compact.as_deref(),
            Some("has been a moderator for 78 months!")
        );
        assert!(ev.message.is_none());
        let Some(ChatEvent::Event(ev2)) = usernotice_event_raw(&format!("{raw} :Thanks everyone!"))
        else {
            panic!("expected the moderator's attached message");
        };
        let Some(message) = ev2.message else {
            panic!("expected the moderator's attached message");
        };
        assert_eq!(message.author.display_name, "ModViewer");
        assert_eq!(message.author.login, "modviewer");
        assert_eq!(message.raw_text, "Thanks everyone!");
        let Some(ChatEvent::Event(ev3)) =
            usernotice_event_raw(&raw.replace("display-name=ModViewer", "display-name="))
        else {
            panic!("expected login fallback");
        };
        assert_eq!(ev3.text, "modviewer has been a moderator for 78 months!");
    }

    #[test]
    fn resub_still_classifies_as_sub() {
        let raw = "@badge-info=subscriber/2;badges=subscriber/0;color=#0000FF;\
                   display-name=Oilrats;emotes=;flags=;id=abc;login=oilrats;mod=0;\
                   msg-id=resub;msg-param-cumulative-months=2;\
                   msg-param-should-share-streak=1;msg-param-streak-months=2;\
                   msg-param-sub-plan-name=Channel;msg-param-sub-plan=1000;\
                   room-id=71092938;subscriber=1;system-msg=resub;\
                   tmi-sent-ts=1581713640019;user-id=21156217;user-type= \
                   :tmi.twitch.tv USERNOTICE #qaixx :peepoEvil";
        let un = parse_usernotice(raw);
        assert_eq!(usernotice_kind(&un), EventKind::Sub);
    }

    #[test]
    fn resub_attached_message_becomes_full_message() {
        let raw = "@badge-info=subscriber/2;badges=subscriber/0;color=#0000FF;\
                   display-name=Oilrats;emotes=;flags=;id=abc;login=oilrats;mod=0;\
                   msg-id=resub;msg-param-cumulative-months=2;\
                   msg-param-should-share-streak=1;msg-param-streak-months=2;\
                   msg-param-sub-plan-name=Channel;msg-param-sub-plan=1000;\
                   room-id=71092938;subscriber=1;system-msg=resub;\
                   tmi-sent-ts=1581713640019;user-id=21156217;user-type= \
                   :tmi.twitch.tv USERNOTICE #qaixx :peepoEvil";
        match usernotice_event_raw(raw) {
            Some(ChatEvent::Event(ev)) if ev.message.is_some() => {
                let msg = ev.message.unwrap();
                assert_eq!(msg.author.display_name, "Oilrats");
                assert_eq!(msg.author.login, "oilrats");
                assert_eq!(msg.raw_text, "peepoEvil");
                assert_eq!(msg.channel, "qaixx");
                assert_eq!(msg.timestamp, ev.timestamp);
                assert_eq!(msg.author.badges.len(), 1);
            }
            other => panic!("expected an event with an attached message, got {other:?}"),
        }
    }

    #[test]
    fn announcement_becomes_event_with_message_and_accent() {
        // A real announcement USERNOTICE: system-msg is EMPTY — the chatter's
        // text IS the announcement (this shape used to be silently dropped).
        let raw = "@badge-info=;badges=moderator/1;color=#1E90FF;display-name=qaixx;\
                   emotes=;flags=;id=8c0fea53;login=qaixx;mod=1;msg-id=announcement;\
                   msg-param-color=BLUE;room-id=404660262;subscriber=0;system-msg=;\
                   tmi-sent-ts=1738762344755;user-id=955666532;user-type=mod;vip=0 \
                   :tmi.twitch.tv USERNOTICE #trausi :big news everyone";
        match usernotice_event_raw(raw) {
            Some(ChatEvent::Event(ev)) if ev.message.is_some() => {
                let msg = ev.message.unwrap();
                assert_eq!(ev.kind, EventKind::Announcement);
                assert_eq!(msg.raw_text, "big news everyone");
                assert_eq!(msg.author.display_name, "qaixx");
                assert_eq!(ev.details.accent, Some(0x1E69FF));
                assert_eq!(ev.details.actor.as_deref(), Some("qaixx"));
            }
            other => panic!("expected an announcement event, got {other:?}"),
        }
    }

    #[test]
    fn announcement_primary_color_has_no_accent() {
        // PRIMARY is the channel's own accent color, unknown anonymously.
        let raw = "@badge-info=subscriber/93;badges=moderator/1,subscriber/3072;color=#2E8B57;\
                   display-name=trausibot;emotes=;flags=;id=bb1bec25;login=trausibot;mod=1;\
                   msg-id=announcement;msg-param-color=PRIMARY;room-id=11148817;subscriber=1;\
                   system-msg=;tmi-sent-ts=1695554663565;user-id=82008718;user-type=mod \
                   :tmi.twitch.tv USERNOTICE #lonanche :$ping xd";
        match usernotice_event_raw(raw) {
            Some(ChatEvent::Event(ev)) => {
                assert_eq!(ev.kind, EventKind::Announcement);
                assert_eq!(ev.details.accent, None);
            }
            other => panic!("expected an announcement event, got {other:?}"),
        }
    }

    #[test]
    fn sub_without_attached_text_has_no_message() {
        let raw = "@badge-info=subscriber/0;badges=subscriber/0,premium/1;color=;\
                   display-name=posty;emotes=;flags=;id=abc;\
                   login=posty;mod=0;msg-id=sub;\
                   msg-param-cumulative-months=1;msg-param-months=0;\
                   msg-param-should-share-streak=0;msg-param-sub-plan-name=Channel;\
                   msg-param-sub-plan=Prime;room-id=71092938;subscriber=1;\
                   system-msg=posty\\ssubscribed\\swith\\sTwitch\\sPrime.;\
                   tmi-sent-ts=1582685713242;user-id=224005980;user-type= \
                   :tmi.twitch.tv USERNOTICE #oilrats";
        match usernotice_event_raw(raw) {
            Some(ChatEvent::Event(ev)) if ev.message.is_none() => {
                assert_eq!(ev.text, "posty subscribed with Twitch Prime.");
            }
            other => panic!("expected a message-less event, got {other:?}"),
        }
    }

    #[test]
    fn watch_streak_details_are_condensed() {
        let raw = "@badge-info=subscriber/3;badges=subscriber/3;color=;\
                   display-name=viewer;emotes=;flags=;id=abc;login=viewer;mod=0;\
                   msg-id=viewermilestone;msg-param-category=watch-streak;\
                   msg-param-value=7;msg-param-id=xyz;room-id=11148817;subscriber=1;\
                   system-msg=viewer\\swatched\\s7\\sconsecutive\\sstreams\\sthis\\smonth\\sand\\ssparked\\sa\\swatch\\sstreak!;\
                   tmi-sent-ts=1594555275886;user-id=40286300;user-type= \
                   :tmi.twitch.tv USERNOTICE #posty :hi";
        let details = usernotice_details_raw(raw);
        assert_eq!(details.actor.as_deref(), Some("viewer"));
        assert_eq!(details.compact.as_deref(), Some("watch streak · 7 streams"));
    }

    #[test]
    fn watch_streak_uses_msg_param_value_not_username_digits() {
        // Regression: a chatter whose name contains digits (`viewer67`) with an
        // 80-stream streak. Parsing the first number out of the system text
        // grabbed the `67` from the name; the count must come from
        // `msg-param-value=80`.
        let raw = "@badge-info=subscriber/3;badges=subscriber/3;color=;\
                   display-name=viewer67;emotes=;flags=;id=abc;login=viewer67;mod=0;\
                   msg-id=viewermilestone;msg-param-category=watch-streak;\
                   msg-param-value=80;msg-param-id=xyz;room-id=11148817;subscriber=1;\
                   system-msg=viewer67\\swatched\\s80\\sconsecutive\\sstreams\\sthis\\smonth\\sand\\ssparked\\sa\\swatch\\sstreak!;\
                   tmi-sent-ts=1594555275886;user-id=40286300;user-type= \
                   :tmi.twitch.tv USERNOTICE #posty :hi";
        let details = usernotice_details_raw(raw);
        assert_eq!(details.actor.as_deref(), Some("viewer67"));
        assert_eq!(
            details.compact.as_deref(),
            Some("watch streak · 80 streams")
        );
    }

    #[test]
    fn resub_details_are_condensed() {
        let raw = "@badge-info=subscriber/2;badges=subscriber/0;color=#0000FF;\
                   display-name=Oilrats;emotes=;flags=;id=abc;login=oilrats;mod=0;\
                   msg-id=resub;msg-param-cumulative-months=12;\
                   msg-param-should-share-streak=1;msg-param-streak-months=2;\
                   msg-param-sub-plan-name=Channel;msg-param-sub-plan=1000;\
                   room-id=71092938;subscriber=1;system-msg=resub;\
                   tmi-sent-ts=1581713640019;user-id=21156217;user-type= \
                   :tmi.twitch.tv USERNOTICE #qaixx :peepoEvil";
        let details = usernotice_details_raw(raw);
        assert_eq!(details.actor.as_deref(), Some("Oilrats"));
        assert_eq!(
            details.compact.as_deref(),
            Some("resubbed · 12 mo · Tier 1")
        );
        assert_eq!(details.gift_count, None);
        assert_eq!(details.gifter, None);
    }

    #[test]
    fn multimonth_advance_resub_adds_advance_months_to_text_and_compact() {
        let raw = "@badge-info=subscriber/12;badges=subscriber/12;color=#0000FF;\
                   display-name=Oilrats;emotes=;flags=;id=abc;login=oilrats;mod=0;\
                   msg-id=resub;msg-param-cumulative-months=12;msg-param-months=0;\
                   msg-param-multimonth-duration=6;msg-param-multimonth-tenure=0;\
                   msg-param-should-share-streak=0;msg-param-sub-plan-name=Channel;\
                   msg-param-sub-plan=1000;msg-param-was-gifted=false;\
                   room-id=71092938;subscriber=1;\
                   system-msg=Oilrats\\ssubscribed\\sat\\sTier\\s1.\\sThey've\\ssubscribed\\sfor\\s12\\smonths!;\
                   tmi-sent-ts=1581713640019;user-id=21156217;user-type= \
                   :tmi.twitch.tv USERNOTICE #qaixx :peepoEvil";
        let Some(ChatEvent::Event(ev)) = usernotice_event_raw(raw) else {
            panic!("expected multimonth resub event with message");
        };
        let msg = ev
            .message
            .expect("expected multimonth resub event with message");
        assert_eq!(ev.kind, EventKind::Sub);
        assert_eq!(
            ev.text,
            "Oilrats subscribed at Tier 1 for 6 months in advance! They've subscribed for 12 months!"
        );
        assert_eq!(ev.details.actor.as_deref(), Some("Oilrats"));
        assert_eq!(
            ev.details.compact.as_deref(),
            Some("resubbed · 12 mo · 6 mo in advance · Tier 1")
        );
        assert_eq!(msg.raw_text, "peepoEvil");
    }

    #[test]
    fn multimonth_advance_resub_preserves_shared_streak_only_when_shared() {
        let shared = "@badge-info=subscriber/18;badges=subscriber/18;color=#8A2BE2;\
                      display-name=cohnrrrr;emotes=;flags=;id=abc;login=cohnrrrr;mod=0;\
                      msg-id=resub;msg-param-cumulative-months=18;msg-param-months=0;\
                      msg-param-multimonth-duration=3;msg-param-multimonth-tenure=0;\
                      msg-param-should-share-streak=1;msg-param-streak-months=9;\
                      msg-param-sub-plan-name=Channel;msg-param-sub-plan=2000;\
                      msg-param-was-gifted=false;room-id=411377640;subscriber=1;\
                      system-msg=cohnrrrr\\ssubscribed\\sat\\sTier\\s2.\\sThey've\\ssubscribed\\sfor\\s18\\smonths,\\scurrently\\son\\sa\\s9\\smonth\\sstreak!;\
                      tmi-sent-ts=1797382535850;user-id=1035159010;user-type= \
                      :tmi.twitch.tv USERNOTICE #jynxzi";
        let Some(ChatEvent::Event(ev)) = usernotice_event_raw(shared) else {
            panic!("expected multimonth resub event");
        };
        assert_eq!(
            ev.text,
            "cohnrrrr subscribed at Tier 2 for 3 months in advance! They've subscribed for 18 months, currently on a 9 month streak!"
        );
        assert_eq!(
            ev.details.compact.as_deref(),
            Some("resubbed · 18 mo · 3 mo in advance · Tier 2")
        );

        let hidden = shared.replace(
            "msg-param-should-share-streak=1",
            "msg-param-should-share-streak=0",
        );
        let Some(ChatEvent::Event(ev)) = usernotice_event_raw(&hidden) else {
            panic!("expected multimonth resub event");
        };
        assert_eq!(
            ev.text,
            "cohnrrrr subscribed at Tier 2 for 3 months in advance! They've subscribed for 18 months!"
        );
    }

    #[test]
    fn multimonth_advance_new_sub_adds_advance_months_to_text_and_compact() {
        let raw = "@badge-info=subscriber/0;badges=subscriber/0;color=#0000FF;\
                   display-name=dmabot;emotes=;flags=;id=abc;login=dmabot;mod=0;\
                   msg-id=sub;msg-param-cumulative-months=1;msg-param-months=0;\
                   msg-param-multimonth-duration=3;msg-param-multimonth-tenure=0;\
                   msg-param-should-share-streak=0;msg-param-sub-plan-name=Channel;\
                   msg-param-sub-plan=1000;msg-param-was-gifted=false;\
                   room-id=217476645;subscriber=1;\
                   system-msg=dmabot\\ssubscribed\\sat\\sTier\\s1.;\
                   tmi-sent-ts=1601676954267;user-id=421031430;user-type= \
                   :tmi.twitch.tv USERNOTICE #dmatech";
        let Some(ChatEvent::Event(ev)) = usernotice_event_raw(raw) else {
            panic!("expected multimonth sub event");
        };
        assert_eq!(
            ev.text,
            "dmabot subscribed at Tier 1 for 3 months in advance!"
        );
        assert_eq!(
            ev.details.compact.as_deref(),
            Some("subscribed · 3 mo in advance · Tier 1")
        );
    }

    #[test]
    fn continuing_sub_with_nonzero_multimonth_tenure_is_not_labeled_in_advance() {
        // Real Twitch shape on ongoing monthly/multi-month renewals: duration=33,
        // tenure=32 (or duration=3, tenure=1). Only tenure=0 is a new advance buy.
        let raw = "@badge-info=subscriber/151;badges=subscriber/150;color=#631313;\
                   display-name=K0rK3n1;emotes=;flags=;id=abc;login=k0rk3n1;mod=0;\
                   msg-id=resub;msg-param-cumulative-months=151;msg-param-months=0;\
                   msg-param-multimonth-duration=33;msg-param-multimonth-tenure=32;\
                   msg-param-should-share-streak=0;msg-param-sub-plan-name=Channel;\
                   msg-param-sub-plan=1000;msg-param-was-gifted=false;\
                   room-id=26490481;subscriber=1;\
                   system-msg=K0rK3n1\\ssubscribed\\sat\\sTier\\s1.\\sThey've\\ssubscribed\\sfor\\s151\\smonths!;\
                   tmi-sent-ts=1797411474316;user-id=58218376;user-type= \
                   :tmi.twitch.tv USERNOTICE #summit1g";
        let Some(ChatEvent::Event(ev)) = usernotice_event_raw(raw) else {
            panic!("expected resub event");
        };
        assert_eq!(
            ev.text,
            "K0rK3n1 subscribed at Tier 1. They've subscribed for 151 months!"
        );
        assert_eq!(
            ev.details.compact.as_deref(),
            Some("resubbed · 151 mo · Tier 1")
        );
    }

    #[test]
    fn single_month_and_gifted_resubs_are_not_labeled_in_advance() {
        let one_month = "@badge-info=subscriber/1;badges=subscriber/0;color=;\
                         display-name=swailogic2;emotes=;flags=;id=abc;login=swailogic2;mod=0;\
                         msg-id=sub;msg-param-cumulative-months=1;msg-param-months=0;\
                         msg-param-multimonth-duration=1;msg-param-multimonth-tenure=0;\
                         msg-param-should-share-streak=0;msg-param-sub-plan-name=Channel;\
                         msg-param-sub-plan=1000;msg-param-was-gifted=false;\
                         room-id=71092938;subscriber=1;\
                         system-msg=swailogic2\\ssubscribed\\sat\\sTier\\s1.;\
                         tmi-sent-ts=1797412049137;user-id=1150771273;user-type= \
                         :tmi.twitch.tv USERNOTICE #xqc";
        let Some(ChatEvent::Event(ev)) = usernotice_event_raw(one_month) else {
            panic!("expected sub event");
        };
        assert_eq!(ev.text, "swailogic2 subscribed at Tier 1.");
        assert_eq!(ev.details.compact.as_deref(), Some("subscribed · Tier 1"));

        let gifted = "@badge-info=subscriber/3;badges=subscriber/3;color=;\
                      display-name=Lucky;emotes=;flags=;id=abc;login=lucky;mod=0;\
                      msg-id=resub;msg-param-cumulative-months=3;msg-param-months=0;\
                      msg-param-multimonth-duration=3;msg-param-multimonth-tenure=0;\
                      msg-param-should-share-streak=0;msg-param-sub-plan-name=Channel;\
                      msg-param-sub-plan=1000;msg-param-was-gifted=true;\
                      room-id=71092938;subscriber=1;\
                      system-msg=Lucky\\ssubscribed\\sat\\sTier\\s1.\\sThey've\\ssubscribed\\sfor\\s3\\smonths!;\
                      tmi-sent-ts=1797412049137;user-id=1150771273;user-type= \
                      :tmi.twitch.tv USERNOTICE #xqc";
        let Some(ChatEvent::Event(ev)) = usernotice_event_raw(gifted) else {
            panic!("expected gifted resub event");
        };
        assert_eq!(
            ev.text,
            "Lucky subscribed at Tier 1. They've subscribed for 3 months!"
        );
        assert_eq!(
            ev.details.compact.as_deref(),
            Some("resubbed · 3 mo · Tier 1")
        );
    }

    #[test]
    fn multimonth_advance_preserves_existing_in_advance_system_msg_and_handles_empty_display_name()
    {
        let already = "@badge-info=subscriber/6;badges=subscriber/6;color=;\
                       display-name=;emotes=;flags=;id=abc;login=oilrats;mod=0;\
                       msg-id=resub;msg-param-cumulative-months=6;msg-param-months=0;\
                       msg-param-multimonth-duration=3;msg-param-multimonth-tenure=0;\
                       msg-param-should-share-streak=0;msg-param-sub-plan-name=Channel;\
                       msg-param-sub-plan=1000;msg-param-was-gifted=false;\
                       room-id=71092938;subscriber=1;\
                       system-msg=oilrats\\ssubscribed\\sat\\sTier\\s1\\sfor\\s3\\smonths\\sin\\sadvance!;\
                       tmi-sent-ts=1581713640019;user-id=21156217;user-type= \
                       :tmi.twitch.tv USERNOTICE #qaixx";
        let Some(ChatEvent::Event(ev)) = usernotice_event_raw(already) else {
            panic!("expected resub event");
        };
        assert_eq!(
            ev.text,
            "oilrats subscribed at Tier 1 for 3 months in advance!"
        );
        assert_eq!(ev.details.actor.as_deref(), Some("oilrats"));
        assert_eq!(
            ev.details.compact.as_deref(),
            Some("resubbed · 6 mo · 3 mo in advance · Tier 1")
        );

        let fallback = already.replace(
            "system-msg=oilrats\\ssubscribed\\sat\\sTier\\s1\\sfor\\s3\\smonths\\sin\\sadvance!;",
            "system-msg=oilrats\\ssubscribed\\sat\\sTier\\s1.;",
        );
        let Some(ChatEvent::Event(ev)) = usernotice_event_raw(&fallback) else {
            panic!("expected resub event");
        };
        assert_eq!(
            ev.text,
            "oilrats subscribed at Tier 1 for 3 months in advance! They've subscribed for 6 months!"
        );
        assert_eq!(ev.details.actor.as_deref(), Some("oilrats"));
    }

    #[test]
    fn mystery_gift_details_mark_a_batch() {
        let raw = "@badges=;color=;display-name=Rich;emotes=;flags=;id=abc;\
                   login=rich;mod=0;msg-id=submysterygift;\
                   msg-param-mass-gift-count=50;msg-param-origin-id=xyz;\
                   msg-param-sender-count=100;msg-param-sub-plan=1000;\
                   room-id=1;subscriber=0;system-msg=gift;\
                   tmi-sent-ts=1581713640019;user-id=2;user-type= \
                   :tmi.twitch.tv USERNOTICE #chan";
        let details = usernotice_details_raw(raw);
        assert_eq!(details.actor.as_deref(), Some("Rich"));
        assert_eq!(
            details.compact.as_deref(),
            Some("gifted 50 subs · Tier 1 · 100 total")
        );
        assert_eq!(details.gift_count, Some(50));
        assert_eq!(details.gifter.as_deref(), Some("rich"));
    }

    #[test]
    fn sub_gift_details_carry_the_recipient() {
        let raw = "@badges=;color=;display-name=Rich;emotes=;flags=;id=abc;\
                   login=rich;mod=0;msg-id=subgift;msg-param-months=1;\
                   msg-param-recipient-display-name=Lucky;\
                   msg-param-recipient-id=3;msg-param-recipient-user-name=lucky;\
                   msg-param-sub-plan-name=Channel;msg-param-sub-plan=1000;\
                   msg-param-gift-months=1;room-id=1;subscriber=0;\
                   system-msg=gift;tmi-sent-ts=1581713640019;user-id=2;user-type= \
                   :tmi.twitch.tv USERNOTICE #chan";
        let details = usernotice_details_raw(raw);
        assert_eq!(details.actor.as_deref(), Some("Rich"));
        assert_eq!(
            details.compact.as_deref(),
            Some("gifted a sub to Lucky · Tier 1")
        );
        assert_eq!(details.gifter.as_deref(), Some("rich"));
        assert_eq!(details.recipient.as_deref(), Some("Lucky"));
        assert_eq!(details.gift_count, None);
        assert_eq!(details.gift_batch_id, None);
    }

    #[test]
    fn community_gift_id_is_parsed_on_batch_and_children() {
        let summary_raw = "@badges=;color=;display-name=Rich;emotes=;flags=;id=abc;\
                           login=rich;mod=0;msg-id=submysterygift;\
                           msg-param-community-gift-id=987654321;\
                           msg-param-mass-gift-count=5;msg-param-origin-id=xyz;\
                           msg-param-sender-count=5;msg-param-sub-plan=1000;\
                           room-id=1;subscriber=0;system-msg=gift;\
                           tmi-sent-ts=1581713640019;user-id=2;user-type= \
                           :tmi.twitch.tv USERNOTICE #chan";
        let child_raw = "@badges=;color=;display-name=Rich;emotes=;flags=;id=def;\
                         login=rich;mod=0;msg-id=subgift;\
                         msg-param-community-gift-id=987654321;msg-param-months=1;\
                         msg-param-recipient-display-name=Lucky;\
                         msg-param-recipient-id=3;msg-param-recipient-user-name=lucky;\
                         msg-param-sub-plan-name=Channel;msg-param-sub-plan=1000;\
                         msg-param-gift-months=1;room-id=1;subscriber=0;\
                         system-msg=gift;tmi-sent-ts=1581713640019;user-id=2;user-type= \
                         :tmi.twitch.tv USERNOTICE #chan";
        let zero_raw = child_raw.replace(
            "msg-param-community-gift-id=987654321;",
            "msg-param-community-gift-id=0;",
        );
        assert_eq!(
            usernotice_details_raw(summary_raw).gift_batch_id.as_deref(),
            Some("987654321")
        );
        assert_eq!(
            usernotice_details_raw(child_raw).gift_batch_id.as_deref(),
            Some("987654321")
        );
        assert_eq!(usernotice_details_raw(&zero_raw).gift_batch_id, None);
    }

    #[test]
    fn action_and_returning_chatter_flags_are_captured() {
        let raw = "@badge-info=;badges=;color=#FF0000;display-name=Chatter;emotes=;\
                   first-msg=0;id=act1;mod=0;returning-chatter=1;room-id=1;subscriber=0;\
                   tmi-sent-ts=1783632907018;user-id=2 \
                   :chatter!chatter@chatter.tmi.twitch.tv PRIVMSG #test :\x01ACTION waves hello\x01";
        let irc = IrcMessageRef::parse(raw).unwrap();
        let pm = tmi::msg::Privmsg::from_irc(irc.clone()).unwrap();
        let msg = privmsg_to_message(
            "#test",
            &pm,
            PrivmsgExtras {
                returning_chatter: irc.tag("returning-chatter") == Some("1"),
                ..Default::default()
            },
        );
        assert!(msg.is_action);
        assert!(msg.returning_chatter);
        assert_eq!(msg.raw_text, "waves hello");

        let normal_raw = raw
            .replace("returning-chatter=1", "returning-chatter=0")
            .replace("\x01ACTION waves hello\x01", "waves hello");
        let normal_irc = IrcMessageRef::parse(&normal_raw).unwrap();
        let normal_pm = tmi::msg::Privmsg::from_irc(normal_irc.clone()).unwrap();
        let normal = privmsg_to_message(
            "#test",
            &normal_pm,
            PrivmsgExtras {
                returning_chatter: normal_irc.tag("returning-chatter") == Some("1"),
                ..Default::default()
            },
        );
        assert!(!normal.is_action);
        assert!(!normal.returning_chatter);
    }

    #[test]
    fn gigantified_emote_power_up_upgrades_only_last_emote_to_3x() {
        let raw = "@badge-info=;badges=;color=;display-name=Viewer;\
                   emotes=25:0-4,11-15;id=gig1;msg-id=gigantified-emote-message;\
                   room-id=1;tmi-sent-ts=1783632907018;user-id=2 \
                   :viewer!viewer@viewer.tmi.twitch.tv PRIVMSG #test :Kappa hey Kappa";
        let msg = privmsg_to_message("#test", &parse_privmsg(raw), PrivmsgExtras::default());
        assert_eq!(msg.effect, Some(MessageEffect::GigantifiedEmote));
        let emote_urls: Vec<&str> = msg
            .elements
            .iter()
            .filter_map(|el| match el {
                MessageElement::Emote(e) => Some(e.url.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(emote_urls.len(), 2);
        assert!(emote_urls[0].ends_with("/2.0"));
        assert!(emote_urls[1].ends_with("/3.0"));
    }

    #[test]
    fn animated_message_power_up_parses_animation_id() {
        let raw = "@animation-id=rainbow-eclipse;badge-info=;badges=;color=;\
                   display-name=Viewer;emotes=;id=anim1;msg-id=animated-message;\
                   room-id=1;tmi-sent-ts=1783632907018;user-id=2 \
                   :viewer!viewer@viewer.tmi.twitch.tv PRIVMSG #test :shiny message";
        let irc = IrcMessageRef::parse(raw).unwrap();
        let pm = tmi::msg::Privmsg::from_irc(irc.clone()).unwrap();
        let msg = privmsg_to_message(
            "#test",
            &pm,
            PrivmsgExtras {
                animation_id: irc.tag("animation-id"),
                ..Default::default()
            },
        );
        assert_eq!(
            msg.effect,
            Some(MessageEffect::Animated(MessageAnimation::RainbowEclipse))
        );

        let unknown_raw = raw.replace("rainbow-eclipse", "future-sparkle");
        let unknown_irc = IrcMessageRef::parse(&unknown_raw).unwrap();
        let unknown_pm = tmi::msg::Privmsg::from_irc(unknown_irc.clone()).unwrap();
        let unknown_msg = privmsg_to_message(
            "#test",
            &unknown_pm,
            PrivmsgExtras {
                animation_id: unknown_irc.tag("animation-id"),
                ..Default::default()
            },
        );
        assert_eq!(
            unknown_msg.effect,
            Some(MessageEffect::Animated(MessageAnimation::Other))
        );
    }

    #[test]
    fn relayed_usernotice_preserves_source_origin_and_badges() {
        let resub_raw = "@badge-info=subscriber/3;badges=subscriber/3;color=#0000FF;\
                         display-name=Oilrats;emotes=;flags=;id=abc;login=oilrats;mod=0;\
                         msg-id=resub;msg-param-cumulative-months=12;\
                         msg-param-should-share-streak=1;msg-param-streak-months=2;\
                         msg-param-sub-plan-name=Channel;msg-param-sub-plan=1000;\
                         room-id=100;source-room-id=200;\
                         source-badges=subscriber/12,vip/1;source-badge-info=subscriber/14;\
                         subscriber=1;system-msg=resub;tmi-sent-ts=1581713640019;user-id=21156217 \
                         :tmi.twitch.tv USERNOTICE #target :hello shared chat";
        let Some(ChatEvent::Event(ev)) = usernotice_event_raw(resub_raw) else {
            panic!("expected relayed resub event");
        };
        assert_eq!(
            ev.details.source.as_ref().map(|s| s.id.as_str()),
            Some("200")
        );
        let msg = ev.message.expect("resub attached message");
        assert_eq!(msg.source.as_ref().map(|s| s.id.as_str()), Some("200"));
        assert_eq!(msg.author.badges[0].id, "subscriber/12");
        assert_eq!(msg.author.badges[0].info.as_deref(), Some("14"));
        assert_eq!(msg.author.badges[1].id, "vip/1");

        let ann_raw = "@badge-info=;badges=moderator/1;color=#1E90FF;display-name=qaixx;\
                       emotes=;flags=;id=ann1;login=qaixx;mod=1;msg-id=announcement;\
                       msg-param-color=BLUE;room-id=100;source-room-id=200;\
                       source-badges=moderator/1;subscriber=0;system-msg=;\
                       tmi-sent-ts=1738762344755;user-id=955666532 \
                       :tmi.twitch.tv USERNOTICE #target :shared announcement";
        let Some(ChatEvent::Event(ann)) = usernotice_event_raw(ann_raw) else {
            panic!("expected relayed announcement event");
        };
        assert_eq!(
            ann.details.source.as_ref().map(|s| s.id.as_str()),
            Some("200")
        );
        let ann_msg = ann.message.expect("announcement attached message");
        assert_eq!(ann_msg.source.as_ref().map(|s| s.id.as_str()), Some("200"));
        assert_eq!(ann_msg.author.badges[0].id, "moderator/1");

        // Real Twitch Shared Chat IRC wire format: msg-id=sharedchatnotice + source-msg-id.
        let shared_resub_raw = "@badge-info=;badges=;color=#0000FF;\
                                display-name=Oilrats;emotes=;flags=;id=sc1;login=oilrats;mod=0;\
                                msg-id=sharedchatnotice;source-msg-id=resub;\
                                msg-param-cumulative-months=12;\
                                msg-param-should-share-streak=1;msg-param-streak-months=2;\
                                msg-param-sub-plan-name=Channel;msg-param-sub-plan=1000;\
                                room-id=100;source-room-id=200;\
                                source-badges=subscriber/12;source-badge-info=subscriber/14;\
                                subscriber=0;system-msg=Oilrats\\ssubscribed;tmi-sent-ts=1581713640019;user-id=21156217 \
                                :tmi.twitch.tv USERNOTICE #target :hello shared chat";
        let Some(ChatEvent::Event(sc_resub)) = usernotice_event_raw(shared_resub_raw) else {
            panic!("expected sharedchatnotice resub event");
        };
        assert_eq!(sc_resub.kind, EventKind::Sub);
        let sc_msg = sc_resub.message.expect("sharedchatnotice resub message");
        assert_eq!(sc_msg.raw_text, "hello shared chat");
        assert_eq!(sc_msg.author.badges[0].id, "subscriber/12");
        assert_eq!(sc_msg.author.badges[0].info.as_deref(), Some("14"));

        let shared_ann_raw = "@badge-info=;badges=;color=#1E90FF;display-name=qaixx;\
                              emotes=;flags=;id=sc2;login=qaixx;mod=0;\
                              msg-id=sharedchatnotice;source-msg-id=announcement;\
                              msg-param-color=BLUE;room-id=100;source-room-id=200;\
                              source-badges=moderator/1;subscriber=0;system-msg=;\
                              tmi-sent-ts=1738762344755;user-id=955666532 \
                              :tmi.twitch.tv USERNOTICE #target :shared notice announcement";
        let Some(ChatEvent::Event(sc_ann)) = usernotice_event_raw(shared_ann_raw) else {
            panic!("expected sharedchatnotice announcement event");
        };
        assert_eq!(sc_ann.kind, EventKind::Announcement);
        assert_eq!(
            sc_ann.message.expect("shared announcement msg").raw_text,
            "shared notice announcement"
        );
    }
}
