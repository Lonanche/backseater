//! Chat message row rendering (`render_message`, `render_message_plain`),
//! unified highlight precedence (`resolve_message_highlight`), moderation
//! button strips, inline link-preview cards, and reply/thread previews.

use std::rc::Rc;
use std::sync::Arc;

use bks_core::{Message, MessageElement, Platform, ReplyParent};
use gpui::prelude::*;
use gpui::{App, FontWeight, MouseButton, SharedString, Window, div, img, px, rgb};
use gpui_component::{h_flex, tooltip::Tooltip, v_flex};

use super::palette::{
    Palette, RenderSnapshot, author_name_color, author_name_color_on, blend, palette,
};
use super::tokens::{
    ElementHandlers, EmoteClick, HIGHLIGHT_INSET, HISTORY_OPACITY, LinkHover, LinkPreviewHover,
    MentionClick, ModClick, NameClick, NameRightClick, PinClick, RenderCtx, ReplyClick,
    RowDelegate, RowIds, STRUCK_OPACITY, Scale, SeventvLinkClick, ThreadClick,
    author_badge_elements, confirm_open_url, format_local_hhmm, image_line_box, inline_tokens,
    line_box, name_token, no_strike, platform_badge, push_message_elements, reply_line_tokens,
    resolved_paint, source_badge,
};
use crate::selectable::Selection;

/// Everything a row needs to render its moderation-button strip. The strip is
/// a **uniform gutter across the whole view**: one slot per button applicable
/// to *any* of `platforms`, with slots that don't apply to this row rendered as
/// invisible ghosts of the same width.
pub struct ModStrip {
    pub click: ModClick,
    /// The platforms this view moderates (`ChannelModel::mod_platforms`).
    pub platforms: Vec<Platform>,
    /// Whether this row's own platform is moderated (`false` = the whole strip
    /// is ghosts — the row only keeps the gutter for alignment).
    pub row_moderated: bool,
}

/// Shared-delegate moderation strip descriptor used by `LogView` so rows reuse
/// one hoisted `Rc<[Platform]>` and `Rc<dyn RowDelegate>` with zero per-row
/// `Vec`/`Rc` closure allocations.
pub struct DelegatedModStrip {
    pub platforms: Rc<[Platform]>,
    pub row_moderated: bool,
}

/// Row-level interaction capability flags paired with a shared per-render
/// [`RowDelegate`], avoiding per-row `Box`/`Rc` closure allocations and repeated
/// `msg.id` `String` clones in `LogView::render`.
pub struct DelegatedRow {
    pub delegate: Rc<dyn RowDelegate>,
    pub msg_id: SharedString,
    pub can_reply: bool,
    pub can_pin: bool,
    pub mod_strip: Option<DelegatedModStrip>,
}

/// The per-row interaction callbacks the view supplies (none in contexts like the
/// usercard list, where rows aren't interactive).
#[derive(Default)]
pub struct RowHandlers {
    pub name_click: Option<NameClick>,
    /// Set in the live log: right-clicking the author name tags them (inserts
    /// `@name ` and switches the send target to their platform).
    pub name_right_click: Option<NameRightClick>,
    pub mention_click: Option<MentionClick>,
    pub link_hover: Option<LinkHover>,
    /// Set in the live log when link previews are on: fires on link enter/leave
    /// to drive the hover preview tooltip.
    pub link_preview_hover: Option<LinkPreviewHover>,
    pub emote_click: Option<EmoteClick>,
    pub seventv_link_click: Option<SeventvLinkClick>,
    pub reply_click: Option<ReplyClick>,
    /// Set in the live log on a reply row: clicking its "replying to" context line
    /// opens the thread panel. `None` leaves the line inert (panels, usercard).
    pub thread_click: Option<ThreadClick>,
    /// Set only when the logged-in user can moderate this row's platform — the
    /// pin button renders (on hover) only then.
    pub pin_click: Option<PinClick>,
    /// Set when this row should carry the left-side moderation-button strip.
    pub mod_strip: Option<ModStrip>,
    /// A pre-built inline link-preview card appended under the message body.
    pub inline_preview: Option<gpui::AnyElement>,
    /// Shared per-render delegate used by `LogView` to dispatch all row actions
    /// without per-row closure heap allocations.
    pub delegate: Option<DelegatedRow>,
}

/// A message's suspicious-user (Twitch "Low Trust") marking, shown as the
/// row's corner pill: "MONITORED" / "RESTRICTED", with the platform's extra
/// context appended when present.
#[derive(Clone)]
pub struct SuspiciousTag {
    pub restricted: bool,
    /// Extra context ("likely ban evader · banned in 2 shared channels");
    /// empty for none.
    pub detail: String,
}

/// Per-message display state, set by the view from the row's state.
#[derive(Clone, Default)]
pub struct RowFlags<'a> {
    /// Cosmetics resolved against the live model.
    pub cosmetics: Option<&'a bks_emotes::Cosmetics>,
    /// The author was banned/timed-out or the message deleted: strike + fade it.
    pub struck: bool,
    /// The message mentions the user: tint its background.
    pub mentioned: bool,
    /// The chat log paints highlights on its full-width row wrapper so they
    /// bleed edge-to-edge; it sets this so the message doesn't also paint its own.
    pub external_highlight: bool,
    /// Suppress the row's leading timestamp.
    pub hide_timestamp: bool,
    /// The message matched a *suppress* term: render at low opacity.
    pub suppressed: bool,
    /// The author is under suspicious-user treatment (mod-only info).
    pub suspicious: Option<SuspiciousTag>,
    /// Replayed join backlog row (from `Message::historical` or shared hub seed).
    pub historical: bool,
    /// Show Twitch's returning-chatter indicator (mod/broadcaster only).
    pub show_returning_chatter: bool,
    /// Active palette hoisted once per frame by callers in hot list loops.
    pub(crate) palette: Option<Palette>,
    /// Full per-frame render snapshot (palette + settings) hoisted once per
    /// `LogView::render` so hot row loops acquire zero global `RwLock`s.
    pub(crate) snapshot: Option<&'a RenderSnapshot>,
}

