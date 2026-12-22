//! Converts a Kick `ChatMessageEvent` payload into a [`Message`].
//!
//! Kick sends emotes inline in the message text as `[emote:{id}:{name}]`
//! markers (id numeric, name the display text). We split the content on those
//! markers into alternating [`Text`] and [`Emote`] tokens, mirroring how the
//! Twitch builder splits on the native `emotes` tag.
//!
//! [`Text`]: MessageElement::Text
//! [`Emote`]: MessageElement::Emote

use bks_core::{Author, Badge, Color, Emote, Message, MessageElement, Platform, ReplyParent};
use chrono::Utc;
use serde::Deserialize;

use crate::api::SubscriberBadge;

/// `https://files.kick.com/emotes/{id}/fullsize` — Kick's emote CDN. Takes any
/// `Display` id so both the inline-parse (`&str`) and picker (`u64`) paths reuse it.
pub(crate) fn emote_url(id: impl std::fmt::Display) -> String {
    format!("https://files.kick.com/emotes/{id}/fullsize")
}

/// The `data` payload of a Kick `ChatMessageEvent` (already JSON-parsed).
#[derive(Deserialize)]
pub struct KickChatMessage {
    pub id: String,
    pub content: String,
    pub created_at: Option<String>,
    pub sender: Sender,
    /// Present on a reply: carries the message being replied to. The live socket
    /// sends this as an object; the `/history` endpoint serializes it as a JSON
    /// *string* (`"{\"message_ref\":…}"`) instead — [`metadata_object_only`]
    /// accepts only the object form and treats the string as absent (a faded/
    /// pinned history entry doesn't need reply context).
    #[serde(default, deserialize_with = "metadata_object_only")]
    pub metadata: Option<Metadata>,
    /// The **thread root** id — the message that started the thread this reply
    /// belongs to. Distinct from `metadata.original_message.id` (the *direct*
    /// parent replied to): Kick threads mirror Twitch's, so this groups a whole
    /// multi-level chain (empty string / absent on non-replies).
    #[serde(default)]
    pub thread_parent_id: Option<String>,
}

/// Deserializes `metadata` only when it's the object the live socket sends,
/// ignoring the JSON-string form `/history` uses (see [`KickChatMessage::metadata`]).
fn metadata_object_only<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Metadata>, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(match v {
        serde_json::Value::Object(_) => serde_json::from_value(v).ok(),
        _ => None,
    })
}

/// Extra chat-message data. For a reply, Kick nests the parent under
/// `original_sender` + `original_message`.
#[derive(Deserialize)]
pub struct Metadata {
    #[serde(default)]
    pub original_sender: Option<ReplyUser>,
    #[serde(default)]
    pub original_message: Option<ReplyMessage>,
    /// Present on a `type:"celebration"` message: a milestone the chatter
    /// shared, e.g. `{type:"subscription_renewed", total_months}`.
    #[serde(default)]
    pub celebration: Option<Celebration>,
}

#[derive(Deserialize)]
pub struct Celebration {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub total_months: u64,
}

/// The month count when `metadata` marks a shared resub (a `subscription_renewed`
/// celebration); `None` for every other message.
pub fn renewal_months(metadata: Option<&Metadata>) -> Option<u64> {
    metadata?
        .celebration
        .as_ref()
        .filter(|c| c.kind == "subscription_renewed")
        .map(|c| c.total_months)
}

#[derive(Deserialize)]
pub struct ReplyUser {
    pub username: String,
}

#[derive(Deserialize)]
pub struct ReplyMessage {
    /// Id of the parent message; lets the UI link the reply into a thread.
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub content: String,
}

#[derive(Deserialize)]
pub struct Sender {
    /// Kick numeric user id; remembered so moderation can target seen chatters
    /// without an extra channel-slug lookup.
    #[serde(default)]
    pub id: u64,
    pub username: String,
    #[serde(default)]
    pub identity: Identity,
}

