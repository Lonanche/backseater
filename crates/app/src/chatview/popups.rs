use bks_core::Message;
use gpui::prelude::*;
use gpui::{
    App, Context, Entity, FontWeight, MouseButton, Pixels, Point, SharedString, Window, div, img,
    px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::checkbox::Checkbox;
use gpui_component::menu::{PopupMenu, PopupMenuItem};
use gpui_component::{ActiveTheme, Sizable, h_flex, v_flex};

use super::ChatView;
use super::types::*;
use crate::render;

impl ChatView {
    /// The transient jump note (aged-out message), while it's still showing.
    /// Opens the right-click menu for the message `msg_id` at `position`
    /// (window coordinates). The actions key on the message id, so one that
    /// ages out of the buffer while the menu is up is a no-op.
    pub(super) fn open_row_menu(
        &mut self,
        pane: crate::tabs::ChatPane,
        platform: bks_core::Platform,
        msg_id: &str,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(msg) = self.message_by_id(platform, msg_id, cx) else {
            return;
        };
        let selected = self.pane(pane).selection.selected_text();
        let can_reply = !self.config.read_only()
            && matches!(
                msg.platform,
                bks_core::Platform::Twitch | bks_core::Platform::Kick
            );
        let view = cx.entity().downgrade();
        let previous_focus = window.focused(cx);
        let copy_item = |label: &'static str, text: String| {
            PopupMenuItem::new(label).on_click(move |_, _, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.clone()));
            })
        };
        let menu = PopupMenu::build(window, cx, |mut menu, _, _| {
            menu = menu.min_w(px(180.));
            // Closing the menu hands focus back to whatever had it (usually
            // the composer), so typing continues uninterrupted.
            if let Some(previous) = previous_focus {
                menu = menu.action_context(previous);
            }
            if !selected.is_empty() {
                menu = menu.item(copy_item("Copy selection", selected));
            }
            menu = menu
                .item(copy_item("Copy message", msg.raw_text.clone()))
                .item(copy_item("Copy username", msg.author.display_name.clone()))
                .separator();
            if can_reply {
                let view = view.clone();
                let id = msg.id.clone();
                let platform = msg.platform;
                menu = menu.item(PopupMenuItem::new("Reply").on_click(move |_, window, cx| {
                    // Deferred past the menu's own dismiss, which restores the
                    // previous focus and would take it back off the composer.
                    let view = view.clone();
                    let id = id.clone();
                    window.defer(cx, move |window, cx| {
                        view.update(cx, |this, cx| this.start_reply(platform, &id, window, cx))
                            .ok();
                    });
                }));
            }
            let id = msg.id.clone();
            let platform = msg.platform;
            menu.item(
                PopupMenuItem::new("Open usercard").on_click(move |_, _, cx| {
                    view.update(cx, |this, cx| {
                        this.open_usercard(platform, &id, cx);
                        cx.notify();
                    })
                    .ok();
                }),
            )
        });
        let _dismiss = cx.subscribe(&menu, |this, _, _: &gpui::DismissEvent, cx| {
            this.popups.row_menu = None;
            cx.notify();
        });
        // Focus the menu when opened (never mutate focus inside `Render::render`).
        gpui::Focusable::focus_handle(&menu, cx).focus(window, cx);
        self.popups.row_menu = Some(RowMenu {
            menu,
            position,
            _dismiss,
        });
        cx.notify();
    }

    /// The open message menu, anchored at its click position above everything
    /// else in the view. Focus is moved in [`open_row_menu`](Self::open_row_menu)
    /// so keys (arrows, Enter, Escape) work and an outside click dismisses it.
    pub(super) fn render_row_menu(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let open = self.popups.row_menu.as_ref()?;
        Some(
            gpui::deferred(
                gpui::anchored()
                    .position(open.position)
                    .snap_to_window_with_margin(px(8.))
                    .child(open.menu.clone()),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }

    /// Opens the emote popup for a clicked 7TV link: shows a loading placeholder
    /// immediately, then fetches the emote by id (7TV REST) and fills the popup in
    /// when it returns — unless the popup was closed or replaced meanwhile.
    pub(super) fn open_seventv_link(
        &mut self,
        id: String,
        pos: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.popups.emote_popup = Some(EmotePopup::loading(id.clone(), pos));
        // `bks_emotes::fetch_emote` uses reqwest/hyper, which requires a Tokio
        // reactor — GPUI's foreground executor has none in production.
        let (tx, rx) = smol::channel::bounded(1);
        let fetch_id = id.clone();
        crate::bridge::runtime().spawn(async move {
            let result = bks_emotes::fetch_emote(&fetch_id).await;
            let _ = tx.try_send(result);
        });
        cx.spawn(async move |weak, cx| {
            let result = match rx.recv().await {
                Ok(res) => res,
                Err(_) => Err(anyhow::anyhow!("emote fetch cancelled")),
            };
            let _ = weak.update(cx, |this, cx| {
                // Only apply if the loading popup for this id is still showing.
                let still_loading = this
                    .popups
                    .emote_popup
                    .as_ref()
                    .is_some_and(|p| p.loading && p.emote_id == id);
                if !still_loading {
                    return;
                }
                match result {
                    Ok(emote) => {
                        this.popups.emote_popup = Some(EmotePopup::from_emote(&emote, pos));
                    }
                    Err(err) => {
                        if let Some(p) = &mut this.popups.emote_popup {
                            p.loading = false;
                            p.name = SharedString::from(format!("couldn't load emote: {err:#}"));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Handles a link's hover enter/leave from the render layer, driving the
    /// preview tooltip. Only acts in Tooltip mode and for URLs a provider can
    /// preview; everything else is a no-op (the normal link stays as-is).
    pub(super) fn on_link_preview_hover(
        &mut self,
        url: &str,
        entered: bool,
        anchor: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        if crate::settings::link_preview_mode() != crate::settings::LinkPreviewMode::Tooltip {
            return;
        }
        if entered {
            if crate::preview::is_supported(url) {
                self.arm_link_preview(url.to_string(), anchor, cx);
            }
        } else {
            self.disarm_link_preview(cx);
        }
    }

    /// Arms a link preview: starts the cached fetch immediately (so data is ready
    /// by the time the card shows) and, after the show-delay, reveals the tooltip
    /// if the pointer is still on this same link.
    pub(super) fn arm_link_preview(
        &mut self,
        url: String,
        anchor: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        // Re-entering the same link (crossing a wrap seam) just marks it hovered
        // again — the fetch + show-delay are already running, so don't restart.
        if let Some(p) = self.popups.link_preview.as_mut().filter(|p| p.url == url) {
            p.hovering = true;
            p.anchor = anchor;
            return;
        }
        self.popups.link_preview_gen += 1;
        let generation = self.popups.link_preview_gen;
        self.popups.link_preview = Some(LinkPreviewHover {
            url: url.clone(),
            anchor,
            shown: false,
            hovering: true,
        });

        // Start the fetch; a completion wakes this view to repaint (render peeks
        // the cache directly, so the returned state is unused here). If already
        // resolved (or another fetch is already in flight and dropped `tx`),
        // skip spawning a redundant receiver task; the show-delay below still
        // repaints.
        let (tx, rx) = smol::channel::bounded::<String>(1);
        let state = crate::preview::lookup(&url, &self.controller.runtime(), tx);
        if matches!(state, crate::preview::PreviewState::Loading)
            && !(rx.is_closed() && rx.is_empty())
        {
            cx.spawn(async move |this, cx| {
                if rx.recv().await.is_ok() {
                    let _ = this.update(cx, |this, cx| {
                        if this
                            .popups
                            .link_preview
                            .as_ref()
                            .is_some_and(|p| p.url == url)
                        {
                            cx.notify();
                        }
                    });
                }
            })
            .detach();
        }

        // Reveal the card after the show-delay if this arm is still current.
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(LINK_PREVIEW_SHOW_DELAY)
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.popups.link_preview_gen == generation
                    && let Some(p) = &mut this.popups.link_preview
                    && p.hovering
                {
                    p.shown = true;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Marks the preview un-hovered and, after the hide-grace, clears it unless
    /// the pointer returned to the link meanwhile (re-checked via `hovering` at
    /// fire time, so crossing a wrapped link's seam doesn't dismiss it).
    pub(super) fn disarm_link_preview(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.popups.link_preview.as_mut() else {
            return;
        };
        p.hovering = false;
        let generation = self.popups.link_preview_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(LINK_PREVIEW_HIDE_GRACE)
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.popups.link_preview_gen == generation
                    && this
                        .popups
                        .link_preview
                        .as_ref()
                        .is_some_and(|p| !p.hovering)
                {
                    this.popups.link_preview = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Kicks off the inline preview fetch for a newly-arrived message, when inline
    /// mode is on and it has a previewable link. The card renders a fixed-height
    /// skeleton immediately (so the row doesn't jump), then fills in when the
    /// fetch lands — a repaint suffices on success (same height); a *failed* fetch
    /// collapses the card, so that re-measures just that message row.
    pub(super) fn arm_inline_preview(&self, msg: &Message, cx: &mut Context<Self>) {
        if crate::settings::link_preview_mode() != crate::settings::LinkPreviewMode::Inline {
            return;
        }
        let Some(url) = crate::preview::first_previewable_url(msg) else {
            return;
        };
        let (tx, rx) = smol::channel::bounded::<String>(1);
        // Only spawns a fetch if the URL isn't already cached/in-flight; skip
        // spawning a UI wakeup task when already resolved or coalesced.
        let state = crate::preview::lookup(&url, &self.controller.runtime(), tx);
        if !matches!(state, crate::preview::PreviewState::Loading)
            || (rx.is_closed() && rx.is_empty())
        {
            return;
        }
        let platform = msg.platform;
        let msg_id = msg.id.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(done_url) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    // A failed fetch collapses the card (height change → re-measure
                    // just this row in place without resetting scroll position or
                    // breaking hover-pause); a ready one matches the skeleton height.
                    if matches!(
                        crate::preview::peek(&done_url),
                        crate::preview::PreviewState::None
                    ) {
                        this.queue_row_remeasure(
                            crate::channel_store::RowChange::Message(platform, msg_id),
                            cx,
                        );
                    } else {
                        this.refresh_log(cx);
                    }
                });
            }
        })
        .detach();
    }

    /// Arms inline-preview fetches for every message currently in the buffer —
    /// used when the user switches *to* Inline mode, so already-shown messages
    /// with links get their cards (later messages are armed on append). Cheap
    /// when nothing has a previewable link (URL matching only), and the cache
    /// dedupes so a link posted many times fetches once.
    pub(crate) fn arm_buffered_inline_previews(&self, cx: &mut Context<Self>) {
        let msgs: Vec<std::sync::Arc<Message>> = self
            .channel
            .read(cx)
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Message { msg, .. } => Some(msg.clone()),
                _ => None,
            })
            .collect();
        for msg in msgs {
            self.arm_inline_preview(&msg, cx);
        }
    }

    /// The hover link-preview tooltip: a small card with the video thumbnail,
    /// title, channel, and view count, anchored near the hovered link. `None`
    /// unless a preview is armed and its show-delay elapsed; a still-loading
    /// fetch shows a compact "Loading…" card so the hover feels responsive.
    /// Passive (no click backdrop, non-occluding) — a tooltip dismissed by
    /// moving off the link.
    pub(super) fn render_link_preview(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let hover = self.popups.link_preview.as_ref()?;
        if !hover.shown {
            return None;
        }
        #[allow(clippy::type_complexity)]
        let (title, author, stats, byline, thumbnail): (
            SharedString,
            SharedString,
            SharedString,
            SharedString,
            Option<SharedString>,
        ) = match crate::preview::peek(&hover.url) {
            crate::preview::PreviewState::Ready(p) => (
                SharedString::from(p.title.clone()),
                SharedString::from(p.author.clone()),
                SharedString::from(p.stats.clone().unwrap_or_default()),
                SharedString::from(p.byline.clone().unwrap_or_default()),
                // Streamer mode can hide the thumbnail (it can reveal what a link
                // points at on stream); the rest of the card still shows.
                if crate::settings::hide_preview_thumbnails() {
                    None
                } else {
                    p.thumbnail_url.clone().map(SharedString::from)
                },
            ),
            crate::preview::PreviewState::Loading => (
                SharedString::from("Loading preview…"),
                SharedString::default(),
                SharedString::default(),
                SharedString::default(),
                None,
            ),
            // The fetch failed (or turned out unsupported) — show nothing.
            crate::preview::PreviewState::None => return None,
        };

        let viewport = window.viewport_size();
        const CARD_W: f32 = 240.;
        const GAP: f32 = 10.;
        let thumb_h = if thumbnail.is_some() {
            CARD_W * 9. / 16.
        } else {
            0.
        };
        // The muted meta pieces: "channel · views" and the clip's "Clipped by X".
        let channel_views = [author, stats]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        // Decide whether the byline fits on the *same* line as channel/views: if so
        // it joins with a "·" separator; if not it goes on its own line with no
        // separator (nothing to separate). Static flex can't detect a wrap, so we
        // estimate the one-line width (~5.5px per char at 11px) against the card's
        // inner width. `meta_two_lines` then drives both the layout and the height.
        let one_line = if channel_views.is_empty() {
            byline.to_string()
        } else if byline.is_empty() {
            channel_views.clone()
        } else {
            format!("{channel_views} · {byline}")
        };
        let has_meta = !one_line.is_empty();
        const META_INNER_W: f32 = CARD_W - 12.; // minus p_1p5 left+right
        let meta_two_lines = !channel_views.is_empty()
            && !byline.is_empty()
            && one_line.chars().count() as f32 * 5.5 > META_INNER_W;
        // The card is top-anchored (grows downward), so the above-the-link gap
        // depends on estimating its height. Budget two title lines; the meta is one
        // or two lines by the decision above. An over-estimate only lifts the card
        // slightly higher — harmless — while an under-estimate would let the real
        // bottom overlap the link.
        let title_h = 40.; // up to two title lines
        let meta_h = if !has_meta {
            0.
        } else if meta_two_lines {
            32.
        } else {
            16.
        };
        let children = 1 + u32::from(thumbnail.is_some()) + u32::from(has_meta);
        let card_h = 12. // p_1p5 top+bottom
            + 4. * children.saturating_sub(1) as f32 // gap_1 between children
            + thumb_h
            + title_h
            + meta_h;

        let pos = flip_above_or_below(
            hover.anchor,
            viewport,
            CARD_W,
            card_h,
            self.font_size * 0.9,
            GAP,
            8.,
        );

        let mut card = v_flex()
            .w(px(CARD_W))
            .p_1p5()
            .gap_1()
            .bg(cx.theme().popover)
            .border_1()
            .border_color(cx.theme().border)
            .rounded_lg()
            .shadow_lg()
            .text_color(cx.theme().popover_foreground);
        // Route through our LRU image cache so hovered thumbnails don't leak
        // unboundedly in GPUI's global non-evicting asset cache.
        if let Some(thumb) = thumbnail {
            card = card.child(
                img(thumb)
                    .image_cache(&self.image_cache)
                    .w_full()
                    .h(px(thumb_h))
                    .rounded_md()
                    .object_fit(gpui::ObjectFit::Cover),
            );
        }
        card = card.child(
            div()
                .font_weight(FontWeight::MEDIUM)
                .text_size(px(13.))
                .line_height(px(16.))
                .child(title),
        );
        if has_meta {
            let muted = cx.theme().muted_foreground;
            let meta_line =
                |text: SharedString| div().text_size(px(11.)).text_color(muted).child(text);
            if meta_two_lines {
                // Doesn't fit on one line → "channel · views" then "Clipped by X"
                // on its own line, with no separator between them.
                card = card.child(meta_line(SharedString::from(channel_views)));
                card = card.child(meta_line(byline));
            } else {
                // Fits on one line → a single "channel · views · Clipped by X".
                card = card.child(meta_line(SharedString::from(one_line)));
            }
        }

        // Position in exact window coordinates via `gpui::anchored()` while
        // preserving the explicit above/below flip math computed above so the
        // hover card never overlaps the hovered link.
        Some(
            gpui::deferred(gpui::anchored().position(pos).child(card))
                .with_priority(1)
                .into_any_element(),
        )
    }

    /// The emote-info popup overlay when one is open, else `None`. A transparent
    /// full-window backdrop (behind the card) closes it on any outside click; the
    /// card itself is `occlude`d and stops mouse-down propagation so clicking it
    /// doesn't close it.
    pub(super) fn render_emote_popup(
        &self,
        _window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let popup = self.popups.emote_popup.as_ref()?;
        const CARD_W: f32 = 260.;
        // Small vertical nudge below the clicked emote; `anchored().snap_to_window_with_margin`
        // keeps the card inside the window on all edges regardless of titlebar/tab-strip offsets.
        let anchor = gpui::point(popup.anchor.x, popup.anchor.y + px(14.));

        let mut card = v_flex()
            .debug_selector(|| "emote-popup-card".to_string())
            .w(px(CARD_W))
            .p_3()
            .gap_2()
            .items_center()
            .bg(cx.theme().popover)
            .border_1()
            .border_color(cx.theme().border)
            .rounded_lg()
            .shadow_lg()
            .text_color(cx.theme().popover_foreground)
            // The image is absent while a clicked link is still resolving.
            .when(!popup.url.is_empty(), |c| {
                c.child(crate::animated_img::animated_img(
                    "emote-popup-img",
                    popup.url.clone(),
                    px(64.),
                ))
            })
            .child(
                div()
                    .font_weight(FontWeight::BOLD)
                    .text_size(px(15.))
                    .child(popup.name.clone()),
            );
        if !popup.provider.is_empty() {
            card = card.child(
                div()
                    .text_size(px(12.))
                    .text_color(cx.theme().muted_foreground)
                    .child(popup.provider.clone()),
            );
        }
        if !popup.author.is_empty() {
            card = card.child(
                div()
                    .text_size(px(12.))
                    .text_color(cx.theme().muted_foreground)
                    .child(popup.author.clone()),
            );
        }
        if let Some(url) = popup.seventv_url.clone() {
            card = card.child(
                Button::new("emote-popup-7tv")
                    .label("Open on 7TV ↗")
                    .outline()
                    .small()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.open_url(&url);
                        this.popups.emote_popup = None;
                        cx.notify();
                    })),
            );
        }

        Some(anchored_overlay(
            "emote-popup-backdrop",
            anchor,
            Some(px(8.)),
            None,
            cx.listener(|this, _, _, cx| {
                this.popups.emote_popup = None;
                cx.notify();
            }),
            card,
        ))
    }

    pub(super) fn open_filter_popup(
        &mut self,
        pane: crate::tabs::ChatPane,
        anchor: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        if self
            .filter_popup
            .as_ref()
            .is_some_and(|open| open.pane == pane)
        {
            self.filter_popup = None;
        } else {
            self.filter_popup = Some(FilterPopup { pane, anchor });
        }
        cx.notify();
    }

    pub(super) fn render_filter_popup(
        &self,
        _window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let popup = self.filter_popup.as_ref()?;
        let pane = popup.pane;
        let pane_ix = pane.index();
        let filter = self.chat_filter(pane);
        let anchor = gpui::point(popup.anchor.x, popup.anchor.y + px(10.));
        let title = match pane {
            crate::tabs::ChatPane::Primary => "Chat filters",
            crate::tabs::ChatPane::Split => "Chat 2 filters",
        };
        let checkbox = |id_suffix: &'static str,
                        label: &'static str,
                        checked: bool,
                        mutate: fn(&mut bks_core::ChatFilter, bool)| {
            let debug_id = SharedString::from(format!("filter-pop-{pane_ix}-{id_suffix}"));
            Checkbox::new(debug_id.clone())
                .debug_selector(move || debug_id.to_string())
                .small()
                .label(label)
                .checked(checked)
                .on_click(cx.listener(move |this, val: &bool, _, cx| {
                    let mut next = this.chat_filter(pane);
                    mutate(&mut next, *val);
                    this.set_chat_filter(pane, next, cx);
                }))
        };

        let card = v_flex()
            .debug_selector(|| "filter-popup-card".to_string())
            .w(px(236.))
            .p_3()
            .gap_2()
            .bg(cx.theme().popover)
            .border_1()
            .border_color(cx.theme().border)
            .rounded_lg()
            .shadow_lg()
            .text_color(cx.theme().popover_foreground)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(13.))
                            .child(SharedString::from(title)),
                    )
                    .when(filter.is_active(), |row| {
                        row.child(
                            Button::new(SharedString::from(format!("filter-pop-reset-{pane_ix}")))
                                .label("Reset")
                                .ghost()
                                .xsmall()
                                .compact()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_chat_filter(pane, bks_core::ChatFilter::default(), cx);
                                })),
                        )
                    }),
            )
            .child(
                v_flex()
                    .gap_0p5()
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(cx.theme().muted_foreground)
                            .child(SharedString::from("Show only")),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(cx.theme().muted_foreground)
                            .child(SharedString::from("Leave all unchecked to show all")),
                    ),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .child(checkbox(
                        "broadcaster",
                        "Broadcaster",
                        filter.only_broadcaster,
                        |f, v| {
                            f.only_broadcaster = v;
                        },
                    ))
                    .child(checkbox(
                        "mods",
                        "Moderators",
                        filter.only_moderators,
                        |f, v| {
                            f.only_moderators = v;
                        },
                    ))
                    .child(checkbox("vips", "VIPs", filter.only_vips, |f, v| {
                        f.only_vips = v;
                    }))
                    .child(checkbox(
                        "subs",
                        "Subscribers",
                        filter.only_subscribers,
                        |f, v| {
                            f.only_subscribers = v;
                        },
                    ))
                    .child(checkbox(
                        "mentions",
                        "Mentions (this chat)",
                        filter.only_mentions,
                        |f, v| {
                            f.only_mentions = v;
                        },
                    )),
            )
            .child(div().h(px(1.)).w_full().bg(cx.theme().border))
            .child(
                div()
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(cx.theme().muted_foreground)
                    .child(SharedString::from("Hide")),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .child(checkbox(
                        "emote-only",
                        "Emote-only messages",
                        filter.hide_emote_only,
                        |f, v| {
                            f.hide_emote_only = v;
                        },
                    ))
                    .child(checkbox(
                        "bots",
                        "Bot messages",
                        filter.hide_bots,
                        |f, v| {
                            f.hide_bots = v;
                        },
                    ))
                    .child(checkbox(
                        "events",
                        "Events & notices",
                        filter.hide_events,
                        |f, v| {
                            f.hide_events = v;
                        },
                    )),
            );

        Some(anchored_overlay(
            "filter-popup-backdrop",
            anchor,
            Some(px(8.)),
            None,
            cx.listener(|this, _, _, cx| {
                this.filter_popup = None;
                cx.notify();
            }),
            card,
        ))
    }
}

