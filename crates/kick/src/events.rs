//! Pure Kick realtime event DTOs, chunk/resub reassembly state, and event
//! handlers/formatters that translate Kick `App\Events\…` frames into
//! platform-agnostic [`ChatEvent`]s.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bks_core::{Message, Platform, format_duration_compact, plural};
use bks_platform::{ChatEvent, ChatModes, ChatSink, EventDetails, EventKind};
use serde::Deserialize;

use crate::api::{PinnedInfo, SubscriberBadge, parse_kick_time};
use crate::builder::{KickChatMessage, build_message, renewal_months};
use crate::pusher::PusherFrame;

/// `UserBannedEvent` data: the banned user, the moderator (optional), and
/// whether it's a permanent ban or a timeout (`duration` is in minutes).
#[derive(Deserialize)]
struct UserBannedEvent {
    user: KickUserRef,
    #[serde(default)]
    banned_by: Option<KickUserRef>,
    #[serde(default)]
    permanent: bool,
    #[serde(default)]
    duration: u64,
}

/// `UserUnbannedEvent` data: the unbanned user and the moderator (optional).
#[derive(Deserialize)]
struct UserUnbannedEvent {
    user: KickUserRef,
    #[serde(default)]
    unbanned_by: Option<KickUserRef>,
}

#[derive(Deserialize)]
struct KickUserRef {
    username: String,
}

/// `SubscriptionEvent` data: a user (re)subscribing for `months` total.
#[derive(Deserialize)]
struct SubscriptionEvent {
    username: String,
    #[serde(default)]
    months: u64,
    /// The subscriber's message, which kick.com renders under the sub line.
    #[serde(default)]
    custom_message: Option<String>,
}

/// `ChatMessageSentEvent` data: the sibling frame Kick fires alongside a
/// (re)subscription. It's the **only** frame that carries the resub's attached
/// message (`message.optional_message`) — `SubscriptionEvent` has just the month
/// count. We only care about the `action:"subscribe"` variant with a non-empty
/// message; it's buffered by username and re-attached when the paired
/// `SubscriptionEvent` arrives a moment later (see the subscribe handling and
/// KICK_EVENTS.md).
#[derive(Deserialize)]
struct ChatMessageSentEvent {
    message: SentMessage,
    user: SentUser,
}

#[derive(Deserialize)]
struct SentMessage {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    optional_message: Option<String>,
}

#[derive(Deserialize)]
struct SentUser {
    id: u64,
    username: String,
}

/// A resub message buffered from `ChatMessageSentEvent`, waiting for its paired
/// `SubscriptionEvent` to arrive so it can be attached as a chat line.
struct PendingSubMessage {
    user_id: u64,
    username: String,
    text: String,
    /// When it was buffered — entries older than [`PENDING_SUB_WINDOW`] are
    /// dropped on the next insert (an unpaired leftover would otherwise sit in
    /// the map for the connection's lifetime).
    at: Instant,
}

/// How long a buffered resub message waits for its paired `SubscriptionEvent`
/// (they arrive a beat apart; a minute is generous).
const PENDING_SUB_WINDOW: Duration = Duration::from_secs(60);

/// `GiftedSubscriptionsEvent` data: `gifter_username` gifted to
/// `gifted_usernames`, having gifted `gifter_total` in the channel overall.
/// A large batch arrives split into chunks (see [`GiftChunks`]), each listing
/// part of the recipients; `gifted_total` is the whole batch's size.
#[derive(Deserialize, Default)]
struct GiftedSubscriptionsEvent {
    #[serde(default)]
    gifter_username: Option<String>,
    #[serde(default)]
    gifted_usernames: Vec<String>,
    #[serde(default)]
    gifter_total: u64,
    #[serde(default)]
    gifted_total: u64,
    #[serde(default)]
    chunk_details: Option<GiftChunk>,
}

impl GiftedSubscriptionsEvent {
    /// How many subs the batch gifted.
    fn count(&self) -> usize {
        (self.gifted_total as usize).max(self.gifted_usernames.len())
    }
}

/// `chunk_details` of one piece of a split gift batch (kick.com's own client
/// shows the batch's header once per `correlation_id`).
#[derive(Deserialize, Clone)]
struct GiftChunk {
    correlation_id: String,
    total_chunks: u32,
}

/// How long a partial gift batch waits for its remaining chunks before it is
/// shown with the recipients that did arrive.
const GIFT_CHUNK_WAIT: Duration = Duration::from_secs(5);

/// Reassembles split gift batches so a gift bomb is one event, not one per chunk.
#[derive(Default)]
struct GiftChunks {
    pending: HashMap<String, PendingGift>,
}

struct PendingGift {
    event: GiftedSubscriptionsEvent,
    chunks: u32,
    total: u32,
    since: tokio::time::Instant,
}

impl GiftChunks {
    /// The batch to show once complete; `None` while chunks are outstanding.
    fn add(&mut self, mut ev: GiftedSubscriptionsEvent) -> Option<GiftedSubscriptionsEvent> {
        let Some(chunk) = ev.chunk_details.take().filter(|c| c.total_chunks > 1) else {
            return Some(ev);
        };
        let entry = self
            .pending
            .entry(chunk.correlation_id.clone())
            .or_insert_with(|| PendingGift {
                event: GiftedSubscriptionsEvent {
                    gifter_username: ev.gifter_username.take(),
                    ..Default::default()
                },
                chunks: 0,
                total: chunk.total_chunks,
                since: tokio::time::Instant::now(),
            });
        let merged = &mut entry.event;
        merged.gifted_usernames.append(&mut ev.gifted_usernames);
        merged.gifted_total = merged.gifted_total.max(ev.gifted_total);
        merged.gifter_total = merged.gifter_total.max(ev.gifter_total);
        entry.chunks += 1;
        if entry.chunks < entry.total {
            return None;
        }
        self.pending
            .remove(&chunk.correlation_id)
            .map(|pending| pending.event)
    }

    /// When the oldest partial batch stops waiting.
    fn deadline(&self) -> Option<tokio::time::Instant> {
        self.pending
            .values()
            .map(|p| p.since + GIFT_CHUNK_WAIT)
            .min()
    }

    /// Partial batches whose wait is over.
    fn take_stale(&mut self, now: tokio::time::Instant) -> Vec<GiftedSubscriptionsEvent> {
        let stale: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, p)| p.since + GIFT_CHUNK_WAIT <= now)
            .map(|(id, _)| id.clone())
            .collect();
        stale
            .into_iter()
            .filter_map(|id| self.pending.remove(&id).map(|p| p.event))
            .collect()
    }
}

