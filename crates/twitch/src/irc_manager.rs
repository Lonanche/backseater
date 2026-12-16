//! App-wide **shared** Twitch IRC connections, multiplexing every tab's channel
//! onto one pair of sockets.
//!
//! The app holds exactly **two** IRC connections regardless of how many channels
//! are open: one **read** connection that receives PRIVMSG/USERNOTICE/etc. for
//! every joined channel, and one **write** connection dedicated to sending (so a
//! flood of inbound chat can't delay outgoing messages). The old design here
//! opened one socket *per tab*, so a user with 15 authenticated Twitch tabs
//! logged in 15 times as the same account — risking Twitch's per-account
//! connection limits.
//!
//! This manager instead owns, per [`AuthKey`] (anonymous, or one specific
//! logged-in user), a **shared read client** and — when authenticated — a
//! **shared write client**. Tabs [`register`] a `(channel, sink)` and get back an
//! [`Registration`] guard; the manager JOINs the channel on the read socket and
//! routes each incoming message to the registered sinks by `#channel`. A channel
//! can hold **several sinks at once** (two channel models sharing one Twitch
//! channel under different channel-set keys, or an old connection overlapping
//! its replacement during a tab edit) — each registration has a unique id, so a
//! guard's drop removes exactly its own sink, and the channel is only PARTed
//! when its last sink unregisters. Sends and replies for a channel are handed to
//! the write client; our sent messages arrive back on the separate read client.
//!
//! A background [`socket_task`] runs the connection(s), reconnecting with backoff.
//! On each fresh session it re-JOINs every registered channel through a
//! **leaky-bucket join limiter** (18 joins / 12.5s, under Twitch's rate
//! limit). Registration/sending is driven by an internal command
//! channel so nothing holds a lock across an await, exactly like
//! [`crate::eventsub_manager`].
//!
//! A new login (different credentials) rebinds the manager: the old task retires
//! (its sockets close) and a fresh one starts; the controller's login-watch
//! re-registers each tab, so channels migrate from the anonymous socket to the
//! authenticated one automatically.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use bks_core::Platform;
use bks_platform::{ChatEvent, ChatModes, ChatSink};
use tokio::sync::mpsc;

use crate::connector::{
    SelfState, TwitchAuth, build_channel_meta, clearchat_event, privmsg_to_message,
    usernotice_event,
};
use crate::irc_client::{IrcClient, IrcEvent};

/// JOIN leaky-bucket (Chatterino's values): at most 18 JOINs per 12.5s window
/// (Twitch rate-limits joins to ~20/10s; 18/12.5s stays comfortably under).
const JOIN_RATELIMIT_BUDGET: usize = 18;
const JOIN_RATELIMIT_COOLDOWN: std::time::Duration = std::time::Duration::from_millis(12_500);

/// Commands the socket task reacts to.
enum Command {
    /// Add a registration: JOIN the channel (on the live session, if any, unless
    /// already joined) and route its messages into `sink` alongside any other
    /// sinks the channel has.
    Register {
        channel: String,
        id: u64,
        sink: ChatSink,
    },
    /// Remove one registration by id; PART the channel once no sinks remain.
    Unregister { channel: String, id: u64 },
    /// Send a message (or reply) to a channel via the write client. The read
    /// connection delivers it back as a real PRIVMSG, so no local echo is made.
    Send {
        channel: String,
        text: String,
        reply_parent_id: Option<String>,
    },
}

/// A live channel registration on the shared IRC connection. The channel stays
/// joined as long as this guard lives; dropping it removes this registration's
/// sink (identified by `id` — never another registration of the same channel)
/// and PARTs the channel once no sinks remain.
pub struct Registration {
    channel: String,
    id: u64,
    tx: mpsc::UnboundedSender<Command>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = self.tx.send(Command::Unregister {
            channel: std::mem::take(&mut self.channel),
            id: self.id,
        });
    }
}

impl Registration {
    /// Enqueues a message to send on the bound write client for this channel.
    pub fn send(&self, text: String, reply_parent_id: Option<String>) {
        let _ = self.tx.send(Command::Send {
            channel: self.channel.clone(),
            text,
            reply_parent_id,
        });
    }
}

struct ManagerInner {
    /// Sends commands to the running socket task. `None` until the first
    /// `register` binds it.
    tx: Mutex<Option<mpsc::UnboundedSender<Command>>>,
    /// The auth the current socket task is bound to. A different auth (login
    /// change) resets the manager so the new credentials' sockets replace the old.
    auth_key: Mutex<Option<AuthKey>>,
}

/// Identifies the connection a socket task is bound to: either anonymous or a
/// specific logged-in user (keyed on login + token so a re-login rebinds).
#[derive(Clone, PartialEq)]
enum AuthKey {
    Anonymous,
    User { login: String, token: String },
}

