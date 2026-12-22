//! Twitch live-status polling and IRC + EventSub + PubSub + 3rd-party emote bridge.

use std::collections::VecDeque;
use std::sync::Arc;

use bks_emotes::EmoteRegistry;
use bks_platform::{ChatEvent, ChatSource, LastStream, LiveEvent};
use bks_twitch::{BadgeMap, EventsubAuth, TwitchSource};

use super::queues::{CosmeticsQueue, SourceQueue};
use super::runtime::runtime;
use super::seventv::SeventvLiveDriver;
use super::{LIVE_POLL_SECS, drain_while, load_emotes, providers, twitch_globals};
use crate::session::Session;
use crate::source_hub::{EventSink as Sink, SourceHub};

/// One live-status observation, compared across polls so a `Live` event is only
/// emitted on a change: (live, title, game, started_at, last_stream).
type LiveSnapshot = (
    bool,
    String,
    String,
    Option<chrono::DateTime<chrono::Utc>>,
    Option<LastStream>,
);

/// Polls Twitch live status (via IVR, anonymous) and emits a `Live` event on
/// every transition — including the first observation if the channel is live, so
/// opening a tab on an already-live stream still shows the notice.
pub(super) async fn poll_twitch_live(
    channel: String,
    tx: Sink,
    session: Session,
    hub: Arc<SourceHub>,
) {
    let mut previous: Option<LiveSnapshot> = None;
    let mut last_cache: Option<Option<LastStream>> = None;
    let mut last_cache_authed = false;
    let mut seeded = false;
    let mut live_seen = false;
    let mut triggered_by_push = false;
    while !tx.is_closed() {
        let snapshot: anyhow::Result<LiveSnapshot> = async {
            let status = bks_twitch::fetch_live_status(&channel).await?;
            if status.live {
                // Wait one poll so the Live event precedes its viewer-count seed.
                if live_seen && !seeded {
                    let auth = session.twitch_connect_auth().await.1;
                    let count = if let Some(auth) = auth.as_ref() {
                        match bks_twitch::fetch_viewer_count(&channel, Some(auth)).await {
                            Ok(Some(count)) => Some(count),
                            Ok(None) => status.viewers_count,
                            Err(err) => {
                                tracing::debug!(
                                    "twitch Helix viewer-count seed failed for {channel}: {err:#}"
                                );
                                status.viewers_count
                            }
                        }
                    } else {
                        status.viewers_count
                    };
                    if let Some(count) = count {
                        seeded = true;
                        let _ = tx
                            .send(ChatEvent::Viewers {
                                platform: bks_core::Platform::Twitch,
                                count: Some(count),
                            })
                            .await;
                    }
                }
                live_seen = true;
                last_cache = None;
                last_cache_authed = false;
            } else {
                seeded = false;
                live_seen = false;
                if last_cache.is_none() || !last_cache_authed {
                    let auth = session.twitch_connect_auth().await.1;
                    let needs_upgrade = !last_cache_authed && auth.is_some();
                    if last_cache.is_none() || needs_upgrade {
                        let from_helix = match (auth.as_ref(), status.user_id.as_deref()) {
                            (Some(auth), Some(user_id)) => {
                                last_cache_authed = true;
                                match bks_twitch::fetch_last_stream(user_id, auth).await {
                                    Ok(last) => last,
                                    Err(err) => {
                                        tracing::debug!(
                                            "twitch Helix last-stream fetch failed for {channel}: {err:#}"
                                        );
                                        None
                                    }
                                }
                            }
                            _ => None,
                        };
                        last_cache = Some(from_helix.or_else(|| {
                            status.last_started_at.map(|started_at| LastStream {
                                started_at,
                                ended_at: None,
                                title: status.last_title.clone(),
                                game: String::new(),
                            })
                        }));
                    }
                }
            }
            Ok((
                status.live,
                status.title,
                status.game,
                status.started_at,
                last_cache.clone().flatten(),
            ))
        }
        .await;
        let retry_fast = match snapshot {
            Ok(snapshot) if previous.as_ref() != Some(&snapshot) => {
                let (live, title, game, started_at, last_stream) = snapshot.clone();
                previous = Some(snapshot);
                if tx
                    .send(ChatEvent::Live(Box::new(LiveEvent {
                        platform: bks_core::Platform::Twitch,
                        historical: false,
                        live,
                        title,
                        game,
                        started_at,
                        last_stream,
                        link: None,
                    })))
                    .await
                    .is_err()
                {
                    break;
                }
                false
            }
            Ok(_) => triggered_by_push,
            Err(err) => {
                tracing::warn!("live-status check failed for Twitch: {err:#}");
                false
            }
        };
        let delay = std::time::Duration::from_secs(if retry_fast { 4 } else { LIVE_POLL_SECS });
        tokio::select! {
            _ = tokio::time::sleep(delay) => {
                triggered_by_push = false;
            }
            _ = hub.wait_live_refresh() => {
                triggered_by_push = true;
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
    }
}

/// Aborts its tasks on drop. Ties side feeds (the Hermes channel-point socket,
/// the EventSub moderator feed) to the IRC connection that spawned them: when
/// `run_twitch` returns (login swap, channel change, tab close), the guard drops
/// and the feeds' sockets close instead of lingering — a lingering feed plus the
/// replacement connection's fresh one would double every event. It also holds the
/// tab's shared-EventSub registration, so dropping the guard unregisters the
/// channel from the app-wide socket (freeing its subscription slots).
#[derive(Default)]
struct TaskGuard {
    tasks: Vec<tokio::task::JoinHandle<()>>,
    pubsub: Option<bks_twitch::PubsubRegistration>,
    eventsub: Option<bks_twitch::EventsubRegistration>,
}

impl TaskGuard {
    fn add(&mut self, handle: tokio::task::JoinHandle<()>) {
        self.tasks.push(handle);
    }

    fn set_pubsub(&mut self, reg: Option<bks_twitch::PubsubRegistration>) {
        self.pubsub = reg;
    }

    fn set_eventsub(&mut self, reg: Option<bks_twitch::EventsubRegistration>) {
        self.eventsub = reg;
    }
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        for handle in &self.tasks {
            handle.abort();
        }
        // Dropping `eventsub` (a Registration) sends the unregister command.
    }
}

/// Seeds Twitch channel state (pinned message, shared chat, poll, prediction,
/// creator goal, charity campaign) concurrently via `tokio::join!`.
/// Sends into `tx` (`run_twitch`'s side-feed channel) so seeded pins pass
/// through 3rd-party emote resolution before reaching the UI.
async fn seed_twitch_helix_state(
    auth: EventsubAuth,
    channel_id: String,
    channel_name: String,
    tx: bks_platform::ChatSink,
) {
    let pinned_fut = async {
        match bks_twitch::fetch_pinned_message(&auth, &channel_id, &channel_name).await {
            Ok(Some((message, pinned_by, ends_at))) => {
                let _ = tx
                    .send(ChatEvent::PinMessage {
                        platform: bks_core::Platform::Twitch,
                        pinned_by,
                        message: Arc::new(message),
                        ends_at,
                    })
                    .await;
            }
            Ok(None) => {}
            Err(err) => tracing::debug!("twitch pinned-message seed skipped: {err:#}"),
        }
    };
    let shared_chat_fut = async {
        match bks_twitch::fetch_shared_chat_session(&auth, &channel_id).await {
            Ok(opt) => {
                let _ = tx
                    .send(ChatEvent::Activity(Box::new(
                        bks_platform::ActivityUpdate {
                            platform: bks_core::Platform::Twitch,
                            slot: bks_platform::ActivitySlot::SharedChat,
                            activity: opt.map(bks_platform::StreamActivity::SharedChat),
                        },
                    )))
                    .await;
            }
            Err(err) => tracing::debug!("twitch shared-chat seed skipped: {err:#}"),
        }
    };
    let poll_fut = async {
        if !auth.wants_polls(&channel_id) {
            return;
        }
        match bks_twitch::fetch_active_poll(&auth, &channel_id).await {
            Ok(opt) => {
                let _ = tx
                    .send(ChatEvent::Activity(Box::new(
                        bks_platform::ActivityUpdate {
                            platform: bks_core::Platform::Twitch,
                            slot: bks_platform::ActivitySlot::Poll,
                            activity: opt.map(bks_platform::StreamActivity::Poll),
                        },
                    )))
                    .await;
            }
            Err(err) => tracing::debug!("twitch poll seed skipped: {err:#}"),
        }
    };
    let prediction_fut = async {
        if !auth.wants_predictions(&channel_id) {
            return;
        }
        match bks_twitch::fetch_active_prediction(&auth, &channel_id).await {
            Ok(opt) => {
                let _ = tx
                    .send(ChatEvent::Activity(Box::new(
                        bks_platform::ActivityUpdate {
                            platform: bks_core::Platform::Twitch,
                            slot: bks_platform::ActivitySlot::Prediction,
                            activity: opt.map(bks_platform::StreamActivity::Prediction),
                        },
                    )))
                    .await;
            }
            Err(err) => tracing::debug!("twitch prediction seed skipped: {err:#}"),
        }
    };
    let goal_fut = async {
        if !auth.wants_goals(&channel_id) {
            return;
        }
        match bks_twitch::fetch_creator_goal(&auth, &channel_id).await {
            Ok(opt) => {
                let _ = tx
                    .send(ChatEvent::Activity(Box::new(
                        bks_platform::ActivityUpdate {
                            platform: bks_core::Platform::Twitch,
                            slot: bks_platform::ActivitySlot::Goal,
                            activity: opt.map(bks_platform::StreamActivity::Goal),
                        },
                    )))
                    .await;
            }
            Err(err) => tracing::debug!("twitch goal seed skipped: {err:#}"),
        }
    };
    let charity_fut = async {
        if !auth.wants_charity(&channel_id) {
            return;
        }
        match bks_twitch::fetch_charity_campaign(&auth, &channel_id).await {
            Ok(opt) => {
                let _ = tx
                    .send(ChatEvent::Activity(Box::new(
                        bks_platform::ActivityUpdate {
                            platform: bks_core::Platform::Twitch,
                            slot: bks_platform::ActivitySlot::Charity,
                            activity: opt.map(bks_platform::StreamActivity::Charity),
                        },
                    )))
                    .await;
            }
            Err(err) => tracing::debug!("twitch charity seed skipped: {err:#}"),
        }
    };
    tokio::join!(
        pinned_fut,
        shared_chat_fut,
        poll_fut,
        prediction_fut,
        goal_fut,
        charity_fut
    );
}

/// Drives a Twitch connection (anonymous or authenticated), loading + applying
/// 3rd-party emotes and badges. Reused for the post-login re-join so authed
/// messages get the same processing. `eventsub` (present when logged in) powers
/// the moderator feed — rich moderation notices + AutoMod — spawned alongside
/// the channel-point feed once the channel id is known.
pub async fn run_twitch(
    source: Arc<TwitchSource>,
    channel: String,
    tx: Sink,
    eventsub: Option<EventsubAuth>,
) {
    let emote_providers = providers();
    // Globals are shared app-wide (loaded once); this registry only adds the
    // channel's own emotes on top.
    let mut registry = EmoteRegistry::with_globals(twitch_globals().await);
    let mut badges = BadgeMap::default();
    // Recent authors are deduplicated here; results are also process-cached.
    let mut cosmetics = CosmeticsQueue::new(tx.clone());
    let mut sources = SourceQueue::new(tx.clone());

    let mut stream = match source.join(&channel).await {
        Ok(stream) => stream,
        Err(err) => {
            let _ = tx
                .send(ChatEvent::Error(format!("twitch failed: {err:#}")))
                .await;
            return;
        }
    };

    // Reset mod status for this fresh connection; an anonymous (logged-out)
    // join sends no USERSTATE, so without this a stale "mod" flag could linger
    // across a logout. An authed join's USERSTATE re-asserts it immediately.
    // Same for the moderator-feed flag: the previous connection's EventSub task
    // is aborted (no chance to send its own `active: false`), so a fresh
    // connection starts from "off" and this connection's feed re-asserts it.
    let _ = tx
        .send(ChatEvent::ModStatus {
            platform: bks_core::Platform::Twitch,
            is_mod: false,
            is_broadcaster: false,
        })
        .await;
    let _ = tx
        .send(ChatEvent::ModFeed {
            platform: bks_core::Platform::Twitch,
            active: false,
        })
        .await;

    let mut side_feeds_started = false;
    let mut side_feeds = TaskGuard::default();
    let (side_tx, mut side_rx) = bks_platform::chat_channel();
    let mut channel_name = bks_core::channel_login(&channel);
    let mut history_done = false;
    let mut emotes_loaded = false;
    let mut cheermotes_loaded = false;
    let mut last_seen = chrono::Utc::now();
    let mut pending: VecDeque<ChatEvent> = VecDeque::new();
    let mut seventv = SeventvLiveDriver::new(bks_core::Platform::Twitch);

    loop {
        let (event, from_irc) = match pending.pop_front() {
            Some(ev) => (ev, true),
            None => tokio::select! {
                ev = stream.recv() => match ev {
                    Some(ev) => (ev, true),
                    None => break,
                },
                Some(ev) = side_rx.recv() => (ev, false),
                ev = seventv.next_event() => {
                    seventv.apply_event(ev, &mut registry, &[], &tx).await;
                    continue;
                }
            },
        };
        let forward = match event {
            ChatEvent::Channel(meta) => {
                channel_name = meta.name.clone();
                if !side_feeds_started {
                    side_feeds_started = true;
                    let topic_mask = eventsub
                        .as_ref()
                        .map_or(bks_twitch::PubsubRegistration::TOPICS_ALL, |auth| {
                            auth.pubsub_topic_mask(&meta.id)
                        });
                    side_feeds.set_pubsub(Some(bks_twitch::register_pubsub(
                        meta.id.clone(),
                        meta.name.clone(),
                        topic_mask,
                        side_tx.clone(),
                    )));
                    if let Some(auth) = eventsub.clone() {
                        side_feeds.set_eventsub(bks_twitch::register_eventsub(
                            auth.clone(),
                            meta.id.clone(),
                            side_tx.clone(),
                        ));
                        side_feeds.add(runtime().spawn(seed_twitch_helix_state(
                            auth,
                            meta.id.clone(),
                            meta.name.clone(),
                            side_tx.clone(),
                        )));
                    }
                }
                let need_emotes = !history_done || !emotes_loaded;
                let need_badges = !history_done || badges.is_empty();
                let need_cheermotes = !history_done || !cheermotes_loaded;
                let raw_history;
                let cheer_ok;
                {
                    let badge_fut = async {
                        if need_badges {
                            load_badges(&meta.name).await
                        } else {
                            None
                        }
                    };
                    let history_fut = async {
                        if history_done {
                            let now = chrono::Utc::now();
                            let gap_secs =
                                (now - last_seen).num_seconds().clamp(0, i64::MAX) as usize;
                            let limit = ((gap_secs + 1) * 10).min(HISTORY_LIMIT);
                            tokio::time::sleep(std::time::Duration::from_millis(jitter_ms())).await;
                            bks_twitch::fetch_gap(&meta.name, limit, last_seen, now).await
                        } else {
                            bks_twitch::fetch_recent(&meta.name, HISTORY_LIMIT).await
                        }
                    };
                    let emote_fut = async {
                        if need_emotes {
                            load_emotes(&mut registry, &emote_providers, &meta).await;
                        }
                    };
                    let cheer_fut = async {
                        if !need_cheermotes {
                            return false;
                        }
                        let Some(auth) = eventsub.as_ref() else {
                            return false;
                        };
                        match bks_twitch::load_cheermotes(auth, &meta.name, &meta.id).await {
                            Ok(()) => true,
                            Err(err) => {
                                tracing::warn!("failed to load Twitch cheermotes: {err:#}");
                                false
                            }
                        }
                    };
                    let (_, loaded_badges, h, c_ok) =
                        drain_while(&mut stream, &mut pending, async {
                            tokio::join!(emote_fut, badge_fut, history_fut, cheer_fut)
                        })
                        .await;
                    merge_badges(&mut badges, loaded_badges);
                    raw_history = h;
                    cheer_ok = c_ok;
                }
                if need_emotes {
                    emotes_loaded = true;
                }
                if cheer_ok {
                    cheermotes_loaded = true;
                }
                seventv.sync(&meta);
                if need_emotes {
                    let _ = tx
                        .send(ChatEvent::Emotes {
                            platform: bks_core::Platform::Twitch,
                            emotes: Arc::from(registry.emotes(&meta.name)),
                        })
                        .await;
                }
                history_done = true;
                last_seen = chrono::Utc::now();
                emit_history(
                    &meta.name,
                    &registry,
                    &badges,
                    raw_history,
                    &mut cosmetics,
                    &mut sources,
                    &tx,
                )
                .await;
                continue;
            }
            ChatEvent::Message(mut msg) => {
                resolve_message(Arc::make_mut(&mut msg), &registry, &badges);
                sources.enqueue(&msg);
                cosmetics.enqueue(&msg.author.user_id, msg.platform);
                ChatEvent::Message(msg)
            }
            ChatEvent::Event(ev) => {
                let resolved =
                    resolve_chat_event(&registry, &badges, &channel_name, ChatEvent::Event(ev));
                if let ChatEvent::Event(ev) = &resolved {
                    if let Some(source) = &ev.details.source {
                        sources.enqueue_id(ev.platform, &source.id);
                    }
                    if let Some(msg) = &ev.message {
                        sources.enqueue(msg);
                    }
                }
                resolved
            }
            other => resolve_chat_event(&registry, &badges, &channel_name, other),
        };
        if tx.send(forward).await.is_err() {
            break; // UI side dropped the receiver.
        }
        if from_irc {
            last_seen = chrono::Utc::now();
        }
    }
}

/// 0–100 ms of reconnect-fetch jitter (Chatterino does the same) without
/// pulling in a rand dep — clock nanos are plenty random for politeness.
fn jitter_ms() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    u64::from(nanos) % 100
}