/// Per-session state needed while translating Kick realtime frames into
/// [`ChatEvent`]s: buffered resub messages awaiting their `SubscriptionEvent`
/// and split gift-bomb chunks awaiting reassembly.
#[derive(Default)]
pub(crate) struct EventState {
    pending_sub_messages: HashMap<String, PendingSubMessage>,
    gift_chunks: GiftChunks,
}

impl EventState {
    /// Earliest deadline at which a partial gift batch should be flushed.
    pub(crate) fn gift_deadline(&self) -> Option<tokio::time::Instant> {
        self.gift_chunks.deadline()
    }

    /// Emits any partial gift batches whose chunk wait window has elapsed.
    pub(crate) async fn flush_stale_gifts(&mut self, tx: &ChatSink) {
        for ev in self.gift_chunks.take_stale(tokio::time::Instant::now()) {
            send_gift(tx, ev).await;
        }
    }

    /// Processes one Kick realtime frame, forwarding any resulting [`ChatEvent`]s
    /// to `tx`. Returns `false` if `tx` has closed and the pump should stop.
    pub(crate) async fn handle_frame(
        &mut self,
        channel: &str,
        sub_badges: &[SubscriberBadge],
        envelope: PusherFrame,
        tx: &ChatSink,
        last_seen: &mut chrono::DateTime<chrono::Utc>,
    ) -> bool {
        // Kick sends the same event under two name forms depending on which
        // channel it arrives on: prefixed (`App\Events\RewardRedeemedEvent` on
        // `chatrooms.X.v2`) and bare (`RewardRedeemedEvent` on legacy
        // `chatroom_X`) — observed live. Strip the prefix so one arm handles both.
        let event = envelope
            .event
            .strip_prefix("App\\Events\\")
            .unwrap_or(&envelope.event);

        // Log every event (name + raw data) at debug except the high-volume plain
        // chat messages (they'd drown out everything else); run with
        // RUST_LOG=bks_kick=debug (or RUST_LOG=debug) to see them.
        if event != "ChatMessageEvent" {
            tracing::debug!(kind = %event, "kick event: {}", envelope.data);
        }

        match event {
            // The primary feed is already confirmed. Alias acknowledgements do
            // not need extra notices; the debug log above records them.
            "pusher_internal:subscription_succeeded" => {}
            "ChatMessageEvent" => {
                let Some(chat) = parse_kick_event::<KickChatMessage>(event, &envelope.data) else {
                    return true;
                };
                *last_seen = chrono::Utc::now();
                let event = match renewal_months(chat.metadata.as_ref()) {
                    Some(months) => sub_celebration_event(channel, sub_badges, chat, months, false),
                    None => ChatEvent::Message(Arc::new(build_message(channel, sub_badges, chat))),
                };
                if tx.send(event).await.is_err() {
                    return false; // UI dropped the stream.
                }
            }
            // Ban/timeout: fade the target's messages (ClearChat) and post a
            // notice naming the moderator + duration when known.
            "UserBannedEvent" => {
                if let Some(ev) = parse_kick_event::<UserBannedEvent>(event, &envelope.data) {
                    let _ = tx
                        .send(ChatEvent::ClearChat {
                            platform: Platform::Kick,
                            user: Some(ev.user.username.clone()),
                            historical: false,
                            timestamp: None,
                        })
                        .await;
                    let _ = tx.send(ChatEvent::Notice(ban_notice(&ev))).await;
                }
            }
            // Unban/untimeout: a notice naming who was unbanned by whom. Past
            // messages stay struck (we don't un-fade them).
            "UserUnbannedEvent" => {
                if let Some(ev) = parse_kick_event::<UserUnbannedEvent>(event, &envelope.data) {
                    let _ = tx.send(ChatEvent::Notice(unban_notice(&ev))).await;
                }
            }
            // A single deleted message: strike + fade that row, and note when AI
            // moderation removed it (with the rules it flagged, if any).
            "MessageDeletedEvent" => {
                if let Some(ev) = parse_kick_event::<MessageDeletedEvent>(event, &envelope.data) {
                    let _ = tx
                        .send(ChatEvent::DeleteMessage {
                            platform: Platform::Kick,
                            message_id: ev.message.id.clone(),
                        })
                        .await;
                    if let Some(notice) = deletion_notice(&ev) {
                        let _ = tx.send(ChatEvent::Notice(notice)).await;
                    }
                }
            }
            // Public sub/gift events → highlighted event rows.
            "SubscriptionEvent" => {
                if let Some(ev) = parse_kick_event::<SubscriptionEvent>(event, &envelope.data) {
                    // The sub's typed message (if any) rode the preceding
                    // `ChatMessageSentEvent`; attach it as a chat line under the sub
                    // text, the same way Twitch resubs render.
                    let message = self
                        .pending_sub_messages
                        .remove(&ev.username.to_lowercase())
                        .or_else(|| {
                            let text = ev.custom_message.clone()?;
                            (!text.trim().is_empty()).then(|| PendingSubMessage {
                                user_id: 0,
                                username: ev.username.clone(),
                                text,
                                at: Instant::now(),
                            })
                        })
                        .map(|pending| Arc::new(sub_message(channel, sub_badges, pending)));
                    let _ = tx
                        .send(ChatEvent::Event(Box::new(bks_platform::EventPayload {
                            platform: Platform::Kick,
                            kind: EventKind::Sub,
                            text: sub_event_text(&ev),
                            timestamp: chrono::Utc::now(),
                            message,
                            details: sub_event_details(&ev),
                        })))
                        .await;
                }
            }
            "GiftedSubscriptionsEvent" => {
                if let Some(ev) =
                    parse_kick_event::<GiftedSubscriptionsEvent>(event, &envelope.data)
                    && let Some(ev) = self.gift_chunks.add(ev)
                {
                    send_gift(tx, ev).await;
                }
            }
            // Host: another channel hosting this one (Kick's equivalent of a raid).
            "StreamHostEvent" => {
                if let Some(ev) = parse_kick_event::<StreamHostEvent>(event, &envelope.data) {
                    let _ = tx
                        .send(ChatEvent::Event(Box::new(bks_platform::EventPayload {
                            platform: Platform::Kick,
                            kind: EventKind::Raid,
                            text: host_event_text(&ev),
                            timestamp: chrono::Utc::now(),
                            message: None,
                            details: EventDetails {
                                actor: Some(ev.host_username.clone()),
                                compact: Some(format!("hosted · {} viewers", ev.number_viewers)),
                                ..Default::default()
                            },
                        })))
                        .await;
                }
            }
            // Kicks gifted: Kick's bits/cheer equivalent.
            "KicksGifted" => {
                if let Some(ev) = parse_kick_event::<KicksGiftedEvent>(event, &envelope.data) {
                    let text = kicks_event_text(&ev);
                    let details = kicks_event_details(&ev);
                    let message = kicks_message(channel, sub_badges, ev);
                    let _ = tx
                        .send(ChatEvent::Event(Box::new(bks_platform::EventPayload {
                            platform: Platform::Kick,
                            kind: EventKind::Bits,
                            text,
                            timestamp: chrono::Utc::now(),
                            message,
                            details,
                        })))
                        .await;
                }
            }
            // A mod pinned a message: the payload's `message` is a full chat
            // message (same shape as a live one), so it goes through the regular
            // builder; `duration` (seconds) gives the expiry from now.
            "PinnedMessageCreatedEvent" => {
                if let Some(pin) = parse_kick_event::<PinnedInfo>(event, &envelope.data) {
                    let event = pin_event(channel, sub_badges, pin, true);
                    let _ = tx.send(event).await;
                }
            }
            // The pin was removed (its data is empty) — clear the banner.
            "PinnedMessageDeletedEvent" => {
                let _ = tx
                    .send(ChatEvent::UnpinMessage {
                        platform: Platform::Kick,
                    })
                    .await;
            }
            // Channel-point reward redemption.
            "RewardRedeemedEvent" => {
                if let Some(ev) = parse_kick_event::<RewardRedeemedEvent>(event, &envelope.data) {
                    let _ = tx
                        .send(ChatEvent::Event(Box::new(bks_platform::EventPayload {
                            platform: Platform::Kick,
                            kind: EventKind::Reward,
                            text: reward_event_text(&ev),
                            timestamp: chrono::Utc::now(),
                            message: None,
                            details: EventDetails {
                                actor: Some(ev.username.clone()),
                                compact: Some(format!(
                                    "redeemed {}",
                                    if ev.reward_title.is_empty() {
                                        "a reward"
                                    } else {
                                        &ev.reward_title
                                    }
                                )),
                                ..Default::default()
                            },
                        })))
                        .await;
                }
            }
            // Stream going live: emit a `Live` transition (the broker live poll
            // used to do this). Arrives on the `channel.{channel_id}` Pusher channel,
            // which we subscribe to above. Kick's Pusher event carries no category,
            // so `game` is empty (the tab tooltip just won't show one).
            "StreamerIsLive" => {
                if let Some(ev) = parse_kick_event::<StreamerIsLiveEvent>(event, &envelope.data) {
                    let _ = tx
                        .send(ChatEvent::Live(Box::new(bks_platform::LiveEvent {
                            platform: Platform::Kick,
                            historical: false,
                            live: true,
                            title: ev.livestream.session_title,
                            game: String::new(),
                            started_at: parse_kick_time(&ev.livestream.created_at),
                            last_stream: None,
                            link: None,
                        })))
                        .await;
                }
            }
            // Stream ending → an offline `Live` transition (no title/start when off).
            // The last-stream tooltip info isn't in this event; it's refreshed on the
            // next join (the VOD isn't published the instant the stream ends anyway).
            "StopStreamBroadcast" => {
                let _ = tx
                    .send(ChatEvent::Live(Box::new(bks_platform::LiveEvent {
                        platform: Platform::Kick,
                        historical: false,
                        live: false,
                        title: String::new(),
                        game: String::new(),
                        started_at: None,
                        last_stream: None,
                        link: None,
                    })))
                    .await;
            }
            // The sibling frame that carries a resub's typed message. Buffer it by
            // username so the paired `SubscriptionEvent` (which arrives right after)
            // can attach it as a chat line. Only the `subscribe` action with a
            // non-empty message is of interest — see KICK_EVENTS.md.
            "ChatMessageSentEvent" => {
                if let Some(ev) = parse_kick_event::<ChatMessageSentEvent>(event, &envelope.data) {
                    let is_sub = ev.message.action.as_deref() == Some("subscribe");
                    let text = ev.message.optional_message.unwrap_or_default();
                    if is_sub && !text.trim().is_empty() {
                        // Drop unpaired leftovers (a `SubscriptionEvent` that
                        // never came) so the map can't grow for the connection's
                        // lifetime.
                        self.pending_sub_messages
                            .retain(|_, p| p.at.elapsed() < PENDING_SUB_WINDOW);
                        self.pending_sub_messages.insert(
                            ev.user.username.to_lowercase(),
                            PendingSubMessage {
                                user_id: ev.user.id,
                                username: ev.user.username,
                                text,
                                at: Instant::now(),
                            },
                        );
                    }
                }
            }
            // Chat-restriction modes changed (emote-only/sub-only/slow/followers).
            // A full snapshot; the store dedupes the no-op case.
            "ChatroomUpdatedEvent" => {
                if let Some(ev) = parse_kick_event::<ChatroomUpdatedEvent>(event, &envelope.data) {
                    let _ = tx
                        .send(ChatEvent::ChatModes {
                            platform: Platform::Kick,
                            modes: ev.to_modes(),
                        })
                        .await;
                }
            }
            // Deliberately ignored.
            // `ChannelSubscriptionEvent` is the other redundant sibling of a
            // (re)sub — we render the sub solely from `SubscriptionEvent`.
            // PollUpdate/leaderboard events are the high-volume feeds we
            // intentionally don't display. `KicksGiftedDeleted` takes a gift's
            // message off kick.com's pinned rail (seen minutes after benign
            // messages, so it's a dismissal, not a mod removal) — ours stays.
            "ChannelSubscriptionEvent"
            | "KicksGiftedDeleted"
            | "PollUpdateEvent"
            | "PollDeleteEvent"
            | "GiftsLeaderboardUpdated"
            | "KicksLeaderboardUpdated"
            | "ChatMoveToSupportedChannelEvent"
            | "StreamHostedEvent" => {}
            // Everything else (Pusher housekeeping + not-yet-seen Kick events) is
            // ignored here; the debug log above already records them all. See
            // KICK_EVENTS.md for the captured shapes of the known ignored events.
            _ => {}
        }

        true
    }
}

