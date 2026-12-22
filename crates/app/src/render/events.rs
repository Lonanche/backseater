//! Public channel event rows (`render_event`, `render_event_compact`) and
//! attached resub/redemption message lines unified onto the shared token
//! renderer (`selection = None`).

use std::rc::Rc;

use bks_core::{Message, MessageElement, Platform};
use bks_platform::EventKind;
use gpui::prelude::*;
use gpui::{App, FontWeight, MouseButton, SharedString, Window, div, px, rgb};
use gpui_component::{h_flex, v_flex};

use super::palette::{Palette, author_name_color_on, blend, palette};
use super::tokens::{
    ElementHandlers, HIGHLIGHT_INSET, MentionClick, RenderCtx, RowDelegate, RowIds, Scale,
    author_badge_elements, donation_provider_badge, format_local_hhmm, image_line_box, inline_link,
    line_box, name_token, platform_badge, push_message_elements, resolved_paint, source_badge,
    split_words_iter, stable_id,
};

/// Shared donation pill/message visual constants (reconciling the full chat
/// event row and compact events-panel row onto the same proportions and blends
/// as [`donation_provider_badge`]).
const DONATION_PILL_BG_BLEND: f32 = 0.80;
const DONATION_PILL_BORDER_BLEND: f32 = 0.35;
const DONATION_TEST_FONT_SCALE: f32 = 0.80;
const DONATION_MSG_FONT_SCALE: f32 = 0.93;

struct DonationHeader<'a> {
    donor: &'a str,
    amount: &'a str,
    provider: bks_platform::DonationProvider,
    is_test: bool,
    accent: u32,
    surface_bg: u32,
    compact: bool,
}

/// Shared donation header tokens (`donor`, optional `"donated"`, amount pill,
/// provider label, optional `"TEST"` chip) used by both chat event rows and
/// compact events-panel rows.
fn donation_header_tokens(
    don: DonationHeader<'_>,
    scale: Scale,
    p: Palette,
    chrome_hover: gpui::Hsla,
) -> Vec<gpui::AnyElement> {
    let pill_h = (scale.line - 2.0).max(17.0);
    let pill_font = scale.font;
    let test_h = (scale.icon * 0.92).round().max(13.0).min(pill_h);
    let test_font = (scale.small * DONATION_TEST_FONT_SCALE).max(9.0);

    let mut tokens = Vec::with_capacity(5);
    tokens.push(
        div()
            .font_weight(FontWeight::SEMIBOLD)
            .child(SharedString::from(don.donor.to_string()))
            .into_any_element(),
    );
    if !don.compact {
        tokens.push(
            div()
                .text_color(rgb(p.timestamp))
                .child("donated")
                .into_any_element(),
        );
    }
    if !don.amount.is_empty() {
        tokens.push(
            image_line_box(scale, pill_h)
                .child(
                    div()
                        .h(px(pill_h))
                        .px_1p5()
                        .pb(px(1.0))
                        .rounded_sm()
                        .flex()
                        .items_center()
                        .bg(rgb(blend(
                            don.accent,
                            don.surface_bg,
                            DONATION_PILL_BG_BLEND,
                        )))
                        .border_1()
                        .border_color(rgb(blend(
                            don.accent,
                            don.surface_bg,
                            DONATION_PILL_BORDER_BLEND,
                        )))
                        .text_size(px(pill_font))
                        .line_height(px(pill_font))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(don.accent))
                        .child(SharedString::from(don.amount.to_string())),
                )
                .into_any_element(),
        );
    }
    let provider_label: SharedString = if don.compact {
        SharedString::from(don.provider.label())
    } else {
        SharedString::from(format!("via {}", don.provider.label()))
    };
    tokens.push(
        div()
            .text_color(rgb(p.timestamp))
            .child(provider_label)
            .into_any_element(),
    );
    if don.is_test {
        tokens.push(
            image_line_box(scale, test_h)
                .child(
                    div()
                        .h(px(test_h))
                        .px_1()
                        .pb(px(1.0))
                        .rounded_sm()
                        .flex()
                        .items_center()
                        .bg(chrome_hover)
                        .text_size(px(test_font))
                        .line_height(px(test_font))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(p.timestamp))
                        .child("TEST"),
                )
                .into_any_element(),
        );
    }
    tokens
}

