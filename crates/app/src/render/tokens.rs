//! Shared row geometry, badge/emote/name/word/link token builders, and
//! optional-selection rendering helpers used by message, event, and notice rows.

use std::borrow::Cow;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use bks_core::{
    Badge, Color, Emote, Message, MessageElement, NamePaint, PaintKind, PaintStop, Platform,
};
use gpui::prelude::*;
use gpui::{
    AnyView, App, FontWeight, MouseButton, SharedString, StyledText, Window, div, img, px, rgb,
};
use gpui_component::{WindowExt, h_flex, tooltip::Tooltip, v_flex};

use super::palette::{Palette, blend, sample_gradient};
use crate::animated_img::animated_img;
use crate::selectable::{SelectableImage, SelectableText, Selection};

/// Longest URL shown verbatim in the confirmation dialog before truncation.
const URL_PREVIEW_CHARS: usize = 120;

/// Opens a confirmation dialog before navigating to `url`; the browser only
/// opens if the user confirms. Guards against accidental or malicious links.
pub(super) fn confirm_open_url(url: String, window: &mut Window, cx: &mut App) {
    let mut shown: String = url.chars().take(URL_PREVIEW_CHARS).collect();
    if url.chars().count() > URL_PREVIEW_CHARS {
        shown.push('…');
    }
    // Scheme-less links (`www.x.com`, linkified from chat) must not reach the OS
    // raw: ShellExecute treats a bare string as a file path, not a URL, so the
    // open silently fails (and a crafted string shouldn't get that ambiguity).
    let target = if url.contains("://") {
        url
    } else {
        format!("https://{url}")
    };
    window.open_alert_dialog(cx, move |alert, _, _| {
        let target = target.clone();
        alert
            .confirm()
            .title("Open link?")
            .description(shown.clone())
            .on_ok(move |_, _, cx| {
                cx.open_url(&target);
                true
            })
    });
}

/// Per-minute local calendar date + `%H:%M` label cache. Hundreds of visible
/// messages in a chat log fall into a handful of UTC minutes, so caching avoids
/// repeated `tzset`/local-time lookups and `String` formatting on 50fps ticks.
pub(crate) fn local_date_and_hhmm(
    ts: chrono::DateTime<chrono::Utc>,
) -> (chrono::NaiveDate, SharedString) {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    struct MinuteCache {
        entries: HashMap<i64, (chrono::NaiveDate, SharedString)>,
        last_offset_check: Instant,
        last_offset_secs: i32,
    }

    thread_local! {
        static CACHE: RefCell<MinuteCache> = RefCell::new(MinuteCache {
            entries: HashMap::new(),
            last_offset_check: Instant::now(),
            last_offset_secs: chrono::Local::now().offset().local_minus_utc(),
        });
    }

    let minute = ts.timestamp().div_euclid(60);
    CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if cache.last_offset_check.elapsed() >= Duration::from_secs(30) {
            cache.last_offset_check = Instant::now();
            let offset_secs = chrono::Local::now().offset().local_minus_utc();
            if offset_secs != cache.last_offset_secs {
                cache.last_offset_secs = offset_secs;
                cache.entries.clear();
            }
        }
        if let Some(hit) = cache.entries.get(&minute) {
            return hit.clone();
        }
        if cache.entries.len() >= 512 {
            cache.entries.clear();
        }
        let local = ts.with_timezone(&chrono::Local);
        let val = (
            local.date_naive(),
            SharedString::from(local.format("%H:%M").to_string()),
        );
        cache.entries.insert(minute, val.clone());
        val
    })
}

pub(crate) fn format_local_hhmm(ts: chrono::DateTime<chrono::Utc>) -> SharedString {
    local_date_and_hhmm(ts).1
}

/// A stable `u64` derived from a string, for deriving per-row element ids where
/// no message id exists (event rows). Same input → same id across re-renders, so
/// GPUI keeps advancing an emote's animation frames.
pub(super) fn stable_id(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// The font size the sizes below were tuned against; everything scales relative
/// to the user's chosen size so emotes/icons/badges/timestamps stay proportional
/// (a smaller font gives a compact row, not big icons next to small text).
const BASELINE_FONT: f32 = 18.0;
const EMOTE_HEIGHT: f32 = 26.0;
const PLATFORM_ICON_SIZE: f32 = 16.0;
const BADGE_SIZE: f32 = 18.0;
/// A GIF in a chat line, on its own line under the name (Twitch-web style).
const GIF_HEIGHT: f32 = 120.0;
const GIF_MAX_WIDTH: f32 = 240.0;
/// A GIF in a compact preview (reply bar / thread lines).
const GIF_PREVIEW_HEIGHT: f32 = 80.0;
const GIF_PREVIEW_MAX_WIDTH: f32 = 160.0;

/// Extra leading added to the line box on top of the font's ascent + descent, as
/// a fraction of the font size. The row body applies the resulting line height to
/// every text token via `.line_height()`, overriding gpui's 1.618 default so
/// wrapped lines within a message sit tight (see `Scale::new`).
const LINE_LEADING: f32 = 0.1;

/// Fallback line-height factor used before the font's real metrics have been
/// published (a touch above 1.0, close to a typical UI font's metrics height).
const LINE_HEIGHT_FALLBACK: f32 = 1.35;

/// Vertical metrics of the active UI font, as per-em ratios ×1000 (atomics so
/// the render path reads them lock-free — same process-wide pattern as
/// [`super::palette::palette`]). Published by `main.rs::apply_font` at launch and
/// on every font change; the defaults are Segoe UI's metrics in case anything
/// renders before the first publish.
static FONT_ASCENT: AtomicU32 = AtomicU32::new(1079);
static FONT_DESCENT: AtomicU32 = AtomicU32::new(252);
static FONT_CAP_HEIGHT: AtomicU32 = AtomicU32::new(700);

/// Publishes the active font's vertical metrics (per-em ratios) for row layout.
/// `gpui`'s `FontMetrics::descent` is negative on Windows (DirectWrite), while
/// shaped line layouts report positive descent — take `.abs()` so `FONT_DESCENT`
/// never saturates to `0` when stored as `u32`.
/// A missing cap height (not every font carries one) falls back to a typical
/// 0.7 em.
pub fn set_font_metrics(ascent: f32, descent: f32, cap_height: f32) {
    let store =
        |slot: &AtomicU32, v: f32| slot.store((v * 1000.0).round() as u32, Ordering::Relaxed);
    store(&FONT_ASCENT, ascent.abs());
    store(&FONT_DESCENT, descent.abs());
    store(
        &FONT_CAP_HEIGHT,
        if cap_height > 0.0 { cap_height } else { 0.7 },
    );
}

fn font_metric(slot: &AtomicU32) -> f32 {
    slot.load(Ordering::Relaxed) as f32 / 1000.0
}

/// All sizes for one row, derived from the active chat font size.
#[derive(Clone, Copy)]
pub(super) struct Scale {
    pub(super) font: f32,
    pub(super) emote: f32,
    pub(super) icon: f32,
    pub(super) badge: f32,
    /// Secondary text (system notices, hover chips), kept a touch smaller.
    pub(super) small: f32,
    /// One text line box's height (gpui rounds it to whole pixels). Prefix items
    /// (icon/time/badges) sit in a box of this exact height so they share the
    /// text tokens' box top and line up with the body text.
    pub(super) line: f32,
    /// The text baseline's offset from a line box's top: half-leading + ascent,
    /// exactly how gpui positions a shaped line inside its box (`line.rs::paint`).
    pub(super) baseline: f32,
    /// Cap height at the full font size — how far digits/capitals reach above
    /// the baseline. Their band's middle is the text's optical center.
    pub(super) cap: f32,
}

impl Scale {
    pub(super) fn new(font_size: f32) -> Self {
        let factor = font_size / BASELINE_FONT;
        let ascent = font_metric(&FONT_ASCENT) * font_size;
        let descent = font_metric(&FONT_DESCENT) * font_size;
        let metrics_line = ascent + descent + font_size * LINE_LEADING;
        let line = if metrics_line > 0.0 {
            metrics_line.round()
        } else {
            (font_size * LINE_HEIGHT_FALLBACK).round()
        };
        Self {
            font: font_size,
            emote: EMOTE_HEIGHT * factor,
            icon: PLATFORM_ICON_SIZE * factor,
            badge: BADGE_SIZE * factor,
            small: font_size * 0.72,
            line,
            baseline: (line - ascent - descent) / 2.0 + ascent,
            cap: font_metric(&FONT_CAP_HEIGHT) * font_size,
        }
    }
}

/// Places a text prefix item (the timestamp, a glyph badge) in a box exactly one
/// text line tall. Full-size text fills the box, so it shares the body text's
/// baseline with no nudging; images go through [`image_line_box`] instead.
pub(super) fn line_box(scale: Scale) -> gpui::Div {
    h_flex().h(px(scale.line)).items_center()
}

/// Places a prefix image (platform icon / badge) of height `image_h` in a
/// one-line-tall box with its center on the text's *optical* center — the
/// middle of the cap band (baseline − cap/2), where digits and capitals center.
pub(super) fn image_line_box(scale: Scale, image_h: f32) -> gpui::Div {
    let top = (scale.baseline - (scale.cap + image_h) / 2.0)
        .floor()
        .max(0.0);
    h_flex().h(px(scale.line)).items_start().pt(px(top))
}

/// The platform indicator shown before each message, already in its line box:
/// the platform's real logo when it has one
/// ([`crate::assets::platform_icon_url`]), otherwise a brand-colored glyph.
/// Sized from the row's [`Scale`] so it tracks the font.
pub(super) fn platform_badge(platform: Platform, scale: Scale) -> gpui::Div {
    let slot = px(crate::assets::platform_icon_slot_width(scale.icon));
    match crate::assets::platform_icon_url(platform) {
        Some(url) => {
            let (w, h) = crate::assets::platform_icon_size(platform, scale.icon);
            image_line_box(scale, h).w(slot).justify_center().child(
                img(SharedString::from(url))
                    .id(SharedString::from(platform.label()))
                    .h(px(h))
                    .w(px(w)),
            )
        }
        None => line_box(scale).w(slot).justify_center().child(
            div()
                .rounded_sm()
                .text_size(px(scale.small))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(platform.color().to_u32()))
                .child(SharedString::from(crate::assets::platform_glyph(platform))),
        ),
    }
}

