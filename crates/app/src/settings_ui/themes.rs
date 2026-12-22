use super::*;
use gpui_component::input::Input;

/// Window-bound inputs for the custom-theme editor (name field + 11 color
/// pickers + their change subscriptions), allocated lazily on first use and
/// reused in place across theme edits.
pub(super) struct ThemeEditorState {
    pub(super) name: Entity<InputState>,
    pub(super) pickers: Vec<Entity<gpui_component::color_picker::ColorPickerState>>,
    pub(super) _subs: Vec<Subscription>,
}

/// One editable color in the custom-theme editor. Each maps to a field on
/// [`settings::CustomTheme`] and gets its own window-bound `ColorPickerState`
/// (see [`ThemeEditorState::pickers`]). The order here is the order shown.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThemeColorField {
    ChatBg,
    DefaultName,
    FirstMessage,
    Highlighted,
    Event,
    Streak,
    Live,
    Offline,
    Mention,
    Link,
    Error,
}

impl ThemeColorField {
    /// The fields in editor order.
    pub(super) const ALL: [ThemeColorField; 11] = [
        ThemeColorField::ChatBg,
        ThemeColorField::DefaultName,
        ThemeColorField::FirstMessage,
        ThemeColorField::Highlighted,
        ThemeColorField::Event,
        ThemeColorField::Streak,
        ThemeColorField::Live,
        ThemeColorField::Offline,
        ThemeColorField::Mention,
        ThemeColorField::Link,
        ThemeColorField::Error,
    ];

    pub(super) fn label(self) -> &'static str {
        match self {
            ThemeColorField::ChatBg => "Background",
            ThemeColorField::DefaultName => "Default name",
            ThemeColorField::FirstMessage => "First message",
            ThemeColorField::Highlighted => "Highlighted message",
            ThemeColorField::Event => "Sub / event",
            ThemeColorField::Streak => "Watch streak",
            ThemeColorField::Live => "Went live",
            ThemeColorField::Offline => "Went offline",
            ThemeColorField::Mention => "Mention highlight",
            ThemeColorField::Link => "Links",
            ThemeColorField::Error => "Error",
        }
    }

    /// Reads this field's color out of a saved theme.
    pub(super) fn get(self, t: &settings::CustomTheme) -> u32 {
        match self {
            ThemeColorField::ChatBg => t.chat_bg,
            ThemeColorField::DefaultName => t.default_name,
            ThemeColorField::FirstMessage => t.first_message,
            // Unset (a theme predating this color) shows the base default swatch.
            ThemeColorField::Highlighted => t
                .highlighted
                .unwrap_or_else(|| render::CustomColors::from_base(t.base_dark).highlighted),
            ThemeColorField::Event => t.event,
            ThemeColorField::Streak => t.streak,
            ThemeColorField::Live => t.live,
            ThemeColorField::Offline => t.offline,
            ThemeColorField::Mention => t.mention,
            ThemeColorField::Link => t.link,
            ThemeColorField::Error => t.error,
        }
    }

    /// Writes this field's color into a saved theme.
    pub(super) fn set(self, t: &mut settings::CustomTheme, color: u32) {
        match self {
            ThemeColorField::ChatBg => t.chat_bg = color,
            ThemeColorField::DefaultName => t.default_name = color,
            ThemeColorField::FirstMessage => t.first_message = color,
            ThemeColorField::Highlighted => t.highlighted = Some(color),
            ThemeColorField::Event => t.event = color,
            ThemeColorField::Streak => t.streak = color,
            ThemeColorField::Live => t.live = color,
            ThemeColorField::Offline => t.offline = color,
            ThemeColorField::Mention => t.mention = color,
            ThemeColorField::Link => t.link = color,
            ThemeColorField::Error => t.error = color,
        }
    }
}