async fn send_gift(tx: &ChatSink, ev: GiftedSubscriptionsEvent) {
    if let Some(text) = gift_event_text(&ev) {
        let _ = tx
            .send(ChatEvent::Event(Box::new(bks_platform::EventPayload {
                platform: Platform::Kick,
                kind: EventKind::Gift,
                text,
                timestamp: chrono::Utc::now(),
                message: None,
                details: gift_event_details(&ev),
            })))
            .await;
    }
}

/// `StreamHostEvent` data: another channel hosting this one (Kick's "raid").
#[derive(Deserialize)]
struct StreamHostEvent {
    host_username: String,
    #[serde(default)]
    number_viewers: u64,
}

/// `KicksGifted` data: a "Kicks" gift (Kick's bits/cheer equivalent).
#[derive(Deserialize)]
struct KicksGiftedEvent {
    #[serde(default)]
    gift_transaction_id: String,
    sender: KicksSender,
    gift: KicksGift,
    /// The text a higher-tier gift (e.g. Rage Quit, `character_limit` 150)
    /// carries — kick.com pins it in chat for a while. Absent on basic gifts.
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
}

#[derive(Deserialize)]
struct KicksSender {
    #[serde(default)]
    id: u64,
    username: String,
    /// `#RRGGBB`.
    #[serde(default)]
    username_color: Option<String>,
}

