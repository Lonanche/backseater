//! Twitch IRC transport over WebSocket (`wss://irc-ws.chat.twitch.tv:443`) using
//! `tokio-tungstenite` + `rustls 0.23`, paired with `tmi` in parser-only mode.
//!
//! Driving the socket ourselves drops `tmi`'s `client` feature and its EOL
//! `rustls 0.21` / `tokio-rustls 0.24` dependency tree while keeping `tmi`'s
//! fast SIMD IRCv3 parser and typed message structs.

use std::collections::VecDeque;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::connector::TwitchAuth;

const TWITCH_IRC_WS_URL: &str = "wss://irc-ws.chat.twitch.tv:443";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// An event returned by [`IrcClient::recv`]. WebSocket pings are returned so
/// callers can send `Pong` outside `tokio::select!` (keeping `recv` cancel-safe).
pub(crate) enum IrcEvent {
    Message(tmi::IrcMessage),
    WsPing(tokio_tungstenite::tungstenite::Bytes),
}

/// A single Twitch IRC WebSocket connection (either read or write).
pub(crate) struct IrcClient<S = MaybeTlsStream<TcpStream>> {
    auth: Option<TwitchAuth>,
    socket: WebSocketStream<S>,
    lines: VecDeque<String>,
}

impl IrcClient<MaybeTlsStream<TcpStream>> {
    /// Connects to Twitch IRC over TLS WebSocket and completes CAP/auth handshake.
    pub(crate) async fn connect(auth: Option<TwitchAuth>) -> anyhow::Result<Self> {
        let (socket, _) = tokio::time::timeout(
            CONNECT_TIMEOUT,
            tokio_tungstenite::connect_async(TWITCH_IRC_WS_URL),
        )
        .await
        .context("connecting to Twitch IRC timed out")?
        .context("connecting to Twitch IRC WebSocket")?;
        Self::from_socket(socket, auth).await
    }

