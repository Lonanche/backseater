//! System notices, day dividers, selectable error rows, AutoMod review rows,
//! and stream live/offline notices.

use bks_core::Platform;
use bks_platform::AutoModStatus;
use gpui::prelude::*;
use gpui::{App, MouseButton, SharedString, Window, div, px, rgb};
use gpui_component::{h_flex, v_flex};

use super::palette::{Palette, palette};
use super::tokens::{
    AutoModClick, MentionClick, RenderCtx, RowIds, Scale, platform_badge, push_text_words,
    stable_id, text_token,
};
use crate::selectable::Selection;

/// A connector notice (connected, errors, ...), rendered muted.
#[allow(dead_code)]
pub fn render_system(text: &str, font_size: f32) -> impl IntoElement {
    render_system_with_palette(None, text, font_size, palette())
}

pub(crate) fn render_system_with_palette(
    platform: Option<Platform>,
    text: &str,
    font_size: f32,
    p: Palette,
) -> impl IntoElement {
    let scale = Scale::new(font_size);
    match platform {
        Some(platform) => {
            let small_line = (scale.small * 1.35).round();
            let icon_size = scale.small.round().max(11.0);
            let badge: gpui::AnyElement = match crate::assets::platform_icon_url(platform) {
                Some(url) => {
                    let (w, h) = crate::assets::platform_icon_size(platform, icon_size);
                    let top = ((small_line - h) / 2.0).floor().max(0.0);
                    h_flex()
                        .h(px(small_line))
                        .items_start()
                        .pt(px(top))
                        .flex_none()
                        .mr_1()
                        .child(
                            gpui::img(SharedString::from(url))
                                .id(SharedString::from(format!("sys-{}", platform.label())))
                                .w(px(w))
                                .h(px(h)),
                        )
                        .into_any_element()
                }
                None => h_flex()
                    .h(px(small_line))
                    .items_center()
                    .flex_none()
                    .mr_1()
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(rgb(platform.color().to_u32()))
                    .child(SharedString::from(crate::assets::platform_glyph(platform)))
                    .into_any_element(),
            };
            h_flex()
                .w_full()
                .min_w_0()
                .items_start()
                .text_size(px(scale.small))
                .line_height(px(small_line))
                .text_color(rgb(p.system))
                .child(badge)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(SharedString::from(text.to_string())),
                )
                .into_any_element()
        }
        None => div()
            .text_size(px(scale.small))
            .text_color(rgb(p.system))
            .child(SharedString::from(text.to_string()))
            .into_any_element(),
    }
}

/// A full-width date band drawn above the first row of each new local calendar
/// day ("Wednesday, July 16, 2026" between hairlines).
#[allow(dead_code)]
pub fn render_day_divider(label: &str, font_size: f32) -> impl IntoElement {
    render_day_divider_with_palette(label, font_size, palette())
}

pub(crate) fn render_day_divider_with_palette(
    label: &str,
    font_size: f32,
    p: Palette,
) -> impl IntoElement {
    let scale = Scale::new(font_size);
    let hairline = || {
        div()
            .flex_1()
            .h(px(1.0))
            .bg(gpui::rgba((p.timestamp << 8) | 0x55))
    };
    h_flex()
        .w_full()
        .min_w_0()
        .items_center()
        .gap_2()
        .py_1()
        .child(hairline())
        .child(
            div()
                .flex_none()
                .text_size(px(scale.small))
                .text_color(rgb(p.timestamp))
                .child(SharedString::from(label.to_string())),
        )
        .child(hairline())
}

/// A user-facing error: a red-tinted row whose text is drag-selectable, with a
/// small "⧉ copy" affordance that writes the full text to the clipboard.
#[allow(dead_code)]
pub fn render_error(
    text: &str,
    action: Option<(&str, &str)>,
    font_size: f32,
    selection: &Selection,
    ordinal: &mut usize,
) -> impl IntoElement {
    render_error_with_palette(text, action, font_size, selection, ordinal, palette())
}

