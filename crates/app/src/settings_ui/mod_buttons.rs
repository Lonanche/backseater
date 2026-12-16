use super::*;
use gpui_component::input::Input;

impl SettingsView {
    /// The Mod Buttons settings category: the strip's visibility mode and the
    /// custom-button editor (name / icon / command template / platform).
    pub(super) fn mod_buttons_section(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let confirm_reset = self.confirm_reset_mod_buttons;
        let mode_seg = setting_dropdown(&self.settings_mod_mode, settings::ModButtonMode::LABELS);

        // A small glyph action on a button row (▲ ▼ ✎ ✕); disabled ones render
        // muted and inert (the first row's ▲, the last row's ▼).
        fn row_action(
            id: String,
            glyph: &'static str,
            enabled: bool,
            on_click: impl Fn(&mut SettingsView, &mut Window, &mut Context<SettingsView>) + 'static,
            cx: &mut Context<SettingsView>,
        ) -> gpui::AnyElement {
            let base = div()
                .id(SharedString::from(id))
                .px_1()
                .rounded_sm()
                .child(SharedString::from(glyph));
            if !enabled {
                return base.opacity(0.3).into_any_element();
            }
            base.cursor_pointer()
                .text_color(cx.theme().muted_foreground)
                .hover(|s| s.bg(cx.theme().secondary))
                .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
                .into_any_element()
        }

        // Every button (the seeded stock ones included) as one editable row:
        // icon · name · command · platform, with reorder/edit/remove actions.
        // The row an open edit came from stays put, tinted, until Save/Cancel.
        let editing = self.editing_mod_button;
        let count = self.settings.mod_buttons.len();
        let mut button_rows: Vec<gpui::AnyElement> = Vec::new();
        for (ix, b) in self.settings.mod_buttons.iter().enumerate() {
            if ix > 0 {
                button_rows.push(card_divider().into_any_element());
            }
            let icon = match assets::mod_icon_path(&b.icon) {
                Some(path) => gpui::svg()
                    .path(path)
                    .size(px(14.))
                    .flex_none()
                    .text_color(cx.theme().foreground)
                    .into_any_element(),
                None => div()
                    .text_xs()
                    .flex_none()
                    .child(SharedString::from(b.icon.clone()))
                    .into_any_element(),
            };
            let platform = match b.platform {
                Some(p) => p.label(),
                None => "Both",
            };
            button_rows.push(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_1p5()
                    .when(editing == Some(ix), |r| r.bg(cx.theme().secondary))
                    .child(
                        div()
                            .flex_none()
                            .w(px(18.))
                            .flex()
                            .justify_center()
                            .child(icon),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(13.))
                            .child(SharedString::from(b.name.clone())),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(SharedString::from(format!("{} · {platform}", b.command))),
                    )
                    .child(row_action(
                        format!("mod-btn-up-{ix}"),
                        "▲",
                        ix > 0,
                        move |this, _, cx| this.move_mod_button(ix, ix.wrapping_sub(1), cx),
                        cx,
                    ))
                    .child(row_action(
                        format!("mod-btn-down-{ix}"),
                        "▼",
                        ix + 1 < count,
                        move |this, _, cx| this.move_mod_button(ix, ix + 1, cx),
                        cx,
                    ))
                    .child(row_action(
                        format!("mod-btn-edit-{ix}"),
                        "✎",
                        true,
                        move |this, window, cx| this.edit_mod_button(ix, window, cx),
                        cx,
                    ))
                    .child(row_action(
                        format!("mod-btn-rm-{ix}"),
                        "✕",
                        true,
                        move |this, _, cx| this.remove_mod_button(ix, cx),
                        cx,
                    ))
                    .into_any_element(),
            );
        }

