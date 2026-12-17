//! Shared 7TV EventAPI live emote-set driver across Twitch, Kick, and YouTube.

use std::sync::Arc;

use bks_emotes::{EmoteRegistry, SeventvProvider};
use bks_platform::{ChannelMeta, ChatEvent};

use super::{emit_emotes, merge_picker_emotes};
use crate::source_hub::EventSink as Sink;

pub(super) struct SeventvReloadResult {
    channel_id: String,
    emotes: Vec<bks_core::Emote>,
    meta: Option<bks_emotes::SeventvChannelMeta>,
    new_set_name: Option<String>,
    actor: Option<String>,
}

struct SeventvLiveState {
    reg: bks_emotes::SeventvRegistration,
    channel_name: String,
    channel_id: String,
    cache_url: String,
    pending_reload: Option<tokio::task::JoinHandle<Option<SeventvReloadResult>>>,
}

impl Drop for SeventvLiveState {
    fn drop(&mut self) {
        if let Some(handle) = self.pending_reload.take() {
            handle.abort();
        }
    }
}

pub(super) enum SeventvEvent {
    Delta(bks_emotes::EmoteSetDelta),
    Reloaded(Option<SeventvReloadResult>),
}

/// Shared driver for live 7TV emote-set updates (add/remove/rename/set-switch)
/// used by Twitch, Kick, and YouTube connectors.
pub(super) struct SeventvLiveDriver {
    platform: bks_core::Platform,
    delta_tx: tokio::sync::mpsc::Sender<bks_emotes::EmoteSetDelta>,
    delta_rx: tokio::sync::mpsc::Receiver<bks_emotes::EmoteSetDelta>,
    state: Option<SeventvLiveState>,
}

impl SeventvLiveDriver {
    pub(super) fn new(platform: bks_core::Platform) -> Self {
        let (delta_tx, delta_rx) = tokio::sync::mpsc::channel(64);
        Self {
            platform,
            delta_tx,
            delta_rx,
            state: None,
        }
    }

    pub(super) fn channel_name(&self) -> Option<&str> {
        self.state.as_ref().map(|live| live.channel_name.as_str())
    }

    pub(super) fn sync(&mut self, meta: &ChannelMeta) {
        let st_meta = seventv_provider_for(self.platform).cached_channel_meta(&meta.id);
        sync_seventv_live(&mut self.state, meta, st_meta, &self.delta_tx);
    }

    pub(super) async fn next_event(&mut self) -> SeventvEvent {
        tokio::select! {
            delta = self.delta_rx.recv() => match delta {
                Some(delta) => SeventvEvent::Delta(delta),
                None => std::future::pending().await,
            },
            reload = poll_seventv_reload(&mut self.state) => {
                if let Some(live) = self.state.as_mut() {
                    live.pending_reload = None;
                }
                SeventvEvent::Reloaded(reload)
            }
        }
    }

    pub(super) async fn apply_event(
        &mut self,
        event: SeventvEvent,
        registry: &mut EmoteRegistry,
        native_emotes: &[Arc<bks_core::Emote>],
        tx: &Sink,
    ) {
        let Some(live) = self.state.as_mut() else {
            return;
        };
        match event {
            SeventvEvent::Delta(delta) => {
                handle_seventv_delta(self.platform, live, registry, native_emotes, delta, tx).await;
            }
            SeventvEvent::Reloaded(Some(res)) => {
                apply_seventv_set_reload(self.platform, live, registry, native_emotes, res, tx)
                    .await;
            }
            SeventvEvent::Reloaded(None) => {}
        }
    }
}

fn seventv_provider_for(platform: bks_core::Platform) -> SeventvProvider {
    match platform {
        bks_core::Platform::Twitch | bks_core::Platform::TikTok => SeventvProvider::new(),
        bks_core::Platform::Kick => SeventvProvider::for_kick(),
        bks_core::Platform::YouTube => SeventvProvider::for_youtube(),
    }
}