/// Resolved visual highlight for a message row: its optional `(bg, accent)` row
/// tint and its optional `(label, color)` top-right corner pill.
///
/// Row-tint precedence:
/// `suspicious > mentioned > first_message > returning_chatter > highlighted > animated_effect`.
///
/// Corner-pill precedence intentionally omits `mentioned`: mentions are signaled
/// by the row tint/accent bar alone, and a mentioned first-message or highlighted
/// redemption still shows its corner pill.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MessageHighlight {
    pub(crate) row_tint: Option<(u32, u32)>,
    pub(crate) corner_label: Option<(SharedString, u32)>,
}

/// Single source of truth for message row highlight tint and corner pill
/// precedence across `LogView` and `render_message`.
pub(crate) fn resolve_message_highlight(
    msg: &Message,
    mentioned: bool,
    suspicious: Option<&SuspiciousTag>,
    show_returning_chatter: bool,
    p: Palette,
) -> MessageHighlight {
    let is_returning = show_returning_chatter && msg.returning_chatter;
    let animated_effect = match msg.effect {
        Some(bks_core::MessageEffect::Animated(anim)) => Some(anim),
        _ => None,
    };
    let (pill_tint, corner_label) = if let Some(tag) = suspicious {
        let status = if tag.restricted {
            "RESTRICTED"
        } else {
            "MONITORED"
        };
        let text: SharedString = if tag.detail.is_empty() {
            status.into()
        } else {
            format!("{status} · {}", tag.detail).into()
        };
        let pair = p.highlight_suspicious();
        (Some(pair), Some((text, pair.1)))
    } else if msg.first_message {
        let pair = p.highlight_first_message();
        (Some(pair), Some(("FIRST MESSAGE".into(), pair.1)))
    } else if is_returning {
        let pair = p.highlight_returning_chatter();
        (Some(pair), Some(("RETURNING CHATTER".into(), pair.1)))
    } else if msg.highlighted {
        let pair = p.highlight_highlighted();
        (Some(pair), Some(("HIGHLIGHTED".into(), pair.1)))
    } else if let Some(anim) = animated_effect {
        let pair = p.highlight_effect(anim);
        (Some(pair), Some(("MESSAGE EFFECT".into(), pair.1)))
    } else {
        (None, None)
    };

    let row_tint = if suspicious.is_some() {
        pill_tint
    } else if mentioned {
        Some(p.highlight_mention())
    } else {
        pill_tint
    };

    MessageHighlight {
        row_tint,
        corner_label,
    }
}

/// Internal adapter wrapping legacy per-row [`RowHandlers`] callbacks in the
/// unified [`RowDelegate`] trait so all rendering paths share one dispatch path.
struct CallbackDelegate(RowHandlers);

impl RowDelegate for CallbackDelegate {
    fn on_name_click(&self, _: Platform, _: &str, window: &mut Window, cx: &mut App) {
        if let Some(cb) = &self.0.name_click {
            cb(window, cx);
        }
    }

    fn on_name_right_click(&self, _: Platform, _: &str, window: &mut Window, cx: &mut App) {
        if let Some(cb) = &self.0.name_right_click {
            cb(window, cx);
        }
    }

    fn on_mention_click(&self, _: Platform, login: &str, window: &mut Window, cx: &mut App) {
        if let Some(cb) = &self.0.mention_click {
            cb(login, window, cx);
        }
    }

    fn on_link_hover(&self, cx: &mut App) {
        if let Some(cb) = &self.0.link_hover {
            cb(cx);
        }
    }

    fn on_link_preview_hover(
        &self,
        url: &str,
        entered: bool,
        pos: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(cb) = &self.0.link_preview_hover {
            cb(url, entered, pos, window, cx);
        }
    }

    fn on_emote_click(
        &self,
        emote: &bks_core::Emote,
        pos: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(cb) = &self.0.emote_click {
            cb(emote, pos, window, cx);
        }
    }

    fn on_seventv_link_click(
        &self,
        id: &str,
        pos: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(cb) = &self.0.seventv_link_click {
            cb(id, pos, window, cx);
        }
    }

    fn on_reply_click(&self, _: Platform, _: &str, window: &mut Window, cx: &mut App) {
        if let Some(cb) = &self.0.reply_click {
            cb(window, cx);
        }
    }

    fn on_thread_click(
        &self,
        _: &str,
        pos: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(cb) = &self.0.thread_click {
            cb(pos, window, cx);
        }
    }

    fn on_pin_click(&self, _: Platform, _: &str, window: &mut Window, cx: &mut App) {
        if let Some(cb) = &self.0.pin_click {
            cb(window, cx);
        }
    }

    fn on_mod_click(&self, _: Platform, _: &str, command: &str, window: &mut Window, cx: &mut App) {
        if let Some(ms) = &self.0.mod_strip {
            (ms.click)(command, window, cx);
        }
    }
}

impl RowHandlers {
    fn has_any_callback(&self) -> bool {
        self.name_click.is_some()
            || self.name_right_click.is_some()
            || self.mention_click.is_some()
            || self.link_hover.is_some()
            || self.link_preview_hover.is_some()
            || self.emote_click.is_some()
            || self.seventv_link_click.is_some()
            || self.reply_click.is_some()
            || self.thread_click.is_some()
            || self.pin_click.is_some()
            || self.mod_strip.is_some()
    }
}

/// One chat message as a wrapping selectable row: platform · time · name · tokens.
pub fn render_message(
    msg: &Message,
    flags: RowFlags<'_>,
    font_size: f32,
    selection: &Selection,
    ordinal: &mut usize,
    handlers: RowHandlers,
) -> impl IntoElement {
    render_message_core(msg, flags, font_size, Some((selection, ordinal)), handlers)
}

