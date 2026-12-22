//! App-wide UI preferences (currently just the chat font size).
//!
//! Persisted to `<config>/backseater/settings.json` and loaded on launch. Unlike
//! [`Session`](crate::session::Session) (login) these aren't security-sensitive;
//! they're plain UI state the settings dialog reads and writes.

use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

const STORE_NAME: &str = "settings";

/// Set when `Settings::load` fails due to an I/O error (e.g. permissions or a
/// locked file) so subsequent `Settings::save` calls do not silently clobber
/// the unreadable user file with defaults.
static LOAD_IO_FAILED: AtomicBool = AtomicBool::new(false);

/// Which color theme the app uses. Dark by default (the original look); Light is
/// a brighter palette; `Custom(name)` selects a user-defined
/// theme profile (see [`CustomTheme`]). Persisted so the choice survives restart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeChoice {
    #[default]
    Dark,
    Light,
    /// A saved custom theme, keyed by its `name` in [`Settings::custom_themes`].
    Custom(String),
}

impl ThemeChoice {
    /// Whether this choice reads as a *dark* base (for the kit chrome mode). A
    /// custom theme reports its own `base_dark`; the caller resolves that.
    pub fn is_dark(&self) -> bool {
        matches!(self, ThemeChoice::Dark)
    }

    /// The saved-theme name this choice refers to, if it's a custom theme.
    pub fn custom_name(&self) -> Option<&str> {
        match self {
            ThemeChoice::Custom(name) => Some(name),
            _ => None,
        }
    }
}

/// A user-defined theme profile: a name plus the curated set of colors the theme
/// editor exposes. Colors are packed `0xRRGGBB`. The remaining palette fields are
/// derived from these at apply time (`render::Palette::from_custom`), so a saved
/// theme is small and forward-compatible.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomTheme {
    pub name: String,
    /// Whether the theme is built on the dark or light base (drives derived chrome
    /// tones + the kit's dark/light chrome mode).
    #[serde(default = "default_true")]
    pub base_dark: bool,
    pub chat_bg: u32,
    pub default_name: u32,
    pub first_message: u32,
    /// Highlighted (channel-point "Highlight My Message") row background. Added
    /// after the other theme colors, so a theme saved before it exists deserializes
    /// to `None`; `main.rs::custom_colors` then seeds it from the base default.
    /// `Some(0x000000)` is a real user pick (pure black), kept distinct from unset.
    #[serde(default)]
    pub highlighted: Option<u32>,
    pub event: u32,
    pub streak: u32,
    pub live: u32,
    pub offline: u32,
    pub mention: u32,
    pub link: u32,
    pub error: u32,
}

/// What drives streamer mode (see [`crate::streamer_mode`]). `Auto` (default)
/// turns it on while a broadcast app (OBS etc.) is running; `On`/`Off` force it,
/// with `Off` also disabling the auto-enable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamerModeChoice {
    Off,
    On,
    #[default]
    Auto,
}

impl StreamerModeChoice {
    /// The choices in display order (aligned with [`Self::LABELS`]).
    pub const ALL: [Self; 3] = [Self::Off, Self::On, Self::Auto];
    /// The labels shown in the settings picker (aligned with [`Self::ALL`]).
    pub const LABELS: &'static [&'static str] = &["Off", "On", "Auto"];
}

/// Where the chat-mode bar (slow / followers-only / sub-only / ...) sits:
/// hidden entirely, at the top of the chat panel (below the "Chat" header,
/// above pinned messages), or just above the input box. `Top` by default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatModesPlacement {
    Off,
    #[default]
    Top,
    Bottom,
}

impl ChatModesPlacement {
    /// The choices in display order (aligned with [`Self::LABELS`]).
    pub const ALL: [Self; 3] = [Self::Off, Self::Top, Self::Bottom];
    /// The labels shown in the settings picker (aligned with [`Self::ALL`]).
    pub const LABELS: &'static [&'static str] = &["Off", "Top", "Bottom"];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SoundKind {
    Mention,
    Event,
    Whisper,
    AutoMod,
}

/// Configurable custom alert audio for one notification kind (`path: None` =
/// bundled `ping.wav`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SoundAlertConfig {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default = "default_sound_volume")]
    pub volume: f32,
}

impl Default for SoundAlertConfig {
    fn default() -> Self {
        Self {
            path: None,
            volume: default_sound_volume(),
        }
    }
}

