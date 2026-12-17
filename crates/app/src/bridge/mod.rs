//! Bridges the tokio world (where the connectors live) to GPUI's executor.
//!
//! A single multi-threaded tokio runtime is kept alive for the program's
//! lifetime. Each connector drains its tokio stream and forwards events onto a
//! shared `smol` channel, which GPUI can await directly inside `cx.spawn`. The
//! tokio mpsc type never crosses into the UI.
//!
//! Twitch, Kick, YouTube, and TikTok run as independent tasks feeding the *same*
//! channel, so the UI shows one merged feed (each message tagged by its
//! platform).

mod kick;
mod queues;
mod runtime;
mod seventv;
mod tiktok;
mod twitch;
mod youtube;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use bks_emotes::{BttvProvider, EmoteProvider, EmoteRegistry, FfzProvider, SeventvProvider};
use bks_kick::KickSource;
use bks_platform::{ChannelMeta, ChatEvent};
use bks_youtube::YouTubeSource;

use crate::controller::Controller;
use crate::session::Session;
use crate::source_hub::{CloseSignal, DeliveredEvent, EventSink as Sink, SourceHub};

pub use runtime::runtime;
pub use twitch::run_twitch;

use runtime::spawn_connection;

/// How often to re-check a channel's live status (Chatterino's 30s).
pub(super) const LIVE_POLL_SECS: u64 = 30;

