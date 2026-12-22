use bks_core::Message;
use gpui::prelude::*;
use gpui::{App, Context, Entity, FontWeight, MouseButton, SharedString, Window, div, px};
use gpui_component::button::Button;
use gpui_component::dialog::DialogButtonProps;
use gpui_component::tooltip::Tooltip;
use gpui_component::{ActiveTheme, Sizable, WindowExt, h_flex, v_flex};

use super::ChatView;
use super::popups::*;
use super::types::*;
use crate::{commands, controller, render};

impl ChatView {
    pub(super) fn confirm_pin(
        &mut self,
        platform: bks_core::Platform,
        msg_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(msg) = self.message_by_id(platform, msg_id, cx) else {
            return;
        };
        self.pin_duration_choice = Some(controller::Controller::PIN_DURATION_SECS);
        let entity = cx.entity();
        let font_size = self.font_size;
        let id = msg.id.clone();
        let platform = msg.platform;
        let label = platform.label();
        window.open_alert_dialog(cx, move |alert, _, cx| {
            let entity = entity.clone();
            let id = id.clone();
            let body = v_flex()
                .gap_2()
                .child(pin_dialog_preview(&msg, font_size))
                .child(pin_duration_chips(&entity, platform, cx));
            alert
                .title(format!("Pin to {label} chat?"))
                .description(body)
                .button_props(
                    DialogButtonProps::default()
                        .ok_text("Pin")
                        .show_cancel(true),
                )
                .on_ok(move |_, _, cx| {
                    entity.update(cx, |this, cx| {
                        let duration = this.pin_duration_choice;
                        this.pin_message(platform, &id, duration, cx);
                    });
                    true
                })
        });
    }