fn default_sound_volume() -> f32 {
    1.0
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CustomSounds {
    #[serde(default)]
    pub mention: SoundAlertConfig,
    #[serde(default)]
    pub event: SoundAlertConfig,
    #[serde(default)]
    pub whisper: SoundAlertConfig,
    #[serde(default)]
    pub automod: SoundAlertConfig,
}

impl CustomSounds {
    pub fn get(&self, kind: SoundKind) -> &SoundAlertConfig {
        match kind {
            SoundKind::Mention => &self.mention,
            SoundKind::Event => &self.event,
            SoundKind::Whisper => &self.whisper,
            SoundKind::AutoMod => &self.automod,
        }
    }

    pub fn get_mut(&mut self, kind: SoundKind) -> &mut SoundAlertConfig {
        match kind {
            SoundKind::Mention => &mut self.mention,
            SoundKind::Event => &mut self.event,
            SoundKind::Whisper => &mut self.whisper,
            SoundKind::AutoMod => &mut self.automod,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastKind {
    Mention,
    GoLive,
    Whisper,
    AutoMod,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToastSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub mentions: bool,
    #[serde(default = "default_true")]
    pub go_live: bool,
    #[serde(default = "default_true")]
    pub whispers: bool,
    #[serde(default = "default_true")]
    pub automod: bool,
}

impl Default for ToastSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            mentions: true,
            go_live: true,
            whispers: true,
            automod: true,
        }
    }
}

impl ToastSettings {
    pub fn allows(&self, kind: ToastKind) -> bool {
        self.enabled
            && match kind {
                ToastKind::Mention => self.mentions,
                ToastKind::GoLive => self.go_live,
                ToastKind::Whisper => self.whispers,
                ToastKind::AutoMod => self.automod,
            }
    }
}

/// How link previews (YouTube videos + Twitch/Kick clips) are shown: not at all,
/// as a hover tooltip, or as an inline in-chat card under the message.
/// `Tooltip` by default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LinkPreviewMode {
    Off,
    #[default]
    Tooltip,
    Inline,
}

impl LinkPreviewMode {
    /// The choices in display order (aligned with [`Self::LABELS`]).
    pub const ALL: [Self; 3] = [Self::Off, Self::Tooltip, Self::Inline];
    /// The labels shown in the settings picker (aligned with [`Self::ALL`]).
    pub const LABELS: &'static [&'static str] = &["Off", "Tooltip on hover", "Inline in chat"];
}

/// How the per-message moderation buttons show: on every row the user can
/// moderate, only while the row is hovered, or not at all. `Hover` still
/// reserves the strip's width so message text doesn't shift as the pointer moves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModButtonMode {
    Off,
    #[default]
    Always,
    Hover,
}

impl ModButtonMode {
    /// The choices in display order (aligned with [`Self::LABELS`]).
    pub const ALL: [Self; 3] = [Self::Off, Self::Always, Self::Hover];
    /// The labels shown in the settings picker (aligned with [`Self::ALL`]).
    pub const LABELS: &'static [&'static str] = &["Off", "Always", "On hover"];
}

/// One moderation button in the chat rows' left-side strip. Clicking it runs
/// `command` with `{user}` replaced by the message author's login and
/// `{msg-id}` by the message id, targeted at the message's platform — any
/// slash command works, and plain text is sent to that platform's chat (e.g. a
/// bot command). The stock delete/ban/timeout are ordinary entries seeded on
/// first run ([`default_mod_buttons`]), so users reorder/edit/remove them too.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModButton {
    /// Shown as the button's tooltip.
    pub name: String,
    /// A bundled icon name (e.g. "gavel", "clock") or free text/emoji drawn as
    /// the button face (see `render::mod_icon_path`).
    pub icon: String,
    /// The command template, e.g. "/timeout {user} 1h spam".
    pub command: String,
    /// `None` = the button shows on every platform's rows.
    #[serde(default)]
    pub platform: Option<bks_core::Platform>,
}

/// The stock mod buttons, seeded into [`Settings::mod_buttons`] on first run
/// and restored by the settings panel's "Reset to defaults". No placeholders
/// needed: known commands get the row's target injected from the registry's
/// usage shape (`commands::implicit_target`) — "/delete" acts on the message
/// (which also ghosts it on local-echo rows, `commands::needs_msg_id`), the
/// others on its author.
pub fn default_mod_buttons() -> Vec<ModButton> {
    vec![
        ModButton {
            name: "Delete message".into(),
            icon: "trash".into(),
            command: "/delete".into(),
            platform: None,
        },
        ModButton {
            name: "Ban".into(),
            icon: "ban".into(),
            command: "/ban".into(),
            platform: None,
        },
        ModButton {
            name: "Timeout 10m".into(),
            icon: "clock".into(),
            command: "/timeout 600".into(),
            platform: None,
        },
    ]
}

/// The smallest / largest chat font size the UI offers, in pixels.
pub const MIN_FONT_SIZE: f32 = 12.0;
pub const MAX_FONT_SIZE: f32 = 28.0;
/// Default chat font size (matches the previous hard-coded value).
pub const DEFAULT_FONT_SIZE: f32 = 18.0;

/// Default opacity of a suppressed (term-matched) message: barely visible so the
/// eye skips it, still readable up close. User-adjustable in Highlights settings.
pub const DEFAULT_SUPPRESSED_OPACITY: f32 = 0.18;

