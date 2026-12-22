//! Persisted tab list: each tab's name + its Twitch/Kick channels.
//!
//! Saved to `<config>/backseater/tabs.json` and restored on launch. A tab may
//! have either channel blank (it then connects only the filled platform).

use std::sync::atomic::{AtomicBool, Ordering};

use bks_platform::EventKind;
use serde::{Deserialize, Serialize};

const STORE_NAME: &str = "tabs";
/// Set when `tabs::load` fails due to an I/O error so subsequent `tabs::save`
/// calls do not silently clobber the user's unreadable `tabs.json` with an empty tab.
static LOAD_IO_FAILED: AtomicBool = AtomicBool::new(false);
/// Separate store for the index of the last-active tab, so reopening the app
/// returns to the tab the user was on. Kept apart from the tab list so its
/// (frequent) updates don't rewrite the whole list, and so old installs without
/// it just default to the first tab.
const ACTIVE_STORE_NAME: &str = "active_tab";

/// Generates a one-bool-per-[`EventKind`] toggle struct — the shared shape of
/// the events panel's visibility filter and the alert-sound picks, so adding a
/// kind is one edit here, not parallel match arms per struct. Each is stored as
/// named bools so old `tabs.json` files (missing a field or the whole struct)
/// fill from `$default` via serde's container `default`, and serialization is
/// by kind name, not position, so reordering the [`EventKind`] enum can't
/// silently flip the wrong toggles. (A single const-generic struct would be
/// tidier still, but serde's derive doesn't support const generics.)
macro_rules! event_toggles {
    ($(#[$doc:meta])* $name:ident, default = $default:literal) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, Serialize, Deserialize)]
        #[serde(default)]
        pub struct $name {
            pub sub: bool,
            pub gift: bool,
            pub raid: bool,
            pub bits: bool,
            pub donation: bool,
            pub reward: bool,
            pub watch_streak: bool,
            pub announcement: bool,
            pub unlock: bool,
            pub modiversary: bool,
            pub ad_break: bool,
            pub other: bool,
        }

        impl Default for $name {
            fn default() -> Self {
                Self {
                    sub: $default,
                    gift: $default,
                    raid: $default,
                    bits: $default,
                    donation: $default,
                    reward: $default,
                    watch_streak: $default,
                    announcement: $default,
                    unlock: $default,
                    modiversary: $default,
                    ad_break: $default,
                    other: $default,
                }
            }
        }

        impl $name {
            /// Whether `kind`'s toggle is on.
            pub fn enabled(&self, kind: EventKind) -> bool {
                match kind {
                    EventKind::Sub => self.sub,
                    EventKind::Gift => self.gift,
                    EventKind::Raid => self.raid,
                    EventKind::Bits => self.bits,
                    EventKind::Donation => self.donation,
                    EventKind::Reward => self.reward,
                    EventKind::WatchStreak => self.watch_streak,
                    EventKind::Announcement => self.announcement,
                    EventKind::Unlock => self.unlock,
                    EventKind::Modiversary => self.modiversary,
                    EventKind::AdBreak => self.ad_break,
                    EventKind::Other => self.other,
                }
            }

            /// Mutable access to the toggle for `kind`, for the settings UI.
            pub fn toggle_mut(&mut self, kind: EventKind) -> &mut bool {
                match kind {
                    EventKind::Sub => &mut self.sub,
                    EventKind::Gift => &mut self.gift,
                    EventKind::Raid => &mut self.raid,
                    EventKind::Bits => &mut self.bits,
                    EventKind::Donation => &mut self.donation,
                    EventKind::Reward => &mut self.reward,
                    EventKind::WatchStreak => &mut self.watch_streak,
                    EventKind::Announcement => &mut self.announcement,
                    EventKind::Unlock => &mut self.unlock,
                    EventKind::Modiversary => &mut self.modiversary,
                    EventKind::AdBreak => &mut self.ad_break,
                    EventKind::Other => &mut self.other,
                }
            }
        }
    };
}

event_toggles!(
    /// Which event kinds the events panel shows (all on by default).
    EventFilter,
    default = true
);
event_toggles!(
    /// Which event kinds play the alert ping when they arrive live. All off by
    /// default — sounds are opt-in, like the mention ping — and independent of
    /// [`EventFilter`]: a kind can ping without showing in the panel and vice
    /// versa.
    EventSounds,
    default = false
);

/// What one cell of a tab's layout grid shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PanelKind {
    Chat,
    SplitChat,
    Events,
    Mentions,
}

impl PanelKind {
    /// The other auxiliary panel (used to co-locate a newly enabled panel with
    /// its sibling). Chat panes have no counterpart.
    fn sibling(self) -> Option<PanelKind> {
        match self {
            PanelKind::Chat | PanelKind::SplitChat => None,
            PanelKind::Events => Some(PanelKind::Mentions),
            PanelKind::Mentions => Some(PanelKind::Events),
        }
    }
}

/// Identifies one of the two chat panes inside a tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChatPane {
    Primary,
    Split,
}

