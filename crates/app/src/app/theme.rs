//! Theme and font application across GPUI kit surfaces and chat palettes.

use gpui::{App, Context, SharedString, Window, px};

use crate::{BackseaterApp, render, settings};

const SYSTEM_FONT_FAMILY: &str = ".SystemUIFont";

/// Maps a saved [`CustomTheme`](settings::CustomTheme) profile to the render
/// crate's [`CustomColors`](render::CustomColors) so a full palette can be built.
pub(crate) fn custom_colors(t: &settings::CustomTheme) -> render::CustomColors {
    render::CustomColors {
        base_dark: t.base_dark,
        chat_bg: t.chat_bg,
        default_name: t.default_name,
        first_message: t.first_message,
        // A theme saved before the highlighted-row color existed deserializes to
        // None; seed it from the base default (a real pick of pure black is
        // Some(0), so it's preserved rather than treated as unset).
        highlighted: t
            .highlighted
            .unwrap_or_else(|| render::CustomColors::from_base(t.base_dark).highlighted),
        event: t.event,
        streak: t.streak,
        live: t.live,
        offline: t.offline,
        mention: t.mention,
        link: t.link,
        error: t.error,
    }
}

/// Whether the app's chrome should be in dark mode for these settings (a custom
/// theme reports its own base; a built-in reports itself).
fn theme_is_dark(settings: &settings::Settings) -> bool {
    settings
        .active_custom_theme()
        .map_or(settings.theme.is_dark(), |t| t.base_dark)
}

/// Applies the settings' [`ThemeChoice`](settings::ThemeChoice) to the whole app:
/// switches the gpui-component kit dark/light mode (needs a window) then applies
/// the coordinated surface colors + chat-log palette.
pub(crate) fn apply_theme(settings: &settings::Settings, window: &mut Window, cx: &mut App) {
    let mode = if theme_is_dark(settings) {
        gpui_component::ThemeMode::Dark
    } else {
        gpui_component::ThemeMode::Light
    };
    gpui_component::Theme::change(mode, Some(window), cx);
    apply_theme_surfaces(settings, cx);
}

/// The window-free half of [`apply_theme`]: mirrors the theme into the flag
/// `render` reads, installs/clears any custom palette, and overrides the kit's
/// surface colors to match.
pub(crate) fn apply_theme_surfaces(settings: &settings::Settings, cx: &mut App) {
    let custom = settings.active_custom_theme();
    render::set_theme(
        theme_is_dark(settings),
        custom.map(|t| render::Palette::from_custom(custom_colors(t))),
    );

    let hsla = |packed: u32| -> gpui::Hsla { gpui::rgb(packed).into() };
    let panel = hsla(render::panel_bg());
    let bar = hsla(render::tab_bar_bg());
    let recessed = hsla(render::tab_inactive_bg());
    let (primary, primary_hover, primary_active, primary_fg) = render::primary_colors();
    let (primary, primary_hover, primary_active, primary_fg) = (
        hsla(primary),
        hsla(primary_hover),
        hsla(primary_active),
        hsla(primary_fg),
    );
    gpui_component::Theme::update(cx, |theme| {
        theme.popover = panel;
        theme.background = bar;
        theme.secondary = recessed;
        theme.title_bar = bar;
        theme.tab_bar = bar;
        theme.tokens.popover = panel.into();
        theme.tokens.background = bar.into();
        theme.tokens.secondary = recessed.into();
        theme.tokens.title_bar = bar.into();
        theme.tokens.tab_bar = bar.into();

        theme.primary = primary;
        theme.primary_hover = primary_hover;
        theme.primary_active = primary_active;
        theme.primary_foreground = primary_fg;
        theme.button_primary = primary;
        theme.button_primary_hover = primary_hover;
        theme.button_primary_active = primary_active;
        theme.button_primary_foreground = primary_fg;
        theme.ring = primary;
        theme.switch_thumb = hsla(0xffffff);
        theme.tokens.primary = primary.into();
        theme.tokens.primary_hover = primary_hover.into();
        theme.tokens.primary_active = primary_active.into();
        theme.tokens.primary_foreground = primary_fg.into();
        theme.tokens.button_primary = primary.into();
        theme.tokens.button_primary_hover = primary_hover.into();
        theme.tokens.button_primary_active = primary_active.into();
        theme.tokens.button_primary_foreground = primary_fg.into();
        theme.tokens.ring = primary.into();
        theme.tokens.switch_thumb = hsla(0xffffff).into();

        theme.scrollbar_mode = gpui_component::scroll::ScrollbarMode::Scrolling;
    });
}

/// Applies the chosen font family to the kit theme and publishes the font's
/// vertical metrics so chat rows align images and timestamps to this font's
/// real baseline (`render::set_font_metrics`).
pub(crate) fn apply_font(family: Option<&str>, cx: &mut App) {
    let family = SharedString::from(family.unwrap_or(SYSTEM_FONT_FAMILY).to_string());
    gpui_component::Theme::update(cx, |theme| theme.font_family = family.clone());
    let text_system = cx.text_system();
    let font_id = text_system.resolve_font(&gpui::font(family));
    let em = px(1000.);
    render::set_font_metrics(
        f32::from(text_system.ascent(font_id, em)) / 1000.0,
        f32::from(text_system.descent(font_id, em)) / 1000.0,
        f32::from(text_system.cap_height(font_id, em)) / 1000.0,
    );
}

impl BackseaterApp {
    /// Switches the app color theme (dark/light/custom), persists it, and re-renders.
    pub(crate) fn set_theme(
        &mut self,
        choice: settings::ThemeChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if choice == self.settings.theme {
            return;
        }
        self.settings.theme = choice;
        self.save_settings(cx);
        self.reapply_theme(window, cx);
    }

    /// Re-applies the current theme (kit chrome + custom palette + font) and
    /// re-renders every tab's cached log.
    pub(crate) fn reapply_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        apply_theme(&self.settings, window, cx);
        // `Theme::change` re-applies the theme config, which may carry its own
        // font — re-assert the user's choice like the surface-color overrides.
        apply_font(self.settings.font_family.as_deref(), cx);
        self.for_each_view(cx, |view, cx| {
            view.refresh_log(cx);
            view.refresh_panel_styles(cx);
            cx.notify();
        });
        cx.notify();
    }

    /// Re-applies the theme colors (custom palette + kit surfaces) and refreshes
    /// every cached log. Window-free variant of [`reapply_theme`](Self::reapply_theme).
    pub(crate) fn reapply_theme_colors(&mut self, cx: &mut Context<Self>) {
        apply_theme_surfaces(&self.settings, cx);
        self.for_each_view(cx, |view, cx| {
            view.refresh_log(cx);
            view.refresh_panel_styles(cx);
            cx.notify();
        });
        cx.notify();
    }
}