/// A compact brand pill (`SL` / `SE`) occupying the exact same fixed-width slot
/// as [`platform_badge`] so donation rows align cleanly with Twitch/Kick/YouTube
/// event rows in both the Events panel and the chat log.
pub(super) fn donation_provider_badge(
    provider: bks_platform::DonationProvider,
    scale: Scale,
    p: Palette,
) -> gpui::Div {
    let slot = px(crate::assets::platform_icon_slot_width(scale.icon));
    let accent = provider.accent_color();
    let badge_h = (scale.icon * 1.08).round().max(14.0).min(scale.line - 2.0);
    let badge_font = (scale.icon * 0.56).round().clamp(8.0, 12.0);
    image_line_box(scale, badge_h)
        .w(slot)
        .justify_center()
        .child(
            div()
                .w(slot)
                .h(px(badge_h))
                .pb(px(1.0))
                .rounded_sm()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgb(blend(accent, p.chat_bg, 0.80)))
                .border_1()
                .border_color(rgb(blend(accent, p.chat_bg, 0.35)))
                .text_size(px(badge_font))
                .line_height(px(badge_font))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(accent))
                .child(SharedString::from(provider.short_tag())),
        )
}

/// The shared-chat source channel's avatar (Twitch shared chat relays messages
/// from the other channels in the session), round and badge-sized like
/// twitch.tv's. Hovering names the channel. Before the lookup resolves (or if it
/// failed) a neutral dot holds the slot so the row still reads as relayed.
pub(super) fn source_badge(
    source: Option<&Arc<bks_twitch::SharedSource>>,
    id: impl Into<gpui::ElementId>,
    scale: Scale,
    p: Palette,
) -> gpui::AnyElement {
    let size = px(scale.badge);
    let icon_url = source.map_or("", |s| s.icon_url.as_str());
    let icon = if icon_url.is_empty() {
        div()
            .size(size)
            .rounded_full()
            .bg(rgb(p.timestamp))
            .into_any_element()
    } else {
        img(SharedString::from(icon_url.to_string()))
            .size(size)
            .rounded_full()
            .into_any_element()
    };
    let source_for_tip = source.cloned();
    image_line_box(scale, scale.badge)
        .id(id)
        .mr_1()
        .tooltip(move |window, cx| {
            let tip = match source_for_tip.as_deref().map(|s| s.name.as_str()) {
                Some(name) if !name.is_empty() => {
                    SharedString::from(format!("Sent from {name}'s chat"))
                }
                _ => SharedString::new_static("Sent from another channel (shared chat)"),
            };
            Tooltip::new(tip).build(window, cx)
        })
        .child(icon)
        .into_any_element()
}

/// A full-width, zero-height flex item: inside a `flex_wrap` row it forces the
/// following tokens onto a new line.
fn line_break() -> gpui::AnyElement {
    div().w_full().h_0().into_any_element()
}

pub(super) fn gif_image(
    id: impl Into<gpui::ElementId>,
    url: &str,
    height: f32,
    max_width: f32,
) -> impl IntoElement {
    // Reserve the full box before loading so the virtualized row keeps its height.
    div()
        .flex()
        .flex_none()
        .w(px(max_width))
        .h(px(height))
        .my_0p5()
        .items_center()
        .justify_start()
        .child(animated_img(id, url.to_string(), px(height)).max_w(px(max_width)))
}

/// Cancels an inherited strikethrough on a row-embedded control: a struck
/// row's `line_through` cascades into every text child, and a child refinement
/// can't *unset* it (refine only copies `Some` values) — but a zero-thickness
/// override draws nothing. Buttons stay readable on banned/deleted rows.
pub(super) fn no_strike<E: gpui::Styled>(mut el: E) -> E {
    el.text_style().strikethrough = Some(gpui::StrikethroughStyle {
        thickness: px(0.),
        ..Default::default()
    });
    el
}

/// Height of the large emote/badge preview image shown at the top of a hover
/// tooltip. Fixed (not font-scaled) — it's a popover, not a row item.
pub(super) const TOOLTIP_PREVIEW_HEIGHT: f32 = 72.0;
pub(super) const TOOLTIP_BADGE_PREVIEW_HEIGHT: f32 = 36.0;

/// The hover text for an emote: its name, then "<provider>
/// Emote", then "By: <author>" when known. Lines are omitted when their fact is
/// missing (e.g. native emotes have no author).
pub(super) fn emote_tooltip_text(emote: &Emote) -> String {
    use std::fmt::Write;
    let extra = usize::from(!emote.tooltip.provider.is_empty()) * 16
        + emote.tooltip.author.as_ref().map_or(0, |a| a.len() + 6);
    let mut out = String::with_capacity(emote.name.len() + extra);
    out.push_str(&emote.name);
    if !emote.tooltip.provider.is_empty() {
        let _ = write!(out, "\n{} Emote", emote.tooltip.provider);
    }
    if let Some(author) = &emote.tooltip.author {
        let _ = write!(out, "\nBy: {author}");
    }
    out
}

/// Builds a hover tooltip view: a large preview image of `image_url` above
/// `text` (one or more lines). Used for both emotes and badges; `preview_height`
/// sizes the image.
pub(super) fn image_tooltip(
    image_url: SharedString,
    text: SharedString,
    preview_height: f32,
    window: &mut Window,
    cx: &mut App,
) -> AnyView {
    Tooltip::element(move |_, _| {
        v_flex()
            .gap_1()
            .items_center()
            .child(animated_img(
                SharedString::from(format!("tip:{image_url}")),
                image_url.clone(),
                px(preview_height),
            ))
            .child(text.clone())
    })
    .build(window, cx)
}

/// Opacity applied to a removed (banned/timed-out/deleted) message.
pub(super) const STRUCK_OPACITY: f32 = 0.45;

/// A word longer than this (chars) is allowed to wrap mid-word so it can't
/// overflow the row; shorter words keep their width and wrap only between words.
pub(super) const LONG_WORD_CHARS: usize = 24;

/// Opacity for backfilled chat-history rows, so they read as older than live chat.
pub(crate) const HISTORY_OPACITY: f32 = 0.6;

/// Negative right margin (px) applied to each word token that ends in whitespace,
/// to tighten the visible inter-word gap.
pub(super) const WORD_TIGHTEN: f32 = 1.0;

/// Horizontal padding a highlighted row's tinted pill gets (`px_2`, 8px).
pub(super) const HIGHLIGHT_INSET: f32 = 8.0;

/// Weight for author names and @mentions. Chatterino's default username weight
/// is DemiBold (OpenType 600), not full Bold.
pub(super) const NAME_WEIGHT: FontWeight = FontWeight::SEMIBOLD;

/// Per-message element-id namespaces.
pub(super) struct RowIds {
    pub(super) base: SharedString,
}

