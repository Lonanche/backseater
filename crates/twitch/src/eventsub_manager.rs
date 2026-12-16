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

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use bks_core::Platform;
use bks_platform::{ChatEvent, ChatSink};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{Semaphore, mpsc};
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

struct ManagerInner {
    /// Sends commands to the running socket task. `None` until first `register`.
    tx: Mutex<Option<mpsc::UnboundedSender<Command>>>,
    /// The auth the socket task is bound to. A different auth (re-login) resets
    /// the manager so the new user token's socket replaces the old one.
    auth_key: Mutex<Option<AuthKey>>,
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
            tx: Mutex::new(None),
            auth_key: Mutex::new(None),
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
    // stopped cleanly/with error) under the mutexes and clone `tx` before unlocking.
    let mut cur = manager.auth_key.lock().unwrap();
    let mut tx_slot = manager.tx.lock().unwrap();
    if cur.as_ref() != Some(&key) || tx_slot.as_ref().is_none_or(|tx| tx.is_closed()) {
        let (tx, rx) = mpsc::unbounded_channel::<Command>();
        *tx_slot = Some(tx);
        *cur = Some(key);
        let auth = auth.clone();
        // Runs on the ambient tokio runtime — `register` is always called
        // from a task on the app's runtime (the bridge's feed spawner).
        tokio::spawn(async move { socket_task(auth, rx).await });
    }
    tx_slot.as_ref().expect("tx bound").clone()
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
}

