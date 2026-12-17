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
            this.row_menu = None;
            cx.notify();
        });
        self.row_menu = Some(RowMenu {
            menu,
            position,
            _dismiss,
        });
        cx.notify();
    }

    /// The open message menu, anchored at its click position above everything
    /// else in the view. The menu takes focus so its keys (arrows, Enter,
    /// Escape) work and a click outside dismisses it.
    pub(super) fn render_row_menu(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let open = self.row_menu.as_ref()?;
        let focus = gpui::Focusable::focus_handle(&open.menu, cx);
        if !focus.contains_focused(window, cx) {
            focus.focus(window, cx);
        }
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
        self.emote_popup = Some(EmotePopup::loading(id.clone(), pos));
        cx.spawn(async move |weak, cx| {
            let result = bks_emotes::fetch_emote(&id).await;
            let _ = weak.update(cx, |this, cx| {
                // Only apply if the loading popup for this id is still showing.
                let still_loading = this
                    .emote_popup
                    .as_ref()
                    .is_some_and(|p| p.loading && p.emote_id == id);
                if !still_loading {
                    return;
                }
                match result {
                    Ok(emote) => {
                        this.emote_popup = Some(EmotePopup::from_emote(&emote, pos));
                    }
                    Err(err) => {
                        if let Some(p) = &mut this.emote_popup {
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
        if let Some(p) = self.link_preview.as_mut().filter(|p| p.url == url) {
            p.hovering = true;
            p.anchor = anchor;
            return;
        }
        self.link_preview_gen += 1;
        let generation = self.link_preview_gen;
        self.link_preview = Some(LinkPreviewHover {
            url: url.clone(),
            anchor,
            shown: false,
            hovering: true,
        });

        // Start the fetch; a completion wakes this view to repaint (render peeks
        // the cache directly, so the returned state is unused here). If already
        // resolved no wake comes, but the show-delay below still repaints.
        let (tx, rx) = smol::channel::bounded::<String>(1);
        crate::preview::lookup(&url, &self.controller.runtime(), tx);
        cx.spawn(async move |this, cx| {
            if rx.recv().await.is_ok() {
                let _ = this.update(cx, |this, cx| {
                    if this.link_preview.as_ref().is_some_and(|p| p.url == url) {
                        cx.notify();
                    }
                });
            }
        })
        .detach();

        // Reveal the card after the show-delay if this arm is still current.
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(LINK_PREVIEW_SHOW_DELAY)
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.link_preview_gen == generation
                    && let Some(p) = &mut this.link_preview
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
        let Some(p) = self.link_preview.as_mut() else {
            return;
        };
        p.hovering = false;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(LINK_PREVIEW_HIDE_GRACE)
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.link_preview.as_ref().is_some_and(|p| !p.hovering) {
                    this.link_preview = None;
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
    /// collapses the card, so that re-measures the log.
    pub(super) fn arm_inline_preview(&self, msg: &Message, cx: &mut Context<Self>) {
        if crate::settings::link_preview_mode() != crate::settings::LinkPreviewMode::Inline {
            return;
        }
        let Some(url) = crate::preview::first_previewable_url(msg) else {
            return;
        };
        let (tx, rx) = smol::channel::bounded::<String>(1);
        // Only spawns a fetch if the URL isn't already cached/in-flight.
        crate::preview::lookup(&url, &self.controller.runtime(), tx);
        cx.spawn(async move |this, cx| {
            if let Ok(done_url) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    // A failed fetch collapses the card (height change → re-measure
                    // in place without resetting scroll position or breaking
                    // hover-pause); a ready one matches the skeleton height.
                    if matches!(
                        crate::preview::peek(&done_url),
                        crate::preview::PreviewState::None
                    ) {
                        this.queue_row_remeasure(crate::channel_store::RowChange::All, cx);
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
        let hover = self.link_preview.as_ref()?;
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

        let vw = f32::from(viewport.width);
        let vh = f32::from(viewport.height);
        let anchor_x = f32::from(hover.anchor.x);
        let anchor_y = f32::from(hover.anchor.y);
        // Center the card horizontally on the pointer, clamped to the viewport.
        let x = (anchor_x - CARD_W / 2.).min(vw - CARD_W - 8.).max(8.);
        // The pointer sits mid-glyph, so the link occupies roughly half a chat
        // line above and below `anchor_y`. Prefer the card above the link (its
        // bottom GAP px above the link's top); flip below only when it won't fit.
        let half_line = self.font_size * 0.9;
        let link_top = anchor_y - half_line;
        let link_bottom = anchor_y + half_line;
        let top = if link_top - GAP - card_h >= 8. {
            link_top - GAP - card_h
        } else {
            (link_bottom + GAP).min(vh - card_h - 8.).max(8.)
        };
        // `top`/`x` are window coords (like `anchor`), but the overlay layer's
        // local origin sits below the window top — gpui offsets an `absolute`
        // overlay that's a flow child of the non-`relative` root by the chrome
        // stacked above it. Subtract that measured offset (see
        // `link_preview_offset`) so the card lands where `anchor` says.
        let offset = self.link_preview_offset.get();
        let local_top = top - f32::from(offset.y);
        let local_x = x - f32::from(offset.x);

        let mut card = v_flex()
            .absolute()
            .left(px(local_x))
            .top(px(local_top))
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

        Some(gpui::deferred(div().absolute().inset_0().child(card)).into_any_element())
    }

    /// A zero-cost element that continuously records the overlay layer's
    /// window-space origin into [`link_preview_offset`]. Rendered *unconditionally*
    /// (see [`render`](Self::render)) so the offset is always warm — otherwise the
    /// first preview would paint one frame at the wrong spot (offset still `(0,0)`)
    /// before the measure landed. Matches the `inset_0` layer the card renders in.
    pub(super) fn link_preview_probe(&self) -> gpui::AnyElement {
        let offset_cell = self.link_preview_offset.clone();
        div()
            .absolute()
            .inset_0()
            .child(
                gpui::canvas(move |b, _, _| offset_cell.set(b.origin), |_, _, _, _| ())
                    .absolute()
                    .size_full(),
            )
            .into_any_element()
    }

    /// The emote-info popup overlay when one is open, else `None`. A transparent
    /// full-window backdrop (behind the card) closes it on any outside click; the
    /// card itself is `occlude`d so clicking it doesn't close it.
    pub(super) fn render_emote_popup(
        &self,
        _window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let popup = self.emote_popup.as_ref()?;
        const CARD_W: f32 = 260.;
        // Small vertical nudge below the clicked emote; `anchored().snap_to_window_with_margin`
        // keeps the card inside the window on all edges regardless of titlebar/tab-strip offsets.
        let anchor = gpui::point(popup.anchor.x, popup.anchor.y + px(14.));

        let mut card = v_flex()
            .occlude()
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
                        this.emote_popup = None;
                        cx.notify();
                    })),
            );
        }

        // Render backdrop + window-anchored card in a deferred overlay layer so
        // `popup.anchor` (window coordinates) aligns accurately with the clicked emote.
        Some(
            gpui::deferred(
                div()
                    .absolute()
                    .inset_0()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.emote_popup = None;
                            cx.notify();
                        }),
                    )
                    .child(
                        gpui::anchored()
                            .position(anchor)
                            .snap_to_window_with_margin(px(8.))
                            .child(card),
                    ),
            )
            .with_priority(1)
            .into_any_element(),
        )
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

        let mut card = v_flex()
            .occlude()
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
                            .child(SharedString::from("Show only from")),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(cx.theme().muted_foreground)
                            .child(SharedString::from("Leave all unchecked for everyone")),
                    ),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .child(checkbox("broadcaster", "Broadcaster", filter.only_broadcaster, |f, v| {
                        f.only_broadcaster = v;
                    }))
                    .child(checkbox("mods", "Moderators", filter.only_moderators, |f, v| {
                        f.only_moderators = v;
                    }))
                    .child(checkbox("vips", "VIPs", filter.only_vips, |f, v| {
                        f.only_vips = v;
                    }))
                    .child(checkbox("subs", "Subscribers", filter.only_subscribers, |f, v| {
                        f.only_subscribers = v;
                    })),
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
                    .child(checkbox("emote-only", "Emote-only messages", filter.hide_emote_only, |f, v| {
                        f.hide_emote_only = v;
                    }))
                    .child(checkbox("events", "Events & notices", filter.hide_events, |f, v| {
                        f.hide_events = v;
                    })),
            );

        // Keep clicks on the card background from dismissing through the backdrop.
        card = card.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

        Some(
            gpui::deferred(
                div()
                    .absolute()
                    .inset_0()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.filter_popup = None;
                            cx.notify();
                        }),
                    )
                    .child(
                        gpui::anchored()
                            .position(anchor)
                            .snap_to_window_with_margin(px(8.))
                            .child(card),
                    ),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }
}