/// Renders one chat message without drag-selection (`SelectableText` /
/// `SelectableImage` wrappers or token registration), emitting plain
/// `StyledText` and image elements directly. Ideal for non-selectable surfaces
/// (pin banners, usercards, search hits, mention/thread lists).
pub fn render_message_plain(
    msg: &Message,
    flags: RowFlags<'_>,
    font_size: f32,
    handlers: RowHandlers,
) -> impl IntoElement {
    render_message_core(msg, flags, font_size, None, handlers)
}

fn render_message_core(
    msg: &Message,
    flags: RowFlags<'_>,
    font_size: f32,
    selection: Option<(&Selection, &mut usize)>,
    mut handlers: RowHandlers,
) -> impl IntoElement {
    let inline_preview = handlers.inline_preview.take();
    let delegate = handlers.delegate.take();
    let RowFlags {
        cosmetics,
        struck,
        mentioned,
        external_highlight,
        hide_timestamp,
        suppressed,
        suspicious,
        historical,
        show_returning_chatter,
        palette: flag_palette,
        snapshot,
    } = flags;

    let is_historical = historical || msg.historical;
    let p = snapshot
        .map(|s| s.palette)
        .or(flag_palette)
        .unwrap_or_else(palette);
    let chrome_hover = snapshot
        .map(|s| s.chrome_hover)
        .unwrap_or_else(|| p.chrome_hover());
    let panel_border = snapshot
        .map(|s| s.panel_border)
        .unwrap_or_else(|| p.panel_border());
    let compact_chat =
        snapshot.map_or_else(crate::settings::compact_chat, |s| s.settings.compact_chat);
    let suppressed_opacity = if suppressed {
        snapshot.map_or_else(crate::settings::suppressed_opacity, |s| {
            s.settings.suppressed_opacity
        })
    } else {
        1.0
    };

    let scale = Scale::new(font_size);
    let name_color = author_name_color_on(&msg.author, p.chat_bg);
    let time = format_local_hhmm(msg.timestamp);
    let ids = match &delegate {
        Some(d) => RowIds::new(d.msg_id.clone()),
        None => RowIds::new(msg.id.clone()),
    };

    let (selection_ref, mut local_ordinal, ext_ordinal) = match selection {
        Some((sel, ord)) => (Some(sel), 0usize, Some(ord)),
        None => (None, 0usize, None),
    };
    let ordinal: &mut usize = match ext_ordinal {
        Some(ord) => ord,
        None => &mut local_ordinal,
    };

    let ctx = RenderCtx {
        ids: &ids,
        selection: selection_ref,
        palette: p,
    };

    // Normalize both `LogView`'s hoisted `RowDelegate` (zero per-row closure
    // allocations) and legacy `RowHandlers` callbacks onto one `RowDelegate`.
    let (
        row_delegate,
        can_name_click,
        can_name_right_click,
        element_handlers,
        can_reply,
        can_thread,
        can_pin,
        mod_strip_el,
    ) = if let Some(d) = delegate {
        let mod_strip_el = d.mod_strip.map(|ms| {
            mod_button_strip(
                msg,
                &ids,
                scale,
                &ms.platforms,
                ms.row_moderated,
                d.delegate.clone(),
                ids.base.clone(),
                snapshot.map(|s| &s.settings),
                p,
                chrome_hover,
            )
        });
        let el_handlers = ElementHandlers {
            delegate: Some(d.delegate.clone()),
            mention_click: true,
            link_hover: true,
            link_preview_hover: true,
            emote_click: true,
            seventv_link_click: true,
        };
        (
            Some(d.delegate),
            true,
            true,
            el_handlers,
            d.can_reply,
            msg.reply.is_some(),
            d.can_pin,
            mod_strip_el,
        )
    } else if handlers.has_any_callback() {
        let cb = Rc::new(CallbackDelegate(handlers));
        let h = &cb.0;
        let can_name_click = h.name_click.is_some();
        let can_name_right_click = h.name_right_click.is_some();
        let can_reply = h.reply_click.is_some();
        let can_thread = h.thread_click.is_some();
        let can_pin = h.pin_click.is_some();
        let row_delegate: Rc<dyn RowDelegate> = cb.clone();
        let el_handlers = ElementHandlers {
            delegate: Some(row_delegate.clone()),
            mention_click: h.mention_click.is_some(),
            link_hover: h.link_hover.is_some(),
            link_preview_hover: h.link_preview_hover.is_some(),
            emote_click: h.emote_click.is_some(),
            seventv_link_click: h.seventv_link_click.is_some(),
        };
        let mod_strip_el = h.mod_strip.as_ref().map(|ms| {
            mod_button_strip(
                msg,
                &ids,
                scale,
                &ms.platforms,
                ms.row_moderated,
                row_delegate.clone(),
                ids.base.clone(),
                snapshot.map(|s| &s.settings),
                p,
                chrome_hover,
            )
        });
        (
            Some(row_delegate),
            can_name_click,
            can_name_right_click,
            el_handlers,
            can_reply,
            can_thread,
            can_pin,
            mod_strip_el,
        )
    } else {
        (
            None,
            false,
            false,
            ElementHandlers::default(),
            false,
            false,
            false,
            None,
        )
    };

    let mut tokens: Vec<gpui::AnyElement> = Vec::with_capacity(msg.elements.len() + 2);
    let chat_name = msg.author.chat_name(msg.platform);
    let mut name_display = String::with_capacity(chat_name.len() + 1);
    name_display.push_str(&chat_name);
    name_display.push(if msg.is_action { ' ' } else { ':' });
    tokens.push(name_token(
        &ctx,
        ordinal,
        name_display,
        name_color,
        resolved_paint(cosmetics),
        row_delegate.as_ref(),
        msg.platform,
        can_name_click.then(|| ids.base.clone()),
        can_name_right_click.then(|| SharedString::from(msg.author.display_name.clone())),
    ));

    push_message_elements(
        &mut tokens,
        msg,
        &ctx,
        ordinal,
        scale,
        name_color,
        &element_handlers,
    );

    let (shared_source, author_badges) = author_badge_elements(msg, cosmetics, &ids, scale);

    let body = h_flex()
        .w_full()
        .min_w_0()
        .flex_wrap()
        .line_height(px(scale.line))
        .items_start()
        .when(struck, |row| row.line_through().opacity(STRUCK_OPACITY))
        .children(mod_strip_el)
        .child(platform_badge(msg.platform, scale).mr_1())
        .when(!hide_timestamp, |row| {
            row.child(
                line_box(scale)
                    .mr_1()
                    .text_color(rgb(p.timestamp))
                    .child(time),
            )
        })
        .children(
            msg.source
                .as_ref()
                .map(|_| source_badge(shared_source.as_ref(), ids.source(), scale, p)),
        )
        .children(author_badges)
        .children(tokens);

    let resolved_highlight = resolve_message_highlight(
        msg,
        mentioned,
        suspicious.as_ref(),
        show_returning_chatter,
        p,
    );

    let body = if let Some((text, color)) = resolved_highlight.corner_label {
        h_flex()
            .w_full()
            .min_w_0()
            .items_start()
            .child(div().flex_1().min_w_0().child(body))
            .child(
                div()
                    .flex_none()
                    .ml_2()
                    .mt_0p5()
                    .px_1p5()
                    .rounded_full()
                    .border_1()
                    .border_color(rgb(color))
                    .text_size(px(scale.small * 0.9))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(color))
                    .child(text),
            )
            .into_any_element()
    } else {
        body.into_any_element()
    };

    let group_id = ids.base.clone();
    let body = if (can_reply || can_pin)
        && let Some(d) = &row_delegate
    {
        let mut chips = h_flex()
            .gap_0p5()
            .px_0p5()
            .py_0p5()
            .bg(rgb(p.panel_bg))
            .border_1()
            .border_color(rgb(panel_border))
            .rounded_md()
            .shadow_sm();
        if can_pin {
            chips = chips.child(hover_action(
                ids.pin(),
                Some("icons/pin.svg"),
                "pin",
                scale,
                p,
                chrome_hover,
                d.clone(),
                HoverKind::Pin,
                msg.platform,
                ids.base.clone(),
            ));
        }
        if can_reply {
            chips = chips.child(hover_action(
                ids.reply(),
                None,
                "↩ reply",
                scale,
                p,
                chrome_hover,
                d.clone(),
                HoverKind::Reply,
                msg.platform,
                ids.base.clone(),
            ));
        }
        let actions = h_flex()
            .invisible()
            .group_hover(group_id.clone(), |s| s.visible())
            .absolute()
            .top_0()
            .bottom_0()
            .right_0()
            .items_center()
            .child(chips);
        div()
            .relative()
            .w_full()
            .min_w_0()
            .child(body)
            .child(actions)
            .into_any_element()
    } else {
        body.into_any_element()
    };

    let thread_delegate = can_thread
        .then(|| row_delegate.as_ref().map(|d| (d.clone(), ids.base.clone())))
        .flatten();
    let row_accent = (!external_highlight)
        .then_some(resolved_highlight.row_tint)
        .flatten();
    v_flex()
        .group(group_id)
        .w_full()
        .min_w_0()
        .map(|row| {
            if compact_chat {
                row.py_0()
            } else {
                row.py_0p5()
            }
        })
        .when(is_historical, |row| row.opacity(HISTORY_OPACITY))
        .when(suppressed, |row| row.opacity(suppressed_opacity))
        .when_some(row_accent, |row, (bg, accent)| {
            row.bg(rgb(bg))
                .rounded_md()
                .border_l_2()
                .border_color(rgb(accent))
                .px(px(HIGHLIGHT_INSET))
                .mx(px(-HIGHLIGHT_INSET))
        })
        .when_some(msg.reply.as_ref(), |col, reply| {
            let id_seed = {
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                msg.id.hash(&mut h);
                h.finish()
            };
            col.child(reply_line(
                reply,
                msg.platform,
                scale,
                p,
                thread_delegate.clone(),
                id_seed,
            ))
        })
        .child(body)
        .children(inline_preview)
}

