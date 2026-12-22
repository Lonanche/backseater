use super::*;
use gpui::ScrollHandle;

/// Packs a gpui [`Hsla`] into an opaque `0xRRGGBB` (dropping alpha — chat colors
/// are opaque), for storing a picked color in a saved theme.
pub(super) fn hsla_to_packed(c: gpui::Hsla) -> u32 {
    let rgba = gpui::Rgba::from(c);
    let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    (ch(rgba.r) << 16) | (ch(rgba.g) << 8) | ch(rgba.b)
}

/// Expands a packed `0xRRGGBB` to an opaque gpui [`Hsla`], to seed a color picker.
pub(super) fn packed_to_hsla(color: u32) -> gpui::Hsla {
    gpui::rgb(color).into()
}

/// A settings section's mini-header: small uppercase muted label (the category
/// name itself is the content pane's page title).
pub(crate) fn section_title(text: &str) -> impl IntoElement {
    div()
        .font_weight(FontWeight::SEMIBOLD)
        .text_size(px(11.))
        .text_color(gpui::rgb(render::offline_text()))
        .child(SharedString::from(text.to_uppercase()))
}

/// A settings card: a bordered, slightly lifted surface whose rows are divided
/// by [`card_divider`]s. The macOS-style grouped-settings look.
pub(crate) fn setting_card() -> gpui::Div {
    v_flex()
        .w_full()
        .rounded_lg()
        .border_1()
        .border_color(gpui::rgb(render::panel_border()))
        .bg(render::row_hover())
        .overflow_hidden()
}

/// The hairline between two rows of a [`setting_card`].
pub(crate) fn card_divider() -> impl IntoElement {
    div()
        .h(px(1.))
        .w_full()
        .bg(gpui::rgb(render::panel_border()))
}

/// One entry of a sidebar-rail window (icon + label, selected or muted).
/// The caller attaches the click/mouse handler.
pub(crate) fn rail_item(
    id: impl Into<ElementId>,
    icon: IconName,
    label: &'static str,
    is_sel: bool,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    use gpui_component::Icon;
    h_flex()
        .id(id)
        .w_full()
        .items_center()
        .gap_2()
        .px_2()
        .py_1p5()
        .rounded_md()
        .cursor_pointer()
        .text_size(px(13.))
        .when(is_sel, |s| {
            s.bg(cx.theme().secondary).font_weight(FontWeight::MEDIUM)
        })
        .when(!is_sel, |s| s.text_color(cx.theme().muted_foreground))
        .hover(|s| s.bg(cx.theme().secondary))
        .child(Icon::new(icon).size(px(15.)).text_color(if is_sel {
            cx.theme().foreground
        } else {
            cx.theme().muted_foreground
        }))
        .child(SharedString::from(label))
}

