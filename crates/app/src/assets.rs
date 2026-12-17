//! App asset source: serves our bundled images (Kick standard badges) and
//! delegates everything else to gpui-component's assets.
//!
//! GPUI's `img("some/path")` loads non-URL strings through the registered
//! [`AssetSource`]. Kick's standard badges (mod/vip/og/...) have no public CDN,
//! so we embed the images in the binary and serve them under `kick/badges/<type>.webp`.

use std::borrow::Cow;

use anyhow::Result;
use gpui::{AssetSource, SharedString};

/// Embedded Kick badge images, keyed by the path `img()` requests. The `type`
/// matches the `identity.badges[].type` Kick sends in chat events.
macro_rules! kick_badges {
    ($($name:literal),* $(,)?) => {
        &[$((
            concat!("kick/badges/", $name, ".webp"),
            include_bytes!(concat!("../assets/kick/badges/", $name, ".webp")).as_slice(),
        )),*]
    };
}

/// The Twitch platform icon, bundled as a small raster. We do NOT use the remote
/// Twitch-logo SVG: gpui's `img()` SVG path rasterizes an SVG at its *intrinsic*
/// document size × 2 (here 2400×2800 → 4800×5600 = ~105 MB decoded for a 16px icon!),
/// and never frees it. A 64px PNG is ~14 KB decoded.
const TWITCH_ICON: (&str, &[u8]) = (
    "twitch/twitch.png",
    include_bytes!("../assets/twitch/twitch.png"),
);

/// The Kick platform icon, a small bundled raster (a bold green "K"). Same
/// reasoning as [`TWITCH_ICON`]: bundle a small PNG, never the Kick logo SVG.
const KICK_ICON: (&str, &[u8]) = ("kick/kick.png", include_bytes!("../assets/kick/kick.png"));

/// The YouTube platform icon, a small bundled raster (red rounded rect + white
/// play triangle). Same reasoning as [`TWITCH_ICON`]: bundle a small PNG.
const YOUTUBE_ICON: (&str, &[u8]) = (
    "youtube/youtube.png",
    include_bytes!("../assets/youtube/youtube.png"),
);

const TIKTOK_ICON: (&str, &[u8]) = (
    "tiktok/tiktok.svg",
    include_bytes!("../assets/tiktok/tiktok.svg"),
);

/// Bundled lucide icons the kit doesn't ship (same ISC icon set), served next
/// to the kit's own `icons/` so both come from matching vector art:
/// `bell-off` (the muted-mention chip toggle) and the moderation-button set.
macro_rules! app_icons {
    ($($name:literal),* $(,)?) => {
        &[$((
            concat!("icons/", $name, ".svg"),
            include_bytes!(concat!("../assets/icons/", $name, ".svg")).as_slice(),
        )),*]
    };
}

const APP_ICONS: &[(&str, &[u8])] = app_icons![
    "bell-off",
    "ban",
    "clock",
    "timer",
    "hourglass",
    "alarm-clock",
    "trash-2",
    "circle-alert",
    "circle-help",
    "octagon-alert",
    "pin",
    "reply",
    "message-square-off",
];

/// Mod-button icon names the settings editor offers and `render` resolves:
/// short name → the SVG asset path (ours or the kit's). A [`ModButton::icon`]
/// matching a name here draws the vector icon; anything else draws as text.
/// One icon per mod action — ban / timeout / delete / warn / pin, plus
/// monitor + restrict for when those commands exist — with extra timeout and
/// warn variants so several buttons of the same kind (e.g. 10m vs 1h timeouts)
/// stay distinguishable. `clock`/`trash` keep their lucide names because
/// seeded default buttons in saved settings reference them.
pub const MOD_ICONS: &[(&str, &str)] = &[
    ("ban", "icons/ban.svg"),
    ("clock", "icons/clock.svg"),
    ("timer", "icons/timer.svg"),
    ("hourglass", "icons/hourglass.svg"),
    ("alarm", "icons/alarm-clock.svg"),
    ("trash", "icons/trash-2.svg"),
    // Kit-shipped SVG.
    ("warn", "icons/triangle-alert.svg"),
    ("warn-circle", "icons/circle-alert.svg"),
    ("warn-octagon", "icons/octagon-alert.svg"),
    ("pin", "icons/pin.svg"),
    // Kit-shipped SVG.
    ("monitor", "icons/eye.svg"),
    ("restrict", "icons/message-square-off.svg"),
];

/// The SVG asset path for a mod-button icon name, `None` when `name` isn't a
/// known icon (the button face renders the name as text/emoji instead).
pub fn mod_icon_path(name: &str) -> Option<&'static str> {
    MOD_ICONS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, path)| *path)
}