fn resolve_chat_event(
    registry: &EmoteRegistry,
    badges: &BadgeMap,
    channel_name: &str,
    event: ChatEvent,
) -> ChatEvent {
    match event {
        ChatEvent::Message(mut msg) => {
            resolve_message(Arc::make_mut(&mut msg), registry, badges);
            ChatEvent::Message(msg)
        }
        ChatEvent::Event(mut ev) => {
            if let Some(msg) = &mut ev.message {
                let resolved = Arc::make_mut(msg);
                if resolved.channel.is_empty() {
                    resolved.channel = channel_name.to_string();
                }
                if ev.platform == bks_core::Platform::Twitch
                    && ev.kind == bks_platform::EventKind::Bits
                    && ev.details.bits.is_some()
                {
                    bks_twitch::resolve_cheermotes(resolved);
                }
                resolve_message(resolved, registry, badges);
            }
            ChatEvent::Event(ev)
        }
        ChatEvent::PinMessage {
            platform,
            pinned_by,
            mut message,
            ends_at,
        } => {
            let resolved = Arc::make_mut(&mut message);
            if resolved.channel.is_empty() {
                resolved.channel = channel_name.to_string();
            }
            resolve_message(resolved, registry, badges);
            ChatEvent::PinMessage {
                platform,
                pinned_by,
                message,
                ends_at,
            }
        }
        ChatEvent::Suspicious {
            platform,
            status,
            detail,
            mut message,
        } => {
            let resolved = Arc::make_mut(&mut message);
            if resolved.channel.is_empty() {
                resolved.channel = channel_name.to_string();
            }
            resolve_message(resolved, registry, badges);
            ChatEvent::Suspicious {
                platform,
                status,
                detail,
                message,
            }
        }
        other => other,
    }
}

