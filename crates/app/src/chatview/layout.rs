use gpui::prelude::*;
use gpui::{App, Context, Entity, MouseButton, SharedString, div, px};
use gpui_component::tooltip::Tooltip;
use gpui_component::{ActiveTheme, Icon, IconName, h_flex, v_flex};

use super::ChatView;
use super::log;
use super::types::*;
use crate::{render, tabs};

impl ChatView {
    /// Replaces this tab's panel layout live (settings checkbox toggles push the
    /// app-side copy here), re-measuring the log since its width may change.
    pub(crate) fn set_layout(&mut self, layout: tabs::Layout, cx: &mut Context<Self>) {
        self.config.layout = layout;
        if !self.has_split_chat() {
            if self
                .filter_popup
                .as_ref()
                .is_some_and(|p| p.pane == tabs::ChatPane::Split)
            {
                self.filter_popup = None;
            }
            self.reset_inactive_split_pane();
        }
        self.remeasure(cx);
    }

    /// This tab's live layout (mutated here by header-arrow moves and divider
    /// drags), read by the app on [`LayoutChanged`] events to persist changes.
    pub(crate) fn layout(&self) -> &tabs::Layout {
        &self.config.layout
    }

    /// After any view-side layout mutation: the log's size may have changed, so
    /// re-measure and emit [`LayoutChanged`] for the app to debounce-persist.
    pub(super) fn layout_changed(&mut self, cx: &mut Context<Self>) {
        self.layout_drag.emit_task = None;
        self.layout_drag.dirty = false;
        self.remeasure(cx);
        cx.emit(LayoutChanged);
    }