/// The data an inline preview card renders. Built by the view from the shared
/// preview cache; `title` empty + all fields blank = the loading skeleton.
pub struct InlinePreview {
    pub title: SharedString,
    /// The muted "channel · views · Clipped by X" line (already composed).
    pub meta: SharedString,
    pub thumbnail_url: Option<SharedString>,
    /// True when the thumbnail is being withheld by streamer mode.
    pub thumbnail_hidden: bool,
    /// The clicked-through URL (opens on click, with the confirm dialog).
    pub url: String,
}

/// The fixed height of the inline preview card (thumbnail + two text lines).
pub const INLINE_PREVIEW_H: f32 = 72.;

/// A compact horizontal link-preview card shown under a chat message.
pub(crate) fn inline_preview_card_with_palette(
    preview: InlinePreview,
    row_id: &str,
    font_size: f32,
    p: Palette,
) -> gpui::AnyElement {
    let scale = Scale::new(font_size);
    let thumb_w = INLINE_PREVIEW_H * 16. / 9.;
    let border = rgb(p.panel_border());
    let mut card = h_flex()
        .id(SharedString::from(format!("inline-preview-{row_id}")))
        .h(px(INLINE_PREVIEW_H))
        .max_w(px(360.))
        .my_1()
        .overflow_hidden()
        .items_stretch()
        .bg(rgb(p.panel_bg))
        .border_1()
        .border_color(border)
        .rounded_md()
        .cursor_pointer();

    let thumb = div()
        .flex_none()
        .w(px(thumb_w))
        .h_full()
        .bg(rgb(p.panel_bg));
    card = card.child(match &preview.thumbnail_url {
        Some(url) => thumb
            .child(
                img(url.clone())
                    .w_full()
                    .h_full()
                    .object_fit(gpui::ObjectFit::Cover),
            )
            .into_any_element(),
        None if preview.thumbnail_hidden => thumb
            .flex()
            .items_center()
            .justify_center()
            .text_color(rgb(p.timestamp))
            .child("🕶")
            .into_any_element(),
        None => thumb.into_any_element(),
    });

    let text = v_flex()
        .flex_1()
        .min_w_0()
        .px_2()
        .py_1()
        .justify_center()
        .gap_0p5()
        .child(
            div()
                .font_weight(FontWeight::MEDIUM)
                .text_size(px(scale.small))
                .line_height(px(scale.small * 1.25))
                .line_clamp(2)
                .child(preview.title),
        )
        .when(!preview.meta.is_empty(), |c| {
            c.child(
                div()
                    .text_size(px(scale.small * 0.92))
                    .text_color(rgb(p.timestamp))
                    .overflow_hidden()
                    .truncate()
                    .child(preview.meta),
            )
        });
    card = card.child(text);

    let url = preview.url;
    card.on_click(move |_, window, cx| confirm_open_url(url.clone(), window, cx))
        .into_any_element()
}

