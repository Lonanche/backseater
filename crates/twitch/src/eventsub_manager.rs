//! App-wide **shared** EventSub WebSocket, multiplexing every tab's moderator
//! feed onto one connection.
//!
//! Twitch caps EventSub at **3 WebSocket connections with enabled subscriptions
//! per (client id, user id)** (see the docs on Handling WebSocket Events). The
//! old design opened one socket *per Twitch tab*, so a user modding 4+ channels —
//! or a startup burst of tabs racing for slots — got a 429 "number of websocket
//! transports limit exceeded", and the per-tab reconnect loop then retried
//! forever, each retry opening yet another socket that made it worse.
//!
//! This manager instead owns a **single** socket for the logged-in user. Tabs
//! [`register`] a `(broadcaster_id, sink)` and get back a [`Registration`] guard;
//! the manager creates that channel's subscriptions on the shared session and
//! routes each incoming notification to the right tab's sink by
//! `broadcaster_user_id`. One socket holds up to 300 subscriptions (~60 channels
//! at 5 subs each), far above any realistic tab count. Dropping the guard removes
//! the channel and best-effort deletes its subscriptions so the slot frees up.
//!
//! A single background task runs the socket, reconnecting with backoff. On each
//! (re)connect it (re)subscribes every currently-registered channel on the fresh
//! session. Registering while connected subscribes immediately; the whole thing
//! is driven by an internal command channel so registration and the socket loop
//! don't share locks across await points.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use bks_core::{BoundedSet, Platform};
use bks_platform::transport::{OutageTracker, ReconnectPolicy, WsKeepalive};
use bks_platform::{ChatEvent, ChatSink};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::eventsub::{
    EVENTSUB_URL, EventsubAuth, Frame, SubResult, WhisperEvent, delete_subscription,
    is_transport_limit, notification_events, parse_whisper_event, subscribe, subscribe_broadcaster,
    subscribe_user,
};

/// Commands the socket task reacts to.
enum Command {
    /// Add a channel's feed (subscribe on the live session if it isn't already).
    Register {
        broadcaster_id: String,
        id: u64,
        sink: ChatSink,
    },
    /// Remove one registration; deletes Twitch subscriptions only when the last
    /// registration for `broadcaster_id` drops.
    Unregister { broadcaster_id: String, id: u64 },
    /// Subscribe to incoming user whispers on this session.
    RegisterWhispers {
        id: u64,
        sink: mpsc::UnboundedSender<WhisperEvent>,
    },
    /// Unregister one whisper receiver.
    UnregisterWhispers { id: u64 },
}

static NEXT_REG_ID: AtomicU64 = AtomicU64::new(1);

/// A live channel registration on the shared socket. The channel's feed stays up
/// as long as this guard lives; dropping it unregisters this registration (and
/// deletes the channel's subscriptions once no registration remains).
pub struct Registration {
    broadcaster_id: String,
    id: u64,
    tx: mpsc::UnboundedSender<Command>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = self.tx.send(Command::Unregister {
            broadcaster_id: std::mem::take(&mut self.broadcaster_id),
            id: self.id,
        });
    }
}

/// Keeps the user's `user.whisper.message` subscription active until dropped.
pub struct WhisperRegistration {
    id: u64,
    tx: mpsc::UnboundedSender<Command>,
}

impl Drop for WhisperRegistration {
    fn drop(&mut self) {
        let _ = self.tx.send(Command::UnregisterWhispers { id: self.id });
    }
}

#[derive(Default)]
struct ManagerState {
    /// Sends commands to the running socket task. `None` until first `register`.
    tx: Option<mpsc::UnboundedSender<Command>>,
    /// The auth the socket task is bound to. A different auth (re-login) resets
    /// the manager so the new user token's socket replaces the old one.
    auth_key: Option<AuthKey>,
}

struct ManagerInner {
    state: Mutex<ManagerState>,
}

/// Identifies the logged-in user a socket is bound to. A change here (new login)
/// means the running task must be torn down and rebuilt.
#[derive(Clone, PartialEq)]
struct AuthKey {
    client_id: String,
    user_id: String,
    token: String,
}

/// The process-wide manager singleton.
fn manager() -> &'static Arc<ManagerInner> {
    static M: OnceLock<Arc<ManagerInner>> = OnceLock::new();
    M.get_or_init(|| {
        Arc::new(ManagerInner {
            state: Mutex::new(ManagerState::default()),
        })
    })
}

/// Registers `broadcaster_id`'s moderator feed on the app-wide shared EventSub
/// socket, forwarding its notifications into `sink`. Returns a guard that keeps
/// the feed alive until dropped, or `None` when the token can't power the feed at
/// all (no scopes — nothing to connect for).
///
/// Must run on the tokio runtime (it spawns the socket task on first use).
pub fn register(
    auth: EventsubAuth,
    broadcaster_id: String,
    sink: ChatSink,
) -> Option<Registration> {
    if !auth.feed_available() && !auth.wants_own_channel(&broadcaster_id) {
        tracing::info!(
            "twitch token lacks the moderator-feed scopes; log in again with Full \
             moderator permissions to enable rich moderation notices + AutoMod"
        );
        return None;
    }
    let tx = ensure_socket_task(&auth);
    let id = NEXT_REG_ID.fetch_add(1, Ordering::Relaxed);
    let _ = tx.send(Command::Register {
        broadcaster_id: broadcaster_id.clone(),
        id,
        sink,
    });

    Some(Registration {
        broadcaster_id,
        id,
        tx,
    })
}

/// Registers an incoming-whisper receiver on the shared EventSub socket,
/// returning a guard and event receiver if the token holds a whisper scope.
pub fn register_whispers(
    auth: EventsubAuth,
) -> Option<(WhisperRegistration, mpsc::UnboundedReceiver<WhisperEvent>)> {
    if !auth.wants_whispers() {
        return None;
    }
    let tx = ensure_socket_task(&auth);
    let (sink, rx) = mpsc::unbounded_channel();
    let id = NEXT_REG_ID.fetch_add(1, Ordering::Relaxed);
    let _ = tx.send(Command::RegisterWhispers { id, sink });
    Some((WhisperRegistration { id, tx }, rx))
}

fn ensure_socket_task(auth: &EventsubAuth) -> mpsc::UnboundedSender<Command> {
    let manager = manager();
    let key = AuthKey {
        client_id: auth.client_id.clone(),
        user_id: auth.user_id.clone(),
        token: auth.token.clone(),
    };

    // Bind (or rebind on a login change, or recover if the previous socket_task
    // stopped cleanly/with error) under a single mutex and clone `tx` before unlocking.
    let mut state = manager.state.lock().unwrap_or_else(|e| e.into_inner());
    if state.auth_key.as_ref() != Some(&key) || state.tx.as_ref().is_none_or(|tx| tx.is_closed()) {
        let (tx, rx) = mpsc::unbounded_channel::<Command>();
        state.tx = Some(tx);
        state.auth_key = Some(key);
        let auth = auth.clone();
        // Runs on the ambient tokio runtime — `register` is always called
        // from a task on the app's runtime (the bridge's feed spawner).
        tokio::spawn(async move { socket_task(auth, rx).await });
    }
    state.tx.as_ref().expect("tx bound").clone()
}