#[derive(Deserialize)]
struct KicksGift {
    #[serde(default)]
    name: String,
    #[serde(default)]
    amount: u64,
}

/// `RewardRedeemedEvent` data: a channel-point reward redemption.
#[derive(Deserialize)]
struct RewardRedeemedEvent {
    #[serde(default)]
    reward_title: String,
    username: String,
}

/// `StreamerIsLive` data: the broadcaster went live. The nested `livestream`
/// carries the new session's title + start time. Arrives on the `channel.{id}`
/// Pusher channel we already subscribe to — this is what replaces the live poll.
#[derive(Deserialize)]
struct StreamerIsLiveEvent {
    livestream: StreamerIsLiveData,
}

#[derive(Deserialize)]
struct StreamerIsLiveData {
    #[serde(default)]
    session_title: String,
    /// RFC-3339 start time of the stream (covered by `parse_kick_time`'s fallback).
    #[serde(default)]
    created_at: String,
}

/// `MessageDeletedEvent` data: one message removed by a mod or auto-moderation.
/// `violated_rules` is set when AI moderation flagged it (e.g. `["hate"]`).
#[derive(Deserialize)]
struct MessageDeletedEvent {
    message: MessageRef,
    #[serde(default, rename = "aiModerated")]
    ai_moderated: bool,
    #[serde(default, rename = "violatedRules")]
    violated_rules: Vec<String>,
}

#[derive(Deserialize)]
struct MessageRef {
    id: String,
}

/// `ChatroomUpdatedEvent` data: the channel's chat-restriction modes changed.
/// Always a full snapshot (every mode is present), so it maps straight onto a
/// [`ChatModes`] with no per-channel merge state (unlike Twitch's delta
/// ROOMSTATE). `slow_mode.message_interval` is in seconds; `followers_mode`/
/// `account_age` `min_duration` is in minutes. `account_age` (min account age)
/// has no [`ChatModes`] slot and is ignored.
#[derive(Deserialize)]
struct ChatroomUpdatedEvent {
    #[serde(default)]
    emotes_mode: ModeToggle,
    #[serde(default)]
    subscribers_mode: ModeToggle,
    #[serde(default)]
    slow_mode: SlowMode,
    #[serde(default)]
    followers_mode: FollowersMode,
}

#[derive(Deserialize, Default)]
struct ModeToggle {
    #[serde(default)]
    enabled: bool,
}

#[derive(Deserialize, Default)]
struct SlowMode {
    #[serde(default)]
    enabled: bool,
    /// Seconds between one user's messages.
    #[serde(default)]
    message_interval: u64,
}

#[derive(Deserialize, Default)]
struct FollowersMode {
    #[serde(default)]
    enabled: bool,
    /// Minimum follow age in minutes.
    #[serde(default)]
    min_duration: u64,
}

impl ChatroomUpdatedEvent {
    fn to_modes(&self) -> ChatModes {
        ChatModes {
            emote_only: self.emotes_mode.enabled,
            subscribers_only: self.subscribers_mode.enabled,
            followers_only: self
                .followers_mode
                .enabled
                .then(|| Duration::from_secs(self.followers_mode.min_duration.saturating_mul(60))),
            slow: (self.slow_mode.enabled && self.slow_mode.message_interval > 0)
                .then(|| Duration::from_secs(self.slow_mode.message_interval)),
            unique: false,
        }
    }
}

/// Parses a Kick realtime event payload, logging schema drift at debug instead
/// of silently dropping unparseable events.
fn parse_kick_event<T: serde::de::DeserializeOwned>(kind: &str, raw: &str) -> Option<T> {
    match serde_json::from_str(raw) {
        Ok(ev) => Some(ev),
        Err(err) => {
            tracing::debug!("unparsed kick {kind} ({err}): {raw}");
            None
        }
    }
}

/// Builds the [`ChatEvent::PinMessage`] for a pin record — live (`live` = a
/// `PinnedMessageCreatedEvent`, whose `duration` counts from now) or the join
/// seed (pinned some unknown time ago, so only an explicit `finish_at` gives an
/// expiry; otherwise the banner stays until the delete event / unpin).
pub(crate) fn pin_event(
    channel: &str,
    sub_badges: &[SubscriberBadge],
    pin: PinnedInfo,
    live: bool,
) -> ChatEvent {
    let explicit = pin.finish_at.as_deref().and_then(parse_kick_time);
    let ends_at = explicit.or_else(|| {
        if !(live && pin.duration > 0) {
            return None;
        }
        let secs = i64::try_from(pin.duration).ok()?;
        let delta = chrono::TimeDelta::try_seconds(secs)?;
        chrono::Utc::now().checked_add_signed(delta)
    });
    let message = build_message(channel, sub_badges, pin.message);
    ChatEvent::PinMessage {
        platform: Platform::Kick,
        pinned_by: pin.pinned_by.map(|p| p.username).unwrap_or_default(),
        message: Arc::new(message),
        ends_at,
    }
}

/// A human notice for a Kick ban/timeout, naming the moderator + duration when
/// the event provides them (e.g. "mod timed out user for 10m" / "user was
/// permanently banned").
fn ban_notice(ev: &UserBannedEvent) -> String {
    let target = &ev.user.username;
    // The verb (placed before the target) and an optional suffix (after it).
    let (verb, suffix) = if ev.permanent {
        ("permanently banned", String::new())
    } else if ev.duration > 0 {
        (
            "timed out",
            format!(
                " for {}",
                format_duration_compact(ev.duration.saturating_mul(60))
            ),
        )
    } else {
        ("timed out", String::new())
    };
    match ev.banned_by.as_ref().map(|m| &m.username) {
        Some(mod_name) if !mod_name.is_empty() => format!("{mod_name} {verb} {target}{suffix}"),
        _ => format!("{target} was {verb}{suffix}"),
    }
}

