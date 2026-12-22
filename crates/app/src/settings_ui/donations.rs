//! Per-channel Donation Alerts settings page (Streamlabs & StreamElements tokens).
//!
//! Tokens are stored encrypted in the OS keyring via [`crate::donations::store`]
//! rather than in `tabs.json`. Inputs are password-masked by default, and the
//! reveal eye toggle is automatically disabled whenever Streamer Mode is active
//! so tokens can never be leaked on stream by an accidental click.

use bks_platform::DonationProvider;
use gpui_component::input::Input;
use gpui_component::switch::Switch;

use super::*;
use crate::donations::ProviderConnectionState;

impl SettingsView {
    /// Pre-fills the masked Streamlabs & StreamElements token inputs for tab `ix`.
    pub(super) fn prefill_tab_donations(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = self
            .tabs
            .get(ix)
            .and_then(|t| t.config.donation_key.as_deref());
        let tokens = crate::donations::store::get_tokens(key);
        let sl = tokens.streamlabs_token.unwrap_or_default();
        let se = tokens.streamelements_token.unwrap_or_default();
        self.settings_inputs.streamlabs_token.update(cx, |s, cx| {
            s.set_masked(true, window, cx);
            s.set_value(sl, window, cx);
        });
        self.settings_inputs
            .streamelements_token
            .update(cx, |s, cx| {
                s.set_masked(true, window, cx);
                s.set_value(se, window, cx);
            });
        self.donation_saved = None;
    }

    /// Saves the edited token for `provider` on tab `ix` and live-connects it.
    pub(super) fn save_donation_token(
        &mut self,
        provider: DonationProvider,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = match provider {
            DonationProvider::Streamlabs => &self.settings_inputs.streamlabs_token,
            DonationProvider::StreamElements => &self.settings_inputs.streamelements_token,
        };
        let raw = input.read(cx).value().trim().to_string();
        let token = (!raw.is_empty()).then_some(raw);
        // Re-mask on save so a revealed token doesn't stay exposed in the window.
        input.update(cx, |s, cx| s.set_masked(true, window, cx));
        self.donation_saved = Some(provider);
        self.with_tab(cx, move |app, ix, cx| {
            app.set_tab_donation_token(ix, provider, token, cx);
        });
        cx.notify();
    }

    /// Clears `provider`'s token for tab `ix` and disconnects its live socket.
    pub(super) fn disconnect_donation_provider(
        &mut self,
        provider: DonationProvider,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = match provider {
            DonationProvider::Streamlabs => &self.settings_inputs.streamlabs_token,
            DonationProvider::StreamElements => &self.settings_inputs.streamelements_token,
        };
        input.update(cx, |s, cx| {
            s.set_masked(true, window, cx);
            s.set_value(String::new(), window, cx);
        });
        if self.donation_saved == Some(provider) {
            self.donation_saved = None;
        }
        self.with_tab(cx, move |app, ix, cx| {
            app.set_tab_donation_token(ix, provider, None, cx);
        });
        cx.notify();
    }