/// One channel's routing state on the shared socket. Multiple tabs/edits may
/// overlap on the same `broadcaster_id`, each keyed by its unique `id`.
struct Channel {
    sinks: HashMap<u64, ChatSink>,
    /// Subscription ids created for this channel on the *current* session (for
    /// deletion when the last sink unregisters). Rebuilt on each reconnect.
    sub_ids: Vec<String>,
    /// Whether `channel.moderate` is active — gates the `ModFeed` on/off signal.
    moderate_active: bool,
    /// Last `(title, category_name)` announced by `channel.update` so duplicate
    /// or metadata-only updates (tags, language, CCL) don't post the same
    /// "Stream updated" notice twice.
    last_channel_update: Option<(String, String)>,
}

/// Capacity of the EventSub notification `message_id` deduplication cache.
/// Twitch uses at-least-once delivery across WebSocket notifications and
/// session migrations, so remembering recent ids suppresses redeliveries.
const SEEN_MESSAGE_IDS_CAP: usize = 512;

impl Channel {
    fn fan_out(&self, event: ChatEvent) {
        for (&id, sink) in &self.sinks {
            if let Err(bks_platform::TrySendError::Full(_)) = sink.try_send(event.clone()) {
                tracing::debug!("dropping EventSub event for stalled sink {id}");
            }
        }
    }
}

/// Drives the shared socket for one auth until the command sender is dropped
/// (login change / manager reset). Reconnects with backoff internally.
async fn socket_task(auth: EventsubAuth, mut commands: mpsc::UnboundedReceiver<Command>) {
    // The set of registered channels survives reconnects; only the per-session
    // subscription ids are rebuilt each time.
    let mut channels: HashMap<String, Channel> = HashMap::new();
    let mut whisper_sinks: HashMap<u64, mpsc::UnboundedSender<WhisperEvent>> = HashMap::new();
    let mut whisper_sub_id: Option<String> = None;
    let mut seen_ids = BoundedSet::new(SEEN_MESSAGE_IDS_CAP);
    let mut outage = OutageTracker::new(ReconnectPolicy::default());

    loop {
        // Never open an EventSub socket with 0 registrations: Twitch closes idle
        // sockets with no subscriptions after 10s (close code 4003), causing
        // a pointless connect/disconnect loop when all Twitch tabs are closed.
        if channels.is_empty()
            && whisper_sinks.is_empty()
            && wait_for_channel(&mut channels, &mut whisper_sinks, &mut commands).await
        {
            break;
        }
        let started = std::time::Instant::now();
        let outcome = run_session(
            &auth,
            &mut channels,
            &mut whisper_sinks,
            &mut whisper_sub_id,
            &mut seen_ids,
            &mut commands,
        )
        .await;
        // Tell every channel's UI its feed went quiet (a reconnect will re-assert
        // it if the subscription comes back). Keep `sub_ids` intact on Shutdown
        // so the cleanup loop below can actually delete our active subscriptions.
        let shutting_down = matches!(outcome, SessionOutcome::Shutdown);
        for ch in channels.values_mut() {
            if ch.moderate_active {
                ch.moderate_active = false;
                ch.fan_out(ChatEvent::ModFeed {
                    platform: Platform::Twitch,
                    active: false,
                });
            }
            if !shutting_down {
                ch.sub_ids.clear();
            }
        }
        if !shutting_down {
            whisper_sub_id = None;
        }
        match outcome {
            SessionOutcome::Shutdown => break, // command sender dropped — task retired
            SessionOutcome::Idle => {
                outage.reset();
            }
            SessionOutcome::Unauthorized => {
                tracing::warn!(
                    "twitch moderator feed: OAuth token expired or revoked; \
                     stopping EventSub until you log in again"
                );
                break;
            }
            SessionOutcome::AllDeclined => {
                tracing::debug!(
                    "twitch moderator feed: no moderated channels on socket; \
                     waiting for a new channel registration"
                );
                outage.reset();
                if wait_for_new_channel(&mut channels, &mut whisper_sinks, &mut commands).await {
                    break;
                }
            }
            SessionOutcome::TransportLimit => {
                // Opening another socket would make this worse. Something else is
                // holding the user's 3 EventSub slots (a stale session, another
                // client). Wait a long beat before retrying rather than hammering.
                tracing::warn!(
                    "twitch moderator feed: hit the 3-socket EventSub limit; \
                     retrying in 60s (the shared socket should keep us under it — \
                     a stale connection or another app may be holding slots)"
                );
                if sleep_or_shutdown(
                    Duration::from_secs(60),
                    &mut channels,
                    &mut whisper_sinks,
                    &mut commands,
                )
                .await
                {
                    break;
                }
                outage.reset();
            }
            SessionOutcome::Transient(err) => {
                tracing::warn!("twitch moderator feed: {err:#}; reconnecting");
                let decision = outage.on_disconnect(started.elapsed(), true);
                if sleep_or_shutdown(
                    decision.delay,
                    &mut channels,
                    &mut whisper_sinks,
                    &mut commands,
                )
                .await
                {
                    break;
                }
            }
        }
    }

    // Best-effort: free the subscriptions we still hold so the user's slots clear.
    let client = crate::http::client();
    for ch in channels.values() {
        for id in &ch.sub_ids {
            delete_subscription(&client, &auth, id).await;
        }
    }
    if let Some(id) = whisper_sub_id {
        delete_subscription(&client, &auth, &id).await;
    }
}

#[derive(Debug)]
enum SessionOutcome {
    /// The command channel closed — the task should retire.
    Shutdown,
    /// Zero active channels and whisper subscribers remain — close cleanly and park.
    Idle,
    /// The user's OAuth token returned 401 Unauthorized — stop retrying until re-login.
    Unauthorized,
    /// Every open channel declined subscriptions (403); park until a new channel joins.
    AllDeclined,
    /// Hit the 3-socket transport limit creating a subscription.
    TransportLimit,
    /// A transient failure (socket drop, keepalive miss, failed migration).
    Transient(anyhow::Error),
}

enum ChannelSubOutcome {
    Ok {
        sub_ids: Vec<String>,
        moderate_active: bool,
    },
    Unauthorized,
}

enum SubTargetOutcome {
    Channel(String, anyhow::Result<ChannelSubOutcome>),
    Whispers(anyhow::Result<SubResult>),
}

struct SubTaskOutput {
    session_gen: u64,
    outcome: SubTargetOutcome,
}