    /// Schedules a debounced [`LayoutChanged`] emit during a divider drag so
    /// every mouse-move pixel doesn't fire a full layout persistence event.
    fn schedule_layout_drag_emit(&mut self, cx: &mut Context<Self>) {
        self.layout_drag.dirty = true;
        self.layout_drag.emit_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(200))
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.layout_drag.emit_task = None;
                if std::mem::take(&mut this.layout_drag.dirty) {
                    cx.emit(LayoutChanged);
                }
            });
        }));
    }

    /// Ends an active divider drag and flushes [`LayoutChanged`] immediately
    /// if the drag actually mutated any shares.
    fn finish_layout_drag(&mut self, cx: &mut Context<Self>) {
        self.layout_drag.active = None;
        if std::mem::take(&mut self.layout_drag.dirty) {
            self.layout_drag.emit_task = None;
            cx.emit(LayoutChanged);
        }
    }

    /// Moves `kind` one step in the layout grid (a panel header's arrow button).
    pub(super) fn move_panel(
        &mut self,
        kind: tabs::PanelKind,
        dir: tabs::MoveDir,
        cx: &mut Context<Self>,
    ) {
        let before = self.config.layout.clone();
        self.config.layout.move_panel(kind, dir);
        if self.config.layout != before {
            self.layout_changed(cx);
        }
    }

    /// Applies a column-divider drag: distributes `delta` (a fraction of the
    /// grid width) between the two columns adjacent to the divider, keeping
    /// their pair sum and clamping so neither collapses.
    pub(super) fn resize_columns(
        &mut self,
        left: usize,
        start: (f32, f32),
        delta: f32,
        cx: &mut Context<Self>,
    ) {
        let cols = &mut self.config.layout.columns;
        if left + 1 >= cols.len() {
            return;
        }
        let pair = start.0 + start.1;
        let min = tabs::MIN_SHARE.min(pair / 2.0);
        let new_left = (start.0 + delta).clamp(min, pair - min);
        let new_right = pair - new_left;
        if (cols[left].share - new_left).abs() < 1e-6
            && (cols[left + 1].share - new_right).abs() < 1e-6
        {
            return;
        }
        cols[left].share = new_left;
        cols[left + 1].share = new_right;
        self.remeasure_panels_only(cx);
        self.schedule_layout_drag_emit(cx);
    }

    /// Applies a row-divider drag within column `col` (same scheme as
    /// [`resize_columns`], vertically).
    pub(super) fn resize_rows(
        &mut self,
        col: usize,
        above: usize,
        start: (f32, f32),
        delta: f32,
        cx: &mut Context<Self>,
    ) {
        let Some(column) = self.config.layout.columns.get_mut(col) else {
            return;
        };
        if above + 1 >= column.panels.len() {
            return;
        }
        let pair = start.0 + start.1;
        let min = tabs::MIN_SHARE.min(pair / 2.0);
        let new_top = (start.0 + delta).clamp(min, pair - min);
        let new_bottom = pair - new_top;
        if (column.panels[above].share - new_top).abs() < 1e-6
            && (column.panels[above + 1].share - new_bottom).abs() < 1e-6
        {
            return;
        }
        column.panels[above].share = new_top;
        column.panels[above + 1].share = new_bottom;
        self.remeasure_panels_only(cx);
        self.schedule_layout_drag_emit(cx);
    }

    /// The draggable divider between layout columns `left` and `left + 1`.
    /// Dragging redistributes their width shares (see [`resize_columns`]).
    pub(super) fn column_divider(&self, left: usize, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .id(("col-divider", left))
            .w(px(5.))
            .flex_none()
            .h_full()
            .cursor_ew_resize()
            .bg(cx.theme().border)
            .hover(|s| s.bg(cx.theme().muted_foreground))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                    let cols = &this.config.layout.columns;
                    let (Some(l), Some(r)) = (cols.get(left), cols.get(left + 1)) else {
                        return;
                    };
                    this.layout_drag.active = Some(LayoutDrag::Column {
                        left,
                        start: (l.share, r.share),
                        x: ev.position.x,
                    });
                    cx.notify();
                }),
            )
            .on_drag(PanelDivider, |_, _, _, cx| cx.new(|_| PanelDivider))
            .on_drag_move(cx.listener(
                move |this, ev: &gpui::DragMoveEvent<PanelDivider>, _, cx| {
                    let Some(LayoutDrag::Column { left: l, start, x }) = this.layout_drag.active
                    else {
                        return;
                    };
                    if l != left {
                        return;
                    }
                    let width = f32::from(this.layout_drag.grid_bounds.get().size.width).max(1.0);
                    let delta = f32::from(ev.event.position.x - x) / width;
                    this.resize_columns(left, start, delta, cx);
                },
            ))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.finish_layout_drag(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.finish_layout_drag(cx)),
            )
            .into_any_element()
    }

    /// The draggable divider between panels `above` and `above + 1` in layout
    /// column `col` (see [`resize_rows`]).
    pub(super) fn row_divider(
        &self,
        col: usize,
        above: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        div()
            .id(("row-divider", col * 100 + above))
            .h(px(5.))
            .flex_none()
            .w_full()
            .cursor_ns_resize()
            .bg(cx.theme().border)
            .hover(|s| s.bg(cx.theme().muted_foreground))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                    let Some(column) = this.config.layout.columns.get(col) else {
                        return;
                    };
                    let (Some(t), Some(b)) =
                        (column.panels.get(above), column.panels.get(above + 1))
                    else {
                        return;
                    };
                    this.layout_drag.active = Some(LayoutDrag::Row {
                        col,
                        above,
                        start: (t.share, b.share),
                        y: ev.position.y,
                    });
                    cx.notify();
                }),
            )
            .on_drag(PanelDivider, |_, _, _, cx| cx.new(|_| PanelDivider))
            .on_drag_move(cx.listener(
                move |this, ev: &gpui::DragMoveEvent<PanelDivider>, _, cx| {
                    let Some(LayoutDrag::Row {
                        col: c,
                        above: a,
                        start,
                        y,
                    }) = this.layout_drag.active
                    else {
                        return;
                    };
                    if c != col || a != above {
                        return;
                    }
                    let height = f32::from(this.layout_drag.grid_bounds.get().size.height).max(1.0);
                    let delta = f32::from(ev.event.position.y - y) / height;
                    this.resize_rows(col, above, start, delta, cx);
                },
            ))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.finish_layout_drag(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.finish_layout_drag(cx)),
            )
            .into_any_element()
    }

    /// One arrow button of a panel header: moves `kind` one step through the
    /// layout grid. Impossible moves are no-ops in [`tabs::Layout::move_panel`].
    pub(super) fn move_button(
        &self,
        kind: tabs::PanelKind,
        dir: tabs::MoveDir,
        glyph: &'static str,
        tip: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        move_button_for(&cx.entity(), self.font_size, kind, dir, glyph, tip, cx)
    }

    /// The shared styling of a panel header's small clickable glyphs (the
    /// move arrows and the remove button).
    pub(super) fn header_chip(
        &self,
        id: impl Into<SharedString>,
        glyph: &'static str,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        header_chip_styled(id, glyph, self.font_size, cx)
    }

    /// Header for a chat pane when multiple panels are visible: shows the pane
    /// label + active filter summary on the left, and filter + layout controls
    /// on the right.
    pub(super) fn chat_panel_header(
        &self,
        pane: tabs::ChatPane,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        use tabs::MoveDir;
        let kind = pane.panel_kind();
        let filter = self.chat_filter(pane);
        let summary = filter.summary();
        let active = summary.is_some();
        let tip = SharedString::from(match &summary {
            Some(s) => format!("Chat filters: {s}"),
            None => "Chat filters".to_string(),
        });
        let pane_ix = pane.index();
        h_flex()
            .pl_2()
            .pr_1()
            .gap_1()
            .justify_between()
            .items_center()
            .child(
                h_flex()
                    .min_w_0()
                    .flex_1()
                    .items_center()
                    .gap_1p5()
                    .overflow_hidden()
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(self.font_size * 0.72))
                            .text_color(cx.theme().muted_foreground)
                            .child(SharedString::from(pane.label())),
                    )
                    .when_some(summary, |row, summary| {
                        row.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(self.font_size * 0.70))
                                .text_color(gpui::rgb(render::accent()))
                                .child(SharedString::from(format!("· {summary}"))),
                        )
                    }),
            )
            .child(
                h_flex()
                    .flex_none()
                    .gap_0p5()
                    .items_center()
                    .child(
                        div()
                            .id(("pane-filter", pane_ix))
                            .debug_selector(move || format!("pane-filter-{pane_ix}"))
                            .px_1()
                            .py_0p5()
                            .rounded_sm()
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .text_color(if active {
                                gpui::Hsla::from(gpui::rgb(render::accent()))
                            } else {
                                cx.theme().muted_foreground
                            })
                            .hover(|s| s.bg(cx.theme().secondary))
                            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                            .child(Icon::new(IconName::Settings2).size(px(12.)))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                                    this.open_filter_popup(pane, ev.position, cx);
                                }),
                            ),
                    )
                    .child(self.move_button(kind, MoveDir::Left, "◀", "Move left", cx))
                    .child(self.move_button(kind, MoveDir::Up, "▲", "Move up", cx))
                    .child(self.move_button(kind, MoveDir::Down, "▼", "Move down", cx))
                    .child(self.move_button(kind, MoveDir::Right, "▶", "Move right", cx))
                    .when(pane == tabs::ChatPane::Split, |h| {
                        h.child(
                            self.header_chip("remove-split-chat", "🗑", cx)
                                .debug_selector(|| "remove-split-chat".to_string())
                                .tooltip(|window, cx| {
                                    Tooltip::new("Close split chat").build(window, cx)
                                })
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.toggle_split_chat(cx);
                                    }),
                                ),
                        )
                    }),
            )
            .into_any_element()
    }

    /// Compact banner shown above the primary log in single-panel mode whenever
    /// a chat filter is active, so hidden messages never go unnoticed.
    pub(super) fn render_active_filter_bar(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let summary = self.config.chat_filter.summary()?;
        Some(
            h_flex()
                .w_full()
                .px_2p5()
                .py_1()
                .gap_2()
                .items_center()
                .bg(gpui::rgb(render::chat_bg()))
                .border_b_1()
                .border_color(cx.theme().border)
                .text_size(px(self.font_size * 0.78))
                .child(
                    Icon::new(IconName::Settings2)
                        .size(px(12.))
                        .text_color(gpui::rgb(render::accent())),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(cx.theme().muted_foreground)
                        .child(SharedString::from(format!("Filtered: {summary}"))),
                )
                .child(
                    div()
                        .id("active-filter-edit")
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .cursor_pointer()
                        .text_color(gpui::rgb(render::accent()))
                        .hover(|s| s.bg(cx.theme().secondary))
                        .child(SharedString::from("Edit"))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, ev: &gpui::MouseDownEvent, _, cx| {
                                this.open_filter_popup(tabs::ChatPane::Primary, ev.position, cx);
                            }),
                        ),
                )
                .child(
                    div()
                        .id("active-filter-clear")
                        .px_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .text_color(cx.theme().muted_foreground)
                        .hover(|s| s.bg(cx.theme().secondary))
                        .child(SharedString::from("✕"))
                        .tooltip(|window, cx| Tooltip::new("Clear filter").build(window, cx))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.set_chat_filter(
                                    tabs::ChatPane::Primary,
                                    bks_core::ChatFilter::default(),
                                    cx,
                                );
                            }),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Builds the tab's panel grid from `config.layout`: columns left-to-right
    /// (draggable dividers between them), each stacking its panels top-to-bottom
    /// (draggable dividers there too). Columns/panels size by `share` via
    /// `flex_grow` on a zero basis, so the fractions hold regardless of content.
    /// A zero-size `canvas` records the grid's bounds for the dividers' px→share
    /// conversion.
    pub(super) fn render_layout_grid(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let mut layout = self.config.layout.clone();
        if !layout.contains(tabs::PanelKind::Chat) {
            // Defensive: a config that skipped migration still renders a chat.
            layout.sanitize();
        }

        // The chat log, events panel, and mentions panel each render through
        // their own **cached child view**: an animated-emote tick in the log or
        // picker, or a composer keystroke, dirties `ChatView` without
        // rebuilding sibling panels off the dirty path.
        // `Option` because each panel kind appears at most once.
        let mut primary_log = Some(
            gpui::AnyView::from(self.pane(tabs::ChatPane::Primary).log_view.clone())
                .cached(log::log_view_style()),
        );
        let mut split_log = self.has_split_chat().then(|| {
            gpui::AnyView::from(self.pane(tabs::ChatPane::Split).log_view.clone())
                .cached(log::log_view_style())
        });
        let mut events_panel = layout
            .contains(tabs::PanelKind::Events)
            .then(|| gpui::AnyView::from(self.events_panel.clone()).cached(log::log_view_style()));
        let mut mentions_panel = layout.contains(tabs::PanelKind::Mentions).then(|| {
            gpui::AnyView::from(self.mentions_panel.clone()).cached(log::log_view_style())
        });
        let single_panel = layout.columns.len() == 1 && layout.columns[0].panels.len() == 1;

        let bounds_cell = self.layout_drag.grid_bounds.clone();
        let mut row = h_flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            // `h_flex` defaults to `items_center`, which would vertically center
            // (and visually shrink) the columns — stretch them to full height.
            .items_stretch()
            .relative()
            .on_drop(cx.listener(|this, _: &PanelDivider, _, cx| {
                this.finish_layout_drag(cx);
            }))
            .child(
                gpui::canvas(move |b, _, _| bounds_cell.set(b), |_, _, _, _| ())
                    .absolute()
                    .size_full(),
            );

        for (ci, column) in layout.columns.iter().enumerate() {
            if ci > 0 {
                row = row.child(self.column_divider(ci - 1, cx));
            }
            let mut col = v_flex().h_full().min_w_0().min_h_0();
            set_share(col.style(), column.share);
            for (ri, panel) in column.panels.iter().enumerate() {
                if ri > 0 {
                    col = col.child(self.row_divider(ci, ri - 1, cx));
                }
                let content: gpui::AnyElement = match panel.kind {
                    tabs::PanelKind::Chat => {
                        let log = primary_log
                            .take()
                            .map(IntoElement::into_any_element)
                            .unwrap_or_else(|| div().into_any_element());
                        // Pinned messages float over the log's top edge (inside
                        // the chat, Twitch-style), so the wrapper is `relative`.
                        // Its hover drives pause-on-hover: the region is the log
                        // only — the composer below is deliberately outside it.
                        let log = div()
                            .id(("chat-log-region", 0usize))
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                                this.set_log_hovered(tabs::ChatPane::Primary, *hovered, cx);
                            }))
                            .child(log)
                            .children(self.render_pin_overlay(cx))
                            .into_any_element();
                        // The composer lives under the log *inside* this cell,
                        // so with side panels open the input spans the chat
                        // column, not the whole window.
                        let mut col = v_flex().size_full().min_h_0();
                        if !single_panel {
                            col = col
                                .bg(gpui::rgb(render::chat_bg()))
                                .pt_2()
                                .child(self.chat_panel_header(tabs::ChatPane::Primary, cx))
                                .child(div().h_1());
                        } else {
                            col = col.children(self.render_active_filter_bar(cx));
                        }
                        // Chat restrictions at the top of the panel (below the
                        // header, above the pinned banner that floats over the
                        // log) when the user opted in; otherwise they sit above
                        // the input, inside the composer.
                        if crate::settings::chat_modes_placement()
                            == crate::settings::ChatModesPlacement::Top
                        {
                            col = col.children(self.render_mode_bar(true, cx));
                        }
                        col.child(log)
                            .child(self.render_composer(cx))
                            .into_any_element()
                    }
                    tabs::PanelKind::SplitChat => {
                        let log = split_log
                            .take()
                            .map(IntoElement::into_any_element)
                            .unwrap_or_else(|| div().into_any_element());
                        let log = div()
                            .id(("chat-log-region", 1usize))
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                                this.set_log_hovered(tabs::ChatPane::Split, *hovered, cx);
                            }))
                            .child(log)
                            .into_any_element();
                        v_flex()
                            .size_full()
                            .min_h_0()
                            .bg(gpui::rgb(render::chat_bg()))
                            .pt_2()
                            .child(self.chat_panel_header(tabs::ChatPane::Split, cx))
                            .child(div().h_1())
                            .child(log)
                            .into_any_element()
                    }
                    tabs::PanelKind::Events => events_panel
                        .take()
                        .map(IntoElement::into_any_element)
                        .unwrap_or_else(|| div().into_any_element()),
                    tabs::PanelKind::Mentions => mentions_panel
                        .take()
                        .map(IntoElement::into_any_element)
                        .unwrap_or_else(|| div().into_any_element()),
                };
                let mut cell = div()
                    .w_full()
                    .min_w_0()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(content);
                set_share(cell.style(), panel.share);
                col = col.child(cell);
            }
            row = row.child(col);
        }
        row.into_any_element()
    }
}