const KIND_TOKEN: usize = 0;
const KIND_BADGE: usize = 1 << (usize::BITS - 4);
const KIND_EMOTE: usize = 2 << (usize::BITS - 4);
const KIND_PIN: usize = 3 << (usize::BITS - 4);
const KIND_REPLY: usize = 4 << (usize::BITS - 4);
const KIND_MOD: usize = 5 << (usize::BITS - 4);
const KIND_SOURCE: usize = 6 << (usize::BITS - 4);

impl RowIds {
    pub(super) fn new(base: impl Into<SharedString>) -> Self {
        Self { base: base.into() }
    }

    fn keyed(&self, kind: usize, index: usize) -> (SharedString, usize) {
        (self.base.clone(), kind | index)
    }

    pub(super) fn token(&self, index: usize) -> (SharedString, usize) {
        self.keyed(KIND_TOKEN, index)
    }

    pub(super) fn badge(&self, index: usize) -> (SharedString, usize) {
        self.keyed(KIND_BADGE, index)
    }

    pub(super) fn emote(&self, index: usize) -> (SharedString, usize) {
        self.keyed(KIND_EMOTE, index)
    }

    pub(super) fn pin(&self) -> (SharedString, usize) {
        self.keyed(KIND_PIN, 0)
    }

    pub(super) fn mod_button(&self, index: usize) -> (SharedString, usize) {
        self.keyed(KIND_MOD, index)
    }

    pub(super) fn reply(&self) -> (SharedString, usize) {
        self.keyed(KIND_REPLY, 0)
    }

    pub(super) fn source(&self) -> (SharedString, usize) {
        self.keyed(KIND_SOURCE, 0)
    }

    /// Stable hover id for a link within this row — keyed by the row's stable
    /// base id + URL rather than shifting document ordinals.
    pub(super) fn link_hover_id(&self, url: &str) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.base.hash(&mut hasher);
        url.hash(&mut hasher);
        hasher.finish()
    }
}

/// The per-row context threaded through token builders: the row's stable ids,
/// optional drag-select state (`None` emits plain `StyledText`/images without
/// `SelectableText`/`SelectableImage` wrappers or token registration), and the
/// active palette.
pub(super) struct RenderCtx<'a> {
    pub(super) ids: &'a RowIds,
    pub(super) selection: Option<&'a Selection>,
    pub(super) palette: Palette,
}

// ---------------------------------------------------------------------------
// Public callback aliases & shared delegate trait
// ---------------------------------------------------------------------------

/// A callback run when a chatter's name is clicked (a plain click, not the end of
/// a drag-select).
pub type NameClick = Box<dyn Fn(&mut Window, &mut App)>;

/// A callback run when a row's author name is *right*-clicked: inserts `@name ` into
/// the composer and switches the send target to their platform.
pub type NameRightClick = Box<dyn Fn(&mut Window, &mut App)>;

/// A callback run when the cursor enters/leaves a link piece, so the view can
/// re-render (the whole link's underline depends on shared hover state).
pub type LinkHover = Rc<dyn Fn(&mut App)>;

/// A callback run when the cursor enters (`true`) or leaves (`false`) a link,
/// with the link's URL and the pointer position — drives the hover link-preview.
pub type LinkPreviewHover =
    Rc<dyn Fn(&str, bool, gpui::Point<gpui::Pixels>, &mut Window, &mut App)>;

/// A callback run when an emote in a message is clicked: opens an info popup.
pub type EmoteClick = Rc<dyn Fn(&Emote, gpui::Point<gpui::Pixels>, &mut Window, &mut App)>;

/// A callback run when a 7TV emote *link* in chat text is clicked.
pub type SeventvLinkClick = Rc<dyn Fn(&str, gpui::Point<gpui::Pixels>, &mut Window, &mut App)>;

/// A callback run when an `@name` mention in a message body is clicked.
pub type MentionClick = Rc<dyn Fn(&str, &mut Window, &mut App)>;

/// A callback run when a row's reply button is clicked.
pub type ReplyClick = Rc<dyn Fn(&mut Window, &mut App)>;

/// A callback run when a row's pin button is clicked.
pub type PinClick = Rc<dyn Fn(&mut Window, &mut App)>;

/// A callback run when a reply's "↪ replying to" context line is clicked.
pub type ThreadClick = Rc<dyn Fn(gpui::Point<gpui::Pixels>, &mut Window, &mut App)>;

/// A callback run when one of a row's moderation buttons is clicked.
pub type ModClick = Rc<dyn Fn(&str, &mut Window, &mut App)>;

/// A held AutoMod row's Allow/Deny click: `(message_id, allow)`.
pub type AutoModClick = Rc<dyn Fn(&str, bool, &mut Window, &mut App)>;

/// Shared per-render callback dispatcher implemented once per `LogView::render`
/// (in one `Rc<dyn RowDelegate>`) to avoid allocating up to ~8 heap closures and
/// cloning `msg.id` repeatedly on every visible chat row.
pub trait RowDelegate {
    fn on_name_click(&self, platform: Platform, msg_id: &str, window: &mut Window, cx: &mut App);
    fn on_name_right_click(
        &self,
        platform: Platform,
        display_name: &str,
        window: &mut Window,
        cx: &mut App,
    );
    fn on_mention_click(&self, platform: Platform, login: &str, window: &mut Window, cx: &mut App);
    fn on_link_hover(&self, cx: &mut App);
    fn on_link_preview_hover(
        &self,
        url: &str,
        entered: bool,
        pos: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut App,
    );
    fn on_emote_click(
        &self,
        emote: &Emote,
        pos: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut App,
    );
    fn on_seventv_link_click(
        &self,
        id: &str,
        pos: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut App,
    );
    fn on_reply_click(&self, platform: Platform, msg_id: &str, window: &mut Window, cx: &mut App);
    fn on_thread_click(
        &self,
        msg_id: &str,
        pos: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut App,
    );
    fn on_pin_click(&self, platform: Platform, msg_id: &str, window: &mut Window, cx: &mut App);
    fn on_mod_click(
        &self,
        platform: Platform,
        msg_id: &str,
        command: &str,
        window: &mut Window,
        cx: &mut App,
    );
}

// ---------------------------------------------------------------------------
// Internal zero-closure dispatch enums for shared delegate vs legacy callbacks
// ---------------------------------------------------------------------------

pub(super) enum NameClickAction {
    Callback(NameClick),
    Delegated {
        delegate: Rc<dyn RowDelegate>,
        platform: Platform,
        msg_id: SharedString,
    },
    Mention {
        cb: MentionClick,
        login: SharedString,
    },
}

impl NameClickAction {
    fn invoke(&self, window: &mut Window, cx: &mut App) {
        match self {
            Self::Callback(cb) => cb(window, cx),
            Self::Delegated {
                delegate,
                platform,
                msg_id,
            } => delegate.on_name_click(*platform, msg_id, window, cx),
            Self::Mention { cb, login } => cb(login, window, cx),
        }
    }
}

pub(super) enum NameRightClickAction {
    Callback(NameRightClick),
    Delegated {
        delegate: Rc<dyn RowDelegate>,
        platform: Platform,
        display_name: SharedString,
    },
}

impl NameRightClickAction {
    fn invoke(&self, window: &mut Window, cx: &mut App) {
        match self {
            Self::Callback(cb) => cb(window, cx),
            Self::Delegated {
                delegate,
                platform,
                display_name,
            } => delegate.on_name_right_click(*platform, display_name, window, cx),
        }
    }
}

#[derive(Clone)]
pub(super) enum MentionClickAction {
    Callback(MentionClick),
    Delegated {
        delegate: Rc<dyn RowDelegate>,
        platform: Platform,
    },
}

impl MentionClickAction {
    fn invoke(&self, login: &str, window: &mut Window, cx: &mut App) {
        match self {
            Self::Callback(cb) => cb(login, window, cx),
            Self::Delegated { delegate, platform } => {
                delegate.on_mention_click(*platform, login, window, cx)
            }
        }
    }
}

#[derive(Clone)]
pub(super) enum LinkHoverAction {
    Callback(LinkHover),
    Delegated(Rc<dyn RowDelegate>),
}

impl LinkHoverAction {
    fn invoke(&self, cx: &mut App) {
        match self {
            Self::Callback(cb) => cb(cx),
            Self::Delegated(d) => d.on_link_hover(cx),
        }
    }
}

#[derive(Clone)]
pub(super) enum LinkPreviewHoverAction {
    Callback(LinkPreviewHover),
    Delegated(Rc<dyn RowDelegate>),
}