impl ChatPane {
    /// Array index for per-pane state on `ChatView`.
    pub const fn index(self) -> usize {
        match self {
            Self::Primary => 0,
            Self::Split => 1,
        }
    }

    /// Corresponding layout panel kind.
    pub const fn panel_kind(self) -> PanelKind {
        match self {
            Self::Primary => PanelKind::Chat,
            Self::Split => PanelKind::SplitChat,
        }
    }

    /// User-visible panel header title.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Primary => "Chat",
            Self::Split => "Chat 2",
        }
    }
}

/// One panel in a layout column. `share` is its height fraction within the
/// column (normalized so a column's panels sum to 1).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LayoutPanel {
    pub kind: PanelKind,
    #[serde(default = "one")]
    pub share: f32,
}

/// One column of the layout grid. `share` is its width fraction (normalized so
/// all columns sum to 1).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LayoutColumn {
    pub panels: Vec<LayoutPanel>,
    #[serde(default = "one")]
    pub share: f32,
}

fn one() -> f32 {
    1.0
}

/// Where a panel header's arrow button moves it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveDir {
    Left,
    Right,
    Up,
    Down,
}

/// The smallest share a column/panel can be dragged or normalized to, so
/// nothing collapses to invisible.
pub const MIN_SHARE: f32 = 0.10;

/// A tab's panel arrangement: columns left-to-right, each stacking panels
/// top-to-bottom, sized by fractional shares (resizable by dragging the
/// dividers between them). Chat is just another panel, so any arrangement of
/// chat/events/mentions is expressible; every kind appears at most once and
/// chat always exists ([`sanitize`](Self::sanitize) enforces both).
#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
pub struct Layout {
    pub columns: Vec<LayoutColumn>,
}

impl Layout {
    /// The minimal layout: one column holding just the chat.
    pub fn single_chat() -> Self {
        Self {
            columns: vec![LayoutColumn {
                panels: vec![LayoutPanel {
                    kind: PanelKind::Chat,
                    share: 1.0,
                }],
                share: 1.0,
            }],
        }
    }

    /// Whether the layout shows `kind`.
    pub fn contains(&self, kind: PanelKind) -> bool {
        self.position(kind).is_some()
    }

    /// The `(column, row)` of `kind`, if present.
    pub fn position(&self, kind: PanelKind) -> Option<(usize, usize)> {
        self.columns.iter().enumerate().find_map(|(ci, col)| {
            col.panels
                .iter()
                .position(|p| p.kind == kind)
                .map(|ri| (ci, ri))
        })
    }

    /// Shows/hides an auxiliary panel. A newly enabled one joins its sibling
    /// panel's column (stacking, like the old side column) or opens a new
    /// rightmost column at a quarter of the width. Chat can't be hidden.
    pub fn set_enabled(&mut self, kind: PanelKind, on: bool) {
        if kind == PanelKind::Chat {
            return;
        }
        match (on, self.position(kind)) {
            (true, None) if kind == PanelKind::SplitChat => {
                let ci = self
                    .position(PanelKind::Chat)
                    .map(|(ci, _)| ci)
                    .unwrap_or_else(|| self.columns.len().saturating_sub(1));
                let share = self.columns[ci].share / 2.0;
                self.columns[ci].share -= share;
                self.columns.insert(
                    ci + 1,
                    LayoutColumn {
                        panels: vec![LayoutPanel { kind, share: 1.0 }],
                        share,
                    },
                );
            }
            (true, None) => {
                if let Some((ci, _)) = kind.sibling().and_then(|s| self.position(s)) {
                    let n = self.columns[ci].panels.len() as f32;
                    self.columns[ci].panels.push(LayoutPanel {
                        kind,
                        share: 1.0 / (n + 1.0),
                    });
                } else {
                    for col in &mut self.columns {
                        col.share *= 0.75;
                    }
                    self.columns.push(LayoutColumn {
                        panels: vec![LayoutPanel { kind, share: 1.0 }],
                        share: 0.25,
                    });
                }
            }
            (false, Some((ci, ri))) => {
                self.columns[ci].panels.remove(ri);
            }
            _ => {}
        }
        self.sanitize();
    }