/// Builds the name-click callback for one message: clicking the author opens that
/// chatter's usercard on the owning [`ChatView`]. Captures only the view handle
/// and the message id — the chatter's identity is resolved from that message when
/// the click fires, so a row's click target carries one cheap id, not a copy of
/// every field.
/// Builds a message row's right-click handler: opens the message menu at the
/// pointer. Captures the view handle + message id, like the other row callbacks.
pub(super) fn row_menu_click_for(
    entity: &Entity<ChatView>,
    pane: crate::tabs::ChatPane,
    msg: &Message,
) -> impl Fn(&gpui::MouseDownEvent, &mut Window, &mut App) + 'static {
    let entity = entity.clone();
    let platform = msg.platform;
    let msg_id = msg.id.clone();
    move |ev, window, cx| {
        entity.update(cx, |this, cx| {
            this.open_row_menu(pane, platform, &msg_id, ev.position, window, cx);
        });
    }
}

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

/// Builds the right-click-to-tag callback for one message: inserts `@name ` into
/// the composer and switches the send target to the chatter's platform. Captures
/// the author's display name + the row's platform (not the send target — tagging
/// a Kick chatter always targets Kick).
pub(super) fn name_right_click_for(
    entity: &Entity<ChatView>,
    msg: &Message,
) -> render::NameRightClick {
    let entity = entity.clone();
    let display_name = msg.author.display_name.clone();
    let platform = msg.platform;
    Box::new(move |window: &mut Window, cx: &mut App| {
        entity.update(cx, |this, cx| {
            this.tag_user(&display_name, platform, window, cx);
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

/// Builds the reply-button callback for one message: starts a reply to it on the
/// owning [`ChatView`]. Captures only the view handle + message id; the reply
/// identity is resolved from the still-present row when clicked.
pub(super) fn reply_click_for(entity: &Entity<ChatView>, msg: &Message) -> render::ReplyClick {
    let entity = entity.clone();
    let platform = msg.platform;
    let msg_id = msg.id.clone();
    std::rc::Rc::new(move |window: &mut Window, cx: &mut App| {
        entity.update(cx, |this, cx| {
            this.start_reply(platform, &msg_id, window, cx);
        });
    })
}

/// Builds the "replying to" line's click callback for one reply message: opens
/// the thread panel seeded from it. Captures the view handle + message id; the
/// chain is rebuilt from the live buffer when the panel renders.
pub(super) fn thread_click_for(entity: &Entity<ChatView>, msg: &Message) -> render::ThreadClick {
    let entity = entity.clone();
    let msg_id = msg.id.clone();
    std::rc::Rc::new(
        move |anchor: Point<Pixels>, _window: &mut Window, cx: &mut App| {
            entity.update(cx, |this, cx| {
                this.open_thread_panel(&msg_id, anchor, cx);
            });
        },
    )
}

/// Builds the mod-button-strip callback for one message (only called for rows
/// whose platform the user can moderate): receives the clicked button's command
/// template and runs it through [`ChatView::run_mod_button`], which resolves
/// the author from the still-present row and dispatches at the row's platform.
pub(super) fn mod_click_for(entity: &Entity<ChatView>, msg: &Message) -> render::ModClick {
    let entity = entity.clone();
    let platform = msg.platform;
    let msg_id = msg.id.clone();
    std::rc::Rc::new(move |command: &str, _window: &mut Window, cx: &mut App| {
        let command = command.to_string();
        entity.update(cx, |this, cx| {
            this.run_mod_button(platform, &msg_id, &command, cx);
        });
    })
}

/// Builds the pin-button callback for one message (only called for rows whose
/// platform the user can moderate — see [`ChatView::can_pin`]): pins it via the
/// owning [`ChatView`], which resolves the message from the still-present row.
pub(super) fn pin_click_for(entity: &Entity<ChatView>, msg: &Message) -> render::PinClick {
    let entity = entity.clone();
    let platform = msg.platform;
    let msg_id = msg.id.clone();
    std::rc::Rc::new(move |window: &mut Window, cx: &mut App| {
        entity.update(cx, |this, cx| {
            this.confirm_pin(platform, &msg_id, window, cx);
        });
    })
}
