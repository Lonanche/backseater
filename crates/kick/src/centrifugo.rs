//! Kick's Centrifugo feed (JSON protocol), what kick.com itself has used since
//! October 2026. Same channel names and `App\Events\…` events as the Pusher feed;
//! only the framing and the guest-token handshake differ:
//!
//! - `{"id":1,"connect":{"token":…,"name":"js"}}` → a reply with the token's
//!   `ttl` (2700 s), renewed by a `refresh` command before it runs out.
//! - One `subscribe` per channel. A connection holds at most 128 (error 106
//!   past that), plenty for one chat.
//! - `{}` from the server is a ping, answered with `{}`.
//! - Several replies can share one websocket frame, one per line.
//! - Events arrive as `{"push":{"channel":…,"pub":{"data":{"event":…,"data":…}}}}`,
//!   where the inner `data` is usually a JSON string, like Pusher's.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use anyhow::Context;
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message as WsMessage};

use crate::pusher::PusherFrame;

pub(crate) struct Session<S> {
    socket: WebSocketStream<S>,
    lines: VecDeque<String>,
    next_id: u64,
    /// Subscribe command ids awaiting a reply, by channel.
    subscribing: HashMap<u64, String>,
    /// Pending `refresh` command id awaiting its TTL reply.
    refreshing: Option<u64>,
    /// Updated token TTL returned by the latest `refresh` reply.
    refreshed_ttl: Option<Duration>,
    /// Primary chatroom channel; an `unsub` push on a best-effort alias is
    /// logged and ignored, while an `unsub` on the primary channel ends the session.
    #[cfg(test)]
    primary: Option<String>,
    /// How long the socket may stay without any frame before it counts as dead.
    silence: Duration,
    /// Deadline after which an idle socket with zero received frames counts as dead.
    silence_deadline: tokio::time::Instant,
}

/// Outcome of polling the session with an optional caller deadline.
#[cfg(test)]
pub(crate) enum NextEvent {
    Frame(PusherFrame),
    Closed,
    Timeout,
}

/// Outcome of polling a multiplexed session.
pub(crate) enum MultiEvent {
    Frame(PusherFrame),
    Unsubscribed(String),
    SubscribeFailed { channel: String, error: String },
    ServerPing,
    WsPing(tokio_tungstenite::tungstenite::Bytes),
    Closed,
    Timeout,
}

enum MultiInternal {
    Frame(PusherFrame),
    Unsubscribed(String),
    SubscribeFailed { channel: String, error: String },
    None,
}

/// Kick pings every 25 s; this long with no frame at all means the
/// connection died without closing.
const SILENCE: Duration = Duration::from_secs(60);

