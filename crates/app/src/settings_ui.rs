//! Settings window and its editing state. Inputs are created in this window
//! once; committed preferences and their live effects remain on the app.

use super::*;
use gpui::ScrollHandle;
use gpui_component::Disableable as _;
use gpui_component::IndexPath;
use gpui_component::combobox::{ComboboxEvent, ComboboxState};
use gpui_component::input::{InputEvent, InputState};
use gpui_component::searchable_list::SearchableVec;

mod account;
mod appearance;
mod donations;
mod mod_buttons;
mod notifications;
mod overlay;
mod tab_settings;
mod terms;
mod themes;
pub(crate) mod widgets;

#[cfg(test)]
mod tests;

use terms::*;
pub(super) use terms::{TermKind, TermList, TermScope};
pub(super) use themes::ThemeColorField;
use themes::*;
pub(super) use widgets::card_divider;
use widgets::*;
/// Default size of the settings child window — a bit bigger than the usercard;
/// the OS resizes it freely from there (the Highlights inputs wrap when narrow).
pub(super) const SETTINGS_WINDOW_SIZE: Size<Pixels> = Size {
    width: px(700.),
    height: px(660.),
};
/// Smallest the settings window can be resized to — the width floor keeps the
/// content column (after the 150px category sidebar + padding) usable.
pub(super) const SETTINGS_MIN_SIZE: Size<Pixels> = Size {
    width: px(460.),
    height: px(300.),
};

/// What the settings child window is currently showing.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Panel {
    /// App-wide settings (account, appearance, mentions).
    App,
    /// Settings for the tab at this index (name + channels).
    Tab(usize),
}

impl Panel {
    /// The window title for this panel.
    pub(super) fn title(self) -> &'static str {
        match self {
            Panel::App => "Settings",
            Panel::Tab(_) => "Tab settings",
        }
    }
}

/// The window-owned settings inputs, keyed by their placeholder.
#[derive(Clone, Copy)]
pub(super) enum SettingsInput {
    Name,
    Twitch,
    Kick,
    YouTube,
    TikTok,
    Mention,
    Ignore,
    Suppress,
    TabMention,
    TabIgnore,
    TabSuppress,
    MentionsTabName,
    ModName,
    ModIcon,
    ModCommand,
    StreamlabsToken,
    StreamElementsToken,
    OverlayBotName,
    OverlayCustomCss,
    OverlayPort,
}

/// The font-family dropdown's state type: a searchable list of font names.
pub(super) type FontCombobox = ComboboxState<SearchableVec<SharedString>>;

/// The state type for a small settings enum-picker dropdown (chat-modes /
/// streamer / mod-button mode), backed by a plain string list.
pub(super) type SettingSelect = gpui_component::select::SelectState<SearchableVec<SharedString>>;

/// The four Appearance/Streamer/Mod/Link-preview enum-picker dropdowns plus their
/// subscriptions, as returned by [`SettingsView::build_setting_selects`].
pub(super) type SettingSelects = (
    Entity<SettingSelect>,
    Entity<SettingSelect>,
    Entity<SettingSelect>,
    Entity<SettingSelect>,
    Vec<Subscription>,
);

/// The first entry in the font dropdown; selecting it restores the system font
/// (persisted as `font_family: None`).
pub(super) const DEFAULT_FONT_LABEL: &str = "Default (system)";

/// Process-wide cache of `"Default (system)"` followed by every installed OS
/// font (sorted case-insensitively and deduplicated), computed once so opening
/// Settings → Appearance or Tab Settings → Overlay never re-enumerates & sorts
/// OS fonts on the UI thread repeatedly.
static SORTED_OS_FONTS: std::sync::OnceLock<std::sync::Arc<[SharedString]>> =
    std::sync::OnceLock::new();

fn cached_font_items(cx: &App) -> std::sync::Arc<[SharedString]> {
    std::sync::Arc::clone(SORTED_OS_FONTS.get_or_init(|| {
        let mut names = cx.text_system().all_font_names();
        names.sort_by_cached_key(|a| a.to_lowercase());
        names.dedup();
        let mut items = Vec::with_capacity(names.len() + 1);
        items.push(SharedString::from(DEFAULT_FONT_LABEL));
        items.extend(names.into_iter().map(SharedString::from));
        std::sync::Arc::from(items)
    }))
}

/// Text inputs created together in the settings window that owns them.
pub(super) struct SettingsInputs {
    name: Entity<InputState>,
    twitch: Entity<InputState>,
    kick: Entity<InputState>,
    youtube: Entity<InputState>,
    tiktok: Entity<InputState>,
    mention: Entity<InputState>,
    ignore: Entity<InputState>,
    suppress: Entity<InputState>,
    tab_mention: Entity<InputState>,
    tab_ignore: Entity<InputState>,
    tab_suppress: Entity<InputState>,
    mentions_tab_name: Entity<InputState>,
    mod_name: Entity<InputState>,
    mod_icon: Entity<InputState>,
    mod_command: Entity<InputState>,
    streamlabs_token: Entity<InputState>,
    streamelements_token: Entity<InputState>,
    overlay_bot_name: Entity<InputState>,
    overlay_custom_css: Entity<InputState>,
    overlay_port: Entity<InputState>,
}