impl LinkPreviewHoverAction {
    fn invoke(
        &self,
        url: &str,
        entered: bool,
        pos: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) {
        match self {
            Self::Callback(cb) => cb(url, entered, pos, window, cx),
            Self::Delegated(d) => d.on_link_preview_hover(url, entered, pos, window, cx),
        }
    }
}

#[derive(Clone)]
pub(super) enum EmoteClickAction {
    Callback(EmoteClick),
    Delegated(Rc<dyn RowDelegate>),
}

impl EmoteClickAction {
    fn invoke(
        &self,
        emote: &Emote,
        pos: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) {
        match self {
            Self::Callback(cb) => cb(emote, pos, window, cx),
            Self::Delegated(d) => d.on_emote_click(emote, pos, window, cx),
        }
    }
}

#[derive(Clone)]
pub(super) enum SeventvLinkClickAction {
    Callback(SeventvLinkClick),
    Delegated(Rc<dyn RowDelegate>),
}

impl SeventvLinkClickAction {
    fn invoke(&self, id: &str, pos: gpui::Point<gpui::Pixels>, window: &mut Window, cx: &mut App) {
        match self {
            Self::Callback(cb) => cb(id, pos, window, cx),
            Self::Delegated(d) => d.on_seventv_link_click(id, pos, window, cx),
        }
    }
}

/// Token-level handlers passed to [`push_message_elements`].
#[derive(Default)]
pub(super) struct ElementHandlers {
    pub(super) mention_click: Option<MentionClickAction>,
    pub(super) link_hover: Option<LinkHoverAction>,
    pub(super) link_preview_hover: Option<LinkPreviewHoverAction>,
    pub(super) emote_click: Option<EmoteClickAction>,
    pub(super) seventv_link_click: Option<SeventvLinkClickAction>,
}

// ---------------------------------------------------------------------------
// Cosmetics & badge resolution
// ---------------------------------------------------------------------------

/// Returns resolved 7TV paint from cosmetics (author no longer stores paint inline).
pub(super) fn resolved_paint(cosmetics: Option<&bks_emotes::Cosmetics>) -> Option<&NamePaint> {
    cosmetics.and_then(|c| c.paint.as_ref())
}

/// Prepend the resolved badge unless its ID is already in `badges`, preserving
/// `Arc<Badge>` handles so tooltip closures clone only a refcount on render.
fn resolved_badge_arcs<'a>(
    badges: &'a [Arc<Badge>],
    cosmetics: Option<&'a bks_emotes::Cosmetics>,
) -> impl Iterator<Item = &'a Arc<Badge>> {
    cosmetics
        .and_then(|c| c.badge.as_ref())
        .filter(|badge| !badges.iter().any(|existing| existing.id == badge.id))
        .into_iter()
        .chain(badges.iter())
}

/// Prepend the resolved badge unless its ID is already in `badges`.
pub(super) fn resolved_badges_slice<'a>(
    badges: &'a [Arc<Badge>],
    cosmetics: Option<&'a bks_emotes::Cosmetics>,
) -> impl Iterator<Item = &'a Badge> {
    resolved_badge_arcs(badges, cosmetics).map(Arc::as_ref)
}

#[cfg(test)]
fn resolved_badges<'a>(
    author: &'a bks_core::Author,
    cosmetics: Option<&'a bks_emotes::Cosmetics>,
) -> impl Iterator<Item = &'a Badge> {
    resolved_badges_slice(&author.badges, cosmetics)
}

/// Resolves a message's author badges (handling shared-chat relayed badges
/// plus any 7TV cosmetic badge) without constructing GPUI elements.
pub(crate) fn resolved_author_badges(
    msg: &Message,
    cosmetics: Option<&bks_emotes::Cosmetics>,
) -> Vec<Badge> {
    let relayed_badges = msg.source.as_ref().map(|source| {
        bks_twitch::shared_source(&source.id)
            .map(|s| s.resolve_badges(&msg.author.badges))
            .unwrap_or_default()
    });
    let badge_slice: &[Arc<Badge>] = relayed_badges.as_deref().unwrap_or(&msg.author.badges);
    resolved_badges_slice(badge_slice, cosmetics)
        .cloned()
        .collect()
}

/// Resolves a message's shared-chat source (if relayed) and builds its author
/// badge elements. Shared by full chat rows and attached event message lines.
pub(super) fn author_badge_elements(
    msg: &Message,
    cosmetics: Option<&bks_emotes::Cosmetics>,
    ids: &RowIds,
    scale: Scale,
) -> (Option<Arc<bks_twitch::SharedSource>>, Vec<gpui::AnyElement>) {
    let shared_source = msg
        .source
        .as_ref()
        .and_then(|source| bks_twitch::shared_source(&source.id));
    let relayed_badges = msg.source.as_ref().map(|_| {
        shared_source
            .as_ref()
            .map(|source| source.resolve_badges(&msg.author.badges))
            .unwrap_or_default()
    });
    let badge_slice: &[Arc<Badge>] = relayed_badges.as_deref().unwrap_or(&msg.author.badges);
    let author_badges = resolved_badge_arcs(badge_slice, cosmetics)
        .enumerate()
        .map(|(i, badge)| {
            let image = animated_img(ids.badge(i), badge.url.clone(), px(scale.badge));
            let tip_badge = badge.title.is_some().then(|| Arc::clone(badge));
            image_line_box(scale, scale.badge)
                .id(ids.badge(i))
                .mr_1()
                .when_some(tip_badge, |b, badge| {
                    b.tooltip(move |window, cx| {
                        let title = SharedString::from(
                            badge.title.as_deref().unwrap_or_default().to_owned(),
                        );
                        let url = SharedString::from(badge.url.clone());
                        image_tooltip(url, title, TOOLTIP_BADGE_PREVIEW_HEIGHT, window, cx)
                    })
                })
                .child(image)
                .into_any_element()
        })
        .collect();
    (shared_source, author_badges)
}

// ---------------------------------------------------------------------------
// Text, name, link, and message-element token builders
// ---------------------------------------------------------------------------

/// Builds one text token (selectable when `ctx.selection` is `Some`, plain
/// [`StyledText`] when `None`).
pub(super) fn text_token(
    ctx: &RenderCtx,
    ordinal: &mut usize,
    text: String,
    color: Option<u32>,
    bold: bool,
    starts_row: bool,
) -> gpui::AnyElement {
    text_token_styled(ctx, ordinal, text, color, bold, false, starts_row)
}

pub(super) fn text_token_styled(
    ctx: &RenderCtx,
    ordinal: &mut usize,
    text: String,
    color: Option<u32>,
    bold: bool,
    italic: bool,
    starts_row: bool,
) -> gpui::AnyElement {
    let tighten = text.ends_with(char::is_whitespace);
    let ord = *ordinal;
    *ordinal += 1;
    let token: gpui::AnyElement = match ctx.selection {
        Some(selection) => SelectableText::new(ctx.ids.token(ord), ord, text, selection.clone())
            .starts_row(starts_row)
            .into_any_element(),
        None => StyledText::new(text).into_any_element(),
    };
    let mut wrap = div();
    if let Some(c) = color {
        wrap = wrap.text_color(rgb(c));
    }
    if bold {
        wrap = wrap.font_weight(NAME_WEIGHT);
    }
    if italic {
        wrap = wrap.italic();
    }
    if tighten {
        wrap = wrap.mr(px(-WORD_TIGHTEN));
    }
    wrap.child(token).into_any_element()
}

/// Extracts the 7TV emote id from a `7tv.app/emotes/<id>` URL (or the legacy
/// `old.7tv.app`), trimming a trailing slash / query / fragment.
fn seventv_emote_id(url: &str) -> Option<String> {
    let rest = url
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_start_matches("www.")
        .trim_start_matches("old.");
    let after = rest.strip_prefix("7tv.app/emotes/")?;
    let id: String = after
        .chars()
        .take_while(|c| !matches!(c, '/' | '?' | '#'))
        .collect();
    (!id.is_empty()).then_some(id)
}

/// Whether a word looks like a URL we should render as a clickable link.
fn is_url(word: &str) -> bool {
    word.starts_with("https://") || word.starts_with("http://")
}

/// Splits a body text run into per-word tokens and pushes each into `tokens`.
pub(super) fn push_text_words(
    tokens: &mut Vec<gpui::AnyElement>,
    ctx: &RenderCtx,
    ordinal: &mut usize,
    text: &str,
    color: Option<u32>,
) {
    push_text_words_styled(tokens, ctx, ordinal, text, color, false);
}

