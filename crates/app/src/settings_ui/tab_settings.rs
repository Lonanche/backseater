use super::*;
use gpui_component::input::Input;

impl SettingsView {
    /// Applies the Channels page to tab `ix` and shows the "Saved" note. The
    /// window stays open so the tab's other categories can be adjusted too.
    pub(super) fn save_tab_channels(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.apply_settings(ix, cx);
        self.channels_saved = true;
        cx.notify();
    }

    /// Pre-fills the tab-settings inputs from tab `ix`'s current config.
    /// `window` must be the settings window the inputs are bound to.
    pub(super) fn prefill_tab_settings(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        let cfg = tab.config.clone();
        self.settings_inputs
            .name
            .update(cx, |s, cx| s.set_value(&cfg.name, window, cx));
        self.settings_inputs
            .twitch
            .update(cx, |s, cx| s.set_value(&cfg.twitch_channel, window, cx));
        self.settings_inputs
            .kick
            .update(cx, |s, cx| s.set_value(&cfg.kick_channel, window, cx));
        self.settings_inputs
            .youtube
            .update(cx, |s, cx| s.set_value(&cfg.youtube_channel, window, cx));
        self.settings_inputs
            .tiktok
            .update(cx, |s, cx| s.set_value(&cfg.tiktok_channel, window, cx));
    }
    /// The body of a tab-settings panel: the same sidebar-rail shell as the app
    /// settings, with Channels (name + channel fields + Save), Panels (the
    /// events/mentions panel card), and Highlights (this tab's terms).
    pub(super) fn tab_settings_body(
        &mut self,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let selected = self.tab_settings_category;
        let rail: Vec<gpui::AnyElement> = TabSettingsCategory::ALL
            .into_iter()
            .map(|cat| {
                rail_item(
                    SharedString::from(format!("settings-cat-{}", cat.label())),
                    cat.icon(),
                    cat.label(),
                    cat == selected,
                    cx,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        if this.tab_settings_category != cat {
                            this.tab_settings_category = cat;
                            this.reset_page_state();
                        }
                        cx.notify();
                    }),
                )
                .into_any_element()
            })
            .collect();

        let body = match selected {
            TabSettingsCategory::Channels => {
                v_flex().gap_5().child(self.tab_channels_section(ix, cx))
            }
            TabSettingsCategory::Panels => v_flex()
                .gap_5()
                .child(self.chat_panels_section(ix, cx))
                .child(self.events_panel_section(ix, cx)),
            TabSettingsCategory::Donations => {
                v_flex().gap_5().child(self.tab_donations_section(ix, cx))
            }
            TabSettingsCategory::Highlights => v_flex()
                .gap_5()
                .child(self.term_list_section(TermList::tab(TermKind::Mentions, ix), cx))
                .child(self.term_list_section(TermList::tab(TermKind::Ignore, ix), cx))
                .child(self.term_list_section(TermList::tab(TermKind::Suppress, ix), cx)),
        };

        settings_shell(
            rail,
            selected.label(),
            body.into_any_element(),
            "tab-settings-scroll",
            &self.tab_settings_scroll,
            cx,
        )
    }
    /// The Channels category of a tab's settings: the tab name + one channel
    /// field per platform, applied by Save (unlike the live-toggling switches,
    /// a channel change reconnects the tab, so it waits for an explicit apply).
    pub(super) fn tab_channels_section(
        &self,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        use bks_core::Platform;
        // One card row: the platform's logo, a fixed-width label so the
        // inputs line up, and the input. The tab name has no logo, so its
        // label starts at the card edge and spans the logo column too
        // (22 logo + 12 gap + 64 label) — no empty gutter, same input x.
        let row = |platform: Option<Platform>, label: &str, input: &Entity<InputState>| {
            h_flex()
                .w_full()
                .items_center()
                .gap_3()
                .px_3()
                .py_2()
                .children(platform.map(|p| {
                    div()
                        .flex_none()
                        .w(px(22.))
                        .flex()
                        .justify_center()
                        .child(platform_icon(p, 18.))
                }))
                .child(
                    div()
                        .flex_none()
                        .w(px(if platform.is_some() { 64. } else { 98. }))
                        .text_size(px(13.))
                        .child(SharedString::from(label.to_string())),
                )
                .child(div().flex_1().min_w_0().child(Input::new(input)))
        };
        let inputs = &self.settings_inputs;
        v_flex()
            .gap_2()
            .child(section_title("Tab"))
            .child(setting_card().child(row(None, "Name", &inputs.name)))
            .child(div().h_1())
            .child(section_title("Channels"))
            .child(
                setting_card()
                    .child(row(Some(Platform::Twitch), "Twitch", &inputs.twitch))
                    .child(card_divider())
                    .child(row(Some(Platform::Kick), "Kick", &inputs.kick))
                    .child(card_divider())
                    .child(row(Some(Platform::YouTube), "YouTube", &inputs.youtube))
                    .child(card_divider())
                    .child(row(Some(Platform::TikTok), "TikTok", &inputs.tiktok)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(SharedString::from(
                        "Leave a platform empty to skip it. TikTok chat is read-only.",
                    )),
            )
            .child(
                h_flex()
                    .justify_end()
                    .items_center()
                    .gap_3()
                    .mt_2()
                    .when(self.channels_saved, |r| {
                        r.child(
                            div()
                                .text_xs()
                                .text_color(gpui::rgb(render::live_text()))
                                .child(SharedString::from("✓ Saved")),
                        )
                    })
                    .child(
                        Button::new("save-tab-settings")
                            .label("Save")
                            .primary()
                            .small()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.save_tab_channels(ix, cx);
                            })),
                    ),
            )
            .into_any_element()
    }
    /// Split-chat toggle and per-pane chat filters ("Chat" and, when split,
    /// "Chat 2"). All controls toggle live and persist immediately.
    pub(super) fn chat_panels_section(
        &self,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(tab) = self.tabs.get(ix) else {
            return div().into_any_element();
        };
        let show_split = tab.config.layout.contains(tabs::PanelKind::SplitChat);
        let split_card = setting_card().child(switch_row(
            "show-split-chat",
            "Split chat",
            Some("Show a second chat pane in this tab with its own message filters."),
            show_split,
            cx.listener(move |this, checked: &bool, _, cx| {
                this.with_tab(cx, |app, ix, cx| {
                    app.set_panel_shown(ix, tabs::PanelKind::SplitChat, *checked, cx)
                });
            }),
        ));

        let mut col =
            v_flex()
                .gap_4()
                .child(
                    v_flex()
                        .gap_2()
                        .child(section_title("Split chat"))
                        .child(split_card),
                )
                .child(v_flex().gap_2().child(section_title("Chat filter")).child(
                    self.chat_filter_card(tabs::ChatPane::Primary, tab.config.chat_filter, cx),
                ));

        if show_split {
            col = col.child(
                v_flex()
                    .gap_2()
                    .child(section_title("Chat 2 filter"))
                    .child(self.chat_filter_card(
                        tabs::ChatPane::Split,
                        tab.config.split_chat_filter,
                        cx,
                    )),
            );
        }

        col.into_any_element()
    }

    fn chat_filter_card(
        &self,
        pane: tabs::ChatPane,
        filter: bks_core::ChatFilter,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        use gpui_component::checkbox::Checkbox;

        let pane_ix = pane.index();
        let role_checkbox =
            |suffix: &'static str,
             label: &'static str,
             checked: bool,
             mutate: fn(&mut bks_core::ChatFilter, bool)| {
                Checkbox::new(SharedString::from(format!(
                    "chat-filter-{pane_ix}-{suffix}"
                )))
                .small()
                .label(label)
                .checked(checked)
                .on_click(cx.listener(move |this, val: &bool, _, cx| {
                    this.with_tab(cx, |app, ix, cx| {
                        let Some(tab) = app.tabs.get(ix) else {
                            return;
                        };
                        let mut next = tab.config.chat_filter(pane);
                        mutate(&mut next, *val);
                        app.set_chat_filter(ix, pane, next, cx);
                    });
                }))
                .into_any_element()
            };

        let muted_fg = cx.theme().muted_foreground;
        let mut card =
            setting_card()
                .child(
                    v_flex()
                        .gap_1p5()
                        .px_3()
                        .py_2()
                        .text_size(px(13.))
                        .child(div().text_xs().text_color(muted_fg).child(
                            "Show only matching messages (leave all unchecked to show all).",
                        ))
                        .child(
                            h_flex()
                                .flex_wrap()
                                .gap_x_4()
                                .gap_y_1p5()
                                .child(role_checkbox(
                                    "broadcaster",
                                    "Broadcaster",
                                    filter.only_broadcaster,
                                    |f, v| f.only_broadcaster = v,
                                ))
                                .child(role_checkbox(
                                    "mods",
                                    "Moderators",
                                    filter.only_moderators,
                                    |f, v| f.only_moderators = v,
                                ))
                                .child(role_checkbox("vips", "VIPs", filter.only_vips, |f, v| {
                                    f.only_vips = v
                                }))
                                .child(role_checkbox(
                                    "subs",
                                    "Subscribers",
                                    filter.only_subscribers,
                                    |f, v| f.only_subscribers = v,
                                ))
                                .child(role_checkbox(
                                    "mentions",
                                    "Mentions (this chat)",
                                    filter.only_mentions,
                                    |f, v| f.only_mentions = v,
                                )),
                        ),
                )
                .child(card_divider())
                .child(switch_row(
                    SharedString::from(format!("chat-filter-{pane_ix}-emote-only")),
                    "Hide emote-only messages",
                    Some("Hide messages that contain only emotes."),
                    filter.hide_emote_only,
                    cx.listener(move |this, val: &bool, _, cx| {
                        this.with_tab(cx, |app, ix, cx| {
                            let Some(tab) = app.tabs.get(ix) else {
                                return;
                            };
                            let mut next = tab.config.chat_filter(pane);
                            next.hide_emote_only = *val;
                            app.set_chat_filter(ix, pane, next, cx);
                        });
                    }),
                ))
                .child(card_divider())
                .child(switch_row(
                    SharedString::from(format!("chat-filter-{pane_ix}-bots")),
                    "Hide bot messages",
                    Some("Hide messages from accounts with a bot badge (Twitch, Kick)."),
                    filter.hide_bots,
                    cx.listener(move |this, val: &bool, _, cx| {
                        this.with_tab(cx, |app, ix, cx| {
                            let Some(tab) = app.tabs.get(ix) else {
                                return;
                            };
                            let mut next = tab.config.chat_filter(pane);
                            next.hide_bots = *val;
                            app.set_chat_filter(ix, pane, next, cx);
                        });
                    }),
                ))
                .child(card_divider())
                .child(switch_row(
                    SharedString::from(format!("chat-filter-{pane_ix}-events")),
                    "Hide events & notices",
                    Some("Hide channel events, live notices, and system notices in this pane."),
                    filter.hide_events,
                    cx.listener(move |this, val: &bool, _, cx| {
                        this.with_tab(cx, |app, ix, cx| {
                            let Some(tab) = app.tabs.get(ix) else {
                                return;
                            };
                            let mut next = tab.config.chat_filter(pane);
                            next.hide_events = *val;
                            app.set_chat_filter(ix, pane, next, cx);
                        });
                    }),
                ));

        if filter.is_active() {
            card = card.child(card_divider()).child(
                h_flex().justify_end().px_3().py_1p5().child(
                    Button::new(SharedString::from(format!("chat-filter-{pane_ix}-reset")))
                        .label("Reset filter")
                        .ghost()
                        .xsmall()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.with_tab(cx, |app, ix, cx| {
                                app.set_chat_filter(ix, pane, bks_core::ChatFilter::default(), cx);
                            });
                        })),
                ),
            );
        }

        card.into_any_element()
    }

    /// The Panels category of a tab's settings: an Events-panel card (show
    /// toggle plus, when on, its behavior switches and kind checklist) and a
    /// separate Mentions-panel card. All toggle live (no Save) and persist
    /// immediately. Built fresh each render, so it reflects the tab's current
    /// config.
    pub(super) fn events_panel_section(
        &self,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        use gpui_component::checkbox::Checkbox;

        let Some(tab) = self.tabs.get(ix) else {
            return div().into_any_element();
        };
        let show = tab.config.layout.contains(tabs::PanelKind::Events);
        let filter = tab.config.event_kinds;

        let mut card = setting_card().child(switch_row(
            "show-events-panel",
            "Show events panel",
            Some("Subs, raids, and other channel events in a side panel."),
            show,
            cx.listener(move |this, checked: &bool, _, cx| {
                this.with_tab(cx, |app, ix, cx| {
                    app.set_panel_shown(ix, tabs::PanelKind::Events, *checked, cx)
                });
            }),
        ));

        if show {
            let events_only = tab.config.events_only;
            card = card.child(card_divider()).child(switch_row(
                "events-only",
                "Events only",
                Some("Hide events from the chat log; they show only in the panel."),
                events_only,
                cx.listener(move |this, checked: &bool, _, cx| {
                    this.with_tab(cx, |app, ix, cx| app.set_events_only(ix, *checked, cx));
                }),
            ));

            card = card.child(card_divider()).child(switch_row(
                "hide-sub-messages",
                "Hide sub messages",
                Some("Show only the sub info in the panel, without the attached chat message."),
                tab.config.hide_sub_messages,
                cx.listener(move |this, checked: &bool, _, cx| {
                    this.with_tab(cx, |app, ix, cx| {
                        app.set_hide_sub_messages(ix, *checked, cx)
                    });
                }),
            ));

            card = card.child(card_divider()).child(switch_row(
                "collapse-gift-subs",
                "Collapse gift batches",
                Some(
                    "One \"gifted 50 subs\" row, expandable to the recipients, instead of 50 rows.",
                ),
                tab.config.collapse_gift_subs,
                cx.listener(move |this, checked: &bool, _, cx| {
                    this.with_tab(cx, |app, ix, cx| {
                        app.set_collapse_gift_subs(ix, *checked, cx)
                    });
                }),
            ));
        }

        // The kind list renders with or without the panel: the visibility
        // checkbox is panel-only (a plain label replaces it when the panel is
        // off), but the sound bells always apply — events still show in the
        // chat log, and their ping shouldn't require the panel.
        let muted_fg = cx.theme().muted_foreground;
        let kinds = EventKind::ALL.into_iter().map(|kind| {
            h_flex()
                .justify_between()
                .items_center()
                .py_0p5()
                .child(if show {
                    Checkbox::new(SharedString::from(format!("event-kind-{}", kind.label())))
                        .small()
                        .label(kind.label())
                        .checked(filter.enabled(kind))
                        .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                            this.with_tab(cx, |app, ix, cx| {
                                app.set_event_kind(ix, kind, *checked, cx)
                            });
                        }))
                        .into_any_element()
                } else {
                    div().child(kind.label()).into_any_element()
                })
                .child(self.event_bell(ix, kind, cx))
        });
        card = card.child(card_divider()).child(
            v_flex()
                .gap_1()
                .px_3()
                .py_2()
                // The settings label size: without it the checklist inherits
                // the window's (larger) base size and its rows crowd together.
                .text_size(px(13.))
                .child(div().text_xs().text_color(muted_fg).child(if show {
                    "The bell also plays a sound when that event happens."
                } else {
                    "The bell plays a sound when that event happens (events show in the chat log)."
                }))
                .children(kinds.map(IntoElement::into_any_element)),
        );

        let don_tokens = crate::donations::store::get_tokens(tab.config.donation_key.as_deref());
        let don_summary = match (
            don_tokens.streamlabs_token.is_some(),
            don_tokens.streamelements_token.is_some(),
        ) {
            (true, true) => "Streamlabs & StreamElements connected.",
            (true, false) => "Streamlabs connected.",
            (false, true) => "StreamElements connected.",
            (false, false) => {
                "Connect Streamlabs or StreamElements tokens to display donations here."
            }
        };
        card = card.child(card_divider()).child(setting_row(
            "Donation alerts",
            Some(don_summary),
            Button::new("events-panel-donations-btn")
                .label(if don_tokens.is_empty() {
                    "Connect…"
                } else {
                    "Manage…"
                })
                .outline()
                .xsmall()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.tab_settings_category = TabSettingsCategory::Donations;
                    this.reset_page_state();
                    cx.notify();
                }))
                .into_any_element(),
        ));

        let show_mentions = tab.config.layout.contains(tabs::PanelKind::Mentions);
        let mut mentions_card = setting_card().child(switch_row(
            "show-mentions-panel",
            "Show mentions panel",
            Some("Messages that mention you, in a side panel."),
            show_mentions,
            cx.listener(move |this, checked: &bool, _, cx| {
                this.with_tab(cx, |app, ix, cx| {
                    app.set_panel_shown(ix, tabs::PanelKind::Mentions, *checked, cx)
                });
            }),
        ));

        if show_mentions {
            mentions_card = mentions_card.child(card_divider()).child(switch_row(
                "mentions-all-tabs",
                "Mentions from all tabs",
                Some("Click a mention to jump to its tab."),
                tab.config.mentions_all_tabs,
                cx.listener(move |this, checked: &bool, _, cx| {
                    this.with_tab(cx, |app, ix, cx| {
                        app.set_mentions_all_tabs(ix, *checked, cx)
                    });
                }),
            ));
        }

        v_flex()
            .gap_4()
            .child(
                v_flex()
                    .gap_2()
                    .child(section_title("Events panel"))
                    .child(card),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(section_title("Mentions panel"))
                    .child(mentions_card),
            )
            .into_any_element()
    }
}