/// A human notice for a Kick unban/untimeout, naming the moderator when known.
fn unban_notice(ev: &UserUnbannedEvent) -> String {
    let target = &ev.user.username;
    match ev.unbanned_by.as_ref().map(|m| &m.username) {
        Some(mod_name) if !mod_name.is_empty() => format!("{mod_name} unbanned {target}"),
        _ => format!("{target} was unbanned"),
    }
}

/// A notice for a deleted message — only when AI moderation removed it (a manual
/// mod delete is left silent; the struck row alone conveys it). Names the flagged
/// rules when present, e.g. "a message was removed by auto-moderation (hate)".
fn deletion_notice(ev: &MessageDeletedEvent) -> Option<String> {
    if !ev.ai_moderated {
        return None;
    }
    if ev.violated_rules.is_empty() {
        Some("a message was removed by auto-moderation".to_string())
    } else {
        Some(format!(
            "a message was removed by auto-moderation ({})",
            ev.violated_rules.join(", ")
        ))
    }
}

/// "username subscribed for N months." (singular when N == 1).
fn sub_event_text(ev: &SubscriptionEvent) -> String {
    let months = ev.months.max(1);
    let unit = plural(months, "month", "months");
    format!("{} subscribed for {months} {unit}.", ev.username)
}

/// Condensed panel form of [`sub_event_text`]: "subscribed" for a first month,
/// "resubbed · N mo" after.
fn sub_event_details(ev: &SubscriptionEvent) -> EventDetails {
    let months = ev.months.max(1);
    let compact = if months > 1 {
        format!("resubbed · {months} mo")
    } else {
        "subscribed".to_string()
    };
    EventDetails {
        actor: Some(ev.username.clone()),
        compact: Some(compact),
        ..Default::default()
    }
}

/// Condensed panel form of [`gift_event_text`]. Kick sends the whole batch as
/// one event, so the recipients ride the announcement directly (no
/// per-recipient children to group).
fn gift_event_details(ev: &GiftedSubscriptionsEvent) -> EventDetails {
    let actor = Some(
        ev.gifter_username
            .clone()
            .unwrap_or_else(|| "An anonymous user".to_string()),
    );
    let n = ev.count();
    let mut compact = match ev.gifted_usernames.as_slice() {
        [single] if n == 1 => format!("gifted a sub to {single}"),
        _ => format!("gifted {n} subs"),
    };
    // The gifter's channel-lifetime gift count rides the same event.
    if ev.gifter_total > 0 {
        compact.push_str(&format!(
            " · {} total",
            bks_core::format_count(ev.gifter_total)
        ));
    }
    match ev.gifted_usernames.as_slice() {
        [_] if n == 1 => EventDetails {
            actor,
            compact: Some(compact),
            ..Default::default()
        },
        many => EventDetails {
            actor,
            compact: Some(compact),
            gift_count: Some(n as u32),
            recipients: many.to_vec(),
            ..Default::default()
        },
    }
}

/// Condensed panel form of [`kicks_event_text`]: "gifted GiftName · N Kicks".
fn kicks_event_details(ev: &KicksGiftedEvent) -> EventDetails {
    let n = ev.gift.amount;
    let compact = if ev.gift.name.is_empty() {
        format!("gifted {n} {}", plural(n, "Kick", "Kicks"))
    } else {
        format!(
            "gifted {} · {n} {}",
            ev.gift.name,
            plural(n, "Kick", "Kicks")
        )
    };
    EventDetails {
        actor: Some(ev.sender.username.clone()),
        compact: Some(compact),
        ..Default::default()
    }
}

/// Builds the chat-line [`Message`] for a resub's attached message, so it renders
/// under the sub text like a Twitch resub. The buffered text is the raw content,
/// parsed for inline `[emote:id:name]` markers via the shared builder; the author
/// carries no badges/color (the `ChatMessageSentEvent` sub frame doesn't send an
/// identity block), matching how a bare sub line looks.
fn sub_message(
    channel: &str,
    sub_badges: &[SubscriberBadge],
    pending: PendingSubMessage,
) -> Message {
    build_message(
        channel,
        sub_badges,
        KickChatMessage {
            id: format!(
                "kick-sub-{}-{}",
                pending.user_id,
                chrono::Utc::now().timestamp_millis()
            ),
            content: pending.text,
            created_at: None,
            sender: crate::builder::Sender {
                id: pending.user_id,
                username: pending.username,
                identity: crate::builder::Identity::default(),
            },
            metadata: None,
            thread_parent_id: None,
        },
    )
}

/// A `subscription_renewed` celebration (see [`renewal_months`]) as the same
/// `Event{Sub}` a `SubscriptionEvent` produces, with the shared text attached as
/// its chat line. Kick delivers most resubs this way — the chatter shares the
/// renewal later, Twitch-resub style — not as a `SubscriptionEvent` (verified
/// live). Unlike [`sub_message`], the line keeps the sender's badges and color.
pub(crate) fn sub_celebration_event(
    channel: &str,
    sub_badges: &[SubscriberBadge],
    chat: KickChatMessage,
    months: u64,
    historical: bool,
) -> ChatEvent {
    let ev = SubscriptionEvent {
        username: bks_core::normalize_username(&chat.sender.username).to_string(),
        months,
        custom_message: None,
    };
    let mut message = build_message(channel, sub_badges, chat);
    message.historical = historical;
    let timestamp = message.timestamp;
    let message = (!message.raw_text.trim().is_empty()).then(|| Arc::new(message));
    ChatEvent::Event(Box::new(bks_platform::EventPayload {
        platform: Platform::Kick,
        kind: EventKind::Sub,
        text: sub_event_text(&ev),
        timestamp,
        message,
        details: EventDetails {
            historical,
            ..sub_event_details(&ev)
        },
    }))
}

/// The chat line under a Kicks gift that carries a message, Twitch-cheer style.
/// The gift frame has only the sender's name color, no badges.
fn kicks_message(
    channel: &str,
    sub_badges: &[SubscriberBadge],
    ev: KicksGiftedEvent,
) -> Option<Arc<Message>> {
    let content = ev.message.filter(|m| !m.trim().is_empty())?;
    Some(Arc::new(build_message(
        channel,
        sub_badges,
        KickChatMessage {
            id: ev.gift_transaction_id,
            content,
            created_at: ev.created_at,
            sender: crate::builder::Sender {
                id: ev.sender.id,
                username: ev.sender.username,
                identity: crate::builder::Identity {
                    color: ev.sender.username_color,
                    ..Default::default()
                },
            },
            metadata: None,
            thread_parent_id: None,
        },
    )))
}

