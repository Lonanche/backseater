use super::*;

use crate::settings::{SoundKind, ToastSettings};

impl SettingsView {
    fn update_toast_settings(
        &mut self,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&mut ToastSettings),
    ) {
        let mut next = self.settings.desktop_toasts.clone();
        edit(&mut next);
        self.with_app(cx, move |app, cx| app.set_toast_settings(next, cx));
    }

    fn choose_sound_file(&mut self, kind: SoundKind, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose an alert sound (.wav, .mp3, .ogg)".into()),
        });
        cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(path) = paths.into_iter().next()
            {
                let path_str = path.to_string_lossy().to_string();
                let _ = weak.update(cx, |this, cx| {
                    this.with_app(cx, move |app, cx| {
                        let vol = app.settings.custom_sounds.get(kind).volume;
                        app.set_custom_sound(kind, Some(path_str), vol, cx);
                    });
                });
            }
        })
        .detach();
    }

    fn sound_row(
        &self,
        id_stem: &'static str,
        title: &'static str,
        kind: SoundKind,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        const VOLUMES: [(&str, f32); 4] =
            [("25%", 0.25), ("50%", 0.50), ("75%", 0.75), ("100%", 1.0)];
        let cfg = self.settings.custom_sounds.get(kind).clone();
        let file_label = cfg
            .path
            .as_deref()
            .and_then(|p| std::path::Path::new(p).file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "Default (ping.wav)".to_string());
        let current_vol = cfg.volume;
        let custom_path = cfg.path.clone();
        let preview_path = cfg.path.clone();
        let muted_fg = cx.theme().muted_foreground;

        let vol_buttons: Vec<_> = VOLUMES
            .into_iter()
            .map(|(label, level)| {
                let selected = (current_vol - level).abs() < 0.06;
                let path_for_vol = custom_path.clone();
                Button::new(SharedString::from(format!("sound-vol-{id_stem}-{label}")))
                    .label(label)
                    .xsmall()
                    .when(selected, |b| b.primary())
                    .when(!selected, |b| b.outline())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let p = path_for_vol.clone();
                        this.with_app(cx, move |app, cx| {
                            app.set_custom_sound(kind, p, level, cx);
                        });
                    }))
            })
            .collect();

        let has_custom = cfg.path.is_some();
        h_flex()
            .w_full()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .px_3()
            .py_2()
            .child(
                v_flex()
                    .gap_0p5()
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .child(title),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted_fg)
                            .child(SharedString::from(file_label)),
                    ),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .children(vol_buttons)
                    .child(
                        Button::new(SharedString::from(format!("sound-test-{id_stem}")))
                            .label("Test")
                            .xsmall()
                            .outline()
                            .on_click(cx.listener(move |_this, _, _, _| {
                                crate::sound::preview(preview_path.as_deref(), current_vol);
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("sound-choose-{id_stem}")))
                            .label("Choose…")
                            .xsmall()
                            .outline()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.choose_sound_file(kind, cx);
                            })),
                    )
                    .when(has_custom, |row| {
                        row.child(
                            Button::new(SharedString::from(format!("sound-reset-{id_stem}")))
                                .label("Reset")
                                .xsmall()
                                .outline()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.with_app(cx, move |app, cx| {
                                        app.set_custom_sound(kind, None, current_vol, cx);
                                    });
                                })),
                        )
                    }),
            )
            .into_any_element()
    }

    /// Highlights setting for toggling the global session-only Whispers tab.
    pub(super) fn whispers_tab_section(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        setting_card()
            .child(switch_row(
                "show-whispers-tab",
                "Whispers tab",
                Some(
                    "Show a global session-only Whispers tab when logged in with \
                     Whispers permission (Twitch exposes no whisper history API).",
                ),
                self.settings.whispers_tab,
                cx.listener(|this, checked: &bool, _, cx| {
                    this.with_app(cx, |app, cx| app.set_whispers_tab(*checked, cx));
                }),
            ))
            .into_any_element()
    }

    /// Windows desktop toast notification preferences (only while unfocused and
    /// never while Streamer Mode is active).
    pub(super) fn desktop_toasts_section(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let toasts = self.settings.desktop_toasts.clone();
        v_flex()
            .gap_2()
            .child(section_title("Desktop Notifications"))
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(
                        "Show Windows notifications only when Backseater is unfocused \
                         or minimized. Automatically suppressed during Streamer Mode.",
                    ),
            )
            .child(
                setting_card()
                    .child(switch_row(
                        "toast-master",
                        "Enable desktop notifications",
                        None,
                        toasts.enabled,
                        cx.listener(|this, checked: &bool, _, cx| {
                            let v = *checked;
                            this.update_toast_settings(cx, |t| t.enabled = v);
                        }),
                    ))
                    .when(toasts.enabled, |card| {
                        card.child(card_divider())
                            .child(switch_row(
                                "toast-mentions",
                                "Mentions",
                                None,
                                toasts.mentions,
                                cx.listener(|this, checked: &bool, _, cx| {
                                    let v = *checked;
                                    this.update_toast_settings(cx, |t| t.mentions = v);
                                }),
                            ))
                            .child(card_divider())
                            .child(switch_row(
                                "toast-golive",
                                "Channel went live",
                                None,
                                toasts.go_live,
                                cx.listener(|this, checked: &bool, _, cx| {
                                    let v = *checked;
                                    this.update_toast_settings(cx, |t| t.go_live = v);
                                }),
                            ))
                            .child(card_divider())
                            .child(switch_row(
                                "toast-whispers",
                                "Whispers",
                                None,
                                toasts.whispers,
                                cx.listener(|this, checked: &bool, _, cx| {
                                    let v = *checked;
                                    this.update_toast_settings(cx, |t| t.whispers = v);
                                }),
                            ))
                            .child(card_divider())
                            .child(switch_row(
                                "toast-automod",
                                "AutoMod holds",
                                None,
                                toasts.automod,
                                cx.listener(|this, checked: &bool, _, cx| {
                                    let v = *checked;
                                    this.update_toast_settings(cx, |t| t.automod = v);
                                }),
                            ))
                    }),
            )
            .into_any_element()
    }

    /// Custom alert sound file pickers (`.wav` / `.mp3` / `.ogg`), test
    /// buttons, volume presets, and whisper/AutoMod sound toggles.
    pub(super) fn custom_sounds_section(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        v_flex()
            .gap_2()
            .child(section_title("Alert Sounds"))
            .child(
                setting_card()
                    .child(switch_row(
                        "whisper-sound",
                        "Play a sound on whisper",
                        None,
                        self.settings.whisper_sound,
                        cx.listener(|this, checked: &bool, _, cx| {
                            this.with_app(cx, |app, cx| app.set_whisper_sound(*checked, cx));
                        }),
                    ))
                    .child(card_divider())
                    .child(switch_row(
                        "automod-sound",
                        "Play a sound on AutoMod hold",
                        None,
                        self.settings.automod_sound,
                        cx.listener(|this, checked: &bool, _, cx| {
                            this.with_app(cx, |app, cx| app.set_automod_sound(*checked, cx));
                        }),
                    ))
                    .child(card_divider())
                    .child(self.sound_row("mention", "Mentions", SoundKind::Mention, cx))
                    .child(card_divider())
                    .child(self.sound_row("event", "Channel events", SoundKind::Event, cx))
                    .child(card_divider())
                    .child(self.sound_row("whisper", "Whispers", SoundKind::Whisper, cx))
                    .child(card_divider())
                    .child(self.sound_row("automod", "AutoMod holds", SoundKind::AutoMod, cx)),
            )
            .into_any_element()
    }
}
