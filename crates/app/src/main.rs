//! Backseater — the GPUI desktop app: a tabbed, merged Twitch + Kick chat client.
//!
//! The window has a tab strip on top; each tab has its own view of channel feeds
//! and send targets. Login is app-wide and shared by all tabs. Right-click a tab
//! for settings (name + channels). Tabs are saved to
//! `<config>/backseater/tabs.json` and restored on launch.

// Release builds are GUI-subsystem so Windows doesn't spawn a console window;
// debug builds keep it. Logs also go to a file (see `init_logging`).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod animated_img;
mod app;
mod assets;
mod bridge;
mod channel_store;
mod chatview;
mod child_window;
mod commands;
mod controller;
mod donations;
mod emote_cache;
mod http_client;
mod image_cache;
mod mentions;
mod overlay;
mod popout;
mod preview;
mod render;
mod search;
mod selectable;
mod session;
mod settings;
mod settings_ui;
mod sound;
mod source_hub;
mod stale_hover;
mod storage;
mod streamer_mode;
mod tabs;
mod thread;
mod toast;
mod updater;
mod usercard;
mod viewerlist;
mod whispers;
mod window_state;

use std::sync::Arc;

// Re-exported for `settings_ui` (which imports `super::*`).
#[allow(unused_imports)]
use bks_platform::EventKind;
#[allow(unused_imports)]
use gpui::prelude::*;
#[allow(unused_imports)]
use gpui::{
    AnyWindowHandle, App, Context, Div, ElementId, Entity, FontWeight, MouseButton, Pixels, Point,
    SharedString, Size, Stateful, Subscription, Task, WeakEntity, Window, div, img, px,
};
#[allow(unused_imports)]
use gpui_component::button::{Button, ButtonVariants};
#[allow(unused_imports)]
use gpui_component::menu::{ContextMenuExt, PopupMenuItem};
#[allow(unused_imports)]
use gpui_component::tooltip::Tooltip;
#[allow(unused_imports)]
use gpui_component::{ActiveTheme, IconName, Root, Sizable, TitleBar, WindowExt, h_flex, v_flex};

#[allow(unused_imports)]
use app::TimestampSurface;
#[allow(unused_imports)]
use app::chrome::platform_icon;
#[allow(unused_imports)]
use app::theme::{apply_font, apply_theme, custom_colors};
use app::{PopoutEntry, TabEntry, mention_matcher, next_tab_id};
#[allow(unused_imports)]
use chatview::{ChatView, LiveInfo};
#[allow(unused_imports)]
use controller::Controller;
use mentions::MentionStore;
use session::Session;
use settings::Settings;
#[allow(unused_imports)]
use settings_ui::{Panel, SettingsView, TermKind, TermList, TermScope, card_divider};
use tabs::TabConfig;

/// Keep at most this many rows in memory.
pub(crate) const MAX_ROWS: usize = 1000;
/// Keep at most this many events in the events panel's retained buffer.
pub(crate) const MAX_EVENTS: usize = 1000;
/// Selection ordinals are derived from `row_index * ORDINAL_STRIDE` so they are
/// globally stable while staying monotonic in document order.
pub(crate) const ORDINAL_STRIDE: usize = 1 << 16;
/// Width (px) reserved on the right of a scrolling panel for the overlay scrollbar.
pub(crate) const SCROLLBAR_WIDTH: f32 = 20.0;
/// How many of a chatter's recent messages the usercard lists.
pub(crate) const USERCARD_MESSAGES: usize = 10;
/// Emotes per row in the (virtualized) emote picker grid.
pub(crate) const PICKER_COLUMNS: usize = 8;
/// Height (px) of the scrollable emote-picker grid below the search box.
pub(crate) const PICKER_GRID_HEIGHT: f32 = 132.0;

