//! Pusher realtime transport for Kick channels that haven't migrated to
//! Centrifugo (Centrifugo connections run through [`crate::feed_manager`]).

use std::collections::VecDeque;
use std::time::Duration;

use anyhow::Context;
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::pusher::{self, PusherFrame};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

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
}

impl Feed {
    pub(crate) async fn open_pusher(
        url: String,
        primary: &str,
        aliases: &[String],
    ) -> anyhow::Result<(Self, VecDeque<PusherFrame>)> {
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
        }
    }
}