    /// Opens the unpin confirmation dialog for `platform`'s active pin: shows
    /// the pinned message, and only Unpin actually removes it.
    pub(super) fn confirm_unpin(
        &self,
        platform: bks_core::Platform,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pin) = self.channel.read(cx).pins.get(&platform) else {
            return;
        };
        let msg = pin.message.clone();
        let entity = cx.entity();
        let font_size = self.font_size;
        let id = msg.id.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let entity = entity.clone();
            let id = id.clone();
            alert
                .title(format!("Unpin from {} chat?", platform.label()))
                .description(pin_dialog_preview(&msg, font_size))
                .button_props(
                    DialogButtonProps::default()
                        .ok_text("Unpin")
                        .show_cancel(true),
                )
                .on_ok(move |_, _, cx| {
                    entity.update(cx, |this, cx| {
                        // The pin can be replaced while the dialog is open (a
                        // new PinMessage overwrites the platform's slot): only
                        // unpin if the previewed message is still the active
                        // pin, else the confirm would remove a pin the user
                        // never saw.
                        let still_active = this
                            .channel
                            .read(cx)
                            .pins
                            .get(&platform)
                            .is_some_and(|pin| pin.message.id == id);
                        if !still_active {
                            return;
                        }
                        if platform == bks_core::Platform::Twitch {
                            this.controller.unpin_twitch(id.clone());
                        }
                    });
                    true
                })
        });
    }

    /// Pins `msg_id` for `duration` seconds (`None` = until the stream ends).
    /// Twitch-only, by message id (Helix) — [`can_pin`](Self::can_pin) keeps the
    /// 📌 button off other platforms' rows.
    pub(super) fn pin_message(
        &self,
        platform: bks_core::Platform,
        msg_id: &str,
        duration: Option<u32>,
        cx: &App,
    ) {
        let Some(msg) = self.message_by_id(platform, msg_id, cx) else {
            return;
        };
        if msg.platform == bks_core::Platform::Twitch {
            self.controller.pin_twitch(msg.id.clone(), duration);
        }
    }

    /// Whether the logged-in user can pin/unpin on `platform` (gates the per-row
    /// 📌 button and the banner's Unpin). Twitch-only: mod status comes from IRC
    /// USERSTATE and pins go through Helix. Kick *receiving* pins is anonymous
    /// and stays, but pinning/unpinning only exists on Kick's site API, which
    /// rejects third-party OAuth tokens ([`Controller::KICK_UNSUPPORTED`]).
    pub(super) fn can_pin(&self, platform: bks_core::Platform, cx: &App) -> bool {
        platform == bks_core::Platform::Twitch
            && self.channel.read(cx).can_moderate(platform)
            && !crate::session::twitch_scope_missing(commands::SCOPE_CHAT_MESSAGES)
    }

    /// Reconciles `viewer_anims` with the shared channel model's current live
    /// status + viewer counts and arms the self-re-arming 50ms animation timer
    /// while any platform count is still easing. Called from channel event
    /// handling (`ViewersChanged`, `StatusChanged`, `WentLive`, `Row::Live`)
    /// and view init/reconnect — never during `Render::render`.
    pub(super) fn sync_viewer_anims(&mut self, cx: &mut Context<Self>) {
        if !crate::settings::show_status_bar() {
            // Drop the animations so re-enabling later doesn't roll up from a
            // long-stale number.
            self.viewer_anims.clear();
            return;
        }
        let now = std::time::Instant::now();
        let facts = {
            let model = self.channel.read(cx);
            [
                bks_core::Platform::Twitch,
                bks_core::Platform::Kick,
                bks_core::Platform::YouTube,
                bks_core::Platform::TikTok,
            ]
            .map(|platform| {
                (
                    platform,
                    model.live_status.get(&platform).is_some_and(|s| s.live),
                    model.viewer_counts.get(&platform).copied(),
                )
            })
        };
        for (platform, live, target) in facts {
            let name = match platform {
                bks_core::Platform::Kick => self.config.kick_channel.trim(),
                bks_core::Platform::YouTube => self.config.youtube_channel.trim(),
                bks_core::Platform::TikTok => self.config.tiktok_channel.trim(),
                _ => self.config.twitch_channel.trim(),
            };
            if name.is_empty() || !live {
                self.viewer_anims.remove(&platform);
                continue;
            }
            match target {
                None => {
                    self.viewer_anims.remove(&platform);
                }
                Some(target) => match self.viewer_anims.get_mut(&platform) {
                    Some(anim) => {
                        if anim.to != target {
                            // Retarget from the value currently on screen.
                            *anim = ViewerAnim {
                                from: anim.value_at(now),
                                to: target,
                                started: now,
                            };
                        }
                    }
                    // First count for this platform: show it as-is (from == to
                    // reads as already done so no timer ticks for a static count).
                    None => {
                        self.viewer_anims.insert(
                            platform,
                            ViewerAnim {
                                from: target,
                                to: target,
                                started: now,
                            },
                        );
                    }
                },
            }
        }
        if self.viewer_anims.values().any(|a| !a.done(now)) {
            self.schedule_viewer_anim_tick(cx);
        }
    }

    /// The live-status bar above the log: one segment per platform of this tab
    /// that is currently live — platform icon, channel name, a live dot, and the
    /// latest concurrent viewer count ("LIVE" until a count lands), plus a Total
    /// segment when 2+ platforms have counts. `None` (no bar at all) when nothing
    /// is live — the common case, which allocates nothing (like the pin banners'
    /// empty case). Pure read-only render: animation retargeting and timer
    /// scheduling live in [`sync_viewer_anims`](Self::sync_viewer_anims).
    pub(super) fn render_status_bar(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !crate::settings::show_status_bar() {
            return None;
        }
        let now = std::time::Instant::now();
        let model = self.channel.read(cx);
        let facts = [
            bks_core::Platform::Twitch,
            bks_core::Platform::Kick,
            bks_core::Platform::YouTube,
            bks_core::Platform::TikTok,
        ]
        .map(|platform| {
            (
                platform,
                model.live_status.get(&platform).is_some_and(|s| s.live),
                model.viewer_counts.get(&platform).copied(),
            )
        });

        // `Vec::new` doesn't allocate — nothing does until a live platform
        // actually pushes a segment.
        let mut segments: Vec<(bks_core::Platform, SharedString, Option<u64>)> = Vec::new();
        for (platform, live, target) in facts {
            let name = match platform {
                bks_core::Platform::Kick => self.config.kick_channel.trim(),
                bks_core::Platform::YouTube => self.config.youtube_channel.trim(),
                bks_core::Platform::TikTok => self.config.tiktok_channel.trim(),
                _ => self.config.twitch_channel.trim(),
            };
            if name.is_empty() || !live {
                continue;
            }
            let displayed = target.map(|t| {
                self.viewer_anims
                    .get(&platform)
                    .filter(|anim| anim.to == t)
                    .map_or(t, |anim| anim.value_at(now))
            });
            segments.push((platform, SharedString::from(name.to_string()), displayed));
        }
        if segments.is_empty() {
            return None;
        }
        // With two or more counted platforms, a combined total closes the bar.
        // Summing the *displayed* (animating) values keeps it rolling in sync.
        let counted = segments.iter().filter(|(_, _, c)| c.is_some()).count();
        let total = (counted >= 2).then(|| segments.iter().filter_map(|(_, _, c)| *c).sum::<u64>());
        Some(
            h_flex()
                .w_full()
                .px_3()
                .py_1()
                .gap_4()
                .flex_wrap()
                .items_center()
                // The chat surface tone, not the chrome tone: the tab strip sits
                // directly above, and on the same color the two fused into one
                // band. On the content tone the strip ends where the bar starts
                // (and the active tab connects into it); the hairline below
                // separates it from the pins/log.
                .bg(gpui::rgb(render::chat_bg()))
                .border_b_1()
                .border_color(cx.theme().border)
                .text_size(px(self.font_size * 0.9))
                .children(segments.into_iter().map(|(platform, channel, viewers)| {
                    let readout = match viewers {
                        Some(n) => format!("{} viewers", bks_core::format_count(n)),
                        None => "LIVE".to_string(),
                    };
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(crate::platform_icon(platform, 16.))
                        .child(div().font_weight(FontWeight::BOLD).child(channel))
                        // A real dot (not the ● glyph, whose size and vertical
                        // position drift with the chat font).
                        .child(
                            div()
                                .size(px(7.))
                                .rounded_full()
                                .bg(gpui::rgb(render::live_text())),
                        )
                        .child(
                            div()
                                .text_color(cx.theme().muted_foreground)
                                .child(SharedString::from(readout)),
                        )
                }))
                .children(total.map(|total| {
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(
                            div()
                                .font_weight(FontWeight::BOLD)
                                .child(SharedString::from("Total")),
                        )
                        .child(div().text_color(cx.theme().muted_foreground).child(
                            SharedString::from(format!(
                                "{} viewers",
                                bks_core::format_count(total)
                            )),
                        ))
                }))
                // The viewer-list button rides the bar's right edge (a
                // while-live, mods-only feature — it doesn't earn a spot in
                // the composer).
                .child(div().flex_1())
                .children(self.viewerlist_button(cx))
                .into_any_element(),
        )
    }

    /// The chat-mode bar directly above the composer's input row: one group per
    /// platform with any chat restriction active — platform icon + a chip per
    /// active mode ("Followers-only (10m)", "Sub-only", "Emote-only",
    /// "Slow (5s)", "Unique"). `None` (no bar, nothing allocated) when no
    /// platform restricts anything — the common case. Platform-agnostic by
    /// construction: it renders whatever `ChannelModel::chat_modes` holds, so a
    /// connector that starts emitting `ChatEvent::ChatModes` (Kick later) shows
    /// up here with zero UI changes.
    pub(super) fn render_mode_bar(
        &self,
        on_top: bool,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let model = self.channel.read(cx);
        if model.chat_modes.is_empty() {
            return None;
        }
        let mut groups: Vec<(bks_core::Platform, Vec<String>)> = Vec::new();
        for platform in [
            bks_core::Platform::Twitch,
            bks_core::Platform::Kick,
            bks_core::Platform::YouTube,
            bks_core::Platform::TikTok,
        ] {
            let Some(modes) = model.chat_modes.get(&platform) else {
                continue;
            };
            let mut chips = Vec::new();
            if let Some(min) = modes.followers_only {
                chips.push(if min.is_zero() {
                    "Followers-only".to_string()
                } else {
                    format!(
                        "Followers-only ({})",
                        bks_core::format_duration(min.as_secs())
                    )
                });
            }
            if modes.subscribers_only {
                chips.push("Sub-only".to_string());
            }
            if modes.emote_only {
                chips.push("Emote-only".to_string());
            }
            if let Some(gap) = modes.slow {
                chips.push(format!(
                    "Slow ({})",
                    bks_core::format_duration(gap.as_secs())
                ));
            }
            if modes.unique {
                chips.push("Unique".to_string());
            }
            if !chips.is_empty() {
                groups.push((platform, chips));
            }
        }
        if groups.is_empty() {
            return None;
        }
        let chip_text = px(self.font_size * 0.85);
        let mut bar = h_flex()
            .w_full()
            .px_2()
            .py_1()
            .gap_3()
            .flex_wrap()
            .items_center()
            // Same chrome tone as the input bar; a hairline separates it from the
            // log — below the bar when it sits on top, above it when at bottom.
            .bg(gpui::rgb(render::tab_bar_bg()))
            .border_color(cx.theme().border);
        bar = if on_top {
            bar.border_b_1()
        } else {
            bar.border_t_1()
        };
        Some(
            bar.children(groups.into_iter().map(|(platform, chips)| {
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(crate::platform_icon(platform, 14.))
                    .children(chips.into_iter().map(|label| {
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded(px(4.))
                            .bg(cx.theme().muted)
                            .text_color(cx.theme().muted_foreground)
                            .text_size(chip_text)
                            .child(SharedString::from(label))
                    }))
            }))
            .into_any_element(),
        )
    }
    /// Schedules one repaint tick for the viewer-count animation — coalesced
    /// and self-re-arming while any animation is still running (never re-armed
    /// from `Render::render`).
    pub(super) fn schedule_viewer_anim_tick(&mut self, cx: &mut Context<Self>) {
        if self.viewer_anim_tick_pending {
            return;
        }
        self.viewer_anim_tick_pending = true;
        cx.spawn(async move |view, cx| {
            cx.background_executor().timer(VIEWER_ANIM_TICK).await;
            let _ = view.update(cx, |view, cx| {
                view.viewer_anim_tick_pending = false;
                let now = std::time::Instant::now();
                if crate::settings::show_status_bar()
                    && view.viewer_anims.values().any(|a| !a.done(now))
                {
                    view.schedule_viewer_anim_tick(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The pinned-message overlay floating over the chat log's top edge: one
    /// card per platform with an active pin (and the platform not hidden in
    /// settings) — 📌 + "Pinned by X", the message rendered like a chat line, an
    /// Unpin button for moderators, and an ✕ that *collapses* the card. A
    /// collapsed pin isn't gone: a small 📌 chip stays at the top-right and a
    /// click brings the card(s) back.
    pub(super) fn render_pin_overlay(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        // No pins is the common case (every frame) — skip the deep message clone.
        if self.channel.read(cx).pins.is_empty() {
            self.pin_overlay_height.set(px(0.));
            return None;
        }
        // Clone the shared model's pins so we don't hold a model borrow across the
        // per-card render (which needs `cx`).
        let pins: Vec<(bks_core::Platform, ActivePin)> = self
            .channel
            .read(cx)
            .pins
            .iter()
            .map(|(p, pin)| (*p, pin.clone()))
            .collect();
        let mut cards: Vec<gpui::AnyElement> = Vec::new();
        let mut collapsed = 0usize;
        for platform in [bks_core::Platform::Twitch, bks_core::Platform::Kick] {
            let Some(pin) = pins
                .iter()
                .find(|(p, _)| *p == platform)
                .map(|(_, pin)| pin)
            else {
                continue;
            };
            if pin.expired() || !crate::settings::show_pinned(platform) {
                continue;
            }
            if self
                .dismissed_pins
                .contains(&(platform, pin.message.id.clone()))
            {
                collapsed += 1;
                continue;
            }
            cards.push(self.render_pin_banner(platform, pin, cx));
        }
        if cards.is_empty() && collapsed == 0 {
            self.pin_overlay_height.set(px(0.));
            return None;
        }
        // Full-bleed banners pinned to the chat's top edge; the collapsed-pin
        // chip floats at the top-right below them. The cards stack (not the
        // small right-aligned chip) is what occludes rows, so only its height
        // is canvas-measured into `pin_overlay_height` for the jump offset —
        // all-collapsed measures 0.
        let height_cell = self.pin_overlay_height.clone();
        let mut col = v_flex().w_full().child(
            v_flex().relative().children(cards).child(
                gpui::canvas(
                    move |b, _, _| height_cell.set(b.size.height),
                    |_, _, _, _| (),
                )
                .absolute()
                .size_full(),
            ),
        );
        if collapsed > 0 {
            col = col.child(
                h_flex().justify_end().pt_1().pr_2().child(
                    div()
                        .id("restore-pins")
                        // Block the row (and its hover reply/pin buttons)
                        // painted underneath from also receiving the click.
                        .occlude()
                        .px_2()
                        .py_0p5()
                        .rounded_full()
                        .bg(gpui::rgb(render::panel_bg()))
                        .border_1()
                        .border_color(gpui::rgb(render::panel_border()))
                        .shadow_sm()
                        .text_size(px(self.font_size * 0.8))
                        .cursor_pointer()
                        // Opaque — a hover style replaces the base bg, and the
                        // translucent chrome_hover would let the rows this chip
                        // occludes bleed through.
                        .hover(|s| s.bg(gpui::rgb(render::panel_hover())))
                        .tooltip(|window, cx| {
                            Tooltip::new("Show the pinned message").build(window, cx)
                        })
                        .flex()
                        .items_center()
                        .gap_1()
                        // svg() needs its own text color — nothing cascades.
                        .child(
                            gpui::svg()
                                .path("icons/pin.svg")
                                .size(px(self.font_size * 0.8))
                                .flex_none()
                                .text_color(cx.theme().foreground),
                        )
                        .when(collapsed > 1, |chip| {
                            chip.child(SharedString::from(collapsed.to_string()))
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.dismissed_pins.clear();
                                cx.notify();
                                cx.stop_propagation();
                            }),
                        ),
                ),
            );
        }
        Some(
            gpui::image_cache(self.image_cache.clone())
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .child(col)
                .into_any_element(),
        )
    }

    pub(super) fn render_pin_banner(
        &self,
        platform: bks_core::Platform,
        pin: &ActivePin,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = render::palette();
        // The banner's message renders with the shared non-selectable message
        // renderer (badges, colored name, emotes) — banner text isn't part of
        // the log's drag-select. The author name (and `@mentions` in the body)
        // open the chatter's usercard on the pin's platform, like they do in
        // the log; the click resolves the identity by name (the pinned message
        // may no longer be in the log buffer, so we can't key on its id).
        let author_login = pin.message.author.login.clone();
        let name_click: render::NameClick = {
            let entity = cx.entity();
            let login = author_login.clone();
            Box::new(move |_window: &mut Window, cx: &mut App| {
                entity.update(cx, |this, cx| {
                    this.open_usercard_named(&login, platform, cx);
                    cx.notify();
                });
            })
        };
        let mention_click = mention_click_for_platform(&cx.entity(), platform);
        let handlers = render::RowHandlers {
            name_click: Some(name_click),
            mention_click: Some(mention_click),
            ..Default::default()
        };
        let message = render::render_message_plain(
            &pin.message,
            render::RowFlags::default(),
            self.font_size,
            handlers,
        );

        let pinned_by = pin.pinned_by.clone();
        let msg_id = pin.message.id.clone();

        // A full-width banner flush to the chat's top edge, floating over the
        // log (the shadow separates it from the rows scrolling underneath).
        // Two rows: a small "📌 Pinned by X" header with the Unpin/✕ controls
        // on its right, then the message on its own full-width line — so when
        // Twitch and Kick pins stack, the messages stay column-aligned no
        // matter how long each pinner's name is.
        // `occlude` keeps clicks on it from also hitting the row below.
        let mut header = h_flex().w_full().items_center().gap_2().child(
            h_flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap_1()
                .text_size(px(self.font_size * 0.75))
                .text_color(gpui::rgb(p.event_text))
                // svg() needs its own text color — nothing cascades.
                .child(
                    gpui::svg()
                        .path("icons/pin.svg")
                        .size(px(self.font_size * 0.8))
                        .flex_none()
                        .text_color(gpui::rgb(p.event_text)),
                )
                .map(|row| {
                    if pinned_by.is_empty() {
                        row.child(SharedString::from("Pinned"))
                    } else {
                        // The pinning moderator's name is clickable (opens their
                        // usercard on the pin's platform), the rest is label text.
                        let entity = cx.entity();
                        let name = pinned_by.clone();
                        row.child(SharedString::from("Pinned by")).child(
                            div()
                                .id(SharedString::from(format!("pin-by-{platform:?}")))
                                .cursor_pointer()
                                .hover(|s| s.underline())
                                .child(SharedString::from(pinned_by.clone()))
                                .on_mouse_down(MouseButton::Left, move |_, _window, cx| {
                                    entity.update(cx, |this, cx| {
                                        this.open_usercard_named(&name, platform, cx);
                                        cx.notify();
                                    });
                                }),
                        )
                    }
                }),
        );

        if self.can_pin(platform, cx) {
            header = header.child(
                Button::new(SharedString::from(format!("unpin-{platform:?}")))
                    .label("Unpin")
                    .outline()
                    .xsmall()
                    .compact()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.confirm_unpin(platform, window, cx);
                    })),
            );
        }

        header = header.child(
            div()
                .id(SharedString::from(format!("dismiss-pin-{platform:?}")))
                .flex_none()
                .px_1()
                .rounded_sm()
                .cursor_pointer()
                .text_color(cx.theme().muted_foreground)
                .hover(|s| {
                    s.bg(render::chrome_hover())
                        .text_color(cx.theme().foreground)
                })
                .child(SharedString::from("✕"))
                .tooltip(|window, cx| {
                    Tooltip::new("Collapse — the pin chip brings it back").build(window, cx)
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.dismissed_pins.insert((platform, msg_id.clone()));
                        cx.notify();
                    }),
                ),
        );

        v_flex()
            .occlude()
            .w_full()
            .gap_0p5()
            .px_2()
            .py_1()
            .bg(gpui::rgb(p.event_bg))
            .border_l_2()
            .border_color(gpui::rgb(p.event_text))
            .shadow_md()
            .child(header)
            .child(
                // Cap the banner's height so a wall-of-text pin can't shove the
                // log off screen; the content still wraps inside.
                div()
                    .w_full()
                    .min_w_0()
                    .max_h(px(120.))
                    .overflow_hidden()
                    .child(message),
            )
            .into_any_element()
    }
}

/// The message preview inside the pin/unpin confirmation dialog: the message
/// rendered like a chat line (badges, colored name, emotes inline) in the same
/// tinted, accent-barred box it will occupy as a banner.
/// The pin dialog's duration options: timed (Twitch's API takes 30s–30m) or
/// "until the stream ends" (Helix with no duration param). Kick's pin endpoint
/// always wants a number, so the open-ended option is Twitch-only.
pub(super) const PIN_DURATIONS: &[(&str, Option<u32>)] = &[
    ("30s", Some(30)),
    ("1m", Some(60)),
    ("5m", Some(300)),
    ("10m", Some(600)),
    ("20m", Some(1200)),
    ("30m", Some(1800)),
    ("Until stream ends", None),
];

/// Clickable duration selection chip shared by the pin dialog and the Stream
/// Tools poll/prediction duration pickers.
pub(super) fn duration_chip(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    selected: bool,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .px_2()
        .py_0p5()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .text_size(px(12.))
        .cursor_pointer()
        .when(selected, |d| {
            d.bg(cx.theme().accent)
                .text_color(cx.theme().accent_foreground)
        })
        .hover(|d| d.bg(cx.theme().accent.opacity(0.7)))
        .child(label.into())
}

/// The pin dialog's clickable duration-chip row. A free fn: the dialog builder
/// runs against the window root with a plain `App`, so it reads the current
/// selection off the view entity and writes clicks back through it (the
/// notify re-runs the dialog builder, updating the highlight).
pub(super) fn pin_duration_chips(
    entity: &Entity<ChatView>,
    platform: bks_core::Platform,
    cx: &App,
) -> impl IntoElement {
    let selected = entity.read(cx).pin_duration_choice;
    h_flex()
        .gap_1()
        .flex_wrap()
        .items_center()
        .child(
            div()
                .text_size(px(12.))
                .text_color(cx.theme().muted_foreground)
                .child(SharedString::from("Pin for:")),
        )
        .children(
            PIN_DURATIONS
                .iter()
                .filter(|(_, secs)| secs.is_some() || platform == bks_core::Platform::Twitch)
                .map(|&(label, secs)| {
                    let entity = entity.clone();
                    duration_chip(SharedString::from(label), label, selected == secs, cx).on_click(
                        move |_, _, cx| {
                            entity.update(cx, |this, cx| {
                                this.pin_duration_choice = secs;
                                cx.notify();
                            });
                        },
                    )
                }),
        )
}

pub(super) fn pin_dialog_preview(msg: &Message, font_size: f32) -> gpui::AnyElement {
    let rendered = render::render_message_plain(
        msg,
        render::RowFlags::default(),
        font_size,
        render::RowHandlers::default(),
    );
    let p = render::palette();
    div()
        .w_full()
        .min_w_0()
        // Breathing room under the dialog title — the kit packs the description
        // right against it, while its footer gap is generous, which read as
        // lopsided.
        .mt_3()
        .max_h(px(160.))
        .overflow_hidden()
        .px_2()
        .py_1()
        .rounded_md()
        .bg(gpui::rgb(p.event_bg))
        .border_l_2()
        .border_color(gpui::rgb(p.event_text))
        .child(rendered)
        .into_any_element()
}
