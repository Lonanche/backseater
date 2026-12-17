//! Bridges the tokio world (where the connectors live) to GPUI's executor.
//!
//! A single multi-threaded tokio runtime is kept alive for the program's
//! lifetime. Each connector drains its tokio stream and forwards events onto a
//! shared `smol` channel, which GPUI can await directly inside `cx.spawn`. The
//! tokio mpsc type never crosses into the UI.
//!
//! Twitch and Kick run as independent tasks feeding the *same* channel, so the
//! UI shows one merged feed (each message tagged by its platform). Adding
//! another platform = spawn one more task here.
//!
//! This is also where 3rd-party emotes are resolved: on the `Channel` event we
//! load every configured [`EmoteProvider`], then rewrite each later message's
//! text runs. Twitch gets 7TV + BTTV + FFZ; Kick gets 7TV (and also sends its
//! native emotes inline, already parsed before they reach here). Adding another
//! provider is pushing it into `providers()`/`kick_providers()`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use bks_emotes::{BttvProvider, EmoteProvider, EmoteRegistry, FfzProvider, SeventvProvider};
use bks_kick::KickSource;
use bks_platform::{ChannelMeta, ChatEvent, ChatSource, CosmeticsEvent, LastStream, LiveEvent};
use bks_tiktok::TikTokSource;
use bks_twitch::{BadgeMap, EventsubAuth, TwitchSource};
use bks_youtube::YouTubeSource;
use tokio::runtime::Runtime;

use crate::controller::Controller;
use crate::session::Session;
use crate::source_hub::{CloseSignal, DeliveredEvent, EventSink as Sink, SourceHub};

/// The shared multi-threaded tokio runtime (one for the whole app).
pub fn runtime() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 6))
            .unwrap_or(4);
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(threads)
            .enable_all()
            .build()
            .expect("failed to build tokio runtime")
    })
}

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
    let mut sources = SOURCES.get_or_init(Mutex::default).lock().unwrap();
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
                poll_twitch_live(
                    key.channel.clone(),
                    tx.clone(),
                    session.clone(),
                    Arc::clone(&source.hub),
                ),
            );
        }
        Platform::Kick => {
            controller.start();
            spawn_connection(&tx, poll_kick_viewers(key.channel.clone(), tx.clone()));
            spawn_connection(
                &tx,
                run_kick(
                    Arc::new(KickSource::new()),
                    key.channel.clone(),
                    tx.clone(),
                    controller.clone(),
                ),
            );
        }
        Platform::YouTube => spawn_connection(
            &tx,
            run_youtube(
                Arc::new(YouTubeSource::new()),
                key.channel.clone(),
                tx.clone(),
                session.clone(),
            ),
        ),
        Platform::TikTok => spawn_connection(&tx, run_tiktok(key.channel.clone(), tx.clone())),
    }
    source
}