    /// Renders the Donations category inside Tab Settings.
    pub(super) fn tab_donations_section(
        &self,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(tab) = self.tabs.get(ix) else {
            return div().into_any_element();
        };
        let events_shown = tab.config.layout.contains(tabs::PanelKind::Events);
        let streamer_mode = crate::streamer_mode::is_active();
        let saved_tokens = crate::donations::store::get_tokens(tab.config.donation_key.as_deref());
        let status = self
            .app
            .upgrade()
            .map(|app| app.read(cx).tab_donation_status(ix, cx))
            .unwrap_or_default();

        let mut col = v_flex().gap_4();

        // Helpful one-click banner if the Events panel is currently hidden.
        if !events_shown {
            let accent = cx.theme().primary;
            col = col.child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .px_3()
                    .py_2p5()
                    .rounded_lg()
                    .bg(accent.opacity(0.08))
                    .border_1()
                    .border_color(accent.opacity(0.35))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .child(
                                gpui_component::Icon::new(IconName::Info)
                                    .size(px(15.))
                                    .text_color(accent),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .child("Events panel is hidden for this tab"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(
                                                "Enable it to view incoming Streamlabs & StreamElements donations side-by-side with chat.",
                                            ),
                                    ),
                            ),
                    )
                    .child(
                        Button::new("enable-events-from-donations")
                            .label("Show Events panel")
                            .primary()
                            .xsmall()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.with_tab(cx, |app, ix, cx| {
                                    app.set_panel_shown(ix, tabs::PanelKind::Events, true, cx);
                                });
                            })),
                    ),
            );
        }

        // Provider cards: Streamlabs + StreamElements.
        col = col.child(
            v_flex()
                .gap_3()
                .child(section_title("Donation Providers"))
                .child(self.donation_provider_card(
                    DonationProvider::Streamlabs,
                    "Real-time donations via Socket API",
                    "Socket API Token",
                    "Streamlabs Dashboard → Settings → API Settings → API Tokens → Socket API Token",
                    &self.settings_inputs.streamlabs_token,
                    saved_tokens.token(DonationProvider::Streamlabs),
                    status.get(DonationProvider::Streamlabs),
                    tab.config.show_test_donations,
                    streamer_mode,
                    cx,
                ))
                .child(self.donation_provider_card(
                    DonationProvider::StreamElements,
                    "Real-time tips via Astro WebSocket",
                    "JWT Token",
                    "StreamElements Dashboard → Account Settings → Channels → Show Secrets → JWT Token",
                    &self.settings_inputs.streamelements_token,
                    saved_tokens.token(DonationProvider::StreamElements),
                    status.get(DonationProvider::StreamElements),
                    tab.config.show_test_donations,
                    streamer_mode,
                    cx,
                )),
        );

        // Preferences card: show test donations + jump to Panels settings.
        let prefs_card = setting_card()
            .child(setting_row(
                "Show test donations",
                Some("Display test donations fired from Streamlabs / StreamElements dashboards or the preview button."),
                Switch::new("show-test-donations")
                    .small()
                    .checked(tab.config.show_test_donations)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        let on = *checked;
                        this.with_tab(cx, move |app, ix, cx| {
                            app.set_show_test_donations(ix, on, cx);
                        });
                    }))
                    .into_any_element(),
            ))
            .child(card_divider())
            .child(setting_row(
                "Alert sounds & visibility",
                Some("Toggle the Donations filter or sound bell inside this tab's Events panel settings."),
                Button::new("donations-open-panels")
                    .label("Panels settings")
                    .outline()
                    .xsmall()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.tab_settings_category = TabSettingsCategory::Panels;
                        this.reset_page_state();
                        cx.notify();
                    }))
                    .into_any_element(),
            ));

        col = col
            .child(
                v_flex()
                    .gap_2()
                    .child(section_title("Preferences"))
                    .child(prefs_card),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_start()
                    .gap_2()
                    .px_1()
                    .child(
                        gpui_component::Icon::new(IconName::Info)
                            .flex_none()
                            .size(px(13.))
                            .mt(px(1.))
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(
                                "Tokens are stored encrypted in Windows Credential Manager (never in tabs.json) \
                                 and apply only to this channel tab. Keep your tokens private.",
                            ),
                    ),
            );

        col.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn donation_provider_card(
        &self,
        provider: DonationProvider,
        subtitle: &'static str,
        token_label: &'static str,
        guide_path: &'static str,
        input: &Entity<InputState>,
        saved_token: Option<&str>,
        state: &ProviderConnectionState,
        show_test_donations: bool,
        streamer_mode: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let accent = gpui::rgb(provider.accent_color());
        let accent_hsla: gpui::Hsla = accent.into();
        let current_val = input.read(cx).value();
        let trimmed = current_val.trim();
        let has_saved = saved_token.is_some();
        let is_dirty = match saved_token {
            Some(saved) => trimmed != saved,
            None => !trimmed.is_empty(),
        };
        let can_save = !trimmed.is_empty() && (is_dirty || state.is_error());
        let just_saved = self.donation_saved == Some(provider) && !is_dirty;

        let (dot_color, status_fg) = match state {
            ProviderConnectionState::Connected { .. } => (
                gpui::rgb(render::live_text()).into(),
                gpui::rgb(render::live_text()).into(),
            ),
            ProviderConnectionState::Connecting => {
                let warn: gpui::Hsla = gpui::rgb(render::palette().warning_color()).into();
                (warn, warn)
            }
            ProviderConnectionState::Error(_) => (
                gpui::rgb(render::highlight_error().1).into(),
                gpui::rgb(render::highlight_error().1).into(),
            ),
            ProviderConnectionState::Disconnected => {
                (cx.theme().muted_foreground, cx.theme().muted_foreground)
            }
        };

        let status_pill = h_flex()
            .flex_none()
            .items_center()
            .gap_1p5()
            .px_2()
            .py_0p5()
            .rounded_full()
            .bg(cx.theme().secondary)
            .border_1()
            .border_color(cx.theme().border)
            .child(div().size(px(7.)).rounded_full().bg(dot_color))
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(status_fg)
                    .child(SharedString::from(state.short_label())),
            );

        let brand_badge = div()
            .flex_none()
            .size(px(28.))
            .rounded_md()
            .flex()
            .items_center()
            .justify_center()
            .bg(accent_hsla.opacity(0.14))
            .border_1()
            .border_color(accent_hsla.opacity(0.45))
            .text_size(px(11.5))
            .font_weight(FontWeight::BOLD)
            .text_color(accent)
            .child(SharedString::from(provider.short_tag()));

        let is_help_open = self.donation_help_open == Some(provider);
        let help_tip = if is_help_open {
            "Hide setup guide"
        } else {
            "How to get your token"
        };
        let help_button = div()
            .id(SharedString::from(format!(
                "don-help-{}",
                provider.short_tag()
            )))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .size(px(24.))
            .rounded_full()
            .cursor_pointer()
            .border_1()
            .border_color(if is_help_open {
                accent_hsla.opacity(0.55)
            } else {
                cx.theme().border
            })
            .bg(if is_help_open {
                accent_hsla.opacity(0.16)
            } else {
                cx.theme().secondary
            })
            .hover(move |s| {
                s.bg(if is_help_open {
                    accent_hsla.opacity(0.22)
                } else {
                    render::chrome_hover()
                })
            })
            .tooltip(move |window, cx| {
                gpui_component::tooltip::Tooltip::new(help_tip).build(window, cx)
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.donation_help_open = if this.donation_help_open == Some(provider) {
                    None
                } else {
                    Some(provider)
                };
                cx.notify();
            }))
            .child(
                gpui::svg()
                    .path("icons/circle-help.svg")
                    .size(px(14.))
                    .flex_none()
                    .text_color(if is_help_open {
                        accent.into()
                    } else {
                        cx.theme().muted_foreground
                    }),
            );

        let header = h_flex()
            .w_full()
            .items_center()
            .justify_between()
            .gap_3()
            .px_3()
            .py_2p5()
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2p5()
                    .child(brand_badge)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(SharedString::from(provider.label())),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(SharedString::from(subtitle)),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .flex_none()
                    .items_center()
                    .gap_1p5()
                    .child(status_pill)
                    .child(help_button),
            );

        let mut token_input = Input::new(input).small();
        if !streamer_mode {
            token_input = token_input.mask_toggle();
        }

        let tag = provider.short_tag();
        let dash_url = provider.dashboard_url();
        let primary_label = if has_saved {
            if state.is_error() && !is_dirty {
                "Reconnect"
            } else {
                "Update"
            }
        } else {
            "Connect"
        };

        let mut card = setting_card().child(header);

        if is_help_open {
            card = card
                .child(card_divider())
                .child(self.donation_setup_guide(provider, cx));
        }

        if let Some(err) = state.error_detail() {
            let (err_bg, err_fg) = render::highlight_error();
            card = card.child(card_divider()).child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_1p5()
                    .bg(gpui::rgb(err_bg))
                    .child(
                        gpui_component::Icon::new(IconName::CircleAlert)
                            .size(px(13.))
                            .text_color(gpui::rgb(err_fg)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(gpui::rgb(err_fg))
                            .child(SharedString::from(err.to_string())),
                    ),
            );
        }

        card = card.child(card_divider()).child(
            v_flex()
                .w_full()
                .px_3()
                .py_2p5()
                .gap_2()
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(cx.theme().foreground)
                                .child(SharedString::from(token_label)),
                        )
                        .when(streamer_mode, |r| {
                            r.child(
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(cx.theme().secondary)
                                    .text_size(px(10.5))
                                    .text_color(cx.theme().muted_foreground)
                                    .child(
                                        gpui_component::Icon::new(IconName::EyeOff)
                                            .size(px(11.))
                                            .text_color(cx.theme().muted_foreground),
                                    )
                                    .child("Locked in Streamer Mode"),
                            )
                        })
                        .when(!streamer_mode && just_saved, |r| {
                            r.child(
                                div()
                                    .text_xs()
                                    .text_color(gpui::rgb(render::live_text()))
                                    .child("✓ Saved"),
                            )
                        }),
                )
                .child(div().w_full().min_w_0().child(token_input))
                .when(!is_help_open, |col| {
                    col.child(
                        div()
                            .text_size(px(11.))
                            .text_color(cx.theme().muted_foreground)
                            .child(SharedString::from(guide_path)),
                    )
                })
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .pt_0p5()
                        .child(
                            Button::new(SharedString::from(format!("don-dash-{tag}")))
                                .label("Get token")
                                .icon(IconName::ExternalLink)
                                .ghost()
                                .xsmall()
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.open_url(dash_url);
                                })),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    Button::new(SharedString::from(format!("don-test-{tag}")))
                                        .label("Test")
                                        .outline()
                                        .xsmall()
                                        .disabled(!show_test_donations)
                                        .tooltip(if show_test_donations {
                                            "Send a local preview donation to this tab's Events panel"
                                        } else {
                                            "Enable 'Show test donations' below to preview"
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.with_tab(cx, move |app, ix, cx| {
                                                app.send_test_donation(ix, provider, cx);
                                            });
                                        })),
                                )
                                .when(has_saved, |r| {
                                    r.child(
                                        Button::new(SharedString::from(format!("don-clear-{tag}")))
                                            .label("Disconnect")
                                            .danger()
                                            .ghost()
                                            .xsmall()
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.disconnect_donation_provider(
                                                    provider, window, cx,
                                                );
                                            })),
                                    )
                                })
                                .child(
                                    Button::new(SharedString::from(format!("don-save-{tag}")))
                                        .label(primary_label)
                                        .primary()
                                        .xsmall()
                                        .disabled(!can_save)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.save_donation_token(provider, window, cx);
                                        })),
                                ),
                        ),
                ),
        );

        card.into_any_element()
    }

    /// Expandable step-by-step setup guide toggled by the card's `?` button.
    fn donation_setup_guide(
        &self,
        provider: DonationProvider,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let accent = gpui::rgb(provider.accent_color());
        let accent_hsla: gpui::Hsla = accent.into();
        let dash_url = provider.dashboard_url();
        let tag = provider.short_tag();

        let (title, steps, security_note, cta_label): (
            &'static str,
            [(&'static str, &'static str); 4],
            &'static str,
            &'static str,
        ) = match provider {
            DonationProvider::Streamlabs => (
                "How to get your Streamlabs Socket API Token",
                [
                    (
                        "Open your Streamlabs Dashboard",
                        "Sign in at streamlabs.com/dashboard or use the button below.",
                    ),
                    (
                        "Go to Settings → API Settings",
                        "Find Settings in the bottom-left sidebar, then click API Settings.",
                    ),
                    (
                        "Copy your Socket API Token",
                        "Open the API Tokens tab and copy \"Your Socket API Token\" (not the OAuth Client ID/Secret).",
                    ),
                    (
                        "Paste below & click Connect",
                        "Enable the Events panel and trigger a Test Donation in Streamlabs to verify.",
                    ),
                ],
                "Keep this token private — anyone with it can listen to your live Streamlabs alerts.",
                "Open Streamlabs API Settings",
            ),
            DonationProvider::StreamElements => (
                "How to get your StreamElements JWT Token",
                [
                    (
                        "Open your StreamElements Dashboard",
                        "Sign in at streamelements.com/dashboard or use the button below.",
                    ),
                    (
                        "Open Account Settings → Channels",
                        "Click your profile avatar in the top-right corner, then select Channels.",
                    ),
                    (
                        "Reveal & copy your JWT Token",
                        "Toggle \"Show secrets\" on your channel and copy the JWT Token (your Channel ID is detected automatically).",
                    ),
                    (
                        "Paste below & click Connect",
                        "Enable the Events panel and use StreamElements' Test Tip or the Test button below to verify.",
                    ),
                ],
                "Your StreamElements JWT grants full access to your StreamElements account (not PayPal or bank accounts). Never reveal it on stream — Backseater encrypts it in Windows Credential Manager and locks the reveal eye while Streamer Mode is active.",
                "Open StreamElements Channels",
            ),
        };

        let mut steps_col = v_flex().w_full().gap_2();
        for (ix, (heading, detail)) in steps.into_iter().enumerate() {
            let num = (ix + 1).to_string();
            steps_col = steps_col.child(
                h_flex()
                    .w_full()
                    .items_start()
                    .gap_2p5()
                    .child(
                        div()
                            .flex_none()
                            .mt(px(1.))
                            .size(px(18.))
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(accent_hsla.opacity(0.16))
                            .border_1()
                            .border_color(accent_hsla.opacity(0.45))
                            .text_size(px(10.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(accent)
                            .child(SharedString::from(num)),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(cx.theme().foreground)
                                    .child(SharedString::from(heading)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(cx.theme().muted_foreground)
                                    .child(SharedString::from(detail)),
                            ),
                    ),
            );
        }

        v_flex()
            .w_full()
            .px_3()
            .py_2p5()
            .gap_2p5()
            .bg(accent_hsla.opacity(0.05))
            .border_l_2()
            .border_color(accent_hsla.opacity(0.65))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                gpui::svg()
                                    .path("icons/circle-help.svg")
                                    .size(px(14.))
                                    .flex_none()
                                    .text_color(accent),
                            )
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(cx.theme().foreground)
                                    .child(SharedString::from(title)),
                            ),
                    )
                    .child(
                        Button::new(SharedString::from(format!("don-help-close-{tag}")))
                            .icon(IconName::Close)
                            .ghost()
                            .xsmall()
                            .compact()
                            .tooltip("Close guide")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.donation_help_open = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(steps_col)
            .child(
                h_flex()
                    .w_full()
                    .items_start()
                    .gap_2()
                    .px_2p5()
                    .py_1p5()
                    .rounded_md()
                    .bg(cx.theme().secondary)
                    .border_1()
                    .border_color(cx.theme().border)
                    .child(
                        gpui_component::Icon::new(IconName::TriangleAlert)
                            .size(px(13.))
                            .mt(px(1.))
                            .text_color(gpui::rgb(render::palette().warning_color())),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.))
                            .text_color(cx.theme().muted_foreground)
                            .child(SharedString::from(security_note)),
                    ),
            )
            .child(
                h_flex().w_full().justify_end().child(
                    Button::new(SharedString::from(format!("don-guide-open-{tag}")))
                        .label(cta_label)
                        .icon(IconName::ExternalLink)
                        .outline()
                        .xsmall()
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.open_url(dash_url);
                        })),
                ),
            )
            .into_any_element()
    }
}
