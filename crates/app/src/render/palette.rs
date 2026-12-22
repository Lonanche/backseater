//! Chat-log color palette, contrast adjustment, gradient sampling, and the
//! per-frame [`RenderSnapshot`] hoisted by hot list views.

use bks_core::{Color, PaintStop};
use bks_platform::EventKind;
use std::sync::Arc;

/// The chat-log color palette for one theme. All chat rendering reads its colors
/// from the active palette ([`palette`]) instead of fixed constants, so the chat
/// log re-themes (dark ↔ light) along with the kit chrome. Backgrounds are packed
/// `0xRRGGBB`; the name-contrast fix ([`readable_color_on`]) keys off `chat_bg`.
#[derive(Clone, Copy)]
pub(crate) struct Palette {
    /// The chat-log surface (also the reference the name contrast-fix uses).
    pub(crate) chat_bg: u32,
    /// Link text.
    pub(super) link: u32,
    /// Timestamp / secondary text.
    pub(crate) timestamp: u32,
    /// Connector notice text (the legacy system line).
    pub(super) system: u32,
    /// "replying to" context line (also the reply-bar accent, hence crate-visible).
    pub(crate) reply: u32,
    /// Default username color when a chatter has none.
    pub(crate) default_name: u32,
    /// Background tint for a message that mentions the user, plus the accent
    /// bar color drawn on the row's left edge.
    pub(super) mention_bg: u32,
    pub(super) mention_accent: u32,
    /// Background tint + label color for a chatter's first message.
    pub(super) first_message_bg: u32,
    pub(super) first_message_label: u32,
    /// Background tint + label/accent color for a "Highlight My Message"
    /// channel-point redemption (Twitch's built-in highlight reward).
    pub(super) highlighted_bg: u32,
    pub(super) highlighted_label: u32,
    /// Public-event (sub/gift/raid) row tint + text (the pinned banner reuses
    /// them, hence crate-visible).
    pub(crate) event_bg: u32,
    pub(crate) event_text: u32,
    /// Watch-streak row tint + text.
    pub(super) streak_bg: u32,
    pub(super) streak_text: u32,
    /// "went live" row tint + text.
    pub(super) live_bg: u32,
    pub(super) live_text: u32,
    /// "went offline" row tint + text.
    pub(super) offline_bg: u32,
    pub(super) offline_text: u32,
    /// Error notice row tint + text (selectable, copyable).
    pub(super) error_bg: u32,
    pub(super) error_text: u32,
    /// AutoMod held-message row tint + text, plus its Allow/Deny action colors.
    pub(super) automod_bg: u32,
    pub(super) automod_text: u32,
    pub(super) automod_allow: u32,
    pub(super) automod_deny: u32,
    /// Suspicious-user (monitored/restricted) row tint + label — one pair for
    /// both statuses (the pill text distinguishes them).
    pub(super) suspicious_bg: u32,
    pub(super) suspicious_label: u32,
    /// The tab strip background (behind the chips).
    pub(super) tab_bar_bg: u32,
    /// Unselected-tab chip background (a recessed tone; the active tab is filled
    /// with the accent instead).
    pub(super) tab_inactive_bg: u32,
    /// Floating-panel surface (settings/usercard windows) — an *elevated* tone so a
    /// panel reads as raised above the app, not the kit's flat near-black.
    pub(super) panel_bg: u32,
}

/// The dark palette: deep neutral with deliberate elevation steps — the log is
/// the darkest surface, chrome (tab bar, input) sits one step lifted above it,
/// panels/popovers another step up. Row-tint colors are kept subtle (the accent
/// bar carries the identity); `*_text` tones are chromatic enough to double as
/// those accent-bar colors.
pub(super) const DARK: Palette = Palette {
    chat_bg: 0x121214,
    link: 0x58a6ff,
    timestamp: 0x6e6e78,
    system: 0x84a878,
    reply: 0x6e6e78,
    default_name: 0xa06bff,
    mention_bg: 0x2b2310,
    mention_accent: 0xf2b84a,
    first_message_bg: 0x122824,
    first_message_label: 0x3ecfb2,
    highlighted_bg: 0x241d33,
    highlighted_label: 0xb39bff,
    event_bg: 0x221e30,
    event_text: 0xc4b5fd,
    streak_bg: 0x2b2413,
    streak_text: 0xe8c56a,
    live_bg: 0x122718,
    live_text: 0x57d98a,
    offline_bg: 0x1e1e22,
    offline_text: 0x8d8d96,
    error_bg: 0x2d191c,
    error_text: 0xf28b8b,
    automod_bg: 0x2c2113,
    automod_text: 0xe8b366,
    automod_allow: 0x57d98a,
    automod_deny: 0xf28b8b,
    suspicious_bg: 0x2e1a12,
    suspicious_label: 0xe8946a,
    tab_bar_bg: 0x1b1b1f,
    tab_inactive_bg: 0x2a2a30,
    panel_bg: 0x222228,
};