async fn poll_seventv_reload(
    seventv_live: &mut Option<SeventvLiveState>,
) -> Option<SeventvReloadResult> {
    match seventv_live
        .as_mut()
        .and_then(|l| l.pending_reload.as_mut())
    {
        Some(handle) => handle.await.ok().flatten(),
        None => std::future::pending().await,
    }
}

fn sync_seventv_live(
    seventv_live: &mut Option<SeventvLiveState>,
    meta: &ChannelMeta,
    st_meta: Option<bks_emotes::SeventvChannelMeta>,
    delta_tx: &tokio::sync::mpsc::Sender<bks_emotes::EmoteSetDelta>,
) {
    match (seventv_live.as_mut(), st_meta) {
        (None, Some(st_meta)) => {
            let reg = bks_emotes::register_channel(
                st_meta.emote_set_id,
                st_meta.user_id,
                delta_tx.clone(),
            );
            *seventv_live = Some(SeventvLiveState {
                reg,
                channel_name: meta.name.clone(),
                channel_id: meta.id.clone(),
                cache_url: st_meta.cache_url,
                pending_reload: None,
            });
        }
        (Some(live), st_meta) => {
            if live.channel_id != meta.id || live.channel_name != meta.name {
                live.channel_name = meta.name.clone();
                live.channel_id = meta.id.clone();
                if let Some(handle) = live.pending_reload.take() {
                    handle.abort();
                }
            }
            let next_set_id = st_meta.as_ref().and_then(|m| m.emote_set_id.clone());
            if live.reg.emote_set_id() != next_set_id.as_deref() {
                if let Some(handle) = live.pending_reload.take() {
                    handle.abort();
                }
                live.reg.switch_emote_set(next_set_id);
            }
            if let Some(st_meta) = st_meta {
                live.cache_url = st_meta.cache_url;
            }
        }
        (None, None) => {}
    }
}

fn format_seventv_added(emote_name: &str, actor: Option<&str>) -> String {
    match actor {
        Some(actor) => format!("[7TV] {actor} added emote {emote_name}"),
        None => format!("[7TV] Added emote {emote_name}"),
    }
}

fn format_seventv_removed(emote_name: Option<&str>, actor: Option<&str>) -> String {
    match (actor, emote_name) {
        (Some(actor), Some(name)) => format!("[7TV] {actor} removed emote {name}"),
        (Some(actor), None) => format!("[7TV] {actor} removed an emote"),
        (None, Some(name)) => format!("[7TV] Removed emote {name}"),
        (None, None) => "[7TV] Removed an emote".to_string(),
    }
}

fn format_seventv_renamed(old_name: Option<&str>, new_name: &str, actor: Option<&str>) -> String {
    match (actor, old_name) {
        (Some(actor), Some(old)) => format!("[7TV] {actor} renamed emote {old} → {new_name}"),
        (Some(actor), None) => format!("[7TV] {actor} renamed an emote to {new_name}"),
        (None, Some(old)) => format!("[7TV] Renamed emote {old} → {new_name}"),
        (None, None) => format!("[7TV] Renamed an emote to {new_name}"),
    }
}

fn format_seventv_set_switched(set_name: Option<&str>, actor: Option<&str>) -> String {
    match (actor, set_name.filter(|s| !s.is_empty())) {
        (Some(actor), Some(name)) => format!("[7TV] {actor} switched emote set to {name}"),
        (Some(actor), None) => format!("[7TV] {actor} switched emote set"),
        (None, Some(name)) => format!("[7TV] Switched emote set to {name}"),
        (None, None) => "[7TV] Switched emote set".to_string(),
    }
}

