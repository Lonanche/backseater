//! Kick viewer-count polling and chat/emote/badge bridge.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

use bks_emotes::EmoteRegistry;
use bks_kick::KickSource;
use bks_platform::{ChatEvent, ChatSource};

use super::seventv::SeventvLiveDriver;
use super::{
    LIVE_POLL_SECS, drain_while, emit_emotes, harvest_emotes, kick_providers, load_emotes,
    merge_picker_emotes, seventv_globals,
};
use crate::controller::Controller;
use crate::source_hub::EventSink as Sink;

/// The Kick viewer-count poll's slower cadence while the channel is offline —
/// going live is push-based (Pusher), so only the first *count* waits this long.
const KICK_OFFLINE_POLL_SECS: u64 = 120;

/// Polls Kick's concurrent viewer count every [`LIVE_POLL_SECS`], emitting a
/// `Viewers` event on a change. Only the *count* is polled — Kick's live/offline
/// transitions stay push-based (Pusher) — because Kick has no viewer-count push
/// event. `Ok(None)` (offline) clears the count; a failed request keeps the
/// previous one.
pub(super) async fn poll_kick_viewers(channel: String, tx: Sink) {
    let mut prev: Option<Option<u64>> = None;
    loop {
        if tx.is_closed() {
            break;
        }
        let mut offline = matches!(prev, Some(None));
        match bks_kick::fetch_viewer_count(&channel).await {
            Ok(count) => {
                offline = count.is_none();
                if prev != Some(count) {
                    prev = Some(count);
                    let event = ChatEvent::Viewers {
                        platform: bks_core::Platform::Kick,
                        count,
                    };
                    if tx.send(event).await.is_err() {
                        break;
                    }
                }
            }
            Err(err) => {
                tracing::warn!("kick viewer-count check failed for {channel}: {err:#}");
            }
        }
        let secs = if offline {
            KICK_OFFLINE_POLL_SECS
        } else {
            LIVE_POLL_SECS
        };
        tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
    }
}