/// A row's left-side moderation-button strip. Uses hoisted `RuntimeSnapshot`,
/// `Palette`, and `chrome_hover` when supplied via [`RenderSnapshot`], so hot
/// row loops acquire zero global `RwLock`s and format button tooltips lazily on
/// hover.
#[allow(clippy::too_many_arguments)]
fn mod_button_strip(
    msg: &Message,
    ids: &RowIds,
    scale: Scale,
    platforms: &[Platform],
    row_moderated: bool,
    delegate: Rc<dyn RowDelegate>,
    msg_id: SharedString,
    hoisted_settings: Option<&Arc<crate::settings::RuntimeSnapshot>>,
    p: Palette,
    chrome_hover: gpui::Hsla,
) -> gpui::AnyElement {
    let settings = match hoisted_settings {
        Some(snap) => Arc::clone(snap),
        None => crate::settings::snapshot(),
    };
    let echo = msg.id.starts_with("echo-");
    let buttons: Vec<gpui::AnyElement> = settings
        .mod_buttons
        .iter()
        .enumerate()
        .filter(|(_, b)| b.platform.is_none_or(|plat| platforms.contains(&plat)))
        .enumerate()
        .map(|(visible_idx, (raw_idx, b))| {
            let real = row_moderated
                && b.platform.is_none_or(|plat| plat == msg.platform)
                && crate::commands::supported_on(&b.command, msg.platform)
                && !(echo && crate::commands::needs_msg_id(&b.command))
                && !(msg.platform == Platform::Twitch
                    && crate::session::twitch_scope_missing(
                        crate::commands::twitch_scopes_for_template(&b.command),
                    ));
            mod_button_chip(
                ids.mod_button(visible_idx),
                &settings,
                raw_idx,
                b,
                msg.platform,
                scale,
                delegate.clone(),
                msg_id.clone(),
                !real,
                p,
                chrome_hover,
            )
        })
        .collect();
    if buttons.is_empty() {
        return gpui::Empty.into_any_element();
    }
    let size = mod_button_size(scale);
    image_line_box(scale, size)
        .flex_none()
        .mr_1()
        .child(h_flex().gap_px().children(buttons))
        .into_any_element()
}

/// One moderation button's square size at this font scale.
fn mod_button_size(scale: Scale) -> f32 {
    scale.badge + 4.0
}

#[allow(clippy::too_many_arguments)]
fn mod_button_chip(
    id: (SharedString, usize),
    settings: &Arc<crate::settings::RuntimeSnapshot>,
    raw_idx: usize,
    button: &crate::settings::ModButton,
    platform: Platform,
    scale: Scale,
    delegate: Rc<dyn RowDelegate>,
    msg_id: SharedString,
    ghost: bool,
    p: Palette,
    chrome_hover: gpui::Hsla,
) -> gpui::AnyElement {
    let size = mod_button_size(scale);
    let face = match crate::assets::mod_icon_path(&button.icon) {
        Some(path) => gpui::svg()
            .path(path)
            .size(px(scale.badge * 0.8))
            .flex_none()
            .text_color(rgb(p.timestamp))
            .into_any_element(),
        None => div()
            .text_size(px(scale.small * 0.9))
            .child(SharedString::from(button.icon.clone()))
            .into_any_element(),
    };
    let base = no_strike(
        div()
            .id(id)
            .flex_none()
            .min_w(px(size))
            .h(px(size))
            .px_0p5()
            .flex()
            .items_center()
            .justify_center()
            .rounded_sm()
            .child(face),
    );
    if ghost {
        return base.invisible().into_any_element();
    }
    let settings_for_tip = Arc::clone(settings);
    let settings_for_click = Arc::clone(settings);
    base.cursor_pointer()
        .text_color(rgb(p.timestamp))
        .hover(move |s| s.bg(chrome_hover).text_color(rgb(p.default_name)))
        .tooltip(move |window, cx| {
            let button = &settings_for_tip.mod_buttons[raw_idx];
            let name = if button.name.is_empty() {
                button.command.as_str()
            } else {
                button.name.as_str()
            };
            let note = (platform == Platform::YouTube)
                .then(|| crate::commands::youtube_note(&button.command))
                .flatten();
            let tip: SharedString = match note {
                Some(note) => format!("{name}\n{note}").into(),
                None => SharedString::from(name.to_owned()),
            };
            Tooltip::new(tip).build(window, cx)
        })
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            cx.stop_propagation();
            delegate.on_mod_click(
                platform,
                &msg_id,
                &settings_for_click.mod_buttons[raw_idx].command,
                window,
                cx,
            );
        })
        .into_any_element()
}

#[derive(Clone, Copy)]
enum HoverKind {
    Pin,
    Reply,
}