/// Connects one tab to its configured channels and returns the tab's chat-event
/// receiver, a [`Controller`] for sending/moderating, and a [`DonationHandle`]
/// managing any Streamlabs / StreamElements donation feeds attached to the tab.
/// Either channel may be empty (the empty platform is skipped). Login is shared
/// via `session`.
pub fn connect(
    session: Session,
    twitch_channel: &str,
    kick_channel: &str,
    youtube_channel: &str,
    tiktok_channel: &str,
    donation_tokens: crate::donations::DonationTokens,
) -> (
    smol::channel::Receiver<DeliveredEvent>,
    Controller,
    crate::donations::DonationHandle,
) {
    let (tx, rx) = smol::channel::bounded::<DeliveredEvent>(1024);
    let sink = Sink::Channel(tx.clone());
    let twitch = SourceKey::new(bks_core::Platform::Twitch, twitch_channel);
    let kick = SourceKey::new(bks_core::Platform::Kick, kick_channel);
    let youtube = SourceKey::new(bks_core::Platform::YouTube, youtube_channel);
    let tiktok = SourceKey::new(bks_core::Platform::TikTok, tiktok_channel);
    let primary_platform = if !twitch.channel.is_empty() {
        bks_core::Platform::Twitch
    } else if !kick.channel.is_empty() {
        bks_core::Platform::Kick
    } else if !youtube.channel.is_empty() {
        bks_core::Platform::YouTube
    } else if !tiktok.channel.is_empty() {
        bks_core::Platform::TikTok
    } else {
        bks_core::Platform::Twitch
    };
    let sources: Vec<_> = [&twitch, &kick, &youtube, &tiktok]
        .into_iter()
        .filter(|key| !key.channel.is_empty())
        .map(|key| shared_source(session.clone(), key.clone()))
        .collect();
    let producer = |platform| {
        sources
            .iter()
            .find(|source| source.key.platform == platform)
            .map(|source| &source.controller)
    };
    let donations = crate::donations::DonationHandle::start(
        runtime().handle().clone(),
        primary_platform,
        sink.clone(),
        donation_tokens,
    );
    let controller = Controller::new(
        session,
        sink.clone(),
        runtime().handle().clone(),
        twitch.channel,
        kick.channel,
    )
    .with_youtube_channel(youtube.channel)
    .with_sources(
        producer(bks_core::Platform::Twitch),
        producer(bks_core::Platform::Kick),
    );
    controller.start();
    for source in sources {
        spawn_connection(&sink, forward_source(source, tx.clone()));
    }
    (rx, controller, donations)
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct SourceKey {
    platform: bks_core::Platform,
    channel: String,
}

impl SourceKey {
    fn new(platform: bks_core::Platform, channel: &str) -> Self {
        let channel = canonical_channel(platform, channel);
        Self { platform, channel }
    }
}

/// Shared by the feed-model and source registries so their identity rules agree.
pub(crate) fn canonical_channel(platform: bks_core::Platform, channel: &str) -> String {
    use bks_core::Platform;
    match platform {
        Platform::Twitch | Platform::Kick => bks_core::channel_login(channel),
        Platform::TikTok => bks_core::normalize_tiktok_channel(channel)
            .unwrap_or_else(|| channel.trim().to_string()),
        Platform::YouTube => normalize_youtube(channel),
    }
}

fn normalize_youtube(channel: &str) -> String {
    let channel = channel.trim();
    if channel.is_empty() {
        return String::new();
    }
    // Video and UC channel ids are case-sensitive; handles are not.
    if let Some(video) = bks_youtube::extract_video_id(channel) {
        return format!("https://www.youtube.com/watch?v={video}");
    }
    let candidate = if channel.contains("://") {
        channel.to_string()
    } else {
        format!("https://{channel}")
    };
    if let Ok(url) = reqwest::Url::parse(&candidate)
        && matches!(
            url.host_str(),
            Some("youtube.com" | "www.youtube.com" | "m.youtube.com")
        )
    {
        let path = url.path().trim_end_matches('/');
        if let Some(handle) = path.strip_prefix("/@") {
            return format!(
                "@{}",
                handle.split('/').next().unwrap_or_default().to_lowercase()
            );
        }
        if let Some(id) = path.strip_prefix("/channel/") {
            return format!(
                "https://www.youtube.com/channel/{}",
                id.split('/').next().unwrap_or_default()
            );
        }
    }
    if channel.starts_with("UC") && channel.len() == 24 {
        return format!("https://www.youtube.com/channel/{channel}");
    }
    if !channel.contains('/') && !channel.contains(char::is_whitespace) {
        return format!("@{}", channel.trim_start_matches('@').to_lowercase());
    }
    channel.to_string()
}

/// Owns exactly one fully processed source, including polling and side feeds.
/// Relays hold the strong references; the registry cannot keep a closed channel
/// alive. Controllers share only its action state, not this lifetime guard.
struct SharedSource {
    key: SourceKey,
    login: tokio::sync::watch::Receiver<crate::session::LoginState>,
    controller: Controller,
    hub: Arc<SourceHub>,
    signal: Arc<CloseSignal>,
}

impl SharedSource {
    fn sink(&self) -> Sink {
        Sink::Hub {
            hub: Arc::clone(&self.hub),
            signal: Arc::clone(&self.signal),
        }
    }
}

impl Drop for SharedSource {
    fn drop(&mut self) {
        self.signal.close();
    }
}

fn shared_source(session: Session, key: SourceKey) -> Arc<SharedSource> {
    static SOURCES: OnceLock<Mutex<SourceRegistry>> = OnceLock::new();
    let mut sources = SOURCES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    get_source(&mut sources, session, key, start_source)
}

type SourceRegistry = HashMap<SourceKey, Vec<Weak<SharedSource>>>;

fn get_source(
    sources: &mut SourceRegistry,
    session: Session,
    key: SourceKey,
    start: impl FnOnce(Session, SourceKey) -> Arc<SharedSource>,
) -> Arc<SharedSource> {
    sources.retain(|_, entries| {
        entries.retain(|source| source.strong_count() != 0);
        !entries.is_empty()
    });
    let login = session.subscribe();
    if let Some(source) = sources
        .get(&key)
        .into_iter()
        .flatten()
        .filter_map(Weak::upgrade)
        .find(|source| source.login.same_channel(&login))
    {
        return source;
    }
    let source = start(session, key.clone());
    sources
        .entry(key)
        .or_default()
        .push(Arc::downgrade(&source));
    source
}

fn source_pipe(session: Session, key: SourceKey) -> Arc<SharedSource> {
    use bks_core::Platform;
    let hub = Arc::new(SourceHub::new());
    let signal = Arc::new(CloseSignal::default());
    let sink = Sink::Hub {
        hub: Arc::clone(&hub),
        signal: Arc::clone(&signal),
    };
    let controller = Controller::new(
        session.clone(),
        sink,
        runtime().handle().clone(),
        if key.platform == Platform::Twitch {
            key.channel.clone()
        } else {
            String::new()
        },
        if key.platform == Platform::Kick {
            key.channel.clone()
        } else {
            String::new()
        },
    );
    Arc::new(SharedSource {
        key,
        login: session.subscribe(),
        controller,
        hub,
        signal,
    })
}

fn start_source(session: Session, key: SourceKey) -> Arc<SharedSource> {
    use bks_core::Platform;
    let source = source_pipe(session.clone(), key);
    let key = &source.key;
    let tx = source.sink();
    let controller = &source.controller;
    match key.platform {
        Platform::Twitch => {
            controller.start();
            spawn_connection(
                &tx,
                twitch::poll_twitch_live(
                    key.channel.clone(),
                    tx.clone(),
                    session.clone(),
                    Arc::clone(&source.hub),
                ),
            );
        }
        Platform::Kick => {
            controller.start();
            spawn_connection(
                &tx,
                kick::poll_kick_viewers(key.channel.clone(), tx.clone()),
            );
            spawn_connection(
                &tx,
                kick::run_kick(
                    Arc::new(KickSource::new()),
                    key.channel.clone(),
                    tx.clone(),
                    controller.clone(),
                ),
            );
        }
        Platform::YouTube => spawn_connection(
            &tx,
            youtube::run_youtube(
                Arc::new(YouTubeSource::new()),
                key.channel.clone(),
                tx.clone(),
                session.clone(),
            ),
        ),
        Platform::TikTok => {
            spawn_connection(&tx, tiktok::run_tiktok(key.channel.clone(), tx.clone()))
        }
    }
    source
}

async fn forward_source(source: Arc<SharedSource>, tx: smol::channel::Sender<DeliveredEvent>) {
    let mut subscription = source.hub.subscribe(0);
    let mut joining = true;
    loop {
        for event in subscription.seed.drain(..) {
            let delivered_ev = DeliveredEvent {
                event: Arc::clone(&event.event),
                historical: joining,
            };
            if tx.send(delivered_ev).await.is_err() {
                return;
            }
        }
        joining = false;
        let mut delivered = subscription.through;
        loop {
            match subscription.events.recv().await {
                Ok(event) => {
                    let delivered_ev = DeliveredEvent {
                        event: Arc::clone(&event.event),
                        historical: false,
                    };
                    if tx.send(delivered_ev).await.is_err() {
                        return;
                    }
                    delivered = event.sequence;
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(count)) => {
                    let notice = format!(
                        "{}: this feed fell behind by {count} updates; restoring recent chat and channel state",
                        source.key.channel
                    );
                    if tx
                        .send(DeliveredEvent::live(ChatEvent::Error(notice)))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    subscription = source.hub.subscribe(delivered);
                    break;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    }
}

/// Drives `fut` to completion while continuously draining `stream` into
/// `pending` (capped to avoid unbounded growth) so slow join/reconnect HTTP
/// fetches never backpressure shared connector sockets.
pub(super) async fn drain_while<T>(
    stream: &mut bks_platform::ChatStream,
    pending: &mut VecDeque<ChatEvent>,
    fut: impl std::future::Future<Output = T>,
) -> T {
    const MAX_PENDING_LIVE: usize = 2048;
    tokio::pin!(fut);
    let mut stream_open = true;
    loop {
        tokio::select! {
            res = &mut fut => return res,
            ev = stream.recv(), if stream_open => match ev {
                Some(ev) => {
                    if pending.len() >= MAX_PENDING_LIVE {
                        pending.pop_front();
                    }
                    pending.push_back(ev);
                }
                None => stream_open = false,
            }
        }
    }
}

/// Adds any emotes in `msg` not already in `seen` to `set` (deduped by name).
/// Returns whether anything new was added (so the caller knows to re-emit).
pub(super) fn harvest_emotes(
    msg: &bks_core::Message,
    set: &mut Vec<Arc<bks_core::Emote>>,
    seen: &mut HashSet<String>,
) -> bool {
    let mut added = false;
    for element in &msg.elements {
        if let bks_core::MessageElement::Emote(emote) = element
            && emote.tooltip.provider != "7TV"
            && seen.insert(emote.name.clone())
        {
            set.push(Arc::clone(emote));
            added = true;
        }
    }
    added
}

/// Sends a platform's current emote set to the UI for its picker tab.
pub(super) async fn emit_emotes(
    platform: bks_core::Platform,
    emotes: Arc<[Arc<bks_core::Emote>]>,
    tx: &Sink,
) {
    let _ = tx.send(ChatEvent::Emotes { platform, emotes }).await;
}

pub(super) fn merge_picker_emotes(
    registry: &EmoteRegistry,
    channel: &str,
    native: &[Arc<bks_core::Emote>],
) -> Arc<[Arc<bks_core::Emote>]> {
    if native.is_empty() {
        return Arc::from(registry.emotes(channel));
    }
    let mut out = registry.emotes(channel);
    let mut seen: HashSet<String> = out.iter().map(|e| e.name.clone()).collect();
    for emote in native {
        if seen.insert(emote.name.clone()) {
            out.push(Arc::clone(emote));
        }
    }
    Arc::from(out)
}

/// The 3rd-party emote providers for Twitch, in priority order (earlier wins
/// name collisions): FFZ, then BTTV, then 7TV.
pub(super) fn providers() -> Vec<Box<dyn EmoteProvider>> {
    vec![
        Box::new(FfzProvider::new()),
        Box::new(BttvProvider::new()),
        Box::new(SeventvProvider::new()),
    ]
}

/// The 3rd-party emote providers for Kick (7TV `/users/kick/`).
pub(super) fn kick_providers() -> Vec<Box<dyn EmoteProvider>> {
    vec![Box::new(SeventvProvider::for_kick())]
}

/// The 3rd-party emote providers for YouTube (7TV `/users/youtube/`).
pub(super) fn youtube_providers() -> Vec<Box<dyn EmoteProvider>> {
    vec![Box::new(SeventvProvider::for_youtube())]
}

type GlobalMap = Arc<bks_emotes::EmoteMap>;

/// Returns a cached global emote set, retrying on future calls if a transient
/// startup network failure previously yielded an empty map.
async fn cached_globals(
    cache: &tokio::sync::Mutex<Option<GlobalMap>>,
    build: impl FnOnce() -> Vec<Box<dyn EmoteProvider>>,
) -> GlobalMap {
    let mut slot = cache.lock().await;
    if let Some(map) = slot.as_ref() {
        return map.clone();
    }
    let map = load_globals(build()).await;
    if !map.is_empty() {
        *slot = Some(map.clone());
    }
    map
}

/// Returns the shared Twitch global set (FFZ + BTTV + 7TV), loaded once on
/// first successful fetch.
pub(super) async fn twitch_globals() -> GlobalMap {
    static CACHE: tokio::sync::Mutex<Option<GlobalMap>> = tokio::sync::Mutex::const_new(None);
    cached_globals(&CACHE, providers).await
}

/// Returns the shared 7TV-only global set used by both Kick and YouTube
/// (deduplicated into one in-memory `GlobalMap`).
pub(super) async fn seventv_globals() -> GlobalMap {
    static CACHE: tokio::sync::Mutex<Option<GlobalMap>> = tokio::sync::Mutex::const_new(None);
    cached_globals(&CACHE, || vec![Box::new(SeventvProvider::new())]).await
}

async fn load_globals(providers: Vec<Box<dyn EmoteProvider>>) -> GlobalMap {
    let mut registry = EmoteRegistry::new();
    registry.load_globals(&providers).await;
    registry.globals()
}

pub(super) async fn load_emotes(
    registry: &mut EmoteRegistry,
    providers: &[Box<dyn EmoteProvider>],
    meta: &ChannelMeta,
) {
    let loaded = registry
        .load_providers(providers, &meta.name, &meta.id)
        .await;
    tracing::info!(
        "emotes loaded for {} ({loaded}/{} providers)",
        meta.name,
        providers.len()
    );
}

#[cfg(test)]
mod shared_source_tests {
    use super::*;
    use bks_core::{Author, Message, Platform};
    use bks_platform::{AutoModHeldEvent, EventPayload};

    fn message(index: usize) -> ChatEvent {
        ChatEvent::Message(Arc::new(Message {
            id: index.to_string(),
            platform: Platform::Twitch,
            channel: "fixture".into(),
            timestamp: chrono::DateTime::from_timestamp(index as i64, 0).unwrap(),
            author: Author::default(),
            raw_text: index.to_string(),
            elements: vec![],
            reply: None,
            first_message: false,
            highlighted: false,
            historical: false,
            is_action: false,
            returning_chatter: false,
            effect: None,
            reward_id: None,
            source: None,
        }))
    }

    // Poll only when the test permits delivery, so overflowing the broadcast
    // receiver never depends on executor timing or a sleeping UI thread.
    fn drain_relay<F: std::future::Future<Output = ()>>(
        relay: &mut std::pin::Pin<Box<F>>,
        rx: &smol::channel::Receiver<DeliveredEvent>,
    ) -> Vec<DeliveredEvent> {
        let mut events = Vec::new();
        let mut cx = std::task::Context::from_waker(futures::task::noop_waker_ref());
        loop {
            assert!(std::future::Future::poll(relay.as_mut(), &mut cx).is_pending());
            let before = events.len();
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
            if before == events.len() {
                return events;
            }
        }
    }

    #[gpui::test]
    fn lag_recovery_retains_recent_live_rows_in_a_full_model(cx: &mut gpui::TestAppContext) {
        use crate::chatview::Row;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = rt.enter();
        let session = Session::for_test();
        let model =
            cx.update(|cx| crate::channel_store::register_for_test(session.clone(), "fixture", cx));
        let source = source_pipe(session, SourceKey::new(Platform::Twitch, "fixture"));
        let (tx, rx) = smol::channel::bounded(16);
        source.hub.publish(message(0));
        let mut relay = Box::pin(forward_source(source.clone(), tx));
        let seed = drain_relay(&mut relay, &rx);
        assert!(seed[0].historical);
        cx.update(|cx| {
            model.update(cx, |model, cx| {
                for event in seed {
                    model.push(event, cx);
                }
            })
        });

        let mut live = Vec::new();
        for index in 1..=crate::MAX_ROWS {
            source.hub.publish(message(index));
            live.extend(drain_relay(&mut relay, &rx));
        }
        cx.update(|cx| {
            model.update(cx, |model, cx| {
                for event in live {
                    model.push(event, cx);
                }
                assert_eq!(model.rows.len(), crate::MAX_ROWS);
                assert!(model.rows.iter().all(|row| matches!(
                    row,
                    Row::Message {
                        historical: false,
                        ..
                    }
                )));
            })
        });

        // Stop polling the real relay until the 2048-entry broadcast overflows.
        let last_message = crate::MAX_ROWS + 4096;
        for index in crate::MAX_ROWS + 1..=last_message {
            source.hub.publish(message(index));
        }
        source.hub.publish(ChatEvent::Event(Box::new(EventPayload {
            platform: Platform::Twitch,
            kind: bks_platform::EventKind::Sub,
            text: "recovered subscription".into(),
            timestamp: chrono::DateTime::from_timestamp(last_message as i64 + 1, 0).unwrap(),
            message: None,
            details: bks_platform::EventDetails::default(),
        })));
        let recovered = drain_relay(&mut relay, &rx);
        assert!(
            matches!(recovered[0].event.as_ref(), ChatEvent::Error(text) if text.contains("fell behind"))
        );
        assert_eq!(recovered.len(), 1001);
        cx.update(|cx| {
            model.update(cx, |model, cx| {
                for event in recovered {
                    model.push(event, cx);
                }
                assert_eq!(model.rows.len(), crate::MAX_ROWS);
                let ids: Vec<_> = model
                    .rows
                    .iter()
                    .filter_map(|row| match row {
                        Row::Message { msg, historical } => {
                            assert!(!historical);
                            Some(msg.id.parse::<usize>().unwrap())
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(ids, (last_message - 998..=last_message).collect::<Vec<_>>());
                assert!(matches!(
                    model.rows.back(),
                    Some(Row::Event {
                        historical: false,
                        ..
                    })
                ));
                assert_eq!(
                    model.events.len(),
                    1,
                    "recovered public event must reach the live panel"
                );
            })
        });
    }

    #[gpui::test]
    fn initial_automod_replay_is_silent_but_live_holds_notify(cx: &mut gpui::TestAppContext) {
        use crate::channel_store::ChannelEvent;
        use crate::chatview::Row;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = rt.enter();
        let session = Session::for_test();
        let model =
            cx.update(|cx| crate::channel_store::register_for_test(session.clone(), "fixture", cx));
        let activity = std::rc::Rc::new(std::cell::Cell::new(0));
        let _subscription = cx.update(|cx| {
            let activity = activity.clone();
            cx.subscribe(&model, move |_, event: &ChannelEvent, _| {
                if matches!(
                    event,
                    ChannelEvent::Appended {
                        historical: false,
                        ..
                    }
                ) {
                    activity.set(activity.get() + 1);
                }
            })
        });
        let source = source_pipe(session, SourceKey::new(Platform::Twitch, "fixture"));
        let held = |id: &str| {
            ChatEvent::AutoModHeld(Box::new(AutoModHeldEvent {
                platform: Platform::Twitch,
                historical: false,
                message_id: id.into(),
                user: "viewer".into(),
                text: "held message".into(),
                reason: "blocked term".into(),
                timestamp: chrono::Utc::now(),
            }))
        };
        source.hub.publish(held("old"));
        source.hub.publish(ChatEvent::AutoModResolved {
            platform: Platform::Twitch,
            message_id: "old".into(),
            status: bks_platform::AutoModStatus::Denied,
            moderator: "moderator".into(),
        });
        let (tx, rx) = smol::channel::bounded(16);
        let mut relay = Box::pin(forward_source(source.clone(), tx));
        let seed = drain_relay(&mut relay, &rx);
        cx.update(|cx| {
            model.update(cx, |model, cx| {
                for event in seed {
                    model.push(event, cx);
                }
                assert!(matches!(
                    &model.rows[0],
                    Row::AutoMod {
                        historical: true,
                        resolved: Some(_),
                        ..
                    }
                ));
            })
        });
        assert_eq!(activity.get(), 0, "resolved join backlog must stay silent");

        source.hub.publish(held("live"));
        let live = drain_relay(&mut relay, &rx);
        cx.update(|cx| {
            model.update(cx, |model, cx| {
                for event in live {
                    model.push(event, cx);
                }
                assert!(matches!(
                    model.rows.back(),
                    Some(Row::AutoMod {
                        historical: false,
                        resolved: None,
                        ..
                    })
                ));
            })
        });
        assert_eq!(activity.get(), 1, "a new hold must still mark activity");
    }

    #[test]
    fn channel_keys_normalize_aliases_without_lowercasing_video_ids() {
        assert!(
            SourceKey::new(Platform::Twitch, " #Example ")
                == SourceKey::new(Platform::Twitch, "example")
        );
        assert!(
            SourceKey::new(Platform::Kick, "EXAMPLE") == SourceKey::new(Platform::Kick, "example")
        );
        assert!(
            SourceKey::new(Platform::TikTok, "https://www.tiktok.com/@Example/live")
                == SourceKey::new(Platform::TikTok, "example")
        );
        assert!(
            SourceKey::new(Platform::YouTube, "https://www.youtube.com/@Example/live")
                == SourceKey::new(Platform::YouTube, "@example")
        );
        assert!(
            SourceKey::new(Platform::YouTube, "https://youtu.be/AbCdEfGhI01?t=2")
                == SourceKey::new(Platform::YouTube, "AbCdEfGhI01")
        );
        assert!(
            SourceKey::new(Platform::YouTube, "AbCdEfGhI01")
                != SourceKey::new(Platform::YouTube, "abcdefghI01")
        );
        assert!(
            SourceKey::new(Platform::Twitch, "example")
                != SourceKey::new(Platform::Kick, "example")
        );
        assert_ne!(
            crate::channel_store::ChannelKey::new("", "", "AbCdEfGhI01", ""),
            crate::channel_store::ChannelKey::new("", "", "abcdefghI01", "")
        );
        assert_eq!(
            crate::channel_store::ChannelKey::new("", "", "AbCdEfGhI01", ""),
            crate::channel_store::ChannelKey::new("", "", "https://youtu.be/AbCdEfGhI01", "")
        );
    }

    #[tokio::test]
    async fn overlapping_feeds_share_sources_and_last_subscriber_closes_them() {
        let mut sources = SourceRegistry::new();
        let session = Session::for_test();
        let kick = get_source(
            &mut sources,
            session.clone(),
            SourceKey::new(Platform::Kick, "Example"),
            source_pipe,
        );
        let merged_kick = get_source(
            &mut sources,
            session.clone(),
            SourceKey::new(Platform::Kick, "#example"),
            |_, _| panic!("reopened existing Kick producer"),
        );
        let twitch = get_source(
            &mut sources,
            session.clone(),
            SourceKey::new(Platform::Twitch, "example"),
            source_pipe,
        );
        assert!(Arc::ptr_eq(&kick, &merged_kick));
        assert!(!Arc::ptr_eq(&kick, &twitch));
        let signal = Arc::clone(&kick.signal);
        drop(kick);
        assert!(!signal.is_closed());
        drop(merged_kick);
        assert!(signal.is_closed());
        let reopened = get_source(
            &mut sources,
            session,
            SourceKey::new(Platform::Kick, "example"),
            source_pipe,
        );
        assert!(!reopened.signal.is_closed());
        assert_eq!(sources.len(), 2);
    }

    #[tokio::test]
    async fn separate_login_sessions_never_share_authenticated_sources() {
        let mut sources = SourceRegistry::new();
        let first_session = Session::for_test();
        let second_session = Session::for_test();
        let key = SourceKey::new(Platform::Twitch, "example");
        let first = get_source(
            &mut sources,
            first_session.clone(),
            key.clone(),
            source_pipe,
        );
        let second = get_source(&mut sources, second_session, key.clone(), source_pipe);
        assert!(!Arc::ptr_eq(&first, &second));
        let again = get_source(&mut sources, first_session, key, |_, _| {
            panic!("lost first session's source")
        });
        assert!(Arc::ptr_eq(&first, &again));
    }

    #[tokio::test]
    async fn drain_while_buffers_stream_events_without_stalling_future() {
        let (tx, mut stream) = bks_platform::chat_channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let producer = tokio::spawn(async move {
            tx.send(ChatEvent::Notice("msg-1".into())).await.unwrap();
            tx.send(ChatEvent::Notice("msg-2".into())).await.unwrap();
            // Wait until both messages have been drained by `drain_while`.
            while !tx.is_closed() && tx.capacity() < tx.max_capacity() {
                tokio::task::yield_now().await;
            }
            let _ = done_tx.send(42);
        });
        let mut pending = VecDeque::new();
        let result = drain_while(
            &mut stream,
            &mut pending,
            async move { done_rx.await.unwrap() },
        )
        .await;
        producer.await.unwrap();
        assert_eq!(result, 42);
        assert_eq!(pending.len(), 2);
    }
}
