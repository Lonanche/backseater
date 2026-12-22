//! App-wide and per-tab settings mutations, settings window control, term lists,
//! streamer mode, and update channel actions on [`BackseaterApp`].

use bks_platform::EventKind;
use gpui::{App, Context, Task, Window};

use super::TimestampSurface;
use super::theme::apply_font;
use crate::controller::Controller;
use crate::settings::Settings;
use crate::settings_ui::{Panel, SettingsView, TermKind, TermList, TermScope};
use crate::{
    BackseaterApp, child_window, donations, settings, settings_ui, streamer_mode, tabs, updater,
};

/// Live side-effect executed after mutating [`Settings`] via
/// [`BackseaterApp::update_settings`].
#[derive(Clone, Copy)]
pub(crate) enum SettingsEffect {
    /// Persist settings only (no runtime snapshot sync or extra notify).
    SaveOnly,
    /// Persist settings and notify app chrome.
    Notify,
    /// Persist, sync visibility flags, notify app.
    Visibility,
    /// Persist, sync visibility flags, notify every `ChatView` + app.
    VisibilityViews,
    /// Persist, sync visibility flags, refresh log + panel styles on every `ChatView` + app.
    VisibilityRefreshLogs,
    /// Persist, sync visibility flags, remeasure every tab/popout/mentions view + app.
    VisibilityRemeasure,
    /// Persist, sync sound/toast flags, notify app.
    Sound,
    /// Persist, sync mod-button snapshot, remeasure every view + app.
    ModButtons,
}

fn assign_if_changed<T: PartialEq>(slot: &mut T, value: T) -> bool {
    if *slot == value {
        false
    } else {
        *slot = value;
        true
    }
}

impl BackseaterApp {
    pub(crate) fn persistence_enabled(&self) -> bool {
        #[cfg(test)]
        {
            self.persistence_enabled
        }
        #[cfg(not(test))]
        {
            true
        }
    }

    pub(crate) fn save_settings(&self, cx: &mut Context<Self>) {
        if self.persistence_enabled() {
            self.settings.save();
        }
        cx.emit(settings_ui::SettingsChanged);
    }

    /// Shared settings-mutation helper: applies `edit` to `self.settings` and,
    /// when it returns `true`, persists `settings.json`, runs `effect`, and
    /// notifies the UI.
    pub(crate) fn update_settings(
        &mut self,
        effect: SettingsEffect,
        edit: impl FnOnce(&mut Settings) -> bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if !edit(&mut self.settings) {
            return false;
        }
        self.save_settings(cx);
        match effect {
            SettingsEffect::SaveOnly => return true,
            SettingsEffect::Notify => {}
            SettingsEffect::Visibility => self.settings.apply_visibility_flags(),
            SettingsEffect::VisibilityViews => {
                self.settings.apply_visibility_flags();
                self.for_each_view(cx, |_, cx| cx.notify());
            }
            SettingsEffect::VisibilityRefreshLogs => {
                self.settings.apply_visibility_flags();
                self.for_each_view(cx, |view, cx| {
                    view.refresh_log(cx);
                    view.refresh_panel_styles(cx);
                });
            }
            SettingsEffect::VisibilityRemeasure => {
                self.settings.apply_visibility_flags();
                self.remeasure_tabs(cx);
            }
            SettingsEffect::Sound => self.settings.apply_sound_flags(),
            SettingsEffect::ModButtons => {
                self.settings.apply_mod_buttons();
                self.remeasure_tabs(cx);
            }
        }
        cx.notify();
        true
    }

    pub(crate) fn chat_font_size(&self) -> f32 {
        self.settings.font_size
    }

    /// The active tab's controller, used by the account settings actions.
    pub(crate) fn active_controller(&self, cx: &App) -> Option<Controller> {
        self.tabs
            .get(self.active)
            .map(|t| t.view.read(cx).controller().clone())
    }

    // --- Settings child window ---

    /// Opens the settings window for tab `ix`, pre-filled with its current values.
    pub(crate) fn open_settings(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.tabs.get(ix).is_none() {
            return;
        }
        self.show_settings_panel(Panel::Tab(ix), cx);
    }