const KICK_BADGES: &[(&str, &[u8])] = kick_badges![
    "bot",
    "broadcaster",
    "founder",
    "moderator",
    "og",
    "sidekick",
    "staff",
    "sub_gifter",
    "subscriber",
    "trainwreckstv",
    "verified",
    "vip",
];

/// Serves bundled app assets, delegating unknown paths to gpui-component.
pub struct Assets;

/// Exact lookup for bundled images served over the local overlay HTTP server.
/// Returns `(bytes, content_type)` for platform logos and Kick standard badges;
/// rejects any unknown path.
pub fn bundled_image(path: &str) -> Option<(&'static [u8], &'static str)> {
    if path == TWITCH_ICON.0 {
        return Some((TWITCH_ICON.1, "image/png"));
    }
    if path == KICK_ICON.0 {
        return Some((KICK_ICON.1, "image/png"));
    }
    if path == YOUTUBE_ICON.0 {
        return Some((YOUTUBE_ICON.1, "image/png"));
    }
    if path == TIKTOK_ICON.0 {
        return Some((TIKTOK_ICON.1, "image/svg+xml"));
    }
    KICK_BADGES
        .iter()
        .find(|(p, _)| *p == path)
        .map(|(_, bytes)| (*bytes, "image/webp"))
}

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if path == TWITCH_ICON.0 {
            return Ok(Some(Cow::Borrowed(TWITCH_ICON.1)));
        }
        if path == KICK_ICON.0 {
            return Ok(Some(Cow::Borrowed(KICK_ICON.1)));
        }
        if path == YOUTUBE_ICON.0 {
            return Ok(Some(Cow::Borrowed(YOUTUBE_ICON.1)));
        }
        if path == TIKTOK_ICON.0 {
            return Ok(Some(Cow::Borrowed(TIKTOK_ICON.1)));
        }
        if let Some((_, bytes)) = APP_ICONS.iter().find(|(p, _)| *p == path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        if let Some((_, bytes)) = KICK_BADGES.iter().find(|(p, _)| *p == path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        gpui_kit_assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        gpui_kit_assets::Assets.list(path)
    }
}

/// The asset path for a Kick badge `type`, or `None` if we don't bundle one.
/// Runs per badge per Kick message, so it compares slices instead of building a
/// candidate `String` per bundled badge.
pub fn kick_badge_path(badge_type: &str) -> Option<&'static str> {
    KICK_BADGES.iter().map(|(p, _)| *p).find(|p| {
        p.strip_prefix("kick/badges/")
            .and_then(|rest| rest.strip_suffix(".webp"))
            == Some(badge_type)
    })
}

/// Asset path served by [`Assets`] for a platform's logo, or `None` if a
/// platform falls back to [`platform_glyph`].
pub fn platform_icon_url(platform: bks_core::Platform) -> Option<&'static str> {
    match platform {
        bks_core::Platform::Twitch => Some("twitch/twitch.png"),
        bks_core::Platform::Kick => Some("kick/kick.png"),
        bks_core::Platform::YouTube => Some("youtube/youtube.png"),
        bks_core::Platform::TikTok => Some("tiktok/tiktok.svg"),
    }
}

/// Optical display size `(w, h)` for a platform logo at a `nominal` square icon
/// size so differently-proportioned logos share balanced visual mass.
pub fn platform_icon_size(platform: bks_core::Platform, nominal: f32) -> (f32, f32) {
    match platform {
        bks_core::Platform::Twitch => (nominal * 55.0 / 64.0, nominal),
        bks_core::Platform::Kick => (nominal * 0.92, nominal * 0.92),
        bks_core::Platform::YouTube => {
            let h = nominal * 0.84;
            (h * 57.0 / 41.0, h)
        }
        _ => (nominal, nominal),
    }
}

/// Fixed slot width chat rows reserve for platform logos so timestamps start at
/// the same horizontal offset across platforms.
pub fn platform_icon_slot_width(nominal: f32) -> f32 {
    static FACTOR: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    nominal
        * FACTOR.get_or_init(|| {
            [
                bks_core::Platform::Twitch,
                bks_core::Platform::Kick,
                bks_core::Platform::YouTube,
                bks_core::Platform::TikTok,
            ]
            .into_iter()
            .map(|p| platform_icon_size(p, 1.0).0)
            .fold(0.0, f32::max)
        })
}

/// Fallback single-character glyph when a platform has no logo asset.
pub fn platform_glyph(platform: bks_core::Platform) -> &'static str {
    match platform {
        bks_core::Platform::Twitch => "T",
        bks_core::Platform::Kick => "K",
        bks_core::Platform::YouTube => "Y",
        bks_core::Platform::TikTok => "♪",
    }
}
