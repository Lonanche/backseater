//! The Mentions aux panel as its **own cached child view** of [`ChatView`].
//!
//! Mirrors [`LogView`](super::log::LogView): animated-emote ticks in the chat
//! log, non-mention chat traffic, or composer keystrokes dirty `ChatView` or
//! `LogView`, while this view sits off the dirty path and reuses its cached
//! prepaint/paint wholesale until its own mentions feed, mention filters,
//! mode (`mentions_all_tabs`), scroll, or theme/layout actually change.

use gpui::prelude::*;
use gpui::{Context, Entity, ListState, MouseButton, WeakEntity, Window, div, px};
use gpui_component::ActiveTheme;

use super::ChatView;
use super::filtered::FilteredMessages;
use super::layout::aux_panel;
use super::popups::{mention_click_for, name_click_for};
use super::types::TabFilters;
use crate::channel_store::{ChannelEvent, RowChange};
use crate::{mentions, render, tabs};

/// Cached child view owning the Mentions panel's local filtered mention buffer,
/// virtualized list state, all-tabs [`mentions::FeedList`], and store observer.
pub(super) struct MentionsPanelView {
    host: WeakEntity<ChatView>,
    /// Filtered view of this tab's own mention messages (`mentions_all_tabs == false`).
    pub(super) local: FilteredMessages,
    /// Scroll position of the local mentions panel (tailed like the events panel).
    local_list_state: ListState,
    /// Shared all-tabs mention feed renderer (`mentions_all_tabs == true`).
    feed: mentions::FeedList,
    /// Repaints this panel when a mention arrives in *any* tab while
    /// `mentions_all_tabs` is active (the store notifies on every push).
    _mention_sub: gpui::Subscription,
    #[cfg(test)]
    pub(super) render_count: usize,
}

impl MentionsPanelView {
    pub(super) fn new(
        host: WeakEntity<ChatView>,
        mention_store: &Entity<mentions::MentionStore>,
        cx: &mut Context<Self>,
    ) -> Self {
        let local_list_state = mentions::list_state();
        let weak = cx.entity().downgrade();
        local_list_state.set_scroll_handler(move |_ev, _window, cx| {
            let _ = weak.update(cx, |_, cx| cx.notify());
        });
        let _mention_sub = cx.observe(mention_store, |this, _, cx| {
            if this
                .host
                .upgrade()
                .is_some_and(|h| h.read(cx).config.mentions_all_tabs)
            {
                cx.notify();
            }
        });
        Self {
            host,
            local: FilteredMessages::default(),
            local_list_state,
            feed: mentions::FeedList::default(),
            _mention_sub,
            #[cfg(test)]
            render_count: 0,
        }
    }

    /// Incrementally applies a channel row event to the local mentions buffer,
    /// notifying this cached view only when visible local mentions actually
    /// changed (or a previously-synced generation gap invalidated it).
    pub(super) fn apply_channel_event(
        &mut self,
        event: &ChannelEvent,
        filters: &TabFilters,
        all_tabs: bool,
        panel_enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let was_synced = !self.local.needs_rebuild();
        let changed = self
            .local
            .apply(event, &self.local_list_state, |_, historical, msg| {
                !historical
                    && !msg.historical
                    && filters.is_mentioned(msg)
                    && !filters.is_hidden(msg)
            });
        let became_invalid = was_synced && self.local.needs_rebuild();
        if panel_enabled && !all_tabs && (changed || became_invalid) {
            cx.notify();
        }
    }

    /// Re-measures and notifies only if any `RowChange` matches a message in
    /// the local mentions list.
    pub(super) fn on_rows_changed(
        &self,
        changes: &[RowChange],
        all_tabs: bool,
        cx: &mut Context<Self>,
    ) {
        if all_tabs || self.local.rows.is_empty() {
            return;
        }
        let affects = changes.iter().any(|change| match change {
            RowChange::All => true,
            RowChange::Message(p, id) => self
                .local
                .rows
                .iter()
                .any(|m| m.platform == *p && m.id == *id),
            RowChange::Author(p, uid) => self
                .local
                .rows
                .iter()
                .any(|m| m.platform == *p && m.author.user_id == *uid),
            RowChange::Source(p, sid) => self
                .local
                .rows
                .iter()
                .any(|m| m.platform == *p && m.source.as_ref().is_some_and(|s| s.id == *sid)),
        });
        if affects {
            self.local_list_state.remeasure();
            cx.notify();
        }
    }

    /// Repaints local mentions when message strike state changes (`ChannelEvent::Repaint`).
    pub(super) fn on_repaint(&self, all_tabs: bool, cx: &mut Context<Self>) {
        if !all_tabs && !self.local.rows.is_empty() {
            cx.notify();
        }
    }