impl SettingsInputs {
    pub(super) fn build(window: &mut Window, cx: &mut App) -> Self {
        Self {
            name: settings_input(SettingsInput::Name, window, cx),
            twitch: settings_input(SettingsInput::Twitch, window, cx),
            kick: settings_input(SettingsInput::Kick, window, cx),
            youtube: settings_input(SettingsInput::YouTube, window, cx),
            tiktok: settings_input(SettingsInput::TikTok, window, cx),
            mention: settings_input(SettingsInput::Mention, window, cx),
            ignore: settings_input(SettingsInput::Ignore, window, cx),
            suppress: settings_input(SettingsInput::Suppress, window, cx),
            tab_mention: settings_input(SettingsInput::TabMention, window, cx),
            tab_ignore: settings_input(SettingsInput::TabIgnore, window, cx),
            tab_suppress: settings_input(SettingsInput::TabSuppress, window, cx),
            mentions_tab_name: settings_input(SettingsInput::MentionsTabName, window, cx),
            mod_name: settings_input(SettingsInput::ModName, window, cx),
            mod_icon: settings_input(SettingsInput::ModIcon, window, cx),
            mod_command: settings_input(SettingsInput::ModCommand, window, cx),
            streamlabs_token: settings_input(SettingsInput::StreamlabsToken, window, cx),
            streamelements_token: settings_input(SettingsInput::StreamElementsToken, window, cx),
            overlay_bot_name: settings_input(SettingsInput::OverlayBotName, window, cx),
            overlay_custom_css: settings_input(SettingsInput::OverlayCustomCss, window, cx),
            overlay_port: settings_input(SettingsInput::OverlayPort, window, cx),
        }
    }
}

/// Creates one settings input bound to `window`.
pub(super) fn settings_input(
    which: SettingsInput,
    window: &mut Window,
    cx: &mut App,
) -> Entity<InputState> {
    let placeholder = match which {
        SettingsInput::Name => "Tab name",
        SettingsInput::Twitch => "Twitch channel (optional)",
        SettingsInput::Kick => "Kick channel (optional)",
        SettingsInput::YouTube => "YouTube handle / URL (optional)",
        SettingsInput::TikTok => "TikTok @username / LIVE URL (optional)",
        SettingsInput::Mention => "Add a term (e.g. mods)",
        SettingsInput::Ignore | SettingsInput::Suppress => term_placeholder(TermEntryKind::Text),
        SettingsInput::TabMention => "Add a term for this tab",
        SettingsInput::TabIgnore | SettingsInput::TabSuppress => {
            term_placeholder(TermEntryKind::Text)
        }
        SettingsInput::MentionsTabName => "Mentions",
        SettingsInput::ModName => "Button name (the tooltip)",
        SettingsInput::ModIcon => "Icon — pick below or type text/emoji",
        SettingsInput::ModCommand => "/timeout 1h reason",
        SettingsInput::StreamlabsToken => "Paste Streamlabs Socket API Token",
        SettingsInput::StreamElementsToken => "Paste StreamElements JWT Token",
        SettingsInput::OverlayBotName => "Bot username (e.g. nightbot)",
        SettingsInput::OverlayCustomCss => "Optional CSS rules for OBS",
        SettingsInput::OverlayPort => "38280",
    };
    let masked = matches!(
        which,
        SettingsInput::StreamlabsToken | SettingsInput::StreamElementsToken
    );
    cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(placeholder)
            .masked(masked)
    })
}

/// The app-settings categories, shown as a sidebar of tabs in the settings panel.
/// Each maps to one section body so categories can grow without one giant scroll.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SettingsCategory {
    Account,
    Appearance,
    Themes,
    Highlights,
    ModButtons,
    Streamer,
    Overlay,
    About,
}

impl SettingsCategory {
    /// The categories, in sidebar order.
    pub(super) const ALL: [SettingsCategory; 8] = [
        SettingsCategory::Account,
        SettingsCategory::Appearance,
        SettingsCategory::Themes,
        SettingsCategory::Highlights,
        SettingsCategory::ModButtons,
        SettingsCategory::Streamer,
        SettingsCategory::Overlay,
        SettingsCategory::About,
    ];

    pub(super) fn label(self) -> &'static str {
        match self {
            SettingsCategory::Account => "Account",
            SettingsCategory::Appearance => "Appearance",
            SettingsCategory::Themes => "Themes",
            SettingsCategory::Highlights => "Highlights",
            SettingsCategory::ModButtons => "Mod Buttons",
            SettingsCategory::Streamer => "Streamer Mode",
            SettingsCategory::Overlay => "Overlay Server",
            SettingsCategory::About => "About",
        }
    }

    /// The sidebar entry's icon (the kit's bundled lucide set).
    pub(super) fn icon(self) -> IconName {
        match self {
            SettingsCategory::Account => IconName::CircleUser,
            SettingsCategory::Appearance => IconName::ALargeSmall,
            SettingsCategory::Themes => IconName::Palette,
            SettingsCategory::Highlights => IconName::Bell,
            SettingsCategory::ModButtons => IconName::TriangleAlert,
            SettingsCategory::Streamer => IconName::EyeOff,
            SettingsCategory::Overlay => IconName::Globe,
            SettingsCategory::About => IconName::Info,
        }
    }
}