fn push_text_words_styled(
    tokens: &mut Vec<gpui::AnyElement>,
    ctx: &RenderCtx,
    ordinal: &mut usize,
    text: &str,
    color: Option<u32>,
    italic: bool,
) {
    for chunk in split_words_iter(text) {
        if chunk.len() > LONG_WORD_CHARS && chunk.trim_end().chars().count() > LONG_WORD_CHARS {
            for piece in break_long_word(chunk) {
                tokens.push(text_token_styled(
                    ctx, ordinal, piece, color, false, italic, false,
                ));
            }
        } else {
            tokens.push(text_token_styled(
                ctx,
                ordinal,
                chunk.to_string(),
                color,
                false,
                italic,
                false,
            ));
        }
    }
}

/// Pushes a body text run, detecting URLs word-by-word when link handlers are
/// active.
#[allow(clippy::too_many_arguments)]
fn push_run(
    tokens: &mut Vec<gpui::AnyElement>,
    ctx: &RenderCtx,
    ordinal: &mut usize,
    text: &str,
    color: Option<u32>,
    italic: bool,
    seventv_link_click: Option<&SeventvLinkClickAction>,
    link_hover: Option<&LinkHoverAction>,
    link_preview_hover: Option<&LinkPreviewHoverAction>,
) {
    if seventv_link_click.is_none() && link_hover.is_none() {
        return push_text_words_styled(tokens, ctx, ordinal, text, color, italic);
    }
    for chunk in split_words_iter(text) {
        let word = chunk.trim_end();
        let trailing = &chunk[word.len()..];

        if let (Some(cb), Some(id)) = (seventv_link_click, seventv_emote_id(word)) {
            tokens.push(seventv_link_token(ctx, ordinal, word, id, cb.clone()));
            if !trailing.is_empty() {
                tokens.push(text_token_styled(
                    ctx,
                    ordinal,
                    trailing.to_string(),
                    color,
                    false,
                    italic,
                    false,
                ));
            }
        } else if is_url(word) {
            push_link(
                tokens,
                ctx,
                ordinal,
                word,
                word,
                link_hover,
                link_preview_hover,
            );
            if !trailing.is_empty() {
                tokens.push(text_token_styled(
                    ctx,
                    ordinal,
                    trailing.to_string(),
                    color,
                    false,
                    italic,
                    false,
                ));
            }
        } else if chunk.len() > LONG_WORD_CHARS && chunk.chars().count() > LONG_WORD_CHARS {
            for piece in break_long_word(chunk) {
                tokens.push(text_token_styled(
                    ctx, ordinal, piece, color, false, italic, false,
                ));
            }
        } else {
            tokens.push(text_token_styled(
                ctx,
                ordinal,
                chunk.to_string(),
                color,
                false,
                italic,
                false,
            ));
        }
    }
}

/// A 7TV emote *link* in chat: blue, clickable, hover-underlined.
fn seventv_link_token(
    ctx: &RenderCtx,
    ordinal: &mut usize,
    text: &str,
    emote_id: String,
    on_click: SeventvLinkClickAction,
) -> gpui::AnyElement {
    let ord = *ordinal;
    *ordinal += 1;
    let token: gpui::AnyElement = match ctx.selection {
        Some(selection) => {
            SelectableText::new(ctx.ids.token(ord), ord, text.to_string(), selection.clone())
                .into_any_element()
        }
        None => StyledText::new(text.to_string()).into_any_element(),
    };
    let sel = ctx.selection.cloned();
    let mut el = div()
        .id(ctx.ids.token(ord))
        .text_color(rgb(ctx.palette.link))
        .cursor_pointer()
        .hover(|s| s.underline());
    if sel.is_none() {
        el = el.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
    }
    el.on_mouse_up(
        MouseButton::Left,
        move |ev: &gpui::MouseUpEvent, window, cx| {
            if !sel.as_ref().is_some_and(Selection::has_selection) {
                on_click.invoke(&emote_id, ev.position, window, cx);
            }
        },
    )
    .child(token)
    .into_any_element()
}

/// Hard-splits an over-long, space-less word into chunks of at most
/// [`LONG_WORD_CHARS`] characters (on char boundaries).
pub(super) fn break_long_word(word: &str) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut start = 0usize;
    let mut count = 0usize;
    for (idx, _) in word.char_indices() {
        if count == LONG_WORD_CHARS {
            pieces.push(word[start..idx].to_string());
            start = idx;
            count = 0;
        }
        count += 1;
    }
    if start < word.len() {
        pieces.push(word[start..].to_string());
    }
    pieces
}

/// Zero-allocation iterator yielding chunks of a word plus its trailing whitespace.
pub(super) struct SplitWords<'a> {
    text: &'a str,
    pos: usize,
}

impl<'a> Iterator for SplitWords<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.text.len() {
            return None;
        }
        let start = self.pos;
        let mut seen_word = false;
        let mut prev_space = false;
        for (rel, c) in self.text[start..].char_indices() {
            let space = c.is_whitespace();
            if !space && prev_space && seen_word {
                let end = start + rel;
                self.pos = end;
                return Some(&self.text[start..end]);
            }
            seen_word |= !space;
            prev_space = space;
        }
        self.pos = self.text.len();
        Some(&self.text[start..])
    }
}

/// Iterates over chunks of `text`, each a word plus its trailing whitespace,
/// without allocating an intermediate `Vec`.
pub(super) fn split_words_iter(text: &str) -> SplitWords<'_> {
    SplitWords { text, pos: 0 }
}

/// Splits `text` into chunks, each a word plus its trailing whitespace.
#[cfg(test)]
pub(super) fn split_words(text: &str) -> Vec<&str> {
    split_words_iter(text).collect()
}

/// The author-name token. Renders solid, gradient (7TV per-character highlights
/// in a single shaped [`StyledText`]), or fallback colored text; selectable when
/// `ctx.selection` is `Some`, plain [`StyledText`] when `None`.
pub(super) fn name_token(
    ctx: &RenderCtx,
    ordinal: &mut usize,
    text: String,
    color: u32,
    paint: Option<&NamePaint>,
    click: Option<NameClickAction>,
    right_click: Option<NameRightClickAction>,
) -> gpui::AnyElement {
    let base = if text.ends_with(' ') {
        div()
    } else {
        div().mr_1()
    }
    .font_weight(NAME_WEIGHT);
    let click_ord = *ordinal;

    let inner: gpui::AnyElement = match paint {
        Some(NamePaint {
            kind: PaintKind::Solid(c),
            ..
        }) => paint_name_solid(ctx, ordinal, text, *c),
        Some(NamePaint {
            kind: PaintKind::Linear { stops, .. },
            ..
        })
        | Some(NamePaint {
            kind: PaintKind::Radial { stops },
            ..
        }) => paint_name_gradient(ctx, ordinal, text, stops, color),
        None => {
            let ord = *ordinal;
            *ordinal += 1;
            match ctx.selection {
                Some(selection) => {
                    SelectableText::new(ctx.ids.token(ord), ord, text, selection.clone())
                        .starts_row(true)
                        .into_any_element()
                }
                None => StyledText::new(text).into_any_element(),
            }
        }
    };
    let base = match paint {
        None => base.text_color(rgb(color)),
        Some(NamePaint {
            kind: PaintKind::Solid(c),
            ..
        }) => base.text_color(rgb(*c)),
        Some(_) => base,
    };

    if click.is_none() && right_click.is_none() {
        return base.child(inner).into_any_element();
    }
    let sel = ctx.selection.cloned();
    let mut wrapper = base
        .id(ctx.ids.token(click_ord))
        .cursor_pointer()
        .border_b_1()
        .border_color(gpui::transparent_black())
        .hover(move |s| s.border_color(rgb(color)));
    if let Some(click) = click {
        let sel = sel.clone();
        if sel.is_none() {
            // Without drag-select (e.g. inside an expandable event row), stop
            // left mouse-down from bubbling to a parent row toggle.
            wrapper = wrapper.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        }
        wrapper = wrapper.on_mouse_up(MouseButton::Left, move |_, window, cx| {
            if !sel.as_ref().is_some_and(Selection::has_selection) {
                click.invoke(window, cx);
            }
        });
    }
    if let Some(right_click) = right_click {
        wrapper = wrapper
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(MouseButton::Right, move |_, window, cx| {
                if !sel.as_ref().is_some_and(Selection::has_selection) {
                    right_click.invoke(window, cx);
                }
            });
    }
    wrapper.child(inner).into_any_element()
}

fn paint_name_solid(
    ctx: &RenderCtx,
    ordinal: &mut usize,
    text: String,
    _c: u32,
) -> gpui::AnyElement {
    let ord = *ordinal;
    *ordinal += 1;
    match ctx.selection {
        Some(selection) => SelectableText::new(ctx.ids.token(ord), ord, text, selection.clone())
            .starts_row(true)
            .into_any_element(),
        None => StyledText::new(text).into_any_element(),
    }
}