pub(crate) struct BackseaterApp {
    pub(crate) session: Session,
    pub(crate) tabs: Vec<TabEntry>,
    pub(crate) active: usize,
    /// Index of the tab currently being dragged, while a reorder drag is live.
    pub(crate) dragging: Option<usize>,
    /// The tab whose hand-rolled live-status tooltip is showing.
    pub(crate) chip_tip: Option<usize>,
    /// The chip the pointer is currently over (drives tooltip show/hide).
    pub(crate) chip_hovered: Option<usize>,
    /// Whether the pointer is over the tooltip panel itself.
    pub(crate) chip_tip_hovered: bool,
    /// Bumped on explicit dismissal to invalidate in-flight show timers.
    pub(crate) chip_tip_gen: u64,
    /// App-wide UI preferences.
    pub(crate) settings: Settings,
    #[cfg(test)]
    pub(crate) persistence_enabled: bool,
    /// The open settings child window, if any.
    pub(crate) settings_window: child_window::ChildWindowSlot<SettingsView, Panel>,
    /// The main window, where tabs live.
    pub(crate) main_window: AnyWindowHandle,
    /// Fallback focus target for the window root.
    pub(crate) focus_handle: gpui::FocusHandle,
    /// Open popped-out mirror windows (retitle on tab rename, filter fan-out,
    /// and clean close on main window shutdown).
    pub(crate) popouts: Vec<PopoutEntry>,
    /// The popped-out global Mentions window, if open (single-instance).
    pub(crate) mentions_window: child_window::ChildWindowSlot<popout::MentionsWindow>,
    /// Watches the session so the account UI re-renders when login changes.
    pub(crate) _login_watch: Task<()>,
    pub(crate) _block_watch: Task<()>,
    /// Whether a broadcast app (OBS etc.) was running at the last poll.
    pub(crate) obs_running: bool,
    pub(crate) _obs_watch: Task<()>,
    /// Whether the "streamer mode is on" banner was ✕-dismissed.
    pub(crate) streamer_banner_dismissed: bool,
    /// Version of an update downloaded and ready to apply.
    pub(crate) update_ready: Option<String>,
    pub(crate) update_banner_dismissed: bool,
    /// Version this launch was updated to (one-time banner).
    pub(crate) updated_to: Option<String>,
    pub(crate) _update_watch: Task<()>,
    /// Memoized main window title ("Backseater - {active tab}").
    pub(crate) window_title: String,
    /// The shared all-tabs mention feed every tab pushes into.
    pub(crate) mention_store: Entity<MentionStore>,
    pub(crate) mentions_tab_selected: bool,
    pub(crate) mentions_feed: mentions::FeedList,
    pub(crate) mentions_unread: bool,
    /// Session-only in-memory store & view for Twitch whispers.
    pub(crate) whisper_store: Entity<whispers::WhisperStore>,
    pub(crate) whisper_view: Entity<whispers::WhisperTabView>,
    pub(crate) whispers_tab_selected: bool,
    pub(crate) whispers_unread: bool,
    pub(crate) _whisper_task: Task<()>,
    pub(crate) _whisper_sub: Subscription,
    /// Debounced persistence task for live panel-layout drags.
    pub(crate) layout_save_task: Option<Task<()>>,
    /// Whether a chip-flash tick timer is currently scheduled.
    pub(crate) tab_flash_armed: bool,
    pub(crate) _mention_subs: Vec<Subscription>,
    /// Shared per-tab overlay fan-out hub and local HTTP+WS server controller.
    pub(crate) overlay_hub: Arc<overlay::OverlayHub>,
    pub(crate) overlay_server: overlay::OverlayServerManager,
    pub(crate) overlay_status_tx: smol::channel::Sender<()>,
    pub(crate) _overlay_status_watch: Task<()>,
}

impl gpui::EventEmitter<settings_ui::SettingsChanged> for BackseaterApp {}

impl BackseaterApp {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let initial_block_gen = session::twitch_block_generation();
        let session = Session::new(
            bridge::runtime().handle().clone(),
            bks_auth::twitch::client_id(),
        );

        let settings = Settings::load();
        bks_emotes::set_paints_enabled(settings.show_7tv_paints);
        settings.apply_runtime();
        apply_theme(&settings, window, cx);
        apply_font(settings.font_family.as_deref(), cx);

        cx.observe_window_bounds(window, |_, window, cx| {
            window_state::main_changed(window.window_bounds(), cx);
        })
        .detach();