/// Bounds the suppressed-opacity setting so it can never go fully invisible (0,
/// which would make suppress indistinguishable from ignore) or fully opaque (1,
/// which would make it do nothing).
pub const SUPPRESSED_OPACITY_RANGE: std::ops::RangeInclusive<f32> = 0.05..=0.9;

pub const DEFAULT_OVERLAY_PORT: u16 = 38280;

/// Global local overlay HTTP + WebSocket server preferences.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayServerSettings {
    /// Bind on all interfaces (`0.0.0.0`) instead of `127.0.0.1` for dual-PC LAN streaming.
    pub lan: bool,
    /// Local port (`1024..=65535`, default `38280`).
    pub port: u16,
}

impl Default for OverlayServerSettings {
    fn default() -> Self {
        Self {
            lan: false,
            port: DEFAULT_OVERLAY_PORT,
        }
    }
}

/// Persisted UI preferences.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default = "default_font_size")]
    pub font_size: f32,
    /// The UI font family (applies to chat and the rest of the app). `None` =
    /// the system default.
    #[serde(default)]
    pub font_family: Option<String>,
    /// Extra whole-word terms that highlight a message as a mention (in addition
    /// to your logged-in account names), e.g. "mods". Case-insensitive.
    #[serde(default)]
    pub custom_mentions: Vec<String>,
    /// Words/phrases whose messages are hidden from chat. A plain entry matches
    /// as a case-insensitive substring; a `re:`-prefixed entry is a regex.
    #[serde(default)]
    pub ignored_terms: Vec<String>,
    /// Words/phrases whose messages stay in chat but render at very low opacity
    /// (dimmed but readable) so the eye skips them. Same grammar as
    /// `ignored_terms`; the middle tier between show and ignore.
    #[serde(default)]
    pub suppressed_terms: Vec<String>,
    /// Opacity a suppressed message renders at (see `suppressed_terms`). Lower =
    /// fainter/easier to skip. Clamped to [`SUPPRESSED_OPACITY_RANGE`] on apply.
    #[serde(default = "default_suppressed_opacity")]
    pub suppressed_opacity: f32,
    /// Whether to show 7TV name paints (gradient/solid name colors) and 7TV
    /// badges. On by default; toggled live in settings (no restart).
    #[serde(default = "default_true")]
    pub show_7tv_paints: bool,
    /// Whether to post a chat notice when a channel's 7TV emotes change or
    /// its active emote set switches live. On by default.
    #[serde(default = "default_true")]
    pub show_7tv_emote_notices: bool,
    /// The app color theme (dark/light/a custom profile). Dark by default;
    /// switched live in settings.
    #[serde(default)]
    pub theme: ThemeChoice,
    /// Saved user-defined theme profiles, selectable by name in the Themes
    /// settings category.
    #[serde(default)]
    pub custom_themes: Vec<CustomTheme>,
    /// Streamer mode: forced on/off, or auto (on while OBS & co. run).
    #[serde(default)]
    pub streamer_mode: StreamerModeChoice,
    /// Whether the pinned-message banner shows for Twitch pins. Hiding a platform
    /// suppresses its banner entirely (the ✕ on the banner itself dismisses just
    /// the current pin instead).
    #[serde(default = "default_true")]
    pub show_pinned_twitch: bool,
    /// Whether the pinned-message banner shows for Kick pins.
    #[serde(default = "default_true")]
    pub show_pinned_kick: bool,
    /// Whether the live status bar (per-platform viewer counts) shows above the
    /// chat log. On by default.
    #[serde(default = "default_true")]
    pub show_status_bar: bool,
    /// Where the chat-mode bar (slow / followers-only / sub-only / ...) sits:
    /// off, at the top of the chat panel, or above the input box. Top by default.
    #[serde(default)]
    pub chat_modes_placement: ChatModesPlacement,
    /// Whether message timestamps show in the chat log. On by default.
    #[serde(default = "default_true")]
    pub show_timestamps_chat: bool,
    /// Whether hovering the chat log pauses it (new messages held back until the
    /// pointer leaves; a view the user scrolled up themselves is left alone).
    /// Off by default.
    #[serde(default)]
    pub pause_chat_on_hover: bool,
    /// Compact chat: less vertical gap between messages, fitting more lines on
    /// screen. Off by default (the roomier layout is the default look).
    #[serde(default)]
    pub compact_chat: bool,
    /// Briefly flash a tab's chip when one of its channels goes live. Off by
    /// default. Read only by `BackseaterApp` (the tab strip), so no process-wide
    /// flag — a plain field is enough.
    #[serde(default)]
    pub flash_tab_on_live: bool,
    /// Whether timestamps show on the events panel's rows. On by default.
    #[serde(default = "default_true")]
    pub show_timestamps_events: bool,
    /// Whether timestamps show on the mentions panel's rows. On by default.
    #[serde(default = "default_true")]
    pub show_timestamps_mentions: bool,
    /// Whether the tab strip shows the global Mentions tab: a pinned pseudo-tab
    /// collecting every tab's mentions in one feed. Off by default.
    #[serde(default)]
    pub mentions_tab: bool,
    /// A custom display name for the global Mentions tab (chip label + window
    /// titles). `None` = the default "Mentions".
    #[serde(default)]
    pub mentions_tab_name: Option<String>,
    /// Whether the updater also installs pre-release (beta) builds. Off by
    /// default; betas move to the next stable automatically (semver ordering).
    #[serde(default)]
    pub beta_updates: bool,
    /// Whether a mention plays the alert ping. Off by default (opt-in);
    /// individual terms can then be muted via [`muted_mentions`](Self::muted_mentions).
    #[serde(default)]
    pub mention_sound: bool,
    /// Mention terms (normalized: lowercase, no `@`) whose matches stay silent
    /// while [`mention_sound`](Self::mention_sound) is on. May include account
    /// names and per-tab terms — one app-wide mute list.
    #[serde(default)]
    pub muted_mentions: Vec<String>,
    /// Whether streamer mode also mutes alert sounds (mention + event pings).
    /// On by default — going live shouldn't leak pings into the stream unless
    /// the user opts out.
    #[serde(default = "default_true")]
    pub streamer_mute_sounds: bool,
    /// Whether streamer mode hides link-preview thumbnails (tooltip + inline
    /// card) — a thumbnail can reveal what a posted link points at on stream. On
    /// by default while streamer mode is active; the rest of the preview (title,
    /// channel, views) still shows.
    #[serde(default = "default_true")]
    pub streamer_hide_thumbnails: bool,
    /// How link previews show (off / hover tooltip / inline card). Tooltip by
    /// default.
    #[serde(default)]
    pub link_preview_mode: LinkPreviewMode,
    /// How the per-message moderation buttons show (always / on hover / off).
    #[serde(default)]
    pub mod_button_mode: ModButtonMode,
    /// The moderation buttons, in strip order — the stock three seeded on
    /// first run, plus whatever the user added/edited/reordered.
    #[serde(default)]
    pub mod_buttons: Vec<ModButton>,
    /// Whether the stock buttons were seeded into [`mod_buttons`](Self::mod_buttons)
    /// yet, so an intentionally emptied list stays empty on later launches.
    #[serde(default)]
    pub mod_buttons_seeded: bool,
    /// Whether the global Whispers tab appears in the tab strip when authorized
    /// (session-only inbox; on by default when Twitch whispers scopes are granted).
    #[serde(default = "default_true")]
    pub whispers_tab: bool,
    /// Whether incoming whispers play an alert sound. On by default.
    #[serde(default = "default_true")]
    pub whisper_sound: bool,
    /// Whether AutoMod holds play an alert sound. Off by default.
    #[serde(default)]
    pub automod_sound: bool,
    /// Per-category custom sound file + volume overrides.
    #[serde(default)]
    pub custom_sounds: CustomSounds,
    /// Windows desktop toast notification preferences (only when unfocused and
    /// never while Streamer Mode is active).
    #[serde(default)]
    pub desktop_toasts: ToastSettings,
    /// Whether new Hype Train / Poll / Prediction activity cards expand
    /// automatically instead of staying collapsed in the pill strip.
    #[serde(default)]
    pub auto_expand_activity_cards: bool,
    /// The scope tier the last Twitch login requested (Account → the login
    /// permissions chooser). `None` = never chosen — the chooser then defaults
    /// to chat-only, the least scary consent screen.
    #[serde(default)]
    pub twitch_login_scopes: Option<bks_auth::twitch::ScopeChoice>,
    /// Local OBS chat overlay server settings (LAN toggle, port, access key).
    #[serde(default)]
    pub overlay_server: OverlayServerSettings,
}