    /// Moves `kind` one step. Left/Right join the adjacent column (keeping
    /// roughly the same row), or split off a new edge column when there is no
    /// neighbor — so pressing ◀ twice from a shared column first stacks into
    /// the next column, then breaks out into its own. Up/Down swap within the
    /// column. Impossible moves (alone at an edge) are no-ops.
    pub fn move_panel(&mut self, kind: PanelKind, dir: MoveDir) {
        let Some((ci, ri)) = self.position(kind) else {
            return;
        };
        match dir {
            MoveDir::Up if ri > 0 => self.columns[ci].panels.swap(ri, ri - 1),
            MoveDir::Down if ri + 1 < self.columns[ci].panels.len() => {
                self.columns[ci].panels.swap(ri, ri + 1)
            }
            MoveDir::Left | MoveDir::Right => {
                let last = self.columns.len() - 1;
                let dest = match dir {
                    MoveDir::Left if ci > 0 => Some(ci - 1),
                    MoveDir::Right if ci < last => Some(ci + 1),
                    _ => None,
                };
                let at_edge = dest.is_none();
                if at_edge && self.columns[ci].panels.len() <= 1 {
                    return; // Alone at the edge: nowhere to go.
                }
                let panel = self.columns[ci].panels.remove(ri);
                match dest {
                    Some(di) => {
                        let col = &mut self.columns[di];
                        let at = ri.min(col.panels.len());
                        let share = 1.0 / (col.panels.len() as f32 + 1.0);
                        col.panels.insert(
                            at,
                            LayoutPanel {
                                kind: panel.kind,
                                share,
                            },
                        );
                    }
                    None => {
                        // Split off a new column at the edge, taking half the
                        // source column's width.
                        let share = self.columns[ci].share / 2.0;
                        self.columns[ci].share -= share;
                        let col = LayoutColumn {
                            panels: vec![LayoutPanel {
                                kind: panel.kind,
                                share: 1.0,
                            }],
                            share,
                        };
                        match dir {
                            MoveDir::Left => self.columns.insert(0, col),
                            _ => self.columns.push(col),
                        }
                    }
                }
            }
            _ => {}
        }
        self.sanitize();
    }

    /// Repairs invariants (exactly one of each present kind, chat present, no
    /// empty columns) and renormalizes all shares to sum to 1 per level.
    pub fn sanitize(&mut self) {
        let mut seen = std::collections::HashSet::new();
        for col in &mut self.columns {
            col.panels.retain(|p| seen.insert(p.kind));
        }
        self.columns.retain(|c| !c.panels.is_empty());
        if self.columns.is_empty() {
            *self = Self::single_chat();
            return;
        }
        if !seen.contains(&PanelKind::Chat) {
            for col in &mut self.columns {
                col.share *= 0.5;
            }
            self.columns.insert(
                0,
                LayoutColumn {
                    panels: vec![LayoutPanel {
                        kind: PanelKind::Chat,
                        share: 1.0,
                    }],
                    share: 0.5,
                },
            );
        }
        let total: f32 = self.columns.iter().map(|c| c.share.max(MIN_SHARE)).sum();
        for col in &mut self.columns {
            col.share = col.share.max(MIN_SHARE) / total;
            let sum: f32 = col.panels.iter().map(|p| p.share.max(MIN_SHARE)).sum();
            for p in &mut col.panels {
                p.share = p.share.max(MIN_SHARE) / sum;
            }
        }
    }
}

/// serde default for settings that ship enabled (a `bool` field's plain
/// `#[serde(default)]` would silently turn them off for existing configs).
fn default_true() -> bool {
    true
}

/// Default bot usernames hidden by the overlay when [`OverlayConfig::hide_bots`] is enabled.
pub fn default_overlay_bot_names() -> Vec<String> {
    [
        "nightbot",
        "streamelements",
        "streamlabs",
        "moobot",
        "fossabot",
        "wizebot",
        "botrix",
        "kickbot",
        "sery_bot",
        "soundalerts",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// Per-platform visibility toggles for a tab's OBS overlay (all on by default).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayPlatforms {
    #[serde(default = "default_true")]
    pub twitch: bool,
    #[serde(default = "default_true")]
    pub kick: bool,
    #[serde(default = "default_true")]
    pub youtube: bool,
    #[serde(default = "default_true")]
    pub tiktok: bool,
}

impl Default for OverlayPlatforms {
    fn default() -> Self {
        Self {
            twitch: true,
            kick: true,
            youtube: true,
            tiktok: true,
        }
    }
}

impl OverlayPlatforms {
    pub fn enabled(&self, platform: bks_core::Platform) -> bool {
        match platform {
            bks_core::Platform::Twitch => self.twitch,
            bks_core::Platform::Kick => self.kick,
            bks_core::Platform::YouTube => self.youtube,
            bks_core::Platform::TikTok => self.tiktok,
        }
    }

    pub fn toggle_mut(&mut self, platform: bks_core::Platform) -> &mut bool {
        match platform {
            bks_core::Platform::Twitch => &mut self.twitch,
            bks_core::Platform::Kick => &mut self.kick,
            bks_core::Platform::YouTube => &mut self.youtube,
            bks_core::Platform::TikTok => &mut self.tiktok,
        }
    }
}

/// Per-tab OBS chat overlay configuration, persisted in `tabs.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayConfig {
    pub enabled: bool,
    /// Stable per-overlay URL slug (`bks_auth::random_token(12)`), generated lazily.
    pub slug: String,
    pub platforms: OverlayPlatforms,
    pub hide_bots: bool,
    pub bot_names: Vec<String>,
    pub hide_commands: bool,
    pub hide_events: bool,
    pub max_messages: u32,
    pub fade_after_secs: Option<u32>,
    pub newest_on_top: bool,
    pub font_family: String,
    pub font_size: f32,
    pub emote_scale: f32,
    pub message_gap: f32,
    pub text_color: u32,
    pub name_outline: bool,
    pub bg_color: u32,
    pub bg_opacity: f32,
    pub show_badges: bool,
    pub show_platform_icon: bool,
    pub custom_css: String,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            slug: String::new(),
            platforms: OverlayPlatforms::default(),
            hide_bots: true,
            bot_names: default_overlay_bot_names(),
            hide_commands: true,
            hide_events: false,
            max_messages: 20,
            fade_after_secs: Some(30),
            newest_on_top: false,
            font_family: String::new(),
            font_size: 18.0,
            emote_scale: 1.5,
            message_gap: 4.0,
            text_color: 0xffffff,
            name_outline: true,
            bg_color: 0x000000,
            bg_opacity: 0.0,
            show_badges: true,
            show_platform_icon: true,
            custom_css: String::new(),
        }
    }
}

