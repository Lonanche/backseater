use super::*;
use gpui_component::combobox::Combobox;
use gpui_component::input::Input;

impl SettingsView {
    /// Renders the Appearance section: a Font card (family + size) and a Chat
    /// card (7TV name colors, live status bar, pinned-message banners), each a
    /// label-left / control-right row.
    pub(super) fn appearance_section(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        use gpui_component::switch::Switch;
        let size = self.settings.font_size;
        let stepper = h_flex()
            .items_center()
            .gap_2()
            .child(
                Button::new("font-smaller")
                    .label("–")
                    .small()
                    .outline()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.with_app(cx, |app, cx| app.adjust_font_size(-1.0, cx));
                    })),
            )
            .child(
                div()
                    .w(px(44.))
                    .text_center()
                    .text_size(px(13.))
                    .child(SharedString::from(format!("{size:.0} px"))),
            )
            .child(
                Button::new("font-larger")
                    .label("+")
                    .small()
                    .outline()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.with_app(cx, |app, cx| app.adjust_font_size(1.0, cx));
                    })),
            )
            .child(
                Button::new("font-reset")
                    .label("Reset")
                    .small()
                    .ghost()
                    .disabled(size == settings::DEFAULT_FONT_SIZE)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.with_app(cx, |app, cx| {
                            let delta = settings::DEFAULT_FONT_SIZE - app.settings.font_size;
                            app.adjust_font_size(delta, cx);
                        });
                    })),
            );
        v_flex()
            .gap_2()
            .child(section_title("Font"))
            .child(
                setting_card()
                    .child(setting_row(
                        "Font",
                        None,
                        Combobox::new(&self.settings_font)
                            .w(px(220.))
                            .menu_max_h(px(320.))
                            .placeholder(DEFAULT_FONT_LABEL)
                            .into_any_element(),
                    ))
                    .child(card_divider())
                    .child(setting_row(
                        "Chat font size",
                        None,
                        stepper.into_any_element(),
                    )),
            )
            .child(div().h_1())
            .child(section_title("Chat"))
            .child(
                setting_card()
                    .child(setting_row(
                        "7TV name colors",
                        Some("Render 7TV paints (gradient/solid name colors) and 7TV badges."),
                        Switch::new("show-7tv-paints")
                            .small()
                            .checked(self.settings.show_7tv_paints)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.with_app(cx, |app, cx| app.set_show_7tv_paints(*checked, cx));
                            }))
                            .into_any_element(),
                    ))
                    .child(card_divider())
                    .child(setting_row(
                        "7TV emote update notices",
                        Some(
                            "Show chat notices when channel 7TV emotes are added, removed, \
                             renamed, or switched.",
                        ),
                        Switch::new("show-7tv-emote-notices")
                            .small()
                            .checked(self.settings.show_7tv_emote_notices)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.with_app(cx, |app, cx| {
                                    app.set_show_7tv_emote_notices(*checked, cx);
                                });
                            }))
                            .into_any_element(),
                    ))
                    .child(card_divider())
                    .child(setting_row(
                        "Live status bar",
                        Some("Channel + viewer count above chat while a stream is live."),
                        Switch::new("show-status-bar")
                            .small()
                            .checked(self.settings.show_status_bar)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.with_app(cx, |app, cx| app.set_show_status_bar(*checked, cx));
                            }))
                            .into_any_element(),
                    ))
                    .child(card_divider())
                    .child(setting_row(
                        "Chat modes bar",
                        Some(
                            "Where active restrictions (slow, followers-only, sub-only, \
                             ...) show: off, at the top of the chat panel, or above the input.",
                        ),
                        self.chat_modes_placement_seg(),
                    ))
                    .child(card_divider())
                    .child(setting_row(
                        "Link previews",
                        Some(
                            "Show a YouTube video's or a Twitch/Kick clip's title, channel, \
                             views, and thumbnail: off, as a hover tooltip, or as a card \
                             inline in chat.",
                        ),
                        self.link_preview_mode_seg(),
                    ))
                    .child(card_divider())
                    .child(setting_row(
                        "Pause chat on hover",
                        Some(
                            "Hold the chat still while the pointer is over it; it \
                             catches up to the newest message when you move away.",
                        ),
                        Switch::new("pause-chat-on-hover")
                            .small()
                            .checked(self.settings.pause_chat_on_hover)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.with_app(cx, |app, cx| {
                                    app.set_pause_chat_on_hover(*checked, cx)
                                });
                            }))
                            .into_any_element(),
                    ))
                    .child(card_divider())
                    .child(setting_row(
                        "Compact chat",
                        Some(
                            "Tighten the vertical space between messages so more \
                             lines fit on screen.",
                        ),
                        Switch::new("compact-chat")
                            .small()
                            .checked(self.settings.compact_chat)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.with_app(cx, |app, cx| app.set_compact_chat(*checked, cx));
                            }))
                            .into_any_element(),
                    ))
                    .child(card_divider())
                    .child(setting_row(
                        "Flash tab when a channel goes live",
                        Some(
                            "Briefly pulse a tab's chip when one of its Twitch, \
                             Kick, YouTube, or TikTok channels starts streaming.",
                        ),
                        Switch::new("flash-tab-on-live")
                            .small()
                            .checked(self.settings.flash_tab_on_live)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.with_app(cx, |app, cx| {
                                    app.set_flash_tab_on_live(*checked, cx)
                                });
                            }))
                            .into_any_element(),
                    ))
                    .child(card_divider())
                    .child(setting_row(
                        "Auto-expand live activity cards",
                        Some(
                            "Automatically expand Hype Train, Poll, or Prediction cards when \
                             they go live instead of keeping them collapsed in the pill strip.",
                        ),
                        Switch::new("auto-expand-activity-cards")
                            .small()
                            .checked(self.settings.auto_expand_activity_cards)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.with_app(cx, |app, cx| {
                                    app.set_auto_expand_activity_cards(*checked, cx)
                                });
                            }))
                            .into_any_element(),
                    )),
            )
            .child(div().h_1())
            .child(section_title("Timestamps"))
            .child(
                setting_card()
                    .child(setting_row(
                        "Chat",
                        Some("Show the time before each message in the chat log."),
                        Switch::new("show-timestamps-chat")
                            .small()
                            .checked(self.settings.show_timestamps_chat)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.with_app(cx, |app, cx| {
                                    app.set_show_timestamps(TimestampSurface::Chat, *checked, cx)
                                });
                            }))
                            .into_any_element(),
                    ))
                    .child(card_divider())
                    .child(setting_row(
                        "Events panel",
                        Some("Show the time on each row of the events panel."),
                        Switch::new("show-timestamps-events")
                            .small()
                            .checked(self.settings.show_timestamps_events)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.with_app(cx, |app, cx| {
                                    app.set_show_timestamps(TimestampSurface::Events, *checked, cx)
                                });
                            }))
                            .into_any_element(),
                    ))
                    .child(card_divider())
                    .child(setting_row(
                        "Mentions panel",
                        Some("Show the time on each row of the mentions panel."),
                        Switch::new("show-timestamps-mentions")
                            .small()
                            .checked(self.settings.show_timestamps_mentions)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.with_app(cx, |app, cx| {
                                    app.set_show_timestamps(
                                        TimestampSurface::Mentions,
                                        *checked,
                                        cx,
                                    )
                                });
                            }))
                            .into_any_element(),
                    )),
            )
            .child(div().h_1())
            .child(section_title("Pinned messages"))
            .child(
                setting_card()
                    .child(self.pinned_platform_row(
                        bks_core::Platform::Twitch,
                        self.settings.show_pinned_twitch,
                        cx,
                    ))
                    .child(card_divider())
                    .child(self.pinned_platform_row(
                        bks_core::Platform::Kick,
                        self.settings.show_pinned_kick,
                        cx,
                    )),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(SharedString::from(
                        "The banner above chat while a moderator has a message pinned; \
                         its ✕ hides just the current pin.",
                    )),
            )
            .into_any_element()
    }
    /// One platform's row of the pinned-messages card: logo + platform name +
    /// a show/hide switch (the process-wide show-pinned flag for it).
    pub(super) fn pinned_platform_row(
        &self,
        platform: bks_core::Platform,
        checked: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        use gpui_component::switch::Switch;
        h_flex()
            .w_full()
            .items_center()
            .gap_3()
            .px_3()
            .py_2()
            .child(
                div()
                    .flex_none()
                    .w(px(22.))
                    .flex()
                    .justify_center()
                    .child(platform_icon(platform, 18.)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .child(SharedString::from(platform.label())),
            )
            .child(
                Switch::new(SharedString::from(format!(
                    "show-pinned-{}",
                    platform.label()
                )))
                .small()
                .checked(checked)
                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                    this.with_app(cx, |app, cx| app.set_show_pinned(platform, *checked, cx));
                })),
            )
            .into_any_element()
    }
    pub(super) fn streamer_section(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        use settings::StreamerModeChoice;
        let current = self.settings.streamer_mode;
        let streamer_seg = setting_dropdown(
            &self.settings_streamer,
            settings::StreamerModeChoice::LABELS,
        );

        let is_active = streamer_mode::is_active();
        let active = match (is_active, current) {
            (true, StreamerModeChoice::Auto) => "Active (auto)",
            (true, _) => "Active (manual — closing OBS won't turn it off)",
            (false, _) => "Inactive",
        };
        let status = format!(
            "{active} · Streaming software {}",
            if self.obs_running {
                "detected"
            } else {
                "not detected"
            }
        );

        v_flex()
            .gap_2()
            .child(section_title("Streamer Mode"))
            .child(
                setting_card()
                    .child(setting_row(
                        "Streamer mode",
                        Some(
                            "Hides things you might not want on stream — usercard avatars \
                             are blanked until clicked. Auto follows streaming software \
                             (OBS, Streamlabs, XSplit, Twitch Studio, vMix, PRISM).",
                        ),
                        streamer_seg,
                    ))
                    .child(card_divider())
                    .child(setting_row(
                        "Mute alert sounds while active",
                        Some("Mention and event pings stay silent so they don't leak into the stream."),
                        {
                            use gpui_component::switch::Switch;
                            Switch::new("streamer-mute-sounds")
                                .small()
                                .checked(self.settings.streamer_mute_sounds)
                                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                    this.with_app(cx, |app, cx| app.set_streamer_mute_sounds(*checked, cx));
                                }))
                                .into_any_element()
                        },
                    ))
                    .child(card_divider())
                    .child(setting_row(
                        "Hide link preview thumbnails while active",
                        Some(
                            "Link previews still show the title and channel, but the \
                             thumbnail image is hidden so it can't reveal what a posted \
                             link points at on stream.",
                        ),
                        {
                            use gpui_component::switch::Switch;
                            Switch::new("streamer-hide-thumbnails")
                                .small()
                                .checked(self.settings.streamer_hide_thumbnails)
                                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                    this.with_app(cx, |app, cx| app.set_streamer_hide_thumbnails(*checked, cx));
                                }))
                                .into_any_element()
                        },
                    ))
                    .child(card_divider())
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py_2()
                            .child(
                                div()
                                    .flex_none()
                                    .size(px(7.))
                                    .rounded_full()
                                    .bg(gpui::rgb(if is_active {
                                        render::live_text()
                                    } else {
                                        render::offline_text()
                                    })),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(SharedString::from(status)),
                            ),
                    ),
            )
            .into_any_element()
    }
    /// The About settings category: the running version, the update channel,
    /// project links, and the install location. The version lives here (not
    /// chat/window chrome).
    pub(super) fn about_section(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        use gpui_component::Icon;
        use gpui_component::switch::Switch;
        let link = |id: &'static str, label: &'static str, url: String, cx: &Context<Self>| {
            h_flex()
                .id(id)
                .w_full()
                .items_center()
                .gap_4()
                .px_3()
                .py_2()
                .cursor_pointer()
                .hover(|s| s.bg(render::chrome_hover()))
                .child(
                    div()
                        .flex_1()
                        .text_size(px(13.))
                        .child(SharedString::from(label)),
                )
                .child(
                    Icon::new(IconName::ExternalLink)
                        .size(px(14.))
                        .text_color(cx.theme().muted_foreground),
                )
                .on_click(move |_, _, cx| cx.open_url(&url))
        };
        v_flex()
            .gap_2()
            .child(section_title("Updates"))
            .child(
                setting_card()
                    .child(setting_row(
                        "Version",
                        None,
                        div()
                            .text_size(px(13.))
                            .text_color(cx.theme().muted_foreground)
                            .child(SharedString::from(updater::version_label()))
                            .into_any_element(),
                    ))
                    .child(card_divider())
                    .child(setting_row(
                        "Get beta updates",
                        Some(
                            "Also install pre-release (beta) builds. A beta moves to the \
                             next stable release automatically.",
                        ),
                        Switch::new("beta-updates")
                            .small()
                            .checked(self.settings.beta_updates)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.with_app(cx, |app, cx| app.set_beta_updates(*checked, cx));
                            }))
                            .into_any_element(),
                    )),
            )
            .child(div().h_1())
            .child(section_title("Links"))
            .child(
                setting_card()
                    .child(link(
                        "about-github",
                        "Backseater on GitHub",
                        updater::repo_url().to_string(),
                        cx,
                    ))
                    .child(card_divider())
                    .child(link(
                        "about-releases",
                        "Release notes",
                        format!("{}/releases", updater::repo_url()),
                        cx,
                    ))
                    .child(card_divider())
                    .child(setting_row(
                        "Install folder",
                        None,
                        Button::new("about-open-install")
                            .label("Open")
                            .small()
                            .outline()
                            .on_click(|_, _, cx| {
                                if let Ok(exe) = std::env::current_exe() {
                                    cx.reveal_path(&exe);
                                }
                            })
                            .into_any_element(),
                    )),
            )
            .into_any_element()
    }
    /// The "Mentions tab" toggle in Highlights: shows/hides the pinned global
    /// Mentions pseudo-tab at the front of the tab strip.
    pub(super) fn mentions_tab_section(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        use gpui_component::switch::Switch;
        setting_card()
            .child(setting_row(
                "Mentions tab",
                Some(
                    "A pinned tab collecting every tab's mentions in one feed; \
                     click a mention to jump to its tab.",
                ),
                Switch::new("show-mentions-tab")
                    .small()
                    .checked(self.settings.mentions_tab)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.with_app(cx, |app, cx| {
                            app.settings.mentions_tab = *checked;
                            if !*checked {
                                app.mentions_tab_selected = false;
                            }
                            app.save_settings(cx);
                            cx.notify();
                        });
                    }))
                    .into_any_element(),
            ))
            .child(card_divider())
            .child(setting_row(
                "Tab name",
                Some("What the Mentions tab is called; leave empty for the default."),
                div()
                    .w(px(180.))
                    .child(Input::new(&self.settings_inputs.mentions_tab_name))
                    .into_any_element(),
            ))
            .into_any_element()
    }
    /// Renders the Mentions section: the custom terms (removable chips) and an
    /// input + Add button. Your logged-in account names always highlight too and
    /// aren't listed here.
    /// The suppressed-message opacity control: a ±5% stepper shown under the
    /// Suppress list, mirroring the chat-font-size stepper. Only useful once at
    /// least one suppress term exists, but always shown so the value is
    /// discoverable.
    pub(super) fn suppressed_opacity_section(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let pct = (self.settings.suppressed_opacity * 100.0).round() as i32;
        let stepper = h_flex()
            .items_center()
            .gap_2()
            .child(
                Button::new("suppress-opacity-down")
                    .label("–")
                    .small()
                    .outline()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.with_app(cx, |app, cx| app.adjust_suppressed_opacity(-0.05, cx));
                    })),
            )
            .child(
                div()
                    .w(px(44.))
                    .text_center()
                    .text_size(px(13.))
                    .child(SharedString::from(format!("{pct}%"))),
            )
            .child(
                Button::new("suppress-opacity-up")
                    .label("+")
                    .small()
                    .outline()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.with_app(cx, |app, cx| app.adjust_suppressed_opacity(0.05, cx));
                    })),
            );
        v_flex()
            .gap_2()
            .child(setting_card().child(setting_row(
                "Suppressed opacity",
                Some("How faint suppressed messages appear. Lower = easier to skip."),
                stepper.into_any_element(),
            )))
            .into_any_element()
    }
    /// The Off / Top / Bottom dropdown picking where the chat-mode bar sits.
    pub(super) fn chat_modes_placement_seg(&self) -> gpui::AnyElement {
        setting_dropdown(
            &self.settings_chat_modes,
            settings::ChatModesPlacement::LABELS,
        )
    }
    pub(super) fn link_preview_mode_seg(&self) -> gpui::AnyElement {
        setting_dropdown(
            &self.settings_link_preview,
            settings::LinkPreviewMode::LABELS,
        )
    }
}
