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

/// Formats a Kick title/category change notice when at least one field changed.
fn kick_stream_update_notice(
    prev_title: &str,
    prev_cat: &str,
    title: &str,
    category: &str,
) -> Option<String> {
    let title_changed = !title.is_empty() && title != prev_title;
    let cat_changed = !category.is_empty() && category != prev_cat;
    match (title_changed, cat_changed) {
        (true, true) => Some(format!("Stream updated — {title} ({category})")),
        (true, false) => Some(format!("Stream title updated — {title}")),
        (false, true) => Some(format!("Stream category updated — {category}")),
        (false, false) => None,
    }
}

/// Polls Kick's `/livestream` endpoint every [`LIVE_POLL_SECS`], emitting
/// `Viewers` on viewer-count changes and a Kick-badged `PlatformNotice` + live
/// metadata refresh whenever the stream title or category changes while live.
pub(super) async fn poll_kick_viewers(channel: String, tx: Sink) {
    let mut prev_viewers: Option<Option<u64>> = None;
    let mut prev_meta: Option<(String, String)> = None;
    loop {
        if tx.is_closed() {
            break;
        }
        let mut offline = matches!(prev_viewers, Some(None));
        match bks_kick::fetch_livestream(&channel).await {
            Ok(None) => {
                offline = true;
                prev_meta = None;
                if prev_viewers != Some(None) {
                    prev_viewers = Some(None);
                    let event = ChatEvent::Viewers {
                        platform: bks_core::Platform::Kick,
                        count: None,
                    };
                    if tx.send(event).await.is_err() {
                        break;
                    }
                }
            }
            Ok(Some(snap)) => {
                offline = false;
                if let Some(count) = snap.viewers
                    && prev_viewers != Some(Some(count))
                {
                    prev_viewers = Some(Some(count));
                    let event = ChatEvent::Viewers {
                        platform: bks_core::Platform::Kick,
                        count: Some(count),
                    };
                    if tx.send(event).await.is_err() {
                        break;
                    }
                }
                if !snap.title.is_empty() || !snap.category.is_empty() {
                    let next_meta = (snap.title.clone(), snap.category.clone());
                    if let Some((prev_title, prev_cat)) = &prev_meta
                        && let Some(notice) = kick_stream_update_notice(
                            prev_title,
                            prev_cat,
                            &snap.title,
                            &snap.category,
                        )
                    {
                        if tx
                            .send(ChatEvent::PlatformNotice {
                                platform: bks_core::Platform::Kick,
                                text: notice,
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                        if tx
                            .send(ChatEvent::Live(Box::new(bks_platform::LiveEvent {
                                platform: bks_core::Platform::Kick,
                                historical: false,
                                live: true,
                                title: snap.title,
                                game: snap.category,
                                started_at: snap.started_at,
                                last_stream: None,
                                link: None,
                            })))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    prev_meta = Some(next_meta);
                }
            }
            Err(err) => {
                tracing::warn!("kick livestream poll failed for {channel}: {err:#}");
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
                resolve_kick_message(Arc::make_mut(&mut msg), &registry);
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
                resolve_kick_message(Arc::make_mut(&mut message), &registry);
                ChatEvent::PinMessage {
                    platform,
                    pinned_by,
                    message,
                    ends_at,
                }
            }
            ChatEvent::Event(mut ev) => {
                if let Some(msg) = &mut ev.message {
                    resolve_kick_message(Arc::make_mut(msg), &registry);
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

/// Resolves 3rd-party emotes on a Kick message (including its reply parent's
/// preview tokens) and fills bundled Kick standard badges.
fn resolve_kick_message(msg: &mut bks_core::Message, registry: &EmoteRegistry) {
    if !registry.is_empty() {
        let els = std::mem::take(&mut msg.elements);
        msg.elements = registry.resolve_elements(&msg.channel, els);
        if let Some(reply) = msg.reply.as_deref_mut()
            && !reply.elements.is_empty()
        {
            let r_els = std::mem::take(&mut reply.elements);
            reply.elements = registry.resolve_elements(&msg.channel, r_els);
        }
    }
    resolve_kick_badges(msg);
}

/// Fills Kick standard badges with their bundled asset path and drops any with no
/// known image. Subscriber badges already carry a CDN url (filled by the connector
/// from channel resolution), so they're kept as-is. Known bundled standard badges
/// hit a lock-free `OnceLock<HashMap>` fast path; unknown or custom-titled badges
/// fall back to an interned mutex cache.
fn resolve_kick_badges(msg: &mut bks_core::Message) {
    static STATIC_BADGES: OnceLock<HashMap<&'static str, Arc<bks_core::Badge>>> = OnceLock::new();
    static INTERNED: OnceLock<Mutex<HashMap<String, Arc<bks_core::Badge>>>> = OnceLock::new();
    let statics = STATIC_BADGES.get_or_init(|| {
        const DEFAULTS: &[(&str, &str)] = &[
            ("bot", "Bot"),
            ("broadcaster", "Broadcaster"),
            ("founder", "Founder"),
            ("moderator", "Moderator"),
            ("og", "OG"),
            ("sidekick", "Sidekick"),
            ("staff", "Staff"),
            ("sub_gifter", "Sub Gifter"),
            ("subscriber", "Subscriber"),
            ("trainwreckstv", "TrainwrecksTV"),
            ("verified", "Verified"),
            ("vip", "VIP"),
        ];
        DEFAULTS
            .iter()
            .filter_map(|&(id, title)| {
                let path = crate::assets::kick_badge_path(id)?;
                Some((
                    id,
                    Arc::new(bks_core::Badge {
                        id: id.to_string(),
                        url: path.to_string(),
                        title: Some(title.to_string()),
                        info: None,
                    }),
                ))
            })
            .collect()
    });

    let mut resolved = Vec::with_capacity(msg.author.badges.len());
    for badge in msg.author.badges.drain(..) {
        if !badge.url.is_empty() {
            resolved.push(badge); // Already resolved (subscriber tier image or v2).
            continue;
        }
        if let Some(entry) = statics.get(badge.id.as_str()) {
            if entry.title == badge.title {
                resolved.push(Arc::clone(entry));
            } else {
                resolved.push(Arc::new(bks_core::Badge {
                    id: badge.id.clone(),
                    url: entry.url.clone(),
                    title: badge.title.clone(),
                    info: None,
                }));
            }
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

#[cfg(test)]
mod tests {
    use super::kick_stream_update_notice;

    #[test]
    fn kick_stream_update_notice_formats_title_and_category_diffs() {
        assert_eq!(
            kick_stream_update_notice("Old", "Rust", "New", "Just Chatting").as_deref(),
            Some("Stream updated — New (Just Chatting)")
        );
        assert_eq!(
            kick_stream_update_notice("Old", "Rust", "New", "Rust").as_deref(),
            Some("Stream title updated — New")
        );
        assert_eq!(
            kick_stream_update_notice("Same", "Rust", "Same", "Just Chatting").as_deref(),
            Some("Stream category updated — Just Chatting")
        );
        assert_eq!(
            kick_stream_update_notice("Same", "Rust", "Same", "Rust"),
            None
        );
        assert_eq!(kick_stream_update_notice("Old", "Rust", "", ""), None);
    }
}
