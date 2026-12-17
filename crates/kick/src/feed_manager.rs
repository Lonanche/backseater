//! Multiplexed Centrifugo WebSocket manager for Kick channels.
//!
//! Centrifugo supports up to 128 channel subscriptions per WebSocket (`error
//! 106` past that), and Kick restricts concurrent connections per IP (`code
//! 3005: connection limit`). Each Kick tab needs ~5–7 Centrifugo channels
//! (`chatrooms.{id}.v2` + aliases), so sharding at [`MAX_SUBS_PER_SOCKET`]
//! (`112`) lets ~16 Kick tabs share a single WebSocket and a single JWT refresh
//! loop cleanly.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::Context;
use bks_platform::transport::{OutageTracker, ReconnectPolicy};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, http::HeaderValue};

use crate::api;
use crate::centrifugo::{MultiEvent, Session};
use crate::pusher::PusherFrame;

/// Stay comfortably below Centrifugo's 128-channel hard cap per connection.
const MAX_SUBS_PER_SOCKET: usize = 112;
const REFRESH_LEAD: Duration = Duration::from_secs(120);
const REFRESH_RETRY: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub(crate) enum FeedEvent {
    Connected,
    Frame(PusherFrame),
    Reconnected,
    PrimaryUnsubscribed,
}

enum Command {
    Register {
        id: u64,
        primary: String,
        aliases: Vec<String>,
        tx: mpsc::Sender<FeedEvent>,
    },
    Unregister {
        id: u64,
    },
}

static NEXT_REG_ID: AtomicU64 = AtomicU64::new(1);

struct ShardMeta {
    broker_url: String,
    tx: mpsc::UnboundedSender<Command>,
    /// Number of registrations using each Centrifugo channel (for headroom check).
    channel_refs: HashMap<String, usize>,
    /// Registration id -> all Centrifugo channels owned by that registration.
    reg_channels: HashMap<u64, Vec<String>>,
}

struct ManagerInner {
    shards: Mutex<Vec<ShardMeta>>,
}

pub(crate) struct FeedRegistration {
    id: u64,
    shard_idx: usize,
    manager: Arc<ManagerInner>,
}

impl Drop for FeedRegistration {
    fn drop(&mut self) {
        let mut shards = self
            .manager
            .shards
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(shard) = shards.get_mut(self.shard_idx) {
            if let Some(chs) = shard.reg_channels.remove(&self.id) {
                for ch in chs {
                    if let Some(count) = shard.channel_refs.get_mut(&ch) {
                        *count = count.saturating_sub(1);
                        if *count == 0 {
                            shard.channel_refs.remove(&ch);
                        }
                    }
                }
            }
            let _ = shard.tx.send(Command::Unregister { id: self.id });
        }
    }
}

fn manager() -> &'static Arc<ManagerInner> {
    static M: OnceLock<Arc<ManagerInner>> = OnceLock::new();
    M.get_or_init(|| {
        Arc::new(ManagerInner {
            shards: Mutex::new(Vec::new()),
        })
    })
}

pub(crate) fn register(
    broker_url: String,
    primary: String,
    aliases: Vec<String>,
    tx: mpsc::Sender<FeedEvent>,
) -> FeedRegistration {
    let mgr = manager();
    let id = NEXT_REG_ID.fetch_add(1, Ordering::Relaxed);
    let mut all_channels = Vec::with_capacity(1 + aliases.len());
    all_channels.push(primary.clone());
    all_channels.extend(aliases.iter().cloned());

    let shard_idx = {
        let mut shards = mgr.shards.lock().unwrap_or_else(|e| e.into_inner());
        let idx = shards
            .iter()
            .position(|s| {
                s.broker_url == broker_url
                    && added_sub_count(&s.channel_refs, &all_channels) <= MAX_SUBS_PER_SOCKET
            })
            .unwrap_or_else(|| {
                let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
                let url = broker_url.clone();
                tokio::spawn(async move { socket_task(url, cmd_rx).await });
                shards.push(ShardMeta {
                    broker_url,
                    tx: cmd_tx,
                    channel_refs: HashMap::new(),
                    reg_channels: HashMap::new(),
                });
                shards.len() - 1
            });
        let shard = &mut shards[idx];
        for ch in &all_channels {
            *shard.channel_refs.entry(ch.clone()).or_insert(0) += 1;
        }
        shard.reg_channels.insert(id, all_channels);
        let _ = shard.tx.send(Command::Register {
            id,
            primary,
            aliases,
            tx,
        });
        idx
    };

    FeedRegistration {
        id,
        shard_idx,
        manager: mgr.clone(),
    }
}