/// Shared sidebar-rail window chrome: a fixed navigation rail on the left (with
/// optional footer) and an independently scrolling content pane headed by the
/// active section's title on the right. Used by Settings, Tab Settings, and
/// Stream Tools windows.
pub(crate) fn sidebar_shell(
    rail: Vec<gpui::AnyElement>,
    rail_footer: Option<gpui::AnyElement>,
    title: &'static str,
    body: gpui::AnyElement,
    scroll_id: &'static str,
    scroll: &ScrollHandle,
    cx: &App,
) -> gpui::Div {
    use gpui_component::scroll::{Scrollbar, ScrollbarAxis, ScrollbarMode};
    h_flex()
        .size_full()
        .items_stretch()
        .child(
            v_flex()
                .flex_none()
                .w(px(150.))
                .h_full()
                .gap_0p5()
                .p_2()
                .bg(cx.theme().sidebar)
                .border_r_1()
                .border_color(cx.theme().sidebar_border)
                .children(rail)
                .children(rail_footer),
        )
        // The content pane holds the scrolling body plus an always-visible
        // scrollbar overlay (`ScrollbarMode::Always` overrides the theme's
        // fade-when-idle default) so people can see there's more content below
        // the fold. The Scrollbar only paints a thumb when the body overflows.
        .child(
            div()
                .relative()
                .flex_1()
                .min_w_0()
                .h_full()
                .child(
                    div()
                        .id(scroll_id)
                        .size_full()
                        .overflow_y_scroll()
                        .track_scroll(scroll)
                        .px_5()
                        .py_4()
                        .child(
                            v_flex()
                                .w_full()
                                .max_w(px(520.))
                                .gap_4()
                                .child(
                                    div()
                                        .text_size(px(17.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(SharedString::from(title)),
                                )
                                .child(body),
                        ),
                )
                .child(
                    // Match gpui-component's own `ScrollbarLayer`: the Scrollbar
                    // must sit in an absolutely-positioned full-size overlay to
                    // get the bounds it paints the thumb into.
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .child(
                            Scrollbar::new(scroll)
                                .id(SharedString::from(scroll_id))
                                .axis(ScrollbarAxis::Vertical)
                                .mode(ScrollbarMode::Always),
                        ),
                ),
        )
}

/// Convenience wrapper for the Settings and Tab Settings windows (no rail footer).
pub(super) fn settings_shell(
    rail: Vec<gpui::AnyElement>,
    title: &'static str,
    body: gpui::AnyElement,
    scroll_id: &'static str,
    scroll: &ScrollHandle,
    cx: &App,
) -> gpui::AnyElement {
    sidebar_shell(rail, None, title, body, scroll_id, scroll, cx).into_any_element()
}

/// One settings row: label (+ optional muted description under it) on the left,
/// the control pinned right.
/// A term/user chip shell (used for ignore / suppress / highlight / mention
/// entries): a rounded-full pill with a hairline border and a soft fill, so the
/// chips read as discrete tokens instead of flat blocks. The caller fills the
/// body (and optional bell / remove controls).
pub(super) fn term_chip(cx: &App) -> gpui::Div {
    h_flex()
        .items_center()
        .gap_1p5()
        .pl_2p5()
        .pr_1p5()
        .py_0p5()
        .rounded_full()
        .bg(cx.theme().secondary)
        .border_1()
        .border_color(cx.theme().border)
        .text_sm()
}

/// The ✕ that removes a [`term_chip`]. Muted at rest, tinting red on hover so
/// its destructive action is legible without shouting on every chip.
pub(super) fn chip_remove(
    id: SharedString,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(px(16.))
        .rounded_full()
        .cursor_pointer()
        .text_xs()
        .text_color(cx.theme().muted_foreground)
        .hover(|s| {
            s.bg(gpui::rgb(render::highlight_error().1))
                .text_color(gpui::white())
        })
        .child(SharedString::from("✕"))
        .on_click(on_click)
}

/// Renders a small settings enum-picker dropdown from its window-bound
/// [`SettingSelect`] state (chat-modes / streamer / mod-button mode). The state
/// owns the choices + selection + change subscription (see
/// [`SettingsView::setting_select`]); this only draws the compact trigger.
///
/// The trigger hugs its selected label (short for "Off", wider for "Bottom"),
/// but lives in a fixed-width, right-aligned slot so its changing size never
/// reflows the row's left-hand label/description column. The opened menu is
/// given the same width so every option fits however short the current one is.
/// The width is derived from `labels` (the longest one + chrome), so it can't
/// drift out of sync with the choices the way a hand-tuned literal could.
pub(super) fn setting_dropdown(state: &Entity<SettingSelect>, labels: &[&str]) -> gpui::AnyElement {
    use gpui_component::select::Select;
    let width = dropdown_width(labels);
    h_flex()
        .flex_none()
        .w(px(width))
        .justify_end()
        .child(
            div()
                .flex_none()
                .w_auto()
                .child(Select::new(state).small().menu_width(px(width))),
        )
        .into_any_element()
}

/// A slot width for a [`setting_dropdown`] wide enough for its longest label
/// plus the trigger's own chrome (padding + chevron + the menu row's check).
/// An approximation from character count — the settings labels are short ASCII,
/// so ~7px/char is comfortable without a text-system measurement.
pub(super) fn dropdown_width(labels: &[&str]) -> f32 {
    let longest = labels.iter().map(|l| l.chars().count()).max().unwrap_or(0);
    (longest as f32 * 7.0 + 48.0).max(90.0)
}

/// A pill segmented control (the term editor's inline "Text / Regex / User"
/// picker) built on the kit's [`TabBar`] Pill variant, wrapped in a bordered,
/// filled track so it reads as one control. `labels[selected]` is lit;
/// `on_click` receives the clicked index. (The fixed enum settings use
/// [`setting_dropdown`] instead; this stays for the dynamic per-list picker.)
pub(super) fn segmented(
    id: impl Into<ElementId>,
    labels: impl IntoIterator<Item = &'static str>,
    selected: usize,
    on_click: impl Fn(&usize, &mut Window, &mut App) + 'static,
    cx: &App,
) -> gpui::AnyElement {
    use gpui_component::tab::TabBar;
    // The track hugs the pills tightly (no inner padding), so the border/fill is
    // barely visible outside the selected pill instead of a chunky frame.
    h_flex()
        .flex_none()
        .rounded_full()
        .bg(cx.theme().muted)
        .border_1()
        .border_color(cx.theme().border)
        .child(
            TabBar::new(id)
                .pill()
                .small()
                .selected_index(selected)
                .children(labels.into_iter().map(SharedString::from))
                .on_click(on_click),
        )
        .into_any_element()
}

/// One card row: label (+ optional muted description under it) on the left,
/// the control pinned right.
pub(crate) fn setting_row(
    label: &str,
    desc: Option<&str>,
    control: gpui::AnyElement,
) -> gpui::AnyElement {
    h_flex()
        .w_full()
        .items_center()
        .gap_4()
        .px_3()
        .py_2()
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(
                    div()
                        .text_size(px(13.))
                        .child(SharedString::from(label.to_string())),
                )
                .children(desc.map(|d| {
                    div()
                        .text_xs()
                        .text_color(gpui::rgb(render::offline_text()))
                        .child(SharedString::from(d.to_string()))
                })),
        )
        .child(div().flex_none().child(control))
        .into_any_element()
}

/// Convenience [`setting_row`] whose right-hand control is a small [`Switch`].
pub(crate) fn switch_row(
    id: impl Into<ElementId>,
    label: &str,
    desc: Option<&str>,
    checked: bool,
    on_click: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> gpui::AnyElement {
    use gpui_component::switch::Switch;
    setting_row(
        label,
        desc,
        Switch::new(id)
            .small()
            .checked(checked)
            .on_click(on_click)
            .into_any_element(),
    )
}

/// A compact `–  value  +` stepper control used by numeric settings (font size,
/// suppressed opacity, overlay sizing). Returns the `h_flex()` container so
/// callers that need an extra trailing action (like the font-size Reset button)
/// can chain `.child(...)` directly.
pub(crate) fn stepper_control(
    id_prefix: &'static str,
    label: impl Into<SharedString>,
    label_width: Pixels,
    (dec_disabled, inc_disabled): (bool, bool),
    on_dec: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    on_inc: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Div {
    h_flex()
        .items_center()
        .gap_2()
        .child(
            Button::new(SharedString::from(format!("{id_prefix}-dec")))
                .label("–")
                .small()
                .outline()
                .disabled(dec_disabled)
                .on_click(on_dec),
        )
        .child(
            div()
                .w(label_width)
                .text_center()
                .text_size(px(13.))
                .child(label.into()),
        )
        .child(
            Button::new(SharedString::from(format!("{id_prefix}-inc")))
                .label("+")
                .small()
                .outline()
                .disabled(inc_disabled)
                .on_click(on_inc),
        )
}

/// One row of the mod-button editor card: a fixed-width label and its control
/// (top-aligned, since the Icon row's control is two lines tall).
pub(super) fn editor_row(label: &str, control: gpui::AnyElement) -> gpui::AnyElement {
    h_flex()
        .w_full()
        .items_start()
        .gap_3()
        .px_3()
        .py_2()
        .child(
            div()
                .flex_none()
                .w(px(72.))
                .pt_1p5()
                .text_size(px(13.))
                .child(SharedString::from(label.to_string())),
        )
        .child(div().flex_1().min_w_0().child(control))
        .into_any_element()
}