/// Computes window coordinates for a floating card centered horizontally on
/// `anchor` and placed above the line (`anchor.y - half_line - gap - card_h`),
/// flipping below (`anchor.y + half_line + gap`) only when it won't fit above,
/// with both axes clamped inside `viewport` by `margin`.
pub(super) fn flip_above_or_below(
    anchor: Point<Pixels>,
    viewport: gpui::Size<Pixels>,
    card_w: f32,
    card_h: f32,
    half_line: f32,
    gap: f32,
    margin: f32,
) -> Point<Pixels> {
    let vw = f32::from(viewport.width);
    let vh = f32::from(viewport.height);
    let ax = f32::from(anchor.x);
    let ay = f32::from(anchor.y);
    let x = (ax - card_w / 2.).min(vw - card_w - margin).max(margin);
    let line_top = ay - half_line;
    let line_bottom = ay + half_line;
    let top = if line_top - gap - card_h >= margin {
        line_top - gap - card_h
    } else {
        (line_bottom + gap).min(vh - card_h - margin).max(margin)
    };
    gpui::point(px(x), px(top))
}

/// Renders a deferred full-window backdrop + anchored popup card with
/// consistent dismissal behavior across all modal popovers:
/// - `.with_priority(1)` so the overlay paints above chat rows/chrome,
/// - clicking anywhere on the transparent backdrop invokes `on_dismiss`,
/// - clicking inside the card is occluded and stops `MouseButton::Left`
///   propagation so clicks on the card background never dismiss it.
pub(super) fn anchored_overlay(
    backdrop_id: &'static str,
    position: Point<Pixels>,
    snap_margin: Option<Pixels>,
    image_cache: Option<Entity<crate::image_cache::LruImageCache>>,
    on_dismiss: impl Fn(&gpui::MouseDownEvent, &mut Window, &mut App) + 'static,
    card: impl IntoElement,
) -> gpui::AnyElement {
    let mut anchored = gpui::anchored().position(position);
    if let Some(margin) = snap_margin {
        anchored = anchored.snap_to_window_with_margin(margin);
    }
    let card_wrap = div()
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(card);
    let backdrop = div()
        .id(backdrop_id)
        .debug_selector(move || backdrop_id.to_string())
        .absolute()
        .inset_0()
        .on_mouse_down(MouseButton::Left, on_dismiss)
        .child(anchored.child(card_wrap));
    let layer: gpui::AnyElement = match image_cache {
        Some(cache) => gpui::image_cache(cache)
            .absolute()
            .inset_0()
            .child(backdrop)
            .into_any_element(),
        None => backdrop.into_any_element(),
    };
    gpui::deferred(layer).with_priority(1).into_any_element()
}