pub(crate) fn render_error_with_palette(
    text: &str,
    action: Option<(&str, &str)>,
    font_size: f32,
    selection: &Selection,
    ordinal: &mut usize,
    p: Palette,
) -> impl IntoElement {
    let scale = Scale::new(font_size);
    let ids = RowIds::new(format!("err:{}", stable_id(text)));
    let ctx = RenderCtx {
        ids: &ids,
        selection: Some(selection),
        palette: p,
    };

    let mut tokens: Vec<gpui::AnyElement> = Vec::new();
    tokens.push(text_token(
        &ctx,
        ordinal,
        "⚠ ".to_string(),
        Some(p.error_text),
        false,
        true,
    ));
    push_text_words(&mut tokens, &ctx, ordinal, text, Some(p.error_text));

    let action_chip = action
        .filter(|(_, url)| url.starts_with("https://") || url.starts_with("http://"))
        .map(|(label, url)| {
            let url = url.to_string();
            let sel = selection.clone();
            div()
                .id(SharedString::from(format!(
                    "err-action:{}",
                    stable_id(text)
                )))
                .flex_none()
                .ml_2()
                .px_1p5()
                .rounded_sm()
                .border_1()
                .border_color(rgb(p.error_text))
                .cursor_pointer()
                .text_size(px(scale.small))
                .text_color(rgb(p.error_text))
                .hover(|s| s.opacity(0.8))
                .child(SharedString::from(label.to_string()))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_up(MouseButton::Left, move |_, _window, cx| {
                    if !sel.has_selection() {
                        cx.open_url(&url);
                    }
                })
        });

    let copy_text = text.to_string();
    let copy = div()
        .id(SharedString::from(format!("err-copy:{}", stable_id(text))))
        .flex_none()
        .ml_2()
        .px_1()
        .rounded_sm()
        .cursor_pointer()
        .text_size(px(scale.small))
        .text_color(rgb(p.timestamp))
        .hover(move |s| s.text_color(rgb(p.error_text)))
        .child(SharedString::from("⧉ copy"))
        .on_mouse_up(MouseButton::Left, move |_, _window, cx| {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy_text.clone()));
        });

    h_flex()
        .w_full()
        .min_w_0()
        .items_start()
        .text_size(px(scale.font))
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .flex_wrap()
                .items_start()
                .children(tokens),
        )
        .children(action_chip)
        .child(copy)
}