    /// Opens tab `ix`'s settings focused directly on the Donations page.
    pub(crate) fn open_tab_donations(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.tabs.get(ix).is_none() {
            return;
        }
        self.show_settings_panel_inner(
            Panel::Tab(ix),
            Some(settings_ui::TabSettingsCategory::Donations),
            cx,
        );
    }

    /// Opens tab `ix`'s settings focused directly on the Overlay page.
    pub(crate) fn open_tab_overlay(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.tabs.get(ix).is_none() {
            return;
        }
        self.show_settings_panel_inner(
            Panel::Tab(ix),
            Some(settings_ui::TabSettingsCategory::Overlay),
            cx,
        );
    }

    /// Shows `panel` in the settings child window (opening it if needed,
    /// re-pointing + focusing it if already open).
    pub(crate) fn show_settings_panel(&mut self, panel: Panel, cx: &mut Context<Self>) {
        self.show_settings_panel_inner(panel, None, cx);
    }

    fn show_settings_panel_inner(
        &mut self,
        panel: Panel,
        focus_tab_category: Option<settings_ui::TabSettingsCategory>,
        cx: &mut Context<Self>,
    ) {
        let host = cx.entity();
        child_window::ChildWindowSlot::open_or_focus(
            self,
            |this| &mut this.settings_window,
            child_window::ChildWindowSpec {
                title: panel.title().to_owned(),
                size: settings_ui::SETTINGS_WINDOW_SIZE,
                min_size: settings_ui::SETTINGS_MIN_SIZE,
                parent: self.main_window,
                persist: None,
            },
            panel,
            move |app, handle, view, panel, cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    view.update(cx, |view, cx| {
                        view.set_panel_from(panel, app, window, cx);
                        if let Some(cat) = focus_tab_category {
                            view.show_tab_category(cat, cx);
                        }
                    });
                });
                cx.notify();
            },
            move |panel, window, cx| {
                let mut view = SettingsView::new(host, panel, window, cx);
                if let Some(cat) = focus_tab_category {
                    view.show_tab_category(cat, cx);
                }
                view
            },
            move |app, handle, view, pending, cx| {
                if let Some(pending) = pending.filter(|&p| p != panel) {
                    let _ = handle.update(cx, |_, window, cx| {
                        window.set_window_title(pending.title());
                        view.update(cx, |view, cx| view.set_panel(pending, window, cx));
                    });
                }
                app.update(cx, |_, cx| cx.notify());
            },
            cx,
        );
    }

    /// Opens or toggles the app-wide settings window.
    pub(crate) fn open_app_settings(&mut self, cx: &mut Context<Self>) {
        if self.settings_window.is_opening() {
            return;
        }
        let showing_app = self
            .settings_window
            .view()
            .is_some_and(|view| view.read(cx).panel() == Panel::App);
        if showing_app {
            self.settings_window.close(cx);
            cx.notify();
        } else {
            self.show_settings_panel(Panel::App, cx);
        }
    }

    /// Opens app settings focused on the Account category (used by the title-bar
    /// login indicators). Never toggles closed.
    pub(crate) fn open_account_settings(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = self.settings_window.view() {
            view.update(cx, |view, cx| view.show_account(cx));
        }
        let showing_app = self
            .settings_window
            .view()
            .is_some_and(|view| view.read(cx).panel() == Panel::App);
        if showing_app
            && let Some(handle) = self.settings_window.window()
            && child_window::focus_existing(handle, None, cx)
        {
            cx.notify();
            return;
        }
        self.show_settings_panel(Panel::App, cx);
        cx.notify();
    }

    // --- Per-tab settings (panels, events, donations) ---

    pub(crate) fn set_panel_shown(
        &mut self,
        ix: usize,
        kind: tabs::PanelKind,
        show: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get_mut(ix) else {
            return;
        };
        tab.config.layout.set_enabled(kind, show);
        let layout = tab.config.layout.clone();
        self.update_tab_views(ix, cx, |view, cx| view.set_layout(layout.clone(), cx));
        self.persist(cx);
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn set_chat_filter(
        &mut self,
        ix: usize,
        pane: tabs::ChatPane,
        filter: bks_core::ChatFilter,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get_mut(ix) else {
            return;
        };
        *tab.config.chat_filter_mut(pane) = filter;
        self.update_tab_views(ix, cx, move |view, cx| {
            view.set_chat_filter(pane, filter, cx)
        });
        self.persist(cx);
        cx.notify();
    }

    pub(crate) fn toggle_split_chat(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        let show = !tab.config.layout.contains(tabs::PanelKind::SplitChat);
        self.set_panel_shown(ix, tabs::PanelKind::SplitChat, show, cx);
    }

    pub(crate) fn set_mentions_all_tabs(&mut self, ix: usize, all: bool, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(ix) else {
            return;
        };
        tab.config.mentions_all_tabs = all;
        self.update_tab_views(ix, cx, |view, cx| view.set_mentions_all(all, cx));
        self.persist(cx);
        cx.notify();
    }

    fn push_events_filter(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        let (kinds, only, hide_msgs, collapse) = (
            tab.config.event_kinds,
            tab.config.events_only,
            tab.config.hide_sub_messages,
            tab.config.collapse_gift_subs,
        );
        self.update_tab_views(ix, cx, move |view, cx| {
            view.set_events_filter(kinds, only, hide_msgs, collapse, cx)
        });
        self.persist(cx);
        cx.notify();
    }

    pub(crate) fn set_event_kind(
        &mut self,
        ix: usize,
        kind: EventKind,
        on: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get_mut(ix) else {
            return;
        };
        *tab.config.event_kinds.toggle_mut(kind) = on;
        self.push_events_filter(ix, cx);
    }

    pub(crate) fn set_event_sound(
        &mut self,
        ix: usize,
        kind: EventKind,
        on: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get_mut(ix) else {
            return;
        };
        *tab.config.event_sounds.toggle_mut(kind) = on;
        let sounds = tab.config.event_sounds;
        self.update_tab_views(ix, cx, move |view, _| view.set_event_sounds(sounds));
        self.persist(cx);
        cx.notify();
    }

    pub(crate) fn set_hide_sub_messages(&mut self, ix: usize, hide: bool, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(ix) else {
            return;
        };
        tab.config.hide_sub_messages = hide;
        self.push_events_filter(ix, cx);
    }

    pub(crate) fn set_collapse_gift_subs(
        &mut self,
        ix: usize,
        collapse: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get_mut(ix) else {
            return;
        };
        tab.config.collapse_gift_subs = collapse;
        self.push_events_filter(ix, cx);
    }

    pub(crate) fn tab_donation_status(
        &self,
        ix: usize,
        cx: &gpui::App,
    ) -> donations::DonationStatus {
        self.tabs
            .get(ix)
            .map(|tab| tab.view.read(cx).donation_status(cx))
            .unwrap_or_default()
    }

    pub(crate) fn set_tab_donation_token(
        &mut self,
        ix: usize,
        provider: bks_platform::DonationProvider,
        token: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get_mut(ix) else {
            return;
        };
        let had_key = tab.config.donation_key.is_some();
        let existing_key = tab.config.donation_key.clone();
        let mut tokens = donations::store::get_tokens(existing_key.as_deref());
        tokens.set_token(provider, token);

        if !had_key {
            if tokens.is_empty() {
                return;
            }
            let key = donations::store::generate_key();
            donations::store::set_tokens(&key, tokens);
            tab.config.donation_key = Some(key);
            let config = tab.config.clone();
            self.update_tab_views(ix, cx, |view, cx| view.reconnect(config.clone(), true, cx));
            let channel = self.tabs[ix].view.read(cx).channel();
            if let Some(sink) = &self.tabs[ix].overlay_sink {
                sink.update(cx, |sink, cx| sink.rebind_model(&channel, false, cx));
            }
        } else if let Some(key) = existing_key {
            donations::store::set_tokens(&key, tokens.clone());
            if tokens.is_empty() {
                tab.config.donation_key = None;
            }
            let view = tab.view.clone();
            view.update(cx, |view, cx| view.set_donation_tokens(tokens, cx));
        }

        self.persist(cx);
        cx.emit(settings_ui::SettingsChanged);
        cx.notify();
    }

    pub(crate) fn set_show_test_donations(
        &mut self,
        ix: usize,
        show: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get_mut(ix) else {
            return;
        };
        tab.config.show_test_donations = show;
        self.update_tab_views(ix, cx, move |view, cx| {
            view.set_show_test_donations(show, cx)
        });
        self.persist(cx);
        cx.notify();
    }

    pub(crate) fn send_test_donation(
        &mut self,
        ix: usize,
        provider: bks_platform::DonationProvider,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        tab.view.read(cx).send_test_donation(provider, cx);
    }

    // --- Mod buttons ---

    pub(crate) fn set_mod_button_mode(
        &mut self,
        mode: settings::ModButtonMode,
        cx: &mut Context<Self>,
    ) {
        self.update_settings(
            SettingsEffect::ModButtons,
            |s| assign_if_changed(&mut s.mod_button_mode, mode),
            cx,
        );
    }

    #[allow(dead_code)]
    pub(crate) fn upsert_mod_button(
        &mut self,
        editing: Option<usize>,
        button: settings::ModButton,
        cx: &mut Context<Self>,
    ) {
        self.update_settings(
            SettingsEffect::ModButtons,
            |s| {
                match editing {
                    Some(ix) if ix < s.mod_buttons.len() => s.mod_buttons[ix] = button,
                    _ => s.mod_buttons.push(button),
                }
                true
            },
            cx,
        );
    }

    #[allow(dead_code)]
    pub(crate) fn remove_mod_button(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.update_settings(
            SettingsEffect::ModButtons,
            |s| {
                if ix < s.mod_buttons.len() {
                    s.mod_buttons.remove(ix);
                    true
                } else {
                    false
                }
            },
            cx,
        );
    }

    #[allow(dead_code)]
    pub(crate) fn move_mod_button(
        &mut self,
        ix: usize,
        other: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        self.update_settings(
            SettingsEffect::ModButtons,
            |s| {
                let len = s.mod_buttons.len();
                if ix >= len || other >= len || ix == other {
                    return false;
                }
                s.mod_buttons.swap(ix, other);
                true
            },
            cx,
        )
    }

    #[allow(dead_code)]
    pub(crate) fn reset_mod_buttons(&mut self, cx: &mut Context<Self>) {
        self.update_settings(
            SettingsEffect::ModButtons,
            |s| {
                s.mod_buttons = settings::default_mod_buttons();
                s.mod_buttons_seeded = true;
                true
            },
            cx,
        );
    }

    // --- App-wide preference setters (routed through `update_settings`) ---

    #[allow(dead_code)]
    pub(crate) fn set_mentions_tab(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if !enabled {
            self.mentions_tab_selected = false;
        }
        self.update_settings(
            SettingsEffect::Notify,
            |s| {
                s.mentions_tab = enabled;
                true
            },
            cx,
        );
    }

    #[allow(dead_code)]
    pub(crate) fn set_twitch_login_scopes(
        &mut self,
        choice: bks_auth::twitch::ScopeChoice,
        cx: &mut Context<Self>,
    ) {
        self.update_settings(
            SettingsEffect::SaveOnly,
            |s| {
                s.twitch_login_scopes = Some(choice);
                true
            },
            cx,
        );
    }

    #[allow(dead_code)]
    pub(crate) fn update_active_custom_theme_draft(
        &mut self,
        draft: settings::CustomTheme,
        cx: &mut Context<Self>,
    ) {
        self.update_settings(
            SettingsEffect::SaveOnly,
            |s| {
                if s.theme.custom_name() == Some(draft.name.as_str())
                    && let Some(saved) = s.custom_themes.iter_mut().find(|t| t.name == draft.name)
                {
                    *saved = draft;
                    return true;
                }
                false
            },
            cx,
        );
        self.reapply_theme_colors(cx);
    }

    #[allow(dead_code)]
    pub(crate) fn save_custom_theme(
        &mut self,
        draft: settings::CustomTheme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.update_settings(
            SettingsEffect::SaveOnly,
            |s| {
                let name = draft.name.clone();
                if let Some(existing) = s.custom_themes.iter_mut().find(|t| t.name == name) {
                    *existing = draft;
                } else {
                    s.custom_themes.push(draft);
                }
                s.theme = settings::ThemeChoice::Custom(name);
                true
            },
            cx,
        );
        self.reapply_theme(window, cx);
    }

    #[allow(dead_code)]
    pub(crate) fn delete_custom_theme(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut was_active = false;
        self.update_settings(
            SettingsEffect::SaveOnly,
            |s| {
                s.custom_themes.retain(|theme| theme.name != name);
                was_active = s.theme.custom_name() == Some(name);
                if was_active {
                    s.theme = settings::ThemeChoice::Dark;
                }
                true
            },
            cx,
        );
        if was_active {
            self.reapply_theme(window, cx);
        } else {
            cx.notify();
        }
    }

    pub(crate) fn set_mention_sound(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_settings(
            SettingsEffect::Sound,
            |s| {
                s.mention_sound = on;
                true
            },
            cx,
        );
    }

    pub(crate) fn set_whispers_tab(&mut self, on: bool, cx: &mut Context<Self>) {
        if !on {
            self.whispers_tab_selected = false;
        }
        self.update_settings(
            SettingsEffect::Notify,
            |s| {
                s.whispers_tab = on;
                true
            },
            cx,
        );
    }

    pub(crate) fn set_whisper_sound(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_settings(
            SettingsEffect::Sound,
            |s| {
                s.whisper_sound = on;
                true
            },
            cx,
        );
    }

    pub(crate) fn set_automod_sound(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_settings(
            SettingsEffect::Sound,
            |s| {
                s.automod_sound = on;
                true
            },
            cx,
        );
    }

    pub(crate) fn set_toast_settings(
        &mut self,
        toasts: settings::ToastSettings,
        cx: &mut Context<Self>,
    ) {
        self.update_settings(
            SettingsEffect::Sound,
            |s| {
                s.desktop_toasts = toasts;
                true
            },
            cx,
        );
    }

    pub(crate) fn set_custom_sound(
        &mut self,
        kind: settings::SoundKind,
        path: Option<String>,
        volume: f32,
        cx: &mut Context<Self>,
    ) {
        self.update_settings(
            SettingsEffect::Sound,
            |s| {
                let entry = s.custom_sounds.get_mut(kind);
                entry.path = path;
                entry.volume = volume.clamp(0.0, 1.0);
                true
            },
            cx,
        );
    }

    pub(crate) fn set_streamer_mute_sounds(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_settings(
            SettingsEffect::Sound,
            |s| {
                s.streamer_mute_sounds = on;
                true
            },
            cx,
        );
    }

    pub(crate) fn set_streamer_hide_thumbnails(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_settings(
            SettingsEffect::VisibilityRefreshLogs,
            |s| {
                s.streamer_hide_thumbnails = on;
                true
            },
            cx,
        );
    }

    pub(crate) fn toggle_mention_mute(&mut self, term: &str, cx: &mut Context<Self>) {
        let norm = bks_core::normalize_term(term);
        self.update_settings(
            SettingsEffect::SaveOnly,
            |s| {
                if let Some(ix) = s.muted_mentions.iter().position(|m| *m == norm) {
                    s.muted_mentions.remove(ix);
                } else {
                    s.muted_mentions.push(norm);
                }
                true
            },
            cx,
        );
        self.refresh_mentions(cx);
        cx.notify();
    }

    pub(crate) fn adjust_font_size(&mut self, delta: f32, cx: &mut Context<Self>) {
        let size = (self.settings.font_size + delta)
            .clamp(settings::MIN_FONT_SIZE, settings::MAX_FONT_SIZE);
        if !self.update_settings(
            SettingsEffect::Visibility,
            |s| assign_if_changed(&mut s.font_size, size),
            cx,
        ) {
            return;
        }
        self.for_each_view(cx, |view, cx| view.set_font_size(size, cx));
        self.whisper_view.update(cx, |_, cx| cx.notify());
        if let Some(view) = self.mentions_window.view() {
            view.update(cx, |w, cx| w.remeasure(cx));
        }
    }

    pub(crate) fn adjust_suppressed_opacity(&mut self, delta: f32, cx: &mut Context<Self>) {
        let opacity = (self.settings.suppressed_opacity + delta).clamp(
            *settings::SUPPRESSED_OPACITY_RANGE.start(),
            *settings::SUPPRESSED_OPACITY_RANGE.end(),
        );
        self.update_settings(
            SettingsEffect::VisibilityRefreshLogs,
            |s| assign_if_changed(&mut s.suppressed_opacity, opacity),
            cx,
        );
    }

    pub(crate) fn set_font_family(&mut self, family: Option<String>, cx: &mut Context<Self>) {
        if !self.update_settings(
            SettingsEffect::SaveOnly,
            |s| assign_if_changed(&mut s.font_family, family),
            cx,
        ) {
            return;
        }
        apply_font(self.settings.font_family.as_deref(), cx);
        self.remeasure_tabs(cx);
        cx.notify();
    }

    pub(crate) fn set_show_7tv_paints(&mut self, on: bool, cx: &mut Context<Self>) {
        if !self.update_settings(
            SettingsEffect::SaveOnly,
            |s| assign_if_changed(&mut s.show_7tv_paints, on),
            cx,
        ) {
            return;
        }
        bks_emotes::set_paints_enabled(on);
        if !on {
            self.for_each_view(cx, |view, cx| {
                view.clear_cosmetics(cx);
                cx.notify();
            });
        }
        cx.notify();
    }

    pub(crate) fn set_show_7tv_emote_notices(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_settings(
            SettingsEffect::Visibility,
            |s| assign_if_changed(&mut s.show_7tv_emote_notices, on),
            cx,
        );
    }

    pub(crate) fn set_show_pinned(
        &mut self,
        platform: bks_core::Platform,
        on: bool,
        cx: &mut Context<Self>,
    ) {
        self.update_settings(
            SettingsEffect::VisibilityViews,
            |s| {
                let field = match platform {
                    bks_core::Platform::Twitch => &mut s.show_pinned_twitch,
                    bks_core::Platform::Kick => &mut s.show_pinned_kick,
                    _ => return false,
                };
                assign_if_changed(field, on)
            },
            cx,
        );
    }

    pub(crate) fn set_pause_chat_on_hover(&mut self, on: bool, cx: &mut Context<Self>) {
        if !self.update_settings(
            SettingsEffect::Visibility,
            |s| assign_if_changed(&mut s.pause_chat_on_hover, on),
            cx,
        ) {
            return;
        }
        if !on {
            self.for_each_view(cx, |view, cx| view.on_pause_setting_changed(cx));
        }
    }

    pub(crate) fn set_compact_chat(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_settings(
            SettingsEffect::VisibilityRemeasure,
            |s| assign_if_changed(&mut s.compact_chat, on),
            cx,
        );
    }

    pub(crate) fn set_auto_expand_activity_cards(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_settings(
            SettingsEffect::Visibility,
            |s| assign_if_changed(&mut s.auto_expand_activity_cards, on),
            cx,
        );
    }

    pub(crate) fn set_flash_tab_on_live(&mut self, on: bool, cx: &mut Context<Self>) {
        if !self.update_settings(
            SettingsEffect::Notify,
            |s| assign_if_changed(&mut s.flash_tab_on_live, on),
            cx,
        ) {
            return;
        }
        if !on {
            for tab in &mut self.tabs {
                tab.flash_start = None;
            }
        }
    }

    pub(crate) fn set_show_status_bar(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_settings(
            SettingsEffect::VisibilityViews,
            |s| assign_if_changed(&mut s.show_status_bar, on),
            cx,
        );
    }

    pub(crate) fn set_link_preview_mode(
        &mut self,
        mode: settings::LinkPreviewMode,
        cx: &mut Context<Self>,
    ) {
        let now_inline = mode == settings::LinkPreviewMode::Inline;
        if !self.update_settings(
            SettingsEffect::Visibility,
            |s| assign_if_changed(&mut s.link_preview_mode, mode),
            cx,
        ) {
            return;
        }
        self.for_each_view(cx, |view, cx| {
            if now_inline {
                view.arm_buffered_inline_previews(cx);
            }
            view.remeasure(cx);
        });
    }

    pub(crate) fn set_chat_modes_placement(
        &mut self,
        placement: settings::ChatModesPlacement,
        cx: &mut Context<Self>,
    ) {
        self.update_settings(
            SettingsEffect::VisibilityViews,
            |s| assign_if_changed(&mut s.chat_modes_placement, placement),
            cx,
        );
    }

    pub(crate) fn set_show_timestamps(
        &mut self,
        surface: TimestampSurface,
        on: bool,
        cx: &mut Context<Self>,
    ) {
        self.update_settings(
            SettingsEffect::VisibilityRemeasure,
            |s| {
                let field = match surface {
                    TimestampSurface::Chat => &mut s.show_timestamps_chat,
                    TimestampSurface::Events => &mut s.show_timestamps_events,
                    TimestampSurface::Mentions => &mut s.show_timestamps_mentions,
                };
                assign_if_changed(field, on)
            },
            cx,
        );
    }

    // --- Term lists (global + per-tab mentions / ignore / suppress) ---

    fn terms(&self, list: TermList) -> &Vec<String> {
        match (list.scope, list.kind) {
            (TermScope::Global, TermKind::Mentions) => &self.settings.custom_mentions,
            (TermScope::Global, TermKind::Ignore) => &self.settings.ignored_terms,
            (TermScope::Global, TermKind::Suppress) => &self.settings.suppressed_terms,
            (TermScope::Tab(ix), TermKind::Mentions) => &self.tabs[ix].config.custom_mentions,
            (TermScope::Tab(ix), TermKind::Ignore) => &self.tabs[ix].config.ignored_terms,
            (TermScope::Tab(ix), TermKind::Suppress) => &self.tabs[ix].config.suppressed_terms,
        }
    }

    fn terms_mut(&mut self, list: TermList) -> &mut Vec<String> {
        match (list.scope, list.kind) {
            (TermScope::Global, TermKind::Mentions) => &mut self.settings.custom_mentions,
            (TermScope::Global, TermKind::Ignore) => &mut self.settings.ignored_terms,
            (TermScope::Global, TermKind::Suppress) => &mut self.settings.suppressed_terms,
            (TermScope::Tab(ix), TermKind::Mentions) => &mut self.tabs[ix].config.custom_mentions,
            (TermScope::Tab(ix), TermKind::Ignore) => &mut self.tabs[ix].config.ignored_terms,
            (TermScope::Tab(ix), TermKind::Suppress) => &mut self.tabs[ix].config.suppressed_terms,
        }
    }

    fn refresh_terms(&mut self, list: TermList, cx: &mut Context<Self>) {
        match list.scope {
            TermScope::Global => {
                self.save_settings(cx);
                match list.kind {
                    TermKind::Mentions => self.refresh_mentions(cx),
                    TermKind::Ignore => self.refresh_ignore(cx),
                    TermKind::Suppress => self.refresh_suppress(cx),
                }
            }
            TermScope::Tab(ix) => {
                self.persist(cx);
                let Some(tab) = self.tabs.get(ix) else {
                    return;
                };
                match list.kind {
                    TermKind::Mentions => {
                        let matcher = self.tab_mentions(&tab.config);
                        self.update_tab_views(ix, cx, move |view, cx| {
                            view.set_mentions(matcher.clone(), cx);
                            view.refresh_log(cx);
                        });
                    }
                    TermKind::Ignore => {
                        let ignore = self.tab_ignore(&tab.config);
                        self.update_tab_views(ix, cx, move |view, cx| {
                            view.set_ignore(ignore.clone(), cx);
                            view.refresh_log(cx);
                        });
                    }
                    TermKind::Suppress => {
                        let suppress = self.tab_suppress(&tab.config);
                        self.update_tab_views(ix, cx, move |view, cx| {
                            view.set_suppress(suppress.clone(), cx);
                            view.refresh_log(cx);
                        });
                    }
                }
            }
        }
    }

    pub(crate) fn add_terms(
        &mut self,
        list: TermList,
        entries: Vec<String>,
        cx: &mut Context<Self>,
    ) -> bool {
        if matches!(list.scope, TermScope::Tab(ix) if ix >= self.tabs.len()) {
            return false;
        }
        let mut added = false;
        for entry in entries {
            if let Some((None, name)) = bks_core::parse_user_entry(&entry) {
                let name = name.to_string();
                added |= bks_core::absorb_scoped_user_entries(self.terms_mut(list), &name);
            }
            if !self
                .terms(list)
                .iter()
                .any(|term| term.eq_ignore_ascii_case(&entry))
            {
                self.terms_mut(list).push(entry);
                added = true;
            }
        }
        if added {
            self.refresh_terms(list, cx);
            cx.notify();
        }
        added
    }

    pub(crate) fn remove_term(&mut self, list: TermList, term: &str, cx: &mut Context<Self>) {
        if matches!(list.scope, TermScope::Tab(ix) if ix >= self.tabs.len()) {
            return;
        }
        self.terms_mut(list).retain(|t| t != term);
        self.refresh_terms(list, cx);
        cx.notify();
    }

    // --- Streamer mode & updater ---

    pub(crate) fn set_obs_running(&mut self, running: bool, cx: &mut Context<Self>) {
        if running == self.obs_running {
            return;
        }
        self.obs_running = running;
        cx.emit(settings_ui::SettingsChanged);
        self.apply_streamer_mode(cx);
    }

    pub(crate) fn set_streamer_mode(
        &mut self,
        choice: settings::StreamerModeChoice,
        cx: &mut Context<Self>,
    ) {
        if !self.update_settings(
            SettingsEffect::SaveOnly,
            |s| assign_if_changed(&mut s.streamer_mode, choice),
            cx,
        ) {
            return;
        }
        self.apply_streamer_mode(cx);
    }

    pub(crate) fn apply_streamer_mode(&mut self, cx: &mut Context<Self>) {
        let on = match self.settings.streamer_mode {
            settings::StreamerModeChoice::On => true,
            settings::StreamerModeChoice::Off => false,
            settings::StreamerModeChoice::Auto => self.obs_running,
        };
        if on != streamer_mode::is_active() {
            streamer_mode::set_active(on);
            tracing::info!("streamer mode {}", if on { "enabled" } else { "disabled" });
            if on {
                self.streamer_banner_dismissed = false;
            }
            self.for_each_view(cx, |view, cx| {
                view.refresh_log(cx);
                view.refresh_panel_styles(cx);
                cx.notify();
            });
        }
        cx.notify();
    }

    pub(crate) fn spawn_update_watch(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |weak, cx| {
            loop {
                let version = cx
                    .background_executor()
                    .spawn(async { updater::check_and_download() })
                    .await;
                if let Some(version) = version {
                    weak.update(cx, |this, cx| {
                        this.update_ready = Some(version);
                        cx.notify();
                    })
                    .ok();
                    break;
                }
                cx.background_executor()
                    .timer(updater::CHECK_INTERVAL)
                    .await;
            }
        })
    }

    pub(crate) fn set_beta_updates(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_settings(
            SettingsEffect::SaveOnly,
            |s| {
                s.beta_updates = on;
                true
            },
            cx,
        );
        updater::set_beta_updates(on);
        if self.update_ready.is_none() {
            self._update_watch = Self::spawn_update_watch(cx);
        }
        cx.notify();
    }
}