/// Builds the name-click callback for one message: clicking the author opens that
/// chatter's usercard on the owning [`ChatView`]. Captures only the view handle
/// and the message id — the chatter's identity is resolved from that message when
/// the click fires, so a row's click target carries one cheap id, not a copy of
/// every field.
pub(super) fn name_click_for(entity: &Entity<ChatView>, msg: &Message) -> render::NameClick {
    let entity = entity.clone();
    let platform = msg.platform;
    let msg_id = SharedString::from(msg.id.clone());
    Box::new(move |_window: &mut Window, cx: &mut App| {
        entity.update(cx, |this, cx| {
            this.open_usercard(platform, &msg_id, cx);
            cx.notify();
        });
    })
}

/// Builds the mention-click callback for one message: clicking an `@name` in the
/// body opens that user's usercard on the row's platform (not the send target —
/// a mention in a Kick message opens a Kick card). Captures only the view handle
/// and the platform; the name arrives from the clicked token.
pub(super) fn mention_click_for(entity: &Entity<ChatView>, msg: &Message) -> render::MentionClick {
    mention_click_for_platform(entity, msg.platform)
}

/// The mention-click callback keyed on a platform alone (no source message):
/// used by event rows, where the clickable name is the acting user / an
/// `@mention` in the event text and there's no chat message to key on. Opens the
/// clicked name's usercard on the event's platform.
pub(super) fn mention_click_for_platform(
    entity: &Entity<ChatView>,
    platform: bks_core::Platform,
) -> render::MentionClick {
    let entity = entity.clone();
    std::rc::Rc::new(move |login: &str, _window: &mut Window, cx: &mut App| {
        entity.update(cx, |this, cx| {
            this.open_usercard_named(login, platform, cx);
            cx.notify();
        });
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flip_above_or_below_places_above_when_room_and_flips_near_top() {
        let viewport = gpui::size(px(800.), px(600.));
        // Plenty of room above: places card above anchor line, centered horizontally.
        let pos = flip_above_or_below(
            gpui::point(px(400.), px(450.)),
            viewport,
            200.,
            150.,
            12.,
            8.,
            8.,
        );
        assert_eq!(pos.x, px(300.));
        assert_eq!(pos.y, px(450. - 12. - 8. - 150.));

        // Near top edge: doesn't fit above, flips below the line.
        let flipped = flip_above_or_below(
            gpui::point(px(400.), px(60.)),
            viewport,
            200.,
            150.,
            12.,
            8.,
            8.,
        );
        assert_eq!(flipped.x, px(300.));
        assert_eq!(flipped.y, px(60. + 12. + 8.));

        // Clamps horizontally against left and right margins.
        let left = flip_above_or_below(
            gpui::point(px(20.), px(450.)),
            viewport,
            200.,
            150.,
            12.,
            8.,
            8.,
        );
        assert_eq!(left.x, px(8.));
        let right = flip_above_or_below(
            gpui::point(px(790.), px(450.)),
            viewport,
            200.,
            150.,
            12.,
            8.,
            8.,
        );
        assert_eq!(right.x, px(800. - 200. - 8.));
    }
}
