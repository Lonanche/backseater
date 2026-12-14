//! One chat's realtime connection over whichever transport Kick assigned it,
//! yielding the same frames either way.

use std::time::Duration;

use anyhow::Context;
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_tungstenite::{
    tungstenite::{client::IntoClientRequest, http::HeaderValue},
    MaybeTlsStream, WebSocketStream,
};

use crate::api::{self, Realtime};
use crate::centrifugo;
use crate::pusher::{self, PusherFrame};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// How long before expiry the Centrifugo token is renewed.
const REFRESH_LEAD: Duration = Duration::from_secs(120);
/// Delay before retrying a failed token renewal.
const REFRESH_RETRY: Duration = Duration::from_secs(30);

pub(crate) enum NextFrame {
    Frame(PusherFrame),
    Closed,
    Timeout,
}

pub(crate) enum Feed {
    Pusher {
        socket: Box<Socket>,
        keepalive: pusher::Keepalive,
    },
    Centrifugo {
        session: Box<centrifugo::Session<MaybeTlsStream<TcpStream>>>,
        client_id: String,
        ttl: Option<Duration>,
        refresh_at: Option<Instant>,
        /// In-flight token fetch running concurrently so a slow HTTP renewal
        /// never starves Centrifugo `{}` pings.
        refresh_task: Option<tokio::task::JoinHandle<anyhow::Result<String>>>,
    },
}

impl Drop for Feed {
    fn drop(&mut self) {
        if let Feed::Centrifugo {
            refresh_task: Some(handle),
            ..
        } = self
        {
            handle.abort();
        }
    }
}

impl Feed {
    /// Connects and subscribes to `primary` (confirmed before returning) plus
    /// `aliases` (best effort). Returns events that arrived during the handshake.
    pub(crate) async fn open(
        channel_id: u64,
        primary: &str,
        aliases: &[String],
    ) -> anyhow::Result<(Self, std::collections::VecDeque<PusherFrame>)> {
        let client_id = uuid::Uuid::new_v4().to_string();
        match api::fetch_realtime(channel_id, &client_id).await? {
            Realtime::Pusher { url } => {
                let (mut ws, _) = tokio::time::timeout(
                    Duration::from_secs(15),
                    tokio_tungstenite::connect_async(url),
                )
                .await
                .context("connecting to Kick Pusher timed out")?
                .context("connecting to Kick Pusher")?;
                let pending = pusher::handshake(&mut ws, primary).await?;
                for alias in aliases {
                    pusher::subscribe(&mut ws, alias).await?;
                }
                tracing::debug!("kick chat {primary} over Pusher");
                Ok((
                    Feed::Pusher {
                        socket: Box::new(ws),
                        keepalive: pusher::Keepalive::default(),
                    },
                    pending,
                ))
            }
            Realtime::Centrifugo { url } => {
                let token = api::fetch_realtime_token(&client_id).await?;
                let mut request = url
                    .as_str()
                    .into_client_request()
                    .context("building the Kick realtime request")?;
                // The server refuses the upgrade from any other origin.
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
                let (mut session, connected) = centrifugo::Session::connect(ws, &token).await?;
                let pending = session.subscribe(primary, aliases).await?;
                let ttl = connected.ttl.map(Duration::from_secs);
                tracing::debug!("kick chat {primary} over Centrifugo ({url})");
                Ok((
                    Feed::Centrifugo {
                        session: Box::new(session),
                        client_id,
                        ttl,
                        refresh_at: ttl.map(refresh_deadline),
                        refresh_task: None,
                    },
                    pending,
                ))
            }
        }
    }

    /// The next event, yielding [`NextFrame::Timeout`] if `deadline` elapses
    /// while waiting for incoming data (without cancelling in-flight ping/pong
    /// writes or token renewals).
    pub(crate) async fn next_frame_until(
        &mut self,
        deadline: Option<Instant>,
    ) -> anyhow::Result<NextFrame> {
        match self {
            Feed::Pusher { socket, keepalive } => {
                match pusher::next_frame_until(socket, keepalive, deadline).await? {
                    pusher::NextEvent::Frame(f) => Ok(NextFrame::Frame(f)),
                    pusher::NextEvent::Closed => Ok(NextFrame::Closed),
                    pusher::NextEvent::Timeout => Ok(NextFrame::Timeout),
                }
            }
            Feed::Centrifugo {
                session,
                client_id,
                ttl,
                refresh_at,
                refresh_task,
            } => loop {
                if let Some(new_ttl) = session.take_refreshed_ttl() {
                    *ttl = Some(new_ttl);
                    *refresh_at = Some(refresh_deadline(new_ttl));
                }
                let due = if refresh_task.is_none() {
                    *refresh_at
                } else {
                    None
                };
                // Pick the earliest of caller deadline and refresh deadline so
                // `session.next_frame_until` handles cancel-safe wakeup without
                // dropping an in-flight WebSocket write.
                let next_wake = match (deadline, due) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                if refresh_task.is_some() {
                    // Drive refresh task completion alongside cancel-safe read.
                    // Note: we only poll `fetch_done` when a task is running, and
                    // `session.next_frame_until` returns immediately on a frame or
                    // caller deadline.
                    let task = refresh_task.as_mut().unwrap();
                    tokio::select! {
                        res = task => {
                            *refresh_task = None;
                            *refresh_at = Some(match res {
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
                        ev = session.next_frame_until(next_wake) => match ev? {
                            centrifugo::NextEvent::Frame(f) => return Ok(NextFrame::Frame(f)),
                            centrifugo::NextEvent::Closed => return Ok(NextFrame::Closed),
                            centrifugo::NextEvent::Timeout => {
                                if deadline.is_some_and(|d| Instant::now() >= d) {
                                    return Ok(NextFrame::Timeout);
                                }
                            }
                        }
                    }
                } else {
                    match session.next_frame_until(next_wake).await? {
                        centrifugo::NextEvent::Frame(f) => return Ok(NextFrame::Frame(f)),
                        centrifugo::NextEvent::Closed => return Ok(NextFrame::Closed),
                        centrifugo::NextEvent::Timeout => {
                            if due.is_some_and(|d| Instant::now() >= d) {
                                let cid = client_id.clone();
                                *refresh_task = Some(tokio::spawn(async move {
                                    api::fetch_realtime_token(&cid).await
                                }));
                            }
                            if deadline.is_some_and(|d| Instant::now() >= d) {
                                return Ok(NextFrame::Timeout);
                            }
                        }
                    }
                }
            },
        }
    }
}

fn refresh_deadline(ttl: Duration) -> Instant {
    Instant::now() + ttl.saturating_sub(REFRESH_LEAD).max(ttl / 2)
}