/// The light palette: white log, chrome one step darker, same accent scheme as
/// dark (bar colors deep enough to read on the pale tints).
pub(super) const LIGHT: Palette = Palette {
    chat_bg: 0xffffff,
    link: 0x0969da,
    timestamp: 0x84848e,
    system: 0x557d47,
    reply: 0x84848e,
    default_name: 0x7c3aed,
    mention_bg: 0xfff4d6,
    mention_accent: 0xc77d0a,
    first_message_bg: 0xe0f5f0,
    first_message_label: 0x0f8570,
    highlighted_bg: 0xece4fb,
    highlighted_label: 0x6d3fd1,
    event_bg: 0xf1ecfe,
    event_text: 0x6d4fc4,
    streak_bg: 0xfcf0cf,
    streak_text: 0x8a6410,
    live_bg: 0xe1f6e7,
    live_text: 0x188038,
    offline_bg: 0xefeff1,
    offline_text: 0x71717a,
    error_bg: 0xfdebeb,
    error_text: 0xc22e2e,
    automod_bg: 0xfdf1dc,
    automod_text: 0x9a6209,
    automod_allow: 0x188038,
    automod_deny: 0xc22e2e,
    suspicious_bg: 0xfdeade,
    suspicious_label: 0xa8501c,
    tab_bar_bg: 0xe9e9ec,
    tab_inactive_bg: 0xdadadf,
    panel_bg: 0xffffff,
};

/// A user-defined custom palette, when a custom theme is active. `None` means a
/// built-in (dark/light) theme is selected and [`palette`] falls back to the flag.
/// Set from `main.rs::apply_theme`; read on every render, so a plain lock is fine.
static THEME_STATE: std::sync::RwLock<(bool, Option<Palette>)> =
    std::sync::RwLock::new((true, None));

/// Updates the process-wide dark/light flag and optional custom palette.
pub fn set_theme(dark: bool, custom: Option<Palette>) {
    *THEME_STATE.write().unwrap() = (dark, custom);
}

/// The active chat palette. A user-defined custom theme (set via [`set_theme`])
/// wins; otherwise it's selected by the process-wide dark/light flag.
/// Crate-visible so the pinned banner (built in `chatview.rs`) shares the log's
/// event tint.
pub(crate) fn palette() -> Palette {
    let (dark, custom) = *THEME_STATE.read().unwrap();
    if let Some(p) = custom {
        return p;
    }
    if dark { DARK } else { LIGHT }
}

/// Per-frame snapshot of the active palette and runtime render settings,
/// hoisted once per `LogView::render` so hot row loops acquire zero global
/// `RwLock`s (`palette`, `chrome_hover`, `compact_chat`, `suppressed_opacity`,
/// `mod_buttons`, timestamps, link previews).
#[derive(Clone)]
pub(crate) struct RenderSnapshot {
    pub(crate) palette: Palette,
    pub(crate) settings: Arc<crate::settings::RuntimeSnapshot>,
    pub(crate) row_hover: gpui::Hsla,
    pub(crate) chrome_hover: gpui::Hsla,
    pub(crate) panel_border: u32,
}

impl RenderSnapshot {
    /// Captures the active palette and runtime settings snapshot once for a frame.
    pub(crate) fn capture() -> Self {
        Self::from_parts(palette(), crate::settings::snapshot())
    }

    pub(crate) fn from_parts(
        palette: Palette,
        settings: Arc<crate::settings::RuntimeSnapshot>,
    ) -> Self {
        let row_hover = palette.row_hover();
        let chrome_hover = palette.chrome_hover();
        let panel_border = palette.panel_border();
        Self {
            palette,
            settings,
            row_hover,
            chrome_hover,
            panel_border,
        }
    }
}