fn apply_seventv_delta(
    registry: &mut EmoteRegistry,
    channel: &str,
    cache_url: &str,
    delta: bks_emotes::EmoteSetDelta,
) -> Option<String> {
    let notice = match delta {
        bks_emotes::EmoteSetDelta::Added { emote, actor, .. } => {
            let notice = format_seventv_added(&emote.name, actor.as_deref());
            registry.upsert_channel_emote(channel, emote);
            Some(notice)
        }
        bks_emotes::EmoteSetDelta::Removed {
            id, name, actor, ..
        } => registry
            .remove_channel_emote_by_id(channel, "7TV", &id)
            .map(|removed_name| {
                let shown = name.as_deref().or(Some(removed_name.as_str()));
                format_seventv_removed(shown, actor.as_deref())
            }),
        bks_emotes::EmoteSetDelta::Renamed {
            id,
            old_name,
            new_name,
            actor,
            ..
        } => registry
            .rename_channel_emote_by_id(channel, "7TV", &id, &new_name)
            .map(|prev_name| {
                let shown = old_name.as_deref().or(Some(prev_name.as_str()));
                format_seventv_renamed(shown, &new_name, actor.as_deref())
            }),
        bks_emotes::EmoteSetDelta::SetSwitched { .. } => None,
    };
    if notice.is_some() {
        bks_emotes::invalidate_url(cache_url);
    }
    notice
}

async fn handle_seventv_delta(
    platform: bks_core::Platform,
    live: &mut SeventvLiveState,
    registry: &mut EmoteRegistry,
    native_emotes: &[Arc<bks_core::Emote>],
    delta: bks_emotes::EmoteSetDelta,
    tx: &Sink,
) {
    match delta {
        bks_emotes::EmoteSetDelta::SetSwitched {
            new_set_id: _,
            new_set_name,
            actor,
        } => {
            let provider = seventv_provider_for(platform);
            bks_emotes::invalidate_url(&live.cache_url);
            provider.invalidate_channel_meta(&live.channel_id);
            if let Some(handle) = live.pending_reload.take() {
                handle.abort();
            }
            let channel_id = live.channel_id.clone();
            live.pending_reload = Some(tokio::spawn(async move {
                let Ok((emotes, meta)) = provider.load_channel_meta(&channel_id).await else {
                    return None;
                };
                Some(SeventvReloadResult {
                    channel_id,
                    emotes,
                    meta,
                    new_set_name,
                    actor,
                })
            }));
        }
        other => {
            if other.emote_set_id() != live.reg.emote_set_id() {
                return;
            }
            if let Some(notice) =
                apply_seventv_delta(registry, &live.channel_name, &live.cache_url, other)
            {
                let merged = merge_picker_emotes(registry, &live.channel_name, native_emotes);
                emit_emotes(platform, merged, tx).await;
                if crate::settings::show_7tv_emote_notices() {
                    let _ = tx.send(ChatEvent::Notice(notice)).await;
                }
            }
        }
    }
}

async fn apply_seventv_set_reload(
    platform: bks_core::Platform,
    live: &mut SeventvLiveState,
    registry: &mut EmoteRegistry,
    native_emotes: &[Arc<bks_core::Emote>],
    res: SeventvReloadResult,
    tx: &Sink,
) {
    if res.channel_id != live.channel_id {
        return;
    }
    let fetched_set_id = res.meta.as_ref().and_then(|m| m.emote_set_id.clone());
    if fetched_set_id.as_deref() == live.reg.emote_set_id() {
        return;
    }
    let set_name = res
        .new_set_name
        .or_else(|| res.meta.and_then(|m| m.emote_set_name));
    registry.replace_provider_channel_emotes(&live.channel_name, "7TV", res.emotes);
    live.reg.switch_emote_set(fetched_set_id);
    let merged = merge_picker_emotes(registry, &live.channel_name, native_emotes);
    emit_emotes(platform, merged, tx).await;
    if crate::settings::show_7tv_emote_notices() {
        let notice = format_seventv_set_switched(set_name.as_deref(), res.actor.as_deref());
        let _ = tx.send(ChatEvent::Notice(notice)).await;
    }
}

#[cfg(test)]
mod seventv_notice_tests {
    use super::*;

    fn stv_emote(id: &str, name: &str) -> bks_core::Emote {
        bks_core::Emote {
            id: id.into(),
            name: name.into(),
            url: format!("https://cdn.7tv.app/emote/{id}/1x.webp"),
            animated: false,
            tooltip: bks_core::EmoteTooltip {
                provider: "7TV".into(),
                author: None,
            },
        }
    }

