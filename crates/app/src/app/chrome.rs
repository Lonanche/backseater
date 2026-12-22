//! Window chrome rendering: custom title bar, tab strip, tab drag preview,
//! live-status chip tooltips, and status/update banners.

use gpui::prelude::*;
use gpui::{
    Context, Div, ElementId, FontWeight, MouseButton, Pixels, Point, SharedString, Stateful,
    Window, div, img, px,
};
use gpui_component::button::Button;
use gpui_component::menu::{ContextMenuExt, PopupMenuItem};
use gpui_component::tooltip::Tooltip;
use gpui_component::{ActiveTheme, IconName, Sizable, TitleBar, h_flex, v_flex};

use crate::chatview::LiveInfo;
use crate::settings_ui::card_divider;
use crate::{BackseaterApp, assets, render, settings, tabs, updater};

/// How long the pointer rests on a tab chip before its live-status tooltip shows.
pub(crate) const CHIP_TIP_SHOW_DELAY: std::time::Duration = std::time::Duration::from_millis(300);
/// Grace after the pointer leaves the chip (or tooltip) before the tooltip hides.
pub(crate) const CHIP_TIP_HIDE_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

/// How long a tab chip flashes after one of its channels goes live.
pub(crate) const TAB_FLASH_DURATION: std::time::Duration = std::time::Duration::from_millis(2400);
/// One pulse of the flash; the alpha ramps up and down each pulse.
const TAB_FLASH_PULSE: std::time::Duration = std::time::Duration::from_millis(600);
/// Repaint cadence while any chip is flashing.
pub(crate) const TAB_FLASH_TICK: std::time::Duration = std::time::Duration::from_millis(50);

/// The flash tint's current opacity for a chip whose channel went live
/// `elapsed` ago: triangle pulses fading to zero over [`TAB_FLASH_DURATION`].
pub(crate) fn chip_flash_alpha(elapsed: std::time::Duration) -> f32 {
    if elapsed >= TAB_FLASH_DURATION {
        return 0.0;
    }
    let total = TAB_FLASH_DURATION.as_secs_f32();
    let pulse = TAB_FLASH_PULSE.as_secs_f32();
    let t = elapsed.as_secs_f32();
    let phase = (t % pulse) / pulse;
    let tri = 1.0 - (phase * 2.0 - 1.0).abs();
    let fade = 1.0 - t / total;
    tri * fade
}

/// Drag payload identifying which tab (by index) is being dragged.
#[derive(Clone)]
struct DraggedTab {
    from: usize,
    label: SharedString,
    selected: bool,
}

impl Render for DraggedTab {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .px_3()
            .py_1p5()
            .gap_2()
            .items_center()
            .rounded_md()
            .bg(gpui::rgb(render::panel_bg()))
            .text_color(cx.theme().foreground)
            .border_1()
            .border_color(cx.theme().border)
            .shadow_md()
            .when(self.selected, |this| this.font_weight(FontWeight::BOLD))
            .child(self.label.clone())
            .child(
                div()
                    .px_1()
                    .text_color(cx.theme().muted_foreground)
                    .child(SharedString::from("✕")),
            )
    }
}

/// Formats an elapsed stream uptime compactly (`23m`, `1h23m`, `1d22h`).
fn format_uptime(elapsed: chrono::Duration) -> String {
    let total_mins = elapsed.num_minutes().max(0);
    let (h, m) = (total_mins / 60, total_mins % 60);
    if h == 0 {
        format!("{m}m")
    } else if h < 24 {
        format!("{h}h{m:02}m")
    } else {
        let (d, h) = (h / 24, h % 24);
        if h == 0 {
            format!("{d}d")
        } else {
            format!("{d}d{h}h")
        }
    }
}

/// One platform's snapshot for a tab tooltip.
#[derive(Clone)]
struct TipPlatform {
    platform: bks_core::Platform,
    channel: String,
    status: Option<LiveInfo>,
    viewers: Option<u64>,
}

/// A small platform logo for chrome (tooltip headers, the status bar, account
/// rows) — the real logo when the platform ships one, else its brand-colored
/// glyph, at a fixed `size`.
pub(crate) fn platform_icon(platform: bks_core::Platform, size: f32) -> gpui::AnyElement {
    match assets::platform_icon_url(platform) {
        Some(url) => {
            let (w, h) = assets::platform_icon_size(platform, size);
            img(SharedString::from(url))
                .h(px(h))
                .w(px(w))
                .flex_none()
                .into_any_element()
        }
        None => div()
            .flex_none()
            .font_weight(FontWeight::BOLD)
            .text_color(gpui::rgb(platform.color().to_u32()))
            .child(SharedString::from(assets::platform_glyph(platform)))
            .into_any_element(),
    }
}