        let obs_running = streamer_mode::broadcast_software_running();
        let streamer_active = match settings.streamer_mode {
            settings::StreamerModeChoice::On => true,
            settings::StreamerModeChoice::Off => false,
            settings::StreamerModeChoice::Auto => obs_running,
        };
        streamer_mode::set_active(streamer_active);
        if streamer_active {
            tracing::info!("streamer mode enabled at launch");
        }

        let state = session.login_state();
        let global_mention_terms: Vec<String> = state
            .twitch
            .into_iter()
            .chain(state.kick)
            .chain(state.youtube)
            .chain(settings.custom_mentions.iter().cloned())
            .collect();

        let mention_store = cx.new(|_| MentionStore::default());
        let _mention_subs = vec![
            cx.subscribe(&mention_store, |this, _, ev: &mentions::ActivateTab, cx| {
                let Some(ix) = this.tabs.iter().position(|t| t.id == ev.tab_id) else {
                    return;
                };
                this.select_tab(ix, cx);
                let view = this.tabs[ix].view.clone();
                let platform = ev.platform;
                let msg_id = ev.msg_id.clone();
                view.update(cx, |view, cx| {
                    view.jump_to_message(platform, &msg_id, cx);
                });
            }),
            cx.observe(&mention_store, |this, _, cx| {
                if !(this.settings.mentions_tab && this.mentions_tab_selected) {
                    this.mentions_unread = true;
                }
                cx.notify();
            }),
        ];

        let tabs: Vec<TabEntry> = tabs::load()
            .into_iter()
            .map(|config| {
                let mentions = mention_matcher(
                    global_mention_terms
                        .iter()
                        .cloned()
                        .chain(config.custom_mentions.iter().cloned()),
                    &settings.muted_mentions,
                );
                let ignore = bks_core::IgnoreList::new(config.ignored_terms.iter().cloned());
                let suppress = bks_core::SuppressList::new(
                    settings
                        .suppressed_terms
                        .iter()
                        .chain(config.suppressed_terms.iter())
                        .cloned(),
                );
                Self::make_tab(
                    &session,
                    config,
                    settings.font_size,
                    mentions,
                    ignore,
                    suppress,
                    next_tab_id(),
                    &mention_store,
                    window,
                    cx,
                )
            })
            .collect();
        let active = tabs::load_active(tabs.len());

        let mut rx = session.subscribe();
        let _login_watch = cx.spawn(async move |weak, cx| {
            while rx.changed().await.is_ok() {
                let ok = weak.update(cx, |this, cx| {
                    this.refresh_mentions(cx);
                    if !this.show_whispers_tab(cx) {
                        this.whispers_tab_selected = false;
                    }
                    cx.emit(settings_ui::SettingsChanged);
                    this.for_each_view(cx, |view, cx| view.refresh_personal_emotes(cx));
                    cx.notify();
                });
                if ok.is_err() {
                    break;
                }
            }
        });

        let mut block_rx = session::subscribe_twitch_blocks();
        let block_already_advanced = *block_rx.borrow() != initial_block_gen
            || session::twitch_block_generation() != initial_block_gen;
        let _block_watch = cx.spawn(async move |weak, cx| {
            if block_already_advanced
                && weak
                    .update(cx, |this, cx| {
                        this.remeasure_tabs(cx);
                        cx.notify();
                    })
                    .is_err()
            {
                return;
            }
            while block_rx.changed().await.is_ok() {
                let ok = weak.update(cx, |this, cx| {
                    this.remeasure_tabs(cx);
                    cx.notify();
                });
                if ok.is_err() {
                    break;
                }
            }
        });

