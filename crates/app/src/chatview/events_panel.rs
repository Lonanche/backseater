//! The Events aux panel as its **own cached child view** of [`ChatView`].
//!
//! Mirrors [`LogView`](super::log::LogView): animated-emote ticks in the chat
//! log or composer keystrokes dirty `ChatView`, while this view sits off the
//! dirty path and reuses its cached prepaint/paint wholesale until its own
//! backing events, filters, gift-expansion state, scroll, donation status, or
//! theme/layout actually change.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};

use gpui::prelude::*;
use gpui::{
    App, Context, Entity, FollowMode, ListAlignment, ListState, MouseButton, WeakEntity, Window,
    div, px,
};
use gpui_component::ActiveTheme;
use gpui_component::scroll::ScrollableElement;

use super::ChatView;
use super::layout::aux_panel;
use super::popups::mention_click_for_platform;
use super::types::filtered_event_seqs;
use crate::channel_store::{ChannelModel, RowChange};
use crate::render;
use crate::tabs::{self, TabConfig};

/// Cached child view owning the Events panel's virtualized list, filtered
/// sequence buffer, and mass-gift expansion state.
pub(super) struct EventsPanelView {
    host: WeakEntity<ChatView>,
    /// Virtualized list backing the events panel: bottom-aligned +
    /// tail-following like the log, kept in lockstep with `shown`.
    list_state: ListState,
    /// Stable sequence numbers (see `ChannelModel::events_base`) of the
    /// retained events this view's panel shows (its kind/collapse/test filter
    /// applied), in order.
    shown: VecDeque<u64>,
    /// Mass-gift summary rows (by event seq) the user expanded to see the
    /// recipient list. Session-only, per view.
    expanded_gifts: HashSet<u64>,
    /// Cached joined recipient strings for expanded mass-gift summary rows
    /// (keyed by summary event seq), invalidated when new children arrive,
    /// events trim/group, or collapse settings change.
    expanded_gift_names: RefCell<HashMap<u64, String>>,
    /// Replay guard: the next event sequence number this view expects (its
    /// seed covered everything below).
    applied_event_seq: u64,
    #[cfg(test)]
    pub(super) render_count: usize,
}

impl EventsPanelView {
    pub(super) fn new(
        host: WeakEntity<ChatView>,
        channel: &Entity<ChannelModel>,
        config: &TabConfig,
        cx: &mut Context<Self>,
    ) -> Self {
        let list_state = ListState::new(0, ListAlignment::Bottom, px(200.));
        list_state.set_follow_mode(FollowMode::Tail);
        let weak = cx.entity().downgrade();
        list_state.set_scroll_handler(move |_ev, _window, cx| {
            let _ = weak.update(cx, |_, cx| cx.notify());
        });
        let model = channel.read(cx);
        let shown = filtered_event_seqs(
            model,
            config.event_kinds,
            config.collapse_gift_subs,
            config.show_test_donations,
        );
        list_state.reset(shown.len());
        let applied_event_seq = model.next_event_seq();
        Self {
            host,
            list_state,
            shown,
            expanded_gifts: HashSet::new(),
            expanded_gift_names: RefCell::new(HashMap::new()),
            applied_event_seq,
            #[cfg(test)]
            render_count: 0,
        }
    }