fn live_tooltip_content(platforms: &[TipPlatform]) -> gpui::Div {
    let now = chrono::Utc::now();
    let mut col = v_flex().gap_2();
    let set: Vec<&TipPlatform> = platforms.iter().filter(|p| !p.channel.is_empty()).collect();
    if set.is_empty() {
        return col.child(SharedString::from("no channel set"));
    }
    for (idx, p) in set.into_iter().enumerate() {
        if idx > 0 {
            col = col.child(card_divider());
        }
        let live = matches!(&p.status, Some(info) if info.live);
        let url = p
            .status
            .as_ref()
            .filter(|s| s.live)
            .and_then(|s| s.link.clone())
            .unwrap_or_else(|| p.platform.channel_url(&p.channel));
        let mut header = h_flex()
            .gap_2()
            .items_center()
            .child(platform_icon(p.platform, 16.))
            .child(
                div()
                    .id(SharedString::from(format!(
                        "tip-open-{}",
                        p.platform.label()
                    )))
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::BOLD)
                    .cursor_pointer()
                    .hover(|s| s.text_color(gpui::rgb(render::link_color())))
                    .child(SharedString::from(p.channel.clone()))
                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                        cx.open_url(&url);
                    }),
            )
            .child(div().flex_1());
        if live {
            let (pill_bg, _) = render::highlight_live(true);
            header = header.child(
                h_flex()
                    .flex_none()
                    .gap_1()
                    .items_center()
                    .px_1p5()
                    .py_0p5()
                    .rounded_full()
                    .bg(gpui::rgb(pill_bg))
                    .child(
                        div()
                            .size(px(6.))
                            .rounded_full()
                            .bg(gpui::rgb(render::live_text())),
                    )
                    .child(
                        div()
                            .text_size(px(10.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(gpui::rgb(render::live_text()))
                            .child("LIVE"),
                    ),
            );
        } else {
            let last_seen = p
                .status
                .as_ref()
                .and_then(|s| s.last_stream.as_ref())
                .map(|last| {
                    let since = last.ended_at.unwrap_or(last.started_at);
                    format!("last seen {} ago", format_uptime(now - since))
                })
                .unwrap_or_else(|| "offline".to_string());
            header = header.child(
                div()
                    .flex_none()
                    .text_size(px(11.))
                    .text_color(gpui::rgb(render::offline_text()))
                    .child(SharedString::from(last_seen)),
            );
        }
        let mut section = v_flex().gap_1().child(header);
        if let Some(info) = p.status.as_ref().filter(|s| s.live) {
            let title = info.title.trim();
            if !title.is_empty() {
                section = section.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .line_clamp(2)
                        .text_size(px(12.))
                        .child(SharedString::from(title.to_string())),
                );
            }
            let mut stats: Vec<String> = Vec::new();
            if let Some(started) = info.started_at {
                stats.push(format_uptime(now - started));
            }
            if let Some(n) = p.viewers {
                stats.push(format!("{} viewers", bks_core::format_count(n)));
            }
            let game = info.game.trim();
            if !game.is_empty() {
                stats.push(game.to_string());
            }
            if !stats.is_empty() {
                section = section.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .truncate()
                        .text_size(px(11.))
                        .text_color(gpui::rgb(render::offline_text()))
                        .child(SharedString::from(stats.join(" · "))),
                );
            }
        }
        col = col.child(section);
    }
    col
}

fn chip_tooltip(platforms: Vec<TipPlatform>, cx: &mut Context<BackseaterApp>) -> impl IntoElement {
    gpui::deferred(
        div().absolute().left_0().top(gpui::relative(1.)).child(
            gpui::anchored().snap_to_window_with_margin(px(4.)).child(
                div()
                    .id("chip-tip")
                    .occlude()
                    .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                        this.chip_tip_hovered = *hovered;
                        if !*hovered {
                            this.schedule_chip_tip_hide(cx);
                        }
                    }))
                    .mt_1()
                    .px_3()
                    .py_2()
                    .min_w(px(240.))
                    .max_w(px(380.))
                    .rounded_lg()
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().popover)
                    .text_color(cx.theme().popover_foreground)
                    .text_size(px(13.))
                    .shadow_lg()
                    .child(live_tooltip_content(&platforms)),
            ),
        ),
    )
    .with_priority(1)
}