fn default_font_size() -> f32 {
    DEFAULT_FONT_SIZE
}

fn default_suppressed_opacity() -> f32 {
    DEFAULT_SUPPRESSED_OPACITY
}

fn default_true() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            font_size: DEFAULT_FONT_SIZE,
            font_family: None,
            custom_mentions: Vec::new(),
            ignored_terms: Vec::new(),
            suppressed_terms: Vec::new(),
            suppressed_opacity: DEFAULT_SUPPRESSED_OPACITY,
            show_7tv_paints: true,
            show_7tv_emote_notices: true,
            theme: ThemeChoice::Dark,
            custom_themes: Vec::new(),
            streamer_mode: StreamerModeChoice::Auto,
            show_pinned_twitch: true,
            show_pinned_kick: true,
            show_status_bar: true,
            chat_modes_placement: ChatModesPlacement::default(),
            show_timestamps_chat: true,
            pause_chat_on_hover: false,
            compact_chat: false,
            flash_tab_on_live: false,
            show_timestamps_events: true,
            show_timestamps_mentions: true,
            mentions_tab: false,
            mentions_tab_name: None,
            beta_updates: false,
            mention_sound: false,
            muted_mentions: Vec::new(),
            streamer_mute_sounds: true,
            streamer_hide_thumbnails: true,
            link_preview_mode: LinkPreviewMode::default(),
            mod_button_mode: ModButtonMode::default(),
            mod_buttons: default_mod_buttons(),
            mod_buttons_seeded: true,
            whispers_tab: true,
            whisper_sound: true,
            automod_sound: false,
            custom_sounds: CustomSounds::default(),
            desktop_toasts: ToastSettings::default(),
            auto_expand_activity_cards: false,
            twitch_login_scopes: None,
            overlay_server: OverlayServerSettings::default(),
        }
    }
}