impl Channel {
    async fn fan_out(&self, event: ChatEvent) {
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
    let mut attempt: u32 = 0;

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
                })
                .await;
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
                attempt = 0;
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
                    std::time::Duration::from_secs(60),
                    &mut channels,
                    &mut whisper_sinks,
                    &mut commands,
                )
                .await
                {
                    break;
                }
                attempt = 0;
            }
            SessionOutcome::Transient(err) => {
                tracing::warn!("twitch moderator feed: {err:#}; reconnecting");
                if started.elapsed() > std::time::Duration::from_secs(60) {
                    attempt = 0;
                }
                if sleep_or_shutdown(
                    bks_core::reconnect_delay(attempt),
                    &mut channels,
                    &mut whisper_sinks,
                    &mut commands,
                )
                .await
                {
                    break;
                }
                attempt += 1;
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

enum SessionOutcome {
    /// The command channel closed — the task should retire.
    Shutdown,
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

fn spawn_subscribe(
    client: reqwest::Client,
    auth: EventsubAuth,
    session_id: String,
    broadcaster_id: String,
    permits: Arc<Semaphore>,
    sub_tx: mpsc::UnboundedSender<SubTargetOutcome>,
) {
    tokio::spawn(async move {
        let Ok(_permit) = permits.acquire().await else {
            return;
        };
        let res = subscribe_channel(&client, &auth, &session_id, &broadcaster_id).await;
        let _ = sub_tx.send(SubTargetOutcome::Channel(broadcaster_id, res));
    });
}

fn spawn_subscribe_whispers(
    client: reqwest::Client,
    auth: EventsubAuth,
    session_id: String,
    permits: Arc<Semaphore>,
    sub_tx: mpsc::UnboundedSender<SubTargetOutcome>,
) {
    tokio::spawn(async move {
        let Ok(_permit) = permits.acquire().await else {
            return;
        };
        let res = subscribe_user(&client, &auth, &session_id, "user.whisper.message", "1").await;
        let _ = sub_tx.send(SubTargetOutcome::Whispers(res));
    });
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
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> SessionOutcome {
    let (ws, _) = match tokio::time::timeout(
        std::time::Duration::from_secs(15),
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
    let (mut session_id, keepalive_secs) = match read_welcome(&mut write, &mut read).await {
        Ok(pair) => pair,
        Err(err) => return SessionOutcome::Transient(err),
    };

    let client = crate::http::client();
    let permits = Arc::new(Semaphore::new(4));
    let (sub_tx, mut sub_rx) = mpsc::unbounded_channel();
    let mut pending_subs = 0usize;
    let mut whisper_sub_pending = false;

    // (Re)subscribe every registered channel concurrently while the WebSocket
    // loop immediately begins reading frames and answering pings.
    for broadcaster_id in channels.keys().cloned().collect::<Vec<_>>() {
        pending_subs += 1;
        spawn_subscribe(
            client.clone(),
            auth.clone(),
            session_id.clone(),
            broadcaster_id,
            Arc::clone(&permits),
            sub_tx.clone(),
        );
    }
    if !whisper_sinks.is_empty() && auth.wants_whispers() {
        pending_subs += 1;
        whisper_sub_pending = true;
        spawn_subscribe_whispers(
            client.clone(),
            auth.clone(),
            session_id.clone(),
            Arc::clone(&permits),
            sub_tx.clone(),
        );
    }

    // Pump: notifications from the socket, plus register/unregister commands.
    // Track the keepalive deadline explicitly so Register/Unregister commands
    // don't reset the socket keepalive timer.
    let mut frame_timeout = std::time::Duration::from_secs(keepalive_secs + 15);
    let mut frame_deadline = tokio::time::Instant::now() + frame_timeout;
    loop {
        tokio::select! {
            cmd = commands.recv() => match cmd {
                None => return SessionOutcome::Shutdown,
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
                            },
                        );
                        pending_subs += 1;
                        spawn_subscribe(
                            client.clone(),
                            auth.clone(),
                            session_id.clone(),
                            broadcaster_id,
                            Arc::clone(&permits),
                            sub_tx.clone(),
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
                        && let Some(ch) = channels.remove(&broadcaster_id) {
                            let client = client.clone();
                            let auth = auth.clone();
                            tokio::spawn(async move {
                                for sub_id in ch.sub_ids {
                                    delete_subscription(&client, &auth, &sub_id).await;
                                }
                            });
                        }
                }
                Some(Command::RegisterWhispers { id, sink }) => {
                    whisper_sinks.insert(id, sink);
                    if whisper_sub_id.is_none() && !whisper_sub_pending && auth.wants_whispers() {
                        pending_subs += 1;
                        whisper_sub_pending = true;
                        spawn_subscribe_whispers(
                            client.clone(),
                            auth.clone(),
                            session_id.clone(),
                            Arc::clone(&permits),
                            sub_tx.clone(),
                        );
                    }
                }
                Some(Command::UnregisterWhispers { id }) => {
                    whisper_sinks.remove(&id);
                    if whisper_sinks.is_empty()
                        && let Some(sub_id) = whisper_sub_id.take()
                    {
                        let client = client.clone();
                        let auth = auth.clone();
                        tokio::spawn(async move {
                            delete_subscription(&client, &auth, &sub_id).await;
                        });
                    }
                }
            },
            Some(outcome) = sub_rx.recv() => {
                pending_subs = pending_subs.saturating_sub(1);
                match outcome {
                    SubTargetOutcome::Channel(broadcaster_id, res) => match res {
                        Ok(ChannelSubOutcome::Ok { sub_ids, moderate_active }) => {
                            if let Some(ch) = channels.get_mut(&broadcaster_id) {
                                ch.sub_ids = sub_ids;
                                if moderate_active {
                                    ch.moderate_active = true;
                                    ch.fan_out(ChatEvent::ModFeed {
                                        platform: Platform::Twitch,
                                        active: true,
                                    })
                                    .await;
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
                        }
                        Ok(ChannelSubOutcome::Unauthorized) => return SessionOutcome::Unauthorized,
                        Err(err) if is_transport_limit(&err) => return SessionOutcome::TransportLimit,
                        Err(err) => return SessionOutcome::Transient(err),
                    },
                    SubTargetOutcome::Whispers(res) => {
                        whisper_sub_pending = false;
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
                            }
                            Ok(SubResult::Declined) => {}
                            Ok(SubResult::Unauthorized) => return SessionOutcome::Unauthorized,
                            Err(err) if is_transport_limit(&err) => {
                                return SessionOutcome::TransportLimit;
                            }
                            Err(err) => return SessionOutcome::Transient(err),
                        }
                    }
                }
            }
            _ = tokio::time::sleep_until(frame_deadline) => {
                return SessionOutcome::Transient(
                    anyhow::anyhow!("EventSub keepalive missed"),
                );
            }
            frame = read.next() => {
                frame_deadline = tokio::time::Instant::now() + frame_timeout;
                let frame = match frame {
                    None => return SessionOutcome::Transient(
                        anyhow::anyhow!("EventSub socket closed"),
                    ),
                    Some(Err(err)) => return SessionOutcome::Transient(
                        anyhow::Error::new(err).context("EventSub socket error"),
                    ),
                    Some(Ok(f)) => f,
                };
                match frame {
                    WsMessage::Text(t) => {
                        match handle_frame(&t, channels, whisper_sinks, whisper_sub_id).await {
                            FrameAction::Continue => {}
                            FrameAction::Reconnect(reconnect_url) => {
                                // Twitch's session_reconnect protocol: connect to
                                // reconnect_url, await session_welcome on the new
                                // socket, then swap — preserving all subscriptions
                                // with zero missed events and zero Helix POSTs.
                                match migrate_session(&reconnect_url).await {
                                    Ok((new_write, new_read, new_id, new_keepalive)) => {
                                        tracing::info!("EventSub session migrated cleanly");
                                        write = new_write;
                                        read = new_read;
                                        session_id = new_id;
                                        frame_timeout =
                                            std::time::Duration::from_secs(new_keepalive + 15);
                                        frame_deadline =
                                            tokio::time::Instant::now() + frame_timeout;
                                    }
                                    Err(err) => {
                                        return SessionOutcome::Transient(err.context(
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
                            && pending_subs == 0
                            && (!channels.is_empty() || !whisper_sinks.is_empty())
                            && channels.values().all(|ch| ch.sub_ids.is_empty())
                            && whisper_sub_id.is_none()
                        {
                            return SessionOutcome::AllDeclined;
                        }
                        return SessionOutcome::Transient(
                            anyhow::anyhow!("EventSub socket closed by Twitch"),
                        );
                    }
                    _ => {}
                }
            }
        }
    }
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
        std::time::Duration::from_secs(15),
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
async fn handle_frame(
    text: &str,
    channels: &mut HashMap<String, Channel>,
    whisper_sinks: &mut HashMap<u64, mpsc::UnboundedSender<WhisperEvent>>,
    whisper_sub_id: &mut Option<String>,
) -> FrameAction {
    let Ok(frame) = serde_json::from_str::<Frame>(text) else {
        return FrameAction::Continue;
    };
    match frame.metadata.message_type.as_str() {
        "notification" => {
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
            if let Some(ch) = channels.get(broadcaster_id) {
                let event = &frame.payload["event"];
                for ev in notification_events(sub_type, event, Utc::now()) {
                    ch.fan_out(ev).await;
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
                    })
                    .await;
                }
            }
            FrameAction::Continue
        }
        _ => FrameAction::Continue, // session_keepalive and anything future.
    }
}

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

    if auth.wants_moderate() {
        match subscribe(
            client,
            auth,
            session_id,
            broadcaster_id,
            "channel.moderate",
            "2",
        )
        .await?
        {
            SubResult::Created(id) => {
                sub_ids.push(id);
                moderate_active = true;
            }
            SubResult::Declined => {
                tracing::info!("not a moderator in this channel — rich moderation notices stay off")
            }
            SubResult::Unauthorized => return Ok(ChannelSubOutcome::Unauthorized),
        }
    }
    if auth.wants_automod() {
        for sub_type in ["automod.message.hold", "automod.message.update"] {
            match subscribe(client, auth, session_id, broadcaster_id, sub_type, "2").await? {
                SubResult::Created(id) => sub_ids.push(id),
                SubResult::Declined => {}
                SubResult::Unauthorized => return Ok(ChannelSubOutcome::Unauthorized),
            }
        }
    }
    if auth.wants_suspicious() {
        for sub_type in [
            "channel.suspicious_user.message",
            "channel.suspicious_user.update",
        ] {
            match subscribe(client, auth, session_id, broadcaster_id, sub_type, "1").await? {
                SubResult::Created(id) => sub_ids.push(id),
                SubResult::Declined => {}
                SubResult::Unauthorized => return Ok(ChannelSubOutcome::Unauthorized),
            }
        }
    }
    if auth.wants_warnings() {
        match subscribe(
            client,
            auth,
            session_id,
            broadcaster_id,
            "channel.warning.acknowledge",
            "1",
        )
        .await?
        {
            SubResult::Created(id) => sub_ids.push(id),
            SubResult::Declined => {}
            SubResult::Unauthorized => return Ok(ChannelSubOutcome::Unauthorized),
        }
    }
    if auth.wants_shoutouts() {
        for sub_type in ["channel.shoutout.create", "channel.shoutout.receive"] {
            match subscribe(client, auth, session_id, broadcaster_id, sub_type, "1").await? {
                SubResult::Created(id) => sub_ids.push(id),
                SubResult::Declined => {}
                SubResult::Unauthorized => return Ok(ChannelSubOutcome::Unauthorized),
            }
        }
    }
    if auth.wants_own_channel(broadcaster_id) {
        for (sub_type, version) in [
            ("stream.online", "1"),
            ("stream.offline", "1"),
            ("channel.update", "2"),
        ] {
            match subscribe_broadcaster(client, auth, session_id, broadcaster_id, sub_type, version)
                .await?
            {
                SubResult::Created(id) => sub_ids.push(id),
                SubResult::Declined => {}
                SubResult::Unauthorized => return Ok(ChannelSubOutcome::Unauthorized),
            }
        }
    }
    if auth.wants_shared_chat(broadcaster_id) {
        for sub_type in [
            "channel.shared_chat.begin",
            "channel.shared_chat.update",
            "channel.shared_chat.end",
        ] {
            match subscribe_broadcaster(client, auth, session_id, broadcaster_id, sub_type, "1")
                .await?
            {
                SubResult::Created(id) => sub_ids.push(id),
                SubResult::Declined => {}
                SubResult::Unauthorized => return Ok(ChannelSubOutcome::Unauthorized),
            }
        }
    }
    if auth.wants_hype_train(broadcaster_id) {
        for sub_type in [
            "channel.hype_train.begin",
            "channel.hype_train.progress",
            "channel.hype_train.end",
        ] {
            match subscribe_broadcaster(client, auth, session_id, broadcaster_id, sub_type, "2")
                .await?
            {
                SubResult::Created(id) => sub_ids.push(id),
                SubResult::Declined => {}
                SubResult::Unauthorized => return Ok(ChannelSubOutcome::Unauthorized),
            }
        }
    }
    if auth.wants_polls(broadcaster_id) {
        for sub_type in [
            "channel.poll.begin",
            "channel.poll.progress",
            "channel.poll.end",
        ] {
            match subscribe_broadcaster(client, auth, session_id, broadcaster_id, sub_type, "1")
                .await?
            {
                SubResult::Created(id) => sub_ids.push(id),
                SubResult::Declined => {}
                SubResult::Unauthorized => return Ok(ChannelSubOutcome::Unauthorized),
            }
        }
    }
    if auth.wants_predictions(broadcaster_id) {
        for sub_type in [
            "channel.prediction.begin",
            "channel.prediction.progress",
            "channel.prediction.lock",
            "channel.prediction.end",
        ] {
            match subscribe_broadcaster(client, auth, session_id, broadcaster_id, sub_type, "1")
                .await?
            {
                SubResult::Created(id) => sub_ids.push(id),
                SubResult::Declined => {}
                SubResult::Unauthorized => return Ok(ChannelSubOutcome::Unauthorized),
            }
        }
    }
    if auth.wants_ads(broadcaster_id) {
        match subscribe_broadcaster(
            client,
            auth,
            session_id,
            broadcaster_id,
            "channel.ad_break.begin",
            "1",
        )
        .await?
        {
            SubResult::Created(id) => sub_ids.push(id),
            SubResult::Declined => {}
            SubResult::Unauthorized => return Ok(ChannelSubOutcome::Unauthorized),
        }
    }
    if auth.wants_bits(broadcaster_id) {
        match subscribe_broadcaster(
            client,
            auth,
            session_id,
            broadcaster_id,
            "channel.bits.use",
            "1",
        )
        .await?
        {
            SubResult::Created(id) => sub_ids.push(id),
            SubResult::Declined => {}
            SubResult::Unauthorized => return Ok(ChannelSubOutcome::Unauthorized),
        }
    }
    if auth.wants_redemptions(broadcaster_id) {
        for sub_type in [
            "channel.channel_points_custom_reward_redemption.add",
            "channel.channel_points_custom_reward_redemption.update",
        ] {
            match subscribe_broadcaster(client, auth, session_id, broadcaster_id, sub_type, "1")
                .await?
            {
                SubResult::Created(id) => sub_ids.push(id),
                SubResult::Declined => {}
                SubResult::Unauthorized => return Ok(ChannelSubOutcome::Unauthorized),
            }
        }
    }
    if auth.wants_goals(broadcaster_id) {
        for sub_type in [
            "channel.goal.begin",
            "channel.goal.progress",
            "channel.goal.end",
        ] {
            match subscribe_broadcaster(client, auth, session_id, broadcaster_id, sub_type, "1")
                .await?
            {
                SubResult::Created(id) => sub_ids.push(id),
                SubResult::Declined => {}
                SubResult::Unauthorized => return Ok(ChannelSubOutcome::Unauthorized),
            }
        }
    }
    if auth.wants_charity(broadcaster_id) {
        for sub_type in [
            "channel.charity_campaign.start",
            "channel.charity_campaign.progress",
            "channel.charity_campaign.stop",
        ] {
            match subscribe_broadcaster(client, auth, session_id, broadcaster_id, sub_type, "1")
                .await?
            {
                SubResult::Created(id) => sub_ids.push(id),
                SubResult::Declined => {}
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
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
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
    dur: std::time::Duration,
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
        assert!(matches!(
            handle_frame(
                &frame,
                &mut channels,
                &mut whisper_sinks,
                &mut whisper_sub_id
            )
            .await,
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
        match handle_frame(
            &frame,
            &mut channels,
            &mut whisper_sinks,
            &mut whisper_sub_id,
        )
        .await
        {
            FrameAction::Reconnect(url) => {
                assert_eq!(url, "wss://eventsub.wss.twitch.tv/ws?k=1");
            }
            FrameAction::Continue => panic!("expected FrameAction::Reconnect"),
        }
    }
}