impl OverlayConfig {
    /// Returns a copy with numeric bounds clamped to valid ranges.
    pub fn sanitized(&self) -> Self {
        let mut out = self.clone();
        out.max_messages = out.max_messages.clamp(1, 200);
        out.fade_after_secs = out.fade_after_secs.map(|s| s.clamp(5, 3600));
        out.font_size = out.font_size.clamp(10.0, 64.0);
        out.emote_scale = out.emote_scale.clamp(1.0, 3.0);
        out.message_gap = out.message_gap.clamp(0.0, 32.0);
        out.bg_opacity = out.bg_opacity.clamp(0.0, 1.0);
        out.text_color &= 0x00ff_ffff;
        out.bg_color &= 0x00ff_ffff;
        out
    }
}

/// One tab's persisted configuration.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TabConfig {
    pub name: String,
    #[serde(default)]
    pub twitch_channel: String,
    #[serde(default)]
    pub kick_channel: String,
    /// The YouTube source: an `@handle`, channel/watch/live URL, or bare video id.
    #[serde(default)]
    pub youtube_channel: String,
    #[serde(default)]
    pub tiktok_channel: String,
    /// Which event kinds appear in the events panel (all enabled by default).
    #[serde(default)]
    pub event_kinds: EventFilter,
    /// Which event kinds play the alert ping on arrival (all off by default).
    #[serde(default)]
    pub event_sounds: EventSounds,
    /// When the events panel is shown, hide event rows from the main chat log so
    /// events appear *only* in the panel. Off by default (events show in both).
    #[serde(default)]
    pub events_only: bool,
    /// Hide a sub/resub's attached chat message in the events panel (the sub
    /// info still shows; the chat log keeps the full event). Off by default.
    #[serde(default)]
    pub hide_sub_messages: bool,
    /// Collapse a mass gift's per-recipient rows in the events panel under its
    /// "gifted N subs" announcement (expandable to the recipient list). On by
    /// default; the chat log always shows the individual rows.
    #[serde(default = "default_true")]
    pub collapse_gift_subs: bool,
    /// The mentions panel shows every tab's mentions (each under a "#channel"
    /// tag that jumps to its tab) instead of just this tab's. Off by default.
    #[serde(default)]
    pub mentions_all_tabs: bool,
    /// This tab's own extra mention terms, added to (union with) the global
    /// `custom_mentions` for highlighting in this tab only. Empty by default.
    #[serde(default)]
    pub custom_mentions: Vec<String>,
    /// This tab's own extra ignore terms, added to (union with) the global
    /// `ignored_terms` — messages matching them are hidden in this tab only
    /// (they stay in the shared buffer so other tabs on the channel still see
    /// them). Empty by default.
    #[serde(default)]
    pub ignored_terms: Vec<String>,
    /// This tab's own extra suppress terms, added to (union with) the global
    /// `suppressed_terms` — messages matching them are dimmed (but still shown)
    /// in this tab only. Empty by default.
    #[serde(default)]
    pub suppressed_terms: Vec<String>,
    /// Opaque key referencing this tab's encrypted Streamlabs / StreamElements
    /// donation tokens in the OS keyring (`bks_auth::store`). Never holds secrets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub donation_key: Option<String>,
    /// Whether to display test/simulated donations triggered from Streamlabs or
    /// StreamElements dashboards. On by default so streamers can verify setup.
    #[serde(default = "default_true")]
    pub show_test_donations: bool,
    /// The panel arrangement (chat/events/mentions grid). A config without one
    /// (or with a broken one) is repaired to defaults on load by
    /// [`Layout::sanitize`] — no migration of old formats.
    #[serde(default)]
    pub layout: Layout,
    /// Per-pane message filter for the primary chat pane.
    #[serde(default)]
    pub chat_filter: bks_core::ChatFilter,
    /// Per-pane message filter for the split chat pane ("Chat 2").
    #[serde(default)]
    pub split_chat_filter: bks_core::ChatFilter,
    /// Per-tab local OBS chat overlay settings (independent from the tab's chat filters).
    #[serde(default)]
    pub overlay: OverlayConfig,
}