/// Builds the name as a single shaped token with per-character `HighlightStyle`
/// color runs sampled from `stops` across the name. Works identically with or
/// without [`Selection`].
fn paint_name_gradient(
    ctx: &RenderCtx,
    ordinal: &mut usize,
    text: String,
    stops: &[PaintStop],
    fallback: u32,
) -> gpui::AnyElement {
    let ord = *ordinal;
    *ordinal += 1;
    let text = SharedString::from(text);
    let char_count = text.chars().count();
    let last = char_count.saturating_sub(1).max(1) as f32;
    let highlights = text
        .char_indices()
        .enumerate()
        .map(|(i, (byte_start, ch))| {
            let t = i as f32 / last;
            let color = sample_gradient(stops, t).unwrap_or(fallback);
            (
                byte_start..byte_start + ch.len_utf8(),
                gpui::HighlightStyle {
                    color: Some(rgb(color).into()),
                    ..Default::default()
                },
            )
        });
    match ctx.selection {
        Some(selection) => {
            SelectableText::new(ctx.ids.token(ord), ord, text.clone(), selection.clone())
                .starts_row(true)
                .with_highlights(highlights)
                .into_any_element()
        }
        None => StyledText::new(text.clone())
            .with_highlights(highlights)
            .into_any_element(),
    }
}

/// Pushes a link as one or more clickable tokens (selectable when
/// `ctx.selection` is `Some`, plain [`StyledText`] when `None`).
fn push_link(
    tokens: &mut Vec<gpui::AnyElement>,
    ctx: &RenderCtx,
    ordinal: &mut usize,
    url: &str,
    text: &str,
    on_hover: Option<&LinkHoverAction>,
    preview_hover: Option<&LinkPreviewHoverAction>,
) {
    let pieces = if text.len() > LONG_WORD_CHARS && text.chars().count() > LONG_WORD_CHARS {
        break_long_word(text)
    } else {
        vec![text.to_string()]
    };
    let link_id = ctx.ids.link_hover_id(url);
    let url_shared = SharedString::from(url.to_string());
    for piece in pieces {
        let ord = *ordinal;
        *ordinal += 1;
        let url_owned = url_shared.clone();
        let preview_hover = preview_hover.cloned();
        let preview_url = preview_hover.as_ref().map(|_| url_shared.clone());

        match ctx.selection {
            Some(selection) => {
                let token = SelectableText::new(ctx.ids.token(ord), ord, piece, selection.clone());
                let sel = selection.clone();
                let hovered = selection.is_link_hovered(link_id);
                let hover_sel = selection.clone();
                let on_hover = on_hover.cloned();
                tokens.push(
                    div()
                        .id(ctx.ids.token(ord))
                        .text_color(rgb(ctx.palette.link))
                        .cursor_pointer()
                        .when(hovered, |s| s.underline())
                        .on_hover(move |entered, window, cx| {
                            let id = entered.then_some(link_id);
                            if hover_sel.set_hovered_link(id)
                                && let Some(cb) = &on_hover
                            {
                                cb.invoke(cx);
                            }
                            if let (Some(cb), Some(preview_url)) = (&preview_hover, &preview_url) {
                                cb.invoke(
                                    preview_url,
                                    *entered,
                                    window.mouse_position(),
                                    window,
                                    cx,
                                );
                            }
                        })
                        .on_mouse_up(MouseButton::Left, move |_, window, cx| {
                            if !sel.has_selection() {
                                confirm_open_url(url_owned.to_string(), window, cx);
                            }
                        })
                        .child(token)
                        .into_any_element(),
                );
            }
            None => {
                let mut el = div()
                    .id(ctx.ids.token(ord))
                    .text_color(rgb(ctx.palette.link))
                    .cursor_pointer()
                    .hover(|s| s.underline())
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_up(MouseButton::Left, move |_, window, cx| {
                        confirm_open_url(url_owned.to_string(), window, cx);
                    });
                if let (Some(cb), Some(preview_url)) = (preview_hover, preview_url) {
                    el = el.on_hover(move |entered, window, cx| {
                        cb.invoke(&preview_url, *entered, window.mouse_position(), window, cx);
                    });
                }
                tokens.push(el.child(StyledText::new(piece)).into_any_element());
            }
        }
    }
}

/// Removes a leading `@<author>` reply mention (and the space after it) from a
/// reply's first text run, so it isn't shown twice alongside the "replying to"
/// line.
pub(super) fn strip_reply_prefix<'a>(text: &'a str, author: Option<&str>) -> &'a str {
    let Some(author) = author else {
        return text;
    };
    let rest = text.strip_prefix('@').unwrap_or(text);
    if rest.len() >= author.len()
        && rest.is_char_boundary(author.len())
        && rest[..author.len()].eq_ignore_ascii_case(author)
    {
        let after = &rest[author.len()..];
        if after.is_empty() || after.starts_with(char::is_whitespace) {
            return after.trim_start();
        }
    }
    text
}