        let _obs_watch = cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(streamer_mode::POLL_INTERVAL)
                    .await;
                let running = cx
                    .background_executor()
                    .spawn(async { streamer_mode::broadcast_software_running() })
                    .await;
                tracing::debug!("broadcast-software poll: running={running}");
                let ok = weak.update(cx, |this, cx| this.set_obs_running(running, cx));
                if ok.is_err() {
                    break;
                }
            }
        });

        updater::set_beta_updates(settings.beta_updates);
        let _update_watch = Self::spawn_update_watch(cx);

        if let Some(tab) = tabs.get(active) {
            tab.view.update(cx, |v, cx| v.focus_composer(window, cx));
        }

        let whisper_store = cx.new(|_| whispers::WhisperStore::default());
        let whisper_view = cx.new(|cx| {
            whispers::WhisperTabView::new(session.clone(), whisper_store.clone(), window, cx)
        });
        let _whisper_sub = cx.observe(&whisper_store, |_, _, cx| cx.notify());
        let whisper_rx = whispers::start_bridge(session.clone());
        let _whisper_task = cx.spawn(async move |weak, cx| {
            while let Ok(ev) = whisper_rx.recv().await {
                let ok = weak.update(cx, |this, cx| {
                    this.handle_whisper_feed_event(ev, cx);
                });
                if ok.is_err() {
                    break;
                }
            }
        });

        let overlay_hub = Arc::new(overlay::OverlayHub::new());
        let overlay_server = overlay::OverlayServerManager::new();
        let (overlay_status_tx, overlay_status_rx) = smol::channel::bounded::<()>(8);
        let _overlay_status_watch = cx.spawn(async move |weak, cx| {
            while overlay_status_rx.recv().await.is_ok() {
                let ok = weak.update(cx, |_, cx| {
                    cx.emit(settings_ui::SettingsChanged);
                    cx.notify();
                });
                if ok.is_err() {
                    break;
                }
            }
        });

        let mut app = Self {
            session,
            tabs,
            active,
            dragging: None,
            chip_tip: None,
            chip_hovered: None,
            chip_tip_hovered: false,
            chip_tip_gen: 0,
            settings,
            #[cfg(test)]
            persistence_enabled: true,
            settings_window: child_window::ChildWindowSlot::default(),
            main_window: window.window_handle(),
            focus_handle: cx.focus_handle(),
            popouts: Vec::new(),
            mentions_window: child_window::ChildWindowSlot::default(),
            _login_watch,
            _block_watch,
            obs_running,
            _obs_watch,
            streamer_banner_dismissed: false,
            update_ready: None,
            update_banner_dismissed: false,
            updated_to: updater::just_updated_to(),
            _update_watch,
            window_title: String::new(),
            mention_store,
            mentions_tab_selected: false,
            mentions_feed: mentions::FeedList::default(),
            mentions_unread: false,
            whisper_store,
            whisper_view,
            whispers_tab_selected: false,
            whispers_unread: false,
            _whisper_task,
            _whisper_sub,
            layout_save_task: None,
            tab_flash_armed: false,
            _mention_subs,
            overlay_hub,
            overlay_server,
            overlay_status_tx,
            _overlay_status_watch,
        };
        app.init_restored_overlays(cx);
        app
    }
}

impl Render for BackseaterApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        stale_hover::clear(window, cx);

        let mentions_tab = self.settings.mentions_tab && self.mentions_tab_selected;
        let whispers_tab =
            !mentions_tab && self.show_whispers_tab(cx) && self.whispers_tab_selected;
        let title = if mentions_tab {
            self.mentions_window_title()
        } else if whispers_tab {
            "Backseater - Whispers".to_string()
        } else {
            match self.tabs.get(self.active) {
                Some(tab) => format!("Backseater - {}", tab.config.display_name()),
                None => "Backseater".to_string(),
            }
        };
        if title != self.window_title {
            window.set_window_title(&title);
            self.window_title = title;
        }

        let content: gpui::AnyElement = if mentions_tab {
            self.mentions_tab_body(cx)
        } else if whispers_tab {
            self.whisper_view.clone().into_any_element()
        } else if let Some(tab) = self.tabs.get(self.active) {
            tab.view.clone().into_any_element()
        } else {
            div().into_any_element()
        };

        if window.focused(cx).is_none() {
            self.focus_handle.focus(window, cx);
        }

        v_flex()
            .size_full()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, window, cx| {
                if this.handle_tab_shortcut(&ev.keystroke, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .bg(cx.theme().background)
            .child(self.render_title_bar(cx))
            .child(self.tab_strip(cx))
            .when(
                streamer_mode::is_active() && !self.streamer_banner_dismissed,
                |el| el.child(self.streamer_banner(cx)),
            )
            .when(
                self.update_ready.is_some() && !self.update_banner_dismissed,
                |el| el.child(self.update_banner(cx)),
            )
            .when(self.updated_to.is_some(), |el| {
                el.child(self.updated_banner(cx))
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(content),
            )
    }
}

/// Logs to `<cache>/backseater-cache/backseater.log` (overwritten each launch)
/// and to the console.
fn init_logging() {
    use tracing_subscriber::fmt::writer::MakeWriterExt as _;

    #[cfg(all(windows, not(debug_assertions)))]
    unsafe {
        use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        if std::env::var_os("BKS_DEBUG").is_some() {
            "info,backseater=debug,bks_auth=debug,bks_emotes=debug,bks_kick=debug,\
             bks_preview=debug,bks_tiktok=debug,bks_twitch=debug,bks_youtube=debug"
                .into()
        } else {
            "info".into()
        }
    });
    let file = storage::log_file_path()
        .and_then(|path| Ok(std::fs::File::create(path)?))
        .ok();
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false);
    match file {
        Some(file) => builder
            .with_writer(std::io::stderr.and(std::sync::Mutex::new(file)))
            .init(),
        None => builder.init(),
    }
}