/// One action chip in a row's hover overlay (pin, "↩ reply").
#[allow(clippy::too_many_arguments)]
fn hover_action(
    id: impl Into<gpui::ElementId>,
    icon: Option<&'static str>,
    label: &'static str,
    scale: Scale,
    p: Palette,
    hover_bg: gpui::Hsla,
    delegate: Rc<dyn RowDelegate>,
    kind: HoverKind,
    platform: Platform,
    msg_id: SharedString,
) -> gpui::AnyElement {
    no_strike(
        div()
            .id(id)
            .flex_none()
            .flex()
            .items_center()
            .gap_0p5()
            .px_1p5()
            .rounded_sm()
            .cursor_pointer()
            .text_size(px(scale.small))
            .text_color(rgb(p.timestamp))
            .hover(move |s| s.bg(hover_bg).text_color(rgb(p.default_name)))
            .when_some(icon, |chip, path| {
                chip.child(
                    gpui::svg()
                        .path(path)
                        .size(px(scale.small))
                        .flex_none()
                        .text_color(rgb(p.timestamp)),
                )
            })
            .child(SharedString::from(label)),
    )
    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
        match kind {
            HoverKind::Pin => delegate.on_pin_click(platform, &msg_id, window, cx),
            HoverKind::Reply => delegate.on_reply_click(platform, &msg_id, window, cx),
        }
        cx.stop_propagation();
    })
    .into_any_element()
}

/// Longest reply-parent body shown inline before it's truncated with an ellipsis.
const REPLY_PREVIEW_CHARS: usize = 80;

/// Truncates `s` to at most `max_chars` scalar values in a single pass,
/// returning the prefix slice and whether truncation occurred.
fn truncate_chars(s: &str, max_chars: usize) -> (&str, bool) {
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => (&s[..byte_idx], true),
        None => (s, false),
    }
}

/// The muted "↪ replying to @name: text" line shown above a reply. Renders
/// inline emotes when the parent carried parsed emote elements (Kick native
/// `[emote:id:name]` emotes and resolved 3rd-party emotes), falling back to a
/// plain truncated string otherwise.
fn reply_line(
    reply: &ReplyParent,
    platform: Platform,
    scale: Scale,
    p: Palette,
    thread_click: Option<(Rc<dyn RowDelegate>, SharedString)>,
    id_seed: u64,
) -> impl IntoElement {
    let parsed_fallback;
    let elements: &[MessageElement] = if !reply.elements.is_empty() {
        &reply.elements
    } else if platform == Platform::Kick && reply.text.contains("[emote:") {
        parsed_fallback = bks_kick::parse_content(&reply.text, None);
        &parsed_fallback
    } else {
        &[]
    };
    let has_emote = elements
        .iter()
        .any(|el| matches!(el, MessageElement::Emote(_)));

    let content: gpui::Div = if has_emote {
        let emote_h = (scale.small * 1.45).round().max(14.0);
        h_flex()
            .w_full()
            .min_w_0()
            .items_center()
            .overflow_hidden()
            .text_size(px(scale.small))
            .text_color(rgb(p.reply))
            .child(div().flex_none().mr_1().child(SharedString::from(format!(
                "↪ replying to @{}:",
                reply.author
            ))))
            .children(reply_line_tokens(
                elements,
                emote_h,
                REPLY_PREVIEW_CHARS,
                ("reply-line-emote", id_seed),
            ))
    } else {
        const PREFIX: &str = "↪ replying to @";
        const SEP: &str = ": ";
        let (preview, truncated) = truncate_chars(&reply.text, REPLY_PREVIEW_CHARS);
        let mut text = String::with_capacity(
            PREFIX.len()
                + reply.author.len()
                + SEP.len()
                + preview.len()
                + usize::from(truncated) * '…'.len_utf8(),
        );
        text.push_str(PREFIX);
        text.push_str(&reply.author);
        text.push_str(SEP);
        text.push_str(preview);
        if truncated {
            text.push('…');
        }
        div()
            .text_size(px(scale.small))
            .text_color(rgb(p.reply))
            .child(SharedString::from(text))
    };

    match thread_click {
        Some((delegate, msg_id)) => content
            .id(("reply-thread-line", id_seed as usize))
            .cursor_pointer()
            .hover(|s| s.underline())
            .on_mouse_down(
                MouseButton::Left,
                move |ev: &gpui::MouseDownEvent, window: &mut Window, cx: &mut App| {
                    cx.stop_propagation();
                    delegate.on_thread_click(&msg_id, ev.position, window, cx)
                },
            )
            .into_any_element(),
        None => content.into_any_element(),
    }
}

/// The inline preview of a parent message (words + emotes) for the "replying to"
/// bar above the input.
pub fn render_reply_preview(
    elements: &[MessageElement],
    font_size: f32,
    id_seed: u64,
) -> impl IntoElement {
    let scale = Scale::new(font_size);
    h_flex()
        .min_w_0()
        .items_center()
        .overflow_hidden()
        .children(inline_tokens(
            elements,
            scale,
            ("reply-preview-emote", id_seed),
        ))
}

/// One compact line of a reply thread ("name: message with emotes inline") for
/// the thread context shown in the reply bar.
pub fn render_thread_line(
    msg: &Message,
    font_size: f32,
    id_seed: u64,
    highlight: bool,
    name_click: Option<NameClick>,
) -> impl IntoElement {
    let scale = Scale::new(font_size);
    let name_color = author_name_color(&msg.author);
    let name_text = SharedString::from(format!("{}:", msg.author.chat_name(msg.platform)));
    let name = div()
        .flex_none()
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(name_color));
    let name = match name_click {
        Some(cb) => name
            .id(("thread-line-name", id_seed as usize))
            .cursor_pointer()
            .hover(|s| s.underline())
            .child(name_text)
            .on_mouse_down(
                MouseButton::Left,
                move |_, window: &mut Window, cx: &mut App| cb(window, cx),
            )
            .into_any_element(),
        None => name.child(name_text).into_any_element(),
    };
    h_flex()
        .w_full()
        .min_w_0()
        .items_baseline()
        .gap_1()
        .px_1()
        .when(highlight, |row| {
            let p = palette();
            row.bg(rgb(blend(p.panel_bg, p.reply, 0.18)))
                .rounded_sm()
                .border_l_2()
                .border_color(rgb(p.reply))
        })
        .child(name)
        .child(
            div().flex_1().min_w_0().overflow_hidden().child(
                h_flex()
                    .min_w_0()
                    .items_center()
                    .overflow_hidden()
                    .children(inline_tokens(
                        &msg.elements,
                        scale,
                        ("thread-line-emote", id_seed),
                    )),
            ),
        )
}