/// The curated set of colors a custom theme lets the user pick, and the base
/// (dark or light) it's derived from. The remaining ~20 palette fields (tab
/// tones, panel surface, timestamps, automod, etc.) are synthesized from the
/// background + base so the editor stays short (see [`Palette::from_custom`]).
#[derive(Clone, Copy)]
pub struct CustomColors {
    pub base_dark: bool,
    pub chat_bg: u32,
    pub default_name: u32,
    pub first_message: u32,
    pub highlighted: u32,
    pub event: u32,
    pub streak: u32,
    pub live: u32,
    pub offline: u32,
    pub mention: u32,
    pub link: u32,
    pub error: u32,
}

impl CustomColors {
    /// The default custom-theme starting point: the dark or light built-in's
    /// curated colors, so "New theme" opens on a sensible palette to tweak.
    pub fn from_base(dark: bool) -> Self {
        let p = if dark { DARK } else { LIGHT };
        Self {
            base_dark: dark,
            chat_bg: p.chat_bg,
            default_name: p.default_name,
            first_message: p.first_message_bg,
            highlighted: p.highlighted_bg,
            event: p.event_bg,
            streak: p.streak_bg,
            live: p.live_bg,
            offline: p.offline_bg,
            mention: p.mention_bg,
            link: p.link,
            error: p.error_bg,
        }
    }
}

impl Palette {
    /// Built-in dark palette, exposed to UI preview swatches so they never
    /// drift from the actual chat-log surface/accent colors.
    pub(crate) const DARK: Palette = DARK;
    /// Built-in light palette, exposed to UI preview swatches so they never
    /// drift from the actual chat-log surface/accent colors.
    pub(crate) const LIGHT: Palette = LIGHT;

    /// Builds a full palette from the curated custom colors. The user-picked
    /// colors are the row backgrounds; each row's *text* color and the chrome
    /// tones (tab bar/chip/panel, timestamps, system, automod) are derived from
    /// the background so the whole theme stays coherent from ~10 choices. Row
    /// backgrounds are used as picked; text is a high-contrast readable tone.
    pub fn from_custom(c: CustomColors) -> Self {
        let base = if c.base_dark { DARK } else { LIGHT };
        // A readable foreground for a tinted row bg: white-ish on dark, black-ish
        // on light, nudged toward the tint's hue via a light blend so it reads as
        // "of" that color rather than plain grey.
        let fg = |bg: u32, tint: u32| -> u32 {
            let toward = if c.base_dark { 0xf0f0f0 } else { 0x202020 };
            blend(readable_color_on(tint, bg), toward, 0.35)
        };
        // Chrome tones are shades of the chat background: the tab bar and recessed
        // chips are darker on a dark theme / lighter on a light theme; the panel is
        // an elevated (opposite-nudged) tone.
        let shade = |t: f32| blend(c.chat_bg, if c.base_dark { 0x000000 } else { 0xffffff }, t);
        let lift = |t: f32| blend(c.chat_bg, if c.base_dark { 0xffffff } else { 0x000000 }, t);
        Palette {
            chat_bg: c.chat_bg,
            link: c.link,
            timestamp: base.timestamp,
            system: base.system,
            reply: base.reply,
            default_name: c.default_name,
            mention_bg: c.mention,
            mention_accent: fg(c.mention, c.mention),
            first_message_bg: c.first_message,
            first_message_label: fg(c.first_message, c.first_message),
            highlighted_bg: c.highlighted,
            highlighted_label: fg(c.highlighted, c.highlighted),
            event_bg: c.event,
            event_text: fg(c.event, c.event),
            streak_bg: c.streak,
            streak_text: fg(c.streak, c.streak),
            live_bg: c.live,
            live_text: fg(c.live, c.live),
            offline_bg: c.offline,
            offline_text: fg(c.offline, c.offline),
            error_bg: c.error,
            error_text: fg(c.error, c.error),
            automod_bg: base.automod_bg,
            automod_text: base.automod_text,
            automod_allow: base.automod_allow,
            automod_deny: base.automod_deny,
            suspicious_bg: base.suspicious_bg,
            suspicious_label: base.suspicious_label,
            tab_bar_bg: shade(0.5),
            tab_inactive_bg: shade(0.25),
            panel_bg: lift(0.12),
        }
    }

    pub(crate) fn row_hover(&self) -> gpui::Hsla {
        if chat_bg_is_dark_for(self.chat_bg) {
            gpui::white().opacity(0.04)
        } else {
            gpui::black().opacity(0.04)
        }
    }