impl AuthKey {
    fn from_auth(auth: &Option<TwitchAuth>) -> Self {
        match auth {
            Some(a) => AuthKey::User {
                login: a.login.clone(),
                token: a.oauth_pass.clone(),
            },
            None => AuthKey::Anonymous,
        }
    }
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

/// Registers `channel` on the app-wide shared IRC connection matching `auth`
/// (anonymous or the logged-in user), routing its messages into `sink`. Returns a
/// guard that keeps the channel joined until dropped.
///
/// Must run on the tokio runtime (it spawns the socket task on first use / rebind).
pub fn register(auth: Option<TwitchAuth>, channel: String, sink: ChatSink) -> Registration {
    let manager = manager();
    let key = AuthKey::from_auth(&auth);

    // Bind (or rebind on a login change, or recover if the previous socket_task
    // retired after AuthFailed) under the mutexes, cloning `tx` before unlocking
    // so this registration cannot send onto a different auth's socket.
    let tx = {
        let mut cur = manager.auth_key.lock().unwrap();
        let mut tx_slot = manager.tx.lock().unwrap();
        if cur.as_ref() != Some(&key) || tx_slot.as_ref().is_none_or(|tx| tx.is_closed()) {
            let (tx, rx) = mpsc::unbounded_channel::<Command>();
            *tx_slot = Some(tx);
            *cur = Some(key);
            tokio::spawn(async move { socket_task(auth, rx).await });
        }
        tx_slot.as_ref().expect("tx bound").clone()
    };

    // Process-unique, so an old guard's deferred drop (its connection winding
    // down after a rebind or tab edit) can never unregister a successor's
    // registration of the same channel.
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let _ = tx.send(Command::Register {
        channel: channel.clone(),
        id,
        sink,
    });

    Registration { channel, id, tx }
}

/// One registration's routing state: its sink plus the per-connection flags
/// that used to live on the channel (each sink is one channel model's stream,
/// so each needs its own `ChannelMeta`/modes handshake).
struct SinkState {
    sink: ChatSink,
    /// Whether this sink has received the channel's `ChannelMeta` yet (from
    /// ROOMSTATE, the first PRIVMSG, or the cached id on a late attach) — so a
    /// reconnect's fresh ROOMSTATE doesn't re-emit it (which would re-fetch
    /// emotes/badges + re-run history).
    channel_meta_sent: bool,
    /// Whether this sink has received a modes snapshot this session. The first
    /// ROOMSTATE of a session always emits (even if nothing differs from our
    /// merged state) so a mode toggled while we were disconnected can't leave
    /// the UI stale; after that only real changes emit.
    modes_synced: bool,
}

impl SinkState {
    fn new(sink: ChatSink) -> Self {
        Self {
            sink,
            channel_meta_sent: false,
            modes_synced: false,
        }
    }
}

/// One channel's routing state on the shared connection: every registered sink
/// (keyed by registration id) plus the channel-level facts they share.
struct Channel {
    sinks: HashMap<u64, SinkState>,
    /// The channel's numeric room id, learned from the first ROOMSTATE/PRIVMSG
    /// and kept across reconnects (it's stable). Lets a sink that registers onto
    /// an *already joined* channel get its `ChannelMeta` immediately — no fresh
    /// ROOMSTATE arrives without a re-JOIN.
    channel_id: Option<String>,
    /// The channel's current chat-restriction modes, merged from (partial)
    /// ROOMSTATEs so each emitted `ChatEvent::ChatModes` is a full snapshot.
    modes: ChatModes,
}

impl Channel {
    fn new(id: u64, sink: ChatSink) -> Self {
        Self {
            sinks: HashMap::from([(id, SinkState::new(sink))]),
            channel_id: None,
            modes: ChatModes::default(),
        }
    }
}

/// Adds a registration's sink to the channel map, returning whether this
/// *created* the channel entry (i.e. a live session must JOIN it). Shared by the
/// in-session Register arm and the backoff-sleep command drain.
fn add_sink(
    channels: &mut HashMap<String, Channel>,
    channel: String,
    id: u64,
    sink: ChatSink,
) -> bool {
    use std::collections::hash_map::Entry;
    match channels.entry(channel) {
        Entry::Occupied(mut e) => {
            e.get_mut().sinks.insert(id, SinkState::new(sink));
            false
        }
        Entry::Vacant(e) => {
            e.insert(Channel::new(id, sink));
            true
        }
    }
}

/// Removes a registration's sink by id, returning whether the channel entry is
/// now gone (i.e. a live session should PART it). An unknown channel/id (a
/// stale guard from a retired connection) is a no-op.
fn remove_sink(channels: &mut HashMap<String, Channel>, channel: &str, id: u64) -> bool {
    let Some(ch) = channels.get_mut(channel) else {
        return false;
    };
    ch.sinks.remove(&id);
    if ch.sinks.is_empty() {
        channels.remove(channel);
        true
    } else {
        false
    }
}

/// Sends the channel's `ChannelMeta` to every sink that hasn't had one yet
/// (no-op until the channel id is known).
async fn send_pending_meta(ch: &mut Channel, channel: &str) {
    let Some(id) = &ch.channel_id else { return };
    for s in ch.sinks.values_mut() {
        if !s.channel_meta_sent {
            s.channel_meta_sent = true;
            let _ = s
                .sink
                .send(ChatEvent::Channel(build_channel_meta(channel, id)))
                .await;
        }
    }
}

/// Fans one event out to every sink of a channel without awaiting on slow sinks
/// inside the shared socket loop (so one stalled tab cannot block all others).
async fn fan_out(ch: &Channel, event: ChatEvent) {
    let mut event = Some(event);
    let mut sinks = ch.sinks.iter().peekable();
    while let Some((&id, s)) = sinks.next() {
        let payload = if sinks.peek().is_some() {
            event.clone().expect("payload present until the last sink")
        } else {
            event.take().expect("payload present for the last sink")
        };
        if let Err(bks_platform::TrySendError::Full(_)) = s.sink.try_send(payload) {
            tracing::debug!("dropping Twitch IRC event for stalled sink {id}");
        }
    }
}

/// A leaky-bucket rate limiter for JOINs (budget tokens per cooldown
/// window). `try_take()` reserves a slot when one is free, or returns the
/// instant the next slot opens so the caller can drive a non-blocking timer.
struct JoinBucket {
    /// Instants at which past JOINs were sent, oldest first; entries older than
    /// one cooldown window are pruned on each attempt.
    sent: std::collections::VecDeque<std::time::Instant>,
}

impl JoinBucket {
    fn new() -> Self {
        Self {
            sent: std::collections::VecDeque::new(),
        }
    }