/// What the connect reply said about the token's lifetime.
pub(crate) struct Connected {
    /// Seconds until the token expires, when it does.
    pub ttl: Option<u64>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Session<S> {
    /// Sends the connect command and waits for its reply.
    pub(crate) async fn connect(
        socket: WebSocketStream<S>,
        token: &str,
    ) -> anyhow::Result<(Self, Connected)> {
        Self::connect_inner(socket, token, None).await
    }

    #[cfg(test)]
    async fn connect_with_silence(
        socket: WebSocketStream<S>,
        token: &str,
        silence: Duration,
    ) -> anyhow::Result<(Self, Connected)> {
        Self::connect_inner(socket, token, Some(silence)).await
    }

    async fn connect_inner(
        socket: WebSocketStream<S>,
        token: &str,
        fixed_silence: Option<Duration>,
    ) -> anyhow::Result<(Self, Connected)> {
        let silence = fixed_silence.unwrap_or(SILENCE);
        let mut session = Self {
            socket,
            lines: VecDeque::new(),
            next_id: 1,
            subscribing: HashMap::new(),
            refreshing: None,
            refreshed_ttl: None,
            #[cfg(test)]
            primary: None,
            silence,
            silence_deadline: tokio::time::Instant::now() + silence,
        };
        let id = session
            .command(
                "connect",
                serde_json::json!({ "token": token, "name": "js" }),
            )
            .await?;
        loop {
            let reply = match session.next_reply_until(None).await? {
                Reply::Value(v) => v,
                Reply::ServerPing => {
                    session.send_server_pong().await?;
                    continue;
                }
                Reply::WsPing(data) => {
                    session.send_ws_pong(data).await?;
                    continue;
                }
                Reply::Closed => {
                    anyhow::bail!("Kick realtime closed before confirming the connection");
                }
                Reply::Timeout => unreachable!("no caller deadline"),
            };
            if reply_id(&reply) != Some(id) {
                continue;
            }
            if let Some(error) = reply.get("error") {
                anyhow::bail!("Kick realtime refused the connection: {error}");
            }
            let connect = reply.get("connect").cloned().unwrap_or_default();
            if fixed_silence.is_none()
                && let Some(ping_secs) = connect.get("ping").and_then(Value::as_u64)
                && ping_secs > 0
            {
                // Allow 2 missed server pings + 10s grace, never below SILENCE.
                let negotiated =
                    Duration::from_secs(ping_secs.saturating_mul(2).saturating_add(10));
                session.silence = negotiated.max(SILENCE);
                session.silence_deadline = tokio::time::Instant::now() + session.silence;
            }
            let expires = connect.get("expires").and_then(Value::as_bool) == Some(true);
            let ttl = connect
                .get("ttl")
                .and_then(Value::as_u64)
                .filter(|_| expires);
            return Ok((session, Connected { ttl }));
        }
    }

    /// Subscribes to `primary` and `aliases` together, then waits until
    /// `primary` is confirmed. A refused alias is only logged: Kick refuses
    /// feeds it doesn't have, and chat still works without them. Events that
    /// arrive before the confirmation are returned so none are lost.
    #[cfg(test)]
    pub(crate) async fn subscribe(
        &mut self,
        primary: &str,
        aliases: &[String],
    ) -> anyhow::Result<VecDeque<PusherFrame>> {
        self.primary = Some(primary.to_owned());
        let mut commands = Vec::with_capacity(aliases.len() + 1);
        let primary_id = self.next_id;
        for channel in std::iter::once(primary).chain(aliases.iter().map(String::as_str)) {
            let id = self.take_id();
            self.subscribing.insert(id, channel.to_owned());
            commands.push(
                serde_json::json!({ "id": id, "subscribe": { "channel": channel } }).to_string(),
            );
        }
        self.send(commands.join("\n")).await?;
        let mut early = VecDeque::new();
        loop {
            let message = match self.next_reply_until(None).await? {
                Reply::Value(v) => v,
                Reply::ServerPing => {
                    self.send_server_pong().await?;
                    continue;
                }
                Reply::WsPing(data) => {
                    self.send_ws_pong(data).await?;
                    continue;
                }
                Reply::Closed => {
                    anyhow::bail!("Kick realtime closed before confirming the chat subscription");
                }
                Reply::Timeout => unreachable!("no caller deadline"),
            };
            if reply_id(&message) == Some(primary_id) {
                self.subscribing.remove(&primary_id);
                if let Some(error) = message.get("error") {
                    anyhow::bail!("Kick realtime refused {primary}: {error}");
                }
                return Ok(early);
            }
            if let Some(frame) = self.handle(message)? {
                early.push_back(frame);
            }
        }
    }

    /// Subscribes to a batch of channels without blocking on confirmation,
    /// registering every command id in `self.subscribing` so errors can be
    /// matched back to the exact channel in [`next_multi_event_until`].
    pub(crate) async fn subscribe_many(&mut self, channels: &[&str]) -> anyhow::Result<()> {
        if channels.is_empty() {
            return Ok(());
        }
        let mut commands = Vec::with_capacity(channels.len());
        for &channel in channels {
            let id = self.take_id();
            self.subscribing.insert(id, channel.to_owned());
            commands.push(
                serde_json::json!({ "id": id, "subscribe": { "channel": channel } }).to_string(),
            );
        }
        self.send(commands.join("\n")).await
    }

    /// Unsubscribes from `channel` so multiplexed slots are freed cleanly.
    pub(crate) async fn unsubscribe(&mut self, channel: &str) -> anyhow::Result<()> {
        let id = self.take_id();
        self.send(Self::unsubscribe_command(id, channel)).await
    }

    pub(crate) fn unsubscribe_command(id: u64, channel: &str) -> String {
        serde_json::json!({ "id": id, "unsubscribe": { "channel": channel } }).to_string()
    }

    /// Like `next_frame_until`, but surfaces per-channel subscribe errors and
    /// `unsub` pushes instead of killing a shared multiplexed socket.
    pub(crate) async fn next_multi_event_until(
        &mut self,
        deadline: Option<tokio::time::Instant>,
    ) -> anyhow::Result<MultiEvent> {
        loop {
            match self.next_reply_until(deadline).await? {
                Reply::Value(message) => match self.handle_multi(message)? {
                    MultiInternal::Frame(frame) => return Ok(MultiEvent::Frame(frame)),
                    MultiInternal::Unsubscribed(ch) => return Ok(MultiEvent::Unsubscribed(ch)),
                    MultiInternal::SubscribeFailed { channel, error } => {
                        return Ok(MultiEvent::SubscribeFailed { channel, error });
                    }
                    MultiInternal::None => {}
                },
                Reply::ServerPing => return Ok(MultiEvent::ServerPing),
                Reply::WsPing(data) => return Ok(MultiEvent::WsPing(data)),
                Reply::Closed => return Ok(MultiEvent::Closed),
                Reply::Timeout => return Ok(MultiEvent::Timeout),
            }
        }
    }

    fn handle_multi(&mut self, message: Value) -> anyhow::Result<MultiInternal> {
        if let Some(id) = reply_id(&message) {
            let channel = self.subscribing.remove(&id);
            let was_refresh = self.refreshing == Some(id);
            if was_refresh {
                self.refreshing = None;
            }
            if let Some(error) = message.get("error") {
                match channel {
                    Some(channel) => {
                        return Ok(MultiInternal::SubscribeFailed {
                            channel,
                            error: error.to_string(),
                        });
                    }
                    None if !was_refresh => {
                        // Reply to an unsubscribe or other best-effort command.
                        tracing::debug!("kick realtime command {id} error: {error}");
                    }
                    None => anyhow::bail!("Kick realtime token refresh failed: {error}"),
                }
            } else if was_refresh && let Some(refresh) = message.get("refresh") {
                let expires = refresh.get("expires").and_then(Value::as_bool) == Some(true);
                if let Some(ttl) = refresh
                    .get("ttl")
                    .and_then(Value::as_u64)
                    .filter(|_| expires)
                {
                    self.refreshed_ttl = Some(Duration::from_secs(ttl));
                }
            }
            return Ok(MultiInternal::None);
        }
        let Some(push) = message.get("push") else {
            return Ok(MultiInternal::None);
        };
        if let Some(disconnect) = push.get("disconnect") {
            anyhow::bail!("Kick realtime disconnected: {disconnect}");
        }
        let channel = push
            .get("channel")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if push.get("unsub").is_some() {
            if let Some(ch) = channel {
                return Ok(MultiInternal::Unsubscribed(ch));
            }
            return Ok(MultiInternal::None);
        }
        let Some(data) = push.get("pub").and_then(|p| p.get("data")) else {
            return Ok(MultiInternal::None);
        };
        let Some(event) = data.get("event").and_then(Value::as_str) else {
            return Ok(MultiInternal::None);
        };
        let data = match data.get("data") {
            Some(Value::String(data)) => data.clone(),
            Some(data) => data.to_string(),
            None => String::new(),
        };
        Ok(MultiInternal::Frame(PusherFrame {
            event: event.to_owned(),
            channel,
            data,
        }))
    }

    /// Renews the connection token before it expires.
    pub(crate) async fn refresh(&mut self, token: &str) -> anyhow::Result<()> {
        let id = self
            .command("refresh", serde_json::json!({ "token": token }))
            .await?;
        self.refreshing = Some(id);
        Ok(())
    }

    /// Returns any updated token TTL negotiated in the most recent `refresh` reply.
    pub(crate) fn take_refreshed_ttl(&mut self) -> Option<Duration> {
        self.refreshed_ttl.take()
    }

    /// The next event, answering pings on the way. `Ok(None)` = the socket closed.
    #[cfg(test)]
    pub(crate) async fn next_frame(&mut self) -> anyhow::Result<Option<PusherFrame>> {
        match self.next_frame_until(None).await? {
            NextEvent::Frame(f) => Ok(Some(f)),
            NextEvent::Closed => Ok(None),
            NextEvent::Timeout => unreachable!("no caller deadline"),
        }
    }

    /// Like `next_frame`, but yields `NextEvent::Timeout` if `deadline` elapses
    /// while waiting for incoming data — without ever cancelling an in-flight
    /// WebSocket ping/pong write.
    #[cfg(test)]
    pub(crate) async fn next_frame_until(
        &mut self,
        deadline: Option<tokio::time::Instant>,
    ) -> anyhow::Result<NextEvent> {
        loop {
            match self.next_reply_until(deadline).await? {
                Reply::Value(message) => {
                    if let Some(frame) = self.handle(message)? {
                        return Ok(NextEvent::Frame(frame));
                    }
                }
                Reply::ServerPing => self.send_server_pong().await?,
                Reply::WsPing(data) => self.send_ws_pong(data).await?,
                Reply::Closed => return Ok(NextEvent::Closed),
                Reply::Timeout => return Ok(NextEvent::Timeout),
            }
        }
    }

    /// Interprets one reply or push; `Some` for an event.
    #[cfg(test)]
    fn handle(&mut self, message: Value) -> anyhow::Result<Option<PusherFrame>> {
        if let Some(id) = reply_id(&message) {
            let channel = self.subscribing.remove(&id);
            let was_refresh = self.refreshing == Some(id);
            if was_refresh {
                self.refreshing = None;
            }
            if let Some(error) = message.get("error") {
                match channel {
                    Some(channel) => tracing::debug!("kick realtime refused {channel}: {error}"),
                    None => anyhow::bail!("Kick realtime command failed: {error}"),
                }
            } else if was_refresh && let Some(refresh) = message.get("refresh") {
                let expires = refresh.get("expires").and_then(Value::as_bool) == Some(true);
                if let Some(ttl) = refresh
                    .get("ttl")
                    .and_then(Value::as_u64)
                    .filter(|_| expires)
                {
                    self.refreshed_ttl = Some(Duration::from_secs(ttl));
                }
            }
            return Ok(None);
        }
        let Some(push) = message.get("push") else {
            return Ok(None);
        };
        if let Some(disconnect) = push.get("disconnect") {
            anyhow::bail!("Kick realtime disconnected: {disconnect}");
        }
        let channel = push
            .get("channel")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if push.get("unsub").is_some() {
            if self.primary.is_none() || channel.as_deref() == self.primary.as_deref() {
                anyhow::bail!(
                    "Kick realtime unsubscribed {}",
                    channel.as_deref().unwrap_or("a channel")
                );
            }
            tracing::debug!(
                "kick realtime unsubscribed alias {}",
                channel.as_deref().unwrap_or("unknown")
            );
            return Ok(None);
        }
        let Some(data) = push.get("pub").and_then(|p| p.get("data")) else {
            return Ok(None);
        };
        let Some(event) = data.get("event").and_then(Value::as_str) else {
            return Ok(None);
        };
        let data = match data.get("data") {
            Some(Value::String(data)) => data.clone(),
            Some(data) => data.to_string(),
            None => String::new(),
        };
        Ok(Some(PusherFrame {
            event: event.to_owned(),
            channel,
            data,
        }))
    }

    /// Answers a Centrifugo `{}` server ping outside any `select!`.
    pub(crate) async fn send_server_pong(&mut self) -> anyhow::Result<()> {
        self.send("{}".to_owned())
            .await
            .context("answering Kick realtime ping")
    }

    /// Answers a WebSocket Ping frame outside any `select!`.
    pub(crate) async fn send_ws_pong(
        &mut self,
        data: tokio_tungstenite::tungstenite::Bytes,
    ) -> anyhow::Result<()> {
        self.socket
            .send(WsMessage::Pong(data))
            .await
            .context("answering Kick websocket ping")
    }

    /// The next JSON line or ping notification from the server. Cancel-safe:
    /// only `self.socket.next()` is raced inside `select!`; callers send pongs
    /// outside `select!` so cancelling a read never drops a pong mid-write, and
    /// `self.silence_deadline` advances only when an actual frame arrives.
    async fn next_reply_until(
        &mut self,
        deadline: Option<tokio::time::Instant>,
    ) -> anyhow::Result<Reply> {
        loop {
            if let Some(line) = self.lines.pop_front() {
                let Ok(value) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if value.as_object().is_some_and(|o| o.is_empty()) {
                    return Ok(Reply::ServerPing);
                }
                return Ok(Reply::Value(value));
            }
            // Any frame counts, pings included: a quiet chat can go minutes
            // without an event while the socket is healthy.
            let frame = tokio::select! {
                biased;
                frame = self.socket.next() => {
                    self.silence_deadline = tokio::time::Instant::now() + self.silence;
                    frame
                }
                () = sleep_until_opt(deadline) => return Ok(Reply::Timeout),
                () = tokio::time::sleep_until(self.silence_deadline) => {
                    anyhow::bail!("Kick realtime went silent");
                }
            };
            let Some(frame) = frame else {
                return Ok(Reply::Closed);
            };
            match frame.context("Kick realtime websocket error")? {
                WsMessage::Text(text) => self.lines.extend(
                    text.split('\n')
                        .filter(|line| !line.trim().is_empty())
                        .map(str::to_owned),
                ),
                WsMessage::Ping(data) => return Ok(Reply::WsPing(data)),
                WsMessage::Close(Some(close)) => {
                    anyhow::bail!("Kick realtime closed ({}): {}", close.code, close.reason);
                }
                WsMessage::Close(None) => return Ok(Reply::Closed),
                _ => {}
            }
        }
    }

    fn take_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    async fn command(&mut self, name: &str, body: Value) -> anyhow::Result<u64> {
        let id = self.take_id();
        let mut command = serde_json::Map::new();
        command.insert("id".into(), id.into());
        command.insert(name.into(), body);
        self.send(Value::Object(command).to_string())
            .await
            .with_context(|| format!("sending Kick realtime {name}"))?;
        Ok(id)
    }

    async fn send(&mut self, text: String) -> anyhow::Result<()> {
        self.socket
            .send(WsMessage::Text(text.into()))
            .await
            .context("Kick realtime send failed")
    }
}

enum Reply {
    Value(Value),
    ServerPing,
    WsPing(tokio_tungstenite::tungstenite::Bytes),
    Closed,
    Timeout,
}

async fn sleep_until_opt(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

fn reply_id(message: &Value) -> Option<u64> {
    message.get("id").and_then(Value::as_u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;
    use tokio_tungstenite::tungstenite::protocol::Role;

    async fn sockets() -> (WebSocketStream<DuplexStream>, WebSocketStream<DuplexStream>) {
        let (client, server) = tokio::io::duplex(16384);
        tokio::join!(
            WebSocketStream::from_raw_socket(client, Role::Client, None),
            WebSocketStream::from_raw_socket(server, Role::Server, None)
        )
    }

    async fn send(socket: &mut WebSocketStream<DuplexStream>, text: &str) {
        socket.send(WsMessage::Text(text.into())).await.unwrap();
    }

    async fn recv(socket: &mut WebSocketStream<DuplexStream>) -> String {
        socket
            .next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn connects_subscribes_and_reads_events() {
        let (client, mut server) = sockets().await;
        let server_task = async {
            let connect: Value = serde_json::from_str(&recv(&mut server).await).unwrap();
            assert_eq!(connect["connect"]["token"], "tok");
            send(
                &mut server,
                r#"{"id":1,"connect":{"client":"c","expires":true,"ttl":2700,"ping":25}}"#,
            )
            .await;
            let subs = recv(&mut server).await;
            let subs: Vec<Value> = subs
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            assert_eq!(subs[0]["subscribe"]["channel"], "chatrooms.1.v2");
            assert_eq!(subs[1]["subscribe"]["channel"], "chatroom_1");
            // An event before the ack, an alias refusal and the ack in one frame.
            send(
                &mut server,
                concat!(
                    r#"{"push":{"channel":"chatrooms.1.v2","pub":{"data":{"event":"App\\Events\\ChatMessageEvent","data":"{\"id\":\"early\"}"}}}}"#,
                    "\n",
                    r#"{"id":3,"error":{"code":103,"message":"permission denied"}}"#,
                    "\n",
                    r#"{"id":2,"subscribe":{}}"#
                ),
            )
            .await;
            send(&mut server, "{}").await;
            assert_eq!(recv(&mut server).await, "{}");
            send(
                &mut server,
                r#"{"push":{"channel":"chatroom_1","pub":{"data":{"event":"GiftedSubscriptionsEvent","data":{"gifter_username":"a"}}}}}"#,
            )
            .await;
        };
        let client_task = async {
            let (mut session, connected) = Session::connect(client, "tok").await.unwrap();
            assert_eq!(connected.ttl, Some(2700));
            let early = session
                .subscribe("chatrooms.1.v2", &["chatroom_1".to_owned()])
                .await
                .unwrap();
            assert_eq!(early.len(), 1);
            assert_eq!(early[0].event, r"App\Events\ChatMessageEvent");
            assert_eq!(early[0].data, r#"{"id":"early"}"#);
            let frame = session.next_frame().await.unwrap().unwrap();
            assert_eq!(frame.event, "GiftedSubscriptionsEvent");
            assert_eq!(frame.channel.as_deref(), Some("chatroom_1"));
            assert_eq!(frame.data, r#"{"gifter_username":"a"}"#);
        };
        tokio::join!(server_task, client_task);
    }

    #[tokio::test]
    async fn refused_token_and_chat_subscription_are_errors() {
        let (client, mut server) = sockets().await;
        let server_task = async {
            recv(&mut server).await;
            send(
                &mut server,
                r#"{"id":1,"error":{"code":109,"message":"token expired"}}"#,
            )
            .await;
        };
        let (result, ()) = tokio::join!(Session::connect(client, "old"), server_task);
        assert!(result.err().unwrap().to_string().contains("token expired"));

        let (client, mut server) = sockets().await;
        let server_task = async {
            recv(&mut server).await;
            send(&mut server, r#"{"id":1,"connect":{}}"#).await;
            recv(&mut server).await;
            send(
                &mut server,
                r#"{"id":2,"error":{"code":106,"message":"limit exceeded"}}"#,
            )
            .await;
        };
        let client_task = async {
            let (mut session, connected) = Session::connect(client, "tok").await.unwrap();
            assert_eq!(connected.ttl, None);
            session.subscribe("chatrooms.1.v2", &[]).await
        };
        let ((), result) = tokio::join!(server_task, client_task);
        assert!(result.unwrap_err().to_string().contains("limit exceeded"));
    }

    #[tokio::test]
    async fn pings_keep_a_quiet_chat_alive_and_silence_ends_it() {
        let silence = Duration::from_millis(300);
        let (client, mut server) = sockets().await;
        let server_task = async {
            recv(&mut server).await;
            send(&mut server, r#"{"id":1,"connect":{}}"#).await;
            // Pings only, for longer than the silence window, then an event.
            for _ in 0..8 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                send(&mut server, "{}").await;
                assert_eq!(recv(&mut server).await, "{}");
            }
            send(
                &mut server,
                r#"{"push":{"channel":"c","pub":{"data":{"event":"E","data":"{}"}}}}"#,
            )
            .await;
            // Then nothing at all; keep the socket open while the client waits.
            tokio::time::sleep(Duration::from_secs(2)).await;
        };
        let client_task = async {
            let (mut session, _) = Session::connect_with_silence(client, "tok", silence)
                .await
                .unwrap();
            let frame = session.next_frame().await.unwrap().unwrap();
            assert_eq!(frame.event, "E");
            session.next_frame().await
        };
        let (result, ()) = tokio::select! {
            result = client_task => (result, ()),
            () = server_task => panic!("client never gave up on a silent socket"),
        };
        assert!(result.unwrap_err().to_string().contains("went silent"));
    }

    #[tokio::test]
    async fn server_disconnect_push_ends_the_session() {
        let (client, mut server) = sockets().await;
        let server_task = async {
            recv(&mut server).await;
            send(&mut server, r#"{"id":1,"connect":{}}"#).await;
            send(
                &mut server,
                r#"{"push":{"disconnect":{"code":3005,"reason":"connection limit"}}}"#,
            )
            .await;
        };
        let client_task = async {
            let (mut session, _) = Session::connect(client, "tok").await.unwrap();
            session.next_frame().await
        };
        let ((), result) = tokio::join!(server_task, client_task);
        assert!(result.unwrap_err().to_string().contains("connection limit"));
    }

    #[tokio::test]
    async fn alias_unsub_is_ignored_while_primary_unsub_ends_session() {
        let (client, mut server) = sockets().await;
        let server_task = async {
            recv(&mut server).await;
            send(&mut server, r#"{"id":1,"connect":{}}"#).await;
            recv(&mut server).await;
            send(&mut server, r#"{"id":2,"subscribe":{}}"#).await;
            // Alias unsub should be ignored; subsequent event still delivered.
            send(
                &mut server,
                r#"{"push":{"channel":"chatroom_1","unsub":{}}}"#,
            )
            .await;
            send(
                &mut server,
                r#"{"push":{"channel":"chatrooms.1.v2","pub":{"data":{"event":"E","data":"{}"}}}}"#,
            )
            .await;
            // Primary unsub should fail the session.
            send(
                &mut server,
                r#"{"push":{"channel":"chatrooms.1.v2","unsub":{}}}"#,
            )
            .await;
        };
        let client_task = async {
            let (mut session, _) = Session::connect(client, "tok").await.unwrap();
            session
                .subscribe("chatrooms.1.v2", &["chatroom_1".to_owned()])
                .await
                .unwrap();
            let frame = session.next_frame().await.unwrap().unwrap();
            assert_eq!(frame.event, "E");
            session.next_frame().await
        };
        let ((), result) = tokio::join!(server_task, client_task);
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("unsubscribed chatrooms.1.v2")
        );
    }

    #[test]
    fn unsubscribe_command_matches_centrifugo_wire_shape() {
        let parsed: Value = serde_json::from_str(
            &Session::<tokio::io::DuplexStream>::unsubscribe_command(7, "chatrooms.42.v2"),
        )
        .unwrap();
        assert_eq!(parsed["id"], 7);
        assert_eq!(parsed["unsubscribe"]["channel"], "chatrooms.42.v2");
    }
}