/// Renders a message's element stream (`Text`, `Emote`, `Gif`, `Mention`, `Link`)
/// into `tokens`. Shared by `render_message`, `render_message_plain`, and
/// `event_message_line` so badges/names/words/emotes/mentions/links live in one
/// place.
#[allow(clippy::too_many_arguments)]
pub(super) fn push_message_elements(
    tokens: &mut Vec<gpui::AnyElement>,
    msg: &Message,
    ctx: &RenderCtx,
    ordinal: &mut usize,
    scale: Scale,
    name_color: u32,
    handlers: &ElementHandlers,
) {
    let reply_prefix = msg.reply.as_ref().map(|r| r.author.as_str());
    let mut elements = msg.elements.as_slice();
    let mut trim_reply_gap = false;
    if let (Some(parent), Some(MessageElement::Mention { login })) =
        (reply_prefix, elements.first())
        && login.eq_ignore_ascii_case(parent.trim_start_matches('@'))
    {
        elements = &elements[1..];
        trim_reply_gap = true;
    }
    let mut first_text = true;
    let last_emote_idx = (msg.effect == Some(bks_core::MessageEffect::GigantifiedEmote))
        .then(|| {
            elements.iter().rposition(|el| {
                matches!(
                    el,
                    MessageElement::Emote(e)
                        if e.url.starts_with("https://static-cdn.jtvnw.net/emoticons/v2/")
                )
            })
        })
        .flatten();

    let mut emote_index = 0usize;
    // GIFs sit on their own line under the name (Twitch-web style): a
    // full-width, zero-height break before and after each one forces the
    // row's flex-wrap onto a new line. `after_gif` defers the trailing break
    // until real content follows, so a GIF-only message adds no empty line.
    let mut after_gif = false;
    for (el_idx, element) in elements.iter().enumerate() {
        if let MessageElement::Text { text, .. } = element
            && text.trim().is_empty()
            && (after_gif || matches!(elements.get(el_idx + 1), Some(MessageElement::Gif(_))))
        {
            // Whitespace hugging a GIF would just dangle on the GIF's line.
            first_text = false;
            continue;
        }
        if std::mem::take(&mut after_gif) && !matches!(element, MessageElement::Gif(_)) {
            tokens.push(line_break());
        }
        match element {
            MessageElement::Text { text, color } => {
                let shown: Cow<'_, str> = if first_text {
                    let stripped = strip_reply_prefix(text, reply_prefix);
                    if trim_reply_gap {
                        Cow::Borrowed(stripped.trim_start())
                    } else {
                        Cow::Borrowed(stripped)
                    }
                } else {
                    Cow::Borrowed(text.as_str())
                };
                first_text = false;
                if shown.is_empty() {
                    continue;
                }
                let text_color = color
                    .map(Color::to_u32)
                    .or_else(|| msg.is_action.then_some(name_color));
                push_run(
                    tokens,
                    ctx,
                    ordinal,
                    &shown,
                    text_color,
                    msg.is_action,
                    handlers.seventv_link_click.as_ref(),
                    handlers.link_hover.as_ref(),
                    handlers.link_preview_hover.as_ref(),
                );
            }
            MessageElement::Emote(emote) => {
                let ord = *ordinal;
                *ordinal += 1;
                let emote_height = if Some(el_idx) == last_emote_idx {
                    (scale.emote * 2.5).round()
                } else {
                    scale.emote
                };
                let image = animated_img(
                    ctx.ids.emote(emote_index),
                    emote.url.clone(),
                    px(emote_height),
                );
                let tip_emote = Arc::clone(emote);
                emote_index += 1;
                let mut wrap = div()
                    .id(ctx.ids.emote(ord))
                    .mx_px()
                    .tooltip(move |window, cx| {
                        image_tooltip(
                            SharedString::from(tip_emote.url.clone()),
                            SharedString::from(emote_tooltip_text(&tip_emote)),
                            TOOLTIP_PREVIEW_HEIGHT,
                            window,
                            cx,
                        )
                    });
                if let Some(cb) = &handlers.emote_click {
                    let cb = cb.clone();
                    let emote = emote.clone();
                    let sel = ctx.selection.cloned();
                    if sel.is_none() {
                        wrap =
                            wrap.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
                    }
                    wrap = wrap.cursor_pointer().on_mouse_up(
                        MouseButton::Left,
                        move |ev: &gpui::MouseUpEvent, window, cx| {
                            if !sel.as_ref().is_some_and(Selection::has_selection) {
                                cb.invoke(&emote, ev.position, window, cx);
                            }
                        },
                    );
                }
                let child: gpui::AnyElement = match ctx.selection {
                    Some(selection) => SelectableImage::new(
                        ctx.ids.token(ord),
                        ord,
                        emote.name.clone(),
                        selection.clone(),
                        image,
                    )
                    .into_any_element(),
                    None => image.into_any_element(),
                };
                tokens.push(wrap.child(child).into_any_element());
            }
            MessageElement::Gif(gif) => {
                tokens.push(line_break());
                after_gif = true;
                let ord = *ordinal;
                *ordinal += 1;
                let gif_text = SharedString::from(gif.text.clone());
                let image = gif_image(
                    ctx.ids.emote(emote_index),
                    &gif.url,
                    GIF_HEIGHT,
                    GIF_MAX_WIDTH,
                );
                let child: gpui::AnyElement = match ctx.selection {
                    Some(selection) => SelectableImage::new(
                        ctx.ids.token(ord),
                        ord,
                        gif_text.clone(),
                        selection.clone(),
                        image,
                    )
                    .into_any_element(),
                    None => image.into_any_element(),
                };
                tokens.push(
                    div()
                        .id(ctx.ids.emote(ord))
                        .mx_px()
                        .tooltip(move |window, cx| {
                            Tooltip::new(SharedString::from(format!("{gif_text}\nGIPHY GIF")))
                                .build(window, cx)
                        })
                        .child(child)
                        .into_any_element(),
                );
                emote_index += 1;
            }
            MessageElement::Mention { login } => {
                let ord = *ordinal;
                let token = text_token_styled(
                    ctx,
                    ordinal,
                    format!("@{login}"),
                    msg.is_action.then_some(name_color),
                    true,
                    msg.is_action,
                    false,
                );
                match &handlers.mention_click {
                    Some(cb) => {
                        let cb = cb.clone();
                        let login = login.clone();
                        let sel = ctx.selection.cloned();
                        let mut el = div()
                            .id(ctx.ids.token(ord))
                            .cursor_pointer()
                            .hover(|s| s.underline());
                        if sel.is_none() {
                            el = el
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
                        }
                        tokens.push(
                            el.on_mouse_up(MouseButton::Left, move |_, window, cx| {
                                if !sel.as_ref().is_some_and(Selection::has_selection) {
                                    cb.invoke(&login, window, cx);
                                }
                            })
                            .child(token)
                            .into_any_element(),
                        );
                    }
                    None => tokens.push(token),
                }
            }
            MessageElement::Link(link) => {
                push_link(
                    tokens,
                    ctx,
                    ordinal,
                    &link.url,
                    link.display(),
                    handlers.link_hover.as_ref(),
                    handlers.link_preview_hover.as_ref(),
                );
            }
        }
    }
}

pub(super) fn inline_link(
    id: impl Into<gpui::ElementId>,
    url: &str,
    text: &str,
    p: Palette,
) -> gpui::Stateful<gpui::Div> {
    let url = url.to_string();
    h_flex()
        .id(id)
        .min_w_0()
        .flex_wrap()
        .items_start()
        .text_color(rgb(p.link))
        .cursor_pointer()
        .hover(|s| s.underline())
        // A link inside an expandable gift row must not toggle its recipients.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            confirm_open_url(url.clone(), window, cx);
        })
        .children(
            break_long_word(text)
                .into_iter()
                .map(|piece| div().child(piece)),
        )
}

