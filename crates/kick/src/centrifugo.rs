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
use serde::Deserialize;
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
    /// How long the socket may stay without any frame before it counts as dead.
    silence: Duration,
    /// Deadline after which an idle socket with zero received frames counts as dead.
    silence_deadline: tokio::time::Instant,
}

/// Outcome of polling a multiplexed session.
#[derive(Debug)]
pub(crate) enum MultiEvent {
    Frame(PusherFrame),
    Subscribed(String),
    Unsubscribed(String),
    SubscribeFailed { channel: String, error: String },
    ServerPing,
    WsPing(tokio_tungstenite::tungstenite::Bytes),
    Closed,
    Timeout,
}

enum MultiInternal {
    Frame(PusherFrame),
    Subscribed(String),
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
                Reply::Message(msg) => msg,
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
            if reply.id != Some(id) {
                continue;
            }
            if let Some(error) = reply.error {
                anyhow::bail!("Kick realtime refused the connection: {error}");
            }
            let connect = reply.connect.unwrap_or_default();
            if fixed_silence.is_none()
                && let Some(ping_secs) = connect.ping
                && ping_secs > 0
            {
                // Allow 2 missed server pings + 10s grace, never below SILENCE.
                let negotiated =
                    Duration::from_secs(ping_secs.saturating_mul(2).saturating_add(10));
                session.silence = negotiated.max(SILENCE);
                session.silence_deadline = tokio::time::Instant::now() + session.silence;
            }
            let ttl = connect.ttl.filter(|_| connect.expires);
            return Ok((session, Connected { ttl }));
        }
    }

    /// Subscribes to a batch of channels without blocking on confirmation,
    /// registering every command id in `self.subscribing` so acks and errors can
    /// be matched back to the exact channel in [`next_multi_event_until`].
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

    /// Polls the multiplexed session until a frame, subscription ack/error,
    /// `unsub` push, ping, close, or caller `deadline` arrives — surfacing
    /// per-channel subscribe errors and `unsub` pushes instead of killing a
    /// shared multiplexed socket.
    pub(crate) async fn next_multi_event_until(
        &mut self,
        deadline: Option<tokio::time::Instant>,
    ) -> anyhow::Result<MultiEvent> {
        loop {
            match self.next_reply_until(deadline).await? {
                Reply::Message(message) => match self.handle_multi(*message)? {
                    MultiInternal::Frame(frame) => return Ok(MultiEvent::Frame(frame)),
                    MultiInternal::Subscribed(ch) => return Ok(MultiEvent::Subscribed(ch)),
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

    fn handle_multi(&mut self, message: CentrifugoMessage) -> anyhow::Result<MultiInternal> {
        if let Some(id) = message.id {
            let channel = self.subscribing.remove(&id);
            let was_refresh = self.refreshing == Some(id);
            if was_refresh {
                self.refreshing = None;
            }
            if let Some(error) = message.error {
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
            } else if let Some(channel) = channel {
                return Ok(MultiInternal::Subscribed(channel));
            } else if was_refresh
                && let Some(refresh) = message.refresh
                && let Some(ttl) = refresh.ttl.filter(|_| refresh.expires)
            {
                self.refreshed_ttl = Some(Duration::from_secs(ttl));
            }
            return Ok(MultiInternal::None);
        }
        let Some(push) = message.push else {
            return Ok(MultiInternal::None);
        };
        if let Some(disconnect) = push.disconnect {
            anyhow::bail!("Kick realtime disconnected: {disconnect}");
        }
        if push.unsub.is_some() {
            if let Some(ch) = push.channel {
                return Ok(MultiInternal::Unsubscribed(ch));
            }
            return Ok(MultiInternal::None);
        }
        let Some(data) = push.publication.and_then(|p| p.data) else {
            return Ok(MultiInternal::None);
        };
        let Some(event) = data.event else {
            return Ok(MultiInternal::None);
        };
        let payload = data.data.map_or_else(String::new, |field| field.0);
        Ok(MultiInternal::Frame(PusherFrame {
            event,
            channel: push.channel,
            data: payload,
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
                if let Some(reply) = parse_reply_line(&line) {
                    return Ok(reply);
                }
                continue;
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
                WsMessage::Text(text) => {
                    if !text.contains('\n') {
                        if let Some(reply) = parse_reply_line(&text) {
                            return Ok(reply);
                        }
                    } else {
                        self.lines.extend(
                            text.split('\n')
                                .filter(|line| !line.trim().is_empty())
                                .map(str::to_owned),
                        );
                    }
                }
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
    Message(Box<CentrifugoMessage>),
    ServerPing,
    WsPing(tokio_tungstenite::tungstenite::Bytes),
    Closed,
    Timeout,
}

#[derive(Deserialize)]
struct CentrifugoMessage {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    error: Option<Value>,
    #[serde(default)]
    connect: Option<ConnectReply>,
    #[serde(default)]
    refresh: Option<RefreshReply>,
    #[serde(default)]
    push: Option<PushMessage>,
}

#[derive(Default, Deserialize)]
struct ConnectReply {
    #[serde(default)]
    ping: Option<u64>,
    #[serde(default)]
    expires: bool,
    #[serde(default)]
    ttl: Option<u64>,
}

#[derive(Deserialize)]
struct RefreshReply {
    #[serde(default)]
    expires: bool,
    #[serde(default)]
    ttl: Option<u64>,
}

#[derive(Deserialize)]
struct PushMessage {
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    disconnect: Option<Value>,
    #[serde(default)]
    unsub: Option<serde::de::IgnoredAny>,
    #[serde(default, rename = "pub")]
    publication: Option<PubEnvelope>,
}

#[derive(Deserialize)]
struct PubEnvelope {
    #[serde(default)]
    data: Option<PubData>,
}

#[derive(Deserialize)]
struct PubData {
    #[serde(default)]
    event: Option<String>,
    #[serde(default)]
    data: Option<EventPayloadField>,
}

/// Deserializes `pub.data.data` directly into a `String` without building a
/// `serde_json::Value` DOM on the hot string-payload path, falling back to
/// serializing inline JSON values only for non-string events.
struct EventPayloadField(String);

impl<'de> Deserialize<'de> for EventPayloadField {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PayloadVisitor;
        impl<'de> serde::de::Visitor<'de> for PayloadVisitor {
            type Value = EventPayloadField;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON string or JSON value")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(EventPayloadField(v.to_owned()))
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(EventPayloadField(v))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                let v = Value::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(EventPayloadField(v.to_string()))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> Result<Self::Value, A::Error> {
                let v = Value::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))?;
                Ok(EventPayloadField(v.to_string()))
            }

            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(EventPayloadField(v.to_string()))
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(EventPayloadField(v.to_string()))
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(EventPayloadField(v.to_string()))
            }

            fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
                Ok(EventPayloadField(v.to_string()))
            }
        }
        deserializer.deserialize_any(PayloadVisitor)
    }
}

fn is_empty_json_object(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with('{')
        && trimmed.ends_with('}')
        && trimmed[1..trimmed.len() - 1].trim().is_empty()
}

fn parse_reply_line(line: &str) -> Option<Reply> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if is_empty_json_object(trimmed) {
        return Some(Reply::ServerPing);
    }
    serde_json::from_str::<CentrifugoMessage>(trimmed)
        .ok()
        .map(|msg| Reply::Message(Box::new(msg)))
}

async fn sleep_until_opt(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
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
    async fn connects_subscribes_many_and_reads_multi_events() {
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
            // An event before the ack, an alias refusal and the primary ack in one frame.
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
            server
                .send(WsMessage::Ping(vec![9, 8].into()))
                .await
                .unwrap();
            assert_eq!(
                server.next().await.unwrap().unwrap(),
                WsMessage::Pong(vec![9, 8].into())
            );
            send(
                &mut server,
                r#"{"push":{"channel":"chatroom_1","pub":{"data":{"event":"GiftedSubscriptionsEvent","data":{"gifter_username":"a"}}}}}"#,
            )
            .await;
        };
        let client_task = async {
            let (mut session, connected) = Session::connect(client, "tok").await.unwrap();
            assert_eq!(connected.ttl, Some(2700));
            session
                .subscribe_many(&["chatrooms.1.v2", "chatroom_1"])
                .await
                .unwrap();

            let MultiEvent::Frame(early) = session.next_multi_event_until(None).await.unwrap()
            else {
                panic!("expected early frame");
            };
            assert_eq!(early.event, r"App\Events\ChatMessageEvent");
            assert_eq!(early.data, r#"{"id":"early"}"#);

            let MultiEvent::SubscribeFailed { channel, error } =
                session.next_multi_event_until(None).await.unwrap()
            else {
                panic!("expected alias subscribe failure");
            };
            assert_eq!(channel, "chatroom_1");
            assert!(error.contains("permission denied"));

            let MultiEvent::Subscribed(ch) = session.next_multi_event_until(None).await.unwrap()
            else {
                panic!("expected primary subscribe ack");
            };
            assert_eq!(ch, "chatrooms.1.v2");

            assert!(matches!(
                session.next_multi_event_until(None).await.unwrap(),
                MultiEvent::ServerPing
            ));
            session.send_server_pong().await.unwrap();

            let MultiEvent::WsPing(payload) = session.next_multi_event_until(None).await.unwrap()
            else {
                panic!("expected websocket ping");
            };
            session.send_ws_pong(payload).await.unwrap();

            let MultiEvent::Frame(frame) = session.next_multi_event_until(None).await.unwrap()
            else {
                panic!("expected gift frame");
            };
            assert_eq!(frame.event, "GiftedSubscriptionsEvent");
            assert_eq!(frame.channel.as_deref(), Some("chatroom_1"));
            assert_eq!(frame.data, r#"{"gifter_username":"a"}"#);
        };
        tokio::join!(server_task, client_task);
    }

    #[tokio::test]
    async fn refused_token_errors_and_subscribe_limit_surfaces_per_channel() {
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
            session.subscribe_many(&["chatrooms.1.v2"]).await.unwrap();
            session.next_multi_event_until(None).await.unwrap()
        };
        let ((), event) = tokio::join!(server_task, client_task);
        match event {
            MultiEvent::SubscribeFailed { channel, error } => {
                assert_eq!(channel, "chatrooms.1.v2");
                assert!(error.contains("limit exceeded"));
            }
            _ => panic!("expected SubscribeFailed"),
        }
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
            loop {
                match session.next_multi_event_until(None).await? {
                    MultiEvent::ServerPing => session.send_server_pong().await?,
                    MultiEvent::Frame(frame) => {
                        assert_eq!(frame.event, "E");
                        break;
                    }
                    _ => panic!("unexpected event before E"),
                }
            }
            session.next_multi_event_until(None).await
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
            session.next_multi_event_until(None).await
        };
        let ((), result) = tokio::join!(server_task, client_task);
        assert!(result.unwrap_err().to_string().contains("connection limit"));
    }

    #[tokio::test]
    async fn unsub_push_reports_channel_without_killing_socket() {
        let (client, mut server) = sockets().await;
        let server_task = async {
            recv(&mut server).await;
            send(&mut server, r#"{"id":1,"connect":{}}"#).await;
            recv(&mut server).await;
            send(&mut server, r#"{"id":2,"subscribe":{}}"#).await;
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
            send(
                &mut server,
                r#"{"push":{"channel":"chatrooms.1.v2","unsub":{}}}"#,
            )
            .await;
        };
        let client_task = async {
            let (mut session, _) = Session::connect(client, "tok").await.unwrap();
            session
                .subscribe_many(&["chatrooms.1.v2", "chatroom_1"])
                .await
                .unwrap();
            assert!(matches!(
                session.next_multi_event_until(None).await.unwrap(),
                MultiEvent::Subscribed(ch) if ch == "chatrooms.1.v2"
            ));
            assert!(matches!(
                session.next_multi_event_until(None).await.unwrap(),
                MultiEvent::Unsubscribed(ch) if ch == "chatroom_1"
            ));
            assert!(matches!(
                session.next_multi_event_until(None).await.unwrap(),
                MultiEvent::Frame(f) if f.event == "E"
            ));
            assert!(matches!(
                session.next_multi_event_until(None).await.unwrap(),
                MultiEvent::Unsubscribed(ch) if ch == "chatrooms.1.v2"
            ));
        };
        tokio::join!(server_task, client_task);
    }

    #[tokio::test]
    async fn token_refresh_updates_ttl_and_errors_on_rejection() {
        let (client, mut server) = sockets().await;
        let server_task = async {
            recv(&mut server).await;
            send(&mut server, r#"{"id":1,"connect":{}}"#).await;
            let req: Value = serde_json::from_str(&recv(&mut server).await).unwrap();
            assert_eq!(req["refresh"]["token"], "new-tok");
            send(
                &mut server,
                r#"{"id":2,"refresh":{"expires":true,"ttl":3600}}"#,
            )
            .await;
            // Send an event so `next_multi_event_until` returns after handling the refresh reply.
            send(
                &mut server,
                r#"{"push":{"channel":"c","pub":{"data":{"event":"E","data":"{}"}}}}"#,
            )
            .await;
            let req2: Value = serde_json::from_str(&recv(&mut server).await).unwrap();
            assert_eq!(req2["refresh"]["token"], "bad-tok");
            send(
                &mut server,
                r#"{"id":3,"error":{"code":109,"message":"token expired"}}"#,
            )
            .await;
        };
        let client_task = async {
            let (mut session, _) = Session::connect(client, "tok").await.unwrap();
            session.refresh("new-tok").await.unwrap();
            assert!(matches!(
                session.next_multi_event_until(None).await.unwrap(),
                MultiEvent::Frame(f) if f.event == "E"
            ));
            assert_eq!(
                session.take_refreshed_ttl(),
                Some(Duration::from_secs(3600))
            );
            session.refresh("bad-tok").await.unwrap();
            session.next_multi_event_until(None).await
        };
        let ((), result) = tokio::join!(server_task, client_task);
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("token refresh failed")
        );
    }

    #[tokio::test]
    async fn unsubscribe_error_and_caller_timeout_do_not_kill_session() {
        let (client, mut server) = sockets().await;
        let server_task = async {
            recv(&mut server).await;
            send(&mut server, r#"{"id":1,"connect":{}}"#).await;
            let unsub: Value = serde_json::from_str(&recv(&mut server).await).unwrap();
            assert_eq!(unsub["unsubscribe"]["channel"], "chatroom_1");
            // Wait long enough for caller deadline timeout, then return an unsub error + valid frame.
            tokio::time::sleep(Duration::from_millis(80)).await;
            send(
                &mut server,
                r#"{"id":2,"error":{"code":100,"message":"internal"}}"#,
            )
            .await;
            send(
                &mut server,
                r#"{"push":{"channel":"chatrooms.1.v2","pub":{"data":{"event":"After","data":"{}"}}}}"#,
            )
            .await;
        };
        let client_task = async {
            let (mut session, _) = Session::connect(client, "tok").await.unwrap();
            session.unsubscribe("chatroom_1").await.unwrap();
            let ev = session
                .next_multi_event_until(Some(
                    tokio::time::Instant::now() + Duration::from_millis(20),
                ))
                .await
                .unwrap();
            assert!(matches!(ev, MultiEvent::Timeout));
            let ev = session.next_multi_event_until(None).await.unwrap();
            assert!(matches!(ev, MultiEvent::Frame(f) if f.event == "After"));
        };
        tokio::join!(server_task, client_task);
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
