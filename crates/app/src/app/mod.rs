//! `BackseaterApp` submodules: tab lifecycle, settings actions, theme/font
//! management, window chrome/tab strip, and OBS overlay server coordination.

pub(crate) mod chrome;
pub(crate) mod overlay_manager;
pub(crate) mod settings_actions;
pub(crate) mod tabs;
pub(crate) mod theme;

use gpui::{AnyWindowHandle, Entity, Subscription, WeakEntity};

use crate::chatview::ChatView;
use crate::overlay;
use crate::tabs::TabConfig;

/// A tab: its persisted config + the live feed view. `id` is a stable identity
/// for this app run (it survives a channel-swap rebuild of the view, but is not
/// persisted): mention rows carry it so clicking one can find its tab even
/// after reorders.
pub(crate) struct TabEntry {
    pub(crate) id: u64,
    pub(crate) config: TabConfig,
    pub(crate) view: Entity<ChatView>,
    /// New activity (a chat message or public event) landed while this tab
    /// wasn't the active one. Drives the bold-name unread cue on the chip;
    /// cleared when the tab is selected.
    pub(crate) unread: bool,
    /// When one of this tab's channels last went live (and which platform),
    /// driving the brief chip flash (gated on `Settings::flash_tab_on_live`).
    pub(crate) flash_start: Option<(std::time::Instant, bks_core::Platform)>,
    /// Keeps all tab-view event subscriptions alive for this tab's lifetime.
    pub(crate) _subs: Vec<Subscription>,
    /// Per-tab local OBS chat overlay sink when `config.overlay.enabled` is true.
    pub(crate) overlay_sink: Option<Entity<overlay::OverlaySink>>,
}

/// An open popped-out mirror window for one tab: carries its owning `tab_id`,
/// OS window handle (for retitling on tab rename and closing on shutdown), and
/// weak `ChatView` handle (for filter/theme/reconnect fan-out).
pub(crate) struct PopoutEntry {
    pub(crate) tab_id: u64,
    pub(crate) handle: AnyWindowHandle,
    pub(crate) view: WeakEntity<ChatView>,
}

/// Which surface a "show timestamps" toggle applies to (chat log / events panel /
/// mentions panel), used by [`crate::BackseaterApp::set_show_timestamps`].
#[derive(Clone, Copy)]
pub(crate) enum TimestampSurface {
    Chat,
    Events,
    Mentions,
}

/// Compiles mention terms into a matcher with the per-term mute flags applied
/// (`muted` holds normalized terms). Every matcher build goes through this so
/// no path can drop the mute list.
pub(crate) fn mention_matcher(
    terms: impl IntoIterator<Item = String>,
    muted: &[String],
) -> bks_core::MentionMatcher {
    bks_core::MentionMatcher::with_sound(terms.into_iter().map(|t| {
        let sound = !muted.contains(&bks_core::normalize_term(&t));
        (t, sound)
    }))
}

/// Allocates a [`TabEntry::id`]. A process-wide counter so every path that
/// creates a tab yields a unique id.
pub(crate) fn next_tab_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Whether editing a tab's channel from `old` to `new` keeps its log: unchanged,
/// newly added (`old` empty), or removed (`new` empty) all keep it — only
/// *replacing* one channel with a different one means a different log.
pub(crate) fn channel_kept(old: &str, new: &str) -> bool {
    old == new || old.is_empty() || new.is_empty()
}

const GO_LIVE_TOAST_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Default)]
struct GoLiveToastDedup {
    recent: std::collections::HashMap<(bks_core::Platform, String), std::time::Instant>,
}

impl GoLiveToastDedup {
    fn should_notify(
        &mut self,
        platform: bks_core::Platform,
        channel: &str,
        now: std::time::Instant,
    ) -> bool {
        self.recent
            .retain(|_, at| now.saturating_duration_since(*at) < GO_LIVE_TOAST_COOLDOWN);
        let key = (platform, channel.to_string());
        if self.recent.contains_key(&key) {
            return false;
        }
        self.recent.insert(key, now);
        true
    }
}

pub(crate) fn should_notify_go_live(platform: bks_core::Platform, channel: &str) -> bool {
    static DEDUP: std::sync::OnceLock<std::sync::Mutex<GoLiveToastDedup>> =
        std::sync::OnceLock::new();
    DEDUP
        .get_or_init(|| std::sync::Mutex::new(GoLiveToastDedup::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .should_notify(platform, channel, std::time::Instant::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_kept_only_rejects_replacements() {
        assert!(channel_kept("posty", "posty"));
        assert!(channel_kept("", "posty"));
        assert!(channel_kept("posty", ""));
        assert!(channel_kept("", ""));
        assert!(!channel_kept("posty", "qaixx"));
    }

    #[test]
    fn go_live_toast_dedup_suppresses_duplicates_within_cooldown() {
        use bks_core::Platform;
        let mut dedup = GoLiveToastDedup::default();
        let t0 = std::time::Instant::now();
        assert!(dedup.should_notify(Platform::Twitch, "shroud", t0));
        assert!(!dedup.should_notify(
            Platform::Twitch,
            "shroud",
            t0 + std::time::Duration::from_secs(5),
        ));
        assert!(dedup.should_notify(Platform::Kick, "shroud", t0));
        assert!(dedup.should_notify(Platform::Twitch, "other", t0));
        assert!(dedup.should_notify(Platform::Twitch, "shroud", t0 + GO_LIVE_TOAST_COOLDOWN));
    }
}