/// Renders a message's token stream as compact inline elements (words + inline
/// emote images) for single-line previews (reply bar preview and thread lines).
pub(super) fn inline_tokens(
    message: &[MessageElement],
    scale: Scale,
    seed: (&'static str, u64),
) -> Vec<gpui::AnyElement> {
    let mut tokens: Vec<gpui::AnyElement> = Vec::new();
    let mut emote_index = 0u64;
    for element in message {
        match element {
            MessageElement::Text { text, .. } => {
                for word in split_words_iter(text) {
                    if word.trim().is_empty() {
                        continue;
                    }
                    let mut token = div().child(SharedString::from(word.to_string()));
                    if word.ends_with(char::is_whitespace) {
                        token = token.mr(px(-WORD_TIGHTEN));
                    }
                    tokens.push(token.into_any_element());
                }
            }
            MessageElement::Emote(emote) => {
                tokens.push(
                    div()
                        .mx_px()
                        .child(animated_img(
                            (seed.0, seed.1.wrapping_add(emote_index)),
                            emote.url.clone(),
                            px(scale.emote),
                        ))
                        .into_any_element(),
                );
                emote_index += 1;
            }
            MessageElement::Gif(gif) => {
                tokens.push(
                    div()
                        .mx_px()
                        .child(gif_image(
                            (seed.0, seed.1.wrapping_add(emote_index)),
                            &gif.url,
                            GIF_PREVIEW_HEIGHT,
                            GIF_PREVIEW_MAX_WIDTH,
                        ))
                        .into_any_element(),
                );
                emote_index += 1;
            }
            MessageElement::Mention { login } => {
                tokens.push(
                    div()
                        .mr_1()
                        .child(SharedString::from(format!("@{login}")))
                        .into_any_element(),
                );
            }
            MessageElement::Link(link) => {
                tokens.push(
                    div()
                        .mr_1()
                        .child(SharedString::from(link.display().to_string()))
                        .into_any_element(),
                );
            }
        }
    }
    tokens
}

/// Renders a truncated inline preview of a reply parent's elements (words +
/// compact emotes) for the muted "↪ replying to @name:" line above a reply.
/// Text and emote names count against `max_chars`; once reached, a trailing `…`
/// is appended and remaining elements are skipped.
pub(super) fn reply_line_tokens(
    elements: &[MessageElement],
    emote_height: f32,
    max_chars: usize,
    seed: (&'static str, u64),
) -> Vec<gpui::AnyElement> {
    let mut tokens: Vec<gpui::AnyElement> = Vec::new();
    let mut emote_index = 0u64;
    let mut remaining = max_chars;
    let mut truncated = false;

    let push_text_slice = |tokens: &mut Vec<gpui::AnyElement>,
                           s: &str,
                           remaining: &mut usize,
                           truncated: &mut bool| {
        if *truncated {
            return;
        }
        let mut count = 0usize;
        let mut cut = s.len();
        let mut hit_limit = false;
        for (byte_idx, _) in s.char_indices() {
            if count == *remaining {
                cut = byte_idx;
                hit_limit = true;
                break;
            }
            count += 1;
        }
        *remaining -= count;
        let slice = &s[..cut];
        if hit_limit {
            *truncated = true;
            let trimmed = slice.trim_end();
            let mut pushed_any = false;
            let mut prev_non_empty: Option<&str> = None;
            for word in split_words_iter(trimmed) {
                if word.trim().is_empty() {
                    continue;
                }
                if let Some(prev) = prev_non_empty.replace(word) {
                    let mut token = div()
                        .flex_none()
                        .child(SharedString::from(prev.to_string()));
                    if prev.ends_with(char::is_whitespace) {
                        token = token.mr(px(-WORD_TIGHTEN));
                    }
                    tokens.push(token.into_any_element());
                }
                pushed_any = true;
            }
            if let Some(last) = prev_non_empty {
                let mut label = String::with_capacity(last.len() + '…'.len_utf8());
                label.push_str(last);
                label.push('…');
                tokens.push(
                    div()
                        .flex_none()
                        .child(SharedString::from(label))
                        .into_any_element(),
                );
            } else if !pushed_any {
                tokens.push(div().flex_none().child("…").into_any_element());
            }
        } else {
            for word in split_words_iter(slice) {
                if word.trim().is_empty() {
                    continue;
                }
                let mut token = div()
                    .flex_none()
                    .child(SharedString::from(word.to_string()));
                if word.ends_with(char::is_whitespace) {
                    token = token.mr(px(-WORD_TIGHTEN));
                }
                tokens.push(token.into_any_element());
            }
        }
    };

    for element in elements {
        if truncated {
            break;
        }
        match element {
            MessageElement::Text { text, .. } => {
                push_text_slice(&mut tokens, text, &mut remaining, &mut truncated);
            }
            MessageElement::Emote(emote) => {
                if remaining == 0 {
                    tokens.push(div().flex_none().child("…").into_any_element());
                    break;
                }
                remaining = remaining.saturating_sub(emote.name.chars().count().max(1));
                tokens.push(
                    div()
                        .flex_none()
                        .mx_px()
                        .child(animated_img(
                            (seed.0, seed.1.wrapping_add(emote_index)),
                            emote.url.clone(),
                            px(emote_height),
                        ))
                        .into_any_element(),
                );
                emote_index += 1;
            }
            MessageElement::Gif(gif) => {
                let caption = if gif.text.is_empty() {
                    "[GIF]"
                } else {
                    &gif.text
                };
                push_text_slice(&mut tokens, caption, &mut remaining, &mut truncated);
            }
            MessageElement::Mention { login } => {
                let mention = format!("@{login}");
                push_text_slice(&mut tokens, &mention, &mut remaining, &mut truncated);
            }
            MessageElement::Link(link) => {
                push_text_slice(&mut tokens, link.display(), &mut remaining, &mut truncated);
            }
        }
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::{
        LONG_WORD_CHARS, break_long_word, emote_tooltip_text, resolved_badges, resolved_paint,
        seventv_emote_id, split_words, strip_reply_prefix,
    };
    use bks_core::{Author, Badge, Emote, EmoteTooltip, NamePaint, PaintKind};

    #[test]
    fn resolved_cosmetics_borrow_overrides_and_preserve_the_author() {
        let author = Author {
            badges: vec![std::sync::Arc::new(Badge {
                id: "moderator".into(),
                url: "platform-badge".into(),
                title: None,
                info: None,
            })],
            ..Default::default()
        };
        let cosmetics = bks_emotes::Cosmetics {
            paint: Some(NamePaint {
                name: "resolved".into(),
                kind: PaintKind::Solid(0x00ff00),
            }),
            badge: Some(std::sync::Arc::new(Badge {
                id: "7tv".into(),
                url: "cosmetic-badge".into(),
                title: None,
                info: None,
            })),
        };

        assert!(std::ptr::eq(
            resolved_paint(Some(&cosmetics)).unwrap(),
            cosmetics.paint.as_ref().unwrap()
        ));
        let badges: Vec<_> = resolved_badges(&author, Some(&cosmetics)).collect();
        assert_eq!(badges.len(), 2);
        assert!(std::ptr::eq(badges[0], cosmetics.badge.as_deref().unwrap()));
        assert!(std::ptr::eq(badges[1], author.badges[0].as_ref()));
        assert_eq!(author.badges.len(), 1);

        let empty = bks_emotes::Cosmetics::default();
        for cosmetics in [None, Some(&empty)] {
            assert!(resolved_paint(cosmetics).is_none());
            assert_eq!(resolved_badges(&author, cosmetics).count(), 1);
        }
    }

    #[test]
    fn resolved_badge_keeps_existing_order_and_deduplicates_by_id() {
        let author = Author {
            badges: vec![
                std::sync::Arc::new(Badge {
                    id: "moderator".into(),
                    url: "platform-badge".into(),
                    title: None,
                    info: None,
                }),
                std::sync::Arc::new(Badge {
                    id: "7tv".into(),
                    url: "stored-badge".into(),
                    title: None,
                    info: None,
                }),
            ],
            ..Default::default()
        };
        let cosmetics = bks_emotes::Cosmetics {
            badge: Some(std::sync::Arc::new(Badge {
                id: "7tv".into(),
                url: "new-badge".into(),
                title: None,
                info: None,
            })),
            ..Default::default()
        };
        let badges: Vec<_> = resolved_badges(&author, Some(&cosmetics)).collect();
        assert_eq!(badges.len(), 2);
        assert!(std::ptr::eq(badges[0], author.badges[0].as_ref()));
        assert!(std::ptr::eq(badges[1], author.badges[1].as_ref()));
    }

    fn emote(name: &str, tooltip: EmoteTooltip) -> Emote {
        Emote {
            id: "1".into(),
            name: name.into(),
            url: "u".into(),
            animated: false,
            tooltip,
        }
    }

    #[test]
    fn parses_7tv_emote_links() {
        assert_eq!(
            seventv_emote_id("https://7tv.app/emotes/01F6ME7ADR").as_deref(),
            Some("01F6ME7ADR")
        );
        assert_eq!(
            seventv_emote_id("7tv.app/emotes/abc123").as_deref(),
            Some("abc123")
        );
        assert_eq!(
            seventv_emote_id("https://old.7tv.app/emotes/xyz/").as_deref(),
            Some("xyz")
        );
        assert_eq!(
            seventv_emote_id("https://www.7tv.app/emotes/id?foo=1").as_deref(),
            Some("id")
        );
        assert_eq!(seventv_emote_id("https://7tv.app/users/bob"), None);
        assert_eq!(seventv_emote_id("https://example.com/emotes/x"), None);
        assert_eq!(seventv_emote_id("https://7tv.app/emotes/"), None);
    }

    #[test]
    fn emote_tooltip_omits_missing_lines() {
        let full = emote(
            "qaixxAim",
            EmoteTooltip {
                provider: "7TV".into(),
                author: Some("Alice".into()),
            },
        );
        assert_eq!(emote_tooltip_text(&full), "qaixxAim\n7TV Emote\nBy: Alice");
        let native = emote("Kappa", EmoteTooltip::provider("Twitch"));
        assert_eq!(emote_tooltip_text(&native), "Kappa\nTwitch Emote");
        let bare = emote("Plain", EmoteTooltip::default());
        assert_eq!(emote_tooltip_text(&bare), "Plain");
    }

    #[test]
    fn break_long_word_is_lossless_and_bounded() {
        let word = "a".repeat(LONG_WORD_CHARS * 2 + 5);
        let pieces = break_long_word(&word);
        assert_eq!(pieces.concat(), word);
        assert!(pieces.iter().all(|p| p.chars().count() <= LONG_WORD_CHARS));
        let emoji = "🦀".repeat(LONG_WORD_CHARS + 3);
        assert_eq!(break_long_word(&emoji).concat(), emoji);
    }

    #[test]
    fn split_words_is_lossless() {
        for s in [
            "hello world",
            "hello  world  ",
            " leading space",
            "trailing ",
            "one",
            "",
            "a b c d",
            "  ",
        ] {
            assert_eq!(split_words(s).concat(), s, "round-trip failed for {s:?}");
        }
    }

    #[test]
    fn split_words_breaks_at_words_keeping_trailing_space() {
        assert_eq!(
            split_words("hello world foo"),
            vec!["hello ", "world ", "foo"]
        );
        assert_eq!(split_words(" end"), vec![" end"]);
        assert_eq!(split_words("a  b"), vec!["a  ", "b"]);
    }

    #[test]
    fn strips_at_prefix_with_space() {
        assert_eq!(
            strip_reply_prefix("@bob hello there", Some("bob")),
            "hello there"
        );
    }

    #[test]
    fn case_insensitive() {
        assert_eq!(strip_reply_prefix("@Bob hi", Some("bob")), "hi");
        assert_eq!(strip_reply_prefix("@bob hi", Some("Bob")), "hi");
    }

    #[test]
    fn only_prefix_yields_empty() {
        assert_eq!(strip_reply_prefix("@bob", Some("bob")), "");
        assert_eq!(strip_reply_prefix("@bob ", Some("bob")), "");
    }

    #[test]
    fn leaves_non_matching_author() {
        assert_eq!(strip_reply_prefix("@alice hi", Some("bob")), "@alice hi");
    }

    #[test]
    fn not_a_reply_is_unchanged() {
        assert_eq!(strip_reply_prefix("@bob hi", None), "@bob hi");
    }

    #[test]
    fn does_not_strip_partial_name_match() {
        assert_eq!(strip_reply_prefix("@bobby hi", Some("bob")), "@bobby hi");
    }

    #[test]
    fn trims_leading_space_after_mention() {
        assert_eq!(strip_reply_prefix("@bob   hi", Some("bob")), "hi");
    }
}