fn added_sub_count(existing: &HashMap<String, usize>, adding: &[String]) -> usize {
    let mut extra = 0usize;
    for ch in adding {
        if !existing.contains_key(ch) {
            extra += 1;
        }
    }
    existing.len().saturating_add(extra)
}

struct RegEntry {
    primary: String,
    channels: Vec<String>,
    tx: mpsc::Sender<FeedEvent>,
    /// True once this registration has completed at least one live socket connect
    /// and subscribe, so subsequent reconnects trigger `FeedEvent::Reconnected`
    /// only for previously connected tabs.
    ever_connected: bool,
}

#[derive(Default)]
struct State {
    regs: HashMap<u64, RegEntry>,
    channel_to_regs: HashMap<String, Vec<u64>>,
}

impl State {
    fn insert_reg(
        &mut self,
        id: u64,
        primary: String,
        aliases: Vec<String>,
        tx: mpsc::Sender<FeedEvent>,
    ) -> Vec<String> {
        let mut channels = Vec::with_capacity(1 + aliases.len());
        channels.push(primary.clone());
        channels.extend(aliases);
        let mut newly_added = Vec::new();
        for ch in &channels {
            let owners = self.channel_to_regs.entry(ch.clone()).or_default();
            if owners.is_empty() {
                newly_added.push(ch.clone());
            }
            if !owners.contains(&id) {
                owners.push(id);
            }
        }
        self.regs.insert(
            id,
            RegEntry {
                primary,
                channels,
                tx,
                ever_connected: false,
            },
        );
        newly_added
    }

    fn remove_reg(&mut self, id: u64) -> Vec<String> {
        let Some(entry) = self.regs.remove(&id) else {
            return Vec::new();
        };
        let mut emptied = Vec::new();
        for ch in entry.channels {
            if let Some(owners) = self.channel_to_regs.get_mut(&ch) {
                owners.retain(|&r| r != id);
                if owners.is_empty() {
                    self.channel_to_regs.remove(&ch);
                    emptied.push(ch);
                }
            }
        }
        emptied
    }
}

enum SessionOutcome {
    Shutdown,
    Idle,
    Disconnected(anyhow::Error),
}

async fn socket_task(broker_url: String, mut commands: mpsc::UnboundedReceiver<Command>) {
    let mut state = State::default();
    let mut outage = OutageTracker::new(ReconnectPolicy::default());

    loop {
        if state.regs.is_empty() && wait_for_reg(&mut state, &mut commands).await {
            break;
        }
        let started = Instant::now();
        match run_session(&broker_url, &mut state, &mut commands).await {
            SessionOutcome::Shutdown => break,
            SessionOutcome::Idle => {
                outage.reset();
            }
            SessionOutcome::Disconnected(err) => {
                tracing::debug!("kick centrifugo manager ({broker_url}) disconnected: {err:#}");
                let decision = outage.on_disconnect(started.elapsed(), true);
                if sleep_or_shutdown(decision.delay, &mut state, &mut commands).await {
                    break;
                }
            }
        }
    }
}

async fn wait_for_reg(state: &mut State, commands: &mut mpsc::UnboundedReceiver<Command>) -> bool {
    loop {
        match commands.recv().await {
            Some(cmd) => {
                apply_offline(cmd, state);
                if !state.regs.is_empty() {
                    return false;
                }
            }
            None => return true,
        }
    }
}