impl TabConfig {
    /// A fresh, unconfigured tab. The name is left blank so it falls back to the
    /// channel-derived [`default_name`](Self::default_name).
    pub fn empty() -> Self {
        Self {
            name: String::new(),
            twitch_channel: String::new(),
            kick_channel: String::new(),
            youtube_channel: String::new(),
            tiktok_channel: String::new(),
            event_kinds: EventFilter::default(),
            event_sounds: EventSounds::default(),
            events_only: false,
            hide_sub_messages: false,
            collapse_gift_subs: true,
            mentions_all_tabs: false,
            custom_mentions: Vec::new(),
            ignored_terms: Vec::new(),
            suppressed_terms: Vec::new(),
            donation_key: None,
            show_test_donations: true,
            layout: Layout::single_chat(),
            chat_filter: bks_core::ChatFilter::default(),
            split_chat_filter: bks_core::ChatFilter::default(),
            overlay: OverlayConfig::default(),
        }
    }

    /// Returns the filter configured for `pane`.
    pub fn chat_filter(&self, pane: ChatPane) -> bks_core::ChatFilter {
        match pane {
            ChatPane::Primary => self.chat_filter,
            ChatPane::Split => self.split_chat_filter,
        }
    }

    /// Mutable access to the filter configured for `pane`.
    pub fn chat_filter_mut(&mut self, pane: ChatPane) -> &mut bks_core::ChatFilter {
        match pane {
            ChatPane::Primary => &mut self.chat_filter,
            ChatPane::Split => &mut self.split_chat_filter,
        }
    }

    /// Returns the configured channel string for `platform`.
    pub fn channel(&self, platform: bks_core::Platform) -> &str {
        match platform {
            bks_core::Platform::Twitch => &self.twitch_channel,
            bks_core::Platform::Kick => &self.kick_channel,
            bks_core::Platform::YouTube => &self.youtube_channel,
            bks_core::Platform::TikTok => &self.tiktok_channel,
        }
    }

    /// Whether this tab has at least one channel to connect to.
    pub fn has_channel(&self) -> bool {
        [
            bks_core::Platform::Twitch,
            bks_core::Platform::Kick,
            bks_core::Platform::YouTube,
            bks_core::Platform::TikTok,
        ]
        .into_iter()
        .any(|p| !self.channel(p).trim().is_empty())
    }

    /// A tab with no platform we can send to (e.g. TikTok-only).
    pub fn read_only(&self) -> bool {
        let mut any = false;
        for p in [
            bks_core::Platform::Twitch,
            bks_core::Platform::Kick,
            bks_core::Platform::YouTube,
            bks_core::Platform::TikTok,
        ] {
            if !self.channel(p).trim().is_empty() {
                any = true;
                if !p.capabilities().read_only {
                    return false;
                }
            }
        }
        any
    }

    /// The label to show on the tab: the user's name if set, else the
    /// channel-derived [`default_name`](Self::default_name).
    pub fn display_name(&self) -> String {
        if self.name.trim().is_empty() {
            self.default_name()
        } else {
            self.name.clone()
        }
    }

    /// Name to use when the user hasn't set one: the Twitch channel, else the
    /// Kick channel, else the YouTube source (shortened to its handle, channel
    /// or video id), else the TikTok username, else a generic placeholder.
    pub fn default_name(&self) -> String {
        let twitch = self.twitch_channel.trim();
        let kick = self.kick_channel.trim();
        let youtube = self.youtube_channel.trim();
        let tiktok = self.tiktok_channel.trim();
        if !twitch.is_empty() {
            twitch.to_string()
        } else if !kick.is_empty() {
            kick.to_string()
        } else if !youtube.is_empty() {
            youtube_label(youtube)
        } else if !tiktok.is_empty() {
            bks_core::normalize_tiktok_channel(tiktok).unwrap_or_else(|| tiktok.to_string())
        } else {
            "New Tab".to_string()
        }
    }
}

/// A readable tab label for a YouTube source as typed: the handle from an
/// `@handle` or channel URL, the name from a `/channel/`, `/c/` or `/user/`
/// URL, the video id from a video link, else the text unchanged.
fn youtube_label(source: &str) -> String {
    let source = source.trim();
    let without_scheme = source.split_once("://").map_or(source, |(_, rest)| rest);
    let Some((host, rest)) = without_scheme.split_once('/') else {
        return source.trim_start_matches('@').to_string();
    };
    let host = host.to_ascii_lowercase();
    if !(host.ends_with("youtube.com") || host.ends_with("youtu.be")) {
        return source.to_string();
    }
    let rest = rest.split('#').next().unwrap_or_default();
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let mut segments = path.split('/').filter(|s| !s.is_empty());
    let first = segments.next().unwrap_or_default();
    let label = if host.ends_with("youtu.be") {
        first
    } else if let Some(handle) = first.strip_prefix('@') {
        handle
    } else if matches!(
        first,
        "channel" | "c" | "user" | "live" | "shorts" | "embed"
    ) {
        segments.next().unwrap_or_default()
    } else if first == "watch" {
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix("v="))
            .unwrap_or_default()
    } else {
        ""
    };
    if label.is_empty() {
        source.to_string()
    } else {
        label.to_string()
    }
}