impl Settings {
    /// Loads saved settings, falling back to defaults if none are saved.
    pub fn load() -> Self {
        match crate::storage::load::<Settings>(STORE_NAME) {
            Ok(Some(mut s)) => {
                LOAD_IO_FAILED.store(false, Ordering::Relaxed);
                s.font_size = s.font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
                if s.overlay_server.port < 1024 {
                    s.overlay_server.port = DEFAULT_OVERLAY_PORT;
                }
                // One-time seed of the stock mod buttons into a pre-existing
                // settings file (fresh installs get them via `Default`). Not
                // saved here — idempotent on every launch until the next save.
                if !s.mod_buttons_seeded {
                    let mut buttons = default_mod_buttons();
                    buttons.append(&mut s.mod_buttons);
                    s.mod_buttons = buttons;
                    s.mod_buttons_seeded = true;
                }
                s
            }
            Ok(None) => {
                LOAD_IO_FAILED.store(false, Ordering::Relaxed);
                Settings::default()
            }
            Err(crate::storage::LoadError::Parse(err)) => {
                LOAD_IO_FAILED.store(false, Ordering::Relaxed);
                tracing::warn!(
                    "failed to parse settings (backing up corrupt file and using defaults): {err:#}"
                );
                crate::storage::backup_corrupt(STORE_NAME);
                Settings::default()
            }
            Err(crate::storage::LoadError::Io(err)) => {
                LOAD_IO_FAILED.store(true, Ordering::Relaxed);
                tracing::error!(
                    "failed to read settings (leaving existing file untouched and using in-memory defaults): {err:#}"
                );
                Settings::default()
            }
        }
    }

    /// The global Mentions tab's display name: the custom name if one is set,
    /// else "Mentions".
    pub fn mentions_tab_label(&self) -> &str {
        self.mentions_tab_name.as_deref().unwrap_or("Mentions")
    }

    /// The saved custom theme matching the active [`theme`](Self::theme) choice,
    /// if it's a `Custom` selection and the profile still exists.
    pub fn active_custom_theme(&self) -> Option<&CustomTheme> {
        let name = self.theme.custom_name()?;
        self.custom_themes.iter().find(|t| t.name == name)
    }

    /// Persists the settings asynchronously via the coalesced background writer,
    /// logging on serialization failure (not fatal to the UI).
    pub fn save(&self) {
        if LOAD_IO_FAILED.load(Ordering::Relaxed) {
            tracing::warn!(
                "skipping settings save because initial load failed with an I/O error; preserving existing file"
            );
            return;
        }
        if let Err(err) = crate::storage::save_async(STORE_NAME, self) {
            tracing::warn!("failed to save settings: {err:#}");
        }
    }

    /// Publishes a fresh immutable [`RuntimeSnapshot`] covering visibility,
    /// sound, mod buttons, and `global_ignore` atomically under a single write
    /// lock so runtime state can never drift from `Settings`.
    pub fn apply_runtime(&self) {
        let next = Arc::new(RuntimeSnapshot::from_settings(self));
        *runtime().write().unwrap_or_else(|e| e.into_inner()) = next;
    }

    /// Pushes the pinned-banner and status-bar visibility into the process-wide
    /// snapshot the chat views render against (same pattern as the theme flag).
    /// Call on load and after every toggle.
    pub fn apply_visibility_flags(&self) {
        update_runtime(|snap| snap.apply_visibility(self));
    }

    /// Pushes the mention-sound master + streamer-mute toggles into the
    /// process-wide snapshot the play path reads. Call on load and after toggles.
    pub fn apply_sound_flags(&self) {
        update_runtime(|snap| snap.apply_sound(self));
    }

    /// Pushes the mod-button mode + custom button list into the process-wide
    /// snapshot the chat rows render against. Call on load and after every edit.
    pub fn apply_mod_buttons(&self) {
        update_runtime(|snap| snap.apply_mod_buttons(self));
    }
}

use std::sync::{Arc, OnceLock, RwLock};