    /// Handles `ChannelEvent::EventAppended`. Returns `true` when the event
    /// passed this tab's filters (so the host should emit `TabActivity`).
    pub(super) fn on_event_appended(
        &mut self,
        seq: u64,
        channel: &Entity<ChannelModel>,
        config: &TabConfig,
        cx: &mut Context<Self>,
    ) -> bool {
        if seq < self.applied_event_seq {
            return false;
        }
        self.applied_event_seq = seq + 1;

        let mut dirty = false;
        let (grouped_parent, single_gift_summary, sound, passes) = {
            let channel = channel.read(cx);
            let ev = channel.event_at(seq);
            let parent = ev.and_then(|e| e.group);
            let single = parent.filter(|&g| {
                channel
                    .event_at(g)
                    .is_some_and(|s| s.details.gift_count == Some(1))
            });
            let (sound, passes) = match ev {
                Some(ev) => {
                    let allow_test = config.show_test_donations || !ev.details.is_test;
                    let is_batch_child =
                        ev.details.recipient.is_some() && ev.details.gift_batch_id.is_some();
                    (
                        allow_test
                            && config.event_sounds.enabled(ev.kind)
                            && ev.group.is_none()
                            && !is_batch_child
                            && channel.claim_event_sound(seq),
                        allow_test
                            && config.event_kinds.enabled(ev.kind)
                            && !(config.collapse_gift_subs && ev.group.is_some()),
                    )
                }
                None => (false, false),
            };
            (parent, single, sound, passes)
        };

        if let Some(parent_seq) = grouped_parent {
            self.expanded_gift_names.borrow_mut().remove(&parent_seq);
            if self.expanded_gifts.contains(&parent_seq) {
                dirty = true;
            }
        }
        if let Some(g) = single_gift_summary
            && let Some(ix) = self.shown.iter().rposition(|&s| s == g)
        {
            self.list_state.remeasure_items(ix..ix + 1);
            dirty = true;
        }
        if sound {
            crate::sound::play(crate::settings::SoundKind::Event);
        }
        if passes {
            let ix = self.shown.len();
            self.shown.push_back(seq);
            self.list_state.splice(ix..ix, 1);
            dirty = true;
        }
        if dirty {
            cx.notify();
        }
        passes
    }

    pub(super) fn on_events_grouped(
        &mut self,
        seqs: &[u64],
        collapse_gift_subs: bool,
        cx: &mut Context<Self>,
    ) {
        if !collapse_gift_subs || seqs.is_empty() {
            return;
        }
        self.expanded_gift_names.borrow_mut().clear();
        let mut removed = false;
        for &seq in seqs.iter().rev() {
            if let Some(ix) = self.shown.iter().rposition(|&s| s == seq) {
                self.shown.remove(ix);
                self.list_state.splice(ix..ix + 1, 0);
                removed = true;
            }
        }
        if removed || !self.expanded_gifts.is_empty() {
            cx.notify();
        }
    }

    pub(super) fn on_events_trimmed(&mut self, base: u64, cx: &mut Context<Self>) {
        let mut changed = false;
        while self.shown.front().is_some_and(|&s| s < base) {
            self.shown.pop_front();
            self.list_state.splice(0..1, 0);
            changed = true;
        }
        let before = self.expanded_gifts.len();
        self.expanded_gifts.retain(|&seq| seq >= base);
        if self.expanded_gifts.len() != before {
            changed = true;
        }
        self.expanded_gift_names.borrow_mut().clear();
        if changed {
            cx.notify();
        }
    }

    /// Re-measures and notifies only if any `RowChange` could affect an event's
    /// attached sub message (full retokenize or cosmetics for its author).
    pub(super) fn on_rows_changed(
        &self,
        channel: &Entity<ChannelModel>,
        changes: &[RowChange],
        cx: &mut Context<Self>,
    ) {
        if self.shown.is_empty() {
            return;
        }
        let model = channel.read(cx);
        let affects = changes.iter().any(|change| match change {
            RowChange::All => true,
            RowChange::Author(platform, user_id) => self.shown.iter().any(|&seq| {
                model.event_at(seq).is_some_and(|ev| {
                    ev.message
                        .as_deref()
                        .is_some_and(|m| m.platform == *platform && m.author.user_id == *user_id)
                })
            }),
            RowChange::Message(_, _) | RowChange::Source(_, _) => false,
        });
        if affects {
            self.list_state.remeasure();
            cx.notify();
        }
    }