#[cfg(test)]
mod tests {
    use super::{
        RowFlags, RowHandlers, SuspiciousTag, render_message, render_message_plain,
        resolve_message_highlight,
    };
    use crate::render::palette::DARK;
    use crate::selectable::{Selection, TextStyleSamples};
    use bks_core::{
        Author, Emote, EmoteTooltip, LinkData, Message, MessageAnimation, MessageEffect,
        MessageElement, NamePaint, PaintKind, PaintStop, Platform,
    };
    use gpui::{
        Context, IntoElement, Render, TestAppContext, VisualTestContext, Window, div, prelude::*,
    };

    fn base_message() -> Message {
        Message {
            id: "msg-1".into(),
            platform: Platform::Twitch,
            channel: "chan".into(),
            timestamp: chrono::Utc::now(),
            author: Author {
                user_id: "42".into(),
                login: "alice".into(),
                display_name: "Alice".into(),
                color: None,
                badges: Vec::new(),
            },
            raw_text: "hello world".into(),
            elements: vec![MessageElement::Text {
                text: "hello world".into(),
                color: None,
            }],
            is_action: false,
            first_message: false,
            highlighted: false,
            reply: None,
            historical: false,
            returning_chatter: false,
            effect: None,
            source: None,
            reward_id: None,
        }
    }

    #[test]
    fn resolve_message_highlight_precedence_and_mention_pill_omission() {
        let p = DARK;
        let mut msg = base_message();

        // Plain message: neither tint nor corner pill.
        let h = resolve_message_highlight(&msg, false, None, true, p);
        assert_eq!(h.row_tint, None);
        assert_eq!(h.corner_label, None);

        // Animated effect (lowest tier).
        msg.effect = Some(MessageEffect::Animated(MessageAnimation::Simmer));
        let h = resolve_message_highlight(&msg, false, None, true, p);
        assert_eq!(
            h.row_tint,
            Some(p.highlight_effect(MessageAnimation::Simmer))
        );
        assert_eq!(
            h.corner_label,
            Some((
                "MESSAGE EFFECT".into(),
                p.highlight_effect(MessageAnimation::Simmer).1
            ))
        );

        // Highlighted outranks animated effect.
        msg.highlighted = true;
        let h = resolve_message_highlight(&msg, false, None, true, p);
        assert_eq!(h.row_tint, Some(p.highlight_highlighted()));
        assert_eq!(
            h.corner_label,
            Some(("HIGHLIGHTED".into(), p.highlight_highlighted().1))
        );

        // Returning chatter outranks highlighted only when `show_returning_chatter` is true.
        msg.returning_chatter = true;
        let h_hidden = resolve_message_highlight(&msg, false, None, false, p);
        assert_eq!(h_hidden.row_tint, Some(p.highlight_highlighted()));
        assert_eq!(
            h_hidden.corner_label,
            Some(("HIGHLIGHTED".into(), p.highlight_highlighted().1))
        );
        let h_shown = resolve_message_highlight(&msg, false, None, true, p);
        assert_eq!(h_shown.row_tint, Some(p.highlight_returning_chatter()));
        assert_eq!(
            h_shown.corner_label,
            Some((
                "RETURNING CHATTER".into(),
                p.highlight_returning_chatter().1
            ))
        );

        // First message outranks returning chatter.
        msg.first_message = true;
        let h = resolve_message_highlight(&msg, false, None, true, p);
        assert_eq!(h.row_tint, Some(p.highlight_first_message()));
        assert_eq!(
            h.corner_label,
            Some(("FIRST MESSAGE".into(), p.highlight_first_message().1))
        );

        // Mention outranks first message for the row tint, while intentionally
        // omitting a mention corner pill (keeping the FIRST MESSAGE pill).
        let h = resolve_message_highlight(&msg, true, None, true, p);
        assert_eq!(h.row_tint, Some(p.highlight_mention()));
        assert_eq!(
            h.corner_label,
            Some(("FIRST MESSAGE".into(), p.highlight_first_message().1))
        );

        // Mention alone has row tint and NO corner pill.
        let plain_msg = base_message();
        let h = resolve_message_highlight(&plain_msg, true, None, true, p);
        assert_eq!(h.row_tint, Some(p.highlight_mention()));
        assert_eq!(h.corner_label, None);

        // Suspicious outranks mention for both row tint and corner pill.
        let tag = SuspiciousTag {
            restricted: true,
            detail: "likely ban evader".into(),
        };
        let h = resolve_message_highlight(&msg, true, Some(&tag), true, p);
        assert_eq!(h.row_tint, Some(p.highlight_suspicious()));
        assert_eq!(
            h.corner_label,
            Some((
                "RESTRICTED · likely ban evader".into(),
                p.highlight_suspicious().1
            ))
        );

        let monitored = SuspiciousTag {
            restricted: false,
            detail: String::new(),
        };
        let h = resolve_message_highlight(&msg, true, Some(&monitored), true, p);
        assert_eq!(h.row_tint, Some(p.highlight_suspicious()));
        assert_eq!(
            h.corner_label,
            Some(("MONITORED".into(), p.highlight_suspicious().1))
        );
    }

    struct PlainTestView {
        msg: Message,
        cosmetics: bks_emotes::Cosmetics,
        selection: Option<Selection>,
    }