/// Drives the Kick connection: resolves 7TV emotes (Kick's own emotes arrive
/// already inline-parsed, so resolution only fills in remaining text runs) and
/// records each chatter's numeric id with the controller so moderation can
/// target seen chatters without an extra channel-slug lookup.
pub(super) async fn run_kick(
    source: Arc<KickSource>,
    channel: String,
    tx: Sink,
    controller: Controller,
) {
    let emote_providers = kick_providers();
    let mut registry = EmoteRegistry::with_globals(seventv_globals().await);
    let mut native_emotes: Vec<Arc<bks_core::Emote>> = Vec::new();
    let mut seen_native_names: HashSet<String> = HashSet::new();
    let mut seventv = SeventvLiveDriver::new(bks_core::Platform::Kick);
    let mut pending: VecDeque<ChatEvent> = VecDeque::new();

    let mut stream = match source.join(&channel).await {
        Ok(stream) => stream,
        Err(err) => {
            let _ = tx
                .send(ChatEvent::Error(format!("kick failed: {err:#}")))
                .await;
            return;
        }
    };

    loop {
        let event = if let Some(ev) = pending.pop_front() {
            ev
        } else {
            tokio::select! {
                ev = stream.recv() => match ev {
                    Some(ev) => ev,
                    None => break,
                },
                ev = seventv.next_event() => {
                    seventv.apply_event(ev, &mut registry, &native_emotes, &tx).await;
                    continue;
                }
            }
        };
        let forward = match event {
            ChatEvent::Message(mut msg) => {
                if let Ok(id) = msg.author.user_id.parse::<u64>() {
                    controller.note_kick_user(&msg.author.login, id);
                }
                controller.sync_kick_mod_from_message(&msg).await;
                if native_emotes.len() < 1024
                    && harvest_emotes(&msg, &mut native_emotes, &mut seen_native_names)
                {
                    let ch = seventv.channel_name().unwrap_or(&msg.channel);
                    let merged = merge_picker_emotes(&registry, ch, &native_emotes);
                    emit_emotes(bks_core::Platform::Kick, merged, &tx).await;
                }
                let resolved = Arc::make_mut(&mut msg);
                if !registry.is_empty() {
                    let els = std::mem::take(&mut resolved.elements);
                    resolved.elements = registry.resolve_elements(&resolved.channel, els);
                }
                resolve_kick_badges(resolved);
                ChatEvent::Message(msg)
            }
            ChatEvent::Channel(meta) => {
                let native = {
                    let native_fut = bks_kick::fetch_channel_emotes(&meta.name);
                    let seventv_fut = load_emotes(&mut registry, &emote_providers, &meta);
                    let (_, native) = drain_while(&mut stream, &mut pending, async {
                        tokio::join!(seventv_fut, native_fut)
                    })
                    .await;
                    native
                };

                seventv.sync(&meta);
                match native {
                    Ok(natives) => {
                        for emote in natives {
                            if seen_native_names.insert(emote.name.clone()) {
                                native_emotes.push(Arc::new(emote));
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            "failed to load native Kick emotes for {}: {err:#}",
                            meta.name
                        )
                    }
                }
                let merged = merge_picker_emotes(&registry, &meta.name, &native_emotes);
                emit_emotes(bks_core::Platform::Kick, merged, &tx).await;
                continue;
            }
            ChatEvent::PinMessage {
                platform,
                pinned_by,
                mut message,
                ends_at,
            } => {
                let resolved = Arc::make_mut(&mut message);
                if !registry.is_empty() {
                    let els = std::mem::take(&mut resolved.elements);
                    resolved.elements = registry.resolve_elements(&resolved.channel, els);
                }
                resolve_kick_badges(resolved);
                ChatEvent::PinMessage {
                    platform,
                    pinned_by,
                    message,
                    ends_at,
                }
            }
            ChatEvent::Event(mut ev) => {
                if let Some(msg) = &mut ev.message {
                    let resolved = Arc::make_mut(msg);
                    if !registry.is_empty() {
                        let els = std::mem::take(&mut resolved.elements);
                        resolved.elements = registry.resolve_elements(&resolved.channel, els);
                    }
                    resolve_kick_badges(resolved);
                }
                ChatEvent::Event(ev)
            }
            other => other,
        };
        if tx.send(forward).await.is_err() {
            break;
        }
    }
}

/// Fills Kick standard badges with their bundled asset path and drops any with no
/// known image. Subscriber badges already carry a CDN url (filled by the connector
/// from channel resolution), so they're kept as-is. Standard badges share one
/// interned `Arc<Badge>` process-wide per badge id.
fn resolve_kick_badges(msg: &mut bks_core::Message) {
    static INTERNED: OnceLock<Mutex<HashMap<String, Arc<bks_core::Badge>>>> = OnceLock::new();
    let mut resolved = Vec::with_capacity(msg.author.badges.len());
    for badge in msg.author.badges.drain(..) {
        if !badge.url.is_empty() {
            resolved.push(badge); // Already resolved (subscriber tier image or v2).
            continue;
        }
        let Some(path) = crate::assets::kick_badge_path(&badge.id) else {
            continue;
        };
        let mut cache = INTERNED
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = cache.entry(badge.id.clone()).or_insert_with(|| {
            Arc::new(bks_core::Badge {
                id: badge.id.clone(),
                url: path.to_string(),
                title: badge.title.clone(),
                info: None,
            })
        });
        if entry.title == badge.title {
            resolved.push(Arc::clone(entry));
        } else {
            resolved.push(Arc::new(bks_core::Badge {
                id: badge.id.clone(),
                url: path.to_string(),
                title: badge.title.clone(),
                info: None,
            }));
        }
    }
    msg.author.badges = resolved;
}