    /// Re-derives the filtered rows from the shared channel model (filter
    /// change or channel reconnect).
    pub(super) fn rebuild(
        &mut self,
        channel: &Entity<ChannelModel>,
        config: &TabConfig,
        clear_expanded: bool,
        cx: &mut Context<Self>,
    ) {
        if clear_expanded {
            self.expanded_gifts.clear();
        }
        self.expanded_gift_names.borrow_mut().clear();
        let model = channel.read(cx);
        self.shown = filtered_event_seqs(
            model,
            config.event_kinds,
            config.collapse_gift_subs,
            config.show_test_donations,
        );
        self.list_state.reset(self.shown.len());
        self.applied_event_seq = model.next_event_seq();
        cx.notify();
    }

    /// Lightweight in-place re-measure during live divider drags.
    pub(super) fn remeasure(&self, cx: &mut Context<Self>) {
        self.list_state.remeasure();
        cx.notify();
    }

    /// Full measurement reset (font/layout/visibility preference change).
    pub(super) fn reset_measure(&self, cx: &mut Context<Self>) {
        self.list_state.reset(self.shown.len());
        cx.notify();
    }

    /// Repaints the panel (theme/palette/donation-status change).
    pub(super) fn refresh(&self, cx: &mut Context<Self>) {
        cx.notify();
    }
}