impl SettingsView {
    /// Renders the Themes section: a selector (Dark / Light / each saved custom
    /// theme), a "New theme" button, and — when a custom theme is being edited —
    /// the color-picker editor with Save / Cancel.
    pub(super) fn themes_section(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        use gpui_component::button::Button;

        let active = &self.settings.theme;
        let pending_delete = self.confirm_delete_theme.clone();
        // One selectable row for a theme: click to activate; custom rows also get
        // Edit + Delete buttons.
        let chip = |label: SharedString,
                    selected: bool,
                    swatch: u32,
                    name_color: u32,
                    text_color: u32,
                    choice: settings::ThemeChoice,
                    custom: Option<String>,
                    cx: &mut Context<Self>| {
            let id = SharedString::from(format!("theme-sel-{label}"));
            // A selected row reads as selected in both light and dark: a filled
            // accent tint plus a 2px accent bar on the left. Hover is a plainer
            // `secondary` fill so it never looks like the selection. (Previously
            // both used `secondary`, which in dark mode is nearly the card
            // background — the selected theme was indistinguishable.)
            let accent = cx.theme().primary;
            h_flex()
                .id(id)
                .w_full()
                .items_center()
                .justify_between()
                .pr_3()
                .pl(px(10.))
                .py_2()
                .rounded_md()
                .cursor_pointer()
                .border_l_2()
                .border_color(if selected {
                    accent
                } else {
                    gpui::transparent_black()
                })
                .when(selected, |s| s.bg(accent.opacity(0.16)))
                .when(!selected, |s| s.hover(|s| s.bg(cx.theme().secondary)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        this.with_app(cx, |app, cx| app.set_theme(choice.clone(), window, cx))
                    }),
                )
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            // A miniature chat line (name + text) on the
                            // theme's chat background. A bare square swatch read
                            // as an unticked checkbox; the ring keeps a
                            // near-black Dark preview visible on a dark card.
                            h_flex()
                                .flex_none()
                                .w(px(34.))
                                .h(px(18.))
                                .px(px(5.))
                                .gap(px(3.))
                                .items_center()
                                .rounded_sm()
                                .border_1()
                                .border_color(cx.theme().muted_foreground.opacity(0.6))
                                .bg(gpui::rgb(swatch))
                                .child(
                                    div()
                                        .w(px(9.))
                                        .h(px(3.))
                                        .rounded_full()
                                        .bg(gpui::rgb(name_color)),
                                )
                                .child(
                                    div()
                                        .w(px(11.))
                                        .h(px(3.))
                                        .rounded_full()
                                        .bg(gpui::rgb(text_color)),
                                ),
                        )
                        .child(
                            div()
                                .when(selected, |s| {
                                    s.font_weight(FontWeight::MEDIUM).text_color(accent)
                                })
                                .child(label),
                        )
                        .when(selected, |group| {
                            group.child(
                                gpui_component::Icon::new(IconName::Check)
                                    .size(px(14.))
                                    .text_color(accent),
                            )
                        }),
                )
                .when_some(custom, |row, name| {
                    let edit_name = name.clone();
                    // Deleting takes two clicks: the first arms the button.
                    let confirming = pending_delete.as_deref() == Some(name.as_str());
                    row.child(
                        h_flex()
                            .gap_1()
                            // Stop row mouse-down selection when clicking Edit/Delete.
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(
                                Button::new(SharedString::from(format!("edit-{name}")))
                                    .label("Edit")
                                    .xsmall()
                                    .ghost()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.edit_theme(&edit_name, window, cx);
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!("del-{name}")))
                                    .label(if confirming { "Delete?" } else { "✕" })
                                    .xsmall()
                                    .map(|b| if confirming { b.danger() } else { b.ghost() })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if confirming {
                                            this.confirm_delete_theme = None;
                                            this.delete_theme(&name, window, cx);
                                        } else {
                                            this.confirm_delete_theme = Some(name.clone());
                                            cx.notify();
                                        }
                                    })),
                            ),
                    )
                })
        };

        let mut selector = v_flex()
            .gap_1()
            .child(chip(
                SharedString::from("Dark"),
                *active == settings::ThemeChoice::Dark,
                render::Palette::DARK.chat_bg,
                render::Palette::DARK.default_name,
                render::Palette::DARK.timestamp,
                settings::ThemeChoice::Dark,
                None,
                cx,
            ))
            .child(chip(
                SharedString::from("Light"),
                *active == settings::ThemeChoice::Light,
                render::Palette::LIGHT.chat_bg,
                render::Palette::LIGHT.default_name,
                render::Palette::LIGHT.timestamp,
                settings::ThemeChoice::Light,
                None,
                cx,
            ));
        for theme in &self.settings.custom_themes {
            let base = if theme.base_dark {
                render::Palette::DARK
            } else {
                render::Palette::LIGHT
            };
            selector = selector.child(chip(
                SharedString::from(theme.name.clone()),
                active.custom_name() == Some(theme.name.as_str()),
                theme.chat_bg,
                theme.default_name,
                base.timestamp,
                settings::ThemeChoice::Custom(theme.name.clone()),
                Some(theme.name.clone()),
                cx,
            ));
        }

        let mut body = v_flex()
            .gap_2()
            .child(section_title("Theme"))
            .child(setting_card().p_1().gap_0p5().child(selector))
            .child(
                h_flex().child(
                    Button::new("new-theme")
                        .label("+ New theme")
                        .small()
                        .outline()
                        .on_click(cx.listener(|this, _, window, cx| this.new_theme(window, cx))),
                ),
            );

        if self.theme_draft.is_some() {
            body = body.child(self.theme_editor(window, cx));
        }
        body.into_any_element()
    }
    /// Lazily initializes [`Self::theme_editor`] from the current draft if it
    /// has not been created yet.
    pub(super) fn ensure_theme_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.theme_editor.is_none() {
            self.theme_editor = Some(Self::build_theme_editor(
                self.theme_draft.as_ref(),
                window,
                cx,
            ));
        }
    }
    /// The color-picker editor for the current [`theme_draft`](Self::theme_draft):
    /// a name field, one picker per curated color, and Save / Cancel.
    pub(super) fn theme_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        use gpui_component::button::Button;
        use gpui_component::color_picker::ColorPicker;

        self.ensure_theme_editor(window, cx);
        let editor = self
            .theme_editor
            .as_ref()
            .expect("theme_editor initialized by ensure_theme_editor");

        let mut card = setting_card().child(setting_row(
            "Name",
            None,
            Input::new(&editor.name).w(px(200.)).into_any_element(),
        ));
        for (i, field) in ThemeColorField::ALL.into_iter().enumerate() {
            let Some(picker) = editor.pickers.get(i) else {
                continue;
            };
            card = card.child(card_divider()).child(setting_row(
                field.label(),
                None,
                ColorPicker::new(picker).into_any_element(),
            ));
        }

        v_flex()
            .gap_2()
            .mt_2()
            .child(section_title("Edit theme"))
            .child(card)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("save-theme")
                            .label("Save theme")
                            .small()
                            .primary()
                            .on_click(
                                cx.listener(|this, _, window, cx| this.save_theme(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("cancel-theme")
                            .label("Cancel")
                            .small()
                            .ghost()
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_theme_edit(cx))),
                    ),
            )
    }
    /// Live-edits one color of the theme currently being edited. The draft is the
    /// active theme (so the change shows immediately), and if it's a saved profile
    /// the edit is persisted; otherwise it just previews until saved.
    pub(super) fn set_theme_color(
        &mut self,
        field: ThemeColorField,
        color: u32,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.theme_draft.as_mut() else {
            return;
        };
        if field.get(draft) == color {
            return;
        }
        field.set(draft, color);
        let draft = draft.clone();
        self.with_app(cx, |app, cx| {
            app.update_active_custom_theme_draft(draft, cx)
        });
        cx.notify();
    }
    /// Starts editing a new custom theme: opens the editor on a fresh draft
    /// (seeded from the dark base) and seeds its input controls.
    pub(super) fn new_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.theme_draft = Some(default_custom_theme(true, String::new()));
        self.reset_theme_editor(window, cx);
        cx.notify();
    }
    /// Opens the editor on an existing saved theme `name` (so its colors can be
    /// tweaked), seeding the name field and pickers from it.
    pub(super) fn edit_theme(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(theme) = self.settings.custom_themes.iter().find(|t| t.name == name) else {
            return;
        };
        let theme = theme.clone();
        self.theme_draft = Some(theme);
        self.reset_theme_editor(window, cx);
        cx.notify();
    }
    /// Closes the theme editor without saving the in-progress draft (a saved
    /// profile keeps whatever was already persisted).
    pub(super) fn cancel_theme_edit(&mut self, cx: &mut Context<Self>) {
        self.theme_draft = None;
        cx.notify();
    }
    /// Seeds the theme controls from the current draft in place, creating the
    /// editor entities lazily on first use rather than tearing down and
    /// recreating all 12 entities on every edit.
    pub(super) fn reset_theme_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let seed = self
            .theme_draft
            .clone()
            .unwrap_or_else(|| default_custom_theme(true, String::new()));
        if let Some(editor) = &self.theme_editor {
            let name = editor.name.clone();
            let pickers = editor.pickers.clone();
            name.update(cx, |s, cx| s.set_value(seed.name.clone(), window, cx));
            for (field, picker) in ThemeColorField::ALL.into_iter().zip(pickers.iter()) {
                let color = packed_to_hsla(field.get(&seed));
                picker.update(cx, |p, cx| {
                    p.set_open(false, cx);
                    p.set_value(color, window, cx);
                });
            }
        } else {
            self.theme_editor = Some(Self::build_theme_editor(Some(&seed), window, cx));
        }
    }
    /// Saves the current draft as a named profile (creating or overwriting by
    /// name) and selects it as the active theme. No-op if the name is blank.
    pub(super) fn save_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut draft) = self.theme_draft.clone() else {
            return;
        };
        let name = self
            .theme_editor
            .as_ref()
            .map(|editor| editor.name.read(cx).value().trim().to_string())
            .unwrap_or_else(|| draft.name.trim().to_string());
        if name.is_empty() {
            return;
        }
        draft.name = name;
        self.theme_draft = Some(draft.clone());
        self.with_app(cx, |app, cx| app.save_custom_theme(draft, window, cx));
        cx.notify();
    }
    /// Deletes a saved theme profile. If it was the active theme, falls back to
    /// the dark built-in.
    pub(super) fn delete_theme(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .theme_draft
            .as_ref()
            .is_some_and(|draft| draft.name == name)
        {
            self.theme_draft = None;
        }
        self.with_app(cx, |app, cx| app.delete_custom_theme(name, window, cx));
        cx.notify();
    }
}

/// A fresh custom theme seeded from the dark or light base's curated colors, so
/// a "New theme" opens on a sensible starting palette.
pub(super) fn default_custom_theme(dark: bool, name: String) -> settings::CustomTheme {
    let c = render::CustomColors::from_base(dark);
    settings::CustomTheme {
        name,
        base_dark: dark,
        chat_bg: c.chat_bg,
        default_name: c.default_name,
        first_message: c.first_message,
        highlighted: Some(c.highlighted),
        event: c.event,
        streak: c.streak,
        live: c.live,
        offline: c.offline,
        mention: c.mention,
        link: c.link,
        error: c.error,
    }
}