/// Minimal `RowDelegate` adapter for attached event message lines, which only
/// open usercards on author name or `@mention` clicks.
struct MentionOnlyDelegate(MentionClick);

impl RowDelegate for MentionOnlyDelegate {
    fn on_name_click(&self, _: Platform, login: &str, window: &mut Window, cx: &mut App) {
        (self.0)(login, window, cx);
    }

    fn on_mention_click(&self, _: Platform, login: &str, window: &mut Window, cx: &mut App) {
        (self.0)(login, window, cx);
    }
}

/// Extracts the clickable name from an event word, or `None` if the word isn't
/// a name to open a usercard for. A word is clickable when it's an `@mention` or
/// when it (stripped of surrounding punctuation) equals the event's `actor`.
fn event_name_login<'a>(word: &'a str, actor: Option<&str>) -> Option<&'a str> {
    let core = word
        .trim_matches(|c: char| !(c.is_alphanumeric() || c == '_'))
        .trim_start_matches('@');
    if core.is_empty() {
        return None;
    }
    let is_mention = word.trim_start().starts_with('@');
    let is_actor = actor.is_some_and(|a| a.eq_ignore_ascii_case(core));
    (is_mention || is_actor).then_some(core)
}

/// Fast-path check matching `bks_core::linkify`'s trigger prefixes so plain
/// event prose (even with trailing sentence periods) skips `linkify` and its
/// intermediate allocations altogether.
fn has_url_candidate(text: &str) -> bool {
    text.contains("://") || text.contains("www.")
}

fn push_event_words(
    tokens: &mut Vec<gpui::AnyElement>,
    text: &str,
    actor: Option<&str>,
    muted: bool,
    row_id: u64,
    mention_click: Option<&MentionClick>,
    p: Palette,
) {
    for word in split_words_iter(text) {
        let base = div().when(muted, |d| d.text_color(rgb(p.timestamp)));
        let token =
            match mention_click.and_then(|cb| event_name_login(word, actor).map(|l| (cb, l))) {
                Some((cb, login)) => {
                    let cb = cb.clone();
                    let login = login.to_string();
                    base.id(("event-name", row_id.wrapping_add(tokens.len() as u64)))
                        .when(muted, |d| d.text_color(rgb(p.link)))
                        .cursor_pointer()
                        .hover(|s| s.underline())
                        .on_mouse_up(MouseButton::Left, move |_, window, cx| {
                            cb(&login, window, cx);
                        })
                        .child(SharedString::from(word.to_string()))
                        .into_any_element()
                }
                None => base
                    .child(SharedString::from(word.to_string()))
                    .into_any_element(),
            };
        tokens.push(token);
    }
}

/// Builds the word-token elements for an event's text line, making the acting
/// user's name (`actor`) and any `@mention` clickable when a [`MentionClick`] is
/// supplied.
fn event_word_tokens(
    text: &str,
    actor: Option<&str>,
    muted: bool,
    row_id: u64,
    mention_click: Option<&MentionClick>,
    p: Palette,
) -> Vec<gpui::AnyElement> {
    let mut tokens = Vec::new();
    if !has_url_candidate(text) {
        push_event_words(&mut tokens, text, actor, muted, row_id, mention_click, p);
        return tokens;
    }
    let elements = bks_core::linkify(vec![MessageElement::Text {
        text: text.to_string(),
        color: None,
    }]);
    for element in elements {
        match element {
            MessageElement::Link(link) => {
                tokens.push(
                    inline_link(
                        ("event-link", row_id.wrapping_add(tokens.len() as u64)),
                        &link.url,
                        link.display(),
                        p,
                    )
                    .into_any_element(),
                );
            }
            MessageElement::Text { text, .. } => {
                push_event_words(&mut tokens, &text, actor, muted, row_id, mention_click, p);
            }
            _ => {}
        }
    }
    tokens
}