    #[test]
    fn notice_formatting_handles_actors_names_and_fallbacks() {
        assert_eq!(
            format_seventv_added("catJam", Some("Mod")),
            "[7TV] Mod added emote catJam"
        );
        assert_eq!(
            format_seventv_added("catJam", None),
            "[7TV] Added emote catJam"
        );
        assert_eq!(
            format_seventv_removed(Some("Old"), Some("Mod")),
            "[7TV] Mod removed emote Old"
        );
        assert_eq!(
            format_seventv_removed(None, Some("Mod")),
            "[7TV] Mod removed an emote"
        );
        assert_eq!(
            format_seventv_removed(Some("Old"), None),
            "[7TV] Removed emote Old"
        );
        assert_eq!(format_seventv_removed(None, None), "[7TV] Removed an emote");
        assert_eq!(
            format_seventv_renamed(Some("Before"), "After", Some("Mod")),
            "[7TV] Mod renamed emote Before → After"
        );
        assert_eq!(
            format_seventv_renamed(None, "After", Some("Mod")),
            "[7TV] Mod renamed an emote to After"
        );
        assert_eq!(
            format_seventv_renamed(Some("Before"), "After", None),
            "[7TV] Renamed emote Before → After"
        );
        assert_eq!(
            format_seventv_renamed(None, "After", None),
            "[7TV] Renamed an emote to After"
        );
        assert_eq!(
            format_seventv_set_switched(Some("Winter"), Some("Streamer")),
            "[7TV] Streamer switched emote set to Winter"
        );
        assert_eq!(
            format_seventv_set_switched(None, Some("Streamer")),
            "[7TV] Streamer switched emote set"
        );
        assert_eq!(
            format_seventv_set_switched(Some("Winter"), None),
            "[7TV] Switched emote set to Winter"
        );
        assert_eq!(
            format_seventv_set_switched(None, None),
            "[7TV] Switched emote set"
        );
    }

    #[test]
    fn apply_seventv_delta_updates_registry_and_falls_back_to_cached_names() {
        let mut reg = EmoteRegistry::new();
        let notice = apply_seventv_delta(
            &mut reg,
            "chan",
            "https://7tv.io/v3/users/twitch/1",
            bks_emotes::EmoteSetDelta::Added {
                emote_set_id: "s1".into(),
                emote: stv_emote("e1", "catJam"),
                actor: Some("Alice".into()),
            },
        );
        assert_eq!(notice.as_deref(), Some("[7TV] Alice added emote catJam"));

        let notice = apply_seventv_delta(
            &mut reg,
            "chan",
            "https://7tv.io/v3/users/twitch/1",
            bks_emotes::EmoteSetDelta::Renamed {
                emote_set_id: "s1".into(),
                id: "e1".into(),
                old_name: None,
                new_name: "catJAM".into(),
                actor: None,
            },
        );
        assert_eq!(
            notice.as_deref(),
            Some("[7TV] Renamed emote catJam → catJAM")
        );

        let notice = apply_seventv_delta(
            &mut reg,
            "chan",
            "https://7tv.io/v3/users/twitch/1",
            bks_emotes::EmoteSetDelta::Removed {
                emote_set_id: "s1".into(),
                id: "e1".into(),
                name: None,
                actor: Some("Bob".into()),
            },
        );
        assert_eq!(notice.as_deref(), Some("[7TV] Bob removed emote catJAM"));

        // Removing an absent id emits no notice.
        let missing = apply_seventv_delta(
            &mut reg,
            "chan",
            "https://7tv.io/v3/users/twitch/1",
            bks_emotes::EmoteSetDelta::Removed {
                emote_set_id: "s1".into(),
                id: "missing".into(),
                name: Some("Ghost".into()),
                actor: Some("Bob".into()),
            },
        );
        assert!(missing.is_none());
    }
}
