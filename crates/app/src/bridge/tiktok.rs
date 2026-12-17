//! TikTok read-only chat bridge and native emote harvesting.

use std::collections::HashSet;
use std::sync::Arc;

use bks_platform::{ChatEvent, ChatSource};
use bks_tiktok::TikTokSource;

use super::{emit_emotes, harvest_emotes};
use crate::source_hub::EventSink as Sink;

pub(super) async fn run_tiktok(channel: String, tx: Sink) {
    let mut stream = match TikTokSource.join(&channel).await {
        Ok(stream) => stream,
        Err(err) => {
            let _ = tx.send(ChatEvent::Error(format!("TikTok: {err:#}"))).await;
            return;
        }
    };
    let mut emotes = Vec::new();
    let mut seen = HashSet::new();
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