impl BackseaterApp {
    pub(crate) fn streamer_banner(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let label = if self.settings.streamer_mode == settings::StreamerModeChoice::Auto {
            "Streamer mode is on — streaming software detected"
        } else {
            "Streamer mode is on — enabled manually"
        };
        h_flex()
            .w_full()
            .px_3()
            .py_1()
            .gap_2()
            .items_center()
            .bg(cx.theme().warning.opacity(0.12))
            .border_l_2()
            .border_color(cx.theme().warning)
            .text_size(px(13.))
            .child(SharedString::from("🕶"))
            .child(div().flex_1().min_w_0().child(SharedString::from(label)))
            .child(
                Button::new("streamer-banner-off")
                    .label("Turn off")
                    .outline()
                    .xsmall()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_streamer_mode(settings::StreamerModeChoice::Off, cx);
                    })),
            )
            .child(
                div()
                    .id("streamer-banner-dismiss")
                    .px_1()
                    .rounded_md()
                    .cursor_pointer()
                    .text_color(cx.theme().muted_foreground)
                    .hover(|s| s.bg(cx.theme().secondary))
                    .child(SharedString::from("✕"))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.streamer_banner_dismissed = true;
                            cx.notify();
                        }),
                    ),
            )
            .into_any_element()
    }

    pub(crate) fn update_banner(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let label = format!(
            "Update {} is ready — restart to apply",
            self.update_ready.as_deref().unwrap_or_default()
        );
        h_flex()
            .w_full()
            .px_3()
            .py_1()
            .gap_2()
            .items_center()
            .bg(cx.theme().info.opacity(0.12))
            .border_l_2()
            .border_color(cx.theme().info)
            .text_size(px(13.))
            .child(SharedString::from("⭳"))
            .child(div().flex_1().min_w_0().child(SharedString::from(label)))
            .child({
                let url = updater::release_url(self.update_ready.as_deref().unwrap_or_default());
                div()
                    .id("update-whats-new")
                    .cursor_pointer()
                    .text_color(gpui::rgb(render::link_color()))
                    .hover(|s| s.underline())
                    .child(SharedString::from("What's new"))
                    .on_click(move |_, _, cx| cx.open_url(&url))
            })
            .child(
                Button::new("update-banner-restart")
                    .label("Restart")
                    .outline()
                    .xsmall()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.flush_layout_save(cx);
                        updater::restart_to_update();
                    })),
            )
            .child(
                div()
                    .id("update-banner-dismiss")
                    .px_1()
                    .rounded_md()
                    .cursor_pointer()
                    .text_color(cx.theme().muted_foreground)
                    .hover(|s| s.bg(cx.theme().secondary))
                    .child(SharedString::from("✕"))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.update_banner_dismissed = true;
                            cx.notify();
                        }),
                    ),
            )
            .into_any_element()
    }

    pub(crate) fn updated_banner(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let version = self.updated_to.clone().unwrap_or_default();
        let url = updater::release_url(&version);
        h_flex()
            .w_full()
            .px_3()
            .py_1()
            .gap_2()
            .items_center()
            .bg(cx.theme().success.opacity(0.12))
            .border_l_2()
            .border_color(cx.theme().success)
            .text_size(px(13.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(SharedString::from(format!("Updated to v{version}"))),
            )
            .child(
                div()
                    .id("updated-whats-new")
                    .cursor_pointer()
                    .text_color(gpui::rgb(render::link_color()))
                    .hover(|s| s.underline())
                    .child(SharedString::from("What's new"))
                    .on_click(move |_, _, cx| cx.open_url(&url)),
            )
            .child(
                div()
                    .id("updated-banner-dismiss")
                    .px_1()
                    .rounded_md()
                    .cursor_pointer()
                    .text_color(cx.theme().muted_foreground)
                    .hover(|s| s.bg(cx.theme().secondary))
                    .child(SharedString::from("✕"))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.updated_to = None;
                            cx.notify();
                        }),
                    ),
            )
            .into_any_element()
    }

    fn tab_chip_base(
        id: impl Into<ElementId>,
        selected: bool,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let accent = gpui::rgb(render::accent());
        h_flex()
            .id(id)
            .h_6()
            .px_2p5()
            .my_0p5()
            .mr_0p5()
            .gap_1p5()
            .items_center()
            .rounded_t_md()
            .border_b_2()
            .cursor_pointer()
            .text_size(px(13.))
            .map(|chip| {
                if selected {
                    chip.bg(accent.opacity(0.14))
                        .border_color(accent)
                        .text_color(cx.theme().foreground)
                        .font_weight(FontWeight::SEMIBOLD)
                } else {
                    chip.bg(gpui::rgb(render::tab_inactive_bg()))
                        .border_color(gpui::transparent_black())
                        .text_color(cx.theme().muted_foreground)
                        .hover(|s| {
                            s.bg(render::chrome_hover())
                                .text_color(cx.theme().foreground)
                        })
                }
            })
    }

    fn mentions_tab_chip(&self, selected: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let label = SharedString::from(
            self.settings
                .mentions_tab_name
                .clone()
                .unwrap_or_else(|| "@ Mentions".to_string()),
        );
        let unread = self.mentions_unread && !selected;
        Self::tab_chip_base("mentions-tab", selected, cx)
            .flex_none()
            .child(if unread {
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(cx.theme().foreground)
                    .child(label)
            } else {
                div().child(label)
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.mentions_tab_selected = true;
                this.whispers_tab_selected = false;
                this.mentions_unread = false;
                cx.notify();
            }))
            .context_menu({
                let app = cx.entity().downgrade();
                move |menu, _window, _cx| {
                    let for_popout = app.clone();
                    let for_close = app.clone();
                    menu.min_w(px(200.))
                        .item(
                            PopupMenuItem::new("Open in new window")
                                .icon(IconName::WindowMaximize)
                                .on_click(move |_, _, cx| {
                                    for_popout
                                        .update(cx, |this, cx| this.pop_out_mentions(cx))
                                        .ok();
                                }),
                        )
                        .separator()
                        .item(
                            PopupMenuItem::new("Close tab")
                                .icon(IconName::Close)
                                .on_click(move |_, _, cx| {
                                    for_close
                                        .update(cx, |this, cx| this.close_mentions_tab(cx))
                                        .ok();
                                }),
                        )
                }
            })
    }

    pub(crate) fn mentions_tab_body(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let font_size = self.settings.font_size;
        let body = self
            .mentions_feed
            .render(&self.mention_store, font_size, cx);
        v_flex()
            .size_full()
            .min_h_0()
            .bg(gpui::rgb(render::chat_bg()))
            .child(body)
            .into_any_element()
    }

    fn whispers_tab_chip(&self, selected: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let label = SharedString::from("✉ Whispers");
        let unread = self.whispers_unread && !selected;
        Self::tab_chip_base("whispers-tab", selected, cx)
            .flex_none()
            .child(if unread {
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(cx.theme().foreground)
                    .child(label)
            } else {
                div().child(label)
            })
            .on_click(cx.listener(|this, _, window, cx| {
                this.whispers_tab_selected = true;
                this.mentions_tab_selected = false;
                this.whispers_unread = false;
                let view = this.whisper_view.clone();
                view.update(cx, |v, cx| v.focus_composer(window, cx));
                cx.notify();
            }))
            .context_menu({
                let app = cx.entity().downgrade();
                move |menu, _window, _cx| {
                    let for_close = app.clone();
                    menu.min_w(px(180.)).item(
                        PopupMenuItem::new("Close tab")
                            .icon(IconName::Close)
                            .on_click(move |_, _, cx| {
                                for_close
                                    .update(cx, |this, cx| this.set_whispers_tab(false, cx))
                                    .ok();
                            }),
                    )
                }
            })
    }

    pub(crate) fn render_title_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.session.login_state();
        TitleBar::new()
            .child(
                div()
                    .flex()
                    .items_center()
                    .min_w_0()
                    .flex_shrink(1.0)
                    .overflow_hidden()
                    .truncate()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(cx.theme().muted_foreground)
                    .child(SharedString::from("Backseater")),
            )
            .child(
                h_flex()
                    .items_center()
                    .justify_end()
                    .min_w_0()
                    .flex_shrink(1.0)
                    .pr_1()
                    .gap_0p5()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(self.login_indicator(
                        bks_core::Platform::Twitch,
                        state.twitch.clone(),
                        cx,
                    ))
                    .child(self.login_indicator(bks_core::Platform::Kick, state.kick.clone(), cx))
                    .child(self.login_indicator(
                        bks_core::Platform::YouTube,
                        state.youtube.clone(),
                        cx,
                    ))
                    .child(self.titlebar_gear(cx)),
            )
    }

    fn login_indicator(
        &self,
        platform: bks_core::Platform,
        account: Option<String>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let logged_in = account.is_some();
        let icon_url = assets::platform_icon_url(platform).map(SharedString::from);
        let name = account.clone().map(SharedString::from);
        let tip = SharedString::from(match &account {
            Some(name) => format!("{}: {}", platform.label(), name),
            None => format!("Log in to {}", platform.label()),
        });

        h_flex()
            .id(("login", platform as usize))
            .h_6()
            .px_1()
            .gap_1()
            .items_center()
            .rounded_md()
            .cursor_pointer()
            .min_w_0()
            .flex_shrink(1.0)
            .hover(|s| s.bg(render::chrome_hover()))
            .when_some(icon_url, |this, url| {
                this.child(
                    img(url)
                        .id("login-icon")
                        .flex_shrink_0()
                        .h(px(15.))
                        .w(px(15.))
                        .when(!logged_in, |img| img.opacity(0.4)),
                )
            })
            .map(|this| match name {
                Some(name) => this.child(
                    div()
                        .min_w_0()
                        .max_w(px(120.))
                        .overflow_hidden()
                        .truncate()
                        .text_sm()
                        .text_color(cx.theme().foreground)
                        .child(name),
                ),
                None => this.child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(8.))
                        .text_color(cx.theme().muted_foreground)
                        .child(SharedString::from("○")),
                ),
            })
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            .on_click(cx.listener(move |this, _, _, cx| this.open_account_settings(cx)))
    }

    fn titlebar_gear(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .id("titlebar-settings")
            .h_6()
            .w_6()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .rounded_md()
            .cursor_pointer()
            .text_color(cx.theme().muted_foreground)
            .hover(|s| {
                s.bg(render::chrome_hover())
                    .text_color(cx.theme().foreground)
            })
            .child(SharedString::from("⚙"))
            .tooltip(|window, cx| Tooltip::new("Settings").build(window, cx))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.open_app_settings(cx)),
            )
    }

    pub(crate) fn tab_strip(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.active;
        let mentions_selected = self.settings.mentions_tab && self.mentions_tab_selected;
        let show_whispers = self.show_whispers_tab(cx);
        let whispers_selected = show_whispers && self.whispers_tab_selected;
        let tabs: Vec<_> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(ix, tab)| {
                let selected = ix == active && !mentions_selected && !whispers_selected;
                let label = SharedString::from(tab.config.display_name());
                let being_dragged = self.dragging == Some(ix);
                let unread = tab.unread && !selected;
                let has_channel = tab.config.has_channel();
                let split_active = tab.config.layout.contains(tabs::PanelKind::SplitChat);
                let view = tab.view.read(cx);
                let any_live = {
                    let model = view.channel().read(cx);
                    let is_live = |platform: bks_core::Platform, ch: &str| {
                        !ch.trim().is_empty()
                            && model.live_status.get(&platform).is_some_and(|s| s.live)
                    };
                    is_live(bks_core::Platform::Twitch, &tab.config.twitch_channel)
                        || is_live(bks_core::Platform::Kick, &tab.config.kick_channel)
                        || is_live(bks_core::Platform::YouTube, &tab.config.youtube_channel)
                        || is_live(bks_core::Platform::TikTok, &tab.config.tiktok_channel)
                };
                let tip_platforms = (has_channel && self.chip_tip == Some(ix)).then(|| {
                    [
                        (bks_core::Platform::Twitch, &tab.config.twitch_channel),
                        (bks_core::Platform::Kick, &tab.config.kick_channel),
                        (bks_core::Platform::YouTube, &tab.config.youtube_channel),
                        (bks_core::Platform::TikTok, &tab.config.tiktok_channel),
                    ]
                    .into_iter()
                    .map(|(platform, ch)| TipPlatform {
                        platform,
                        channel: ch.trim().to_string(),
                        status: view.live_status(platform, cx),
                        viewers: view.viewer_count(platform, cx),
                    })
                    .collect::<Vec<_>>()
                });
                let flash = tab.flash_start.and_then(|(start, platform)| {
                    let alpha = chip_flash_alpha(start.elapsed());
                    (alpha > 0.0).then(|| (alpha, platform.color().to_u32()))
                });
                Self::tab_chip_base(("tab", ix), selected, cx)
                    .relative()
                    .when_some(flash, |this, (alpha, color)| {
                        this.child(
                            div()
                                .absolute()
                                .inset_0()
                                .rounded_t_md()
                                .bg(gpui::rgb(color).opacity(alpha * 0.5)),
                        )
                    })
                    .when(has_channel, |this| {
                        this.on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                            this.chip_hover_changed(ix, *hovered, cx);
                        }))
                    })
                    .when_some(tip_platforms, |this, platforms| {
                        this.child(chip_tooltip(platforms, cx))
                    })
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|this, _, _, cx| this.dismiss_chip_tip(cx)),
                    )
                    .when(being_dragged, |this| this.opacity(0.4))
                    .when(any_live, |this| {
                        this.child(
                            div()
                                .text_size(px(10.))
                                .text_color(gpui::rgb(render::live_text()))
                                .child(SharedString::from("●")),
                        )
                    })
                    .child(if unread {
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(cx.theme().foreground)
                            .child(label.clone())
                    } else {
                        div().child(label.clone())
                    })
                    .on_drag(
                        DraggedTab {
                            from: ix,
                            label,
                            selected,
                        },
                        move |tab, _offset: Point<Pixels>, _window, cx| cx.new(|_| tab.clone()),
                    )
                    .on_drag_move(cx.listener(
                        move |this, ev: &gpui::DragMoveEvent<DraggedTab>, _window, cx| {
                            let from = this.dragging.unwrap_or_else(|| ev.drag(cx).from);
                            this.dragging = Some(from);
                            this.dismiss_chip_tip(cx);
                            if from == ix {
                                return;
                            }
                            let pos = ev.event.position;
                            let top = ev.bounds.origin.y;
                            let bottom = ev.bounds.bottom();
                            let mid = ev.bounds.origin.x + ev.bounds.size.width / 2.0;
                            let in_row = pos.y >= top && pos.y <= bottom;
                            let past = in_row
                                && if from < ix {
                                    pos.x >= mid
                                } else {
                                    pos.x <= mid
                                };
                            if past {
                                this.move_tab(from, ix, cx);
                                this.dragging = Some(ix);
                            }
                        },
                    ))
                    .on_drop(cx.listener(|this, _: &DraggedTab, _window, cx| {
                        this.dragging = None;
                        this.flush_layout_save(cx);
                        cx.notify();
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.dragging = None;
                        this.dismiss_chip_tip(cx);
                        this.select_tab(ix, cx);
                    }))
                    .context_menu({
                        let app = cx.entity().downgrade();
                        move |menu, _window, _cx| {
                            let for_settings = app.clone();
                            let for_search = app.clone();
                            let for_split = app.clone();
                            let for_popout = app.clone();
                            let for_close = app.clone();
                            menu.min_w(px(200.))
                                .item(
                                    PopupMenuItem::new("Settings")
                                        .icon(IconName::Settings)
                                        .on_click(move |_, _, cx| {
                                            for_settings
                                                .update(cx, |this, cx| this.open_settings(ix, cx))
                                                .ok();
                                        }),
                                )
                                .separator()
                                .item(
                                    PopupMenuItem::new("Search (Ctrl+F)")
                                        .icon(IconName::Search)
                                        .disabled(!has_channel)
                                        .on_click(move |_, _, cx| {
                                            for_search
                                                .update(cx, |this, cx| {
                                                    let view =
                                                        this.tabs.get(ix).map(|t| t.view.clone());
                                                    if let Some(view) = view {
                                                        view.update(cx, |v, cx| v.open_search(cx));
                                                    }
                                                })
                                                .ok();
                                        }),
                                )
                                .separator()
                                .item(
                                    PopupMenuItem::new(if split_active {
                                        "Close split chat"
                                    } else {
                                        "Split chat"
                                    })
                                    .icon(IconName::PanelRight)
                                    .disabled(!has_channel)
                                    .on_click(
                                        move |_, _, cx| {
                                            for_split
                                                .update(cx, |this, cx| {
                                                    this.toggle_split_chat(ix, cx)
                                                })
                                                .ok();
                                        },
                                    ),
                                )
                                .separator()
                                .item(
                                    PopupMenuItem::new("Open in new window")
                                        .icon(IconName::WindowMaximize)
                                        .disabled(!has_channel)
                                        .on_click(move |_, _, cx| {
                                            for_popout
                                                .update(cx, |this, cx| this.pop_out_tab(ix, cx))
                                                .ok();
                                        }),
                                )
                                .separator()
                                .item({
                                    let for_overlay_cfg = app.clone();
                                    PopupMenuItem::new("Overlay settings")
                                        .icon(IconName::Settings2)
                                        .on_click(move |_, _, cx| {
                                            for_overlay_cfg
                                                .update(cx, |this, cx| {
                                                    this.open_tab_overlay(ix, cx);
                                                })
                                                .ok();
                                        })
                                })
                                .separator()
                                .item(
                                    PopupMenuItem::new("Close tab")
                                        .icon(IconName::Close)
                                        .on_click(move |_, window, cx| {
                                            for_close
                                                .update(cx, |this, cx| {
                                                    this.confirm_close_tab(ix, window, cx)
                                                })
                                                .ok();
                                        }),
                                )
                        }
                    })
            })
            .collect();

        let bg = gpui::rgb(render::tab_bar_bg());
        h_flex().w_full().px_1().bg(bg).items_start().child(
            h_flex()
                .flex_1()
                .min_w_0()
                .flex_wrap()
                .items_start()
                .when(self.settings.mentions_tab, |this| {
                    this.child(self.mentions_tab_chip(mentions_selected, cx))
                })
                .when(show_whispers, |this| {
                    this.child(self.whispers_tab_chip(whispers_selected, cx))
                })
                .children(tabs.into_iter().map(|t| t.flex_none()))
                .child(
                    h_flex()
                        .id("add-tab")
                        .flex_none()
                        .h_6()
                        .my_0p5()
                        .px_2p5()
                        .items_center()
                        .rounded_md()
                        .cursor_pointer()
                        .text_color(cx.theme().muted_foreground)
                        .hover(|s| {
                            s.bg(render::chrome_hover())
                                .text_color(cx.theme().foreground)
                        })
                        .child(SharedString::from("+"))
                        .tooltip(|window, cx| Tooltip::new("New tab (Ctrl+T)").build(window, cx))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, window, cx| this.add_tab(window, cx)),
                        ),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flash_alpha_pulses_then_ends() {
        use std::time::Duration;
        assert!(chip_flash_alpha(Duration::ZERO) < 0.05);
        let peak = chip_flash_alpha(TAB_FLASH_PULSE / 2);
        assert!(peak > 0.7, "peak was {peak}");
        let mid = chip_flash_alpha(TAB_FLASH_PULSE + TAB_FLASH_PULSE / 2);
        assert!(mid > 0.0 && mid < peak, "mid was {mid}");
        assert_eq!(chip_flash_alpha(TAB_FLASH_DURATION), 0.0);
        assert_eq!(
            chip_flash_alpha(TAB_FLASH_DURATION + Duration::from_secs(1)),
            0.0
        );
    }

    #[test]
    fn uptime_formats_compactly() {
        use chrono::Duration;
        assert_eq!(format_uptime(Duration::minutes(0)), "0m");
        assert_eq!(format_uptime(Duration::minutes(23)), "23m");
        assert_eq!(format_uptime(Duration::minutes(59)), "59m");
        assert_eq!(format_uptime(Duration::minutes(60)), "1h00m");
        assert_eq!(format_uptime(Duration::minutes(83)), "1h23m");
        assert_eq!(
            format_uptime(Duration::hours(2) + Duration::minutes(5)),
            "2h05m"
        );
        assert_eq!(
            format_uptime(Duration::hours(23) + Duration::minutes(59)),
            "23h59m"
        );
        assert_eq!(format_uptime(Duration::hours(24)), "1d");
        assert_eq!(format_uptime(Duration::hours(46)), "1d22h");
        assert_eq!(format_uptime(Duration::hours(48)), "2d");
        assert_eq!(format_uptime(Duration::hours(76)), "3d4h");
        assert_eq!(format_uptime(Duration::days(30)), "30d");
        assert_eq!(format_uptime(Duration::seconds(90)), "1m");
        assert_eq!(format_uptime(Duration::minutes(-5)), "0m");
    }
}