/// "gifter gifted N subscriptions to a, b, and c. They've gifted T in total."
/// `None` if the gift list is empty (nothing to show).
fn gift_event_text(ev: &GiftedSubscriptionsEvent) -> Option<String> {
    if ev.gifted_usernames.is_empty() {
        return None;
    }
    let gifter = ev.gifter_username.as_deref().unwrap_or("An anonymous user");
    let n = ev.count();
    let listed = ev.gifted_usernames.len();
    let subs = plural(n as u64, "subscription", "subscriptions");
    // A gift bomb would otherwise put every recipient in one chat row (Kick
    // sends the whole batch as one event) — name a few, count the rest. The
    // events panel's collapsed row still reveals the full list.
    let recipients = if n <= 3 && listed == n {
        join_names(&ev.gifted_usernames)
    } else {
        let named = listed.min(3);
        format!(
            "{}, and {} others",
            ev.gifted_usernames[..named].join(", "),
            n - named
        )
    };
    let mut text = format!("{gifter} gifted {n} {subs} to {recipients}.");
    if ev.gifter_total > 0 {
        let unit = plural(ev.gifter_total, "sub", "subs");
        text.push_str(&format!(
            " They've gifted {} {unit} in total.",
            ev.gifter_total
        ));
    }
    text.into()
}

/// "X hosted the stream with N viewers." (singular when N == 1).
fn host_event_text(ev: &StreamHostEvent) -> String {
    let n = ev.number_viewers;
    let unit = plural(n, "viewer", "viewers");
    format!("{} hosted the stream with {n} {unit}.", ev.host_username)
}

/// "X gifted GiftName (N Kicks)." (singular when N == 1).
fn kicks_event_text(ev: &KicksGiftedEvent) -> String {
    let n = ev.gift.amount;
    let unit = plural(n, "Kick", "Kicks");
    let gift = if ev.gift.name.is_empty() {
        "Kicks"
    } else {
        &ev.gift.name
    };
    format!("{} gifted {gift} ({n} {unit}).", ev.sender.username)
}

/// "X redeemed RewardTitle."
fn reward_event_text(ev: &RewardRedeemedEvent) -> String {
    let title = if ev.reward_title.is_empty() {
        "a reward"
    } else {
        &ev.reward_title
    };
    format!("{} redeemed {title}.", ev.username)
}