/// Loads the saved tabs; returns a single empty tab if none are saved (or the
/// file doesn't parse — rapid development, no format migration). A missing or
/// broken layout is repaired to the plain single-chat default.
pub fn load() -> Vec<TabConfig> {
    match crate::storage::load::<Vec<TabConfig>>(STORE_NAME) {
        Ok(Some(mut tabs)) if !tabs.is_empty() => {
            LOAD_IO_FAILED.store(false, Ordering::Relaxed);
            for tab in &mut tabs {
                tab.layout.sanitize();
            }
            tabs
        }
        Ok(_) => {
            LOAD_IO_FAILED.store(false, Ordering::Relaxed);
            vec![TabConfig::empty()]
        }
        Err(crate::storage::LoadError::Parse(err)) => {
            LOAD_IO_FAILED.store(false, Ordering::Relaxed);
            tracing::warn!(
                "failed to parse tabs ({err:#}); backing up corrupt file and resetting to default"
            );
            crate::storage::backup_corrupt(STORE_NAME);
            vec![TabConfig::empty()]
        }
        Err(crate::storage::LoadError::Io(err)) => {
            LOAD_IO_FAILED.store(true, Ordering::Relaxed);
            tracing::error!(
                "failed to read tabs ({err:#}); leaving existing file untouched and using an in-memory default tab"
            );
            vec![TabConfig::empty()]
        }
    }
}

/// Persists the tab list asynchronously via the coalesced background writer,
/// logging on serialization failure (not fatal to the UI).
pub fn save(tabs: &[TabConfig]) {
    if LOAD_IO_FAILED.load(Ordering::Relaxed) {
        tracing::warn!(
            "skipping tabs save because initial load failed with an I/O error; preserving existing file"
        );
        return;
    }
    if let Err(err) = crate::storage::save_async(STORE_NAME, &tabs) {
        tracing::warn!("failed to save tabs: {err:#}");
    }
}

/// Loads the saved active-tab index, clamped to a valid position for the given
/// tab count (so a stale index from a since-removed tab falls back in range).
/// Returns 0 when nothing is saved or no tabs exist.
pub fn load_active(tab_count: usize) -> usize {
    if tab_count == 0 {
        return 0;
    }
    match crate::storage::load::<usize>(ACTIVE_STORE_NAME) {
        Ok(Some(ix)) => ix.min(tab_count - 1),
        _ => 0,
    }
}