    impl Render for PlainTestView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let flags = RowFlags {
                cosmetics: Some(&self.cosmetics),
                ..Default::default()
            };
            if let Some(sel) = &self.selection {
                sel.begin_frame();
                let mut ordinal = 0usize;
                div()
                    .debug_selector(|| "selectable-row-root".to_string())
                    .w_full()
                    .child(render_message(
                        &self.msg,
                        flags,
                        16.0,
                        sel,
                        &mut ordinal,
                        RowHandlers::default(),
                    ))
            } else {
                div()
                    .debug_selector(|| "plain-row-root".to_string())
                    .w_full()
                    .child(render_message_plain(
                        &self.msg,
                        flags,
                        16.0,
                        RowHandlers::default(),
                    ))
            }
        }
    }

    #[gpui::test]
    fn render_message_plain_renders_without_selectable_wrappers(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
        });
        let mut msg = base_message();
        msg.elements = vec![
            MessageElement::Text {
                text: "hello ".into(),
                color: None,
            },
            MessageElement::Mention {
                login: "bob".into(),
            },
            MessageElement::Text {
                text: " ".into(),
                color: None,
            },
            MessageElement::Link(Box::new(LinkData {
                url: "https://example.com".into(),
                display_text: None,
            })),
            MessageElement::Emote(std::sync::Arc::new(Emote {
                id: "1".into(),
                name: "Kappa".into(),
                url: "https://example.com/kappa.png".into(),
                animated: false,
                tooltip: EmoteTooltip::provider("Twitch"),
            })),
        ];
        let cosmetics = bks_emotes::Cosmetics {
            paint: Some(NamePaint {
                name: "grad".into(),
                kind: PaintKind::Linear {
                    angle: 90.0,
                    stops: vec![
                        PaintStop {
                            at: 0.0,
                            color: 0xff0000,
                        },
                        PaintStop {
                            at: 1.0,
                            color: 0x0000ff,
                        },
                    ],
                },
            }),
            badge: None,
        };

        // 1. Plain rendering emits StyledText/images directly — zero SelectableText samples.
        let window_plain = cx.add_window(|_, cx| {
            cx.set_global(TextStyleSamples::default());
            PlainTestView {
                msg: msg.clone(),
                cosmetics: cosmetics.clone(),
                selection: None,
            }
        });
        let mut vcx_plain = VisualTestContext::from_window(window_plain.into(), cx);
        vcx_plain.run_until_parked();
        vcx_plain.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
        let plain_bounds = vcx_plain
            .debug_bounds("plain-row-root")
            .expect("plain row must lay out");
        assert!(plain_bounds.size.height > gpui::px(0.));
        vcx_plain.update(|_, cx| {
            let samples = cx.global::<TextStyleSamples>().0.borrow();
            assert!(
                samples.is_empty(),
                "render_message_plain must not wrap text in SelectableText, got {samples:?}"
            );
        });

        // 2. Selectable rendering emits SelectableText tokens as before.
        let sel = Selection::new();
        let window_sel = cx.add_window(|_, cx| {
            cx.set_global(TextStyleSamples::default());
            PlainTestView {
                msg,
                cosmetics,
                selection: Some(sel.clone()),
            }
        });
        let mut vcx_sel = VisualTestContext::from_window(window_sel.into(), cx);
        vcx_sel.run_until_parked();
        vcx_sel.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
        let sel_bounds = vcx_sel
            .debug_bounds("selectable-row-root")
            .expect("selectable row must lay out");
        assert!(sel_bounds.size.height > gpui::px(0.));
        vcx_sel.update(|_, cx| {
            let samples = cx.global::<TextStyleSamples>().0.borrow();
            assert!(
                !samples.is_empty(),
                "render_message should still emit SelectableText tokens"
            );
        });
    }

    #[gpui::test]
    fn kick_reply_line_renders_inline_emotes_for_parsed_and_raw_parents(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
        });
        let mut msg = base_message();
        msg.platform = Platform::Kick;
        msg.reply = Some(Box::new(bks_core::ReplyParent {
            author: "WarRith".into(),
            text: "collectiblesdamn".into(),
            elements: bks_kick::parse_content("[emote:5747877:collectiblesdamn]", None),
            parent_id: Some("p1".into()),
            thread_root_id: Some("p1".into()),
        }));

        let window = cx.add_window(|_, _| PlainTestView {
            msg: msg.clone(),
            cosmetics: bks_emotes::Cosmetics::default(),
            selection: None,
        });
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
        let bounds = vcx
            .debug_bounds("plain-row-root")
            .expect("kick reply row with parsed emote must lay out");
        assert!(bounds.size.height > gpui::px(0.));

        // Fallback path: raw Kick `[emote:id:name]` text with empty `elements`.
        let mut fallback_msg = msg;
        fallback_msg.reply = Some(Box::new(bks_core::ReplyParent {
            author: "WarRith".into(),
            text: "[emote:5747877:collectiblesdamn]".into(),
            elements: Vec::new(),
            parent_id: Some("p1".into()),
            thread_root_id: Some("p1".into()),
        }));
        let window_fb = cx.add_window(|_, _| PlainTestView {
            msg: fallback_msg,
            cosmetics: bks_emotes::Cosmetics::default(),
            selection: None,
        });
        let mut vcx_fb = VisualTestContext::from_window(window_fb.into(), cx);
        vcx_fb.run_until_parked();
        vcx_fb.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
        let fb_bounds = vcx_fb
            .debug_bounds("plain-row-root")
            .expect("kick reply row with raw emote fallback must lay out");
        assert!(fb_bounds.size.height > gpui::px(0.));
    }

    #[test]
    fn row_delegate_defaults_and_callback_adapter_dispatch() {
        use super::{CallbackDelegate, RowDelegate};
        use std::cell::Cell;
        use std::rc::Rc;

        // A minimal delegate only needs to override the methods it cares about.
        struct NoOpDelegate;
        impl RowDelegate for NoOpDelegate {}
        let _noop: &dyn RowDelegate = &NoOpDelegate;

        let hovered = Rc::new(Cell::new(false));
        let hovered_clone = Rc::clone(&hovered);
        let adapter = CallbackDelegate(RowHandlers {
            link_hover: Some(Rc::new(move |_| hovered_clone.set(true))),
            ..Default::default()
        });
        let cx = gpui::TestAppContext::single();
        cx.update(|cx| {
            adapter.on_link_hover(cx);
        });
        assert!(hovered.get());
    }
}