fn resolve_message(msg: &mut bks_core::Message, registry: &EmoteRegistry, badges: &BadgeMap) {
    if !registry.is_empty() {
        msg.elements = registry.resolve_elements(&msg.channel, std::mem::take(&mut msg.elements));
        if let Some(reply) = msg.reply.as_deref_mut()
            && reply.elements.is_empty()
            && !reply.text.is_empty()
        {
            let resolved = registry.resolve_elements(
                &msg.channel,
                vec![bks_core::MessageElement::Text {
                    text: reply.text.clone(),
                    color: None,
                }],
            );
            if resolved
                .iter()
                .any(|el| matches!(el, bks_core::MessageElement::Emote(_)))
            {
                reply.elements = resolved;
            }
        }
    }
    resolve_badges(msg, badges);
}

const HISTORY_LIMIT: usize = 800;

async fn emit_history(
    channel: &str,
    registry: &EmoteRegistry,
    badges: &BadgeMap,
    raw_history: anyhow::Result<Vec<ChatEvent>>,
    cosmetics: &mut CosmeticsQueue,
    sources: &mut SourceQueue,
    tx: &Sink,
) {
    let events = match raw_history {
        Ok(events) => events,
        Err(err) => {
            tracing::warn!("failed to load Twitch history for {channel}: {err:#}");
            return;
        }
    };
    for event in events {
        let event = resolve_chat_event(registry, badges, channel, event);
        if let ChatEvent::Message(msg) = &event {
            cosmetics.enqueue(&msg.author.user_id, msg.platform);
            sources.enqueue(msg);
        } else if let ChatEvent::Event(ev) = &event {
            if let Some(source) = &ev.details.source {
                sources.enqueue_id(ev.platform, &source.id);
            }
            if let Some(msg) = &ev.message {
                sources.enqueue(msg);
            }
        }
        if tx.send(event).await.is_err() {
            break; // UI side dropped the receiver.
        }
    }
}