fn main() {
    updater::startup();
    init_logging();

    let app = gpui_platform::application().with_assets(assets::Assets);

    app.run(|cx: &mut App| {
        gpui_component::init(cx);
        gpui_component::Theme::change(gpui_component::ThemeMode::Dark, None, cx);
        gpui_component::Theme::set_scrollbar_mode(
            gpui_component::scroll::ScrollbarMode::Scrolling,
            cx,
        );

        let http = http_client::AppHttpClient::user_agent("backseater/0.1")
            .expect("failed to build http client");
        cx.set_http_client(Arc::new(http));

        cx.activate(true);

        cx.spawn(async move |cx| {
            let options = cx.update(window_state::main_window_options);
            let app_weak = std::rc::Rc::new(std::cell::RefCell::new(None));
            let app_weak_slot = app_weak.clone();
            let handle = cx
                .open_window(options, move |window, cx| {
                    let scale = if window.scale_factor() > 1.25 { 2 } else { 1 };
                    bks_core::set_preferred_scale(scale);
                    let app = cx.new(|cx| BackseaterApp::new(window, cx));
                    *app_weak_slot.borrow_mut() = Some(app.downgrade());
                    cx.new(|cx| Root::new(app, window, cx).bg(cx.theme().background))
                })
                .await
                .expect("failed to open window");
            let app_weak = app_weak.borrow_mut().take();
            let main_id = gpui::AnyWindowHandle::from(handle).window_id();
            cx.update(|cx| {
                cx.on_window_closed(move |cx, id| {
                    window_state::flush();
                    if id == main_id {
                        if let Some(app) = app_weak.as_ref().and_then(WeakEntity::upgrade) {
                            app.update(cx, |app, cx| {
                                app.flush_layout_save(cx);
                                app.close_child_windows(cx);
                            });
                        }
                        toast::shutdown();
                        sound::shutdown();
                        storage::flush_all();
                        cx.quit();
                    }
                })
                .detach();
            });
        })
        .detach();
    });
}

#[cfg(test)]
mod tests {
    /// The scope lists live in two crates — bks-auth defines what a login tier
    /// requests, bks-twitch defines what the EventSub feed needs — with no
    /// dependency between them. This is the tie: if `channel.moderate` grows a
    /// new required scope, this fails instead of the feed silently going dark
    /// for full-moderator logins.
    #[test]
    fn full_moderator_tier_powers_the_whole_eventsub_feed() {
        use bks_auth::twitch::{ScopeChoice, ScopePreset};
        let auth = |preset| bks_twitch::EventsubAuth {
            client_id: String::new(),
            token: String::new(),
            user_id: String::new(),
            scopes: ScopeChoice {
                preset,
                broadcaster: false,
                whispers: false,
            }
            .scopes()
            .iter()
            .map(|s| s.to_string())
            .collect(),
        };
        let full = auth(ScopePreset::FullModerator);
        assert!(
            full.wants_moderate(),
            "full tier must cover channel.moderate"
        );
        assert!(full.wants_automod());
        assert!(full.wants_suspicious());
        assert!(!auth(ScopePreset::BasicModeration).feed_available());
    }
}