/// A small outlined action chip for the AutoMod row (Allow / Deny).
fn automod_chip(
    id: String,
    label: &'static str,
    color: u32,
    font_size: f32,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> gpui::AnyElement {
    div()
        .id(SharedString::from(id))
        .flex_none()
        .px_2()
        .rounded_sm()
        .border_1()
        .border_color(rgb(color))
        .cursor_pointer()
        .text_size(px(font_size))
        .text_color(rgb(color))
        .hover(|s| s.opacity(0.75))
        .child(SharedString::from(label))
        .on_mouse_up(MouseButton::Left, move |_, window, cx| on_click(window, cx))
        .into_any_element()
}

/// A message AutoMod held for review: an amber-tinted row naming the chatter and
/// why it was held, the held text (selectable), and Allow/Deny chips.
#[allow(clippy::too_many_arguments, dead_code)]
pub fn render_automod(
    message_id: &str,
    user: &str,
    text: &str,
    reason: &str,
    resolved: Option<(AutoModStatus, &str)>,
    font_size: f32,
    selection: &Selection,
    ordinal: &mut usize,
    on_action: AutoModClick,
    name_click: Option<&MentionClick>,
) -> impl IntoElement {
    render_automod_with_palette(
        message_id,
        user,
        text,
        reason,
        resolved,
        font_size,
        selection,
        ordinal,
        on_action,
        name_click,
        palette(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_automod_with_palette(
    message_id: &str,
    user: &str,
    text: &str,
    reason: &str,
    resolved: Option<(AutoModStatus, &str)>,
    font_size: f32,
    selection: &Selection,
    ordinal: &mut usize,
    on_action: AutoModClick,
    name_click: Option<&MentionClick>,
    p: Palette,
) -> impl IntoElement {
    let scale = Scale::new(font_size);
    let ids = RowIds::new(format!("automod:{message_id}"));
    let ctx = RenderCtx {
        ids: &ids,
        selection: Some(selection),
        palette: p,
    };

    let mut header: Vec<gpui::AnyElement> = Vec::new();
    header.push(text_token(
        &ctx,
        ordinal,
        "⛨ ".to_string(),
        Some(p.automod_text),
        false,
        true,
    ));
    push_text_words(
        &mut header,
        &ctx,
        ordinal,
        "AutoMod held a message from ",
        Some(p.automod_text),
    );
    header.push(automod_name_token(
        &ctx,
        ordinal,
        user,
        p.automod_text,
        name_click,
    ));
    push_text_words(
        &mut header,
        &ctx,
        ordinal,
        &format!(" ({reason}):"),
        Some(p.automod_text),
    );
    let mut body: Vec<gpui::AnyElement> = Vec::new();
    push_text_words(&mut body, &ctx, ordinal, text, None);

    let actions: gpui::AnyElement = match resolved {
        Some((status, moderator)) => {
            let (line, color) = match status {
                AutoModStatus::Approved => (
                    if moderator.is_empty() {
                        "✔ allowed".to_string()
                    } else {
                        format!("✔ allowed by {moderator}")
                    },
                    p.automod_allow,
                ),
                AutoModStatus::Denied => (
                    if moderator.is_empty() {
                        "✖ denied".to_string()
                    } else {
                        format!("✖ denied by {moderator}")
                    },
                    p.automod_deny,
                ),
                AutoModStatus::Expired => ("expired unreviewed".to_string(), p.timestamp),
            };
            div()
                .text_size(px(scale.small))
                .text_color(rgb(color))
                .child(SharedString::from(line))
                .into_any_element()
        }
        None => {
            let allow = {
                let on_action = on_action.clone();
                let id = message_id.to_string();
                automod_chip(
                    format!("automod-allow:{message_id}"),
                    "✔ Allow",
                    p.automod_allow,
                    scale.small,
                    move |window, cx| on_action(&id, true, window, cx),
                )
            };
            let deny = {
                let id = message_id.to_string();
                automod_chip(
                    format!("automod-deny:{message_id}"),
                    "✖ Deny",
                    p.automod_deny,
                    scale.small,
                    move |window, cx| on_action(&id, false, window, cx),
                )
            };
            h_flex().gap_2().child(allow).child(deny).into_any_element()
        }
    };

    h_flex()
        .w_full()
        .min_w_0()
        .items_start()
        .text_size(px(scale.font))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(
                    h_flex()
                        .min_w_0()
                        .flex_wrap()
                        .items_start()
                        .children(header),
                )
                .child(h_flex().min_w_0().flex_wrap().items_start().children(body))
                .child(actions),
        )
}

fn automod_name_token(
    ctx: &RenderCtx,
    ordinal: &mut usize,
    user: &str,
    color: u32,
    name_click: Option<&MentionClick>,
) -> gpui::AnyElement {
    let click_ord = *ordinal;
    let inner = text_token(ctx, ordinal, user.to_string(), Some(color), false, false);
    match name_click {
        Some(cb) => {
            let cb = cb.clone();
            let login = user.to_string();
            let sel = ctx.selection.cloned();
            div()
                .id(ctx.ids.token(click_ord))
                .cursor_pointer()
                .border_b_1()
                .border_color(gpui::transparent_black())
                .hover(move |s| s.border_color(rgb(color)))
                .on_mouse_up(MouseButton::Left, move |_, window, cx| {
                    if !sel.as_ref().is_some_and(Selection::has_selection) {
                        cb(&login, window, cx);
                    }
                })
                .child(inner)
                .into_any_element()
        }
        None => inner,
    }
}

/// A stream live/offline notice: a highlighted row with the platform icon and a
/// short message.
#[allow(dead_code)]
pub fn render_live(
    platform: Platform,
    live: bool,
    title: &str,
    font_size: f32,
) -> impl IntoElement {
    render_live_with_palette(platform, live, title, font_size, palette())
}

pub(crate) fn render_live_with_palette(
    platform: Platform,
    live: bool,
    title: &str,
    font_size: f32,
    p: Palette,
) -> impl IntoElement {
    let scale = Scale::new(font_size);
    let (_, fg) = p.highlight_live(live);
    let text = if live {
        if title.trim().is_empty() {
            format!("● {} stream is live", platform.label())
        } else {
            format!("● {} stream is live — {title}", platform.label())
        }
    } else {
        format!("○ {} stream went offline", platform.label())
    };

    h_flex()
        .w_full()
        .min_w_0()
        .items_start()
        .line_height(px(scale.line))
        .text_color(rgb(fg))
        .text_size(px(scale.font))
        .child(platform_badge(platform, scale).flex_none().mr_1())
        .child(div().flex_1().min_w_0().child(SharedString::from(text)))
}