    pub(crate) fn chrome_hover(&self) -> gpui::Hsla {
        if chat_bg_is_dark_for(self.chat_bg) {
            gpui::white().opacity(0.07)
        } else {
            gpui::black().opacity(0.06)
        }
    }

    pub(crate) fn panel_border(&self) -> u32 {
        let toward = if chat_bg_is_dark_for(self.chat_bg) {
            0xffffff
        } else {
            0x000000
        };
        blend(self.panel_bg, toward, 0.14)
    }

    pub(crate) fn highlight_mention(&self) -> (u32, u32) {
        (self.mention_bg, self.mention_accent)
    }

    pub(crate) fn flash_over(&self, base: u32, strength: f32) -> u32 {
        let t = strength.clamp(0.0, 1.0) * 0.55;
        blend(base, self.mention_accent, t)
    }

    pub(crate) fn highlight_first_message(&self) -> (u32, u32) {
        (self.first_message_bg, self.first_message_label)
    }

    pub(crate) fn highlight_highlighted(&self) -> (u32, u32) {
        (self.highlighted_bg, self.highlighted_label)
    }

    pub(crate) fn highlight_event(&self, kind: EventKind, accent: Option<u32>) -> (u32, u32) {
        let (bg, fg) = match kind {
            EventKind::WatchStreak => (self.streak_bg, self.streak_text),
            _ => (self.event_bg, self.event_text),
        };
        (bg, accent.unwrap_or(fg))
    }

    pub(crate) fn highlight_live(&self, live: bool) -> (u32, u32) {
        if live {
            (self.live_bg, self.live_text)
        } else {
            (self.offline_bg, self.offline_text)
        }
    }

    pub(crate) fn highlight_error(&self) -> (u32, u32) {
        (self.error_bg, self.error_text)
    }

    pub(crate) fn highlight_automod(&self) -> (u32, u32) {
        (self.automod_bg, self.automod_text)
    }

    pub(crate) fn highlight_suspicious(&self) -> (u32, u32) {
        (self.suspicious_bg, self.suspicious_label)
    }

    pub(crate) fn highlight_returning_chatter(&self) -> (u32, u32) {
        (blend(self.chat_bg, self.link, 0.10), self.link)
    }

    pub(crate) fn highlight_effect(&self, anim: bks_core::MessageAnimation) -> (u32, u32) {
        let accent = match anim {
            bks_core::MessageAnimation::Simmer => 0xff6b2b,
            bks_core::MessageAnimation::RainbowEclipse => 0xd946ef,
            bks_core::MessageAnimation::CosmicAbyss => 0x6366f1,
            bks_core::MessageAnimation::Other => 0x9147ff,
        };
        (blend(self.chat_bg, accent, 0.14), accent)
    }

    /// Translucent highlight painted behind selected chat text and emotes.
    /// Derived from the theme's link accent and tuned for dark vs light surfaces.
    pub(crate) fn selection_bg(&self) -> gpui::Hsla {
        let base: gpui::Hsla = gpui::rgb(self.link).into();
        if chat_bg_is_dark_for(self.chat_bg) {
            base.opacity(0.35)
        } else {
            base.opacity(0.24)
        }
    }

    /// Crisp border drawn around selected emotes so opaque images read as selected.
    pub(crate) fn selection_border(&self) -> gpui::Hsla {
        let base: gpui::Hsla = gpui::rgb(self.link).into();
        base.opacity(0.90)
    }

    /// Theme-aware warning / connecting amber accent (darkened on light surfaces
    /// so icons and status pills stay readable).
    pub(crate) fn warning_color(&self) -> u32 {
        if chat_bg_is_dark_for(self.chat_bg) {
            0xf59e0b
        } else {
            0xb45309
        }
    }

    /// Golden Kappa Hype Train accent.
    pub(crate) fn activity_golden_kappa(&self) -> u32 {
        self.warning_color()
    }

    /// Treasure Hype Train accent.
    pub(crate) fn activity_treasure(&self) -> u32 {
        if chat_bg_is_dark_for(self.chat_bg) {
            0x14b8a6
        } else {
            0x0f766e
        }
    }

    /// Activity success accent (poll winner, creator goals).
    pub(crate) fn activity_success(&self) -> u32 {
        if chat_bg_is_dark_for(self.chat_bg) {
            0x10b981
        } else {
            0x059669
        }
    }

    /// Charity campaign progress and badge accent.
    pub(crate) fn activity_charity(&self) -> u32 {
        if chat_bg_is_dark_for(self.chat_bg) {
            0xef4444
        } else {
            0xdc2626
        }
    }