/// Shared chrome of an aux panel (Events / Mentions): a full-size column on the
/// chat log's surface tone with a pinned header above `body`. Called by both
/// cached panel views ([`EventsPanelView`] and [`MentionsPanelView`]).
pub(super) fn aux_panel(
    host: &Entity<ChatView>,
    id: &'static str,
    label: impl Into<SharedString>,
    kind: tabs::PanelKind,
    body: gpui::AnyElement,
    cx: &App,
) -> gpui::AnyElement {
    v_flex()
        .id(id)
        .size_full()
        .min_h_0()
        .py_2()
        .gap_1()
        .bg(gpui::rgb(render::chat_bg()))
        .child(panel_header(host, label, kind, cx))
        .child(body)
        .into_any_element()
}

/// A panel's pinned header: muted label, optional Events donation pills, and
/// ◀ ▲ ▼ ▶ / remove controls dispatching back to `host`.
pub(super) fn panel_header(
    host: &Entity<ChatView>,
    label: impl Into<SharedString>,
    kind: tabs::PanelKind,
    cx: &App,
) -> gpui::AnyElement {
    use tabs::MoveDir;
    let font_size = host.read(cx).font_size;
    let donation_pills = (kind == tabs::PanelKind::Events)
        .then(|| events_donation_pills(host, font_size, cx))
        .flatten();
    let host_remove = host.clone();
    h_flex()
        .pl_2()
        .pr_1()
        .justify_between()
        .items_center()
        .child(
            h_flex()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .text_size(px(font_size * 0.72))
                        .text_color(cx.theme().muted_foreground)
                        .child(label.into()),
                )
                .children(donation_pills),
        )
        .child(
            h_flex()
                .gap_0p5()
                .child(move_button_for(
                    host,
                    font_size,
                    kind,
                    MoveDir::Left,
                    "◀",
                    "Move left",
                    cx,
                ))
                .child(move_button_for(
                    host,
                    font_size,
                    kind,
                    MoveDir::Up,
                    "▲",
                    "Move up",
                    cx,
                ))
                .child(move_button_for(
                    host,
                    font_size,
                    kind,
                    MoveDir::Down,
                    "▼",
                    "Move down",
                    cx,
                ))
                .child(move_button_for(
                    host,
                    font_size,
                    kind,
                    MoveDir::Right,
                    "▶",
                    "Move right",
                    cx,
                ))
                // Aux panels can be removed right here (same as unchecking
                // them in tab settings, where they're re-enabled). Chat can't.
                .when(kind != tabs::PanelKind::Chat, |h| {
                    h.child(
                        header_chip_styled(format!("remove-{kind:?}"), "🗑", font_size, cx)
                            .tooltip(|window, cx| {
                                Tooltip::new("Remove panel (re-enable in tab settings)")
                                    .build(window, cx)
                            })
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                host_remove.update(cx, |this, cx| {
                                    this.config.layout.set_enabled(kind, false);
                                    this.layout_changed(cx);
                                });
                            }),
                    )
                }),
        )
        .into_any_element()
}