/// The tab-settings categories — the same sidebar-rail layout as the app
/// settings, scoped to one tab.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TabSettingsCategory {
    Channels,
    Panels,
    Donations,
    Highlights,
    Overlay,
}

impl TabSettingsCategory {
    /// The categories, in sidebar order.
    pub(super) const ALL: [TabSettingsCategory; 5] = [
        TabSettingsCategory::Channels,
        TabSettingsCategory::Panels,
        TabSettingsCategory::Donations,
        TabSettingsCategory::Highlights,
        TabSettingsCategory::Overlay,
    ];

    pub(super) fn label(self) -> &'static str {
        match self {
            TabSettingsCategory::Channels => "Channels",
            TabSettingsCategory::Panels => "Panels",
            TabSettingsCategory::Donations => "Donations",
            TabSettingsCategory::Highlights => "Highlights",
            TabSettingsCategory::Overlay => "Overlay",
        }
    }

    /// The sidebar entry's icon (the kit's bundled lucide set).
    pub(super) fn icon(self) -> IconName {
        match self {
            TabSettingsCategory::Channels => IconName::Globe,
            TabSettingsCategory::Panels => IconName::LayoutDashboard,
            TabSettingsCategory::Donations => IconName::Heart,
            TabSettingsCategory::Highlights => IconName::Bell,
            TabSettingsCategory::Overlay => IconName::WindowMaximize,
        }
    }
}

/// Only app settings, tab configuration, login or OBS changes dirty this view.
pub(super) struct SettingsChanged;

/// Read-only copies used to build one settings frame. All writes go to the app.
pub(super) struct SettingsTab {
    id: u64,
    config: TabConfig,
}

pub(super) struct SettingsView {
    app: WeakEntity<BackseaterApp>,
    _app_subscription: Subscription,
    snapshot_dirty: bool,
    snapshot_rev: u64,
    synced_selects_rev: u64,
    panel: Panel,
    tab_id: Option<u64>,
    settings: Settings,
    tabs: Vec<SettingsTab>,
    session: Session,
    obs_running: bool,
    settings_inputs: SettingsInputs,
    _settings_mentions_name_sub: Subscription,
    /// Enter-to-submit (and the Channels page's unsaved-edit tracking) for
    /// the text inputs; see [`Self::subscribe_input_submits`].
    _settings_submit_subs: Vec<Subscription>,
    /// The Channels page shows "Saved" until one of its fields is edited again.
    channels_saved: bool,
    /// Which donation provider just saved its token (cleared when edited).
    donation_saved: Option<bks_platform::DonationProvider>,
    /// Which donation provider's inline "?" setup guide is currently expanded.
    donation_help_open: Option<bks_platform::DonationProvider>,
    /// "Reset to defaults" on Mod Buttons was clicked once and awaits the
    /// confirming second click.
    confirm_reset_mod_buttons: bool,
    /// The custom theme whose delete button was clicked once and awaits the
    /// confirming second click.
    confirm_delete_theme: Option<String>,
    /// Lazily populated on the first Appearance render so opening Settings or
    /// Tab Settings doesn't enumerate and sort every installed OS font up front.
    font_combobox: Option<Entity<FontCombobox>>,
    _settings_font_sub: Option<Subscription>,
    settings_chat_modes: Entity<SettingSelect>,
    settings_streamer: Entity<SettingSelect>,
    settings_mod_mode: Entity<SettingSelect>,
    settings_link_preview: Entity<SettingSelect>,
    _settings_select_subs: Vec<Subscription>,
    /// Lazily populated when the Themes category renders a draft or an edit
    /// starts; reused in place when switching drafts so the 12 editor entities
    /// aren't allocated up front or churned on every edit.
    theme_editor: Option<ThemeEditorState>,
    theme_draft: Option<settings::CustomTheme>,
    settings_category: SettingsCategory,
    tab_settings_category: TabSettingsCategory,
    settings_scroll: ScrollHandle,
    tab_settings_scroll: ScrollHandle,
    mod_button_platform: Option<bks_core::Platform>,
    term_add_modes:
        std::collections::HashMap<&'static str, (TermEntryKind, Vec<bks_core::Platform>)>,
    editing_mod_button: Option<usize>,
    twitch_perm_open: bool,
    twitch_perm_choice: bks_auth::twitch::ScopeChoice,
    overlay_status: crate::overlay::ServerStatus,
    /// Cached LAN IP detected once on init / settings-panel open so
    /// `overlay_server_section` doesn't run a `UdpSocket` syscall every frame.
    detected_lan_ip: Option<std::net::IpAddr>,
    overlay_copied: bool,
    overlay_color_pickers: Option<overlay::OverlayColorPickers>,
}