/// Immutable, process-wide snapshot of runtime-readable settings published
/// atomically as `Arc<RuntimeSnapshot>`. Callers like `LogView::render` can
/// clone one `Arc` via [`snapshot`] per frame and read every field with zero
/// per-row `RwLock` acquisitions.
#[derive(Clone)]
pub struct RuntimeSnapshot {
    pub mod_button_mode: ModButtonMode,
    pub mod_buttons: Arc<Vec<ModButton>>,
    pub mention_sound: bool,
    pub whisper_sound: bool,
    pub automod_sound: bool,
    pub custom_sounds: CustomSounds,
    pub desktop_toasts: ToastSettings,
    pub streamer_mute_sounds: bool,
    pub suppressed_opacity: f32,
    pub font_size: f32,
    pub show_pinned_twitch: bool,
    pub show_pinned_kick: bool,
    pub show_status_bar: bool,
    pub chat_modes_placement: ChatModesPlacement,
    pub show_timestamps_chat: bool,
    pub show_timestamps_events: bool,
    pub show_timestamps_mentions: bool,
    pub pause_chat_on_hover: bool,
    pub compact_chat: bool,
    pub auto_expand_activity_cards: bool,
    pub link_preview_mode: LinkPreviewMode,
    pub streamer_hide_thumbnails: bool,
    pub show_7tv_emote_notices: bool,
    pub global_ignore: Option<Arc<bks_core::IgnoreList>>,
}

impl Default for RuntimeSnapshot {
    fn default() -> Self {
        let mut snap = Self::from_settings(&Settings::default());
        snap.global_ignore = None;
        snap
    }
}

impl RuntimeSnapshot {
    fn from_settings(settings: &Settings) -> Self {
        Self {
            mod_button_mode: settings.mod_button_mode,
            mod_buttons: Arc::new(settings.mod_buttons.clone()),
            mention_sound: settings.mention_sound,
            whisper_sound: settings.whisper_sound,
            automod_sound: settings.automod_sound,
            custom_sounds: settings.custom_sounds.clone(),
            desktop_toasts: settings.desktop_toasts.clone(),
            streamer_mute_sounds: settings.streamer_mute_sounds,
            suppressed_opacity: settings.suppressed_opacity.clamp(
                *SUPPRESSED_OPACITY_RANGE.start(),
                *SUPPRESSED_OPACITY_RANGE.end(),
            ),
            font_size: settings.font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE),
            show_pinned_twitch: settings.show_pinned_twitch,
            show_pinned_kick: settings.show_pinned_kick,
            show_status_bar: settings.show_status_bar,
            chat_modes_placement: settings.chat_modes_placement,
            show_timestamps_chat: settings.show_timestamps_chat,
            show_timestamps_events: settings.show_timestamps_events,
            show_timestamps_mentions: settings.show_timestamps_mentions,
            pause_chat_on_hover: settings.pause_chat_on_hover,
            compact_chat: settings.compact_chat,
            auto_expand_activity_cards: settings.auto_expand_activity_cards,
            link_preview_mode: settings.link_preview_mode,
            streamer_hide_thumbnails: settings.streamer_hide_thumbnails,
            show_7tv_emote_notices: settings.show_7tv_emote_notices,
            global_ignore: Some(Arc::new(bks_core::IgnoreList::new(
                settings.ignored_terms.iter().cloned(),
            ))),
        }
    }

    fn apply_visibility(&mut self, settings: &Settings) {
        self.show_pinned_twitch = settings.show_pinned_twitch;
        self.show_pinned_kick = settings.show_pinned_kick;
        self.show_status_bar = settings.show_status_bar;
        self.chat_modes_placement = settings.chat_modes_placement;
        self.show_timestamps_chat = settings.show_timestamps_chat;
        self.show_timestamps_events = settings.show_timestamps_events;
        self.show_timestamps_mentions = settings.show_timestamps_mentions;
        self.pause_chat_on_hover = settings.pause_chat_on_hover;
        self.compact_chat = settings.compact_chat;
        self.auto_expand_activity_cards = settings.auto_expand_activity_cards;
        self.link_preview_mode = settings.link_preview_mode;
        self.streamer_hide_thumbnails = settings.streamer_hide_thumbnails;
        self.show_7tv_emote_notices = settings.show_7tv_emote_notices;
        self.font_size = settings.font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
        self.suppressed_opacity = settings.suppressed_opacity.clamp(
            *SUPPRESSED_OPACITY_RANGE.start(),
            *SUPPRESSED_OPACITY_RANGE.end(),
        );
    }

    fn apply_sound(&mut self, settings: &Settings) {
        self.mention_sound = settings.mention_sound;
        self.whisper_sound = settings.whisper_sound;
        self.automod_sound = settings.automod_sound;
        self.custom_sounds = settings.custom_sounds.clone();
        self.desktop_toasts = settings.desktop_toasts.clone();
        self.streamer_mute_sounds = settings.streamer_mute_sounds;
    }

    fn apply_mod_buttons(&mut self, settings: &Settings) {
        self.mod_button_mode = settings.mod_button_mode;
        self.mod_buttons = Arc::new(settings.mod_buttons.clone());
    }

    /// Whether the pinned-message banner is enabled for `platform`.
    pub fn show_pinned(&self, platform: bks_core::Platform) -> bool {
        match platform {
            bks_core::Platform::Twitch => self.show_pinned_twitch,
            bks_core::Platform::Kick => self.show_pinned_kick,
            _ => false,
        }
    }

    /// Whether link-preview thumbnails should be hidden right now.
    pub fn hide_preview_thumbnails(&self) -> bool {
        self.streamer_hide_thumbnails && crate::streamer_mode::is_active()
    }

    /// Whether `msg` matches the global ignore list in this snapshot.
    pub fn global_ignored(&self, msg: &bks_core::Message) -> bool {
        self.global_ignore
            .as_deref()
            .is_some_and(|ignore| ignore.matches_message(msg))
    }
}