/// A public channel event (sub/gift/raid/watch-streak).
#[allow(clippy::too_many_arguments, dead_code)]
pub fn render_event(
    platform: Platform,
    kind: EventKind,
    text: &str,
    timestamp: Option<chrono::DateTime<chrono::Utc>>,
    message: Option<&Message>,
    cosmetics: Option<&bks_emotes::Cosmetics>,
    accent: Option<u32>,
    actor: Option<&str>,
    source: Option<&bks_core::MessageSource>,
    donation: Option<&crate::chatview::DonationRowDetails>,
    mention_click: Option<&MentionClick>,
    font_size: f32,
    panel: bool,
) -> impl IntoElement {
    render_event_with_palette(
        platform,
        kind,
        text,
        timestamp,
        message,
        cosmetics,
        accent,
        actor,
        source,
        donation,
        mention_click,
        font_size,
        panel,
        palette(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_event_with_palette(
    platform: Platform,
    kind: EventKind,
    text: &str,
    timestamp: Option<chrono::DateTime<chrono::Utc>>,
    message: Option<&Message>,
    cosmetics: Option<&bks_emotes::Cosmetics>,
    accent: Option<u32>,
    actor: Option<&str>,
    source: Option<&bks_core::MessageSource>,
    donation: Option<&crate::chatview::DonationRowDetails>,
    mention_click: Option<&MentionClick>,
    font_size: f32,
    panel: bool,
    p: Palette,
) -> impl IntoElement {
    let scale = Scale::new(font_size);
    let (bg, fg) = p.highlight_event(kind, accent);
    let chrome_hover = p.chrome_hover();

    let row_id = stable_id(text);
    let shared_source = source.and_then(|s| bks_twitch::shared_source(&s.id));

    let time = timestamp.map(format_local_hhmm);
    let badge = match donation {
        Some(don) => donation_provider_badge(don.provider, scale, p).flex_none(),
        None => platform_badge(platform, scale).flex_none(),
    };

    let content_el = if let Some(don) = donation {
        let donor = actor.unwrap_or("Anonymous");
        let accent_color = accent.unwrap_or_else(|| don.provider.accent_color());
        h_flex()
            .flex_1()
            .min_w_0()
            .flex_wrap()
            .items_start()
            .gap_1p5()
            .line_height(px(scale.line))
            .children(donation_header_tokens(
                DonationHeader {
                    donor,
                    amount: &don.amount,
                    provider: don.provider,
                    is_test: don.is_test,
                    accent: accent_color,
                    surface_bg: bg,
                    compact: false,
                },
                scale,
                p,
                chrome_hover,
            ))
            .into_any_element()
    } else {
        let tokens = event_word_tokens(text, actor, false, row_id, mention_click, p);
        h_flex()
            .flex_1()
            .min_w_0()
            .flex_wrap()
            .items_start()
            .line_height(px(scale.line))
            .children(tokens)
            .into_any_element()
    };

    let header = h_flex()
        .w_full()
        .min_w_0()
        .items_start()
        .line_height(px(scale.line))
        .when_some(time, |row, time| {
            row.child(
                line_box(scale)
                    .flex_none()
                    .mr_1()
                    .text_color(rgb(p.timestamp))
                    .child(time),
            )
        })
        .child(badge.mr_1())
        .children(
            source.map(|_| source_badge(shared_source.as_ref(), ("ev-source", row_id), scale, p)),
        )
        .child(content_el);

    let donation_msg = donation.and_then(|d| d.message.as_deref());

    v_flex()
        .w_full()
        .min_w_0()
        .when(panel, |pill| {
            pill.my_px()
                .px(px(HIGHLIGHT_INSET))
                .py_1()
                .rounded_md()
                .border_l_2()
                .border_color(rgb(fg))
                .bg(rgb(bg))
        })
        .text_color(rgb(fg))
        .text_size(px(scale.font))
        .child(header)
        .when_some(donation_msg, |col, msg_text| {
            col.child(
                div()
                    .w_full()
                    .min_w_0()
                    .mt_1()
                    .pr_2()
                    .py_0p5()
                    .text_size(px((scale.font * DONATION_MSG_FONT_SCALE).max(12.0)))
                    .line_height(px(scale.line))
                    .child(SharedString::from(msg_text.to_string())),
            )
        })
        .when_some(message, |col, msg| {
            col.child(event_message_line(
                msg,
                cosmetics,
                scale,
                row_id,
                mention_click,
                false,
                p,
            ))
        })
}

/// Per-kind accent for the events panel's dot markers and overlay events.
pub(crate) fn event_accent(kind: EventKind) -> u32 {
    event_kind_color(kind)
}

/// Per-kind accent for the events panel's dot markers.
fn event_kind_color(kind: EventKind) -> u32 {
    match kind {
        EventKind::Sub => 0xa970ff,
        EventKind::Gift => 0x2ecc71,
        EventKind::Raid => 0xff8a3d,
        EventKind::Bits => 0x00bcd4,
        EventKind::Donation => 0x10b981,
        EventKind::Reward => 0x4a90e2,
        EventKind::WatchStreak => 0xffb340,
        EventKind::Announcement => 0x9147ff,
        EventKind::Unlock => 0xf59e0b,
        EventKind::Modiversary => 0x00ad03,
        EventKind::AdBreak => 0xf59e0b,
        EventKind::Other => 0x8a919e,
    }
}

/// One events-panel row's inputs for [`render_event_compact`].
pub struct PanelEvent<'a> {
    pub platform: Platform,
    pub kind: EventKind,
    pub text: &'a str,
    pub timestamp: chrono::DateTime<chrono::Utc>,
    pub details: &'a bks_platform::EventDetails,
    /// The attached sub message — pre-gated by the tab's "hide sub messages".
    pub message: Option<&'a Message>,
    /// Resolved 7TV cosmetics for `message`'s author, when present.
    pub cosmetics: Option<&'a bks_emotes::Cosmetics>,
    /// Whether the row hides an expandable recipient list.
    pub expandable: bool,
    /// The recipient names to reveal — `Some` while expanded.
    pub expanded_names: Option<Vec<String>>,
    /// Opens a clicked name's usercard (the actor + any `@mention`).
    pub mention_click: Option<MentionClick>,
}

/// The compact events-panel row.
pub fn render_event_compact(ev: PanelEvent<'_>, font_size: f32) -> impl IntoElement {
    let scale = Scale::new(font_size);
    let p = palette();
    let chrome_hover = p.chrome_hover();
    let row_id = stable_id(ev.text);
    let accent = ev
        .details
        .accent
        .unwrap_or_else(|| event_kind_color(ev.kind));

    let dot = (scale.font * 0.45).round().max(5.0);
    let time = format_local_hhmm(ev.timestamp);

    let actor = ev.details.actor.as_deref();
    let mention_click = ev.mention_click.as_ref();
    let mut content = h_flex()
        .w_full()
        .min_w_0()
        .flex_wrap()
        .items_start()
        .line_height(px(scale.line));
    content = if let Some(provider) = ev.details.donation_provider {
        let donor = ev.details.actor.as_deref().unwrap_or("Anonymous");
        let amount = ev.details.donation_amount.as_deref().unwrap_or_default();
        content.gap_1p5().children(donation_header_tokens(
            DonationHeader {
                donor,
                amount,
                provider,
                is_test: ev.details.is_test,
                accent,
                surface_bg: p.chat_bg,
                compact: true,
            },
            scale,
            p,
            chrome_hover,
        ))
    } else {
        match (&ev.details.actor, &ev.details.compact) {
            (Some(actor_name), Some(detail)) => {
                let actor_token = div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .mr_1()
                    .child(SharedString::from(actor_name.clone()));
                let actor_el = match mention_click {
                    Some(cb) => {
                        let cb = cb.clone();
                        let login = actor_name.clone();
                        actor_token
                            .id(("event-actor", row_id))
                            .cursor_pointer()
                            .hover(|s| s.underline())
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_mouse_up(MouseButton::Left, move |_, window, cx| {
                                cb(&login, window, cx);
                            })
                            .into_any_element()
                    }
                    None => actor_token.into_any_element(),
                };
                content.child(actor_el).children(event_word_tokens(
                    detail,
                    actor,
                    true,
                    row_id,
                    mention_click,
                    p,
                ))
            }
            _ => content.children(event_word_tokens(
                ev.text,
                actor,
                false,
                row_id,
                mention_click,
                p,
            )),
        }
    };
    if ev.expandable {
        content = content.child(
            div()
                .ml_1p5()
                .px_1()
                .rounded_sm()
                .bg(chrome_hover)
                .text_size(px(scale.small))
                .text_color(rgb(event_kind_color(ev.kind)))
                .child(SharedString::from(if ev.expanded_names.is_some() {
                    "▾ hide"
                } else {
                    "▸ show"
                })),
        );
    }

    let mut body = v_flex().flex_1().min_w_0().child(content);

    if let Some(names) = ev.expanded_names {
        body = body.child(
            div()
                .w_full()
                .min_w_0()
                .text_size(px(scale.small))
                .text_color(rgb(p.timestamp))
                .child(SharedString::from(format!("→ {}", names.join(", ")))),
        );
    }

    if let Some(don_msg) = ev.details.donation_message.as_deref() {
        body = body.child(
            div()
                .w_full()
                .min_w_0()
                .mt_1()
                .mb_1()
                .px_2()
                .py_1()
                .rounded_sm()
                .border_l_2()
                .border_color(rgb(accent))
                .bg(rgb(blend(accent, p.chat_bg, 0.92)))
                .text_size(px((scale.font * DONATION_MSG_FONT_SCALE).max(12.0)))
                .line_height(px(scale.line))
                .child(SharedString::from(don_msg.to_string())),
        );
    }

    if let Some(msg) = ev.message {
        body = body.child(
            div()
                .w_full()
                .min_w_0()
                .mt_1()
                .mb_1()
                .px_2()
                .py_1()
                .rounded_sm()
                .border_l_2()
                .border_color(rgb(accent))
                .bg(rgb(blend(accent, p.chat_bg, 0.92)))
                .child(event_message_line(
                    msg,
                    ev.cosmetics,
                    scale,
                    row_id,
                    mention_click,
                    true,
                    p,
                )),
        );
    }

    let shared_source = ev
        .details
        .source
        .as_ref()
        .and_then(|s| bks_twitch::shared_source(&s.id));

    h_flex()
        .w_full()
        .min_w_0()
        .items_start()
        .py_0p5()
        .text_size(px(scale.font))
        .line_height(px(scale.line))
        .child(
            image_line_box(scale, dot)
                .flex_none()
                .mr_1()
                .child(div().size(px(dot)).rounded_full().bg(rgb(accent))),
        )
        .when(crate::settings::show_timestamps_events(), |row| {
            row.child(
                line_box(scale)
                    .flex_none()
                    .mr_1()
                    .text_color(rgb(p.timestamp))
                    .child(time),
            )
        })
        .child(
            match ev.details.donation_provider {
                Some(provider) => donation_provider_badge(provider, scale, p).flex_none(),
                None => platform_badge(ev.platform, scale).flex_none(),
            }
            .mr_1(),
        )
        .children(
            ev.details
                .source
                .as_ref()
                .map(|_| source_badge(shared_source.as_ref(), ("evc-source", row_id), scale, p)),
        )
        .child(body)
}

/// The chat line shown under a sub/resub/redemption's system text: unified onto
/// the shared token/name/badge renderer (`ctx.selection = None`), preserving
/// full per-character 7TV gradient paints, shared-chat badges, emote tooltips,
/// clickable `@mentions`, and clickable links without duplicating logic.
///
/// `compact` (the events panel) omits the repeated timestamp and badges.
fn event_message_line(
    msg: &Message,
    cosmetics: Option<&bks_emotes::Cosmetics>,
    scale: Scale,
    row_id: u64,
    mention_click: Option<&MentionClick>,
    compact: bool,
    p: Palette,
) -> impl IntoElement {
    let time = (!compact).then(|| format_local_hhmm(msg.timestamp));
    let name_color = author_name_color_on(&msg.author, p.chat_bg);
    let ids = RowIds::new(format!("ev-msg-{row_id}"));
    let ctx = RenderCtx {
        ids: &ids,
        selection: None,
        palette: p,
    };
    let mut ordinal = 0usize;

    let badges = if compact {
        Vec::new()
    } else {
        author_badge_elements(msg, cosmetics, &ids, scale).1
    };

    let delegate: Option<Rc<dyn RowDelegate>> =
        mention_click.map(|cb| Rc::new(MentionOnlyDelegate(cb.clone())) as Rc<dyn RowDelegate>);

    let mut tokens: Vec<gpui::AnyElement> = Vec::with_capacity(msg.elements.len() + 2);
    if !compact {
        let chat_name = msg.author.chat_name(msg.platform);
        let mut name_display = String::with_capacity(chat_name.len() + 1);
        name_display.push_str(&chat_name);
        name_display.push(if msg.is_action { ' ' } else { ':' });
        tokens.push(name_token(
            &ctx,
            &mut ordinal,
            name_display,
            name_color,
            resolved_paint(cosmetics),
            delegate.as_ref(),
            msg.platform,
            delegate
                .is_some()
                .then(|| SharedString::from(msg.author.login.clone())),
            None,
        ));
    }

    let el_handlers = ElementHandlers {
        mention_click: delegate.is_some(),
        delegate,
        ..Default::default()
    };
    push_message_elements(
        &mut tokens,
        msg,
        &ctx,
        &mut ordinal,
        scale,
        name_color,
        &el_handlers,
    );

    h_flex()
        .w_full()
        .min_w_0()
        .flex_wrap()
        .items_start()
        .line_height(px(scale.line))
        .when_some(time, |row, time| {
            row.child(
                line_box(scale)
                    .mr_1()
                    .text_color(rgb(p.timestamp))
                    .child(time),
            )
        })
        .children(badges)
        .children(tokens)
}

#[cfg(test)]
mod tests {
    use super::{event_name_login, has_url_candidate};

    #[test]
    fn event_name_login_matches_actor_and_mentions() {
        assert_eq!(event_name_login("alice", Some("alice")), Some("alice"));
        assert_eq!(
            event_name_login("Alice", Some("alice")),
            Some("Alice"),
            "case-insensitive actor match keeps the display casing"
        );
        assert_eq!(event_name_login("@bob", None), Some("bob"));
        assert_eq!(event_name_login("@bob,", None), Some("bob"));
        assert_eq!(event_name_login("redeemed", Some("alice")), None);
        assert_eq!(event_name_login("(500", Some("alice")), None);
        assert_eq!(event_name_login("·", None), None);
        assert_eq!(event_name_login("", None), None);
    }

    #[test]
    fn has_url_candidate_fast_path_skips_plain_prose_and_catches_links() {
        // Plain prose (including sentences ending with periods) skips linkify.
        assert!(!has_url_candidate("alice subscribed for 5 months!"));
        assert!(!has_url_candidate("alice subscribed for 5 months."));
        assert!(!has_url_candidate("bob gifted 10 subs to @charlie."));
        // Scheme and www prefixes trigger linkify.
        assert!(has_url_candidate("check https://example.com out"));
        assert!(has_url_candidate("visit http://twitch.tv/foo"));
        assert!(has_url_candidate("go to www.example.org/clip"));
    }

    #[test]
    fn ad_break_event_has_amber_accent_and_label() {
        assert_eq!(
            super::event_kind_color(bks_platform::EventKind::AdBreak),
            0xf59e0b
        );
        assert_eq!(bks_platform::EventKind::AdBreak.label(), "Ad breaks");
        assert!(bks_platform::EventKind::ALL.contains(&bks_platform::EventKind::AdBreak));
    }
}