#[derive(Deserialize, Default)]
pub struct Identity {
    /// `#RRGGBB`, may be empty.
    #[serde(default)]
    pub color: Option<String>,
    /// Inline badges Kick sends with each message (mod/vip/og/subscriber/...).
    /// These have no image url — we resolve them to a tier image (subscriber) or
    /// a bundled asset (the rest).
    #[serde(default)]
    pub badges: Vec<KickBadge>,
    /// Newer badge array that carries its own CDN `image_url` (e.g. the global
    /// "level" badge). Kept separate from `badges` since the shape differs.
    #[serde(default)]
    pub badges_v2: Vec<KickBadgeV2>,
}

#[derive(Deserialize)]
pub struct KickBadge {
    /// e.g. `subscriber`, `moderator`, `vip`, `og`, `founder`, `broadcaster`.
    #[serde(rename = "type")]
    pub badge_type: String,
    /// Subscriber tenure in months (only meaningful for `subscriber`).
    #[serde(default)]
    pub count: u64,
}

/// A `badges_v2` entry — a self-describing badge with its own CDN image (the
/// global "level" badge, the per-channel `kicks_gifter` tiers, event badges like
/// `rs_ags_blade`). We read its image straight off the event (no asset bundling
/// or channel resolution needed).
#[derive(Deserialize)]
pub struct KickBadgeV2 {
    /// e.g. `level`, `kicks_gifter`.
    #[serde(default)]
    pub name: String,
    /// The badge's CDN image, ready to render as-is.
    #[serde(default)]
    pub image_url: String,
    #[serde(default)]
    pub metadata: KickBadgeMetadata,
    /// Whether the chatter chose to display it: kick.com hides unselected ones
    /// (verified live against its chat). Absent = shown.
    #[serde(default)]
    pub selected: Option<bool>,
    #[serde(default)]
    pub sort_order: i64,
}

#[derive(Deserialize, Default)]
pub struct KickBadgeMetadata {
    /// The numeric level, shown in the tooltip as "Level N".
    #[serde(default)]
    pub level: u64,
}

/// Splits Kick message `content` into text runs and emotes on `[emote:id:name]`.
pub fn parse_content(content: &str, text_color: Option<Color>) -> Vec<MessageElement> {
    let mut elements = Vec::new();
    let mut rest = content;

    let push_text = |elements: &mut Vec<MessageElement>, s: &str| {
        if !s.is_empty() {
            elements.push(MessageElement::Text {
                text: s.to_string(),
                color: text_color,
            });
        }
    };

    while let Some(start) = rest.find("[emote:") {
        // Text before the marker.
        push_text(&mut elements, &rest[..start]);

        let after = &rest[start + "[emote:".len()..];
        // Marker is `id:name]`; bail out if it's malformed and keep it as text.
        let Some(close) = after.find(']') else {
            push_text(&mut elements, &rest[start..]);
            rest = "";
            break;
        };
        let inner = &after[..close];
        match inner.split_once(':') {
            Some((id, name)) if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) => {
                elements.push(MessageElement::Emote(std::sync::Arc::new(Emote {
                    url: emote_url(id),
                    id: id.to_string(),
                    name: name.to_string(),
                    animated: false,
                    tooltip: bks_core::EmoteTooltip::provider("Kick"),
                })));
            }
            // Unparseable marker: keep the raw text so nothing is lost.
            _ => push_text(
                &mut elements,
                &rest[start..start + "[emote:".len() + close + 1],
            ),
        }
        rest = &after[close + 1..];
    }
    push_text(&mut elements, rest);

    bks_core::mentionize(bks_core::linkify(elements))
}

/// Flattens parsed elements into human-readable text (replacing Kick's
/// `[emote:id:name]` markers with bare emote names) for plain-text fallbacks
/// like the OBS overlay or legacy reply previews.
fn plain_text_from_elements(elements: &[MessageElement]) -> String {
    let mut out = String::new();
    for el in elements {
        match el {
            MessageElement::Text { text, .. } => out.push_str(text),
            MessageElement::Emote(emote) => out.push_str(&emote.name),
            MessageElement::Gif(gif) => out.push_str(&gif.text),
            MessageElement::Mention { login } => {
                out.push('@');
                out.push_str(login);
            }
            MessageElement::Link(link) => out.push_str(link.display()),
        }
    }
    out
}