fn spawn_subscribe(
    sub_tasks: &mut JoinSet<SubTaskOutput>,
    session_gen: u64,
    client: reqwest::Client,
    auth: EventsubAuth,
    session_id: String,
    broadcaster_id: String,
    permits: Arc<Semaphore>,
) {
    sub_tasks.spawn(async move {
        let Ok(_permit) = permits.acquire().await else {
            return SubTaskOutput {
                session_gen,
                outcome: SubTargetOutcome::Channel(
                    broadcaster_id,
                    Ok(ChannelSubOutcome::Ok {
                        sub_ids: Vec::new(),
                        moderate_active: false,
                    }),
                ),
            };
        };
        let res = subscribe_channel(&client, &auth, &session_id, &broadcaster_id).await;
        SubTaskOutput {
            session_gen,
            outcome: SubTargetOutcome::Channel(broadcaster_id, res),
        }
    });
}

fn spawn_subscribe_whispers(
    sub_tasks: &mut JoinSet<SubTaskOutput>,
    session_gen: u64,
    client: reqwest::Client,
    auth: EventsubAuth,
    session_id: String,
    permits: Arc<Semaphore>,
) {
    sub_tasks.spawn(async move {
        let Ok(_permit) = permits.acquire().await else {
            return SubTaskOutput {
                session_gen,
                outcome: SubTargetOutcome::Whispers(Ok(SubResult::Declined)),
            };
        };
        let res = subscribe_user(&client, &auth, &session_id, "user.whisper.message", "1").await;
        SubTaskOutput {
            session_gen,
            outcome: SubTargetOutcome::Whispers(res),
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn apply_sub_outcome(
    current_gen: u64,
    output: SubTaskOutput,
    channels: &mut HashMap<String, Channel>,
    whisper_sinks: &HashMap<u64, mpsc::UnboundedSender<WhisperEvent>>,
    whisper_sub_id: &mut Option<String>,
    pending_channels: &mut HashSet<String>,
    whisper_sub_pending: &mut bool,
    client: &reqwest::Client,
    auth: &EventsubAuth,
) -> Option<SessionOutcome> {
    // Discard results from an older session generation (e.g., an in-flight
    // subscribe that completed or failed after `migrate_session` swapped sockets).
    if output.session_gen != current_gen {
        tracing::debug!(
            "ignoring stale EventSub subscribe outcome (gen {} != current {})",
            output.session_gen,
            current_gen
        );
        return None;
    }
    match output.outcome {
        SubTargetOutcome::Channel(broadcaster_id, res) => {
            pending_channels.remove(&broadcaster_id);
            match res {
                Ok(ChannelSubOutcome::Ok {
                    sub_ids,
                    moderate_active,
                }) => {
                    if let Some(ch) = channels.get_mut(&broadcaster_id) {
                        ch.sub_ids = sub_ids;
                        if moderate_active {
                            ch.moderate_active = true;
                            ch.fan_out(ChatEvent::ModFeed {
                                platform: Platform::Twitch,
                                active: true,
                            });
                        }
                    } else if !sub_ids.is_empty() {
                        // Channel unregistered while Helix POSTs were in flight.
                        let client = client.clone();
                        let auth = auth.clone();
                        tokio::spawn(async move {
                            for sub_id in sub_ids {
                                delete_subscription(&client, &auth, &sub_id).await;
                            }
                        });
                    }
                    None
                }
                Ok(ChannelSubOutcome::Unauthorized) => Some(SessionOutcome::Unauthorized),
                Err(err) if is_transport_limit(&err) => Some(SessionOutcome::TransportLimit),
                Err(err) => Some(SessionOutcome::Transient(err)),
            }
        }
        SubTargetOutcome::Whispers(res) => {
            *whisper_sub_pending = false;
            match res {
                Ok(SubResult::Created(id)) => {
                    if whisper_sinks.is_empty() {
                        let client = client.clone();
                        let auth = auth.clone();
                        tokio::spawn(async move {
                            delete_subscription(&client, &auth, &id).await;
                        });
                    } else {
                        *whisper_sub_id = Some(id);
                    }
                    None
                }
                Ok(SubResult::Declined) => None,
                Ok(SubResult::Unauthorized) => Some(SessionOutcome::Unauthorized),
                Err(err) if is_transport_limit(&err) => Some(SessionOutcome::TransportLimit),
                Err(err) => Some(SessionOutcome::Transient(err)),
            }
        }
    }
}

enum FrameAction {
    Continue,
    Reconnect(String),
}

/// Runs one WebSocket session: connect, read the welcome, subscribe every
/// registered channel asynchronously (without stalling keepalives), then pump
/// notifications + handle register/unregister commands until the socket dies
/// or the command channel closes.
async fn run_session(
    auth: &EventsubAuth,
    channels: &mut HashMap<String, Channel>,
    whisper_sinks: &mut HashMap<u64, mpsc::UnboundedSender<WhisperEvent>>,
    whisper_sub_id: &mut Option<String>,
    seen_ids: &mut BoundedSet<String>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> SessionOutcome {
    let (ws, _) = match tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async(EVENTSUB_URL),
    )
    .await
    {
        Ok(Ok(ws)) => ws,
        Ok(Err(err)) => return SessionOutcome::Transient(anyhow::Error::new(err)),
        Err(_) => return SessionOutcome::Transient(anyhow::anyhow!("EventSub connect timed out")),
    };
    let (mut write, mut read) = ws.split();

    // Await the welcome, answering protocol pings in the meantime.
    let (session_id, keepalive_secs) = match read_welcome(&mut write, &mut read).await {
        Ok(pair) => pair,
        Err(err) => return SessionOutcome::Transient(err),
    };

    run_session_loop(
        auth,
        write,
        read,
        session_id,
        keepalive_secs,
        channels,
        whisper_sinks,
        whisper_sub_id,
        seen_ids,
        commands,
        true,
        |url| async move { migrate_session(&url).await },
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_session_loop<W, R, M, MFut>(
    auth: &EventsubAuth,
    mut write: W,
    mut read: R,
    mut session_id: String,
    keepalive_secs: u64,
    channels: &mut HashMap<String, Channel>,
    whisper_sinks: &mut HashMap<u64, mpsc::UnboundedSender<WhisperEvent>>,
    whisper_sub_id: &mut Option<String>,
    seen_ids: &mut BoundedSet<String>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    subscribe_initial: bool,
    mut migrate: M,
) -> SessionOutcome
where
    W: SinkExt<WsMessage> + Unpin,
    R: StreamExt<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>> + Unpin,
    M: FnMut(String) -> MFut,
    MFut: std::future::Future<Output = anyhow::Result<(W, R, String, u64)>>,
{
    let client = crate::http::client();
    let permits = Arc::new(Semaphore::new(4));
    let mut sub_tasks: JoinSet<SubTaskOutput> = JoinSet::new();
    let mut session_gen: u64 = 1;
    let mut pending_channels: HashSet<String> = HashSet::new();
    let mut whisper_sub_pending = false;

    // (Re)subscribe every registered channel concurrently while the WebSocket
    // loop immediately begins reading frames and answering pings.
    if subscribe_initial {
        for broadcaster_id in channels.keys().cloned().collect::<Vec<_>>() {
            pending_channels.insert(broadcaster_id.clone());
            spawn_subscribe(
                &mut sub_tasks,
                session_gen,
                client.clone(),
                auth.clone(),
                session_id.clone(),
                broadcaster_id,
                Arc::clone(&permits),
            );
        }
        if !whisper_sinks.is_empty() && auth.wants_whispers() {
            whisper_sub_pending = true;
            spawn_subscribe_whispers(
                &mut sub_tasks,
                session_gen,
                client.clone(),
                auth.clone(),
                session_id.clone(),
                Arc::clone(&permits),
            );
        }
    }

    // Pump: notifications from the socket, plus register/unregister commands.
    // Track the keepalive deadline explicitly via `WsKeepalive` so
    // Register/Unregister commands don't reset the socket keepalive timer.
    let mut keepalive = WsKeepalive::silence_only(Duration::from_secs(keepalive_secs + 15));
    let outcome = loop {
        if channels.is_empty() && whisper_sinks.is_empty() {
            break SessionOutcome::Idle;
        }
        tokio::select! {
            cmd = commands.recv() => match cmd {
                None => break SessionOutcome::Shutdown,
                Some(Command::Register { broadcaster_id, id, sink }) => {
                    if let Some(ch) = channels.get_mut(&broadcaster_id) {
                        // Already registered on this session: attach the second
                        // sink without issuing duplicate Helix POSTs (409).
                        if ch.moderate_active {
                            let _ = sink.try_send(ChatEvent::ModFeed {
                                platform: Platform::Twitch,
                                active: true,
                            });
                        }
                        ch.sinks.insert(id, sink);
                    } else {
                        // First registration for this broadcaster: subscribe async.
                        let mut sinks = HashMap::new();
                        sinks.insert(id, sink);
                        channels.insert(
                            broadcaster_id.clone(),
                            Channel {
                                sinks,
                                sub_ids: Vec::new(),
                                moderate_active: false,
                                last_channel_update: None,
                            },
                        );
                        pending_channels.insert(broadcaster_id.clone());
                        spawn_subscribe(
                            &mut sub_tasks,
                            session_gen,
                            client.clone(),
                            auth.clone(),
                            session_id.clone(),
                            broadcaster_id,
                            Arc::clone(&permits),
                        );
                    }
                }
                Some(Command::Unregister { broadcaster_id, id }) => {
                    let remove_channel = if let Some(ch) = channels.get_mut(&broadcaster_id) {
                        ch.sinks.remove(&id);
                        ch.sinks.is_empty()
                    } else {
                        false
                    };
                    if remove_channel
                        && let Some(ch) = channels.remove(&broadcaster_id)
                    {
                        pending_channels.remove(&broadcaster_id);
                        if !ch.sub_ids.is_empty() {
                            let client = client.clone();
                            let auth = auth.clone();
                            tokio::spawn(async move {
                                for sub_id in ch.sub_ids {
                                    delete_subscription(&client, &auth, &sub_id).await;
                                }
                            });
                        }
                    }
                    if channels.is_empty() && whisper_sinks.is_empty() {
                        break SessionOutcome::Idle;
                    }
                }
                Some(Command::RegisterWhispers { id, sink }) => {
                    whisper_sinks.insert(id, sink);
                    if whisper_sub_id.is_none() && !whisper_sub_pending && auth.wants_whispers() {
                        whisper_sub_pending = true;
                        spawn_subscribe_whispers(
                            &mut sub_tasks,
                            session_gen,
                            client.clone(),
                            auth.clone(),
                            session_id.clone(),
                            Arc::clone(&permits),
                        );
                    }
                }
                Some(Command::UnregisterWhispers { id }) => {
                    whisper_sinks.remove(&id);
                    if whisper_sinks.is_empty() {
                        whisper_sub_pending = false;
                        if let Some(sub_id) = whisper_sub_id.take() {
                            let client = client.clone();
                            let auth = auth.clone();
                            tokio::spawn(async move {
                                delete_subscription(&client, &auth, &sub_id).await;
                            });
                        }
                    }
                    if channels.is_empty() && whisper_sinks.is_empty() {
                        break SessionOutcome::Idle;
                    }
                }
            },
            Some(joined) = sub_tasks.join_next(), if !sub_tasks.is_empty() => {
                match joined {
                    Ok(output) => {
                        if let Some(exit) = apply_sub_outcome(
                            session_gen,
                            output,
                            channels,
                            whisper_sinks,
                            whisper_sub_id,
                            &mut pending_channels,
                            &mut whisper_sub_pending,
                            &client,
                            auth,
                        ) {
                            break exit;
                        }
                    }
                    Err(err) if err.is_cancelled() => {}
                    Err(err) => {
                        tracing::warn!("EventSub subscribe task panicked: {err}");
                    }
                }
            }
            _ = keepalive.wait() => {
                break SessionOutcome::Transient(
                    anyhow::anyhow!("EventSub keepalive missed"),
                );
            }
            frame = read.next() => {
                keepalive.on_activity();
                let frame = match frame {
                    None => break SessionOutcome::Transient(
                        anyhow::anyhow!("EventSub socket closed"),
                    ),
                    Some(Err(err)) => break SessionOutcome::Transient(
                        anyhow::Error::new(err).context("EventSub socket error"),
                    ),
                    Some(Ok(f)) => f,
                };
                match frame {
                    WsMessage::Text(t) => {
                        match handle_frame(&t, channels, whisper_sinks, whisper_sub_id, seen_ids) {
                            FrameAction::Continue => {}
                            FrameAction::Reconnect(reconnect_url) => {
                                // Twitch's session_reconnect protocol: connect to
                                // reconnect_url, await session_welcome on the new
                                // socket, then swap — preserving all subscriptions
                                // with zero missed events and zero Helix POSTs.
                                match migrate(reconnect_url).await {
                                    Ok((new_write, new_read, new_id, new_keepalive)) => {
                                        tracing::info!("EventSub session migrated cleanly");
                                        write = new_write;
                                        read = new_read;
                                        session_id = new_id;
                                        session_gen = session_gen.wrapping_add(1);
                                        sub_tasks.abort_all();
                                        for broadcaster_id in
                                            pending_channels.iter().cloned().collect::<Vec<_>>()
                                        {
                                            if channels.contains_key(&broadcaster_id) {
                                                spawn_subscribe(
                                                    &mut sub_tasks,
                                                    session_gen,
                                                    client.clone(),
                                                    auth.clone(),
                                                    session_id.clone(),
                                                    broadcaster_id,
                                                    Arc::clone(&permits),
                                                );
                                            }
                                        }
                                        if whisper_sub_pending
                                            && !whisper_sinks.is_empty()
                                            && auth.wants_whispers()
                                        {
                                            spawn_subscribe_whispers(
                                                &mut sub_tasks,
                                                session_gen,
                                                client.clone(),
                                                auth.clone(),
                                                session_id.clone(),
                                                Arc::clone(&permits),
                                            );
                                        }
                                        keepalive.set_idle(Duration::from_secs(new_keepalive + 15));
                                    }
                                    Err(err) => {
                                        break SessionOutcome::Transient(err.context(
                                            "EventSub session_reconnect migration failed",
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    WsMessage::Ping(p) => { let _ = write.send(WsMessage::Pong(p)).await; }
                    WsMessage::Close(close) => {
                        let unused = close.as_ref().is_some_and(|c| u16::from(c.code) == 4003);
                        if unused
                            && pending_channels.is_empty()
                            && !whisper_sub_pending
                            && (!channels.is_empty() || !whisper_sinks.is_empty())
                            && channels.values().all(|ch| ch.sub_ids.is_empty())
                            && whisper_sub_id.is_none()
                        {
                            break SessionOutcome::AllDeclined;
                        }
                        break SessionOutcome::Transient(
                            anyhow::anyhow!("EventSub socket closed by Twitch"),
                        );
                    }
                    _ => {}
                }
            }
        }
    };
    sub_tasks.abort_all();
    outcome
}

/// Validates that an EventSub `reconnect_url` is `wss://` on a `twitch.tv` host
/// (prevents following an unexpected or non-TLS URL).
fn valid_reconnect_url(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    if url.scheme() != "wss" || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    url.host_str()
        .is_some_and(|h| h == "twitch.tv" || h.ends_with(".twitch.tv"))
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn migrate_session(
    reconnect_url: &str,
) -> anyhow::Result<(
    futures_util::stream::SplitSink<WsStream, WsMessage>,
    futures_util::stream::SplitStream<WsStream>,
    String,
    u64,
)> {
    anyhow::ensure!(
        valid_reconnect_url(reconnect_url),
        "rejected invalid EventSub reconnect_url"
    );
    let (ws, _) = tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async(reconnect_url),
    )
    .await
    .map_err(|_| anyhow::anyhow!("EventSub reconnect_url connect timed out"))??;
    let (mut new_write, mut new_read) = ws.split();
    let (new_id, new_keepalive) = read_welcome(&mut new_write, &mut new_read).await?;
    Ok((new_write, new_read, new_id, new_keepalive))
}

/// Parses a notification/reconnect/revocation text frame, routing notifications
/// to the owning channel's sink.
fn handle_frame(
    text: &str,
    channels: &mut HashMap<String, Channel>,
    whisper_sinks: &mut HashMap<u64, mpsc::UnboundedSender<WhisperEvent>>,
    whisper_sub_id: &mut Option<String>,
    seen_ids: &mut BoundedSet<String>,
) -> FrameAction {
    let Ok(frame) = serde_json::from_str::<Frame>(text) else {
        return FrameAction::Continue;
    };
    match frame.metadata.message_type.as_str() {
        "notification" => {
            if !frame.metadata.message_id.is_empty()
                && !seen_ids.insert(frame.metadata.message_id.clone())
            {
                return FrameAction::Continue;
            }
            let sub = &frame.payload["subscription"];
            let sub_type = sub["type"].as_str().unwrap_or_default();
            if sub_type == "user.whisper.message" {
                if let Some(ev) = parse_whisper_event(&frame.payload["event"], Utc::now()) {
                    whisper_sinks.retain(|_, sink| sink.send(ev.clone()).is_ok());
                }
                return FrameAction::Continue;
            }
            // Route by the condition's broadcaster (the event object also carries
            // it, but the condition is always present and unambiguous).
            let broadcaster_id = sub["condition"]["broadcaster_user_id"]
                .as_str()
                .or_else(|| frame.payload["event"]["broadcaster_user_id"].as_str())
                .unwrap_or_default();
            if let Some(ch) = channels.get_mut(broadcaster_id) {
                let event = &frame.payload["event"];
                if sub_type == "channel.update" {
                    let key = (
                        event["title"]
                            .as_str()
                            .unwrap_or_default()
                            .trim()
                            .to_string(),
                        event["category_name"]
                            .as_str()
                            .unwrap_or_default()
                            .trim()
                            .to_string(),
                    );
                    if ch.last_channel_update.as_ref() == Some(&key) {
                        ch.fan_out(ChatEvent::LiveRefresh {
                            platform: Platform::Twitch,
                        });
                        return FrameAction::Continue;
                    }
                    ch.last_channel_update = Some(key);
                }
                for ev in notification_events(sub_type, event, Utc::now()) {
                    ch.fan_out(ev);
                }
            }
            FrameAction::Continue
        }
        "session_reconnect" => {
            if let Some(url) = frame.payload["session"]["reconnect_url"].as_str() {
                FrameAction::Reconnect(url.to_string())
            } else {
                FrameAction::Reconnect(String::new())
            }
        }
        "revocation" => {
            let sub = &frame.payload["subscription"];
            let sub_id = sub["id"].as_str().unwrap_or_default();
            let sub_type = sub["type"].as_str().unwrap_or_default();
            if sub_type == "user.whisper.message" {
                if !sub_id.is_empty() && whisper_sub_id.as_deref() == Some(sub_id) {
                    *whisper_sub_id = None;
                }
                tracing::warn!("EventSub whisper subscription revoked");
                return FrameAction::Continue;
            }
            let broadcaster_id = sub["condition"]["broadcaster_user_id"]
                .as_str()
                .unwrap_or_default();
            tracing::warn!(
                "EventSub subscription revoked: {sub_type} (broadcaster={broadcaster_id})"
            );
            if let Some(ch) = channels.get_mut(broadcaster_id) {
                if !sub_id.is_empty() {
                    ch.sub_ids.retain(|id| id != sub_id);
                }
                if ch.moderate_active && (sub_type == "channel.moderate" || ch.sub_ids.is_empty()) {
                    ch.moderate_active = false;
                    ch.fan_out(ChatEvent::ModFeed {
                        platform: Platform::Twitch,
                        active: false,
                    });
                }
            }
            FrameAction::Continue
        }
        _ => FrameAction::Continue, // session_keepalive and anything future.
    }
}

#[derive(Clone, Copy)]
enum SubScope {
    Moderator,
    Broadcaster,
}

struct SubGroup {
    enabled: fn(&EventsubAuth, &str) -> bool,
    scope: SubScope,
    subs: &'static [(&'static str, &'static str)],
}

const SUB_GROUPS: &[SubGroup] = &[
    SubGroup {
        enabled: |a, _| a.wants_moderate(),
        scope: SubScope::Moderator,
        subs: &[("channel.moderate", "2")],
    },
    SubGroup {
        enabled: |a, _| a.wants_automod(),
        scope: SubScope::Moderator,
        subs: &[
            ("automod.message.hold", "2"),
            ("automod.message.update", "2"),
        ],
    },
    SubGroup {
        enabled: |a, _| a.wants_suspicious(),
        scope: SubScope::Moderator,
        subs: &[
            ("channel.suspicious_user.message", "1"),
            ("channel.suspicious_user.update", "1"),
        ],
    },
    SubGroup {
        enabled: |a, _| a.wants_warnings(),
        scope: SubScope::Moderator,
        subs: &[("channel.warning.acknowledge", "1")],
    },
    SubGroup {
        enabled: |a, _| a.wants_shoutouts(),
        scope: SubScope::Moderator,
        subs: &[
            ("channel.shoutout.create", "1"),
            ("channel.shoutout.receive", "1"),
        ],
    },
    SubGroup {
        enabled: EventsubAuth::wants_own_channel,
        scope: SubScope::Broadcaster,
        subs: &[
            ("stream.online", "1"),
            ("stream.offline", "1"),
            ("channel.update", "2"),
        ],
    },
    SubGroup {
        enabled: EventsubAuth::wants_shared_chat,
        scope: SubScope::Broadcaster,
        subs: &[
            ("channel.shared_chat.begin", "1"),
            ("channel.shared_chat.update", "1"),
            ("channel.shared_chat.end", "1"),
        ],
    },
    SubGroup {
        enabled: EventsubAuth::wants_hype_train,
        scope: SubScope::Broadcaster,
        subs: &[
            ("channel.hype_train.begin", "2"),
            ("channel.hype_train.progress", "2"),
            ("channel.hype_train.end", "2"),
        ],
    },
    SubGroup {
        enabled: EventsubAuth::wants_polls,
        scope: SubScope::Broadcaster,
        subs: &[
            ("channel.poll.begin", "1"),
            ("channel.poll.progress", "1"),
            ("channel.poll.end", "1"),
        ],
    },
    SubGroup {
        enabled: EventsubAuth::wants_predictions,
        scope: SubScope::Broadcaster,
        subs: &[
            ("channel.prediction.begin", "1"),
            ("channel.prediction.progress", "1"),
            ("channel.prediction.lock", "1"),
            ("channel.prediction.end", "1"),
        ],
    },
    SubGroup {
        enabled: EventsubAuth::wants_ads,
        scope: SubScope::Broadcaster,
        subs: &[("channel.ad_break.begin", "1")],
    },
    SubGroup {
        enabled: EventsubAuth::wants_bits,
        scope: SubScope::Broadcaster,
        subs: &[("channel.bits.use", "1")],
    },
    SubGroup {
        enabled: EventsubAuth::wants_redemptions,
        scope: SubScope::Broadcaster,
        subs: &[
            ("channel.channel_points_custom_reward_redemption.add", "1"),
            (
                "channel.channel_points_custom_reward_redemption.update",
                "1",
            ),
        ],
    },
    SubGroup {
        enabled: EventsubAuth::wants_goals,
        scope: SubScope::Broadcaster,
        subs: &[
            ("channel.goal.begin", "1"),
            ("channel.goal.progress", "1"),
            ("channel.goal.end", "1"),
        ],
    },
    SubGroup {
        enabled: EventsubAuth::wants_charity,
        scope: SubScope::Broadcaster,
        subs: &[
            ("channel.charity_campaign.start", "1"),
            ("channel.charity_campaign.progress", "1"),
            ("channel.charity_campaign.stop", "1"),
        ],
    },
];

/// Creates a channel's subscriptions on `session_id`, returning the created ids
/// and whether `channel.moderate` came up. A 403 decline just omits that
/// subscription; a 401 returns `ChannelSubOutcome::Unauthorized`; a transport
/// limit / transient error propagates so the caller reconnects or backs off.
async fn subscribe_channel(
    client: &reqwest::Client,
    auth: &EventsubAuth,
    session_id: &str,
    broadcaster_id: &str,
) -> anyhow::Result<ChannelSubOutcome> {
    let mut sub_ids = Vec::new();
    let mut moderate_active = false;

    for group in SUB_GROUPS {
        if !(group.enabled)(auth, broadcaster_id) {
            continue;
        }
        for &(sub_type, version) in group.subs {
            let res = match group.scope {
                SubScope::Moderator => {
                    subscribe(client, auth, session_id, broadcaster_id, sub_type, version).await?
                }
                SubScope::Broadcaster => {
                    subscribe_broadcaster(
                        client,
                        auth,
                        session_id,
                        broadcaster_id,
                        sub_type,
                        version,
                    )
                    .await?
                }
            };
            match res {
                SubResult::Created(id) => {
                    if sub_type == "channel.moderate" {
                        moderate_active = true;
                    }
                    sub_ids.push(id);
                }
                SubResult::Declined => {
                    if sub_type == "channel.moderate" {
                        tracing::info!(
                            "not a moderator in this channel — rich moderation notices stay off"
                        );
                    }
                }
                SubResult::Unauthorized => return Ok(ChannelSubOutcome::Unauthorized),
            }
        }
    }

    if !sub_ids.is_empty() {
        tracing::info!(
            "twitch moderator feed active for {broadcaster_id} ({} subscriptions)",
            sub_ids.len()
        );
    }
    Ok(ChannelSubOutcome::Ok {
        sub_ids,
        moderate_active,
    })
}

/// Reads frames until the `session_welcome`, answering protocol pings. Returns
/// the session id and the welcome frame's keepalive cadence.
async fn read_welcome<W, R>(write: &mut W, read: &mut R) -> anyhow::Result<(String, u64)>
where
    W: SinkExt<WsMessage> + Unpin,
    R: StreamExt<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    use anyhow::{Context, bail};
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let frame = tokio::time::timeout_at(deadline, read.next())
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for EventSub welcome"))?
            .context("EventSub socket closed before welcome")?
            .context("EventSub welcome error")?;
        match frame {
            WsMessage::Text(t) => {
                let frame: Frame = serde_json::from_str(&t).context("parsing EventSub welcome")?;
                if frame.metadata.message_type != "session_welcome" {
                    bail!(
                        "expected session_welcome, got {}",
                        frame.metadata.message_type
                    );
                }
                let session = &frame.payload["session"];
                let id = session["id"]
                    .as_str()
                    .context("EventSub welcome without session id")?
                    .to_string();
                let keepalive = session["keepalive_timeout_seconds"].as_u64().unwrap_or(10);
                return Ok((id, keepalive));
            }
            WsMessage::Ping(p) => {
                let _ = write.send(WsMessage::Pong(p)).await;
            }
            WsMessage::Close(_) => bail!("EventSub socket closed before welcome"),
            _ => {}
        }
    }
}

/// Waits until a new channel registers (used after a 4003 "all declined" close),
/// returning `true` on command-channel shutdown.
async fn wait_for_new_channel(
    channels: &mut HashMap<String, Channel>,
    whisper_sinks: &mut HashMap<u64, mpsc::UnboundedSender<WhisperEvent>>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> bool {
    loop {
        match commands.recv().await {
            None => return true,
            Some(Command::Register {
                broadcaster_id,
                id,
                sink,
            }) => {
                let is_new = !channels.contains_key(&broadcaster_id);
                channels
                    .entry(broadcaster_id)
                    .or_insert_with(|| Channel {
                        sinks: HashMap::new(),
                        sub_ids: Vec::new(),
                        moderate_active: false,
                        last_channel_update: None,
                    })
                    .sinks
                    .insert(id, sink);
                if is_new {
                    return false;
                }
            }
            Some(Command::Unregister { broadcaster_id, id }) => {
                if let Some(ch) = channels.get_mut(&broadcaster_id) {
                    ch.sinks.remove(&id);
                    if ch.sinks.is_empty() {
                        channels.remove(&broadcaster_id);
                    }
                }
            }
            Some(Command::RegisterWhispers { id, sink }) => {
                let was_empty = whisper_sinks.is_empty();
                whisper_sinks.insert(id, sink);
                if was_empty {
                    return false;
                }
            }
            Some(Command::UnregisterWhispers { id }) => {
                whisper_sinks.remove(&id);
            }
        }
    }
}

/// Waits until at least one channel or whisper sink is registered, or returns `true` on shutdown.
async fn wait_for_channel(
    channels: &mut HashMap<String, Channel>,
    whisper_sinks: &mut HashMap<u64, mpsc::UnboundedSender<WhisperEvent>>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> bool {
    while channels.is_empty() && whisper_sinks.is_empty() {
        match commands.recv().await {
            None => return true,
            Some(Command::Register {
                broadcaster_id,
                id,
                sink,
            }) => {
                channels
                    .entry(broadcaster_id)
                    .or_insert_with(|| Channel {
                        sinks: HashMap::new(),
                        sub_ids: Vec::new(),
                        moderate_active: false,
                        last_channel_update: None,
                    })
                    .sinks
                    .insert(id, sink);
            }
            Some(Command::Unregister { broadcaster_id, id }) => {
                if let Some(ch) = channels.get_mut(&broadcaster_id) {
                    ch.sinks.remove(&id);
                    if ch.sinks.is_empty() {
                        channels.remove(&broadcaster_id);
                    }
                }
            }
            Some(Command::RegisterWhispers { id, sink }) => {
                whisper_sinks.insert(id, sink);
            }
            Some(Command::UnregisterWhispers { id }) => {
                whisper_sinks.remove(&id);
            }
        }
    }
    false
}

/// Sleeps until `dur` elapses while still applying `Register`/`Unregister`
/// commands to `channels` (so no channel is lost or leaked during backoff, and
/// a tab open/close cannot abort the 60s 429 cooldown early). Returns `true`
/// only when the command channel closes (shutdown).
async fn sleep_or_shutdown(
    dur: Duration,
    channels: &mut HashMap<String, Channel>,
    whisper_sinks: &mut HashMap<u64, mpsc::UnboundedSender<WhisperEvent>>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> bool {
    let deadline = tokio::time::Instant::now() + dur;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return false,
            cmd = commands.recv() => match cmd {
                None => return true,
                Some(Command::Register { broadcaster_id, id, sink }) => {
                    channels
                        .entry(broadcaster_id)
                        .or_insert_with(|| Channel {
                            sinks: HashMap::new(),
                            sub_ids: Vec::new(),
                            moderate_active: false,
                            last_channel_update: None,
                        })
                        .sinks
                        .insert(id, sink);
                }
                Some(Command::Unregister { broadcaster_id, id }) => {
                    let empty = if let Some(ch) = channels.get_mut(&broadcaster_id) {
                        ch.sinks.remove(&id);
                        ch.sinks.is_empty()
                    } else {
                        false
                    };
                    if empty {
                        channels.remove(&broadcaster_id);
                    }
                }
                Some(Command::RegisterWhispers { id, sink }) => {
                    whisper_sinks.insert(id, sink);
                }
                Some(Command::UnregisterWhispers { id }) => {
                    whisper_sinks.remove(&id);
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_url_requires_wss_twitch_host() {
        assert!(valid_reconnect_url(
            "wss://eventsub.wss.twitch.tv/ws?keepalive_timeout_seconds=10"
        ));
        for bad in [
            "",
            "ws://eventsub.wss.twitch.tv/ws",
            "https://eventsub.wss.twitch.tv/ws",
            "wss://evil.example/ws",
            "wss://twitch.tv.evil.example/ws",
            "wss://user@eventsub.wss.twitch.tv/ws",
        ] {
            assert!(!valid_reconnect_url(bad), "should reject {bad}");
        }
    }

    #[tokio::test]
    async fn revocation_removes_sub_and_disables_mod_feed() {
        let (tx, mut rx) = bks_platform::chat_channel();
        let mut channels = HashMap::new();
        channels.insert(
            "42".to_string(),
            Channel {
                sinks: HashMap::from([(1, tx)]),
                sub_ids: vec!["sub-mod".to_string(), "sub-auto".to_string()],
                moderate_active: true,
                last_channel_update: None,
            },
        );
        let frame = serde_json::json!({
            "metadata": { "message_type": "revocation" },
            "payload": {
                "subscription": {
                    "id": "sub-mod",
                    "type": "channel.moderate",
                    "condition": { "broadcaster_user_id": "42" }
                }
            }
        })
        .to_string();
        let mut whisper_sinks = HashMap::new();
        let mut whisper_sub_id = None;
        let mut seen_ids = BoundedSet::new(16);
        assert!(matches!(
            handle_frame(
                &frame,
                &mut channels,
                &mut whisper_sinks,
                &mut whisper_sub_id,
                &mut seen_ids,
            ),
            FrameAction::Continue
        ));
        let ch = channels.get("42").unwrap();
        assert_eq!(ch.sub_ids, vec!["sub-auto".to_string()]);
        assert!(!ch.moderate_active);
        assert!(matches!(
            rx.recv().await,
            Some(ChatEvent::ModFeed {
                platform: Platform::Twitch,
                active: false
            })
        ));
    }

    #[tokio::test]
    async fn session_reconnect_returns_reconnect_url() {
        let mut channels = HashMap::new();
        let frame = serde_json::json!({
            "metadata": { "message_type": "session_reconnect" },
            "payload": {
                "session": { "reconnect_url": "wss://eventsub.wss.twitch.tv/ws?k=1" }
            }
        })
        .to_string();
        let mut whisper_sinks = HashMap::new();
        let mut whisper_sub_id = None;
        let mut seen_ids = BoundedSet::new(16);
        match handle_frame(
            &frame,
            &mut channels,
            &mut whisper_sinks,
            &mut whisper_sub_id,
            &mut seen_ids,
        ) {
            FrameAction::Reconnect(url) => {
                assert_eq!(url, "wss://eventsub.wss.twitch.tv/ws?k=1");
            }
            FrameAction::Continue => panic!("expected FrameAction::Reconnect"),
        }
    }

    #[test]
    fn stale_session_gen_results_are_ignored_without_corrupting_state() {
        let (tx, mut rx) = bks_platform::chat_channel();
        let mut channels = HashMap::from([(
            "42".to_string(),
            Channel {
                sinks: HashMap::from([(1, tx)]),
                sub_ids: vec!["migrated-sub".to_string()],
                moderate_active: true,
                last_channel_update: None,
            },
        )]);
        let whisper_sinks = HashMap::new();
        let mut whisper_sub_id = Some("whisper-migrated".to_string());
        let mut pending_channels = HashSet::new();
        let mut whisper_sub_pending = false;
        let client = crate::http::client();
        let auth = EventsubAuth {
            client_id: "c".into(),
            token: "t".into(),
            user_id: "1".into(),
            scopes: Vec::new(),
        };

        // Stale transient error from session_gen 1 while current session is 2 must NOT kill socket.
        let exit = apply_sub_outcome(
            2,
            SubTaskOutput {
                session_gen: 1,
                outcome: SubTargetOutcome::Channel(
                    "42".to_string(),
                    Err(anyhow::anyhow!("old session expired")),
                ),
            },
            &mut channels,
            &whisper_sinks,
            &mut whisper_sub_id,
            &mut pending_channels,
            &mut whisper_sub_pending,
            &client,
            &auth,
        );
        assert!(exit.is_none());
        assert_eq!(channels["42"].sub_ids, vec!["migrated-sub".to_string()]);

        // Stale Ok result from session_gen 1 must NOT overwrite migrated sub_ids.
        let exit = apply_sub_outcome(
            2,
            SubTaskOutput {
                session_gen: 1,
                outcome: SubTargetOutcome::Channel(
                    "42".to_string(),
                    Ok(ChannelSubOutcome::Ok {
                        sub_ids: vec!["stale-sub".to_string()],
                        moderate_active: false,
                    }),
                ),
            },
            &mut channels,
            &whisper_sinks,
            &mut whisper_sub_id,
            &mut pending_channels,
            &mut whisper_sub_pending,
            &client,
            &auth,
        );
        assert!(exit.is_none());
        assert_eq!(channels["42"].sub_ids, vec!["migrated-sub".to_string()]);
        assert!(rx.try_recv().is_err());

        // Stale whisper error from session_gen 1 must NOT kill socket or clear whisper_sub_id.
        let exit = apply_sub_outcome(
            2,
            SubTaskOutput {
                session_gen: 1,
                outcome: SubTargetOutcome::Whispers(Err(anyhow::anyhow!("stale 400"))),
            },
            &mut channels,
            &whisper_sinks,
            &mut whisper_sub_id,
            &mut pending_channels,
            &mut whisper_sub_pending,
            &client,
            &auth,
        );
        assert!(exit.is_none());
        assert_eq!(whisper_sub_id.as_deref(), Some("whisper-migrated"));
    }

    #[tokio::test]
    async fn run_session_exits_idle_when_last_channel_unregisters() {
        let (client_io, _server_io) = tokio::io::duplex(4096);
        let ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
            client_io,
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let (write, read) = ws.split();

        let (sink, _rx) = bks_platform::chat_channel();
        let mut channels = HashMap::from([(
            "42".to_string(),
            Channel {
                sinks: HashMap::from([(1, sink)]),
                sub_ids: Vec::new(),
                moderate_active: false,
                last_channel_update: None,
            },
        )]);
        let mut whisper_sinks = HashMap::new();
        let mut whisper_sub_id = None;
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let auth = EventsubAuth {
            client_id: "c".into(),
            token: "t".into(),
            user_id: "1".into(),
            scopes: Vec::new(),
        };

        cmd_tx
            .send(Command::Unregister {
                broadcaster_id: "42".to_string(),
                id: 1,
            })
            .unwrap();

        let mut seen_ids = BoundedSet::new(16);
        let outcome = run_session_loop(
            &auth,
            write,
            read,
            "sess-1".to_string(),
            30,
            &mut channels,
            &mut whisper_sinks,
            &mut whisper_sub_id,
            &mut seen_ids,
            &mut cmd_rx,
            false,
            |_| async { Err(anyhow::anyhow!("unexpected reconnect in test")) },
        )
        .await;
        assert!(matches!(outcome, SessionOutcome::Idle));
        assert!(channels.is_empty());
    }

    #[tokio::test]
    async fn channel_update_dedupes_identical_updates_and_duplicate_message_ids() {
        let (tx, mut rx) = bks_platform::chat_channel();
        let mut channels = HashMap::from([(
            "42".to_string(),
            Channel {
                sinks: HashMap::from([(1, tx)]),
                sub_ids: vec!["sub-upd".to_string()],
                moderate_active: false,
                last_channel_update: None,
            },
        )]);
        let mut whisper_sinks = HashMap::new();
        let mut whisper_sub_id = None;
        let mut seen_ids = BoundedSet::new(16);

        let mk_frame = |id: &str, title: &str, cat: &str| {
            serde_json::json!({
                "metadata": { "message_id": id, "message_type": "notification" },
                "payload": {
                    "subscription": {
                        "type": "channel.update",
                        "condition": { "broadcaster_user_id": "42" }
                    },
                    "event": { "title": title, "category_name": cat }
                }
            })
            .to_string()
        };

        // 1. First update emits Twitch-tagged notice + LiveRefresh.
        handle_frame(
            &mk_frame("msg-1", "Ranked grind", "Rust"),
            &mut channels,
            &mut whisper_sinks,
            &mut whisper_sub_id,
            &mut seen_ids,
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(ChatEvent::PlatformNotice {
                platform: Platform::Twitch,
                text,
            }) if text == "Stream updated — Ranked grind (Rust)"
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(ChatEvent::LiveRefresh {
                platform: Platform::Twitch
            })
        ));
        assert!(rx.try_recv().is_err());

        // 2. Exact redelivery (same message_id) is dropped completely.
        handle_frame(
            &mk_frame("msg-1", "Ranked grind", "Rust"),
            &mut channels,
            &mut whisper_sinks,
            &mut whisper_sub_id,
            &mut seen_ids,
        );
        assert!(rx.try_recv().is_err());

        // 3. New message_id with unchanged title+category suppresses duplicate
        //    notice while still emitting LiveRefresh.
        handle_frame(
            &mk_frame("msg-2", "Ranked grind", "Rust"),
            &mut channels,
            &mut whisper_sinks,
            &mut whisper_sub_id,
            &mut seen_ids,
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(ChatEvent::LiveRefresh {
                platform: Platform::Twitch
            })
        ));
        assert!(rx.try_recv().is_err());

        // 4. Changing the title emits a fresh Twitch-tagged notice.
        handle_frame(
            &mk_frame("msg-3", "Raids later", "Rust"),
            &mut channels,
            &mut whisper_sinks,
            &mut whisper_sub_id,
            &mut seen_ids,
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(ChatEvent::PlatformNotice {
                platform: Platform::Twitch,
                text,
            }) if text == "Stream updated — Raids later (Rust)"
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(ChatEvent::LiveRefresh {
                platform: Platform::Twitch
            })
        ));
    }
}