    /// Consumes a JOIN slot now, or returns the `tokio::time::Instant` when
    /// the oldest in-window JOIN ages out without blocking the caller loop.
    fn try_take(&mut self) -> Result<(), tokio::time::Instant> {
        let now = std::time::Instant::now();
        while let Some(&front) = self.sent.front() {
            if now.duration_since(front) >= JOIN_RATELIMIT_COOLDOWN {
                self.sent.pop_front();
            } else {
                break;
            }
        }
        if self.sent.len() >= JOIN_RATELIMIT_BUDGET {
            let front = *self.sent.front().unwrap();
            let delay = JOIN_RATELIMIT_COOLDOWN.saturating_sub(now.duration_since(front));
            return Err(tokio::time::Instant::now() + delay);
        }
        self.sent.push_back(now);
        Ok(())
    }
}

/// Drives the shared connection for one auth until the command sender is dropped
/// (login change / manager reset). Reconnects with backoff internally.
async fn socket_task(auth: Option<TwitchAuth>, mut commands: mpsc::UnboundedReceiver<Command>) {
    // The set of registered channels survives reconnects; only their live JOIN /
    // self-state is rebuilt each session.
    let mut channels: HashMap<String, Channel> = HashMap::new();
    let mut attempt: u32 = 0;

    loop {
        let started = std::time::Instant::now();
        let outcome = run_session(&auth, &mut channels, &mut commands).await;
        // A reconnect re-JOINs and re-observes ROOMSTATE, so reset the per-session
        // flags (but keep the channels + sinks + cached channel ids).
        for ch in channels.values_mut() {
            for s in ch.sinks.values_mut() {
                s.channel_meta_sent = false;
                s.modes_synced = false;
            }
        }
        match outcome {
            SessionOutcome::Shutdown => break, // command sender dropped — task retired
            SessionOutcome::AuthFailed(err) => {
                tracing::warn!("twitch IRC authentication failed: {err:#}; stopping reconnects");
                for ch in channels.values() {
                    for s in ch.sinks.values() {
                        let _ = s
                            .sink
                            .send(ChatEvent::Error(
                                "Twitch login expired or invalid — log in again in Settings → Account"
                                    .to_string(),
                            ))
                            .await;
                    }
                }
                break;
            }
            SessionOutcome::Transient(err) => {
                // A session that held for a while is a fresh outage, not a
                // continuation of the previous backoff.
                if started.elapsed() > std::time::Duration::from_secs(60) {
                    attempt = 0;
                }
                let delay = bks_core::reconnect_delay(attempt);
                // First failure of an outage is user-visible on every channel; the
                // retries behind it are just logged so a flapping network doesn't
                // fill chat with error rows.
                if attempt == 0 {
                    for ch in channels.values() {
                        for s in ch.sinks.values() {
                            let _ = s
                                .sink
                                .send(ChatEvent::Error(format!(
                                    "twitch error: {err:#} — reconnecting in {}s",
                                    delay.as_secs()
                                )))
                                .await;
                        }
                    }
                } else {
                    tracing::warn!("twitch reconnect attempt {attempt} failed: {err:#}");
                }
                if sleep_or_shutdown(delay, &mut channels, &mut commands).await {
                    break;
                }
                attempt += 1;
            }
        }
    }
}

enum SessionOutcome {
    /// The command channel closed — the task should retire.
    Shutdown,
    /// Twitch rejected our OAuth token — surface once and stop reconnecting.
    AuthFailed(anyhow::Error),
    /// A transient failure (socket drop, connect error, reconnect request).
    Transient(anyhow::Error),
}

fn is_auth_failure(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        let lower = cause.to_string().to_ascii_lowercase();
        lower.contains("authentication failed") || lower.contains("improperly formatted auth")
    })
}