/// Replaces `current` with `candidate` only when `candidate` is `Some` and
/// non-empty, preserving previously loaded state across transient reconnect failures.
fn preserve_non_empty<T>(current: &mut T, candidate: Option<T>, is_empty: impl Fn(&T) -> bool) {
    if let Some(next) = candidate
        && !is_empty(&next)
    {
        *current = next;
    }
}

fn merge_badges(current: &mut BadgeMap, loaded: Option<BadgeMap>) {
    preserve_non_empty(current, loaded, BadgeMap::is_empty);
}

async fn load_badges(channel: &str) -> Option<BadgeMap> {
    let mut delay = std::time::Duration::from_millis(500);
    for attempt in 0..3 {
        match bks_twitch::fetch_badges(channel).await {
            Ok(map) => return Some(map),
            Err(err) if attempt < 2 => {
                tracing::debug!("Twitch badge load for {channel} failed, retrying: {err:#}");
                tokio::time::sleep(delay).await;
                delay *= 4;
            }
            Err(err) => {
                tracing::warn!("failed to load Twitch badges for {channel}: {err:#}");
            }
        }
    }
    None
}

fn resolve_badges(msg: &mut bks_core::Message, badges: &BadgeMap) {
    if msg.source.is_some() {
        return;
    }
    if badges.is_empty() {
        msg.author.badges.clear();
        return;
    }
    msg.author.badges = msg
        .author
        .badges
        .iter()
        .filter_map(|badge| badges.resolve_with_info(&badge.id, badge.info.as_deref()))
        .collect();
}