static RUNTIME: OnceLock<RwLock<Arc<RuntimeSnapshot>>> = OnceLock::new();

fn runtime() -> &'static RwLock<Arc<RuntimeSnapshot>> {
    RUNTIME.get_or_init(|| RwLock::new(Arc::new(RuntimeSnapshot::default())))
}

fn update_runtime(edit: impl FnOnce(&mut RuntimeSnapshot)) {
    let mut guard = runtime().write().unwrap_or_else(|e| e.into_inner());
    let mut next = (**guard).clone();
    edit(&mut next);
    *guard = Arc::new(next);
}

/// Clones the current atomic [`RuntimeSnapshot`] `Arc` (one cheap refcount bump).
pub fn snapshot() -> Arc<RuntimeSnapshot> {
    Arc::clone(&runtime().read().unwrap_or_else(|e| e.into_inner()))
}

/// The mod buttons in strip order (a cheap `Arc` clone per row render).
pub fn mod_buttons() -> Arc<Vec<ModButton>> {
    Arc::clone(&snapshot().mod_buttons)
}

/// Whether the mention ping is enabled at all (the master toggle).
pub fn mention_sound_enabled() -> bool {
    snapshot().mention_sound
}

pub fn whisper_sound_enabled() -> bool {
    snapshot().whisper_sound
}

pub fn automod_sound_enabled() -> bool {
    snapshot().automod_sound
}

pub fn sound_config(kind: SoundKind) -> SoundAlertConfig {
    snapshot().custom_sounds.get(kind).clone()
}

pub fn toast_enabled_for(kind: ToastKind) -> bool {
    snapshot().desktop_toasts.allows(kind)
}

/// Whether active streamer mode should silence mention pings.
pub fn streamer_mute_sounds() -> bool {
    snapshot().streamer_mute_sounds
}

/// The opacity a suppressed message renders at (process-wide, like the theme
/// flag). Read per row by `render::render_message`.
pub fn chat_font_size() -> f32 {
    snapshot().font_size
}

pub fn suppressed_opacity() -> f32 {
    snapshot().suppressed_opacity
}

/// How link previews show (off / tooltip / inline; persisted, process-wide).
pub fn link_preview_mode() -> LinkPreviewMode {
    snapshot().link_preview_mode
}

/// Whether link-preview thumbnails should be hidden right now: the persisted
/// "hide thumbnails" preference AND streamer mode being active. Read at render
/// time by the tooltip + inline card so they drop the image while live.
pub fn hide_preview_thumbnails() -> bool {
    snapshot().hide_preview_thumbnails()
}

/// Whether hovering the chat log pauses it (persisted, process-wide).
pub fn pause_chat_on_hover() -> bool {
    snapshot().pause_chat_on_hover
}

/// Whether chat renders compactly (less vertical gap between messages;
/// persisted, process-wide). Read per row by `render::render_message`.
pub fn compact_chat() -> bool {
    snapshot().compact_chat
}

/// Whether new Hype Train / Poll / Prediction activity cards expand
/// automatically when they start (persisted, process-wide).
pub fn auto_expand_activity_cards() -> bool {
    snapshot().auto_expand_activity_cards
}

/// Whether the live status bar (viewer counts) is enabled (a persisted,
/// process-wide preference — see [`Settings::apply_visibility_flags`]).
pub fn show_status_bar() -> bool {
    snapshot().show_status_bar
}

/// Where the chat-mode bar sits: off, at the top of the chat panel, or above
/// the input box (persisted, process-wide).
pub fn chat_modes_placement() -> ChatModesPlacement {
    snapshot().chat_modes_placement
}

/// Whether timestamps show on the events panel's rows (persisted, process-wide).
pub fn show_timestamps_events() -> bool {
    snapshot().show_timestamps_events
}

/// Whether timestamps show on the mentions panel's rows (persisted, process-wide).
pub fn show_timestamps_mentions() -> bool {
    snapshot().show_timestamps_mentions
}

/// Sets the process-wide global ignore list (called on load + after a settings
/// edit). An empty list means "ignore nothing globally".
pub fn set_global_ignore(ignore: bks_core::IgnoreList) {
    let ignore = Arc::new(ignore);
    update_runtime(|snap| snap.global_ignore = Some(ignore));
}