/// Runs one connection session: connect the read (and, when authed, write)
/// client, JOIN every registered channel, then pump incoming messages + commands
/// until a socket dies or the command channel closes.
async fn run_session(
    auth: &Option<TwitchAuth>,
    channels: &mut HashMap<String, Channel>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> SessionOutcome {
    use anyhow::Context;

    // The read client receives chat for every channel. When authenticated we open
    // a second, write client: sends go out on it, and it also
    // receives USERSTATE/NOTICE responses to our sends. Anonymous connections have
    // no write client (sending errors upstream before reaching here).
    let mut read = match connect(auth).await.context("connecting to Twitch (read)") {
        Ok(c) => c,
        Err(err) if is_auth_failure(&err) => return SessionOutcome::AuthFailed(err),
        Err(err) => return SessionOutcome::Transient(err),
    };
    let mut write = if auth.is_some() {
        match connect(auth).await.context("connecting to Twitch (write)") {
            Ok(c) => Some(c),
            Err(err) if is_auth_failure(&err) => return SessionOutcome::AuthFailed(err),
            Err(err) => return SessionOutcome::Transient(err),
        }
    } else {
        None
    };

    let mut join_bucket = JoinBucket::new();
    let mut pending_joins: std::collections::VecDeque<String> = channels.keys().cloned().collect();
    let mut next_join_at =
        match pump_joins(&mut read, &mut pending_joins, &mut join_bucket, channels).await {
            Ok(due) => due,
            Err(err) => return SessionOutcome::Transient(err),
        };

    // Proactive IRC keepalive: if a socket is completely silent for 180s
    // (quiet channel, lurking write socket, or half-open TCP after OS sleep),
    // send a PING and reconnect if Twitch doesn't answer within 30s.
    const IDLE_PING: std::time::Duration = std::time::Duration::from_secs(180);
    const PONG_GRACE: std::time::Duration = std::time::Duration::from_secs(30);
    let mut ping_sent = false;
    let mut read_deadline = tokio::time::Instant::now() + IDLE_PING;
    let mut write_ping_sent = false;
    let mut write_deadline = write
        .is_some()
        .then(|| tokio::time::Instant::now() + IDLE_PING);

    loop {
        tokio::select! {
            biased;
            cmd = commands.recv() => match cmd {
                None => return SessionOutcome::Shutdown,
                Some(Command::Register { channel, id, sink }) => {
                    if add_sink(channels, channel.clone(), id, sink) {
                        if !pending_joins.iter().any(|c| c == &channel) {
                            pending_joins.push_back(channel);
                        }
                        match pump_joins(&mut read, &mut pending_joins, &mut join_bucket, channels).await {
                            Ok(due) => next_join_at = due,
                            Err(err) => return SessionOutcome::Transient(err),
                        }
                    } else if let Some(ch) = channels.get_mut(&channel) {
                        // The channel is already joined, so no fresh ROOMSTATE
                        // will arrive for this sink — hand it the cached
                        // identity + modes snapshot directly (the id is stable
                        // across sessions; on the rare attach before the first
                        // ROOMSTATE it just waits for that like the first sink).
                        if ch.channel_id.is_some() {
                            send_pending_meta(ch, &channel).await;
                            if let Some(s) = ch.sinks.get_mut(&id) {
                                s.modes_synced = true;
                                if let Err(bks_platform::TrySendError::Full(_)) =
                                    s.sink.try_send(ChatEvent::ChatModes {
                                        platform: Platform::Twitch,
                                        modes: ch.modes,
                                    })
                                {
                                    tracing::debug!("dropping initial Twitch ChatModes for stalled sink {id}");
                                }
                            }
                        }
                    }
                }
                Some(Command::Unregister { channel, id }) => {
                    if remove_sink(channels, &channel, id) {
                        let was_pending = pending_joins.iter().any(|c| c == &channel);
                        pending_joins.retain(|c| c != &channel);
                        if pending_joins.is_empty() {
                            next_join_at = None;
                        }
                        if !was_pending {
                            let clean: String = channel
                                .chars()
                                .filter(|&c| !matches!(c, '\r' | '\n' | ' '))
                                .collect();
                            let part = format!("PART {clean}\r\n");
                            let _ = read.send_raw(part.as_str()).await;
                        }
                    }
                }
                Some(Command::Send { channel, text, reply_parent_id }) => {
                    if let Some(w) = write.as_mut()
                        && let Err(err) = send_message(
                            w, channels, &channel, &text,
                            reply_parent_id.as_deref(),
                        ).await {
                            return SessionOutcome::Transient(
                                err.context("Twitch IRC write connection failed"),
                            );
                        }
                }
            },
            _ = sleep_until_opt(next_join_at) => {
                match pump_joins(&mut read, &mut pending_joins, &mut join_bucket, channels).await {
                    Ok(due) => next_join_at = due,
                    Err(err) => return SessionOutcome::Transient(err),
                }
            }
            ev = read.recv() => {
                ping_sent = false;
                read_deadline = tokio::time::Instant::now() + IDLE_PING;
                match ev.context("receiving message") {
                    Ok(IrcEvent::WsPing(data)) => {
                        if let Err(err) = read.ws_pong(data).await {
                            return SessionOutcome::Transient(err);
                        }
                    }
                    Ok(IrcEvent::Message(msg)) => {
                        match handle_read(&mut read, &msg, channels).await {
                            Ok(true) => {
                                pending_joins.clear();
                                pending_joins.extend(channels.keys().cloned());
                                match pump_joins(&mut read, &mut pending_joins, &mut join_bucket, channels).await {
                                    Ok(due) => next_join_at = due,
                                    Err(err) => return SessionOutcome::Transient(err),
                                }
                            }
                            Ok(false) => {}
                            Err(err) if is_auth_failure(&err) => {
                                return SessionOutcome::AuthFailed(err);
                            }
                            Err(err) => return SessionOutcome::Transient(err),
                        }
                    }
                    Err(err) => return SessionOutcome::Transient(err),
                }
            }
            _ = tokio::time::sleep_until(read_deadline) => {
                if ping_sent {
                    return SessionOutcome::Transient(anyhow::anyhow!(
                        "Twitch IRC read connection timed out waiting for PONG"
                    ));
                }
                if let Err(err) = read.send_raw("PING :backseater\r\n").await {
                    return SessionOutcome::Transient(err.context("sending IRC keepalive PING"));
                }
                ping_sent = true;
                read_deadline = tokio::time::Instant::now() + PONG_GRACE;
            }
            // Drain the write client's incoming stream (USERSTATE/NOTICE/PONG
            // responses). `recv()` never resolves when there's no write client.
            ev = recv_opt(write.as_mut()) => {
                write_ping_sent = false;
                write_deadline = Some(tokio::time::Instant::now() + IDLE_PING);
                match ev.context("receiving message (write)") {
                    Ok(IrcEvent::WsPing(data)) => {
                        if let Err(err) = write.as_mut().unwrap().ws_pong(data).await {
                            return SessionOutcome::Transient(err);
                        }
                    }
                    Ok(IrcEvent::Message(msg)) => {
                        match handle_write(write.as_mut().unwrap(), &msg, channels).await {
                            Ok(()) => {}
                            Err(err) if is_auth_failure(&err) => {
                                return SessionOutcome::AuthFailed(err);
                            }
                            Err(err) => return SessionOutcome::Transient(err),
                        }
                    }
                    Err(err) => return SessionOutcome::Transient(err),
                }
            }
            _ = sleep_until_opt(write_deadline) => {
                if write_ping_sent {
                    return SessionOutcome::Transient(anyhow::anyhow!(
                        "Twitch IRC write connection timed out waiting for PONG"
                    ));
                }
                if let Some(w) = write.as_mut()
                    && let Err(err) = w.send_raw("PING :backseater\r\n").await {
                        return SessionOutcome::Transient(
                            err.context("sending IRC write keepalive PING"),
                        );
                    }
                write_ping_sent = true;
                write_deadline = Some(tokio::time::Instant::now() + PONG_GRACE);
            }
        }
    }
}

async fn sleep_until_opt(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

/// Connects an IRC client, authenticated when `auth` is present.
async fn connect(auth: &Option<TwitchAuth>) -> anyhow::Result<IrcClient> {
    IrcClient::connect(auth.clone()).await
}

/// Drains as many pending channel JOINs as `bucket` allows without sleeping.
/// Returns `Some(ready_at)` when rate-limited so the caller can re-enter via timer.
async fn pump_joins(
    read: &mut IrcClient,
    pending: &mut std::collections::VecDeque<String>,
    bucket: &mut JoinBucket,
    channels: &HashMap<String, Channel>,
) -> anyhow::Result<Option<tokio::time::Instant>> {
    use anyhow::Context;
    while let Some(channel) = pending.front() {
        if !channels.contains_key(channel) {
            pending.pop_front();
            continue;
        }
        match bucket.try_take() {
            Ok(()) => {
                let ch = pending.pop_front().expect("front checked");
                read.join(&ch)
                    .await
                    .with_context(|| format!("joining {ch}"))?;
            }
            Err(ready_at) => return Ok(Some(ready_at)),
        }
    }
    Ok(None)
}

/// Awaits the next event from an optional write client, never resolving when
/// there is none (so the `select!` branch is effectively disabled).
async fn recv_opt(write: Option<&mut IrcClient>) -> anyhow::Result<IrcEvent> {
    match write {
        Some(c) => c.recv().await,
        None => std::future::pending().await,
    }
}

/// Handles one message off the read connection: route chat/notices to the owning
/// channel's sink, answer pings, and return `Ok(true)` when Twitch requests a RECONNECT.
async fn handle_read(
    read: &mut IrcClient,
    msg: &tmi::IrcMessage,
    channels: &mut HashMap<String, Channel>,
) -> anyhow::Result<bool> {
    use anyhow::Context;
    let typed = match msg.as_typed() {
        Ok(t) => t,
        Err(err) => {
            tracing::debug!("skipping malformed Twitch IRC message: {err}");
            return Ok(false);
        }
    };
    let mut reconnected = false;
    match typed {
        tmi::Message::RoomState(rs) => {
            let key = channel_key(rs.channel());
            if let Some(ch) = channels.get_mut(&key) {
                ch.channel_id = Some(rs.channel_id().to_string());
                send_pending_meta(ch, rs.channel()).await;
                let changed = merge_roomstate(&mut ch.modes, &rs);
                for (&id, s) in &mut ch.sinks {
                    if changed || !s.modes_synced {
                        s.modes_synced = true;
                        if let Err(bks_platform::TrySendError::Full(_)) =
                            s.sink.try_send(ChatEvent::ChatModes {
                                platform: Platform::Twitch,
                                modes: ch.modes,
                            })
                        {
                            tracing::debug!("dropping Twitch ChatModes for stalled sink {id}");
                        }
                    }
                }
            }
        }
        tmi::Message::Privmsg(pm) => {
            let key = channel_key(pm.channel());
            if let Some(ch) = channels.get_mut(&key) {
                ch.channel_id = Some(pm.channel_id().to_string());
                send_pending_meta(ch, pm.channel()).await;
                let first_message = msg.tag(tmi::Tag::FirstMsg) == Some("1");
                let returning_chatter = msg.tag("returning-chatter") == Some("1");
                let message = privmsg_to_message(
                    pm.channel(),
                    &pm,
                    crate::connector::PrivmsgExtras {
                        first_message,
                        returning_chatter,
                        raw_gifs: msg.tag("gifs").unwrap_or_default(),
                        badge_info: msg.tag("badge-info"),
                        animation_id: msg.tag("animation-id"),
                        shared: crate::shared_chat::SharedChatTags {
                            room_id: msg.tag("source-room-id"),
                            badges: msg.tag("source-badges"),
                            badge_info: msg.tag("source-badge-info"),
                        },
                    },
                );
                fan_out(ch, crate::cheers::privmsg_event(message, msg.tag("bits"))).await;
            }
        }
        tmi::Message::UserState(us) => {
            if let Some(ch) = channels.get(&channel_key(us.channel())) {
                let state = SelfState::from_userstate(&us);
                fan_out(
                    ch,
                    ChatEvent::ModStatus {
                        platform: Platform::Twitch,
                        is_mod: state.is_moderator(),
                        is_broadcaster: state.is_broadcaster(),
                    },
                )
                .await;
            }
        }
        tmi::Message::ClearChat(cc) => {
            if let Some(ch) = channels.get(&channel_key(cc.channel())) {
                fan_out(ch, clearchat_event(&cc, false)).await;
            }
        }
        tmi::Message::ClearMsg(cm) => {
            if let Some(ch) = channels.get(&channel_key(cm.channel())) {
                fan_out(
                    ch,
                    ChatEvent::DeleteMessage {
                        platform: Platform::Twitch,
                        message_id: cm.target_message_id().to_string(),
                    },
                )
                .await;
            }
        }
        tmi::Message::UserNotice(un) => {
            if let Some(ch) = channels.get(&channel_key(un.channel()))
                && let Some(event) = usernotice_event(&un, &msg.as_ref())
            {
                fan_out(ch, event).await;
            }
        }
        tmi::Message::Notice(notice) => handle_notice(&notice, channels).await,
        // Twitch asked us to reconnect: reconnect this same read client in place
        // and re-JOIN every channel via `pending_joins`. Reset per-session flags
        // so ROOMSTATE triggers gap-fill and mode sync.
        tmi::Message::Reconnect => {
            read.reconnect().await.context("reconnecting")?;
            for ch in channels.values_mut() {
                for s in ch.sinks.values_mut() {
                    s.channel_meta_sent = false;
                    s.modes_synced = false;
                }
            }
            reconnected = true;
        }
        tmi::Message::Ping(ping) => {
            read.pong(&ping).await.context("ponging")?;
        }
        _ => {}
    }
    Ok(reconnected)
}

/// Handles write-side keepalives and rejections of our outgoing messages.
async fn handle_write(
    write: &mut IrcClient,
    msg: &tmi::IrcMessage,
    channels: &HashMap<String, Channel>,
) -> anyhow::Result<()> {
    use anyhow::Context;
    let typed = match msg.as_typed() {
        Ok(t) => t,
        Err(err) => {
            tracing::debug!("skipping malformed Twitch IRC write message: {err}");
            return Ok(());
        }
    };
    match typed {
        tmi::Message::Reconnect => {
            write.reconnect().await.context("reconnecting (write)")?;
        }
        tmi::Message::Ping(ping) => {
            write.pong(&ping).await.context("ponging (write)")?;
        }
        tmi::Message::Notice(notice) => handle_notice(&notice, channels).await,
        _ => {}
    }
    Ok(())
}

fn rejection_action_url(
    notice_id: Option<&str>,
    notice_text: &str,
    channel: Option<&str>,
) -> Option<String> {
    let channel = channel.filter(|c| !c.trim().is_empty())?;
    let actionable_id = notice_id.is_some_and(|id| {
        matches!(
            id,
            "msg_requires_verified_phone_number"
                | "msg_verified_email"
                | "msg_requires_verified_account"
                | "msg_followersonly"
                | "msg_followersonly_followed"
                | "msg_followersonly_zero"
                | "msg_subsonly"
                | "msg_chat_rules"
                | "msg_warned"
                | "msg_chat_warning"
        ) || id.contains("verified")
            || id.contains("warning")
            || id.contains("warned")
            || id.contains("rules")
    });
    let lower = notice_text.to_ascii_lowercase();
    let actionable_text = lower.contains("chat rules")
        || lower.contains("acknowledge")
        || lower.contains("verified phone")
        || lower.contains("verified email");
    (actionable_id || actionable_text)
        .then(|| Platform::Twitch.channel_url(&bks_core::channel_login(channel)))
}

async fn handle_notice(notice: &tmi::Notice<'_>, channels: &HashMap<String, Channel>) {
    // msg_* notices explain rejected/held messages. Mode changes already arrive
    // through ROOMSTATE/EventSub; don't repeat those as errors. Untagged notices
    // include connection/authentication failures and still need to be visible.
    if let Some(id) = notice.id()
        && !id.starts_with("msg_")
        && !matches!(id, "tos_ban" | "unrecognized_cmd")
    {
        return;
    }
    let text = format!("Twitch: {}", notice.text());
    let event = match rejection_action_url(notice.id(), notice.text(), notice.channel()) {
        Some(url) => ChatEvent::ActionError(Box::new(bks_platform::ActionError {
            text,
            action_label: "Open on Twitch ↗".to_string(),
            action_url: url,
        })),
        None => ChatEvent::Error(text),
    };
    if let Some(channel) = notice.channel() {
        if let Some(ch) = channels.get(&channel_key(channel)) {
            fan_out(ch, event).await;
        }
    } else {
        for ch in channels.values() {
            fan_out(ch, event.clone()).await;
        }
    }
}

/// Sends a message (or reply) on the write client. We do NOT synthesize a local
/// echo: the shared **read** connection is a separate session logged in as the
/// same user, so Twitch broadcasts our sent message back to it as a normal
/// PRIVMSG (which then renders with our real badges/color/id). A local echo would
/// double every message we send — only the read connection joins channels, and
/// it receives the write connection's messages.
async fn send_message(
    write: &mut IrcClient,
    channels: &HashMap<String, Channel>,
    channel: &str,
    text: &str,
    reply_parent_id: Option<&str>,
) -> anyhow::Result<()> {
    let Some(ch) = channels.get(&channel_key(channel)) else {
        return Ok(());
    };
    // Strip CR/LF from all interpolated IRC fields so untrusted input can never
    // inject raw IRC commands onto the authenticated write socket.
    let clean_channel: String = channel
        .chars()
        .filter(|&c| c != '\r' && c != '\n')
        .collect();
    let clean_text = text.replace(['\r', '\n'], " ");
    let clean_reply: Option<String> = reply_parent_id.and_then(|id| {
        let cleaned: String = id
            .chars()
            .filter(|&c| c != '\r' && c != '\n' && c != ';' && c != ' ')
            .collect();
        (!cleaned.is_empty()).then_some(cleaned)
    });
    if let Err(err) = write
        .send_privmsg(&clean_channel, &clean_text, clean_reply.as_deref())
        .await
    {
        // The user's message didn't go out — show it and bubble the error up so
        // the session reconnects the dead write socket.
        fan_out(ch, ChatEvent::Error(format!("twitch send failed: {err}"))).await;
        return Err(err);
    }
    Ok(())
}

/// Merges a ROOMSTATE into the channel's current modes, returning whether
/// anything changed. Twitch's ROOMSTATE is a *delta*: the one sent on JOIN
/// carries every tag, later ones only the changed tag (tmi maps a missing tag
/// to `None` = no change). `followers-only` folds its enabled-with-no-minimum
/// case into a zero duration; a zero `slow` means slow mode is off.
fn merge_roomstate(modes: &mut ChatModes, rs: &tmi::RoomState) -> bool {
    let before = *modes;
    if let Some(on) = rs.emote_only() {
        modes.emote_only = on;
    }
    if let Some(fo) = rs.followers_only() {
        modes.followers_only = match fo {
            tmi::FollowersOnly::Disabled => None,
            tmi::FollowersOnly::Enabled(min) => Some(min.unwrap_or_default()),
        };
    }
    if let Some(on) = rs.r9k() {
        modes.unique = on;
    }
    if let Some(d) = rs.slow() {
        modes.slow = (!d.is_zero()).then_some(d);
    }
    if let Some(on) = rs.subs_only() {
        modes.subscribers_only = on;
    }
    before != *modes
}

/// The routing key for a channel: `#name` lowercased, matching how tabs register.
fn channel_key(channel: &str) -> String {
    format!("#{}", bks_core::channel_login(channel))
}

/// Sleeps for `dur` but wakes early (returning `true`) if the command channel
/// closes meanwhile, so a retired task doesn't dawdle in a backoff sleep.
/// Commands arriving during the sleep are **applied to the channel map**, not
/// discarded (the old version dropped them: a tab registered during a backoff
/// was never joined, and a dropped Unregister leaked its sink + JOIN forever) —
/// the upcoming session JOINs everything registered, so no join happens here.
/// A `Send` has no connection to go out on; its channel's sinks get the error.
async fn sleep_or_shutdown(
    dur: std::time::Duration,
    channels: &mut HashMap<String, Channel>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> bool {
    let deadline = tokio::time::Instant::now() + dur;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return false,
            cmd = commands.recv() => match cmd {
                None => return true,
                Some(Command::Register { channel, id, sink }) => {
                    add_sink(channels, channel, id, sink);
                }
                Some(Command::Unregister { channel, id }) => {
                    remove_sink(channels, &channel, id);
                }
                Some(Command::Send { channel, .. }) => {
                    if let Some(ch) = channels.get(&channel_key(&channel)) {
                        fan_out(
                            ch,
                            ChatEvent::Error(
                                "twitch send failed: not connected (reconnecting)".to_string(),
                            ),
                        ).await;
                    }
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tmi::{FromIrc, IrcMessageRef};

    fn roomstate(tags: &str) -> tmi::RoomState<'static> {
        let raw = format!("@room-id=12345;{tags} :tmi.twitch.tv ROOMSTATE #oilrats");
        let irc = IrcMessageRef::parse(&raw).unwrap();
        tmi::RoomState::from_irc(irc).unwrap().into_owned()
    }

    async fn receive_notice(raw: &str, channels: &HashMap<String, Channel>) {
        let irc = IrcMessageRef::parse(raw).unwrap();
        let tmi::Message::Notice(notice) = irc.as_typed().unwrap() else {
            panic!("expected NOTICE");
        };
        handle_notice(&notice, channels).await;
    }

    #[tokio::test]
    async fn rejected_messages_preserve_twitchs_reason_in_the_affected_channel() {
        let mut channels = HashMap::new();
        let (tx, mut rx) = bks_platform::chat_channel();
        let (tx_mirror, mut rx_mirror) = bks_platform::chat_channel();
        let (tx_other, mut rx_other) = bks_platform::chat_channel();
        add_sink(&mut channels, "#chan".into(), 1, tx);
        add_sink(&mut channels, "#chan".into(), 2, tx_mirror);
        add_sink(&mut channels, "#other".into(), 3, tx_other);

        for (id, reason, expect_action) in [
            (
                "msg_slowmode",
                "Wait 7 seconds before sending again.",
                false,
            ),
            ("msg_subsonly", "A subscription is required.", true),
            ("msg_followersonly", "Follow this channel to chat.", true),
            (
                "msg_requires_verified_phone_number",
                "Verify your phone number.",
                true,
            ),
            ("msg_verified_email", "Verify your email address.", true),
            (
                "msg_chat_rules",
                "You must accept chat rules before chatting.",
                true,
            ),
            (
                "msg_warned",
                "You must acknowledge a warning before chatting.",
                true,
            ),
            (
                "msg_timedout",
                "Your timeout has 42 seconds remaining.",
                false,
            ),
            ("msg_banned", "You are banned in this channel.", false),
            ("msg_ratelimit", "You are sending too quickly.", false),
            (
                "msg_duplicate",
                "This repeats your previous message.",
                false,
            ),
            (
                "msg_rejected",
                "Your message is awaiting moderator review.",
                false,
            ),
            (
                "msg_rejected_mandatory",
                "This message is blocked by moderation settings.",
                false,
            ),
            (
                "msg_new_restriction",
                "A new chat requirement applies.",
                false,
            ),
        ] {
            receive_notice(
                &format!("@msg-id={id} :tmi.twitch.tv NOTICE #ChAn :{reason}"),
                &channels,
            )
            .await;
            for receiver in [&mut rx, &mut rx_mirror] {
                match (expect_action, receiver.try_recv()) {
                    (false, Ok(ChatEvent::Error(text))) => {
                        assert_eq!(text, format!("Twitch: {reason}"));
                    }
                    (true, Ok(ChatEvent::ActionError(err))) => {
                        assert_eq!(err.text, format!("Twitch: {reason}"));
                        assert_eq!(err.action_label, "Open on Twitch ↗");
                        assert_eq!(err.action_url, "https://www.twitch.tv/chan");
                    }
                    other => panic!("unexpected visible error for {id}: {other:?}"),
                }
                assert!(receiver.try_recv().is_err());
            }
            assert!(rx_other.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn notices_for_closed_channels_are_not_shown_elsewhere() {
        let (tx, mut rx) = bks_platform::chat_channel();
        let channels = HashMap::from([("#open".into(), Channel::new(1, tx))]);
        receive_notice(
            "@msg-id=msg_banned :tmi.twitch.tv NOTICE #closed :You cannot chat here.",
            &channels,
        )
        .await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn connection_notices_without_a_channel_reach_all_registered_channels() {
        let (tx_a, mut rx_a) = bks_platform::chat_channel();
        let (tx_b, mut rx_b) = bks_platform::chat_channel();
        let channels = HashMap::from([
            ("#a".into(), Channel::new(1, tx_a)),
            ("#b".into(), Channel::new(2, tx_b)),
        ]);
        receive_notice(
            ":tmi.twitch.tv NOTICE * :Login authentication failed",
            &channels,
        )
        .await;
        for receiver in [&mut rx_a, &mut rx_b] {
            match receiver.try_recv() {
                Ok(ChatEvent::Error(text)) => {
                    assert_eq!(text, "Twitch: Login authentication failed")
                }
                other => panic!("expected connection error, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn routine_mode_and_success_notices_do_not_become_send_errors() {
        let (tx, mut rx) = bks_platform::chat_channel();
        let channels = HashMap::from([("#chan".into(), Channel::new(1, tx))]);
        for id in [
            "slow_on",
            "slow_off",
            "subs_on",
            "emote_only_on",
            "followers_on_zero",
            "delete_message_success",
        ] {
            receive_notice(
                &format!("@msg-id={id} :tmi.twitch.tv NOTICE #chan :Settings updated."),
                &channels,
            )
            .await;
            assert!(rx.try_recv().is_err(), "unexpected error for {id}");
        }
    }

    #[test]
    fn full_roomstate_sets_every_mode() {
        let mut modes = ChatModes::default();
        let changed = merge_roomstate(
            &mut modes,
            &roomstate("emote-only=1;followers-only=10;r9k=1;slow=5;subs-only=1"),
        );
        assert!(changed);
        assert_eq!(
            modes,
            ChatModes {
                emote_only: true,
                subscribers_only: true,
                followers_only: Some(Duration::from_secs(600)),
                slow: Some(Duration::from_secs(5)),
                unique: true,
            }
        );
    }

    #[test]
    fn delta_roomstate_touches_only_its_tag() {
        let mut modes = ChatModes {
            slow: Some(Duration::from_secs(5)),
            ..Default::default()
        };
        // Emote-only flips on; slow (absent = no change) must survive.
        assert!(merge_roomstate(&mut modes, &roomstate("emote-only=1")));
        assert!(modes.emote_only);
        assert_eq!(modes.slow, Some(Duration::from_secs(5)));
        // slow=0 turns slow mode off.
        assert!(merge_roomstate(&mut modes, &roomstate("slow=0")));
        assert_eq!(modes.slow, None);
        // followers-only=-1 is off, =0 is "any follower" (zero minimum).
        assert!(merge_roomstate(&mut modes, &roomstate("followers-only=0")));
        assert_eq!(modes.followers_only, Some(Duration::ZERO));
        assert!(merge_roomstate(&mut modes, &roomstate("followers-only=-1")));
        assert_eq!(modes.followers_only, None);
    }

    #[test]
    fn unchanged_roomstate_reports_no_change() {
        let mut modes = ChatModes::default();
        assert!(!merge_roomstate(
            &mut modes,
            &roomstate("emote-only=0;followers-only=-1;r9k=0;slow=0;subs-only=0"),
        ));
        assert!(!modes.any());
    }

    #[tokio::test]
    async fn same_channel_registrations_coexist_and_unregister_independently() {
        // Two channel models can share one Twitch channel under different
        // channel-set keys (or overlap during a tab edit); the second register
        // must not clobber the first's sink, and an unregister must remove only
        // its own registration — the old channel-keyed map killed the survivor.
        let mut channels: HashMap<String, Channel> = HashMap::new();
        let (tx_a, mut rx_a) = bks_platform::chat_channel();
        let (tx_b, mut rx_b) = bks_platform::chat_channel();
        assert!(add_sink(&mut channels, "#chan".into(), 1, tx_a));
        assert!(!add_sink(&mut channels, "#chan".into(), 2, tx_b));

        // Both sinks receive fan-outs.
        let ch = channels.get("#chan").unwrap();
        fan_out(ch, ChatEvent::Notice("hi".into())).await;
        assert!(matches!(rx_a.try_recv(), Ok(ChatEvent::Notice(_))));
        assert!(matches!(rx_b.try_recv(), Ok(ChatEvent::Notice(_))));

        // A stale guard's unregister (unknown id) is a no-op; removing one
        // registration keeps the channel; removing the last one drops it.
        assert!(!remove_sink(&mut channels, "#chan", 99));
        assert!(!remove_sink(&mut channels, "#chan", 1));
        assert!(channels.contains_key("#chan"));
        assert!(remove_sink(&mut channels, "#chan", 2));
        assert!(!channels.contains_key("#chan"));
    }

    #[tokio::test]
    async fn pending_meta_goes_only_to_sinks_that_lack_it() {
        let (tx_a, mut rx_a) = bks_platform::chat_channel();
        let (tx_b, mut rx_b) = bks_platform::chat_channel();
        let mut ch = Channel::new(1, tx_a);
        ch.sinks.insert(2, SinkState::new(tx_b));

        // No channel id yet → nothing to send.
        send_pending_meta(&mut ch, "#chan").await;
        assert!(rx_a.try_recv().is_err());

        ch.channel_id = Some("12345".to_string());
        ch.sinks.get_mut(&1).unwrap().channel_meta_sent = true;
        send_pending_meta(&mut ch, "#chan").await;
        // Sink 1 already had its meta; only sink 2 gets one (exactly once).
        assert!(rx_a.try_recv().is_err());
        match rx_b.try_recv() {
            Ok(ChatEvent::Channel(meta)) => {
                assert_eq!(meta.id, "12345");
                assert_eq!(meta.name, "chan");
            }
            other => panic!("expected ChannelMeta, got {other:?}"),
        }
        send_pending_meta(&mut ch, "#chan").await;
        assert!(rx_b.try_recv().is_err());
    }

    #[test]
    fn is_auth_failure_inspects_wrapped_error_chain() {
        use anyhow::Context;
        let inner = anyhow::anyhow!("Login authentication failed");
        let wrapped: anyhow::Result<()> = Err(inner).context("connecting to Twitch (read)");
        assert!(is_auth_failure(&wrapped.unwrap_err()));

        let improperly: anyhow::Result<()> = Err(anyhow::anyhow!("Improperly formatted auth"))
            .context("connecting to Twitch (write)");
        assert!(is_auth_failure(&improperly.unwrap_err()));

        let transient = anyhow::anyhow!("socket timed out").context("connecting to Twitch (read)");
        assert!(!is_auth_failure(&transient));
    }
}