async fn sleep_or_shutdown(
    delay: Duration,
    state: &mut State,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> bool {
    let timer = tokio::time::sleep(delay);
    tokio::pin!(timer);
    loop {
        tokio::select! {
            _ = &mut timer => return false,
            cmd = commands.recv() => match cmd {
                Some(cmd) => apply_offline(cmd, state),
                None => return true,
            }
        }
    }
}

fn apply_offline(cmd: Command, state: &mut State) {
    match cmd {
        Command::Register {
            id,
            primary,
            aliases,
            tx,
        } => {
            state.insert_reg(id, primary, aliases, tx);
        }
        Command::Unregister { id } => {
            state.remove_reg(id);
        }
    }
}

async fn run_session(
    broker_url: &str,
    state: &mut State,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> SessionOutcome {
    match run_session_inner(broker_url, state, commands).await {
        Ok(outcome) => outcome,
        Err(err) => SessionOutcome::Disconnected(err),
    }
}

/// Per-session subscription confirmations. Resets automatically on reconnect.
#[derive(Default)]
struct SessionSubs {
    confirmed_channels: HashSet<String>,
    confirmed_regs: HashSet<u64>,
}

async fn run_session_inner(
    broker_url: &str,
    state: &mut State,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> anyhow::Result<SessionOutcome> {
    let client_id = uuid::Uuid::new_v4().to_string();
    let token = api::fetch_realtime_token(&client_id).await?;
    let mut request = broker_url
        .into_client_request()
        .context("building Kick realtime request")?;
    request
        .headers_mut()
        .insert("Origin", HeaderValue::from_static("https://kick.com"));
    let (ws, _) = tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async(request),
    )
    .await
    .context("connecting to Kick realtime timed out")?
    .context("connecting to Kick realtime")?;
    let (mut session, connected) = Session::connect(ws, &token).await?;

    let initial_channels: Vec<String> = state.channel_to_regs.keys().cloned().collect();
    let channel_refs: Vec<&str> = initial_channels.iter().map(String::as_str).collect();
    session.subscribe_many(&channel_refs).await?;

    let mut subs = SessionSubs::default();
    let mut ttl = connected.ttl.map(Duration::from_secs);
    let mut refresh_at = ttl.map(refresh_deadline);
    // Scoped to this session: dropping `refresh_tasks` on `Idle`, `Shutdown`,
    // `Closed`, or any `?` early return automatically aborts any in-flight
    // token fetch.
    let mut refresh_tasks: JoinSet<anyhow::Result<String>> = JoinSet::new();

    loop {
        if state.regs.is_empty() {
            return Ok(SessionOutcome::Idle);
        }
        if let Some(new_ttl) = session.take_refreshed_ttl() {
            ttl = Some(new_ttl);
            refresh_at = Some(refresh_deadline(new_ttl));
        }
        let due = if refresh_tasks.is_empty() {
            refresh_at
        } else {
            None
        };

        let next_event = tokio::select! {
            Some(res) = refresh_tasks.join_next(), if !refresh_tasks.is_empty() => {
                refresh_at = Some(match res {
                    Ok(Ok(token)) => {
                        session.refresh(&token).await?;
                        ttl.map_or(Instant::now() + REFRESH_RETRY, refresh_deadline)
                    }
                    Ok(Err(err)) => {
                        tracing::warn!("kick chat token renewal failed: {err:#}");
                        Instant::now() + REFRESH_RETRY
                    }
                    Err(err) => {
                        tracing::warn!("kick chat token renewal task failed: {err}");
                        Instant::now() + REFRESH_RETRY
                    }
                });
                continue;
            }
            cmd = commands.recv() => {
                if !handle_command(cmd, state, &mut subs, &mut session).await? {
                    return Ok(SessionOutcome::Shutdown);
                }
                continue;
            }
            ev = session.next_multi_event_until(due) => ev?,
        };

        match next_event {
            MultiEvent::Timeout => {
                if due.is_some_and(|d| Instant::now() >= d) {
                    let cid = client_id.clone();
                    refresh_tasks.spawn(async move { api::fetch_realtime_token(&cid).await });
                }
            }
            MultiEvent::ServerPing => session.send_server_pong().await?,
            MultiEvent::WsPing(data) => session.send_ws_pong(data).await?,
            MultiEvent::Closed => {
                anyhow::bail!("Kick realtime socket closed");
            }
            MultiEvent::Frame(frame) => {
                route_frame(frame, state, &mut subs, &mut session).await;
            }
            MultiEvent::Subscribed(ch) => {
                on_channel_subscribed(&ch, state, &mut subs, &mut session).await;
            }
            MultiEvent::Unsubscribed(ch) => {
                subs.confirmed_channels.remove(&ch);
                notify_primary_issue(&ch, state, &mut subs, &mut session).await;
            }
            MultiEvent::SubscribeFailed { channel, error } => {
                subs.confirmed_channels.remove(&channel);
                let is_primary = state.regs.values().any(|r| r.primary == channel);
                if is_primary {
                    tracing::warn!("kick realtime refused primary {channel}: {error}");
                    notify_primary_issue(&channel, state, &mut subs, &mut session).await;
                } else {
                    tracing::debug!("kick realtime refused alias {channel}: {error}");
                }
            }
        }
    }
}

async fn remove_and_unsubscribe<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    id: u64,
    state: &mut State,
    subs: &mut SessionSubs,
    session: &mut Session<S>,
) {
    subs.confirmed_regs.remove(&id);
    for ch in state.remove_reg(id) {
        subs.confirmed_channels.remove(&ch);
        let _ = session.unsubscribe(&ch).await;
    }
}

async fn on_channel_subscribed<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    channel: &str,
    state: &mut State,
    subs: &mut SessionSubs,
    session: &mut Session<S>,
) {
    subs.confirmed_channels.insert(channel.to_owned());
    let mut dead = Vec::new();
    for (&id, reg) in &mut state.regs {
        if reg.primary != channel || subs.confirmed_regs.contains(&id) {
            continue;
        }
        subs.confirmed_regs.insert(id);
        let event = if reg.ever_connected {
            FeedEvent::Reconnected
        } else {
            reg.ever_connected = true;
            FeedEvent::Connected
        };
        match reg.tx.try_send(event) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::debug!("skipping Kick connect/reconnect notice for stalled sink {id}");
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                dead.push(id);
            }
        }
    }
    for id in dead {
        remove_and_unsubscribe(id, state, subs, session).await;
    }
}