impl SettingsView {
    pub(super) fn new(
        app: Entity<BackseaterApp>,
        panel: Panel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings = app.read(cx).settings.clone();
        let session = app.read(cx).session.clone();
        let obs_running = app.read(cx).obs_running;
        let overlay_status = app.read(cx).overlay_server_status();
        let tabs: Vec<SettingsTab> = app
            .read(cx)
            .tabs
            .iter()
            .map(|tab| SettingsTab {
                id: tab.id,
                config: tab.config.clone(),
            })
            .collect();
        let inputs = SettingsInputs::build(window, cx);
        if let Some(name) = &settings.mentions_tab_name {
            inputs
                .mentions_tab_name
                .update(cx, |s, cx| s.set_value(name.clone(), window, cx));
        }
        let port_str = settings.overlay_server.port.to_string();
        inputs
            .overlay_port
            .update(cx, |s, cx| s.set_value(port_str, window, cx));
        let name_sub = Self::subscribe_mentions_name(&inputs.mentions_tab_name, cx);
        let submit_subs = Self::subscribe_input_submits(&inputs, window, cx);
        let (chat_modes, streamer, mod_mode, link_preview, select_subs) =
            Self::build_setting_selects(&settings, window, cx);
        let theme_draft = settings.active_custom_theme().cloned();
        let app_subscription = cx.subscribe(&app, |this, _, _: &SettingsChanged, cx| {
            this.snapshot_dirty = true;
            cx.notify();
        });
        let window_handle = window.window_handle();
        cx.observe_release(&app, move |_, _, cx| {
            let _ = window_handle.update(cx, |_, window, _| window.remove_window());
        })
        .detach();
        let tab_id = match panel {
            Panel::Tab(ix) => tabs.get(ix).map(|tab| tab.id),
            Panel::App => None,
        };
        let mut view = Self {
            app: app.downgrade(),
            _app_subscription: app_subscription,
            snapshot_dirty: false,
            snapshot_rev: 0,
            synced_selects_rev: 0,
            panel,
            tab_id,
            settings,
            session,
            tabs,
            obs_running,
            settings_inputs: inputs,
            _settings_mentions_name_sub: name_sub,
            _settings_submit_subs: submit_subs,
            channels_saved: false,
            donation_saved: None,
            donation_help_open: None,
            confirm_reset_mod_buttons: false,
            confirm_delete_theme: None,
            font_combobox: None,
            _settings_font_sub: None,
            settings_chat_modes: chat_modes,
            settings_streamer: streamer,
            settings_mod_mode: mod_mode,
            settings_link_preview: link_preview,
            _settings_select_subs: select_subs,
            theme_editor: None,
            theme_draft,
            settings_category: SettingsCategory::Account,
            tab_settings_category: TabSettingsCategory::Channels,
            settings_scroll: ScrollHandle::new(),
            tab_settings_scroll: ScrollHandle::new(),
            mod_button_platform: None,
            term_add_modes: Default::default(),
            editing_mod_button: None,
            twitch_perm_open: false,
            twitch_perm_choice: bks_auth::twitch::ScopeChoice::default(),
            overlay_status,
            detected_lan_ip: crate::overlay::detect_lan_ip(),
            overlay_copied: false,
            overlay_color_pickers: None,
        };
        if let Panel::Tab(ix) = panel {
            view.prefill_tab_settings(ix, window, cx);
            view.prefill_tab_donations(ix, window, cx);
            view.prefill_tab_overlay(ix, window, cx);
        }
        view
    }

    pub(super) fn panel(&self) -> Panel {
        self.panel
    }

    pub(super) fn set_panel(&mut self, panel: Panel, window: &mut Window, cx: &mut Context<Self>) {
        self.snapshot_dirty = true;
        self.tab_id = None;
        self.refresh_snapshot(cx);
        self.apply_panel(panel, window, cx);
    }

    /// Like [`Self::set_panel`], but refreshes from an already-borrowed
    /// [`BackseaterApp`] so [`crate::child_window::ChildWindowSlot::open_or_focus`]'s
    /// synchronous reuse callback doesn't re-enter `app.read(cx)` while `app`
    /// is leased.
    pub(super) fn set_panel_from(
        &mut self,
        panel: Panel,
        app: &BackseaterApp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.snapshot_dirty = true;
        self.tab_id = None;
        self.refresh_snapshot_from(app);
        self.apply_panel(panel, window, cx);
    }

    fn apply_panel(&mut self, panel: Panel, window: &mut Window, cx: &mut Context<Self>) {
        self.panel = panel;
        self.tab_id = match panel {
            Panel::Tab(ix) => self.tabs.get(ix).map(|tab| tab.id),
            Panel::App => None,
        };
        if let Panel::Tab(ix) = panel {
            self.tab_settings_category = TabSettingsCategory::Channels;
            self.prefill_tab_settings(ix, window, cx);
            self.prefill_tab_donations(ix, window, cx);
            self.prefill_tab_overlay(ix, window, cx);
        } else {
            self.detected_lan_ip = crate::overlay::detect_lan_ip();
            let port_str = self.settings.overlay_server.port.to_string();
            self.settings_inputs
                .overlay_port
                .update(cx, |s, cx| s.set_value(port_str, window, cx));
        }
        self.overlay_color_pickers = None;
        self.channels_saved = false;
        self.donation_saved = None;
        self.donation_help_open = None;
        self.reset_page_state();
        cx.notify();
    }