        // The curated icon set as clickable presets that fill the icon field.
        let icon_value = self.settings_inputs.mod_icon.read(cx).value().to_string();
        let icon_presets: Vec<gpui::AnyElement> = assets::MOD_ICONS
            .iter()
            .map(|(name, path)| {
                let name: &'static str = name;
                let selected = icon_value == *name;
                div()
                    .id(SharedString::from(format!("mod-icon-{name}")))
                    .p_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .when(selected, |s| s.bg(cx.theme().secondary))
                    .hover(|s| s.bg(cx.theme().secondary))
                    .child(
                        gpui::svg()
                            .path(*path)
                            .size(px(16.))
                            .flex_none()
                            .text_color(cx.theme().foreground),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.settings_inputs
                            .mod_icon
                            .update(cx, |s, cx| s.set_value(name, window, cx));
                        cx.notify();
                    }))
                    .into_any_element()
            })
            .collect();

        // The button's platform scope (Both / Twitch / Kick) — a single choice,
        // so the pill segmented control.
        const PLATFORM_CHOICES: [Option<bks_core::Platform>; 3] = [
            None,
            Some(bks_core::Platform::Twitch),
            Some(bks_core::Platform::Kick),
        ];
        let platform_seg = segmented(
            "mod-platform-seg",
            ["Both", "Twitch", "Kick"],
            PLATFORM_CHOICES
                .iter()
                .position(|c| *c == self.mod_button_platform)
                .unwrap_or(0),
            cx.listener(move |this, ix: &usize, _, cx| {
                this.mod_button_platform = PLATFORM_CHOICES[*ix];
                cx.notify();
            }),
            cx,
        );

        v_flex()
            .gap_2()
            .child(section_title("Mod Buttons"))
            .child(setting_card().child(setting_row(
                "Show mod buttons",
                Some(
                    "Moderation buttons at the left of each message in channels \
                         you moderate. \"On hover\" shows them only while the mouse \
                         is over a message.",
                ),
                mode_seg,
            )))
            .child(div().h_1())
            .child(section_title("Buttons"))
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(SharedString::from(
                        "Shown in this order. A button runs a slash command or chat text \
                         on the message's platform and targets its author or message \
                         automatically. Use {user} or {msg-id} to place them yourself, \
                         e.g. \"!so {user}\".",
                    )),
            )
            .child(if button_rows.is_empty() {
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(SharedString::from(
                        "No buttons - add one below, or Reset to defaults.",
                    ))
                    .into_any_element()
            } else {
                setting_card().children(button_rows).into_any_element()
            })
            .child(
                h_flex().w_full().justify_end().child(
                    Button::new("reset-mod-buttons")
                        .label(if confirm_reset {
                            "Click again to reset"
                        } else {
                            "Reset to defaults"
                        })
                        .small()
                        .map(|b| {
                            if confirm_reset {
                                b.danger()
                            } else {
                                b.outline()
                            }
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.confirm_reset_mod_buttons {
                                this.reset_mod_buttons(cx);
                            } else {
                                this.confirm_reset_mod_buttons = true;
                                cx.notify();
                            }
                        })),
                ),
            )
            .child(div().h_1())
            .child(section_title(if editing.is_some() {
                "Edit button"
            } else {
                "Add a button"
            }))
            .child(
                setting_card()
                    .child(editor_row(
                        "Name",
                        Input::new(&self.settings_inputs.mod_name).into_any_element(),
                    ))
                    .child(card_divider())
                    .child(editor_row(
                        "Command",
                        Input::new(&self.settings_inputs.mod_command).into_any_element(),
                    ))
                    .child(card_divider())
                    .child(editor_row(
                        "Icon",
                        v_flex()
                            .gap_1p5()
                            .child(Input::new(&self.settings_inputs.mod_icon))
                            .child(h_flex().flex_wrap().gap_1().children(icon_presets))
                            .into_any_element(),
                    ))
                    .child(card_divider())
                    .child(editor_row("Platform", platform_seg)),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .justify_end()
                    .when(editing.is_some(), |row| {
                        row.child(
                            Button::new("cancel-mod-edit")
                                .label("Cancel")
                                .small()
                                .outline()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.cancel_mod_button_edit(window, cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("add-mod-button")
                            .label(if editing.is_some() { "Save" } else { "Add" })
                            .primary()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.add_mod_button(window, cx);
                            })),
                    ),
            )
            .into_any_element()
    }
    /// Adds a custom mod button from the editor fields. Only the command is
    /// required; an empty name falls back to the command, an empty icon to the
    /// gavel.
    pub(super) fn add_mod_button(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self
            .settings_inputs
            .mod_name
            .read(cx)
            .value()
            .trim()
            .to_string();
        let icon = self
            .settings_inputs
            .mod_icon
            .read(cx)
            .value()
            .trim()
            .to_string();
        let command = self
            .settings_inputs
            .mod_command
            .read(cx)
            .value()
            .trim()
            .to_string();
        if command.is_empty() {
            return;
        }
        let button = settings::ModButton {
            name: if name.is_empty() {
                command.clone()
            } else {
                name
            },
            icon: if icon.is_empty() {
                "gavel".into()
            } else {
                icon
            },
            command,
            platform: self.mod_button_platform,
        };
        let editing = self.editing_mod_button.take();
        self.with_app(cx, |app, cx| {
            match editing {
                Some(ix) if ix < app.settings.mod_buttons.len() => {
                    app.settings.mod_buttons[ix] = button
                }
                _ => app.settings.mod_buttons.push(button),
            }
            app.save_mod_buttons(cx);
        });
        self.clear_mod_button_editor(window, cx);
        cx.notify();
    }
    /// Removes the mod button at `ix` (a row's ✕).
    pub(super) fn remove_mod_button(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.with_app(cx, |app, cx| {
            if ix < app.settings.mod_buttons.len() {
                app.settings.mod_buttons.remove(ix);
                app.save_mod_buttons(cx);
            }
        });
        self.editing_mod_button = None;
        cx.notify();
    }
    /// Swaps the mod button at `ix` with the one at `other` (a row's ▲/▼).
    pub(super) fn move_mod_button(&mut self, ix: usize, other: usize, cx: &mut Context<Self>) {
        let moved = self
            .app
            .update(cx, |app, cx| {
                let len = app.settings.mod_buttons.len();
                if ix >= len || other >= len || ix == other {
                    return false;
                }
                app.settings.mod_buttons.swap(ix, other);
                app.save_mod_buttons(cx);
                true
            })
            .unwrap_or(false);
        if moved {
            self.editing_mod_button = match self.editing_mod_button {
                Some(e) if e == ix => Some(other),
                Some(e) if e == other => Some(ix),
                keep => keep,
            };
            cx.notify();
        }
    }
    /// Loads the mod button at `ix` into the editor fields, leaving its row in
    /// place (highlighted) — Save replaces it in its slot, Cancel (or closing
    /// the window) changes nothing.
    pub(super) fn edit_mod_button(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(b) = self.settings.mod_buttons.get(ix).cloned() else {
            return;
        };
        self.settings_inputs
            .mod_name
            .update(cx, |s, cx| s.set_value(b.name, window, cx));
        self.settings_inputs
            .mod_icon
            .update(cx, |s, cx| s.set_value(b.icon, window, cx));
        self.settings_inputs
            .mod_command
            .update(cx, |s, cx| s.set_value(b.command, window, cx));
        self.mod_button_platform = b.platform;
        self.editing_mod_button = Some(ix);
        cx.notify();
    }
    /// Cancels an open mod-button edit: clears the marker and empties the form.
    pub(super) fn cancel_mod_button_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_mod_button = None;
        self.clear_mod_button_editor(window, cx);
        cx.notify();
    }
    /// Empties the editor fields and resets the platform choice.
    pub(super) fn clear_mod_button_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for input in [
            &self.settings_inputs.mod_name,
            &self.settings_inputs.mod_icon,
            &self.settings_inputs.mod_command,
        ] {
            input.update(cx, |s, cx| s.set_value("", window, cx));
        }
        self.mod_button_platform = None;
    }
    /// Replaces the button list with the stock three (the editor's "Reset to
    /// defaults").
    pub(super) fn reset_mod_buttons(&mut self, cx: &mut Context<Self>) {
        self.with_app(cx, |app, cx| {
            app.settings.mod_buttons = settings::default_mod_buttons();
            app.settings.mod_buttons_seeded = true;
            app.save_mod_buttons(cx);
        });
        self.editing_mod_button = None;
        self.confirm_reset_mod_buttons = false;
        cx.notify();
    }
}