/// Joins names as "a", "a and b", or "a, b, and c" (Oxford comma).
fn join_names(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [a] => a.clone(),
        [a, b] => format!("{a} and {b}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(name: &str) -> KickUserRef {
        KickUserRef {
            username: name.into(),
        }
    }

    fn deleted(ai: bool, rules: &[&str]) -> MessageDeletedEvent {
        MessageDeletedEvent {
            message: MessageRef { id: "m1".into() },
            ai_moderated: ai,
            violated_rules: rules.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn deletion_notice_only_for_ai_with_rules() {
        assert_eq!(deletion_notice(&deleted(false, &[])), None);
        assert_eq!(
            deletion_notice(&deleted(true, &[])),
            Some("a message was removed by auto-moderation".to_string())
        );
        assert_eq!(
            deletion_notice(&deleted(true, &["hate", "spam"])),
            Some("a message was removed by auto-moderation (hate, spam)".to_string())
        );
    }

    #[test]
    fn ban_notice_with_moderator_and_duration() {
        let ev = UserBannedEvent {
            user: user("baduser"),
            banned_by: Some(user("modname")),
            permanent: false,
            duration: 90,
        };
        assert_eq!(ban_notice(&ev), "modname timed out baduser for 1h30m");
    }

    #[test]
    fn permanent_ban_with_moderator() {
        let ev = UserBannedEvent {
            user: user("baduser"),
            banned_by: Some(user("modname")),
            permanent: true,
            duration: 0,
        };
        assert_eq!(ban_notice(&ev), "modname permanently banned baduser");
    }

    #[test]
    fn ban_notice_without_moderator() {
        let ev = UserBannedEvent {
            user: user("baduser"),
            banned_by: None,
            permanent: false,
            duration: 10,
        };
        assert_eq!(ban_notice(&ev), "baduser was timed out for 10m");
    }

    #[test]
    fn unban_notice_with_and_without_moderator() {
        let with = UserUnbannedEvent {
            user: user("baduser"),
            unbanned_by: Some(user("modname")),
        };
        assert_eq!(unban_notice(&with), "modname unbanned baduser");
        let without = UserUnbannedEvent {
            user: user("baduser"),
            unbanned_by: None,
        };
        assert_eq!(unban_notice(&without), "baduser was unbanned");
    }

    #[test]
    fn subscription_text_singular_and_plural() {
        let one = SubscriptionEvent {
            username: "alice".into(),
            months: 1,
            custom_message: None,
        };
        assert_eq!(sub_event_text(&one), "alice subscribed for 1 month.");
        let many = SubscriptionEvent {
            username: "alice".into(),
            months: 6,
            custom_message: None,
        };
        assert_eq!(sub_event_text(&many), "alice subscribed for 6 months.");
    }

    #[test]
    fn renewal_celebration_becomes_sub_event_with_message() {
        // Trimmed from a live capture: a resub shared as a `celebration` chat message.
        let data = r##"{"id":"10a8a03d","chatroom_id":4338066,"content":"[emote:3007307:drb7h9] hi","type":"celebration","created_at":"2026-11-03T20:31:44+00:00","sender":{"id":5511631,"username":"lonewolf_x","slug":"lonewolf-x","identity":{"color":"#00CCB3","badges":[{"type":"subscriber","text":"Subscriber","count":32,"sort_order":9}]}},"metadata":{"celebration":{"id":"chceleb_01","type":"subscription_renewed","total_months":32,"created_at":"2026-11-03T20:18:00.498576Z"}}}"##;
        let chat: KickChatMessage = serde_json::from_str(data).unwrap();
        let months = renewal_months(chat.metadata.as_ref());
        assert_eq!(months, Some(32));
        let ChatEvent::Event(ev) = sub_celebration_event("drb7h", &[], chat, 32, false) else {
            panic!("expected an Event");
        };
        assert_eq!(ev.kind, EventKind::Sub);
        assert_eq!(ev.text, "lonewolf_x subscribed for 32 months.");
        assert_eq!(ev.details.compact.as_deref(), Some("resubbed · 32 mo"));
        let message = ev.message.expect("shared text attached");
        assert_eq!(message.raw_text, "[emote:3007307:drb7h9] hi");
        assert_eq!(message.author.badges.len(), 1);
        assert!(message.author.color.is_some());

        let plain: KickChatMessage = serde_json::from_str(
            r#"{"id":"m1","content":"hi","type":"message","sender":{"id":5,"username":"Bob"}}"#,
        )
        .unwrap();
        assert_eq!(renewal_months(plain.metadata.as_ref()), None);
    }

    #[test]
    fn chat_message_sent_carries_resub_message() {
        // The sibling frame Kick sends before a resub's SubscriptionEvent.
        let data = r#"{
            "message": {"action":"subscribe","optional_message":"[emote:42:KEKW] love it","months_subscribed":6},
            "user": {"id":123,"username":"Alice"}
        }"#;
        let ev: ChatMessageSentEvent = serde_json::from_str(data).unwrap();
        assert_eq!(ev.message.action.as_deref(), Some("subscribe"));
        assert_eq!(
            ev.message.optional_message.as_deref(),
            Some("[emote:42:KEKW] love it")
        );

        // The message we'd attach parses inline emotes like normal chat.
        let msg = sub_message(
            "chan",
            &[],
            PendingSubMessage {
                user_id: ev.user.id,
                username: ev.user.username,
                text: ev.message.optional_message.unwrap(),
                at: Instant::now(),
            },
        );
        assert_eq!(msg.author.display_name, "Alice");
        assert_eq!(msg.raw_text, "[emote:42:KEKW] love it");
        assert!(
            msg.elements
                .iter()
                .any(|e| matches!(e, bks_core::MessageElement::Emote(_)))
        );
    }

    #[test]
    fn chat_message_sent_ignores_non_sub_and_empty() {
        // A subscribe action with no message → nothing to buffer.
        let empty = r#"{"message":{"action":"subscribe","optional_message":null},"user":{"id":1,"username":"Bob"}}"#;
        let ev: ChatMessageSentEvent = serde_json::from_str(empty).unwrap();
        assert!(
            ev.message
                .optional_message
                .unwrap_or_default()
                .trim()
                .is_empty()
        );
    }

    #[test]
    fn gift_text_lists_recipients_and_total() {
        let ev = GiftedSubscriptionsEvent {
            gifter_username: Some("gifter".into()),
            gifted_usernames: vec!["a".into(), "b".into(), "c".into()],
            gifter_total: 10,
            ..Default::default()
        };
        assert_eq!(
            gift_event_text(&ev).unwrap(),
            "gifter gifted 3 subscriptions to a, b, and c. They've gifted 10 subs in total."
        );
    }

    #[test]
    fn gift_text_single_recipient_and_anonymous() {
        let ev = GiftedSubscriptionsEvent {
            gifter_username: None,
            gifted_usernames: vec!["a".into()],
            gifter_total: 0,
            ..Default::default()
        };
        assert_eq!(
            gift_event_text(&ev).unwrap(),
            "An anonymous user gifted 1 subscription to a."
        );
    }

    #[test]
    fn gift_text_caps_listed_recipients() {
        let ev = GiftedSubscriptionsEvent {
            gifter_username: Some("gifter".into()),
            gifted_usernames: vec!["a".into(), "b".into(), "c".into(), "d".into(), "e".into()],
            gifter_total: 0,
            ..Default::default()
        };
        assert_eq!(
            gift_event_text(&ev).unwrap(),
            "gifter gifted 5 subscriptions to a, b, c, and 2 others."
        );
    }

    #[test]
    fn gift_details_carry_batch_and_total() {
        let ev = GiftedSubscriptionsEvent {
            gifter_username: Some("gifter".into()),
            gifted_usernames: vec!["a".into(), "b".into(), "c".into()],
            gifter_total: 10,
            ..Default::default()
        };
        let details = gift_event_details(&ev);
        assert_eq!(details.actor.as_deref(), Some("gifter"));
        assert_eq!(details.compact.as_deref(), Some("gifted 3 subs · 10 total"));
        assert_eq!(details.gift_count, Some(3));
        assert_eq!(details.recipients, vec!["a", "b", "c"]);

        let single = GiftedSubscriptionsEvent {
            gifter_username: None,
            gifted_usernames: vec!["a".into()],
            gifter_total: 0,
            ..Default::default()
        };
        let details = gift_event_details(&single);
        assert_eq!(details.actor.as_deref(), Some("An anonymous user"));
        assert_eq!(details.compact.as_deref(), Some("gifted a sub to a"));
        assert_eq!(details.gift_count, None);
        assert!(details.recipients.is_empty());
    }

    fn gift_chunk(names: &[&str], index: u32) -> GiftedSubscriptionsEvent {
        serde_json::from_value(serde_json::json!({
            "gifter_username": "bomber",
            "gifted_usernames": names,
            "gifted_total": 5,
            "gifter_total": 40,
            "chunk_details": {"correlation_id": "c1", "chunk_index": index, "total_chunks": 2}
        }))
        .unwrap()
    }

    #[test]
    fn chunked_gift_batch_is_one_event() {
        let mut chunks = GiftChunks::default();
        assert!(chunks.add(gift_chunk(&["a", "b", "c"], 0)).is_none());
        assert!(chunks.deadline().is_some());
        let ev = chunks.add(gift_chunk(&["d", "e"], 1)).unwrap();
        assert!(chunks.deadline().is_none());
        assert_eq!(ev.gifted_usernames, ["a", "b", "c", "d", "e"]);
        assert_eq!(
            gift_event_text(&ev).unwrap(),
            "bomber gifted 5 subscriptions to a, b, c, and 2 others. They've gifted 40 subs in total."
        );
        assert_eq!(gift_event_details(&ev).gift_count, Some(5));
    }

    #[test]
    fn unchunked_gift_passes_straight_through() {
        // Live shape: a single gift carries `chunk_details: null`.
        let ev: GiftedSubscriptionsEvent = serde_json::from_str(
            r#"{"chatroom_id":1,"correlation_id":"x","gifted_usernames":["OwenUnU21"],"gifter_username":"Haziel_rmz6","gifted_total":1,"gifter_total":1,"chunk_details":null}"#,
        )
        .unwrap();
        let ev = GiftChunks::default().add(ev).unwrap();
        assert_eq!(
            gift_event_text(&ev).unwrap(),
            "Haziel_rmz6 gifted 1 subscription to OwenUnU21. They've gifted 1 sub in total."
        );
    }

    #[test]
    fn incomplete_gift_batch_is_shown_after_the_wait() {
        let mut chunks = GiftChunks::default();
        assert!(chunks.add(gift_chunk(&["a", "b", "c"], 0)).is_none());
        let now = tokio::time::Instant::now();
        assert!(chunks.take_stale(now).is_empty());
        let stale = chunks.take_stale(now + GIFT_CHUNK_WAIT);
        assert_eq!(stale.len(), 1);
        // The total still counts the chunk that never came.
        assert_eq!(
            gift_event_text(&stale[0]).unwrap(),
            "bomber gifted 5 subscriptions to a, b, c, and 2 others. They've gifted 40 subs in total."
        );
    }

    #[test]
    fn subscription_custom_message_is_parsed() {
        let ev: SubscriptionEvent = serde_json::from_str(
            r#"{"chatroom_id":5389830,"username":"MoneyLoveTone","months":1}"#,
        )
        .unwrap();
        assert_eq!(ev.custom_message, None);
        let ev: SubscriptionEvent = serde_json::from_str(
            r#"{"chatroom_id":1,"username":"a","months":3,"custom_message":"hi [emote:1:x]"}"#,
        )
        .unwrap();
        assert_eq!(ev.custom_message.as_deref(), Some("hi [emote:1:x]"));
    }

    #[test]
    fn gift_text_empty_is_none() {
        let ev = GiftedSubscriptionsEvent {
            gifter_username: Some("g".into()),
            gifted_usernames: vec![],
            gifter_total: 5,
            ..Default::default()
        };
        assert_eq!(gift_event_text(&ev), None);
    }

    #[test]
    fn host_text_singular_and_plural() {
        let one = StreamHostEvent {
            host_username: "raider".into(),
            number_viewers: 1,
        };
        assert_eq!(
            host_event_text(&one),
            "raider hosted the stream with 1 viewer."
        );
        let many = StreamHostEvent {
            host_username: "raider".into(),
            number_viewers: 50,
        };
        assert_eq!(
            host_event_text(&many),
            "raider hosted the stream with 50 viewers."
        );
    }

    #[test]
    fn kicks_text_names_gift_and_amount() {
        let ev: KicksGiftedEvent = serde_json::from_str(
            r#"{"sender":{"id":1,"username":"alice"},"gift":{"name":"Rocket","amount":100}}"#,
        )
        .unwrap();
        assert_eq!(kicks_event_text(&ev), "alice gifted Rocket (100 Kicks).");
        // A basic gift carries no message, so no chat line is attached.
        assert!(kicks_message("chan", &[], ev).is_none());
    }

    #[test]
    fn kicks_gift_message_becomes_chat_line() {
        // Trimmed from a live capture of a message-carrying (LEVEL_UP) gift.
        let data = r##"{"gift_transaction_id":"416c7512","message":"gg [emote:42:KEKW]","sender":{"id":8941000,"username":"Daalj","username_color":"#E9113C","profile_picture":"https://x/p.webp"},"gift":{"gift_id":"rage_quit","name":"Rage Quit","amount":500,"type":"LEVEL_UP","tier":"MID","character_limit":150,"pinned_time":600000000000},"created_at":"2026-11-03T20:28:38.145715556Z","expires_at":"2026-11-03T20:38:38.145715556Z"}"##;
        let ev: KicksGiftedEvent = serde_json::from_str(data).unwrap();
        assert_eq!(kicks_event_text(&ev), "Daalj gifted Rage Quit (500 Kicks).");
        let msg = kicks_message("chan", &[], ev).expect("message attached");
        assert_eq!(msg.id, "416c7512");
        assert_eq!(msg.raw_text, "gg [emote:42:KEKW]");
        assert_eq!(msg.author.display_name, "Daalj");
        assert!(msg.author.color.is_some());
    }

    #[test]
    fn reward_text_names_reward() {
        let ev = RewardRedeemedEvent {
            reward_title: "Hydrate".into(),
            username: "bob".into(),
        };
        assert_eq!(reward_event_text(&ev), "bob redeemed Hydrate.");
    }

    #[test]
    fn pinned_message_created_event_becomes_pin() {
        // Trimmed from a live capture of `App\Events\PinnedMessageCreatedEvent`
        // (the Pusher `data` string, already unwrapped).
        let data = r##"{
            "message": {
                "id": "a5941a21-b590-4c91-9e7d-b0d7472bf17b",
                "chatroom_id": 83425049,
                "content": "dsadsadas",
                "type": "message",
                "created_at": "2026-07-03T13:01:58+00:00",
                "sender": {
                    "id": 84907698,
                    "username": "alice",
                    "slug": "alice",
                    "identity": {"color": "#FFD899", "badges": [{"type":"broadcaster","text":"Broadcaster","sort_order":3}]}
                },
                "metadata": {"message_ref": "1783083718897"},
                "thread_parent_id": ""
            },
            "duration": "1200",
            "pinnedBy": {"id": 84907698, "username": "alice", "slug": "alice"}
        }"##;
        let pin: PinnedInfo = serde_json::from_str(data).unwrap();
        assert_eq!(pin.duration, 1200);
        let before = chrono::Utc::now();
        let ChatEvent::PinMessage {
            platform,
            pinned_by,
            message,
            ends_at,
        } = pin_event("alice", &[], pin, true)
        else {
            panic!("expected PinMessage");
        };
        assert_eq!(platform, Platform::Kick);
        assert_eq!(pinned_by, "alice");
        assert_eq!(message.id, "a5941a21-b590-4c91-9e7d-b0d7472bf17b");
        assert_eq!(message.author.display_name, "alice");
        assert_eq!(message.raw_text, "dsadsadas");
        // A live pin expires `duration` seconds from now.
        let ends_at = ends_at.expect("live pin has an expiry");
        assert!(ends_at >= before + chrono::Duration::seconds(1199));
        assert!(ends_at <= chrono::Utc::now() + chrono::Duration::seconds(1201));
    }

    #[test]
    fn seeded_pin_without_finish_time_has_no_expiry() {
        let data = r#"{"message": {"id": "m1", "content": "hi", "sender": {"id": 5, "username": "Bob"}}, "duration": 1200}"#;
        let pin: PinnedInfo = serde_json::from_str(data).unwrap();
        // Seed (`live: false`): duration alone gives no expiry (its start is unknown).
        let ChatEvent::PinMessage { ends_at, .. } = pin_event("chan", &[], pin, false) else {
            panic!("expected PinMessage");
        };
        assert_eq!(ends_at, None);
        // But an explicit finish time is honored.
        let data = r#"{"message": {"id": "m1", "content": "hi", "sender": {"id": 5, "username": "Bob"}}, "finish_at": "2026-07-03T14:00:00+00:00"}"#;
        let pin: PinnedInfo = serde_json::from_str(data).unwrap();
        let ChatEvent::PinMessage { ends_at, .. } = pin_event("chan", &[], pin, false) else {
            panic!("expected PinMessage");
        };
        assert_eq!(
            ends_at,
            bks_core::parse_rfc3339("2026-07-03T14:00:00+00:00")
        );
    }
}