    /// Returns to a page's resting state when the shown category changes:
    /// scrolled to the top, with no half-confirmed destructive action armed.
    pub(super) fn reset_page_state(&mut self) {
        let top = gpui::point(px(0.), px(0.));
        self.settings_scroll.set_offset(top);
        self.tab_settings_scroll.set_offset(top);
        self.confirm_reset_mod_buttons = false;
        self.confirm_delete_theme = None;
        self.donation_help_open = None;
        self.overlay_copied = false;
    }

    pub(super) fn show_account(&mut self, cx: &mut Context<Self>) {
        self.settings_category = SettingsCategory::Account;
        cx.notify();
    }

    pub(super) fn show_tab_category(&mut self, cat: TabSettingsCategory, cx: &mut Context<Self>) {
        self.tab_settings_category = cat;
        self.reset_page_state();
        cx.notify();
    }

    /// Settings UI sends committed actions to the authoritative app. No window
    /// widgets or in-progress drafts are retained by the application entity.
    pub(super) fn with_app(
        &self,
        cx: &mut Context<Self>,
        action: impl FnOnce(&mut BackseaterApp, &mut Context<BackseaterApp>),
    ) {
        let _ = self.app.update(cx, action);
    }

    pub(super) fn with_tab(
        &self,
        cx: &mut Context<Self>,
        action: impl FnOnce(&mut BackseaterApp, usize, &mut Context<BackseaterApp>),
    ) {
        let Some(id) = self.tab_id else {
            return;
        };
        self.with_app(cx, |app, cx| {
            if let Some(ix) = app.tabs.iter().position(|tab| tab.id == id) {
                action(app, ix, cx);
            }
        });
    }

    pub(super) fn resolve_term_list(
        &self,
        mut list: TermList,
        app: &BackseaterApp,
    ) -> Option<TermList> {
        if let TermScope::Tab(_) = list.scope {
            let id = self.tab_id?;
            list.scope = TermScope::Tab(app.tabs.iter().position(|tab| tab.id == id)?);
        }
        Some(list)
    }

    pub(super) fn remove_term(&self, list: TermList, term: &str, cx: &mut Context<Self>) {
        self.with_app(cx, |app, cx| {
            if let Some(list) = self.resolve_term_list(list, app) {
                app.remove_term(list, term, cx);
            }
        });
    }

    pub(super) fn refresh_snapshot(&mut self, cx: &App) -> bool {
        if !self.snapshot_dirty {
            return true;
        }
        let Some(app) = self.app.upgrade() else {
            return false;
        };
        self.refresh_snapshot_from(app.read(cx))
    }

    fn refresh_snapshot_from(&mut self, app: &BackseaterApp) -> bool {
        self.snapshot_dirty = false;
        self.settings = app.settings.clone();
        self.obs_running = app.obs_running;
        self.overlay_status = app.overlay_server_status();
        self.tabs = app
            .tabs
            .iter()
            .map(|tab| SettingsTab {
                id: tab.id,
                config: tab.config.clone(),
            })
            .collect();
        if let Some(id) = self.tab_id {
            let Some(ix) = self.tabs.iter().position(|tab| tab.id == id) else {
                return false;
            };
            self.panel = Panel::Tab(ix);
        }
        self.snapshot_rev = self.snapshot_rev.wrapping_add(1);
        true
    }

    pub(super) fn active_controller(&self, cx: &App) -> Option<Controller> {
        self.app.upgrade()?.read(cx).active_controller(cx)
    }

    pub(super) fn terms(&self, list: TermList) -> &[String] {
        match (list.scope, list.kind) {
            (TermScope::Global, TermKind::Mentions) => &self.settings.custom_mentions,
            (TermScope::Global, TermKind::Ignore) => &self.settings.ignored_terms,
            (TermScope::Global, TermKind::Suppress) => &self.settings.suppressed_terms,
            (TermScope::Tab(ix), kind) => self
                .tabs
                .get(ix)
                .map(|tab| match kind {
                    TermKind::Mentions => tab.config.custom_mentions.as_slice(),
                    TermKind::Ignore => tab.config.ignored_terms.as_slice(),
                    TermKind::Suppress => tab.config.suppressed_terms.as_slice(),
                })
                .unwrap_or_default(),
        }
    }

    pub(super) fn apply_settings(&self, ix: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        let mut config = tab.config.clone();
        config.name = self
            .settings_inputs
            .name
            .read(cx)
            .value()
            .trim()
            .to_string();
        config.twitch_channel = self
            .settings_inputs
            .twitch
            .read(cx)
            .value()
            .trim()
            .to_string();
        config.kick_channel = self
            .settings_inputs
            .kick
            .read(cx)
            .value()
            .trim()
            .to_string();
        config.youtube_channel = self
            .settings_inputs
            .youtube
            .read(cx)
            .value()
            .trim()
            .to_string();
        let tiktok = self
            .settings_inputs
            .tiktok
            .read(cx)
            .value()
            .trim()
            .to_string();
        config.tiktok_channel = bks_core::normalize_tiktok_channel(&tiktok).unwrap_or(tiktok);
        self.with_tab(cx, |app, ix, cx| app.apply_settings(ix, config, cx));
    }