    /// Prediction card badge accent.
    pub(crate) fn activity_prediction(&self) -> u32 {
        if chat_bg_is_dark_for(self.chat_bg) {
            0xec4899
        } else {
            0xdb2777
        }
    }

    /// Twitch prediction outcome color (`"PINK"` / `"BLUE"`, alternating fallback
    /// by index), adjusted for dark vs light card contrast.
    pub(crate) fn prediction_outcome_color(&self, color: &str, index: usize) -> u32 {
        let dark = chat_bg_is_dark_for(self.chat_bg);
        let is_pink = match color {
            "PINK" => true,
            "BLUE" => false,
            _ => !index.is_multiple_of(2),
        };
        match (is_pink, dark) {
            (true, true) => 0xf5009b,
            (true, false) => 0xc8007f,
            (false, true) => 0x387aff,
            (false, false) => 0x1d5fd6,
        }
    }

    /// Accent ring color for the composer's send-target chip: uses the active
    /// platform's brand color adjusted for contrast against `tab_bar_bg`, or a
    /// neutral muted tone when sending to multiple platforms (`None`).
    pub(crate) fn platform_ring_color(&self, platform: Option<bks_core::Platform>) -> u32 {
        match platform {
            Some(p) => readable_color_on(p.color().to_u32(), self.tab_bar_bg),
            None => self.offline_text,
        }
    }
}

/// The chat-log background for the active theme. Slightly lighter than the kit's
/// near-black (dark theme) so dark usernames (also contrast-fixed, see
/// [`readable_color_on`]) read better. Used as the chat-log container's background
/// *and* as the reference the name contrast-fix adjusts against.
pub fn chat_bg() -> u32 {
    palette().chat_bg
}

/// The tab strip background (behind the chips), theme-aware.
pub fn tab_bar_bg() -> u32 {
    palette().tab_bar_bg
}

/// The live (green) accent text color, theme-aware — the tab tooltip's "● LIVE"
/// and the tab strip's live dot.
pub fn live_text() -> u32 {
    palette().live_text
}

/// The offline (muted) accent text color, theme-aware.
pub fn offline_text() -> u32 {
    palette().offline_text
}

/// The link text color, theme-aware — also the hover tint for clickable
/// channel names in the tab tooltip.
pub fn link_color() -> u32 {
    palette().link
}

/// The unselected-tab chip background (recessed vs the active tab).
pub fn tab_inactive_bg() -> u32 {
    palette().tab_inactive_bg
}

/// The floating-panel surface (settings/usercard windows) — an elevated tone so a
/// panel reads as raised, not the kit's flat near-black `background`.
pub fn panel_bg() -> u32 {
    palette().panel_bg
}

/// Whether the chat background is dark, memoized on the bg value: the hover
/// tints and panel border ask this per visible row per frame, and `luminance`'s
/// three `powf`s are the expensive part. The packed color and verdict share one
/// atomic so a theme change atomically re-keys the cache.
pub(crate) fn chat_bg_is_dark_for(bg: u32) -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CACHE: AtomicU64 = AtomicU64::new(u64::MAX);
    let cached = CACHE.load(Ordering::Relaxed);
    if cached != u64::MAX && (cached >> 32) as u32 == bg {
        return cached & 1 == 1;
    }
    let dark = luminance(bg) < 0.5;
    CACHE.store((u64::from(bg) << 32) | u64::from(dark), Ordering::Relaxed);
    dark
}

fn chat_bg_is_dark() -> bool {
    chat_bg_is_dark_for(chat_bg())
}

/// The subtle full-width tint a chat row gets while hovered. A translucent
/// overlay (not a palette field) so it adapts to any custom theme: a touch of
/// white on a dark log, a touch of black on a light one.
pub(crate) fn row_hover() -> gpui::Hsla {
    palette().row_hover()
}

/// A hover tint for chrome (tab chips, small buttons) — like [`row_hover`] but a
/// step stronger so it reads on the already-lifted chrome surfaces.
pub fn chrome_hover() -> gpui::Hsla {
    palette().chrome_hover()
}

/// An opaque hover tone for chrome floating over the log (the collapsed-pin
/// chip): the panel surface nudged toward the foreground. The translucent
/// [`chrome_hover`] can't be used there — a hover style *replaces* the base
/// background, so a see-through hover lets the occluded rows bleed through.
pub(crate) fn panel_hover() -> u32 {
    let toward = if chat_bg_is_dark() {
        0xffffff
    } else {
        0x000000
    };
    blend(palette().panel_bg, toward, 0.07)
}