#[cfg(test)]
mod tests {
    use super::*;
    use bks_core::{Author, Emote, EmoteTooltip, Message, MessageElement, Platform};

    fn test_message(channel: &str, text: &str) -> Message {
        Message {
            id: "m1".into(),
            platform: Platform::Twitch,
            channel: channel.into(),
            timestamp: chrono::Utc::now(),
            author: Author::default(),
            raw_text: text.into(),
            elements: vec![MessageElement::Text {
                text: text.into(),
                color: None,
            }],
            reply: None,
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

    fn registry_with_channel_emote(channel: &str, name: &str) -> EmoteRegistry {
        let mut registry = EmoteRegistry::new();
        registry.insert_channel(
            channel,
            Emote {
                id: "e1".into(),
                name: name.into(),
                url: "https://cdn.7tv.app/emote/e1/2x.webp".into(),
                animated: false,
                tooltip: EmoteTooltip::provider("7TV"),
            },
        );
        registry
    }

    #[test]
    fn preserve_non_empty_keeps_loaded_badges_on_reconnect_failure() {
        let mut current = vec!["subscriber/12"];
        // Failed reconnect fetch (None) must not wipe existing entries.
        preserve_non_empty(&mut current, None, Vec::is_empty);
        assert_eq!(current, vec!["subscriber/12"]);

        // Empty fallback must not wipe existing entries.
        preserve_non_empty(&mut current, Some(Vec::new()), Vec::is_empty);
        assert_eq!(current, vec!["subscriber/12"]);

        // Fresh non-empty map replaces old entries.
        preserve_non_empty(&mut current, Some(vec!["moderator/1"]), Vec::is_empty);
        assert_eq!(current, vec!["moderator/1"]);
    }

    #[test]
    fn resolve_chat_event_resolves_third_party_emotes_on_pins_and_suspicious() {
        let registry = registry_with_channel_emote("streamer", "KEKW");
        let badges = BadgeMap::default();

        // PinMessage with empty channel gets channel_name filled and resolves 3rd-party emote.
        let pin = ChatEvent::PinMessage {
            platform: Platform::Twitch,
            pinned_by: "Mod".into(),
            message: Arc::new(test_message("", "hello KEKW")),
            ends_at: None,
        };
        let ChatEvent::PinMessage { message, .. } =
            resolve_chat_event(&registry, &badges, "streamer", pin)
        else {
            panic!("expected PinMessage");
        };
        assert_eq!(message.channel, "streamer");
        assert!(
            message
                .elements
                .iter()
                .any(|el| matches!(el, MessageElement::Emote(e) if e.name == "KEKW")),
            "expected KEKW emote in pinned message, got {:?}",
            message.elements
        );

        // Suspicious message resolves 3rd-party emotes as well.
        let suspicious = ChatEvent::Suspicious {
            platform: Platform::Twitch,
            status: bks_platform::SuspiciousStatus::Restricted,
            detail: "likely ban evader".into(),
            message: Arc::new(test_message("", "KEKW test")),
        };
        let ChatEvent::Suspicious { message, .. } =
            resolve_chat_event(&registry, &badges, "streamer", suspicious)
        else {
            panic!("expected Suspicious");
        };
        assert_eq!(message.channel, "streamer");
        assert!(
            message
                .elements
                .iter()
                .any(|el| matches!(el, MessageElement::Emote(e) if e.name == "KEKW")),
            "expected KEKW emote in suspicious message, got {:?}",
            message.elements
        );
    }
}