/// The subscriber badge image for `months` of tenure: the highest tier whose
/// `months` threshold the chatter meets. `None` if no tier qualifies.
fn subscriber_badge_url(badges: &[SubscriberBadge], months: u64) -> Option<&str> {
    badges
        .iter()
        .filter(|b| months >= b.months)
        .max_by_key(|b| b.months)
        .map(|b| b.src.as_str())
}

/// The hover-tooltip title for a Kick standard badge type.
/// Unknown types title-case the raw type as a sensible fallback
/// so a newly added Kick badge still gets a readable tooltip.
fn kick_badge_title(badge_type: &str) -> String {
    match badge_type {
        "bot" => "Bot",
        "broadcaster" => "Broadcaster",
        "founder" => "Founder",
        "moderator" => "Moderator",
        "og" => "OG",
        "sidekick" => "Sidekick",
        "staff" => "Staff",
        "sub_gifter" => "Sub Gifter",
        "trainwreckstv" => "TrainwrecksTV",
        "verified" => "Verified",
        "vip" => "VIP",
        other => return title_case(other),
    }
    .to_string()
}

/// Turns an `under_scored` or lowercase badge type into "Title Case" for the
/// fallback tooltip of an unmapped badge.
fn title_case(s: &str) -> String {
    s.split(['_', ' '])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Builds the chatter's full badge list from their identity. The displayed
/// `badges_v2` entries (each carries its own CDN image) come first in
/// `sort_order` — that matches Kick's own display order (level 1, kicks gifter 4
/// precede the inline subscriber/vip/... badges) — followed by the inline `badges`.
pub fn build_badges(
    identity: &Identity,
    sub_badges: &[SubscriberBadge],
) -> Vec<std::sync::Arc<Badge>> {
    let mut v2: Vec<&KickBadgeV2> = identity.badges_v2.iter().collect();
    v2.sort_by_key(|b| b.sort_order);
    let v2 = v2.into_iter().filter_map(v2_badge);
    // Kick sends inline badges with no image: subscriber badges get a per-tier
    // image (resolved here from the channel set); the rest keep an empty url for
    // the app to fill from bundled assets.
    let inline = identity.badges.iter().map(|b| {
        if b.badge_type == "subscriber" {
            // Include the month count Kick sends, e.g. "Subscriber (5 months)".
            let title = format!(
                "Subscriber ({} {})",
                b.count,
                bks_core::plural(b.count, "month", "months")
            );
            std::sync::Arc::new(Badge {
                id: format!("subscriber/{}", b.count),
                url: subscriber_badge_url(sub_badges, b.count)
                    .unwrap_or_default()
                    .to_string(),
                title: Some(title),
                info: None,
            })
        } else {
            std::sync::Arc::new(Badge {
                id: b.badge_type.clone(),
                url: String::new(),
                title: Some(kick_badge_title(&b.badge_type)),
                info: None,
            })
        }
    });
    v2.chain(inline).collect()
}

/// Converts a displayed `badges_v2` entry into a [`Badge`] with its CDN image.
/// The level badge reads "Level N"; others title-case their name
/// (`kicks_gifter` → "Kicks Gifter"). `None` for an unselected or imageless one.
fn v2_badge(b: &KickBadgeV2) -> Option<std::sync::Arc<Badge>> {
    if b.image_url.is_empty() || b.selected == Some(false) {
        return None;
    }
    let (id, title) = if b.name == "level" {
        (
            format!("level/{}", b.metadata.level),
            format!("Level {}", b.metadata.level),
        )
    } else {
        // The image distinguishes tiers of one badge (e.g. kicks gifter levels).
        let tier = b.image_url.rsplit('/').next().unwrap_or_default();
        (format!("{}/{tier}", b.name), title_case(&b.name))
    };
    Some(std::sync::Arc::new(Badge {
        id,
        url: b.image_url.clone(),
        title: Some(title),
        info: None,
    }))
}

/// Builds a platform-agnostic [`Message`] from a Kick chat payload. `sub_badges`
/// are the channel's per-tier subscriber badge images (from channel resolution);
/// they fill in the subscriber badge URL since Kick doesn't send it inline.
pub fn build_message(
    channel: &str,
    sub_badges: &[SubscriberBadge],
    msg: KickChatMessage,
) -> Message {
    let color = msg
        .sender
        .identity
        .color
        .as_deref()
        .filter(|c| !c.is_empty())
        .and_then(Color::from_hex);

    let timestamp = msg
        .created_at
        .as_deref()
        .and_then(bks_core::parse_rfc3339)
        .unwrap_or_else(Utc::now);

    let badges = build_badges(&msg.sender.identity, sub_badges);

    // Some Kick accounts (e.g. bots) carry a leading `@` in their username;
    // normalize it away so it doesn't leak into name-based matching or lookups.
    let username = bks_core::normalize_username(&msg.sender.username).to_string();
    let author = Author {
        login: username.to_lowercase(),
        display_name: username,
        color,
        badges,
        user_id: msg.sender.id.to_string(),
    };

    let elements = parse_content(&msg.content, None);

    // On a reply, Kick nests the *direct* parent under `metadata.original_*` and
    // carries a top-level `thread_parent_id`. ⚠️ That field is NOT a stable thread
    // root: past the first reply it only names the direct parent (verified from a
    // live 4-msg chain), so the app-side reconstruction ignores it and walks the
    // reliable `parent_id` links instead (see `bks_app::thread`). We still surface
    // it as `thread_root_id` (a best-effort hint) but nothing depends on it being
    // the true root. The body has no mention prefix, so `content` is what was typed.
    let thread_parent_id = msg.thread_parent_id.filter(|id| !id.is_empty());
    let reply = msg.metadata.and_then(|m| {
        let author = bks_core::normalize_username(&m.original_sender?.username).to_string();
        let (raw_content, parent_id) = m
            .original_message
            .map(|o| (o.content, o.id))
            .unwrap_or_default();
        let reply_elements = parse_content(&raw_content, None);
        let text = plain_text_from_elements(&reply_elements);
        Some(Box::new(ReplyParent {
            author,
            text,
            elements: reply_elements,
            // Best-effort hint only (see above); falls back to the direct parent.
            thread_root_id: thread_parent_id.or_else(|| parent_id.clone()),
            parent_id,
        }))
    });

    Message {
        id: msg.id,
        platform: Platform::Kick,
        channel: channel.to_string(),
        timestamp,
        author,
        raw_text: msg.content,
        elements,
        reply,
        first_message: false,
        highlighted: false,
        historical: false,
        is_action: false,
        returning_chatter: false,
        effect: None,
        reward_id: None,
        source: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(elements: &[MessageElement]) -> Vec<String> {
        elements
            .iter()
            .map(|e| match e {
                MessageElement::Text { text, .. } => format!("T:{text}"),
                MessageElement::Emote(em) => format!("E:{}:{}", em.name, em.id),
                _ => "?".into(),
            })
            .collect()
    }

    #[test]
    fn plain_text_is_one_run() {
        assert_eq!(
            kinds(&parse_content("hello world", None)),
            vec!["T:hello world"]
        );
    }

    #[test]
    fn splits_around_an_emote() {
        let els = parse_content("hi [emote:42:KEKW] there", None);
        assert_eq!(kinds(&els), vec!["T:hi ", "E:KEKW:42", "T: there"]);
        match &els[1] {
            MessageElement::Emote(e) => {
                assert_eq!(e.url, "https://files.kick.com/emotes/42/fullsize")
            }
            _ => panic!("expected emote"),
        }
    }

    #[test]
    fn handles_adjacent_emotes() {
        let els = parse_content("[emote:1:a][emote:2:b]", None);
        assert_eq!(kinds(&els), vec!["E:a:1", "E:b:2"]);
    }

    #[test]
    fn malformed_marker_kept_as_text() {
        let els = parse_content("oops [emote:nope", None);
        assert_eq!(kinds(&els), vec!["T:oops ", "T:[emote:nope"]);
    }

    #[test]
    fn badge_titles_match_friendly_names_with_fallback() {
        assert_eq!(kick_badge_title("moderator"), "Moderator");
        assert_eq!(kick_badge_title("vip"), "VIP");
        assert_eq!(kick_badge_title("og"), "OG");
        assert_eq!(kick_badge_title("sub_gifter"), "Sub Gifter");
        // An unmapped type title-cases its raw form so it still reads cleanly.
        assert_eq!(kick_badge_title("super_fan"), "Super Fan");
    }

    #[test]
    fn level_badge_from_v2_carries_cdn_image_and_title() {
        // Real-shape identity from xQc's chat: a `badges_v2` level badge (with its
        // own CDN image) plus an inline subscriber badge.
        let identity: Identity = serde_json::from_str(
            r##"{
                "color": "#1475E1",
                "badges": [{"type":"subscriber","text":"Subscriber","count":7,"sort_order":9}],
                "badges_v2": [{"name":"level","badge_type":"global","image_url":"https://ext.cdn.kick.com/chat/badges/35_abc.png","metadata":{"level":35},"selected":true,"sort_order":1}]
            }"##,
        )
        .unwrap();
        let badges = build_badges(
            &identity,
            &[SubscriberBadge {
                months: 0,
                src: "t0".into(),
            }],
        );
        // Level badge comes first, with its CDN image and "Level N" title.
        assert_eq!(badges[0].id, "level/35");
        assert_eq!(
            badges[0].url,
            "https://ext.cdn.kick.com/chat/badges/35_abc.png"
        );
        assert_eq!(badges[0].title.as_deref(), Some("Level 35"));
        // Followed by the inline subscriber badge.
        assert_eq!(badges[1].id, "subscriber/7");
        assert_eq!(badges[1].title.as_deref(), Some("Subscriber (7 months)"));
    }

    #[test]
    fn unselected_or_imageless_v2_badge_is_skipped() {
        let identity: Identity = serde_json::from_str(
            r#"{"badges_v2":[
                {"name":"level","image_url":"","metadata":{"level":3}},
                {"name":"level","image_url":"https://x/4.png","metadata":{"level":4},"selected":false}
            ]}"#,
        )
        .unwrap();
        assert!(build_badges(&identity, &[]).is_empty());
    }

    #[test]
    fn other_v2_badges_render_in_sort_order() {
        // Real shapes from a live capture: a channel kicks-gifter tier + level.
        let identity: Identity = serde_json::from_str(
            r#"{"badges_v2":[
                {"name":"kicks_gifter","badge_type":"channel","image_url":"https://content.kick.com/public/chat/badges/01a19acb.png","selected":true,"sort_order":4},
                {"name":"level","badge_type":"global","image_url":"https://x/34.png","metadata":{"level":34},"selected":true,"sort_order":1}
            ]}"#,
        )
        .unwrap();
        let badges = build_badges(&identity, &[]);
        assert_eq!(badges.len(), 2);
        assert_eq!(badges[0].id, "level/34");
        assert_eq!(badges[1].id, "kicks_gifter/01a19acb.png");
        assert_eq!(badges[1].title.as_deref(), Some("Kicks Gifter"));
    }

    #[test]
    fn reply_metadata_becomes_reply_parent() {
        let data = r#"{
            "id": "m1",
            "content": "agreed",
            "sender": { "id": 5, "username": "Bob" },
            "metadata": {
                "original_sender": { "username": "Alice" },
                "original_message": { "id": "m0", "content": "hot take" }
            }
        }"#;
        let chat: KickChatMessage = serde_json::from_str(data).unwrap();
        let msg = build_message("chan", &[], chat);
        let reply = msg.reply.expect("reply parent");
        assert_eq!(reply.author, "Alice");
        assert_eq!(reply.text, "hot take");
        assert_eq!(reply.parent_id.as_deref(), Some("m0"));
        // No `thread_parent_id` here → the direct parent id doubles as the root.
        assert_eq!(reply.thread_root_id.as_deref(), Some("m0"));
    }

    #[test]
    fn reply_metadata_parses_inline_kick_emotes() {
        let data = r#"{
            "id": "m2",
            "content": "haha",
            "sender": { "id": 6, "username": "alissa_199" },
            "metadata": {
                "original_sender": { "username": "WarRith" },
                "original_message": { "id": "m1", "content": "[emote:5747877:collectiblesdamn]" }
            }
        }"#;
        let chat: KickChatMessage = serde_json::from_str(data).unwrap();
        let msg = build_message("chan", &[], chat);
        let reply = msg.reply.expect("reply parent");
        assert_eq!(reply.author, "WarRith");
        assert_eq!(reply.text, "collectiblesdamn");
        assert_eq!(kinds(&reply.elements), vec!["E:collectiblesdamn:5747877"]);
    }

    #[test]
    fn reply_thread_root_differs_from_direct_parent() {
        // A real live-socket reply capture: `thread_parent_id` (thread root) is a
        // separate top-level field, distinct from `metadata.original_message.id`
        // (the direct parent) — so a multi-level chain groups by the root.
        let data = r#"{
            "id": "bb5b881b-a520-4d52-9137-dcc330c8dbc9",
            "chatroom_id": 83425049,
            "content": "cxzcasdas",
            "type": "reply",
            "sender": { "id": 84907698, "username": "trausi" },
            "metadata": {
                "original_sender": { "id": 40988309, "username": "u_got_ratted" },
                "original_message": { "id": "689e3a2d-4871-4404-b721-6193ca4ff828", "content": "czxczcx" },
                "message_ref": "1784116613579"
            },
            "thread_parent_id": "799ba788-0758-44ec-bc25-29780e955010"
        }"#;
        let chat: KickChatMessage = serde_json::from_str(data).unwrap();
        let msg = build_message("chan", &[], chat);
        let reply = msg.reply.expect("reply parent");
        assert_eq!(reply.author, "u_got_ratted");
        assert_eq!(
            reply.parent_id.as_deref(),
            Some("689e3a2d-4871-4404-b721-6193ca4ff828")
        );
        // The thread root comes from the top-level `thread_parent_id`, NOT the parent.
        assert_eq!(
            reply.thread_root_id.as_deref(),
            Some("799ba788-0758-44ec-bc25-29780e955010")
        );
    }

    #[test]
    fn empty_thread_parent_id_falls_back_to_parent() {
        // An empty `thread_parent_id` (Kick sends "" on some replies) must not
        // become the thread root — the direct parent id is used instead.
        let data = r#"{
            "id": "m1",
            "content": "agreed",
            "sender": { "id": 5, "username": "Bob" },
            "metadata": {
                "original_sender": { "username": "Alice" },
                "original_message": { "id": "m0", "content": "hot take" }
            },
            "thread_parent_id": ""
        }"#;
        let chat: KickChatMessage = serde_json::from_str(data).unwrap();
        let reply = build_message("chan", &[], chat)
            .reply
            .expect("reply parent");
        assert_eq!(reply.thread_root_id.as_deref(), Some("m0"));
    }

    #[test]
    fn plain_message_has_no_reply() {
        let data = r#"{"id":"m1","content":"hi","sender":{"id":5,"username":"Bob"}}"#;
        let chat: KickChatMessage = serde_json::from_str(data).unwrap();
        assert!(build_message("chan", &[], chat).reply.is_none());
    }

    #[test]
    fn author_handle_at_sign_is_stripped() {
        let data = r#"{"id":"m1","content":"hi","sender":{"id":5,"username":"@StreamElements"}}"#;
        let chat: KickChatMessage = serde_json::from_str(data).unwrap();
        let msg = build_message("chan", &[], chat);
        assert_eq!(msg.author.display_name, "StreamElements");
        assert_eq!(msg.author.login, "streamelements");
    }

    #[test]
    fn subscriber_badge_picks_highest_met_tier() {
        let tiers = vec![
            SubscriberBadge {
                months: 0,
                src: "t0".into(),
            },
            SubscriberBadge {
                months: 3,
                src: "t3".into(),
            },
            SubscriberBadge {
                months: 12,
                src: "t12".into(),
            },
        ];
        assert_eq!(subscriber_badge_url(&tiers, 1), Some("t0"));
        assert_eq!(subscriber_badge_url(&tiers, 5), Some("t3"));
        assert_eq!(subscriber_badge_url(&tiers, 99), Some("t12"));
        assert_eq!(subscriber_badge_url(&[], 5), None);
    }
}