/// The accent color for the active tab's indicator line, theme-aware.
pub fn accent() -> u32 {
    palette().default_name
}

/// The kit's primary-control colors derived from [`accent`]: `(base, hover,
/// active, foreground)`. Switches, checkboxes and primary buttons take these so
/// an "on"/"selected" state reads in the app's accent rather than the kit's
/// plain white; the foreground flips to black on a light accent (a custom
/// theme can pick any name color).
pub fn primary_colors() -> (u32, u32, u32, u32) {
    let base = accent();
    let (r, g, b) = (
        (base >> 16 & 0xff) as f32,
        (base >> 8 & 0xff) as f32,
        (base & 0xff) as f32,
    );
    let luminance = (0.299 * r + 0.587 * g + 0.114 * b) / 255.0;
    let foreground = if luminance > 0.62 { 0x000000 } else { 0xffffff };
    (
        base,
        blend(base, 0xffffff, 0.12),
        blend(base, 0x000000, 0.14),
        foreground,
    )
}

pub(crate) fn highlight_live(live: bool) -> (u32, u32) {
    palette().highlight_live(live)
}

pub(crate) fn highlight_error() -> (u32, u32) {
    palette().highlight_error()
}

/// A hairline border tone for floating chrome (hover-action pill, overlays):
/// the panel surface nudged toward the foreground so the edge reads on both
/// dark and light themes.
pub(crate) fn panel_border() -> u32 {
    palette().panel_border()
}

/// Minimum contrast ratio (WCAG-style, 1..21) a username must clear against the
/// chat background. Below it the name is moved away from the background (lightened
/// on a dark bg, darkened on a light bg) until it passes — BTTV's
/// "readable colors". 3.0 is WCAG's large/bold-text threshold (names render bold);
/// 2.0 let dim blues/reds/purples (pure blue was only ~2.2 on the near-black log)
/// through unadjusted, while 3.0 still preserves the hue rather than washing to
/// near-white the way the AA body-text threshold (4.5) would.
const MIN_NAME_CONTRAST: f32 = 3.0;