async fn handle_command<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    cmd: Option<Command>,
    state: &mut State,
    subs: &mut SessionSubs,
    session: &mut Session<S>,
) -> anyhow::Result<bool> {
    match cmd {
        Some(Command::Register {
            id,
            primary,
            aliases,
            tx,
        }) => {
            let already_confirmed = subs.confirmed_channels.contains(&primary);
            let new_chs = state.insert_reg(id, primary.clone(), aliases, tx);
            let refs: Vec<&str> = new_chs.iter().map(String::as_str).collect();
            session.subscribe_many(&refs).await?;
            if already_confirmed {
                on_channel_subscribed(&primary, state, subs, session).await;
            }
            Ok(true)
        }
        Some(Command::Unregister { id }) => {
            remove_and_unsubscribe(id, state, subs, session).await;
            Ok(true)
        }
        None => Ok(false),
    }
}

async fn route_frame<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    frame: PusherFrame,
    state: &mut State,
    subs: &mut SessionSubs,
    session: &mut Session<S>,
) {
    let Some(channel) = frame.channel.as_deref() else {
        return;
    };
    let Some(owner_ids) = state.channel_to_regs.get(channel).cloned() else {
        return;
    };
    let mut dead = Vec::new();
    let last_idx = owner_ids.len().saturating_sub(1);
    let mut frame = Some(frame);
    for (idx, &id) in owner_ids.iter().enumerate() {
        let Some(reg) = state.regs.get(&id) else {
            continue;
        };
        let payload = if idx == last_idx {
            FeedEvent::Frame(frame.take().unwrap())
        } else {
            FeedEvent::Frame(frame.as_ref().unwrap().clone())
        };
        match reg.tx.try_send(payload) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::debug!("dropping Kick frame for stalled sink {id}");
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                dead.push(id);
            }
        }
    }
    for id in dead {
        remove_and_unsubscribe(id, state, subs, session).await;
    }
}

async fn notify_primary_issue<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    channel: &str,
    state: &mut State,
    subs: &mut SessionSubs,
    session: &mut Session<S>,
) {
    let affected: Vec<u64> = state
        .regs
        .iter()
        .filter(|(_, r)| r.primary == channel)
        .map(|(&id, _)| id)
        .collect();
    for id in affected {
        if let Some(reg) = state.regs.get(&id) {
            match reg.tx.try_send(FeedEvent::PrimaryUnsubscribed) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    tracing::debug!(
                        "dropping Kick PrimaryUnsubscribed notice for stalled sink {id}"
                    );
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {}
            }
        }
        remove_and_unsubscribe(id, state, subs, session).await;
    }
}