fn move_button_for(
    host: &Entity<ChatView>,
    font_size: f32,
    kind: tabs::PanelKind,
    dir: tabs::MoveDir,
    glyph: &'static str,
    tip: &'static str,
    cx: &App,
) -> gpui::AnyElement {
    let host = host.clone();
    header_chip_styled(format!("move-{kind:?}-{dir:?}"), glyph, font_size, cx)
        .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
            host.update(cx, |this, cx| this.move_panel(kind, dir, cx));
        })
        .into_any_element()
}

fn header_chip_styled(
    id: impl Into<SharedString>,
    glyph: &'static str,
    font_size: f32,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id.into())
        .px_1()
        .rounded_sm()
        .cursor_pointer()
        .text_size(px(font_size * 0.72))
        .text_color(cx.theme().muted_foreground)
        .hover(|s| s.bg(cx.theme().secondary))
        .child(SharedString::from(glyph))
}

/// Compact donation-feed status pills rendered in the Events panel header
/// when Streamlabs and/or StreamElements tokens are active on this tab.
/// Clicking opens Tab Settings directly to the Donations page.
fn events_donation_pills(
    host: &Entity<ChatView>,
    font_size: f32,
    cx: &App,
) -> Option<gpui::AnyElement> {
    use crate::donations::ProviderConnectionState;
    use bks_platform::DonationProvider;

    let status = host.read(cx).channel.read(cx).donation_status.clone();
    if !status.any_active() {
        return None;
    }
    let mut row = h_flex().items_center().gap_1();
    for provider in DonationProvider::ALL {
        let state = status.get(provider);
        if matches!(state, ProviderConnectionState::Disconnected) {
            continue;
        }
        let (dot_color, tip) = match state {
            ProviderConnectionState::Connected { detail } => {
                let detail = detail
                    .as_deref()
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default();
                (
                    gpui::rgb(render::live_text()),
                    format!(
                        "{}: Connected{detail} — click to configure",
                        provider.label()
                    ),
                )
            }
            ProviderConnectionState::Connecting => (
                gpui::rgb(0xf59e0b),
                format!("{}: Connecting… — click to configure", provider.label()),
            ),
            ProviderConnectionState::Error(err) => (
                gpui::rgb(render::highlight_error().1),
                format!("{}: {err} — click to configure", provider.label()),
            ),
            ProviderConnectionState::Disconnected => continue,
        };
        let host = host.clone();
        row = row.child(
            h_flex()
                .id(SharedString::from(format!(
                    "events-don-pill-{}",
                    provider.short_tag()
                )))
                .items_center()
                .gap_1()
                .px_1p5()
                .py_0p5()
                .rounded_full()
                .bg(cx.theme().secondary)
                .border_1()
                .border_color(cx.theme().border)
                .cursor_pointer()
                .hover(|s| s.bg(render::chrome_hover()))
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    host.update(cx, |_, cx| cx.emit(DonationSettingsRequested));
                })
                .child(div().size(px(6.)).rounded_full().bg(dot_color))
                .child(
                    div()
                        .text_size(px((font_size * 0.62).clamp(9.5, 11.5)))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(cx.theme().muted_foreground)
                        .child(SharedString::from(provider.short_tag())),
                ),
        );
    }
    Some(row.into_any_element())
}