    pub(super) fn sync_selects(&self, window: &mut Window, cx: &mut Context<Self>) {
        let targets = [
            (
                &self.settings_chat_modes,
                settings::ChatModesPlacement::ALL
                    .iter()
                    .position(|v| *v == self.settings.chat_modes_placement)
                    .unwrap_or(0),
            ),
            (
                &self.settings_streamer,
                settings::StreamerModeChoice::ALL
                    .iter()
                    .position(|v| *v == self.settings.streamer_mode)
                    .unwrap_or(0),
            ),
            (
                &self.settings_mod_mode,
                settings::ModButtonMode::ALL
                    .iter()
                    .position(|v| *v == self.settings.mod_button_mode)
                    .unwrap_or(0),
            ),
            (
                &self.settings_link_preview,
                settings::LinkPreviewMode::ALL
                    .iter()
                    .position(|v| *v == self.settings.link_preview_mode)
                    .unwrap_or(0),
            ),
        ];
        for (state, want) in targets {
            if state.read(cx).selected_index(cx).map(|ix| ix.row) != Some(want) {
                state.update(cx, |s, cx| {
                    s.set_selected_index(Some(IndexPath::default().row(want)), window, cx)
                });
            }
        }
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.refresh_snapshot(cx) {
            window.remove_window();
            return div().into_any_element();
        }
        if matches!(self.panel, Panel::App) && self.synced_selects_rev != self.snapshot_rev {
            self.sync_selects(window, cx);
            self.synced_selects_rev = self.snapshot_rev;
        }
        match self.panel {
            Panel::App => self.app_settings_body(window, cx),
            Panel::Tab(ix) => self.tab_settings_body(ix, window, cx),
        }
    }
}