    /// Re-establishes the connection in place with the same credentials.
    pub(crate) async fn reconnect(&mut self) -> anyhow::Result<()> {
        let fresh = Self::connect(self.auth.clone()).await?;
        self.socket = fresh.socket;
        self.lines = fresh.lines;
        Ok(())
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> IrcClient<S> {
    /// Runs the Twitch IRC handshake over an already-open WebSocket stream.
    async fn from_socket(
        socket: WebSocketStream<S>,
        auth: Option<TwitchAuth>,
    ) -> anyhow::Result<Self> {
        let mut client = Self {
            auth,
            socket,
            lines: VecDeque::new(),
        };
        tokio::time::timeout(HANDSHAKE_TIMEOUT, client.handshake())
            .await
            .context("Twitch IRC handshake timed out")??;
        Ok(client)
    }

    async fn handshake(&mut self) -> anyhow::Result<()> {
        self.send_raw("CAP REQ :twitch.tv/commands twitch.tv/tags\r\n")
            .await
            .context("sending CAP REQ")?;
        match self.auth.clone() {
            Some(a) => {
                let pass = if a.oauth_pass.starts_with("oauth:") {
                    a.oauth_pass
                } else {
                    format!("oauth:{}", a.oauth_pass)
                };
                self.send_raw(&format!("PASS {pass}\r\n"))
                    .await
                    .context("sending PASS")?;
                self.send_raw(&format!("NICK {}\r\n", a.login))
                    .await
                    .context("sending NICK")?;
            }
            None => {
                let nick = anon_nick();
                self.send_raw(&format!("NICK {nick}\r\n"))
                    .await
                    .context("sending anonymous NICK")?;
            }
        }

        loop {
            let msg = match self.recv().await.context("reading IRC handshake")? {
                IrcEvent::Message(m) => m,
                IrcEvent::WsPing(data) => {
                    self.ws_pong(data).await?;
                    continue;
                }
            };
            match msg.command() {
                tmi::Command::RplWelcome => return Ok(()),
                tmi::Command::Capability => {
                    if msg.params().is_some_and(|p| p.contains("NAK")) {
                        anyhow::bail!("Twitch IRC rejected capabilities: {:?}", msg.params());
                    }
                }
                tmi::Command::Notice => {
                    let text = msg.text().unwrap_or_default();
                    let lower = text.to_ascii_lowercase();
                    if lower.contains("authentication failed")
                        || lower.contains("improperly formatted auth")
                    {
                        anyhow::bail!("Login authentication failed");
                    }
                    anyhow::bail!("Twitch IRC handshake notice: {text}");
                }
                tmi::Command::Ping => {
                    if let Ok(tmi::Message::Ping(ping)) = msg.as_typed() {
                        self.pong(&ping).await?;
                    }
                }
                _ => {}
            }
        }
    }

    /// Reads the next parsed IRC message or WebSocket Ping notification,
    /// splitting multi-line WebSocket text frames into individual IRC lines.
    /// Cancel-safe: performs no socket writes while awaiting incoming frames.
    pub(crate) async fn recv(&mut self) -> anyhow::Result<IrcEvent> {
        loop {
            while let Some(line) = self.lines.pop_front() {
                if let Some(parsed) = tmi::IrcMessageRef::parse(&line) {
                    return Ok(IrcEvent::Message(parsed.into_owned()));
                }
                tracing::debug!("skipping unparseable Twitch IRC line: {line}");
            }

            let Some(frame) = self.socket.next().await else {
                anyhow::bail!("Twitch IRC connection closed");
            };
            match frame.context("Twitch IRC WebSocket read error")? {
                WsMessage::Text(text) => {
                    for line in text.split('\n') {
                        let line = line.trim_end_matches('\r');
                        if !line.is_empty() {
                            self.lines.push_back(line.to_string());
                        }
                    }
                }
                WsMessage::Ping(data) => return Ok(IrcEvent::WsPing(data)),
                WsMessage::Close(Some(close)) => {
                    anyhow::bail!(
                        "Twitch IRC WebSocket closed ({}): {}",
                        close.code,
                        close.reason
                    );
                }
                WsMessage::Close(None) => {
                    anyhow::bail!("Twitch IRC WebSocket closed");
                }
                _ => {}
            }
        }
    }

    /// Answers a WebSocket Ping frame outside `tokio::select!`.
    pub(crate) async fn ws_pong(
        &mut self,
        data: tokio_tungstenite::tungstenite::Bytes,
    ) -> anyhow::Result<()> {
        self.socket
            .send(WsMessage::Pong(data))
            .await
            .context("answering Twitch IRC WebSocket ping")
    }

    /// Sends a raw IRC command line on the WebSocket.
    pub(crate) async fn send_raw(&mut self, raw: &str) -> anyhow::Result<()> {
        self.socket
            .send(WsMessage::Text(raw.into()))
            .await
            .context("Twitch IRC WebSocket write error")
    }

    /// Joins `channel` (expects `#name`), stripping CR/LF to guard framing.
    pub(crate) async fn join(&mut self, channel: &str) -> anyhow::Result<()> {
        let clean: String = channel
            .chars()
            .filter(|&c| !matches!(c, '\r' | '\n' | ' '))
            .collect();
        self.send_raw(&format!("JOIN {clean}\r\n")).await
    }

    /// Answers a server IRC `PING`.
    pub(crate) async fn pong(&mut self, ping: &tmi::Ping<'_>) -> anyhow::Result<()> {
        match ping.nonce() {
            Some(nonce) => self.send_raw(&format!("PONG :{nonce}\r\n")).await,
            None => self.send_raw("PONG\r\n").await,
        }
    }

    /// Sends a `PRIVMSG` (optionally threaded as a reply via `reply-parent-msg-id`).
    pub(crate) async fn send_privmsg(
        &mut self,
        channel: &str,
        text: &str,
        reply_parent_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let line = match reply_parent_id {
            Some(id) if !id.is_empty() => {
                format!("@reply-parent-msg-id={id} PRIVMSG {channel} :{text}\r\n")
            }
            _ => format!("PRIVMSG {channel} :{text}\r\n"),
        };
        self.send_raw(&line).await
    }
}

/// Generates a `justinfan<5-digit>` anonymous nick without needing `rand`.
fn anon_nick() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(12345);
    format!("justinfan{}", 10_000 + (nanos % 89_999))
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

    async fn recv_text(socket: &mut WebSocketStream<DuplexStream>) -> String {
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
    async fn anonymous_handshake_and_multiline_frame_parsing() {
        let (client_ws, mut server) = sockets().await;
        let server_task = async {
            assert!(recv_text(&mut server).await.starts_with("CAP REQ :"));
            assert!(recv_text(&mut server).await.starts_with("NICK justinfan"));
            send(
                &mut server,
                ":tmi.twitch.tv CAP * ACK :twitch.tv/commands twitch.tv/tags\r\n\
                 :tmi.twitch.tv 001 justinfan12345 :Welcome, GLHF!\r\n",
            )
            .await;
            assert_eq!(recv_text(&mut server).await, "JOIN #test\r\n");
            send(
                &mut server,
                ":tmi.twitch.tv PING :tmi.twitch.tv\r\n\
                 :tmi.twitch.tv RECONNECT\r\n",
            )
            .await;
            assert_eq!(recv_text(&mut server).await, "PONG :tmi.twitch.tv\r\n");
        };
        let client_task = async {
            let mut client = IrcClient::from_socket(client_ws, None).await.unwrap();
            client.join("#test").await.unwrap();
            let IrcEvent::Message(first) = client.recv().await.unwrap() else {
                panic!("expected PING IRC message");
            };
            let tmi::Message::Ping(ping) = first.as_typed().unwrap() else {
                panic!("expected PING");
            };
            client.pong(&ping).await.unwrap();
            let IrcEvent::Message(second) = client.recv().await.unwrap() else {
                panic!("expected RECONNECT IRC message");
            };
            assert!(matches!(
                second.as_typed().unwrap(),
                tmi::Message::Reconnect
            ));
        };
        tokio::join!(server_task, client_task);
    }

    #[tokio::test]
    async fn authenticated_handshake_and_privmsg_reply() {
        let (client_ws, mut server) = sockets().await;
        let auth = TwitchAuth {
            login: "viewer".into(),
            oauth_pass: "secret_token".into(),
        };
        let server_task = async {
            assert!(recv_text(&mut server).await.starts_with("CAP REQ :"));
            assert_eq!(recv_text(&mut server).await, "PASS oauth:secret_token\r\n");
            assert_eq!(recv_text(&mut server).await, "NICK viewer\r\n");
            send(
                &mut server,
                ":tmi.twitch.tv CAP * ACK :twitch.tv/commands twitch.tv/tags\r\n\
                 :tmi.twitch.tv 001 viewer :Welcome, GLHF!\r\n",
            )
            .await;
            assert_eq!(recv_text(&mut server).await, "PRIVMSG #chan :hello\r\n");
            assert_eq!(
                recv_text(&mut server).await,
                "@reply-parent-msg-id=abc-123 PRIVMSG #chan :reply\r\n"
            );
        };
        let client_task = async {
            let mut client = IrcClient::from_socket(client_ws, Some(auth)).await.unwrap();
            client.send_privmsg("#chan", "hello", None).await.unwrap();
            client
                .send_privmsg("#chan", "reply", Some("abc-123"))
                .await
                .unwrap();
        };
        tokio::join!(server_task, client_task);
    }

    #[tokio::test]
    async fn handshake_fails_on_auth_notice() {
        let (client_ws, mut server) = sockets().await;
        let auth = TwitchAuth {
            login: "viewer".into(),
            oauth_pass: "oauth:bad".into(),
        };
        let server_task = async {
            let _ = recv_text(&mut server).await;
            let _ = recv_text(&mut server).await;
            let _ = recv_text(&mut server).await;
            send(
                &mut server,
                ":tmi.twitch.tv NOTICE * :Login authentication failed\r\n",
            )
            .await;
        };
        let (res, ()) = tokio::join!(IrcClient::from_socket(client_ws, Some(auth)), server_task);
        assert!(
            res.err()
                .unwrap()
                .to_string()
                .contains("authentication failed")
        );
    }
}