/// Relative luminance of a packed `0xRRGGBB` color (WCAG sRGB formula), in 0..1.
fn luminance(color: u32) -> f32 {
    let chan = |c: u32| {
        let s = (c & 0xff) as f32 / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    let r = chan(color >> 16);
    let g = chan(color >> 8);
    let b = chan(color);
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// WCAG contrast ratio (1..21) between two packed colors.
fn contrast_ratio(a: u32, b: u32) -> f32 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Linearly blends each channel of `color` toward `target` by `t` (0..1).
pub(super) fn blend(color: u32, target: u32, t: f32) -> u32 {
    let mix = |c: u32, tc: u32| {
        let (c, tc) = ((c & 0xff) as f32, (tc & 0xff) as f32);
        (c + (tc - c) * t).round().clamp(0.0, 255.0) as u32
    };
    (mix(color >> 16, target >> 16) << 16)
        | (mix(color >> 8, target >> 8) << 8)
        | mix(color, target)
}

/// Twitch's 15 default username colors — what twitch.tv assigns a chatter who
/// never picked one. Used as the colorless-name fallback, seeded per user
/// (Chatterino's `getRandomColor`), so every colorless chatter keeps a stable
/// identity color instead of all sharing the palette's single default (which
/// stays in use for chrome accents). [`readable_color_on`] then fixes contrast.
const TWITCH_NAME_COLORS: [u32; 15] = [
    0xff0000, // Red
    0x0000ff, // Blue
    0x00ff00, // Green
    0xb22222, // FireBrick
    0xff7f50, // Coral
    0x9acd32, // YellowGreen
    0xff4500, // OrangeRed
    0x2e8b57, // SeaGreen
    0xdaa520, // GoldenRod
    0xd2691e, // Chocolate
    0x5f9ea0, // CadetBlue
    0x1e90ff, // DodgerBlue
    0xff69b4, // HotPink
    0x8a2be2, // BlueViolet
    0x00ff7f, // SpringGreen
];

/// The stable per-user color for a chatter with no color set: seeded by the
/// numeric user id (like Chatterino/twitch.tv), falling back to a character sum
/// of the id or login for platforms with non-numeric ids.
fn fallback_name_color(author: &bks_core::Author) -> u32 {
    let seed = author.user_id.parse::<u64>().unwrap_or_else(|_| {
        let src = if author.user_id.is_empty() {
            &author.login
        } else {
            &author.user_id
        };
        src.chars().map(|c| c as u64).sum()
    });
    TWITCH_NAME_COLORS[(seed % TWITCH_NAME_COLORS.len() as u64) as usize]
}

/// The display color for an author's name: their set color (or the stable
/// per-user fallback), contrast-fixed against `bg`.
pub(super) fn author_name_color_on(author: &bks_core::Author, bg: u32) -> u32 {
    readable_color_on(
        author
            .color
            .map(Color::to_u32)
            .unwrap_or_else(|| fallback_name_color(author)),
        bg,
    )
}

/// The display color for an author's name: their set color (or the stable
/// per-user fallback), contrast-fixed against the chat background.
pub(crate) fn author_name_color(author: &bks_core::Author) -> u32 {
    author_name_color_on(author, chat_bg())
}

/// Adjusts `color` against an explicit background so it clears
/// [`MIN_NAME_CONTRAST`], memoized per `(color, bg)` on the UI thread so hot
/// 50fps repaints don't repeat up to 78 `powf` calls per dark username.
fn readable_color_on(color: u32, bg: u32) -> u32 {
    thread_local! {
        static CACHE: std::cell::RefCell<std::collections::HashMap<(u32, u32), u32>> =
            std::cell::RefCell::new(std::collections::HashMap::new());
    }
    CACHE.with(|cache| {
        if let Some(&cached) = cache.borrow().get(&(color, bg)) {
            return cached;
        }
        let result = compute_readable_color_on(color, bg);
        let mut map = cache.borrow_mut();
        if map.len() >= 512 {
            map.clear();
        }
        map.insert((color, bg), result);
        result
    })
}

fn compute_readable_color_on(color: u32, bg: u32) -> u32 {
    if contrast_ratio(color, bg) >= MIN_NAME_CONTRAST {
        return color;
    }
    // Move away from the background: toward white if the bg is dark, toward black
    // if it's light. A fixed 12-step ramp is finer than the eye distinguishes.
    let (target, fallback) = if luminance(bg) < 0.5 {
        (0xffffff, 0xffffff)
    } else {
        (0x000000, 0x000000)
    };
    for step in 1..=12 {
        let adj = blend(color, target, step as f32 / 12.0);
        if contrast_ratio(adj, bg) >= MIN_NAME_CONTRAST {
            return adj;
        }
    }
    fallback
}

/// Samples a gradient defined by `stops` (sorted by `at`, positions in `0..=1`) at
/// position `t`, linearly interpolating between the two surrounding stops. Returns
/// `None` if there are no stops. Clamps to the first/last stop outside their range.
pub(super) fn sample_gradient(stops: &[PaintStop], t: f32) -> Option<u32> {
    let first = stops.first()?;
    if t <= first.at {
        return Some(first.color);
    }
    let last = stops.last()?;
    if t >= last.at {
        return Some(last.color);
    }
    for pair in stops.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if t >= a.at && t <= b.at {
            let span = (b.at - a.at).max(f32::EPSILON);
            let frac = (t - a.at) / span;
            return Some(lerp_color(a.color, b.color, frac));
        }
    }
    Some(last.color)
}

/// Linearly interpolates each channel between two packed `0xRRGGBB` colors.
pub(super) fn lerp_color(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |sa: u32, sb: u32| {
        let (ca, cb) = ((sa & 0xff) as f32, (sb & 0xff) as f32);
        (ca + (cb - ca) * t).round().clamp(0.0, 255.0) as u32
    };
    (mix(a >> 16, b >> 16) << 16) | (mix(a >> 8, b >> 8) << 8) | mix(a, b)
}

#[cfg(test)]
mod tests {
    use super::{
        DARK, LIGHT, MIN_NAME_CONTRAST, contrast_ratio, lerp_color, readable_color_on,
        sample_gradient,
    };
    use bks_core::PaintStop;

    #[test]
    fn readable_color_lightens_only_dark_names() {
        let bg = DARK.chat_bg;
        // A bright name already clears the threshold and is returned unchanged.
        let bright = 0x9147ff;
        assert_eq!(readable_color_on(bright, bg), bright);
        // Pure black (a real Twitch name color) is too dark — it gets lightened
        // until it clears the contrast threshold against the chat background.
        let fixed = readable_color_on(0x000000, bg);
        assert_ne!(fixed, 0x000000);
        assert!(contrast_ratio(fixed, bg) >= MIN_NAME_CONTRAST);
        // A dark blue likewise becomes readable but isn't washed out to white.
        let dark_blue = readable_color_on(0x00008b, bg);
        assert!(contrast_ratio(dark_blue, bg) >= MIN_NAME_CONTRAST);
        assert_ne!(dark_blue, 0xffffff);
    }

    #[test]
    fn readable_color_darkens_bright_names_on_light_bg() {
        let bg = LIGHT.chat_bg;
        // A dark name already reads fine on white — returned unchanged.
        let dark = 0x111111;
        assert_eq!(readable_color_on(dark, bg), dark);
        // Pure white (or a near-white name) is invisible on white — it gets
        // darkened until it clears the threshold, not pushed to black needlessly.
        let fixed = readable_color_on(0xffffff, bg);
        assert_ne!(fixed, 0xffffff);
        assert!(contrast_ratio(fixed, bg) >= MIN_NAME_CONTRAST);
        // A bright yellow becomes readable on white.
        let yellow = readable_color_on(0xffff00, bg);
        assert!(contrast_ratio(yellow, bg) >= MIN_NAME_CONTRAST);
    }

    #[test]
    fn gradient_sampling_interpolates_between_stops() {
        let stops = vec![
            PaintStop {
                at: 0.0,
                color: 0x000000,
            },
            PaintStop {
                at: 1.0,
                color: 0xffffff,
            },
        ];
        // Endpoints return the stop colors exactly.
        assert_eq!(sample_gradient(&stops, 0.0), Some(0x000000));
        assert_eq!(sample_gradient(&stops, 1.0), Some(0xffffff));
        // Midpoint is mid-gray.
        assert_eq!(sample_gradient(&stops, 0.5), Some(0x808080));
        // Out-of-range clamps to the nearest stop.
        assert_eq!(sample_gradient(&stops, -1.0), Some(0x000000));
        assert_eq!(sample_gradient(&stops, 2.0), Some(0xffffff));
        // No stops → no color.
        assert_eq!(sample_gradient(&[], 0.5), None);
    }

    #[test]
    fn lerp_color_endpoints_and_mid() {
        assert_eq!(lerp_color(0xff0000, 0x0000ff, 0.0), 0xff0000);
        assert_eq!(lerp_color(0xff0000, 0x0000ff, 1.0), 0x0000ff);
        assert_eq!(lerp_color(0x000000, 0xffffff, 0.5), 0x808080);
    }

    #[test]
    fn semantic_and_platform_colors_stay_contrast_safe() {
        use super::Palette;
        use bks_core::Platform;

        assert_eq!(Palette::DARK.chat_bg, DARK.chat_bg);
        assert_eq!(Palette::LIGHT.chat_bg, LIGHT.chat_bg);

        // Selection alpha is softer on light backgrounds than dark backgrounds.
        assert!(Palette::DARK.selection_bg().a > Palette::LIGHT.selection_bg().a);
        assert!(Palette::DARK.selection_border().a > Palette::DARK.selection_bg().a);

        // Kick neon green keeps its vivid color on dark chrome and darkens for
        // contrast on light chrome.
        assert_eq!(
            Palette::DARK.platform_ring_color(Some(Platform::Kick)),
            Platform::Kick.color().to_u32()
        );
        let light_kick = Palette::LIGHT.platform_ring_color(Some(Platform::Kick));
        assert_ne!(light_kick, Platform::Kick.color().to_u32());
        assert!(contrast_ratio(light_kick, Palette::LIGHT.tab_bar_bg) >= MIN_NAME_CONTRAST);
        assert_eq!(
            Palette::DARK.platform_ring_color(None),
            Palette::DARK.offline_text
        );

        // Warning and activity accents pass minimum contrast against both
        // dark and light panel surfaces.
        for p in [Palette::DARK, Palette::LIGHT] {
            for color in [
                p.warning_color(),
                p.activity_treasure(),
                p.activity_success(),
                p.activity_charity(),
                p.activity_prediction(),
                p.prediction_outcome_color("PINK", 0),
                p.prediction_outcome_color("BLUE", 1),
            ] {
                assert!(
                    contrast_ratio(color, p.panel_bg) >= MIN_NAME_CONTRAST,
                    "color {color:#06x} failed contrast on panel_bg {:#06x}",
                    p.panel_bg
                );
            }
        }
    }
}