/// Whether the message matches the global ignore list (by text or author).
/// Cheap when nothing is ignored.
pub fn global_ignored(msg: &bks_core::Message) -> bool {
    snapshot().global_ignored(msg)
}

/// Whether the pinned-message banner is enabled for `platform` (a persisted,
/// process-wide preference — see [`Settings::apply_visibility_flags`]).
/// Platforms without pins default to hidden.
pub fn show_pinned(platform: bks_core::Platform) -> bool {
    snapshot().show_pinned(platform)
}

/// Whether live 7TV emote add/remove/rename/set-switch chat notices are shown.
pub fn show_7tv_emote_notices() -> bool {
    snapshot().show_7tv_emote_notices
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_msg(text: &str) -> bks_core::Message {
        bks_core::Message {
            id: "1".into(),
            platform: bks_core::Platform::Twitch,
            channel: "chan".into(),
            timestamp: chrono::Utc::now(),
            author: bks_core::Author::default(),
            raw_text: text.into(),
            elements: vec![],
            reply: None,
            first_message: false,
            highlighted: false,
            historical: false,
            is_action: false,
            returning_chatter: false,
            effect: None,
            reward_id: None,
            source: None,
        }
    }

    #[test]
    fn runtime_snapshot_publishes_atomically_and_syncs_global_ignore() {
        let mut s = Settings {
            compact_chat: true,
            font_size: 22.0,
            ignored_terms: vec!["spamword".into()],
            ..Default::default()
        };
        s.apply_runtime();

        let snap1 = snapshot();
        assert!(snap1.compact_chat);
        assert_eq!(snap1.font_size, 22.0);
        assert!(snap1.global_ignored(&test_msg("hello spamword")));
        assert!(!snap1.global_ignored(&test_msg("hello world")));
        assert!(global_ignored(&test_msg("hello spamword")));

        // Subsequent updates publish a new Arc without mutating the previously
        // cloned snapshot.
        s.compact_chat = false;
        s.ignored_terms.clear();
        s.apply_runtime();

        let snap2 = snapshot();
        assert!(!Arc::ptr_eq(&snap1, &snap2));
        assert!(snap1.compact_chat);
        assert!(snap1.global_ignored(&test_msg("hello spamword")));
        assert!(!snap2.compact_chat);
        assert!(!snap2.global_ignored(&test_msg("hello spamword")));
    }

    #[test]
    fn runtime_snapshot_default_matches_settings_default() {
        let defaults = Settings::default();
        let snap = RuntimeSnapshot::default();
        let from_defaults = RuntimeSnapshot::from_settings(&defaults);

        assert_eq!(*snap.mod_buttons, default_mod_buttons());
        assert_eq!(*snap.mod_buttons, *from_defaults.mod_buttons);
        assert_eq!(snap.mod_button_mode, from_defaults.mod_button_mode);
        assert_eq!(snap.mention_sound, from_defaults.mention_sound);
        assert_eq!(snap.whisper_sound, from_defaults.whisper_sound);
        assert_eq!(snap.automod_sound, from_defaults.automod_sound);
        assert_eq!(snap.custom_sounds, from_defaults.custom_sounds);
        assert_eq!(snap.desktop_toasts, from_defaults.desktop_toasts);
        assert_eq!(
            snap.streamer_mute_sounds,
            from_defaults.streamer_mute_sounds
        );
        assert_eq!(snap.suppressed_opacity, from_defaults.suppressed_opacity);
        assert_eq!(snap.font_size, from_defaults.font_size);
        assert_eq!(snap.show_pinned_twitch, from_defaults.show_pinned_twitch);
        assert_eq!(snap.show_pinned_kick, from_defaults.show_pinned_kick);
        assert_eq!(snap.show_status_bar, from_defaults.show_status_bar);
        assert_eq!(
            snap.chat_modes_placement,
            from_defaults.chat_modes_placement
        );
        assert_eq!(
            snap.show_timestamps_chat,
            from_defaults.show_timestamps_chat
        );
        assert_eq!(
            snap.show_timestamps_events,
            from_defaults.show_timestamps_events
        );
        assert_eq!(
            snap.show_timestamps_mentions,
            from_defaults.show_timestamps_mentions
        );
        assert_eq!(snap.pause_chat_on_hover, from_defaults.pause_chat_on_hover);
        assert_eq!(snap.compact_chat, from_defaults.compact_chat);
        assert_eq!(
            snap.auto_expand_activity_cards,
            from_defaults.auto_expand_activity_cards
        );
        assert_eq!(snap.link_preview_mode, from_defaults.link_preview_mode);
        assert_eq!(
            snap.streamer_hide_thumbnails,
            from_defaults.streamer_hide_thumbnails
        );
        assert_eq!(
            snap.show_7tv_emote_notices,
            from_defaults.show_7tv_emote_notices
        );
    }
}
