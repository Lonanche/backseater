use super::*;
use gpui_component::checkbox::Checkbox;
use gpui_component::color_picker::{ColorPicker, ColorPickerEvent, ColorPickerState};
use gpui_component::combobox::Combobox;
use gpui_component::input::Input;

pub(super) struct OverlayColorPickers {
    tab_id: u64,
    font: Entity<FontCombobox>,
    text: Entity<ColorPickerState>,
    bg: Entity<ColorPickerState>,
    _subs: Vec<Subscription>,
}

impl SettingsView {
    pub(super) fn prefill_tab_overlay(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        let overlay = tab.config.overlay.clone();
        self.settings_inputs
            .overlay_custom_css
            .update(cx, |s, cx| s.set_value(&overlay.custom_css, window, cx));
    }

    fn ensure_overlay_pickers(
        &mut self,
        tab_id: u64,
        cfg: &tabs::OverlayConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (
        &Entity<FontCombobox>,
        &Entity<ColorPickerState>,
        &Entity<ColorPickerState>,
    ) {
        let needs_rebuild = self
            .overlay_color_pickers
            .as_ref()
            .is_none_or(|p| p.tab_id != tab_id);
        if needs_rebuild {
            let current_font =
                (!cfg.font_family.trim().is_empty()).then_some(cfg.font_family.as_str());
            let (font, font_sub) = Self::build_font_combobox(
                current_font,
                |this, family, cx| {
                    let value = family.unwrap_or_default();
                    this.update_tab_overlay(cx, move |cfg| cfg.font_family = value);
                },
                window,
                cx,
            );
            let text_start = packed_to_hsla(cfg.text_color);
            let bg_start = packed_to_hsla(cfg.bg_color);
            let text = cx.new(|cx| ColorPickerState::new(window, cx).default_value(text_start));
            let bg = cx.new(|cx| ColorPickerState::new(window, cx).default_value(bg_start));
            let s1 = cx.subscribe(&text, |this, _, ev: &ColorPickerEvent, cx| {
                let ColorPickerEvent::Change(color) = ev;
                if let Some(color) = color {
                    let packed = hsla_to_packed(*color);
                    this.update_tab_overlay(cx, move |cfg| cfg.text_color = packed);
                }
            });
            let s2 = cx.subscribe(&bg, |this, _, ev: &ColorPickerEvent, cx| {
                let ColorPickerEvent::Change(color) = ev;
                if let Some(color) = color {
                    let packed = hsla_to_packed(*color);
                    this.update_tab_overlay(cx, move |cfg| cfg.bg_color = packed);
                }
            });
            self.overlay_color_pickers = Some(OverlayColorPickers {
                tab_id,
                font,
                text,
                bg,
                _subs: vec![font_sub, s1, s2],
            });
        }
        let pickers = self
            .overlay_color_pickers
            .as_ref()
            .expect("overlay_color_pickers initialized");
        (&pickers.font, &pickers.text, &pickers.bg)
    }

    fn update_tab_overlay(
        &self,
        cx: &mut Context<Self>,
        mutate: impl FnOnce(&mut tabs::OverlayConfig) + 'static,
    ) {
        self.with_tab(cx, move |app, ix, cx| {
            let Some(mut cfg) = app.tabs.get(ix).map(|t| t.config.overlay.clone()) else {
                return;
            };
            mutate(&mut cfg);
            app.set_tab_overlay(ix, cfg, cx);
        });
    }

    pub(super) fn add_overlay_bot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self
            .settings_inputs
            .overlay_bot_name
            .read(cx)
            .value()
            .trim()
            .to_lowercase();
        if raw.is_empty() {
            return;
        }
        self.settings_inputs
            .overlay_bot_name
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.update_tab_overlay(cx, move |cfg| {
            if !cfg
                .bot_names
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&raw))
            {
                cfg.bot_names.push(raw);
            }
        });
    }

    pub(super) fn apply_overlay_custom_css(&self, cx: &mut Context<Self>) {
        let value = self
            .settings_inputs
            .overlay_custom_css
            .read(cx)
            .value()
            .to_string();
        self.update_tab_overlay(cx, move |cfg| cfg.custom_css = value);
    }

    pub(super) fn apply_overlay_port(&self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.settings_inputs.overlay_port.read(cx).value();
        let Ok(port) = raw.trim().parse::<u16>() else {
            let current = self.settings.overlay_server.port.to_string();
            self.settings_inputs
                .overlay_port
                .update(cx, |st, cx| st.set_value(current, window, cx));
            return;
        };
        let clamped = port.max(1024);
        if clamped != port {
            let s = clamped.to_string();
            self.settings_inputs
                .overlay_port
                .update(cx, |st, cx| st.set_value(s, window, cx));
        }
        let mut next = self.settings.overlay_server.clone();
        next.port = clamped;
        self.with_app(cx, move |app, cx| app.set_overlay_server(next, cx));
    }

    fn stepper_control(
        id_prefix: &'static str,
        label: String,
        (dec_disabled, inc_disabled): (bool, bool),
        on_dec: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        on_inc: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        h_flex()
            .items_center()
            .gap_2()
            .child(
                Button::new(SharedString::from(format!("{id_prefix}-dec")))
                    .label("–")
                    .small()
                    .outline()
                    .disabled(dec_disabled)
                    .on_click(cx.listener(move |this, _, _, cx| on_dec(this, cx))),
            )
            .child(
                div()
                    .w(px(58.))
                    .text_center()
                    .text_size(px(13.))
                    .child(SharedString::from(label)),
            )
            .child(
                Button::new(SharedString::from(format!("{id_prefix}-inc")))
                    .label("+")
                    .small()
                    .outline()
                    .disabled(inc_disabled)
                    .on_click(cx.listener(move |this, _, _, cx| on_inc(this, cx))),
            )
            .into_any_element()
    }

    pub(super) fn tab_overlay_section(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(tab) = self.tabs.get(ix) else {
            return div().into_any_element();
        };
        let tab_id = tab.id;
        let cfg = tab.config.overlay.clone();
        let url = self
            .app
            .upgrade()
            .and_then(|app| app.read(cx).overlay_url_for_tab(ix));

        let status_line = match &self.overlay_status {
            crate::overlay::ServerStatus::Stopped => {
                "Server stopped (enable an overlay to start)".to_string()
            }
            crate::overlay::ServerStatus::Running { bind_addr, lan_ip } => {
                if let Some(ip) = lan_ip {
                    format!("Listening on {bind_addr} (LAN IP: {ip})")
                } else {
                    format!("Listening on {bind_addr}")
                }
            }
            crate::overlay::ServerStatus::Error(err) => format!("Server error: {err}"),
        };

        let mut overlay_card = setting_card().child(switch_row(
            "overlay-enabled",
            "Enable OBS overlay",
            Some("Host a local browser-source overlay for this tab while Backseater is open."),
            cfg.enabled,
            cx.listener(|this, checked: &bool, _, cx| {
                let on = *checked;
                this.overlay_copied = false;
                this.update_tab_overlay(cx, move |cfg| cfg.enabled = on);
            }),
        ));

        if cfg.enabled {
            let copy_label = if self.overlay_copied {
                "Copied"
            } else {
                "Copy OBS URL"
            };
            let url_display = url.clone().unwrap_or_else(|| "Generating URL…".to_string());
            overlay_card = overlay_card.child(card_divider()).child(
                v_flex()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .child(
                        div()
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .bg(cx.theme().secondary)
                            .border_1()
                            .border_color(cx.theme().border)
                            .text_xs()
                            .text_color(cx.theme().foreground)
                            .overflow_hidden()
                            .child(SharedString::from(url_display)),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                Button::new("overlay-copy-url")
                                    .label(copy_label)
                                    .small()
                                    .primary()
                                    .disabled(url.is_none())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.with_tab(cx, |app, ix, cx| {
                                            app.copy_overlay_url(ix, cx)
                                        });
                                        this.overlay_copied = true;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("overlay-open-preview")
                                    .label("Open in browser")
                                    .small()
                                    .outline()
                                    .disabled(url.is_none())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.with_tab(cx, |app, ix, cx| {
                                            app.open_overlay_preview(ix, cx)
                                        });
                                    })),
                            )
                            .child(
                                Button::new("overlay-regen-slug")
                                    .label("Regenerate link")
                                    .small()
                                    .ghost()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.overlay_copied = false;
                                        this.with_tab(cx, |app, ix, cx| {
                                            app.regenerate_tab_overlay_slug(ix, cx)
                                        });
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(
                                if matches!(
                                    self.overlay_status,
                                    crate::overlay::ServerStatus::Error(_)
                                ) {
                                    gpui::rgb(render::highlight_error().1).into()
                                } else {
                                    cx.theme().muted_foreground
                                },
                            )
                            .child(SharedString::from(status_line)),
                    ),
            );
        }

        // Bot chips
        let bot_chips =
            h_flex()
                .flex_wrap()
                .gap_1p5()
                .children(cfg.bot_names.iter().enumerate().map(|(i, bot)| {
                    let bot_name = bot.clone();
                    term_chip(cx)
                        .child(SharedString::from(bot.clone()))
                        .child(chip_remove(
                            SharedString::from(format!("overlay-bot-rm-{i}")),
                            cx.listener(move |this, _, _, cx| {
                                let target = bot_name.clone();
                                this.update_tab_overlay(cx, move |cfg| {
                                    cfg.bot_names.retain(|b| !b.eq_ignore_ascii_case(&target));
                                });
                            }),
                            cx,
                        ))
                }));

        let platform_checks = h_flex().flex_wrap().gap_4().children(
            [
                (bks_core::Platform::Twitch, "Twitch"),
                (bks_core::Platform::Kick, "Kick"),
                (bks_core::Platform::YouTube, "YouTube"),
                (bks_core::Platform::TikTok, "TikTok"),
            ]
            .into_iter()
            .map(|(platform, label)| {
                let checked = cfg.platforms.enabled(platform);
                let icon = crate::assets::platform_icon_url(platform).map(|url| {
                    let (w, h) = crate::assets::platform_icon_size(platform, 13.0);
                    img(url).w(px(w)).h(px(h)).flex_none()
                });
                h_flex().items_center().gap_1p5().children(icon).child(
                    Checkbox::new(SharedString::from(format!("overlay-platform-{label}")))
                        .small()
                        .label(label)
                        .checked(checked)
                        .on_click(cx.listener(move |this, on: &bool, _, cx| {
                            let on = *on;
                            this.update_tab_overlay(cx, move |cfg| {
                                *cfg.platforms.toggle_mut(platform) = on;
                            });
                        })),
                )
            }),
        );

        let filter_card = setting_card()
            .child(
                v_flex()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(13.))
                            .child(SharedString::from("Platforms")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(gpui::rgb(render::offline_text()))
                            .child(SharedString::from(
                                "Choose which platforms from this tab appear on the overlay.",
                            )),
                    )
                    .child(platform_checks),
            )
            .child(card_divider())
            .child(switch_row(
                "overlay-hide-bots",
                "Hide bots",
                Some("Hide messages from users with a bot badge or in the bot list below."),
                cfg.hide_bots,
                cx.listener(|this, checked: &bool, _, cx| {
                    let on = *checked;
                    this.update_tab_overlay(cx, move |cfg| cfg.hide_bots = on);
                }),
            ))
            .child(card_divider())
            .child(
                v_flex()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(SharedString::from("Bot usernames")),
                    )
                    .when(!cfg.bot_names.is_empty(), |this| this.child(bot_chips))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(Input::new(&self.settings_inputs.overlay_bot_name).flex_1())
                            .child(
                                Button::new("overlay-add-bot")
                                    .label("Add")
                                    .small()
                                    .outline()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.add_overlay_bot(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("overlay-reset-bots")
                                    .label("Reset defaults")
                                    .small()
                                    .ghost()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.update_tab_overlay(cx, |cfg| {
                                            cfg.bot_names = tabs::default_overlay_bot_names();
                                        });
                                    })),
                            ),
                    ),
            )
            .child(card_divider())
            .child(switch_row(
                "overlay-hide-commands",
                "Hide !commands",
                Some("Hide messages whose text starts with `!`."),
                cfg.hide_commands,
                cx.listener(|this, checked: &bool, _, cx| {
                    let on = *checked;
                    this.update_tab_overlay(cx, move |cfg| cfg.hide_commands = on);
                }),
            ))
            .child(card_divider())
            .child(switch_row(
                "overlay-hide-events",
                "Hide events",
                Some("Hide subscriptions, gifts, raids, and donation alerts on the overlay."),
                cfg.hide_events,
                cx.listener(|this, checked: &bool, _, cx| {
                    let on = *checked;
                    this.update_tab_overlay(cx, move |cfg| cfg.hide_events = on);
                }),
            ));

        let max_ctrl = Self::stepper_control(
            "overlay-max-msgs",
            format!("{}", cfg.max_messages),
            (cfg.max_messages <= 5, cfg.max_messages >= 100),
            |this, cx| {
                this.update_tab_overlay(cx, |cfg| {
                    cfg.max_messages = cfg.max_messages.saturating_sub(5).max(5);
                });
            },
            |this, cx| {
                this.update_tab_overlay(cx, |cfg| {
                    cfg.max_messages = (cfg.max_messages + 5).min(100);
                });
            },
            cx,
        );

        let mut lifetime_card = setting_card()
            .child(setting_row(
                "Max messages",
                Some("Oldest messages are removed once the overlay exceeds this count."),
                max_ctrl,
            ))
            .child(card_divider())
            .child(switch_row(
                "overlay-newest-on-top",
                "Newest messages on top",
                Some("Show new messages at the top instead of the bottom."),
                cfg.newest_on_top,
                cx.listener(|this, checked: &bool, _, cx| {
                    let on = *checked;
                    this.update_tab_overlay(cx, move |cfg| cfg.newest_on_top = on);
                }),
            ))
            .child(card_divider())
            .child(switch_row(
                "overlay-fade-enabled",
                "Fade out old messages",
                Some("Automatically fade out and remove messages after a delay."),
                cfg.fade_after_secs.is_some(),
                cx.listener(|this, checked: &bool, _, cx| {
                    let on = *checked;
                    this.update_tab_overlay(cx, move |cfg| {
                        cfg.fade_after_secs = if on { Some(30) } else { None };
                    });
                }),
            ));

        if let Some(secs) = cfg.fade_after_secs {
            let fade_ctrl = Self::stepper_control(
                "overlay-fade-secs",
                format!("{secs} s"),
                (secs <= 5, secs >= 300),
                |this, cx| {
                    this.update_tab_overlay(cx, |cfg| {
                        if let Some(s) = cfg.fade_after_secs {
                            cfg.fade_after_secs = Some(s.saturating_sub(5).max(5));
                        }
                    });
                },
                |this, cx| {
                    this.update_tab_overlay(cx, |cfg| {
                        if let Some(s) = cfg.fade_after_secs {
                            cfg.fade_after_secs = Some((s + 5).min(300));
                        }
                    });
                },
                cx,
            );
            lifetime_card = lifetime_card.child(card_divider()).child(setting_row(
                "Fade after",
                None,
                fade_ctrl,
            ));
        }

        let font_size_ctrl = Self::stepper_control(
            "overlay-font-size",
            format!("{:.0} px", cfg.font_size),
            (cfg.font_size <= 10.0, cfg.font_size >= 64.0),
            |this, cx| {
                this.update_tab_overlay(cx, |cfg| {
                    cfg.font_size = (cfg.font_size - 2.0).max(10.0);
                });
            },
            |this, cx| {
                this.update_tab_overlay(cx, |cfg| {
                    cfg.font_size = (cfg.font_size + 2.0).min(64.0);
                });
            },
            cx,
        );

        let emote_scale_ctrl = Self::stepper_control(
            "overlay-emote-scale",
            format!("{:.2}x", cfg.emote_scale),
            (cfg.emote_scale <= 1.0, cfg.emote_scale >= 3.0),
            |this, cx| {
                this.update_tab_overlay(cx, |cfg| {
                    cfg.emote_scale = (cfg.emote_scale - 0.25).max(1.0);
                });
            },
            |this, cx| {
                this.update_tab_overlay(cx, |cfg| {
                    cfg.emote_scale = (cfg.emote_scale + 0.25).min(3.0);
                });
            },
            cx,
        );

        let message_gap_ctrl = Self::stepper_control(
            "overlay-message-gap",
            format!("{:.0} px", cfg.message_gap),
            (cfg.message_gap <= 0.0, cfg.message_gap >= 32.0),
            |this, cx| {
                this.update_tab_overlay(cx, |cfg| {
                    cfg.message_gap = (cfg.message_gap - 1.0).max(0.0);
                });
            },
            |this, cx| {
                this.update_tab_overlay(cx, |cfg| {
                    cfg.message_gap = (cfg.message_gap + 1.0).min(32.0);
                });
            },
            cx,
        );

        let bg_opacity_pct = (cfg.bg_opacity * 100.0).round() as i32;
        let bg_opacity_ctrl = Self::stepper_control(
            "overlay-bg-opacity",
            format!("{bg_opacity_pct}%"),
            (bg_opacity_pct <= 0, bg_opacity_pct >= 100),
            |this, cx| {
                this.update_tab_overlay(cx, |cfg| {
                    cfg.bg_opacity = ((cfg.bg_opacity * 10.0).round() - 1.0).max(0.0) / 10.0;
                });
            },
            |this, cx| {
                this.update_tab_overlay(cx, |cfg| {
                    cfg.bg_opacity = ((cfg.bg_opacity * 10.0).round() + 1.0).min(10.0) / 10.0;
                });
            },
            cx,
        );

        let (font_picker, text_picker, bg_picker) =
            self.ensure_overlay_pickers(tab_id, &cfg, window, cx);
        let font_picker_el = Combobox::new(font_picker)
            .w(px(220.))
            .menu_max_h(px(320.))
            .placeholder(DEFAULT_FONT_LABEL)
            .into_any_element();
        let text_picker_el = ColorPicker::new(text_picker).into_any_element();
        let bg_picker_el = ColorPicker::new(bg_picker).into_any_element();

        let appearance_card = setting_card()
            .child(setting_row("Font", None, font_picker_el))
            .child(card_divider())
            .child(setting_row("Font size", None, font_size_ctrl))
            .child(card_divider())
            .child(setting_row("Emote scale", None, emote_scale_ctrl))
            .child(card_divider())
            .child(setting_row(
                "Line spacing",
                Some("Vertical space between messages in the overlay."),
                message_gap_ctrl,
            ))
            .child(card_divider())
            .child(switch_row(
                "overlay-show-badges",
                "Show badges",
                None,
                cfg.show_badges,
                cx.listener(|this, checked: &bool, _, cx| {
                    let on = *checked;
                    this.update_tab_overlay(cx, move |cfg| cfg.show_badges = on);
                }),
            ))
            .child(card_divider())
            .child(switch_row(
                "overlay-show-platform",
                "Show platform icon",
                None,
                cfg.show_platform_icon,
                cx.listener(|this, checked: &bool, _, cx| {
                    let on = *checked;
                    this.update_tab_overlay(cx, move |cfg| cfg.show_platform_icon = on);
                }),
            ))
            .child(card_divider())
            .child(switch_row(
                "overlay-text-outline",
                "Text outline",
                Some("Adds a crisp dark drop shadow so chat stays readable over bright gameplay."),
                cfg.name_outline,
                cx.listener(|this, checked: &bool, _, cx| {
                    let on = *checked;
                    this.update_tab_overlay(cx, move |cfg| cfg.name_outline = on);
                }),
            ))
            .child(card_divider())
            .child(setting_row("Text color", None, text_picker_el))
            .child(card_divider())
            .child(setting_row("Background color", None, bg_picker_el))
            .child(card_divider())
            .child(setting_row("Background opacity", None, bg_opacity_ctrl))
            .child(card_divider())
            .child(
                v_flex()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child(SharedString::from("Custom CSS")),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(Input::new(&self.settings_inputs.overlay_custom_css).flex_1())
                            .child(
                                Button::new("overlay-apply-css")
                                    .label("Apply")
                                    .small()
                                    .outline()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.apply_overlay_custom_css(cx);
                                    })),
                            ),
                    ),
            );

        v_flex()
            .gap_5()
            .child(
                v_flex()
                    .gap_2()
                    .child(section_title("OBS Browser Source"))
                    .child(overlay_card),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(section_title("Filter (overlay only)"))
                    .child(filter_card),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(section_title("Messages & fade"))
                    .child(lifetime_card),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(section_title("Appearance"))
                    .child(appearance_card),
            )
            .into_any_element()
    }

    pub(super) fn overlay_server_section(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let srv = &self.settings.overlay_server;
        let detected_ip = crate::overlay::detect_lan_ip();
        let status_text = match &self.overlay_status {
            crate::overlay::ServerStatus::Stopped => {
                "Stopped — starts automatically when any tab enables its overlay.".to_string()
            }
            crate::overlay::ServerStatus::Running { bind_addr, lan_ip } => {
                if let Some(ip) = lan_ip {
                    format!("Running on {bind_addr} (LAN IP: {ip})")
                } else {
                    format!("Running on {bind_addr}")
                }
            }
            crate::overlay::ServerStatus::Error(err) => format!("Error: {err}"),
        };

        let lan_desc = match detected_ip {
            Some(ip) => format!(
                "Listen on 0.0.0.0 so OBS on a second PC on your LAN can connect via {ip}. Windows Firewall will prompt on first enable — allow Private networks."
            ),
            None => "Listen on 0.0.0.0 so OBS on a second PC on your LAN can connect. Windows Firewall will prompt on first enable — allow Private networks.".to_string(),
        };

        v_flex()
            .gap_5()
            .child(
                v_flex().gap_2().child(section_title("Status")).child(
                    setting_card().child(
                        div()
                            .px_3()
                            .py_2()
                            .text_sm()
                            .text_color(
                                if matches!(
                                    self.overlay_status,
                                    crate::overlay::ServerStatus::Error(_)
                                ) {
                                    gpui::rgb(render::highlight_error().1).into()
                                } else {
                                    cx.theme().foreground
                                },
                            )
                            .child(SharedString::from(status_text)),
                    ),
                ),
            )
            .child(
                v_flex().gap_2().child(section_title("Network")).child(
                    setting_card()
                        .child(switch_row(
                            "overlay-server-lan",
                            "Allow LAN access",
                            Some(lan_desc.as_str()),
                            srv.lan,
                            cx.listener(|this, checked: &bool, _, cx| {
                                let mut next = this.settings.overlay_server.clone();
                                next.lan = *checked;
                                this.with_app(cx, move |app, cx| app.set_overlay_server(next, cx));
                            }),
                        ))
                        .child(card_divider())
                        .child(setting_row(
                            "Port",
                            Some("1024–65535 (default 38280)."),
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(Input::new(&self.settings_inputs.overlay_port).w(px(96.)))
                                .child(
                                    Button::new("overlay-apply-port")
                                        .label("Apply")
                                        .small()
                                        .outline()
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.apply_overlay_port(window, cx);
                                        })),
                                )
                                .into_any_element(),
                        )),
                ),
            )
            .into_any_element()
    }
}