    /// Invalidates the local mentions cache (mention/ignore filter change or reconnect).
    pub(super) fn invalidate(&mut self, cx: &mut Context<Self>) {
        self.local.invalidate();
        self.local_list_state.reset(0);
        cx.notify();
    }

    /// Full measurement reset (font/layout/visibility preference change).
    pub(super) fn remeasure_all(&mut self, cx: &mut Context<Self>) {
        self.local.invalidate();
        self.local_list_state.reset(0);
        self.feed.remeasure();
        cx.notify();
    }

    /// Lightweight in-place re-measure during live divider drags.
    pub(super) fn remeasure_active(&self, all_tabs: bool, cx: &mut Context<Self>) {
        if all_tabs {
            self.feed.remeasure();
        } else {
            self.local_list_state.remeasure();
        }
        cx.notify();
    }

    /// Repaints the panel (theme/palette/mode switch).
    pub(super) fn refresh(&self, cx: &mut Context<Self>) {
        cx.notify();
    }
}

impl Render for MentionsPanelView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        {
            self.render_count += 1;
        }
        let Some(host) = self.host.upgrade() else {
            return div().into_any_element();
        };

        let (font_size, all_tabs, channel, filters, mention_store, image_cache) = {
            let h = host.read(cx);
            (
                h.font_size,
                h.config.mentions_all_tabs,
                h.channel.clone(),
                h.filters.clone(),
                h.mention_store.clone(),
                h.image_cache.clone(),
            )
        };

        let body = if all_tabs {
            let feed_body = self.feed.render(&mention_store, font_size, cx);
            // `FeedList` owns its `ListState` internally; wheel & scrollbar-drag
            // listeners here keep this cached view updating on scroll.
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .on_scroll(cx.listener(|_, _, _, cx| cx.notify()))
                .on_mouse_down(MouseButton::Left, cx.listener(|_, _, _, cx| cx.notify()))
                .on_mouse_move(cx.listener(|_, ev: &gpui::MouseMoveEvent, _, cx| {
                    if ev.pressed_button == Some(MouseButton::Left) {
                        cx.notify();
                    }
                }))
                .child(feed_body)
                .into_any_element()
        } else {
            let model = channel.read(cx);
            let generation = model.rows_generation();
            if !self.local.is_current(generation) {
                self.local.rebuild(
                    &model.rows,
                    generation,
                    &self.local_list_state,
                    |_, historical, msg| {
                        !historical
                            && !msg.historical
                            && filters.is_mentioned(msg)
                            && !filters.is_hidden(msg)
                    },
                );
            }
            if self.local.rows.is_empty() {
                div()
                    .px_2()
                    .text_size(px(font_size * 0.85))
                    .text_color(cx.theme().muted_foreground)
                    .child("No mentions yet.")
                    .into_any_element()
            } else {
                let panel = cx.entity();
                let host_for_rows = host.clone();
                let channel_for_rows = channel.clone();
                let snap = render::RenderSnapshot::capture();
                let content = gpui::list(self.local_list_state.clone(), move |ix, _, cx| {
                    let this = panel.read(cx);
                    let Some(msg) = this.local.rows.get(ix) else {
                        return div().into_any_element();
                    };
                    let model = channel_for_rows.read(cx);
                    div()
                        .debug_selector({
                            let id = msg.id.clone();
                            move || format!("local-mention-{id}")
                        })
                        .px(px(6.))
                        .pb_1()
                        .child(render::render_message_plain(
                            msg,
                            render::RowFlags {
                                cosmetics: model.cosmetics_for(msg.platform, &msg.author.user_id),
                                struck: model.is_struck(msg),
                                mentioned: true,
                                hide_timestamp: !snap.settings.show_timestamps_mentions,
                                palette: Some(snap.palette),
                                snapshot: Some(&snap),
                                ..Default::default()
                            },
                            font_size,
                            render::RowHandlers {
                                name_click: Some(name_click_for(&host_for_rows, msg)),
                                mention_click: Some(mention_click_for(&host_for_rows, msg)),
                                ..Default::default()
                            },
                        ))
                        .into_any_element()
                })
                .with_sizing_behavior(gpui::ListSizingBehavior::Auto)
                .size_full();
                let cached_content = gpui::image_cache(image_cache).size_full().child(content);
                mentions::list_body(
                    "mentions-panel-list",
                    &self.local_list_state,
                    font_size,
                    cached_content,
                )
            }
        };

        let label = if all_tabs {
            "Mentions — all tabs"
        } else {
            "Mentions"
        };
        aux_panel(
            &host,
            "mentions-panel",
            label,
            tabs::PanelKind::Mentions,
            body,
            cx,
        )
    }
}