fn refresh_deadline(ttl: Duration) -> Instant {
    Instant::now() + ttl.saturating_sub(REFRESH_LEAD).max(ttl / 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn added_sub_count_dedupes_shared_channels_against_limit() {
        let mut existing = HashMap::new();
        existing.insert("chatrooms.1.v2".to_string(), 1);
        existing.insert("channel.1".to_string(), 1);
        let adding = vec!["chatrooms.1.v2".to_string(), "chatrooms.2.v2".to_string()];
        assert_eq!(added_sub_count(&existing, &adding), 3);
        const { assert!(MAX_SUBS_PER_SOCKET <= 128) };
    }

    #[tokio::test]
    async fn state_routes_and_cleans_up_channels_on_unregister() {
        let (tx1, _rx1) = mpsc::channel(4);
        let (tx2, _rx2) = mpsc::channel(4);
        let mut state = State::default();

        let new1 = state.insert_reg(1, "chatrooms.10.v2".into(), vec!["channel.10".into()], tx1);
        assert_eq!(new1, vec!["chatrooms.10.v2", "channel.10"]);

        // Second registration sharing `channel.10` must only subscribe to its own primary.
        let new2 = state.insert_reg(2, "chatrooms.20.v2".into(), vec!["channel.10".into()], tx2);
        assert_eq!(new2, vec!["chatrooms.20.v2"]);

        let emptied1 = state.remove_reg(1);
        assert_eq!(emptied1, vec!["chatrooms.10.v2"]);
        assert!(state.channel_to_regs.contains_key("channel.10"));

        let emptied2 = state.remove_reg(2);
        assert_eq!(emptied2, vec!["chatrooms.20.v2", "channel.10"]);
        assert!(state.channel_to_regs.is_empty());
    }

    async fn mock_session() -> (
        Session<tokio::io::DuplexStream>,
        tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream>,
    ) {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::{
            WebSocketStream,
            tungstenite::{Message as WsMessage, protocol::Role},
        };
        let (client, server) = tokio::io::duplex(16384);
        let (client_ws, mut server_ws) = tokio::join!(
            WebSocketStream::from_raw_socket(client, Role::Client, None),
            WebSocketStream::from_raw_socket(server, Role::Server, None)
        );
        let server_handshake = async {
            let _ = server_ws.next().await.unwrap().unwrap();
            server_ws
                .send(WsMessage::Text(r#"{"id":1,"connect":{}}"#.into()))
                .await
                .unwrap();
        };
        let (res, ()) = tokio::join!(Session::connect(client_ws, "tok"), server_handshake);
        (res.unwrap().0, server_ws)
    }

    #[tokio::test]
    async fn primary_subscription_emits_connected_then_reconnected_on_next_session() {
        let (mut session, _server) = mock_session().await;
        let (tx, mut rx) = mpsc::channel(4);
        let mut state = State::default();
        state.insert_reg(1, "chatrooms.10.v2".into(), vec!["channel.10".into()], tx);

        let mut subs = SessionSubs::default();
        // Alias confirmation must not trigger Connected.
        on_channel_subscribed("channel.10", &mut state, &mut subs, &mut session).await;
        assert!(rx.try_recv().is_err());

        // Primary confirmation triggers Connected once.
        on_channel_subscribed("chatrooms.10.v2", &mut state, &mut subs, &mut session).await;
        assert!(matches!(rx.try_recv(), Ok(FeedEvent::Connected)));

        // Registering a second tab on an already-confirmed primary emits Connected immediately.
        let (tx2, mut rx2) = mpsc::channel(4);
        handle_command(
            Some(Command::Register {
                id: 2,
                primary: "chatrooms.10.v2".into(),
                aliases: vec![],
                tx: tx2,
            }),
            &mut state,
            &mut subs,
            &mut session,
        )
        .await
        .unwrap();
        assert!(matches!(rx2.try_recv(), Ok(FeedEvent::Connected)));
        assert!(rx.try_recv().is_err());

        // On a fresh session (reconnect), primary confirmation emits Reconnected.
        let mut next_subs = SessionSubs::default();
        on_channel_subscribed("chatrooms.10.v2", &mut state, &mut next_subs, &mut session).await;
        assert!(matches!(rx.try_recv(), Ok(FeedEvent::Reconnected)));
        assert!(matches!(rx2.try_recv(), Ok(FeedEvent::Reconnected)));
    }

    #[tokio::test]
    async fn notify_primary_issue_is_non_blocking_on_full_sink_and_prunes_closed() {
        let (mut session, _server) = mock_session().await;
        let (tx_full, _rx_full) = mpsc::channel(1);
        tx_full.try_send(FeedEvent::Connected).unwrap();
        let (tx_closed, rx_closed) = mpsc::channel(1);
        drop(rx_closed);

        let mut state = State::default();
        state.insert_reg(1, "chatrooms.10.v2".into(), vec![], tx_full);
        state.insert_reg(2, "chatrooms.10.v2".into(), vec![], tx_closed);
        let mut subs = SessionSubs::default();

        // Must return immediately without blocking on the full sink.
        tokio::time::timeout(
            Duration::from_millis(200),
            notify_primary_issue("chatrooms.10.v2", &mut state, &mut subs, &mut session),
        )
        .await
        .expect("notify_primary_issue must not block on stalled sinks");

        assert!(state.regs.is_empty());
        assert!(state.channel_to_regs.is_empty());
    }
}