/// Persists the active-tab index asynchronously via the coalesced background
/// writer, logging on serialization failure (not fatal to the UI).
pub fn save_active(ix: usize) {
    if let Err(err) = crate::storage::save_async(ACTIVE_STORE_NAME, &ix) {
        tracing::warn!("failed to save active tab: {err:#}");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn tiktok_tabs_persist_and_old_configs_still_load() {
        let legacy: super::TabConfig =
            serde_json::from_str(r#"{"name":"old","twitch_channel":"fixture"}"#).unwrap();
        assert!(legacy.tiktok_channel.is_empty());
        assert!(!legacy.read_only());
        let mut config = super::TabConfig::empty();
        config.tiktok_channel = "https://www.tiktok.com/@Creator/live".into();
        assert!(config.has_channel());
        assert!(config.read_only());
        assert_eq!(config.display_name(), "creator");
        let saved = serde_json::to_string(&config).unwrap();
        let restored: super::TabConfig = serde_json::from_str(&saved).unwrap();
        assert_eq!(restored.tiktok_channel, config.tiktok_channel);
        config.kick_channel = "another".into();
        assert!(!config.read_only());
        config.kick_channel.clear();
        config.youtube_channel = "@creator".into();
        assert!(!config.read_only());
    }

    #[test]
    fn donation_fields_default_cleanly_for_legacy_configs() {
        let legacy: super::TabConfig =
            serde_json::from_str(r#"{"name":"old","twitch_channel":"streamer"}"#).unwrap();
        assert_eq!(legacy.donation_key, None);
        assert!(legacy.show_test_donations);
        assert!(legacy.event_kinds.enabled(EventKind::Donation));
        assert!(!legacy.event_sounds.enabled(EventKind::Donation));
        assert!(legacy.event_kinds.enabled(EventKind::AdBreak));
        assert!(!legacy.event_sounds.enabled(EventKind::AdBreak));
        let mut toggled = legacy.event_kinds;
        *toggled.toggle_mut(EventKind::AdBreak) = false;
        assert!(!toggled.enabled(EventKind::AdBreak));
        let serialized = serde_json::to_string(&legacy).unwrap();
        assert!(
            !serialized.contains("donation_key"),
            "unset donation_key should be omitted from tabs.json"
        );
    }

    use super::*;

    #[test]
    fn youtube_tab_labels_use_the_handle_channel_or_video() {
        let cases = [
            ("@Posty", "Posty"),
            ("posty", "posty"),
            ("https://www.youtube.com/@Posty/live", "Posty"),
            ("youtube.com/@Posty", "Posty"),
            ("https://m.youtube.com/@Posty/streams?x=1", "Posty"),
            ("https://www.youtube.com/channel/UCabc123", "UCabc123"),
            ("https://www.youtube.com/c/SomeName", "SomeName"),
            (
                "https://www.youtube.com/watch?v=AbCdEfGhI01&t=2",
                "AbCdEfGhI01",
            ),
            ("https://youtu.be/AbCdEfGhI01?t=2", "AbCdEfGhI01"),
            ("https://www.youtube.com/live/AbCdEfGhI01", "AbCdEfGhI01"),
            ("https://www.youtube.com/", "https://www.youtube.com/"),
        ];
        for (source, label) in cases {
            assert_eq!(youtube_label(source), label, "{source}");
        }
        let mut config = TabConfig::empty();
        config.youtube_channel = "https://www.youtube.com/@Posty/live".into();
        assert_eq!(config.display_name(), "Posty");
    }

    fn kinds(layout: &Layout) -> Vec<Vec<PanelKind>> {
        layout
            .columns
            .iter()
            .map(|c| c.panels.iter().map(|p| p.kind).collect())
            .collect()
    }

    /// `[Chat][Events]` (chat plus a side events column).
    fn chat_events() -> Layout {
        let mut l = Layout::single_chat();
        l.set_enabled(PanelKind::Events, true);
        l
    }

    /// `[Chat][Events, Mentions]` (both aux panels stacked in the side column).
    fn chat_events_mentions() -> Layout {
        let mut l = chat_events();
        l.set_enabled(PanelKind::Mentions, true);
        l
    }

    #[test]
    fn broken_layout_sanitizes_to_single_chat() {
        let mut l = Layout::default(); // an empty/unparsed layout
        l.sanitize();
        assert_eq!(kinds(&l), vec![vec![PanelKind::Chat]]);
    }

    #[test]
    fn enable_joins_sibling_column_and_disable_drops_empty_column() {
        let mut l = Layout::single_chat();
        l.set_enabled(PanelKind::Events, true);
        assert_eq!(
            kinds(&l),
            vec![vec![PanelKind::Chat], vec![PanelKind::Events]]
        );
        l.set_enabled(PanelKind::Mentions, true);
        assert_eq!(
            kinds(&l),
            vec![
                vec![PanelKind::Chat],
                vec![PanelKind::Events, PanelKind::Mentions]
            ]
        );
        l.set_enabled(PanelKind::Events, false);
        l.set_enabled(PanelKind::Mentions, false);
        assert_eq!(kinds(&l), vec![vec![PanelKind::Chat]]);
        // Chat can't be hidden.
        l.set_enabled(PanelKind::Chat, false);
        assert!(l.contains(PanelKind::Chat));
    }

    #[test]
    fn move_left_joins_then_splits_off_edge_column() {
        let mut l = chat_events();
        // [Chat][Events]: ◀ joins chat's column (stacks above it)…
        l.move_panel(PanelKind::Events, MoveDir::Left);
        assert_eq!(kinds(&l), vec![vec![PanelKind::Events, PanelKind::Chat]]);
        // …and ◀ again breaks out into its own leftmost column.
        l.move_panel(PanelKind::Events, MoveDir::Left);
        assert_eq!(
            kinds(&l),
            vec![vec![PanelKind::Events], vec![PanelKind::Chat]]
        );
        // Alone at the left edge: no-op.
        l.move_panel(PanelKind::Events, MoveDir::Left);
        assert_eq!(
            kinds(&l),
            vec![vec![PanelKind::Events], vec![PanelKind::Chat]]
        );
    }

    #[test]
    fn move_up_down_swap_within_column() {
        let mut l = chat_events_mentions();
        l.move_panel(PanelKind::Mentions, MoveDir::Up);
        assert_eq!(kinds(&l)[1], vec![PanelKind::Mentions, PanelKind::Events]);
        l.move_panel(PanelKind::Mentions, MoveDir::Down);
        assert_eq!(kinds(&l)[1], vec![PanelKind::Events, PanelKind::Mentions]);
        // At the top already: no-op.
        l.move_panel(PanelKind::Events, MoveDir::Up);
        assert_eq!(kinds(&l)[1], vec![PanelKind::Events, PanelKind::Mentions]);
    }

    #[test]
    fn sanitize_restores_chat_and_normalizes_shares() {
        let mut l = Layout {
            columns: vec![LayoutColumn {
                panels: vec![
                    LayoutPanel {
                        kind: PanelKind::Events,
                        share: 3.0,
                    },
                    LayoutPanel {
                        kind: PanelKind::Events, // duplicate: dropped
                        share: 1.0,
                    },
                ],
                share: 2.0,
            }],
        };
        l.sanitize();
        assert!(l.contains(PanelKind::Chat));
        let col_sum: f32 = l.columns.iter().map(|c| c.share).sum();
        assert!((col_sum - 1.0).abs() < 1e-5);
        for col in &l.columns {
            let sum: f32 = col.panels.iter().map(|p| p.share).sum();
            assert!((sum - 1.0).abs() < 1e-5);
            assert_eq!(
                col.panels
                    .iter()
                    .filter(|p| p.kind == PanelKind::Events)
                    .count()
                    .max(1),
                1
            );
        }
    }

    #[test]
    fn split_chat_inserts_beside_chat_moves_and_disables_cleanly() {
        let mut l = Layout::single_chat();
        l.set_enabled(PanelKind::SplitChat, true);
        assert_eq!(
            kinds(&l),
            vec![vec![PanelKind::Chat], vec![PanelKind::SplitChat]]
        );
        assert!((l.columns[0].share - 0.5).abs() < 1e-5);
        assert!((l.columns[1].share - 0.5).abs() < 1e-5);

        // Moving SplitChat left stacks it into Chat's column; disabling drops it.
        l.move_panel(PanelKind::SplitChat, MoveDir::Left);
        assert_eq!(kinds(&l), vec![vec![PanelKind::SplitChat, PanelKind::Chat]]);
        l.set_enabled(PanelKind::SplitChat, false);
        assert_eq!(kinds(&l), vec![vec![PanelKind::Chat]]);

        // With an Events panel already present, SplitChat still opens beside Chat.
        let mut l = chat_events();
        l.set_enabled(PanelKind::SplitChat, true);
        assert_eq!(
            kinds(&l),
            vec![
                vec![PanelKind::Chat],
                vec![PanelKind::SplitChat],
                vec![PanelKind::Events],
            ]
        );
        let sum: f32 = l.columns.iter().map(|c| c.share).sum();
        assert!((sum - 1.0).abs() < 1e-5);
    }

    #[test]
    fn tab_config_roundtrips_split_chat_and_filters_with_legacy_defaults() {
        let legacy: TabConfig =
            serde_json::from_str(r#"{"name":"old","twitch_channel":"ch"}"#).unwrap();
        assert_eq!(legacy.chat_filter, bks_core::ChatFilter::default());
        assert_eq!(legacy.split_chat_filter, bks_core::ChatFilter::default());
        assert!(!legacy.chat_filter.only_mentions);
        assert!(!legacy.split_chat_filter.only_mentions);
        assert!(!legacy.chat_filter.hide_bots);
        assert!(!legacy.split_chat_filter.hide_bots);

        let mut cfg = TabConfig::empty();
        cfg.layout.set_enabled(PanelKind::SplitChat, true);
        cfg.chat_filter.hide_emote_only = true;
        cfg.split_chat_filter.only_moderators = true;
        cfg.split_chat_filter.only_vips = true;
        cfg.split_chat_filter.only_mentions = true;
        cfg.split_chat_filter.hide_bots = true;
        let saved = serde_json::to_string(&cfg).unwrap();
        let mut restored: TabConfig = serde_json::from_str(&saved).unwrap();
        restored.layout.sanitize();
        assert!(restored.layout.contains(PanelKind::SplitChat));
        assert_eq!(restored.chat_filter(ChatPane::Primary), cfg.chat_filter);
        assert_eq!(restored.chat_filter(ChatPane::Split), cfg.split_chat_filter);
    }

    #[test]
    fn overlay_config_legacy_defaults_and_empty_bot_names_roundtrip() {
        let legacy: TabConfig =
            serde_json::from_str(r#"{"name":"old","twitch_channel":"ch"}"#).unwrap();
        assert!(!legacy.overlay.enabled);
        assert_eq!(legacy.overlay.platforms, OverlayPlatforms::default());
        assert!(legacy.overlay.hide_bots);
        assert!(legacy.overlay.hide_commands);
        assert!(!legacy.overlay.hide_events);
        assert_eq!(legacy.overlay.max_messages, 20);
        assert_eq!(legacy.overlay.fade_after_secs, Some(30));
        assert!(!legacy.overlay.newest_on_top);
        assert!(!legacy.overlay.bot_names.is_empty());

        let mut cfg = TabConfig::empty();
        cfg.overlay.enabled = true;
        cfg.overlay.slug = "abc123def456".into();
        cfg.overlay.platforms.youtube = false;
        cfg.overlay.platforms.tiktok = false;
        cfg.overlay.newest_on_top = true;
        cfg.overlay.bot_names.clear();
        cfg.overlay.fade_after_secs = None;
        let saved = serde_json::to_string(&cfg).unwrap();
        let restored: TabConfig = serde_json::from_str(&saved).unwrap();
        assert!(restored.overlay.enabled);
        assert_eq!(restored.overlay.slug, "abc123def456");
        assert!(restored.overlay.platforms.twitch);
        assert!(restored.overlay.platforms.kick);
        assert!(!restored.overlay.platforms.youtube);
        assert!(!restored.overlay.platforms.tiktok);
        assert!(restored.overlay.newest_on_top);
        assert!(restored.overlay.bot_names.is_empty());
        assert_eq!(restored.overlay.fade_after_secs, None);
    }
}