impl Render for EventsPanelView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        {
            self.render_count += 1;
        }
        let Some(host) = self.host.upgrade() else {
            return div().into_any_element();
        };

        /// How far past a one-sub summary to look for its single recipient row.
        const SINGLE_GIFT_LOOKAHEAD: u64 = 32;

        let (font_size, hide_msgs, collapse, image_cache, channel, any_donations) = {
            let h = host.read(cx);
            (
                h.font_size,
                h.config.hide_sub_messages,
                h.config.collapse_gift_subs,
                h.image_cache.clone(),
                h.channel.clone(),
                h.channel.read(cx).donation_status.any_active(),
            )
        };
        let snap = render::RenderSnapshot::capture();
        let row_hover = snap.row_hover;

        let panel = cx.entity();
        let twitch_mention_click = mention_click_for_platform(&host, bks_core::Platform::Twitch);
        let kick_mention_click = mention_click_for_platform(&host, bks_core::Platform::Kick);
        let youtube_mention_click = mention_click_for_platform(&host, bks_core::Platform::YouTube);
        let tiktok_mention_click = mention_click_for_platform(&host, bks_core::Platform::TikTok);

        let body = if self.shown.is_empty() {
            div()
                .flex_1()
                .min_h_0()
                .px_2()
                .pt_1()
                .text_size(px(font_size * 0.82))
                .text_color(cx.theme().muted_foreground)
                .child(if any_donations {
                    "Listening for channel events & donations…"
                } else {
                    "No events yet."
                })
                .into_any_element()
        } else {
            let events_list =
                gpui::list(self.list_state.clone(), move |ix, _window, cx: &mut App| {
                    let this = panel.read(cx);
                    let model = channel.read(cx);
                    let Some(&seq) = this.shown.get(ix) else {
                        return div().into_any_element();
                    };
                    let Some(ev) = model.event_at(seq) else {
                        return div().into_any_element();
                    };
                    // A one-sub "batch" (Twitch sends "gifted 1 sub" + its single
                    // "gifted a sub to Y") reads like a plain gift: show the
                    // recipient's row in the summary's place, not a collapsible
                    // summary hiding one name.
                    let ev = if collapse
                        && ev.details.gift_count == Some(1)
                        && ev.has_grouped_children
                    {
                        let lo = seq.saturating_sub(SINGLE_GIFT_LOOKAHEAD);
                        let hi = seq.saturating_add(SINGLE_GIFT_LOOKAHEAD);
                        (lo..=hi)
                            .filter(|&s| s != seq)
                            .filter_map(|s| model.event_at(s))
                            .find(|e| e.group == Some(seq))
                            .unwrap_or(ev)
                    } else {
                        ev
                    };
                    let is_summary = ev.details.gift_count.is_some();
                    let expandable = is_summary
                        && (!ev.details.recipients.is_empty()
                            || (collapse && ev.has_grouped_children));
                    let expanded = expandable && this.expanded_gifts.contains(&seq);
                    let names = expanded.then(|| {
                        let cached = this.expanded_gift_names.borrow().get(&seq).cloned();
                        let joined = cached.unwrap_or_else(|| {
                            let mut parts: Vec<&str> =
                                ev.details.recipients.iter().map(String::as_str).collect();
                            if collapse {
                                parts.extend(
                                    model
                                        .events
                                        .iter()
                                        .filter(|e| e.group == Some(seq))
                                        .filter_map(|e| e.details.recipient.as_deref()),
                                );
                            }
                            let joined = parts.join(", ");
                            this.expanded_gift_names
                                .borrow_mut()
                                .insert(seq, joined.clone());
                            joined
                        });
                        vec![joined]
                    });
                    let mention_click = if ev.details.donation_provider.is_some() {
                        None
                    } else {
                        Some(match ev.platform {
                            bks_core::Platform::Twitch => twitch_mention_click.clone(),
                            bks_core::Platform::Kick => kick_mention_click.clone(),
                            bks_core::Platform::YouTube => youtube_mention_click.clone(),
                            bks_core::Platform::TikTok => tiktok_mention_click.clone(),
                        })
                    };
                    let row = render::render_event_compact(
                        render::PanelEvent {
                            platform: ev.platform,
                            kind: ev.kind,
                            text: &ev.text,
                            timestamp: ev.timestamp,
                            details: &ev.details,
                            message: if hide_msgs {
                                None
                            } else {
                                ev.message.as_deref()
                            },
                            cosmetics: if hide_msgs {
                                None
                            } else {
                                ev.message.as_deref().and_then(|m| {
                                    model.cosmetics_for(m.platform, &m.author.user_id)
                                })
                            },
                            expandable,
                            expanded_names: names,
                            mention_click,
                        },
                        font_size,
                    );
                    let wrapper = div().w_full().min_w_0().px(px(6.0));
                    if expandable {
                        let panel = panel.clone();
                        wrapper
                            .id(("event-row", seq))
                            .cursor_pointer()
                            .hover(move |s| s.bg(row_hover))
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                panel.update(cx, |this, cx| {
                                    if this.expanded_gifts.remove(&seq) {
                                        this.expanded_gift_names.borrow_mut().remove(&seq);
                                    } else {
                                        this.expanded_gifts.insert(seq);
                                    }
                                    // Look up current index by stable `seq` rather
                                    // than a render-time `ix` that may have shifted
                                    // on EventsTrimmed or filter changes.
                                    if let Some(cur_ix) = this.shown.iter().position(|&s| s == seq)
                                    {
                                        this.list_state.remeasure_items(cur_ix..cur_ix + 1);
                                    }
                                    cx.notify();
                                });
                            })
                            .child(row)
                            .into_any_element()
                    } else {
                        wrapper.child(row).into_any_element()
                    }
                })
                .with_sizing_behavior(gpui::ListSizingBehavior::Auto)
                .size_full();

            div()
                .relative()
                .flex_1()
                .min_h_0()
                .child(
                    gpui::image_cache(image_cache)
                        .size_full()
                        .text_size(px(font_size))
                        .child(events_list),
                )
                // Mounted only while scrolled off the bottom, like the chat log's —
                // tail-follow offset changes otherwise keep the bar visible.
                .when(!self.list_state.is_following_tail(), |d| {
                    d.vertical_scrollbar(&self.list_state)
                })
                .into_any_element()
        };

        aux_panel(
            &host,
            "events-panel",
            "Events",
            tabs::PanelKind::Events,
            body,
            cx,
        )
    }
}