async fn forward_source(source: Arc<SharedSource>, tx: smol::channel::Sender<DeliveredEvent>) {
    let mut subscription = source.hub.subscribe(0);
    let mut joining = true;
    loop {
        for event in subscription.seed.drain(..) {
            // Only the initial seed predates this feed. Recovery fills a live
            // gap and must retain ordering, alerts, and the events-panel entry.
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

fn spawn_connection(tx: &Sink, work: impl std::future::Future<Output = ()> + Send + 'static) {
    let tx = tx.clone();
    runtime().spawn(async move {
        tokio::select! {
            _ = tx.closed() => {},
            _ = work => {},
        }
    });
}

/// How often to re-check a channel's live status (Chatterino's 30s).
const LIVE_POLL_SECS: u64 = 30;
/// The Kick viewer-count poll's slower cadence while the channel is offline —
/// going live is push-based (Pusher), so only the first *count* waits this long.
const KICK_OFFLINE_POLL_SECS: u64 = 120;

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
async fn poll_twitch_live(channel: String, tx: Sink, session: Session, hub: Arc<SourceHub>) {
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

/// Polls Kick's concurrent viewer count every [`LIVE_POLL_SECS`], emitting a
/// `Viewers` event on a change. Only the *count* is polled — Kick's live/offline
/// transitions stay push-based (Pusher) — because Kick has no viewer-count push
/// event. `Ok(None)` (offline) clears the count; a failed request keeps the
/// previous one.
async fn poll_kick_viewers(channel: String, tx: Sink) {
    let mut prev: Option<Option<u64>> = None;
    loop {
        if tx.is_closed() {
            break;
        }
        // Back off while offline: most Kick tabs are offline channels most of
        // the day, and the live *transition* arrives instantly via Pusher —
        // only the count (which the transition can't carry) waits for the next
        // slower tick. A failed request keeps the previous state and cadence.
        let mut offline = matches!(prev, Some(None));
        match bks_kick::fetch_viewer_count(&channel).await {
            Ok(count) => {
                offline = count.is_none();
                if prev != Some(count) {
                    prev = Some(count);
                    let event = ChatEvent::Viewers {
                        platform: bks_core::Platform::Kick,
                        count,
                    };
                    if tx.send(event).await.is_err() {
                        break;
                    }
                }
            }
            Err(err) => {
                tracing::warn!("kick viewer-count check failed for {channel}: {err:#}");
            }
        }
        let secs = if offline {
            KICK_OFFLINE_POLL_SECS
        } else {
            LIVE_POLL_SECS
        };
        tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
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

    // Channel-point redemptions ride a separate WebSocket (Hermes), not IRC —
    // and the EventSub moderator feed a third. Both are spawned once, when the
    // IRC connection hands over the channel id (via the `Channel` event) — they
    // need the numeric id to subscribe. The connector reconnects internally, so
    // `Channel` can arrive again; the full backlog is fetched only on the first
    // one, later ones gap-fill the disconnect window. The guard aborts the side
    // feeds when this connection ends, so a re-join doesn't stack duplicates.
    let mut side_feeds_started = false;
    let mut side_feeds = TaskGuard::default();
    let mut history_done = false;
    // When the last event arrived — the `after` bound for a reconnect gap-fill
    // (`Channel` re-arriving with `history_done` set means the connector
    // reconnected; everything since this instant was missed).
    let mut last_seen = chrono::Utc::now();
    // Live events drained from `stream` while initial/reconnect HTTP fetches
    // (emotes, badges, history, cheermotes) run — keeps `stream` moving so a
    // busy channel can never backpressure `irc_manager`'s app-wide socket.
    let mut pending: std::collections::VecDeque<ChatEvent> = std::collections::VecDeque::new();
    let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel::<bks_emotes::EmoteSetDelta>(64);
    let mut seventv_live: Option<SeventvLiveState> = None;

    loop {
        let event = match pending.pop_front() {
            Some(ev) => ev,
            None => tokio::select! {
                ev = stream.recv() => match ev {
                    Some(ev) => ev,
                    None => break,
                },
                delta = delta_rx.recv() => {
                    if let (Some(delta), Some(live)) = (delta, seventv_live.as_mut()) {
                        handle_seventv_delta(
                            bks_core::Platform::Twitch,
                            live,
                            &mut registry,
                            &[],
                            delta,
                            &tx,
                        )
                        .await;
                    }
                    continue;
                }
                reload = poll_seventv_reload(&mut seventv_live) => {
                    if let Some(live) = seventv_live.as_mut() {
                        live.pending_reload = None;
                        if let Some(res) = reload {
                            apply_seventv_set_reload(
                                bks_core::Platform::Twitch,
                                live,
                                &mut registry,
                                &[],
                                res,
                                &tx,
                            )
                            .await;
                        }
                    }
                    continue;
                }
            },
        };
        let forward = match event {
            // Channel identity isn't shown in chat; use it to load 3rd-party
            // emotes + badge images, start the channel-point feed, then carry on
            // (the load status is logged, not shown in chat).
            ChatEvent::Channel(meta) => {
                if !side_feeds_started {
                    side_feeds_started = true;
                    spawn_pubsub(meta.id.clone(), tx.clone(), &mut side_feeds);
                    // The feed itself checks the token's scopes (logging the
                    // "/login again" hint when they're missing) and whether the
                    // user actually moderates this channel.
                    if let Some(auth) = eventsub.clone() {
                        spawn_eventsub(auth, meta.id.clone(), tx.clone(), &mut side_feeds);
                    }
                    // Seed the pinned banner with the channel's current pin. The
                    // Helix lookup is moderator-gated, so it only runs when logged
                    // in; a 403 (not a mod there) just means no seed — pins that
                    // happen while connected still arrive anonymously via Hermes.
                    if let Some(auth) = eventsub.clone() {
                        let (tx, channel_id) = (tx.clone(), meta.id.clone());
                        side_feeds.add(runtime().spawn(async move {
                            match bks_twitch::fetch_pinned_message(&auth, &channel_id).await {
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
                                Err(err) => {
                                    tracing::debug!("twitch pinned-message seed skipped: {err:#}")
                                }
                            }
                            match bks_twitch::fetch_shared_chat_session(&auth, &channel_id).await {
                                Ok(opt) => {
                                    let _ = tx
                                        .send(ChatEvent::Activity(Box::new(
                                            bks_platform::ActivityUpdate {
                                                platform: bks_core::Platform::Twitch,
                                                slot: bks_platform::ActivitySlot::SharedChat,
                                                activity: opt
                                                    .map(bks_platform::StreamActivity::SharedChat),
                                            },
                                        )))
                                        .await;
                                }
                                Err(err) => {
                                    tracing::debug!("twitch shared-chat seed skipped: {err:#}")
                                }
                            }
                            if auth.wants_polls(&channel_id) {
                                match bks_twitch::fetch_active_poll(&auth, &channel_id).await {
                                    Ok(opt) => {
                                        let _ = tx
                                            .send(ChatEvent::Activity(Box::new(
                                                bks_platform::ActivityUpdate {
                                                    platform: bks_core::Platform::Twitch,
                                                    slot: bks_platform::ActivitySlot::Poll,
                                                    activity: opt
                                                        .map(bks_platform::StreamActivity::Poll),
                                                },
                                            )))
                                            .await;
                                    }
                                    Err(err) => {
                                        tracing::debug!("twitch poll seed skipped: {err:#}")
                                    }
                                }
                            }
                            if auth.wants_predictions(&channel_id) {
                                match bks_twitch::fetch_active_prediction(&auth, &channel_id).await
                                {
                                    Ok(opt) => {
                                        let _ = tx
                                            .send(ChatEvent::Activity(Box::new(
                                                bks_platform::ActivityUpdate {
                                                    platform: bks_core::Platform::Twitch,
                                                    slot: bks_platform::ActivitySlot::Prediction,
                                                    activity: opt.map(
                                                        bks_platform::StreamActivity::Prediction,
                                                    ),
                                                },
                                            )))
                                            .await;
                                    }
                                    Err(err) => {
                                        tracing::debug!("twitch prediction seed skipped: {err:#}")
                                    }
                                }
                            }
                            if auth.wants_goals(&channel_id) {
                                match bks_twitch::fetch_creator_goal(&auth, &channel_id).await {
                                    Ok(opt) => {
                                        let _ = tx
                                            .send(ChatEvent::Activity(Box::new(
                                                bks_platform::ActivityUpdate {
                                                    platform: bks_core::Platform::Twitch,
                                                    slot: bks_platform::ActivitySlot::Goal,
                                                    activity: opt
                                                        .map(bks_platform::StreamActivity::Goal),
                                                },
                                            )))
                                            .await;
                                    }
                                    Err(err) => {
                                        tracing::debug!("twitch goal seed skipped: {err:#}")
                                    }
                                }
                            }
                            if auth.wants_charity(&channel_id) {
                                match bks_twitch::fetch_charity_campaign(&auth, &channel_id).await {
                                    Ok(opt) => {
                                        let _ = tx
                                            .send(ChatEvent::Activity(Box::new(
                                                bks_platform::ActivityUpdate {
                                                    platform: bks_core::Platform::Twitch,
                                                    slot: bks_platform::ActivitySlot::Charity,
                                                    activity: opt
                                                        .map(bks_platform::StreamActivity::Charity),
                                                },
                                            )))
                                            .await;
                                    }
                                    Err(err) => {
                                        tracing::debug!("twitch charity seed skipped: {err:#}")
                                    }
                                }
                            }
                        }));
                    }
                }
                // Emotes, badges, and the raw history backlog are independent
                // network fetches; run them concurrently while continuing to
                // drain `stream` into `pending` so `irc_manager`'s shared socket
                // never stalls on a busy channel during join/reconnect.
                let raw_history;
                {
                    let badge_fut = load_badges(&meta.name);
                    let history_fut = async {
                        if history_done {
                            // Reconnect: gap-fill just the disconnect window
                            // (Chatterino's `after`/`before` + limit scaling),
                            // parsed as *live* — missed messages should feed
                            // mentions/events/unread like they arrived on time.
                            // The store's row-key dedupe eats any overlap. A
                            // small jitter spreads a reconnect storm's requests
                            // (many channels rejoin at once) off one instant.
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
                    let emote_fut = load_emotes(&mut registry, &emote_providers, &meta);
                    let cheer_fut = async {
                        if let Some(auth) = eventsub.as_ref()
                            && let Err(err) =
                                bks_twitch::load_cheermotes(auth, &meta.name, &meta.id).await
                        {
                            tracing::warn!("failed to load Twitch cheermotes: {err:#}");
                        }
                    };
                    let load_all =
                        async { tokio::join!(emote_fut, badge_fut, history_fut, cheer_fut) };
                    tokio::pin!(load_all);
                    const MAX_PENDING_LIVE: usize = 2048;
                    let mut stream_open = true;
                    let (_, b, h, _) = loop {
                        tokio::select! {
                            res = &mut load_all => break res,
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
                    };
                    badges = b;
                    raw_history = h;
                }
                // Hand the loaded emotes to the UI for the picker's Twitch tab
                // (text-only — they aren't shown in chat).
                let st_meta = SeventvProvider::new().cached_channel_meta(&meta.id);
                sync_seventv_live(&mut seventv_live, &meta, st_meta, &delta_tx);
                let _ = tx
                    .send(ChatEvent::Emotes {
                        platform: bks_core::Platform::Twitch,
                        emotes: Arc::from(registry.emotes(&meta.name)),
                    })
                    .await;
                // Resolve + emit the backlog (or the reconnect gap-fill) now
                // that emotes/badges are ready, oldest-first, before any live
                // message (the stream is drained one event at a time).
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
                let resolved = resolve_chat_event(&registry, &badges, ChatEvent::Event(ev));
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
            // A sub/resub's attached message (and everything else) is resolved the
            // same way as the history backlog.
            other => resolve_chat_event(&registry, &badges, other),
        };
        if tx.send(forward).await.is_err() {
            break; // UI side dropped the receiver.
        }
        last_seen = chrono::Utc::now();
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

/// Applies 3rd-party emote/badge resolution to a chat event the same way for the
/// live stream and the history backlog, so the two never drift: a chat `Message`
/// gets emotes + badges, and so does an `Event`'s attached sub message (it's a
/// full `Message` too, resolved against its own `msg.channel`). Everything else
/// passes through. (The live loop handles `Channel` and cosmetics separately
/// before calling this.)
fn resolve_chat_event(registry: &EmoteRegistry, badges: &BadgeMap, event: ChatEvent) -> ChatEvent {
    match event {
        ChatEvent::Message(mut msg) => {
            resolve_message(Arc::make_mut(&mut msg), registry, badges);
            ChatEvent::Message(msg)
        }
        ChatEvent::Event(mut ev) => {
            if let Some(msg) = &mut ev.message {
                let resolved = Arc::make_mut(msg);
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
        // A pinned message renders like a chat line in the banner, so it gets
        // the same emote/badge resolution.
        ChatEvent::PinMessage {
            platform,
            pinned_by,
            mut message,
            ends_at,
        } => {
            resolve_message(Arc::make_mut(&mut message), registry, badges);
            ChatEvent::PinMessage {
                platform,
                pinned_by,
                message,
                ends_at,
            }
        }
        other => other,
    }
}

// Smaller than the model's cosmetic retention budget, so it cannot suppress a
// returning author's lookup after the model has evicted their styling.
const MAX_SEEN_COSMETICS: usize = 1024;

/// Bounded, deduplicated cosmetic lookups that never block the chat reader.
struct CosmeticsQueue {
    tx: tokio::sync::mpsc::Sender<(String, bks_core::Platform)>,
    seen: std::collections::HashSet<String>,
    order: std::collections::VecDeque<(std::time::Instant, String)>,
    task: tokio::task::JoinHandle<()>,
}

impl CosmeticsQueue {
    fn new(sink: Sink) -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<(String, bks_core::Platform)>(1024);
        let task = runtime().spawn(async move {
            let mut jobs = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = sink.closed() => break,
                    Some(_) = jobs.join_next(), if !jobs.is_empty() => {},
                    request = rx.recv(), if jobs.len() < 8 => {
                        let Some((user_id, platform)) = request else { break };
                        let sink = sink.clone();
                        jobs.spawn(async move {
                            let cosmetics = bks_emotes::resolve_cosmetics(&user_id).await;
                            if !cosmetics.is_empty() {
                                let _ = sink
                                    .send(ChatEvent::Cosmetics(Box::new(CosmeticsEvent {
                                        platform,
                                        user_id,
                                        paint: cosmetics.paint,
                                        badge: cosmetics.badge,
                                    })))
                                    .await;
                            }
                        });
                    }
                }
            }
        });
        Self {
            tx,
            seen: Default::default(),
            order: Default::default(),
            task,
        }
    }

    fn enqueue(&mut self, id: &str, platform: bks_core::Platform) {
        if !bks_emotes::paints_enabled() || id.is_empty() {
            return;
        }
        let now = std::time::Instant::now();
        while self
            .order
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) >= bks_emotes::COSMETICS_TTL)
        {
            let (_, id) = self.order.pop_front().unwrap();
            self.seen.remove(&id);
        }
        if self.seen.contains(id) {
            return;
        }
        // Never stall chat for optional cosmetics. A full queue leaves the user
        // eligible for another attempt the next time they speak.
        if self.tx.try_send((id.to_owned(), platform)).is_err() {
            return;
        }
        if self.order.len() == MAX_SEEN_COSMETICS {
            let (_, old) = self.order.pop_front().unwrap();
            self.seen.remove(&old);
        }
        self.seen.insert(id.to_owned());
        self.order.push_back((now, id.to_owned()));
    }
}

impl Drop for CosmeticsQueue {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Background loads of shared-chat source channels (avatar + badge set).
/// Relayed messages are forwarded immediately; when a source finishes loading
/// a `SourceResolved` tells the UI to re-render that channel's rows. The load
/// itself is shared process-wide, so tabs on the same session fetch it once.
struct SourceQueue {
    sink: Sink,
    pending: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl SourceQueue {
    fn new(sink: Sink) -> Self {
        Self {
            sink,
            pending: Default::default(),
            tasks: Vec::new(),
        }
    }

    fn enqueue(&mut self, msg: &bks_core::Message) {
        if let Some(source) = &msg.source {
            self.enqueue_id(msg.platform, &source.id);
        }
    }

    fn enqueue_id(&mut self, platform: bks_core::Platform, source_id: &str) {
        if source_id.is_empty() || bks_twitch::shared_source(source_id).is_some() {
            return;
        }
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if !pending.insert(source_id.to_string()) {
            return;
        }
        drop(pending);
        self.tasks.retain(|task| !task.is_finished());
        let (sink, pending, id) = (
            self.sink.clone(),
            self.pending.clone(),
            source_id.to_string(),
        );
        self.tasks.push(runtime().spawn(async move {
            let loaded = bks_twitch::load_shared_source(&id).await;
            pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            if loaded {
                let _ = sink
                    .send(ChatEvent::SourceResolved {
                        platform,
                        source_id: id,
                    })
                    .await;
            }
        }));
    }
}

impl Drop for SourceQueue {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// Applies 3rd-party emotes + badge images to a message (live or history).
fn resolve_message(msg: &mut bks_core::Message, registry: &EmoteRegistry, badges: &BadgeMap) {
    if !registry.is_empty() {
        msg.elements = registry.resolve_elements(&msg.channel, std::mem::take(&mut msg.elements));
    }
    resolve_badges(msg, badges);
}

/// How many recent messages to pull on join (the robotty API's max; also
/// Chatterino's default).
const HISTORY_LIMIT: usize = 800;

/// Resolves an already-fetched recent-history backlog or reconnect gap-fill
/// (emotes/badges, like live messages) and emits it oldest-first. `raw_history`
/// is the result of [`bks_twitch::fetch_recent`]/[`bks_twitch::fetch_gap`],
/// fetched in parallel with emotes/badges by the caller; a fetch failure is
/// logged and skipped (the log just opens empty).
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
        // Resolve emotes/badges on historical chat messages, just like live ones;
        // a historical sub event's attached message gets the same treatment;
        // clear-chat rows pass through unchanged.
        let event = resolve_chat_event(registry, badges, event);
        // 7TV cosmetics too — the backlog used to skip them, so a painted
        // chatter's history rendered plain until they spoke live. Per-user
        // process cache + the connection's `seen` set keep this to at most one
        // lookup per distinct backlog author.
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

/// Spawns the Twitch channel-point (Hermes) feed for `channel_id`, forwarding its
/// events onto this tab's UI sink. The connector emits into a tokio channel (it
/// has no smol dep); a tiny forwarder drains that into the smol `tx`. Both tasks
/// register with `guard` so they die with the IRC connection that spawned them.
fn spawn_pubsub(channel_id: String, tx: Sink, guard: &mut TaskGuard) {
    let (ptx, mut prx) = bks_platform::chat_channel();
    let registration = bks_twitch::register_pubsub(channel_id, ptx);
    guard.set_pubsub(Some(registration));
    guard.add(runtime().spawn(async move {
        while let Some(event) = prx.recv().await {
            if tx.send(event).await.is_err() {
                break; // UI side dropped the receiver.
            }
        }
    }));
}

/// Registers this tab's channel with the **app-wide shared** EventSub socket
/// (rich moderation notices + AutoMod), forwarding its notifications onto the
/// tab's UI sink. There is now one WebSocket for the whole app (not one per tab)
/// so we stay under Twitch's 3-socket-per-user cap no matter how many channels
/// are open (see [`bks_twitch::register_eventsub`]). The returned registration
/// guard lives on `guard`, so dropping it (IRC connection end) unregisters this
/// channel and frees its subscription slots.
fn spawn_eventsub(auth: EventsubAuth, broadcaster_id: String, tx: Sink, guard: &mut TaskGuard) {
    let (etx, mut erx) = bks_platform::chat_channel();
    // The manager owns the socket + reconnect loop; `etx` receives this channel's
    // routed notifications. `None` = the token can't power the feed at all.
    let registration = bks_twitch::register_eventsub(auth, broadcaster_id, etx);
    guard.set_eventsub(registration);
    guard.add(runtime().spawn(async move {
        while let Some(event) = erx.recv().await {
            if tx.send(event).await.is_err() {
                break; // UI side dropped the receiver.
            }
        }
    }));
}

/// Fetches the channel's badge image map (no auth); empty on failure.
async fn load_badges(channel: &str) -> BadgeMap {
    // Retry before giving up: one failed GQL fetch used to leave the whole
    // connection badge-less (`resolve_badges` strips every badge against an
    // empty map, and nothing re-fetched until a reconnect) — the intermittent
    // "history/chat shows no badges" bug.
    let mut delay = std::time::Duration::from_millis(500);
    for attempt in 0..3 {
        match bks_twitch::fetch_badges(channel).await {
            Ok(map) => return map,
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
    BadgeMap::default()
}

/// Fills in each badge's image URL from the map (the connector leaves it empty,
/// storing only the `set/version` id), dropping badges with no known image.
/// A shared-chat message's badges belong to its source channel and were
/// already resolved against that channel's set, so it's skipped.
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

/// Adds any emotes in `msg` not already in `seen` to `set` (deduped by name).
/// Returns whether anything new was added (so the caller knows to re-emit). Used
/// to discover Kick native emotes from chat, which have no channel-emote endpoint.
fn harvest_emotes(
    msg: &bks_core::Message,
    set: &mut Vec<Arc<bks_core::Emote>>,
    seen: &mut std::collections::HashSet<String>,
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
async fn emit_emotes(platform: bks_core::Platform, emotes: Arc<[Arc<bks_core::Emote>]>, tx: &Sink) {
    let _ = tx.send(ChatEvent::Emotes { platform, emotes }).await;
}

/// Drives the Kick connection: resolves 7TV emotes (Kick's own emotes arrive
/// already inline-parsed, so resolution only fills in remaining text runs) and
/// records each chatter's numeric id with the controller so moderation can
/// target seen chatters without an extra channel-slug lookup.
async fn run_kick(source: Arc<KickSource>, channel: String, tx: Sink, controller: Controller) {
    let emote_providers = kick_providers();
    // Globals are shared app-wide (loaded once); this registry only adds the
    // channel's own emotes on top.
    let mut registry = EmoteRegistry::with_globals(kick_globals().await);
    // Native Kick emotes (`[emote:id:name]` + Kick channel endpoint) kept
    // separate from 7TV so live EventAPI deltas can rebuild cleanly.
    let mut native_emotes: Vec<Arc<bks_core::Emote>> = Vec::new();
    let mut seen_native_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel::<bks_emotes::EmoteSetDelta>(64);
    let mut seventv_live: Option<SeventvLiveState> = None;
    let mut pending: std::collections::VecDeque<ChatEvent> = std::collections::VecDeque::new();

    let mut stream = match source.join(&channel).await {
        Ok(stream) => stream,
        Err(err) => {
            let _ = tx
                .send(ChatEvent::Error(format!("kick failed: {err:#}")))
                .await;
            return;
        }
    };

    loop {
        let event = if let Some(ev) = pending.pop_front() {
            ev
        } else {
            tokio::select! {
                ev = stream.recv() => match ev {
                    Some(ev) => ev,
                    None => break,
                },
                delta = delta_rx.recv() => {
                    if let (Some(delta), Some(live)) = (delta, seventv_live.as_mut()) {
                        handle_seventv_delta(
                            bks_core::Platform::Kick,
                            live,
                            &mut registry,
                            &native_emotes,
                            delta,
                            &tx,
                        )
                        .await;
                    }
                    continue;
                }
                reload = poll_seventv_reload(&mut seventv_live) => {
                    if let Some(live) = seventv_live.as_mut() {
                        live.pending_reload = None;
                        if let Some(res) = reload {
                            apply_seventv_set_reload(
                                bks_core::Platform::Kick,
                                live,
                                &mut registry,
                                &native_emotes,
                                res,
                                &tx,
                            )
                            .await;
                        }
                    }
                    continue;
                }
            }
        };
        let forward = match event {
            // Cache each chatter's numeric id for fast moderation (unseen users
            // fall back to a channel-slug lookup), and fill in standard badges.
            ChatEvent::Message(mut msg) => {
                if let Ok(id) = msg.author.user_id.parse::<u64>() {
                    controller.note_kick_user(&msg.author.login, id);
                }
                // Our own messages carry our badges — the freshest mod signal.
                controller.sync_kick_mod_from_message(&msg).await;
                // Harvest native Kick emotes BEFORE resolving 7TV emotes so
                // 7TV emotes never enter `native_emotes` (where they would
                // survive later 7TV removals/renames or set switches).
                if native_emotes.len() < 1024
                    && harvest_emotes(&msg, &mut native_emotes, &mut seen_native_names)
                {
                    let ch = seventv_live
                        .as_ref()
                        .map(|live| live.channel_name.as_str())
                        .unwrap_or(&msg.channel);
                    let merged = merge_picker_emotes(&registry, ch, &native_emotes);
                    emit_emotes(bks_core::Platform::Kick, merged, &tx).await;
                }
                let resolved = Arc::make_mut(&mut msg);
                if !registry.is_empty() {
                    let els = std::mem::take(&mut resolved.elements);
                    resolved.elements = registry.resolve_elements(&resolved.channel, els);
                }
                resolve_kick_badges(resolved);
                ChatEvent::Message(msg)
            }
            // Channel identity isn't shown in chat (Kick login uses its own
            // flow); use it to load this channel's emotes for the picker's Kick
            // tab — 7TV (via providers) plus the channel's *native* Kick emotes
            // (fetched directly from Cloudflare-fronted kick.com via the emulated
            // client) — then drop it. Drain `stream` concurrently so the shared
            // Centrifugo socket never stalls behind a slow emote fetch.
            ChatEvent::Channel(meta) => {
                let native = {
                    let native_fut = bks_kick::fetch_channel_emotes(&meta.name);
                    let seventv_fut = load_emotes(&mut registry, &emote_providers, &meta);
                    let load_all = async { tokio::join!(seventv_fut, native_fut) };
                    tokio::pin!(load_all);
                    const MAX_PENDING_LIVE: usize = 2048;
                    let mut stream_open = true;
                    let (_, native) = loop {
                        tokio::select! {
                            res = &mut load_all => break res,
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
                    };
                    native
                };

                let st_meta = SeventvProvider::for_kick().cached_channel_meta(&meta.id);
                sync_seventv_live(&mut seventv_live, &meta, st_meta, &delta_tx);
                match native {
                    Ok(natives) => {
                        for emote in natives {
                            if seen_native_names.insert(emote.name.clone()) {
                                native_emotes.push(Arc::new(emote));
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            "failed to load native Kick emotes for {}: {err:#}",
                            meta.name
                        )
                    }
                }
                let merged = merge_picker_emotes(&registry, &meta.name, &native_emotes);
                emit_emotes(bks_core::Platform::Kick, merged, &tx).await;
                continue;
            }
            // A pinned message renders like a chat line in the banner: resolve
            // its 7TV emotes and fill in the standard badge images, same as a
            // live message.
            ChatEvent::PinMessage {
                platform,
                pinned_by,
                mut message,
                ends_at,
            } => {
                let resolved = Arc::make_mut(&mut message);
                if !registry.is_empty() {
                    let els = std::mem::take(&mut resolved.elements);
                    resolved.elements = registry.resolve_elements(&resolved.channel, els);
                }
                resolve_kick_badges(resolved);
                ChatEvent::PinMessage {
                    platform,
                    pinned_by,
                    message,
                    ends_at,
                }
            }
            // A shared resub or a Kicks gift carries the chatter's line, which
            // renders under the event like chat and needs the same resolution.
            ChatEvent::Event(mut ev) => {
                if let Some(msg) = &mut ev.message {
                    let resolved = Arc::make_mut(msg);
                    if !registry.is_empty() {
                        let els = std::mem::take(&mut resolved.elements);
                        resolved.elements = registry.resolve_elements(&resolved.channel, els);
                    }
                    resolve_kick_badges(resolved);
                }
                ChatEvent::Event(ev)
            }
            other => other,
        };
        if tx.send(forward).await.is_err() {
            break;
        }
    }
}

/// Drives the YouTube connection: like Kick, YouTube's own (custom channel)
/// emojis arrive already inline-parsed, so 7TV resolution only fills remaining
/// text runs. On the `Channel` event (which carries the owner `UC…` id) we load
/// 7TV for that channel and emit the picker set; native YouTube emojis are
/// harvested from messages as they arrive (there's no channel-emoji endpoint).
async fn run_youtube(source: Arc<YouTubeSource>, channel: String, tx: Sink, session: Session) {
    let emote_providers = youtube_providers();
    let mut login = session.subscribe();
    let initial_login = login.borrow_and_update().clone();
    let mut last_yt_gen = initial_login.youtube_generation;
    let mut mod_status = YoutubeModStatus::default();
    if let Some(status) = mod_status.login_changed(initial_login.youtube_channel_id)
        && tx.send(status).await.is_err()
    {
        return;
    }
    let mut registry = EmoteRegistry::with_globals(youtube_globals().await);
    let mut native_emotes: Vec<Arc<bks_core::Emote>> = Vec::new();
    let mut seen_native_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel::<bks_emotes::EmoteSetDelta>(64);
    let mut seventv_live: Option<SeventvLiveState> = None;

    let mut official = OfficialChat::default();

    let mut stream = match source.join(&channel).await {
        Ok(stream) => stream,
        Err(err) => {
            let _ = tx
                .send(ChatEvent::Error(format!("youtube failed: {err:#}")))
                .await;
            return;
        }
    };

    loop {
        let event = tokio::select! {
            event = stream.recv() => match event {
                Some(event) => event,
                None => break,
            },
            delta = delta_rx.recv() => {
                if let (Some(delta), Some(live)) = (delta, seventv_live.as_mut()) {
                    handle_seventv_delta(
                        bks_core::Platform::YouTube,
                        live,
                        &mut registry,
                        &native_emotes,
                        delta,
                        &tx,
                    )
                    .await;
                }
                continue;
            }
            reload = poll_seventv_reload(&mut seventv_live) => {
                if let Some(live) = seventv_live.as_mut() {
                    live.pending_reload = None;
                    if let Some(res) = reload {
                        apply_seventv_set_reload(
                            bks_core::Platform::YouTube,
                            live,
                            &mut registry,
                            &native_emotes,
                            res,
                            &tx,
                        )
                        .await;
                    }
                }
                continue;
            }
            event = official.next() => match event {
                Some(event) => event,
                None => {
                    official.finished(&channel, &tx).await;
                    continue;
                }
            },
            changed = login.changed() => {
                if changed.is_err() {
                    break;
                }
                let now = login.borrow_and_update().clone();
                // Ignore unrelated Twitch/Kick login changes so they don't
                // restart YouTube feeds or clear owner/mod state.
                if now.youtube_generation == last_yt_gen {
                    continue;
                }
                last_yt_gen = now.youtube_generation;
                let me = now.youtube_channel_id;
                // A different (or no) account: drop the feed bound to the old one.
                official.stop(&channel, &tx).await;
                official.reset();
                if let Some(status) = mod_status.login_changed(me)
                    && tx.send(status).await.is_err() {
                        break;
                    }
                official.reconcile(&channel, &session, &mod_status, &tx).await;
                continue;
            }
        };
        let forward = match event {
            ChatEvent::Message(mut msg) => {
                // Harvest native YouTube custom emojis BEFORE resolving 7TV
                // emotes so 7TV emotes aren't captured into `native_emotes`.
                if native_emotes.len() < 1024
                    && harvest_emotes(&msg, &mut native_emotes, &mut seen_native_names)
                {
                    let ch = seventv_live
                        .as_ref()
                        .map(|live| live.channel_name.as_str())
                        .unwrap_or(&msg.channel);
                    let merged = merge_picker_emotes(&registry, ch, &native_emotes);
                    emit_emotes(bks_core::Platform::YouTube, merged, &tx).await;
                }
                {
                    let resolved = Arc::make_mut(&mut msg);
                    if !registry.is_empty() {
                        let els = std::mem::take(&mut resolved.elements);
                        resolved.elements = registry.resolve_elements(&resolved.channel, els);
                    }
                    // The official feed spells custom channel emojis as their
                    // `:shortcut:` text; show the images InnerTube already taught us.
                    let els = std::mem::take(&mut resolved.elements);
                    resolved.elements = resolve_youtube_emojis(els, &native_emotes);
                }
                let me = session.login_state().youtube_channel_id;
                if let Some(status) = mod_status.own_message(me.as_deref(), &msg) {
                    let _ = tx.send(status).await;
                }
                ChatEvent::Message(msg)
            }
            // Channel identity carries the owner `UC…` id; load its 7TV set for the
            // picker's YouTube tab, then drop it (not shown in chat).
            ChatEvent::Channel(meta) => {
                let me = session.login_state().youtube_channel_id;
                if let Some(status) = mod_status.owner_known(me, meta.id.clone()) {
                    let _ = tx.send(status).await;
                }
                load_emotes(&mut registry, &emote_providers, &meta).await;
                let st_meta = SeventvProvider::for_youtube().cached_channel_meta(&meta.id);
                sync_seventv_live(&mut seventv_live, &meta, st_meta, &delta_tx);
                let merged = merge_picker_emotes(&registry, &meta.name, &native_emotes);
                emit_emotes(bks_core::Platform::YouTube, merged, &tx).await;
                official
                    .reconcile(&channel, &session, &mod_status, &tx)
                    .await;
                continue;
            }
            other => other,
        };
        if tx.send(forward).await.is_err() {
            break;
        }
        official
            .reconcile(&channel, &session, &mod_status, &tx)
            .await;
    }
    official.stop(&channel, &tx).await;
}

/// Reading YouTube chat through the official API is switched off: measured
/// live, `streamList` calls end every ~10 s and each is billed 5 units, about
/// 1,400 units an hour per open tab against the project's shared 10,000 a day.
/// The feed below stays wired so it can be re-enabled if Google raises the
/// quota; until then the InnerTube reader shows all chat.
const OFFICIAL_CHAT_ENABLED: bool = false;

/// The official-API chat feed for one YouTube source (exact message ids for
/// delete, real ban/timeout events), used while logged in to YouTube when
/// [`OFFICIAL_CHAT_ENABLED`]. Otherwise the InnerTube reader shows chat; while
/// this runs, InnerTube keeps polling for live status and viewers but shows no
/// chat (`bks_youtube::set_official_chat`).
#[derive(Default)]
struct OfficialChat {
    task: Option<tokio::task::JoinHandle<anyhow::Result<bool>>>,
    rx: Option<bks_platform::ChatStream>,
    /// Set after an error retrying can't fix (quota, permission); cleared by
    /// the next login change so a fixed login can try again.
    disabled: bool,
    /// The live video whose chat the feed reported ended — not restarted for
    /// it, so a premature "ended" can't loop reconnects (each costs quota).
    ended_video: Option<String>,
}

impl Drop for OfficialChat {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl OfficialChat {
    async fn next(&mut self) -> Option<ChatEvent> {
        match self.rx.as_mut() {
            Some(rx) => rx.recv().await,
            None => std::future::pending().await,
        }
    }

    fn reset(&mut self) {
        self.disabled = false;
        self.ended_video = None;
    }

    /// Starts or stops the feed to match: logged in, the stream live, and not
    /// given up on.
    async fn reconcile(
        &mut self,
        channel: &str,
        session: &Session,
        mod_status: &YoutubeModStatus,
        tx: &Sink,
    ) {
        let video = bks_youtube::live_video(channel);
        let want = OFFICIAL_CHAT_ENABLED
            && session.login_state().youtube_channel_id.is_some()
            && mod_status.is_mod()
            && video.is_some()
            && video != self.ended_video
            && !self.disabled;
        let running = self.rx.is_some();
        if want && !running {
            let Some(actions) = session.youtube_actions().await else {
                return;
            };
            let cutoff = bks_youtube::last_chat_time(channel);
            bks_youtube::set_official_chat(channel, true);
            let (feed, rx) = bks_platform::chat_channel();
            let source = channel.to_string();
            self.task = Some(
                runtime().spawn(async move { actions.stream_chat(&source, &feed, cutoff).await }),
            );
            self.rx = Some(rx);
            tracing::info!("reading YouTube chat for {channel} through the official API");
            let _ = tx
                .send(ChatEvent::ModFeed {
                    platform: bks_core::Platform::YouTube,
                    active: true,
                })
                .await;
        } else if !want && running {
            self.stop(channel, tx).await;
        }
    }

    /// The feed's channel drained after its task returned: hand chat back to
    /// InnerTube and remember why it stopped.
    async fn finished(&mut self, channel: &str, tx: &Sink) {
        self.rx = None;
        let result = match self.task.take() {
            Some(task) => task.await,
            None => return,
        };
        self.hand_back(channel, tx).await;
        match result {
            Ok(Ok(true)) => self.ended_video = bks_youtube::live_video(channel),
            Ok(Ok(false)) => {}
            Ok(Err(err)) => {
                self.disabled = true;
                tracing::warn!("youtube official chat for {channel} stopped: {err:#}");
                let _ = tx
                    .send(ChatEvent::Error(format!(
                        "YouTube moderator chat stopped, showing the regular chat instead: {err:#}"
                    )))
                    .await;
            }
            Err(err) => {
                self.disabled = true;
                tracing::warn!("youtube official chat task for {channel} failed: {err}");
            }
        }
    }

    async fn stop(&mut self, channel: &str, tx: &Sink) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if self.rx.take().is_some() {
            self.hand_back(channel, tx).await;
        }
    }

    async fn hand_back(&self, channel: &str, tx: &Sink) {
        bks_youtube::set_official_chat(channel, false);
        let _ = tx
            .send(ChatEvent::ModFeed {
                platform: bks_core::Platform::YouTube,
                active: false,
            })
            .await;
    }
}

/// Replaces `:shortcut:` words with the matching custom channel emoji images
/// (learned from InnerTube messages). Only colon-wrapped names, so ordinary
/// words never turn into images.
fn resolve_youtube_emojis(
    elements: Vec<bks_core::MessageElement>,
    emotes: &[Arc<bks_core::Emote>],
) -> Vec<bks_core::MessageElement> {
    use bks_core::MessageElement;
    let is_shortcut = |word: &str| word.len() > 2 && word.starts_with(':') && word.ends_with(':');
    let has_any = elements.iter().any(
        |el| matches!(el, MessageElement::Text { text, .. } if text.split(' ').any(is_shortcut)),
    );
    if emotes.is_empty() || !has_any {
        return elements;
    }
    let mut out = Vec::with_capacity(elements.len());
    for element in elements {
        let MessageElement::Text { text, color } = element else {
            out.push(element);
            continue;
        };
        let mut buf = String::new();
        for (i, word) in text.split(' ').enumerate() {
            if i > 0 {
                buf.push(' ');
            }
            let emote = is_shortcut(word)
                .then(|| emotes.iter().find(|e| e.name == word))
                .flatten();
            match emote {
                Some(emote) => {
                    if !buf.is_empty() {
                        out.push(MessageElement::Text {
                            text: std::mem::take(&mut buf),
                            color,
                        });
                    }
                    out.push(MessageElement::Emote(Arc::clone(emote)));
                }
                None => buf.push_str(word),
            }
        }
        if !buf.is_empty() {
            out.push(MessageElement::Text { text: buf, color });
        }
    }
    out
}

/// The YouTube login's moderation state for this chat. YouTube has no way to
/// ask "do I moderate this chat?", so every logged-in account gets the
/// moderation controls (a non-moderator's action fails with YouTube's own
/// permission error). Broadcaster is real: the owner channel id from the
/// reader's channel meta, or the owner role on the account's own messages.
#[derive(Default)]
struct YoutubeModStatus {
    owner: Option<String>,
    /// The (is_mod, is_broadcaster) last reported, to skip re-sends.
    reported: Option<(bool, bool)>,
}

impl YoutubeModStatus {
    fn is_mod(&self) -> bool {
        self.reported.is_some_and(|(is_mod, _)| is_mod)
    }

    fn owner_known(&mut self, me: Option<String>, owner: String) -> Option<ChatEvent> {
        self.owner = (!owner.is_empty()).then_some(owner);
        self.recompute(me, None)
    }

    fn login_changed(&mut self, me: Option<String>) -> Option<ChatEvent> {
        self.reported = None;
        self.recompute(me, None)
    }

    fn own_message(&mut self, me: Option<&str>, msg: &bks_core::Message) -> Option<ChatEvent> {
        let me = me?;
        if msg.historical || msg.author.user_id != me {
            return None;
        }
        let roles = bks_youtube::author_roles(&msg.channel, me).unwrap_or_default();
        self.recompute(Some(me.to_string()), Some(roles))
    }

    fn recompute(
        &mut self,
        me: Option<String>,
        roles: Option<bks_youtube::AuthorRoles>,
    ) -> Option<ChatEvent> {
        let owner = me.is_some() && me == self.owner;
        let (is_mod, is_broadcaster) = match (me, roles) {
            (None, _) => (false, false),
            (Some(_), Some(r)) => (true, owner || r.owner),
            (Some(_), None) => (true, owner),
        };
        if self.reported == Some((is_mod, is_broadcaster)) {
            return None;
        }
        self.reported = Some((is_mod, is_broadcaster));
        Some(ChatEvent::ModStatus {
            platform: bks_core::Platform::YouTube,
            is_mod,
            is_broadcaster,
        })
    }
}

async fn run_tiktok(channel: String, tx: Sink) {
    let mut stream = match TikTokSource.join(&channel).await {
        Ok(stream) => stream,
        Err(err) => {
            let _ = tx.send(ChatEvent::Error(format!("TikTok: {err:#}"))).await;
            return;
        }
    };
    let mut emotes = Vec::new();
    let mut seen = std::collections::HashSet::new();
    while let Some(event) = stream.recv().await {
        if let ChatEvent::Message(msg) = &event
            && emotes.len() < 1024
            && harvest_emotes(msg, &mut emotes, &mut seen)
        {
            emit_emotes(
                bks_core::Platform::TikTok,
                Arc::from(emotes.as_slice()),
                &tx,
            )
            .await;
        }
        if tx.send(event).await.is_err() {
            break;
        }
    }
}

/// Fills Kick standard badges with their bundled asset path and drops any with no
/// known image. Subscriber badges already carry a CDN url (filled by the connector
/// from channel resolution), so they're kept as-is. Standard badges share one
/// interned `Arc<Badge>` process-wide per badge id.
fn resolve_kick_badges(msg: &mut bks_core::Message) {
    static INTERNED: OnceLock<Mutex<HashMap<String, Arc<bks_core::Badge>>>> = OnceLock::new();
    let mut resolved = Vec::with_capacity(msg.author.badges.len());
    for badge in msg.author.badges.drain(..) {
        if !badge.url.is_empty() {
            resolved.push(badge); // Already resolved (subscriber tier image or v2).
            continue;
        }
        let Some(path) = crate::assets::kick_badge_path(&badge.id) else {
            continue;
        };
        let mut cache = INTERNED.get_or_init(Mutex::default).lock().unwrap();
        let entry = cache.entry(badge.id.clone()).or_insert_with(|| {
            Arc::new(bks_core::Badge {
                id: badge.id.clone(),
                url: path.to_string(),
                title: badge.title.clone(),
                info: None,
            })
        });
        if entry.title == badge.title {
            resolved.push(Arc::clone(entry));
        } else {
            resolved.push(Arc::new(bks_core::Badge {
                id: badge.id.clone(),
                url: path.to_string(),
                title: badge.title.clone(),
                info: None,
            }));
        }
    }
    msg.author.badges = resolved;
}

/// The 3rd-party emote providers for Twitch, in priority order (earlier wins
/// name collisions): FFZ, then BTTV, then 7TV. All are Twitch-only here.
fn providers() -> Vec<Box<dyn EmoteProvider>> {
    vec![
        Box::new(FfzProvider::new()),
        Box::new(BttvProvider::new()),
        Box::new(SeventvProvider::new()),
    ]
}

/// The 3rd-party emote providers for Kick, in priority order. Same set as Twitch
/// but each must resolve channel emotes by Kick id (7TV's `/users/kick/` path).
fn kick_providers() -> Vec<Box<dyn EmoteProvider>> {
    vec![Box::new(SeventvProvider::for_kick())]
}

/// The 3rd-party emote providers for YouTube: 7TV keyed on the channel's `UC…` id
/// (7TV's `/users/youtube/` path). YouTube's own emojis arrive inline already.
fn youtube_providers() -> Vec<Box<dyn EmoteProvider>> {
    vec![Box::new(SeventvProvider::for_youtube())]
}

/// The shared, app-wide global emote sets (one per platform's provider list).
/// Loaded at most once each — every tab's registry points at the same `Arc`
/// instead of copying the (identical) globals, so opening N tabs no longer
/// reloads/clones the global sets N times (the source of the startup log spam).
type GlobalMap = std::sync::Arc<bks_emotes::EmoteMap>;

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

/// Returns the shared Twitch global set, loading it once on first successful fetch.
async fn twitch_globals() -> GlobalMap {
    static CACHE: tokio::sync::Mutex<Option<GlobalMap>> = tokio::sync::Mutex::const_new(None);
    cached_globals(&CACHE, providers).await
}

/// Returns the shared Kick global set, loading it once on first successful fetch.
async fn kick_globals() -> GlobalMap {
    static CACHE: tokio::sync::Mutex<Option<GlobalMap>> = tokio::sync::Mutex::const_new(None);
    cached_globals(&CACHE, kick_providers).await
}

/// Returns the shared YouTube global set, loading it once on first successful fetch.
async fn youtube_globals() -> GlobalMap {
    static CACHE: tokio::sync::Mutex<Option<GlobalMap>> = tokio::sync::Mutex::const_new(None);
    cached_globals(&CACHE, youtube_providers).await
}

/// Builds a shared global map by loading every provider's global set once.
async fn load_globals(providers: Vec<Box<dyn EmoteProvider>>) -> GlobalMap {
    let mut registry = EmoteRegistry::new();
    registry.load_globals(&providers).await;
    registry.globals()
}

struct SeventvReloadResult {
    channel_id: String,
    emotes: Vec<bks_core::Emote>,
    meta: Option<bks_emotes::SeventvChannelMeta>,
    new_set_name: Option<String>,
    actor: Option<String>,
}

struct SeventvLiveState {
    reg: bks_emotes::SeventvRegistration,
    channel_name: String,
    channel_id: String,
    cache_url: String,
    pending_reload: Option<tokio::task::JoinHandle<Option<SeventvReloadResult>>>,
}

impl Drop for SeventvLiveState {
    fn drop(&mut self) {
        if let Some(handle) = self.pending_reload.take() {
            handle.abort();
        }
    }
}

fn seventv_provider_for(platform: bks_core::Platform) -> SeventvProvider {
    match platform {
        bks_core::Platform::Twitch | bks_core::Platform::TikTok => SeventvProvider::new(),
        bks_core::Platform::Kick => SeventvProvider::for_kick(),
        bks_core::Platform::YouTube => SeventvProvider::for_youtube(),
    }
}

async fn poll_seventv_reload(
    seventv_live: &mut Option<SeventvLiveState>,
) -> Option<SeventvReloadResult> {
    match seventv_live
        .as_mut()
        .and_then(|l| l.pending_reload.as_mut())
    {
        Some(handle) => handle.await.ok().flatten(),
        None => std::future::pending().await,
    }
}

fn sync_seventv_live(
    seventv_live: &mut Option<SeventvLiveState>,
    meta: &ChannelMeta,
    st_meta: Option<bks_emotes::SeventvChannelMeta>,
    delta_tx: &tokio::sync::mpsc::Sender<bks_emotes::EmoteSetDelta>,
) {
    match (seventv_live.as_mut(), st_meta) {
        (None, Some(st_meta)) => {
            let reg = bks_emotes::register_channel(
                st_meta.emote_set_id,
                st_meta.user_id,
                delta_tx.clone(),
            );
            *seventv_live = Some(SeventvLiveState {
                reg,
                channel_name: meta.name.clone(),
                channel_id: meta.id.clone(),
                cache_url: st_meta.cache_url,
                pending_reload: None,
            });
        }
        (Some(live), st_meta) => {
            if live.channel_id != meta.id || live.channel_name != meta.name {
                live.channel_name = meta.name.clone();
                live.channel_id = meta.id.clone();
                if let Some(handle) = live.pending_reload.take() {
                    handle.abort();
                }
            }
            let next_set_id = st_meta.as_ref().and_then(|m| m.emote_set_id.clone());
            if live.reg.emote_set_id() != next_set_id.as_deref() {
                if let Some(handle) = live.pending_reload.take() {
                    handle.abort();
                }
                live.reg.switch_emote_set(next_set_id);
            }
            if let Some(st_meta) = st_meta {
                live.cache_url = st_meta.cache_url;
            }
        }
        (None, None) => {}
    }
}

fn format_seventv_added(emote_name: &str, actor: Option<&str>) -> String {
    match actor {
        Some(actor) => format!("[7TV] {actor} added emote {emote_name}"),
        None => format!("[7TV] Added emote {emote_name}"),
    }
}

fn format_seventv_removed(emote_name: Option<&str>, actor: Option<&str>) -> String {
    match (actor, emote_name) {
        (Some(actor), Some(name)) => format!("[7TV] {actor} removed emote {name}"),
        (Some(actor), None) => format!("[7TV] {actor} removed an emote"),
        (None, Some(name)) => format!("[7TV] Removed emote {name}"),
        (None, None) => "[7TV] Removed an emote".to_string(),
    }
}

fn format_seventv_renamed(old_name: Option<&str>, new_name: &str, actor: Option<&str>) -> String {
    match (actor, old_name) {
        (Some(actor), Some(old)) => format!("[7TV] {actor} renamed emote {old} → {new_name}"),
        (Some(actor), None) => format!("[7TV] {actor} renamed an emote to {new_name}"),
        (None, Some(old)) => format!("[7TV] Renamed emote {old} → {new_name}"),
        (None, None) => format!("[7TV] Renamed an emote to {new_name}"),
    }
}

fn format_seventv_set_switched(set_name: Option<&str>, actor: Option<&str>) -> String {
    match (actor, set_name.filter(|s| !s.is_empty())) {
        (Some(actor), Some(name)) => format!("[7TV] {actor} switched emote set to {name}"),
        (Some(actor), None) => format!("[7TV] {actor} switched emote set"),
        (None, Some(name)) => format!("[7TV] Switched emote set to {name}"),
        (None, None) => "[7TV] Switched emote set".to_string(),
    }
}

fn apply_seventv_delta(
    registry: &mut EmoteRegistry,
    channel: &str,
    cache_url: &str,
    delta: bks_emotes::EmoteSetDelta,
) -> Option<String> {
    let notice = match delta {
        bks_emotes::EmoteSetDelta::Added { emote, actor, .. } => {
            let notice = format_seventv_added(&emote.name, actor.as_deref());
            registry.upsert_channel_emote(channel, emote);
            Some(notice)
        }
        bks_emotes::EmoteSetDelta::Removed {
            id, name, actor, ..
        } => registry
            .remove_channel_emote_by_id(channel, "7TV", &id)
            .map(|removed_name| {
                let shown = name.as_deref().or(Some(removed_name.as_str()));
                format_seventv_removed(shown, actor.as_deref())
            }),
        bks_emotes::EmoteSetDelta::Renamed {
            id,
            old_name,
            new_name,
            actor,
            ..
        } => registry
            .rename_channel_emote_by_id(channel, "7TV", &id, &new_name)
            .map(|prev_name| {
                let shown = old_name.as_deref().or(Some(prev_name.as_str()));
                format_seventv_renamed(shown, &new_name, actor.as_deref())
            }),
        bks_emotes::EmoteSetDelta::SetSwitched { .. } => None,
    };
    if notice.is_some() {
        bks_emotes::invalidate_url(cache_url);
    }
    notice
}

async fn handle_seventv_delta(
    platform: bks_core::Platform,
    live: &mut SeventvLiveState,
    registry: &mut EmoteRegistry,
    native_emotes: &[Arc<bks_core::Emote>],
    delta: bks_emotes::EmoteSetDelta,
    tx: &Sink,
) {
    match delta {
        bks_emotes::EmoteSetDelta::SetSwitched {
            new_set_id: _,
            new_set_name,
            actor,
        } => {
            let provider = seventv_provider_for(platform);
            bks_emotes::invalidate_url(&live.cache_url);
            provider.invalidate_channel_meta(&live.channel_id);
            if let Some(handle) = live.pending_reload.take() {
                handle.abort();
            }
            let channel_id = live.channel_id.clone();
            live.pending_reload = Some(tokio::spawn(async move {
                let Ok((emotes, meta)) = provider.load_channel_meta(&channel_id).await else {
                    return None;
                };
                Some(SeventvReloadResult {
                    channel_id,
                    emotes,
                    meta,
                    new_set_name,
                    actor,
                })
            }));
        }
        other => {
            if other.emote_set_id() != live.reg.emote_set_id() {
                return;
            }
            if let Some(notice) =
                apply_seventv_delta(registry, &live.channel_name, &live.cache_url, other)
            {
                let merged = merge_picker_emotes(registry, &live.channel_name, native_emotes);
                emit_emotes(platform, merged, tx).await;
                if crate::settings::show_7tv_emote_notices() {
                    let _ = tx.send(ChatEvent::Notice(notice)).await;
                }
            }
        }
    }
}

async fn apply_seventv_set_reload(
    platform: bks_core::Platform,
    live: &mut SeventvLiveState,
    registry: &mut EmoteRegistry,
    native_emotes: &[Arc<bks_core::Emote>],
    res: SeventvReloadResult,
    tx: &Sink,
) {
    if res.channel_id != live.channel_id {
        return;
    }
    let fetched_set_id = res.meta.as_ref().and_then(|m| m.emote_set_id.clone());
    if fetched_set_id.as_deref() == live.reg.emote_set_id() {
        return;
    }
    let set_name = res
        .new_set_name
        .or_else(|| res.meta.and_then(|m| m.emote_set_name));
    registry.replace_provider_channel_emotes(&live.channel_name, "7TV", res.emotes);
    live.reg.switch_emote_set(fetched_set_id);
    let merged = merge_picker_emotes(registry, &live.channel_name, native_emotes);
    emit_emotes(platform, merged, tx).await;
    if crate::settings::show_7tv_emote_notices() {
        let notice = format_seventv_set_switched(set_name.as_deref(), res.actor.as_deref());
        let _ = tx.send(ChatEvent::Notice(notice)).await;
    }
}

fn merge_picker_emotes(
    registry: &EmoteRegistry,
    channel: &str,
    native: &[Arc<bks_core::Emote>],
) -> Arc<[Arc<bks_core::Emote>]> {
    if native.is_empty() {
        return Arc::from(registry.emotes(channel));
    }
    let mut out = registry.emotes(channel);
    let mut seen: std::collections::HashSet<String> = out.iter().map(|e| e.name.clone()).collect();
    for emote in native {
        if seen.insert(emote.name.clone()) {
            out.push(Arc::clone(emote));
        }
    }
    Arc::from(out)
}

async fn load_emotes(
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
                // ChatView uses this flag to emit TabActivity for unread dots.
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
}

#[cfg(test)]
mod cosmetics_queue_tests {
    use super::*;
    use bks_core::Platform;

    #[tokio::test]
    async fn full_queue_retries_and_recent_authors_are_bounded() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let mut queue = CosmeticsQueue {
            tx,
            seen: Default::default(),
            order: Default::default(),
            task: tokio::spawn(std::future::pending()),
        };
        queue.enqueue("first", Platform::Twitch);
        queue.enqueue("retry", Platform::Twitch);
        assert!(!queue.seen.contains("retry"));
        assert_eq!(rx.try_recv().unwrap().0, "first");
        queue.enqueue("retry", Platform::Twitch);
        assert_eq!(rx.try_recv().unwrap().0, "retry");
        queue.enqueue("retry", Platform::Twitch);
        assert!(rx.try_recv().is_err());

        for ix in 0..MAX_SEEN_COSMETICS {
            queue.enqueue(&format!("user-{ix}"), Platform::Twitch);
            rx.try_recv().unwrap();
        }
        assert_eq!(queue.seen.len(), MAX_SEEN_COSMETICS);
        assert_eq!(queue.order.len(), MAX_SEEN_COSMETICS);
        queue.enqueue("first", Platform::Twitch);
        assert_eq!(rx.try_recv().unwrap().0, "first");

        for (at, _) in &mut queue.order {
            *at -= bks_emotes::COSMETICS_TTL;
        }
        queue.enqueue("first", Platform::Twitch);
        assert_eq!(rx.try_recv().unwrap().0, "first");
        assert_eq!(queue.seen.len(), 1);
    }
}

#[cfg(test)]
mod seventv_notice_tests {
    use super::*;

    fn stv_emote(id: &str, name: &str) -> bks_core::Emote {
        bks_core::Emote {
            id: id.into(),
            name: name.into(),
            url: format!("https://cdn.7tv.app/emote/{id}/1x.webp"),
            animated: false,
            tooltip: bks_core::EmoteTooltip {
                provider: "7TV".into(),
                author: None,
            },
        }
    }

    #[test]
    fn notice_formatting_handles_actors_names_and_fallbacks() {
        assert_eq!(
            format_seventv_added("catJam", Some("Mod")),
            "[7TV] Mod added emote catJam"
        );
        assert_eq!(
            format_seventv_added("catJam", None),
            "[7TV] Added emote catJam"
        );
        assert_eq!(
            format_seventv_removed(Some("Old"), Some("Mod")),
            "[7TV] Mod removed emote Old"
        );
        assert_eq!(
            format_seventv_removed(None, Some("Mod")),
            "[7TV] Mod removed an emote"
        );
        assert_eq!(
            format_seventv_removed(Some("Old"), None),
            "[7TV] Removed emote Old"
        );
        assert_eq!(format_seventv_removed(None, None), "[7TV] Removed an emote");
        assert_eq!(
            format_seventv_renamed(Some("Before"), "After", Some("Mod")),
            "[7TV] Mod renamed emote Before → After"
        );
        assert_eq!(
            format_seventv_renamed(None, "After", Some("Mod")),
            "[7TV] Mod renamed an emote to After"
        );
        assert_eq!(
            format_seventv_renamed(Some("Before"), "After", None),
            "[7TV] Renamed emote Before → After"
        );
        assert_eq!(
            format_seventv_renamed(None, "After", None),
            "[7TV] Renamed an emote to After"
        );
        assert_eq!(
            format_seventv_set_switched(Some("Winter"), Some("Streamer")),
            "[7TV] Streamer switched emote set to Winter"
        );
        assert_eq!(
            format_seventv_set_switched(None, Some("Streamer")),
            "[7TV] Streamer switched emote set"
        );
        assert_eq!(
            format_seventv_set_switched(Some("Winter"), None),
            "[7TV] Switched emote set to Winter"
        );
        assert_eq!(
            format_seventv_set_switched(None, None),
            "[7TV] Switched emote set"
        );
    }

    #[test]
    fn apply_seventv_delta_updates_registry_and_falls_back_to_cached_names() {
        let mut reg = EmoteRegistry::new();
        let notice = apply_seventv_delta(
            &mut reg,
            "chan",
            "https://7tv.io/v3/users/twitch/1",
            bks_emotes::EmoteSetDelta::Added {
                emote_set_id: "s1".into(),
                emote: stv_emote("e1", "catJam"),
                actor: Some("Alice".into()),
            },
        );
        assert_eq!(notice.as_deref(), Some("[7TV] Alice added emote catJam"));

        let notice = apply_seventv_delta(
            &mut reg,
            "chan",
            "https://7tv.io/v3/users/twitch/1",
            bks_emotes::EmoteSetDelta::Renamed {
                emote_set_id: "s1".into(),
                id: "e1".into(),
                old_name: None,
                new_name: "catJAM".into(),
                actor: None,
            },
        );
        assert_eq!(
            notice.as_deref(),
            Some("[7TV] Renamed emote catJam → catJAM")
        );

        let notice = apply_seventv_delta(
            &mut reg,
            "chan",
            "https://7tv.io/v3/users/twitch/1",
            bks_emotes::EmoteSetDelta::Removed {
                emote_set_id: "s1".into(),
                id: "e1".into(),
                name: None,
                actor: Some("Bob".into()),
            },
        );
        assert_eq!(notice.as_deref(), Some("[7TV] Bob removed emote catJAM"));

        // Removing an absent id emits no notice.
        let missing = apply_seventv_delta(
            &mut reg,
            "chan",
            "https://7tv.io/v3/users/twitch/1",
            bks_emotes::EmoteSetDelta::Removed {
                emote_set_id: "s1".into(),
                id: "missing".into(),
                name: Some("Ghost".into()),
                actor: Some("Bob".into()),
            },
        );
        assert!(missing.is_none());
    }
}