impl SettingsView {
    /// Returns the font-family dropdown, creating and populating it from the
    /// OS font list on first use (the first Appearance render).
    pub(super) fn ensure_font_combobox(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<FontCombobox> {
        if let Some(font) = &self.font_combobox {
            return font.clone();
        }
        let (font, sub) = Self::font_combobox(self.settings.font_family.as_deref(), window, cx);
        self.font_combobox = Some(font.clone());
        self._settings_font_sub = Some(sub);
        font
    }
    /// Creates a searchable font-family dropdown bound to `window`:
    /// `"Default (system)"` followed by every installed OS font (sorted), with
    /// `current` pre-selected. Invokes `on_pick` whenever the selection changes.
    pub(super) fn build_font_combobox(
        current: Option<&str>,
        on_pick: impl Fn(&mut Self, Option<String>, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<FontCombobox>, Subscription) {
        let cached = cached_font_items(cx);
        // An unknown saved font (uninstalled since) just shows no selection.
        let selected = current
            .and_then(|f| cached.iter().position(|n| n.as_ref() == f))
            .unwrap_or(0);
        let list = SearchableVec::new(cached.to_vec());
        let state = cx.new(|cx| {
            ComboboxState::new(list, vec![IndexPath::default().row(selected)], window, cx)
                .searchable(true)
        });
        let sub = cx.subscribe(&state, move |this, _, event: &ComboboxEvent<_>, cx| {
            if let ComboboxEvent::Change(values) = event {
                let family = values
                    .first()
                    .filter(|v| v.as_ref() != DEFAULT_FONT_LABEL)
                    .map(|v| v.to_string());
                on_pick(this, family, cx);
            }
        });
        (state, sub)
    }

    /// Creates the app-wide font-family dropdown bound to `window`.
    pub(super) fn font_combobox(
        current: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<FontCombobox>, Subscription) {
        Self::build_font_combobox(
            current,
            |this, family, cx| {
                this.with_app(cx, |app, cx| app.set_font_family(family, cx));
            },
            window,
            cx,
        )
    }
    /// Builds one small enum-picker dropdown ([`SettingSelect`]) bound to
    /// `window`: a non-searchable list of `labels` with `selected` pre-picked.
    /// On confirm, the picked label's index is mapped back through `on_pick`.
    pub(super) fn setting_select(
        labels: &[&'static str],
        selected: usize,
        on_pick: impl Fn(&mut Self, usize, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<SettingSelect>, Subscription) {
        let items: Vec<SharedString> = labels.iter().map(|s| SharedString::from(*s)).collect();
        let list = SearchableVec::new(items.clone());
        let state = cx.new(|cx| {
            SettingSelect::new(list, Some(IndexPath::default().row(selected)), window, cx)
                .searchable(false)
        });
        use gpui_component::select::SelectEvent;
        let sub = cx.subscribe(&state, move |this, _, event: &SelectEvent<_>, cx| {
            let SelectEvent::Confirm(value) = event;
            if let Some(value) = value
                && let Some(ix) = items.iter().position(|v| v == value)
            {
                on_pick(this, ix, cx);
            }
        });
        (state, sub)
    }
    /// Builds the settings dropdowns and subscriptions in their owning window.
    pub(super) fn build_setting_selects(
        settings: &Settings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SettingSelects {
        let cm = settings::ChatModesPlacement::ALL
            .iter()
            .position(|c| *c == settings.chat_modes_placement)
            .unwrap_or(0);
        let (chat_modes, s1) = Self::setting_select(
            settings::ChatModesPlacement::LABELS,
            cm,
            |this, ix, cx| {
                this.with_app(cx, |app, cx| {
                    app.set_chat_modes_placement(settings::ChatModesPlacement::ALL[ix], cx)
                })
            },
            window,
            cx,
        );

        let sm = settings::StreamerModeChoice::ALL
            .iter()
            .position(|c| *c == settings.streamer_mode)
            .unwrap_or(0);
        let (streamer, s2) = Self::setting_select(
            settings::StreamerModeChoice::LABELS,
            sm,
            |this, ix, cx| {
                this.with_app(cx, |app, cx| {
                    app.set_streamer_mode(settings::StreamerModeChoice::ALL[ix], cx)
                })
            },
            window,
            cx,
        );

        let mm = settings::ModButtonMode::ALL
            .iter()
            .position(|c| *c == settings.mod_button_mode)
            .unwrap_or(0);
        let (mod_mode, s3) = Self::setting_select(
            settings::ModButtonMode::LABELS,
            mm,
            |this, ix, cx| {
                this.with_app(cx, |app, cx| {
                    app.set_mod_button_mode(settings::ModButtonMode::ALL[ix], cx)
                })
            },
            window,
            cx,
        );

        let lp = settings::LinkPreviewMode::ALL
            .iter()
            .position(|c| *c == settings.link_preview_mode)
            .unwrap_or(0);
        let (link_preview, s4) = Self::setting_select(
            settings::LinkPreviewMode::LABELS,
            lp,
            |this, ix, cx| {
                this.with_app(cx, |app, cx| {
                    app.set_link_preview_mode(settings::LinkPreviewMode::ALL[ix], cx)
                })
            },
            window,
            cx,
        );

        (
            chat_modes,
            streamer,
            mod_mode,
            link_preview,
            vec![s1, s2, s3, s4],
        )
    }
    /// Builds the Themes category's window-bound inputs: the profile-name field
    /// and one [`ColorPickerState`](gpui_component::color_picker::ColorPickerState)
    /// per curated color, seeded from `draft` (or the dark base if none). Each
    /// picker's Change updates the draft's matching field live and re-applies the
    /// theme. These widgets are created lazily inside their owning settings window.
    fn build_theme_editor(
        draft: Option<&settings::CustomTheme>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ThemeEditorState {
        use gpui_component::color_picker::{ColorPickerEvent, ColorPickerState};
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Theme name"));
        // Seed values from the draft, else the dark base (matches "New theme").
        let seed = draft
            .cloned()
            .unwrap_or_else(|| default_custom_theme(true, String::new()));
        if !seed.name.is_empty() {
            let value = seed.name.clone();
            name.update(cx, |s, cx| s.set_value(value, window, cx));
        }
        let mut pickers = Vec::with_capacity(ThemeColorField::ALL.len());
        let mut subs = Vec::with_capacity(ThemeColorField::ALL.len());
        for field in ThemeColorField::ALL {
            let start = packed_to_hsla(field.get(&seed));
            let state = cx.new(|cx| ColorPickerState::new(window, cx).default_value(start));
            subs.push(
                cx.subscribe(&state, move |this, _, ev: &ColorPickerEvent, cx| {
                    let ColorPickerEvent::Change(color) = ev;
                    if let Some(color) = color {
                        this.set_theme_color(field, hsla_to_packed(*color), cx);
                    }
                }),
            );
            pickers.push(state);
        }
        ThemeEditorState {
            name,
            pickers,
            _subs: subs,
        }
    }
    /// Subscribes the Mentions-tab rename input so edits apply live (created
    /// alongside the input in its owning settings window).
    pub(super) fn subscribe_mentions_name(
        input: &Entity<InputState>,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe(input, |this, state, event: &InputEvent, cx| {
            if let InputEvent::Change = event {
                let value = state.read(cx).value().to_string();
                this.with_app(cx, |app, cx| app.set_mentions_tab_name(value, cx));
            }
        })
    }
    /// Makes Enter submit in every settings text input: the Channels fields
    /// save the tab, a term input adds its term, the mod-button editor fields
    /// add/save the button. Editing a Channels field also clears its "Saved"
    /// note. Created alongside the inputs in their owning settings window.
    pub(super) fn subscribe_input_submits(
        inputs: &SettingsInputs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Subscription> {
        #[derive(Clone, Copy)]
        enum Submit {
            Channels,
            Term(TermKind, bool),
            ModButton,
            Donation(bks_platform::DonationProvider),
            OverlayBot,
            OverlayCustomCss,
            OverlayPort,
        }
        let bindings = [
            (&inputs.name, Submit::Channels),
            (&inputs.twitch, Submit::Channels),
            (&inputs.kick, Submit::Channels),
            (&inputs.youtube, Submit::Channels),
            (&inputs.tiktok, Submit::Channels),
            (&inputs.mention, Submit::Term(TermKind::Mentions, false)),
            (&inputs.ignore, Submit::Term(TermKind::Ignore, false)),
            (&inputs.suppress, Submit::Term(TermKind::Suppress, false)),
            (&inputs.tab_mention, Submit::Term(TermKind::Mentions, true)),
            (&inputs.tab_ignore, Submit::Term(TermKind::Ignore, true)),
            (&inputs.tab_suppress, Submit::Term(TermKind::Suppress, true)),
            (&inputs.mod_name, Submit::ModButton),
            (&inputs.mod_icon, Submit::ModButton),
            (&inputs.mod_command, Submit::ModButton),
            (
                &inputs.streamlabs_token,
                Submit::Donation(bks_platform::DonationProvider::Streamlabs),
            ),
            (
                &inputs.streamelements_token,
                Submit::Donation(bks_platform::DonationProvider::StreamElements),
            ),
            (&inputs.overlay_bot_name, Submit::OverlayBot),
            (&inputs.overlay_custom_css, Submit::OverlayCustomCss),
            (&inputs.overlay_port, Submit::OverlayPort),
        ];
        bindings
            .into_iter()
            .map(|(input, submit)| {
                cx.subscribe_in(
                    input,
                    window,
                    move |this, _, event: &InputEvent, window, cx| match event {
                        InputEvent::Change => {
                            if matches!(submit, Submit::Channels) && this.channels_saved {
                                this.channels_saved = false;
                                cx.notify();
                            } else if let Submit::Donation(provider) = submit {
                                if this.donation_saved == Some(provider) {
                                    this.donation_saved = None;
                                }
                                // Re-render so Connect/Update button enablement tracks edits live.
                                cx.notify();
                            }
                        }
                        InputEvent::PressEnter { .. } => match (submit, this.panel) {
                            (Submit::Channels, Panel::Tab(ix)) => this.save_tab_channels(ix, cx),
                            (Submit::Donation(provider), Panel::Tab(_)) => {
                                this.save_donation_token(provider, window, cx)
                            }
                            (Submit::Term(kind, false), _) => {
                                this.add_term(TermList::global(kind), window, cx)
                            }
                            (Submit::Term(kind, true), Panel::Tab(ix)) => {
                                this.add_term(TermList::tab(kind, ix), window, cx)
                            }
                            (Submit::ModButton, _) => this.add_mod_button(window, cx),
                            (Submit::OverlayBot, Panel::Tab(_)) => this.add_overlay_bot(window, cx),
                            (Submit::OverlayCustomCss, Panel::Tab(_)) => {
                                this.apply_overlay_custom_css(cx)
                            }
                            (Submit::OverlayPort, Panel::App) => {
                                this.apply_overlay_port(window, cx)
                            }
                            _ => {}
                        },
                        _ => {}
                    },
                )
            })
            .collect()
    }

    /// The body of the app-settings panel: a full-height category rail on the
    /// left (its own surface, icons + labels) and the selected category's
    /// sections in an independently scrolling content pane, headed by the
    /// category name. Built fresh each render so it tracks live login/size/theme
    /// changes.
    pub(super) fn app_settings_body(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let selected = self.settings_category;
        let rail: Vec<gpui::AnyElement> = SettingsCategory::ALL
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
                        if this.settings_category != cat {
                            this.settings_category = cat;
                            this.reset_page_state();
                        }
                        cx.notify();
                    }),
                )
                .into_any_element()
            })
            .collect();

        let body = match selected {
            SettingsCategory::Account => v_flex().gap_5().child(self.account_section(cx)),
            SettingsCategory::Appearance => {
                v_flex().gap_5().child(self.appearance_section(window, cx))
            }
            SettingsCategory::Themes => v_flex().gap_5().child(self.themes_section(window, cx)),
            SettingsCategory::Highlights => v_flex()
                .gap_5()
                .child(self.term_list_section(TermList::global(TermKind::Mentions), cx))
                .child(self.mentions_tab_section(cx))
                .child(self.whispers_tab_section(cx))
                .child(self.desktop_toasts_section(cx))
                .child(self.custom_sounds_section(cx))
                .child(self.term_list_section(TermList::global(TermKind::Ignore), cx))
                .child(self.term_list_section(TermList::global(TermKind::Suppress), cx))
                .child(self.suppressed_opacity_section(cx)),
            SettingsCategory::ModButtons => v_flex().gap_5().child(self.mod_buttons_section(cx)),
            SettingsCategory::Streamer => v_flex().gap_5().child(self.streamer_section(cx)),
            SettingsCategory::Overlay => v_flex().gap_5().child(self.overlay_server_section(cx)),
            SettingsCategory::About => v_flex().gap_5().child(self.about_section(cx)),
        };

        settings_shell(
            rail,
            selected.label(),
            body.into_any_element(),
            "settings-scroll",
            &self.settings_scroll,
            cx,
        )
    }
}
