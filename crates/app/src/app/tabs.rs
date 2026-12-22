//! Tab lifecycle, view subscription wiring, popout & mentions windows, filter
//! propagation, whisper feed routing, and tab persistence on [`BackseaterApp`].

use gpui::prelude::*;
use gpui::{AnyWindowHandle, App, Context, Entity, Subscription, Window};
use gpui_component::WindowExt;

use super::chrome::{CHIP_TIP_HIDE_GRACE, CHIP_TIP_SHOW_DELAY, TAB_FLASH_DURATION, TAB_FLASH_TICK};
use super::{
    PopoutEntry, TabEntry, channel_kept, mention_matcher, next_tab_id, should_notify_go_live,
};
use crate::chatview::ChatView;
use crate::mentions::MentionStore;
use crate::session::Session;
use crate::tabs::TabConfig;
use crate::{
    BackseaterApp, bridge, chatview, child_window, donations, overlay, popout, session, settings,
    settings_ui, sound, tabs, toast, whispers,
};

impl BackseaterApp {
    /// Builds a [`TabEntry`] from an already-created `ChatView` entity and
    /// wires all 7 tab-view subscriptions in one place — shared by
    /// [`make_tab`](Self::make_tab) and [`apply_settings`](Self::apply_settings).
    fn build_tab_entry(
        id: u64,
        config: TabConfig,
        view: Entity<ChatView>,
        overlay_sink: Option<Entity<overlay::OverlaySink>>,
        cx: &mut Context<Self>,
    ) -> TabEntry {
        let _subs = Self::subscribe_tab_view(&view, id, cx);
        TabEntry {
            id,
            config,
            view,
            unread: false,
            flash_start: None,
            _subs,
            overlay_sink,
        }
    }

    /// Wires every per-tab `ChatView` event subscription for `view` (keyed on
    /// stable tab `id` so subscriptions survive tab reorders).
    fn subscribe_tab_view(
        view: &Entity<ChatView>,
        id: u64,
        cx: &mut Context<Self>,
    ) -> Vec<Subscription> {
        vec![
            Self::subscribe_tab_activity(view, id, cx),
            Self::subscribe_tab_live(view, id, cx),
            Self::subscribe_tab_activate(view, id, cx),
            Self::subscribe_tab_settings(view, id, cx),
            Self::subscribe_tab_layout(view, id, cx),
            Self::subscribe_tab_donation_settings(view, id, cx),
            Self::subscribe_tab_donation_status(view, cx),
        ]
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn make_tab(
        session: &Session,
        config: TabConfig,
        font_size: f32,
        mentions: bks_core::MentionMatcher,
        ignore: bks_core::IgnoreList,
        suppress: bks_core::SuppressList,
        id: u64,
        mention_store: &Entity<MentionStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> TabEntry {
        let view_config = config.clone();
        let session = session.clone();
        let mention_store = mention_store.clone();
        let view = cx.new(|cx| {
            ChatView::new(
                session,
                view_config,
                font_size,
                mentions,
                ignore,
                suppress,
                id,
                mention_store,
                window,
                cx,
            )
        });
        Self::build_tab_entry(id, config, view, None, cx)
    }

    fn subscribe_tab_activity(
        view: &Entity<ChatView>,
        id: u64,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe(view, move |this, _view, _ev: &chatview::TabActivity, cx| {
            let Some(ix) = this.tabs.iter().position(|t| t.id == id) else {
                return;
            };
            let active_is_real_tab = ix == this.active
                && !(this.settings.mentions_tab && this.mentions_tab_selected)
                && !(this.show_whispers_tab(cx) && this.whispers_tab_selected);
            if active_is_real_tab {
                return;
            }
            if !this.tabs[ix].unread {
                this.tabs[ix].unread = true;
                cx.notify();
            }
        })
    }

    fn subscribe_tab_activate(
        view: &Entity<ChatView>,
        id: u64,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe(
            view,
            move |this, _view, _ev: &chatview::ActivateRequested, cx| {
                let Some(ix) = this.tabs.iter().position(|t| t.id == id) else {
                    return;
                };
                this.select_tab(ix, cx);
            },
        )
    }

    fn subscribe_tab_settings(
        view: &Entity<ChatView>,
        id: u64,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe(
            view,
            move |this, _view, _ev: &chatview::SettingsRequested, cx| {
                if let Some(ix) = this.tabs.iter().position(|t| t.id == id) {
                    this.open_settings(ix, cx);
                }
            },
        )
    }

    fn subscribe_tab_layout(
        view: &Entity<ChatView>,
        id: u64,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe(
            view,
            move |this, view, _ev: &chatview::LayoutChanged, cx| {
                let Some(ix) = this.tabs.iter().position(|t| t.id == id) else {
                    return;
                };
                let (next_layout, next_primary, next_split) = {
                    let view = view.read(cx);
                    (
                        view.layout().clone(),
                        view.chat_filter(tabs::ChatPane::Primary),
                        view.chat_filter(tabs::ChatPane::Split),
                    )
                };
                let cfg = &mut this.tabs[ix].config;
                if cfg.layout == next_layout
                    && cfg.chat_filter == next_primary
                    && cfg.split_chat_filter == next_split
                {
                    return;
                }
                cfg.layout = next_layout;
                cfg.chat_filter = next_primary;
                cfg.split_chat_filter = next_split;
                this.schedule_layout_save(cx);
            },
        )
    }

    fn subscribe_tab_donation_settings(
        view: &Entity<ChatView>,
        id: u64,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe(
            view,
            move |this, _view, _ev: &chatview::DonationSettingsRequested, cx| {
                if let Some(ix) = this.tabs.iter().position(|t| t.id == id) {
                    this.open_tab_donations(ix, cx);
                }
            },
        )
    }

    fn subscribe_tab_donation_status(
        view: &Entity<ChatView>,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe(
            view,
            move |_, _view, _ev: &chatview::DonationStatusChanged, cx| {
                cx.emit(settings_ui::SettingsChanged);
                cx.notify();
            },
        )
    }

    fn subscribe_tab_live(
        view: &Entity<ChatView>,
        id: u64,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe(view, move |this, view, ev: &chatview::TabWentLive, cx| {
            let Some(ix) = this.tabs.iter().position(|t| t.id == id) else {
                return;
            };
            let channel =
                bridge::canonical_channel(ev.platform, this.tabs[ix].config.channel(ev.platform));
            let dedup_key = if channel.is_empty() {
                this.tabs[ix].config.display_name().to_lowercase()
            } else {
                channel
            };
            if should_notify_go_live(ev.platform, &dedup_key) {
                let title = view
                    .read(cx)
                    .live_title(ev.platform, cx)
                    .unwrap_or_default();
                let heading = format!("{} went live", this.tabs[ix].config.display_name());
                toast::notify(settings::ToastKind::GoLive, &heading, &title);
            }
            if !this.settings.flash_tab_on_live {
                return;
            }
            this.tabs[ix].flash_start = Some((std::time::Instant::now(), ev.platform));
            this.schedule_tab_flash_tick(cx);
            cx.notify();
        })
    }

    fn schedule_tab_flash_tick(&mut self, cx: &mut Context<Self>) {
        if self.tab_flash_armed {
            return;
        }
        self.tab_flash_armed = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TAB_FLASH_TICK).await;
            this.update(cx, |this, cx| {
                this.tab_flash_armed = false;
                let mut any = false;
                for tab in &mut this.tabs {
                    if let Some((start, _)) = tab.flash_start {
                        if start.elapsed() >= TAB_FLASH_DURATION {
                            tab.flash_start = None;
                        } else {
                            any = true;
                        }
                    }
                }
                if any {
                    this.schedule_tab_flash_tick(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // --- Filters & view fan-out ---

    pub(crate) fn tab_mentions(&self, config: &TabConfig) -> bks_core::MentionMatcher {
        let state = self.session.login_state();
        let terms = state
            .twitch
            .into_iter()
            .chain(state.kick)
            .chain(state.youtube)
            .chain(self.settings.custom_mentions.iter().cloned())
            .chain(config.custom_mentions.iter().cloned());
        mention_matcher(terms, &self.settings.muted_mentions)
    }

    pub(crate) fn effective_ignore(&self) -> bks_core::IgnoreList {
        bks_core::IgnoreList::new(self.settings.ignored_terms.iter().cloned())
    }

    pub(crate) fn tab_ignore(&self, config: &TabConfig) -> bks_core::IgnoreList {
        bks_core::IgnoreList::new(config.ignored_terms.iter().cloned())
    }

    pub(crate) fn tab_suppress(&self, config: &TabConfig) -> bks_core::SuppressList {
        bks_core::SuppressList::new(
            self.settings
                .suppressed_terms
                .iter()
                .chain(config.suppressed_terms.iter())
                .cloned(),
        )
    }

    pub(crate) fn refresh_mentions(&mut self, cx: &mut Context<Self>) {
        for tab in &self.tabs {
            let matcher = self.tab_mentions(&tab.config);
            tab.view
                .update(cx, |view, cx| view.set_mentions(matcher, cx));
        }
        self.refresh_popout_filters(cx);
    }

    pub(crate) fn refresh_ignore(&mut self, cx: &mut Context<Self>) {
        crate::settings::set_global_ignore(self.effective_ignore());
        for tab in &self.tabs {
            let ignore = self.tab_ignore(&tab.config);
            tab.view.update(cx, |view, cx| {
                view.set_ignore(ignore, cx);
                view.refresh_log(cx);
            });
        }
        self.refresh_popout_filters(cx);
    }

    pub(crate) fn refresh_suppress(&mut self, cx: &mut Context<Self>) {
        for tab in &self.tabs {
            let suppress = self.tab_suppress(&tab.config);
            tab.view.update(cx, |view, cx| {
                view.set_suppress(suppress, cx);
                view.refresh_log(cx);
            });
        }
        self.refresh_popout_filters(cx);
    }

    fn refresh_popout_filters(&mut self, cx: &mut Context<Self>) {
        self.popouts.retain(|p| p.view.upgrade().is_some());
        for pop in &self.popouts {
            let (Some(view), Some(tab)) = (
                pop.view.upgrade(),
                self.tabs.iter().find(|t| t.id == pop.tab_id),
            ) else {
                continue;
            };
            let filters = std::sync::Arc::new(chatview::TabFilters::new(
                self.tab_mentions(&tab.config),
                self.tab_ignore(&tab.config),
                self.tab_suppress(&tab.config),
            ));
            view.update(cx, |view, cx| {
                view.set_filters(filters, cx);
                view.refresh_log(cx);
            });
        }
    }

    /// Runs `f` on tab `ix`'s main-strip view and every live popout mirroring it.
    pub(crate) fn update_tab_views(
        &mut self,
        ix: usize,
        cx: &mut Context<Self>,
        f: impl Fn(&mut ChatView, &mut Context<ChatView>),
    ) {
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        let tab_id = tab.id;
        tab.view.update(cx, |view, cx| f(view, cx));
        self.popouts.retain(|p| p.view.upgrade().is_some());
        for pop in &self.popouts {
            if pop.tab_id == tab_id
                && let Some(view) = pop.view.upgrade()
            {
                view.update(cx, |view, cx| f(view, cx));
            }
        }
    }

    /// Runs `f` on every live `ChatView` — both main-window tabs and popped-out
    /// windows — pruning any closed popouts first.
    pub(crate) fn for_each_view(
        &mut self,
        cx: &mut Context<Self>,
        mut f: impl FnMut(&mut ChatView, &mut Context<ChatView>),
    ) {
        let views: Vec<Entity<ChatView>> = self.tabs.iter().map(|t| t.view.clone()).collect();
        let mut popouts = Vec::new();
        self.popouts.retain(|pop| {
            if let Some(view) = pop.view.upgrade() {
                popouts.push(view);
                true
            } else {
                false
            }
        });
        for view in views.into_iter().chain(popouts) {
            view.update(cx, |view, cx| f(view, cx));
        }
    }

    /// Re-measures every tab's, popout's, and Mentions view's log.
    pub(crate) fn remeasure_tabs(&mut self, cx: &mut Context<Self>) {
        self.mentions_feed.remeasure();
        if let Some(view) = self.mentions_window.view() {
            view.update(cx, |w, cx| w.remeasure(cx));
        }
        self.for_each_view(cx, |view, cx| view.remeasure(cx));
    }

    // --- Persistence ---

    pub(crate) fn persist(&self, cx: &mut Context<Self>) {
        if !self.persistence_enabled() {
            cx.emit(settings_ui::SettingsChanged);
            return;
        }
        let configs: Vec<TabConfig> = self.tabs.iter().map(|t| t.config.clone()).collect();
        tabs::save(&configs);
        tabs::save_active(self.active);
        cx.emit(settings_ui::SettingsChanged);
    }

    pub(crate) fn schedule_layout_save(&mut self, cx: &mut Context<Self>) {
        self.layout_save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(250))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.layout_save_task = None;
                this.persist(cx);
            });
        }));
    }

    pub(crate) fn flush_layout_save(&mut self, cx: &mut Context<Self>) {
        if self.layout_save_task.take().is_some() {
            self.persist(cx);
        }
    }

    // --- Tab CRUD & shortcuts ---

    pub(crate) fn add_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let config = TabConfig::empty();
        let mentions = self.tab_mentions(&config);
        let ignore = self.tab_ignore(&config);
        let suppress = self.tab_suppress(&config);
        let entry = Self::make_tab(
            &self.session,
            config,
            self.settings.font_size,
            mentions,
            ignore,
            suppress,
            next_tab_id(),
            &self.mention_store,
            window,
            cx,
        );
        self.tabs.push(entry);
        self.active = self.tabs.len() - 1;
        self.mentions_tab_selected = false;
        self.whispers_tab_selected = false;
        self.persist(cx);
        self.open_settings(self.active, cx);
        cx.notify();
    }

    pub(crate) fn handle_tab_shortcut(
        &mut self,
        ks: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let m = &ks.modifiers;
        if !(m.control || m.platform) || m.alt {
            return false;
        }
        let count = self.tabs.len();
        let on_pseudo = (self.settings.mentions_tab && self.mentions_tab_selected)
            || (self.show_whispers_tab(cx) && self.whispers_tab_selected);
        match ks.key.as_str() {
            "tab" if count > 0 => {
                let next = if on_pseudo {
                    self.active
                } else if m.shift {
                    (self.active + count - 1) % count
                } else {
                    (self.active + 1) % count
                };
                self.select_tab(next, cx);
            }
            _ if m.shift => return false,
            "t" => self.add_tab(window, cx),
            "," => self.open_app_settings(cx),
            "9" if count > 0 => self.select_tab(count - 1, cx),
            key => match key.parse::<usize>() {
                Ok(n @ 1..=8) if n <= count => self.select_tab(n - 1, cx),
                _ => return false,
            },
        }
        self.dismiss_chip_tip(cx);
        true
    }

    pub(crate) fn confirm_close_tab(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tabs.len() <= 1 {
            return;
        }
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        let tab_id = tab.id;
        let name = tab.config.display_name();
        let app = cx.entity();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let app = app.clone();
            alert
                .confirm()
                .title("Close tab?")
                .description(format!("Close \"{name}\"?"))
                .on_ok(move |_, _, cx| {
                    app.update(cx, |app, cx| app.close_tab_by_id(tab_id, cx));
                    true
                })
        });
    }

    fn close_tab_by_id(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(ix) = self.tabs.iter().position(|t| t.id == id) {
            self.close_tab(ix, cx);
        }
    }

    fn close_tab(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.tabs.len() <= 1 || ix >= self.tabs.len() {
            return;
        }
        let removed = self.tabs.remove(ix);
        if !removed.config.overlay.slug.is_empty() {
            self.overlay_hub.remove(&removed.config.overlay.slug);
        }
        drop(removed.overlay_sink);
        self.sync_overlay_server(cx);
        if let Some(key) = removed.config.donation_key.as_deref()
            && !self
                .tabs
                .iter()
                .any(|t| t.config.donation_key.as_deref() == Some(key))
        {
            donations::store::remove_key(key);
        }
        self.mention_store
            .update(cx, |store, cx| store.remove_tab(removed.id, cx));
        if ix < self.active {
            self.active -= 1;
        } else if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        }
        self.dragging = None;
        self.chip_tip = None;
        self.chip_hovered = None;
        self.persist(cx);
        cx.notify();
    }

    pub(crate) fn select_tab(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.tabs.len() {
            self.active = ix;
            self.mentions_tab_selected = false;
            self.whispers_tab_selected = false;
            self.tabs[ix].unread = false;
            if self.persistence_enabled() {
                tabs::save_active(self.active);
            }
            let view = self.tabs[ix].view.clone();
            let main_window = self.main_window;
            cx.defer(move |cx| {
                let _ = main_window.update(cx, |_, window, cx| {
                    view.update(cx, |v, cx| v.focus_composer(window, cx));
                });
            });
            cx.notify();
        }
    }

    pub(crate) fn chip_hover_changed(&mut self, ix: usize, hovered: bool, cx: &mut Context<Self>) {
        if hovered {
            self.chip_hovered = Some(ix);
            if self.chip_tip == Some(ix) {
                return;
            }
            let generation = self.chip_tip_gen;
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(CHIP_TIP_SHOW_DELAY).await;
                this.update(cx, |this, cx| {
                    if this.chip_tip_gen == generation && this.chip_hovered == Some(ix) {
                        this.chip_tip = Some(ix);
                        this.chip_tip_hovered = false;
                        cx.notify();
                    }
                })
                .ok();
            })
            .detach();
        } else {
            if self.chip_hovered == Some(ix) {
                self.chip_hovered = None;
            }
            self.schedule_chip_tip_hide(cx);
        }
    }

    pub(crate) fn schedule_chip_tip_hide(&mut self, cx: &mut Context<Self>) {
        if self.chip_tip.is_none() {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CHIP_TIP_HIDE_GRACE).await;
            this.update(cx, |this, cx| {
                if this.chip_tip.is_some()
                    && !this.chip_tip_hovered
                    && this.chip_hovered != this.chip_tip
                {
                    this.chip_tip = None;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn dismiss_chip_tip(&mut self, cx: &mut Context<Self>) {
        self.chip_tip_gen = self.chip_tip_gen.wrapping_add(1);
        if self.chip_tip.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn move_tab(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        if from == to || from >= self.tabs.len() || to >= self.tabs.len() {
            return;
        }
        let entry = self.tabs.remove(from);
        self.tabs.insert(to, entry);
        self.active = if self.active == from {
            to
        } else if from < self.active && self.active <= to {
            self.active - 1
        } else if to <= self.active && self.active < from {
            self.active + 1
        } else {
            self.active
        };
        self.schedule_layout_save(cx);
        cx.notify();
    }

    // --- Popouts & Mentions window ---

    pub(crate) fn pop_out_tab(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        let config = tab.config.clone();
        if !config.has_channel() {
            return;
        }
        let params = popout::PopoutParams {
            session: self.session.clone(),
            mentions: self.tab_mentions(&config),
            ignore: self.tab_ignore(&config),
            suppress: self.tab_suppress(&config),
            font_size: self.settings.font_size,
            tab_id: tab.id,
            mention_store: self.mention_store.clone(),
            config,
        };
        let app = cx.entity();
        cx.spawn(async move |_, cx| {
            Self::open_popout(app, params, cx).await;
        })
        .detach();
    }

    async fn open_popout(app: Entity<Self>, params: popout::PopoutParams, cx: &mut gpui::AsyncApp) {
        let tab_id = params.tab_id;
        let (bounds, display) = cx.update(|cx| {
            let (parent, display) = child_window::parent_bounds(app.read(cx).main_window, cx);
            (
                child_window::centered_on(parent, popout::POPOUT_WINDOW_SIZE),
                display,
            )
        });
        let Ok((handle, content)) = popout::open(params, bounds, display, cx).await else {
            return;
        };
        cx.update(|cx| {
            app.update(cx, |this, cx| {
                let view = content.read(cx).view().clone();
                this.popouts.push(PopoutEntry {
                    tab_id,
                    handle,
                    view: view.downgrade(),
                });
                cx.observe_release(&content, move |this, _, _| {
                    this.popouts.retain(|p| p.handle != handle);
                })
                .detach();
            });
        });
    }

    /// Updates OS window titles for all live popouts mirroring `tab_id`.
    fn retitle_tab_popouts(&mut self, tab_id: u64, config: &TabConfig, cx: &mut Context<Self>) {
        let title = popout::window_title(config);
        self.popouts.retain(|p| p.view.upgrade().is_some());
        let handles: Vec<AnyWindowHandle> = self
            .popouts
            .iter()
            .filter(|p| p.tab_id == tab_id)
            .map(|p| p.handle)
            .collect();
        for handle in handles {
            let _ = handle.update(cx, |_, window, _| window.set_window_title(&title));
        }
    }

    /// Closes all tracked popout and child windows on app shutdown so none are
    /// left orphaned.
    pub(crate) fn close_child_windows(&mut self, cx: &mut Context<Self>) {
        self.settings_window.close(cx);
        self.mentions_window.close(cx);
        for pop in self.popouts.drain(..) {
            let _ = pop.handle.update(cx, |_, window, _| window.remove_window());
        }
    }

    pub(crate) fn set_mentions_tab_name(&mut self, value: String, cx: &mut Context<Self>) {
        let name = value.trim();
        let name = (!name.is_empty()).then(|| name.to_string());
        if name == self.settings.mentions_tab_name {
            return;
        }
        self.settings.mentions_tab_name = name;
        self.save_settings(cx);
        let title = self.mentions_window_title();
        self.mentions_window.set_title(&title, cx);
        cx.notify();
    }

    pub(crate) fn mentions_window_title(&self) -> String {
        format!("Backseater - {}", self.settings.mentions_tab_label())
    }

    pub(crate) fn close_mentions_tab(&mut self, cx: &mut Context<Self>) {
        self.settings.mentions_tab = false;
        self.mentions_tab_selected = false;
        self.save_settings(cx);
        cx.notify();
    }

    /// Pops the global Mentions feed out into its own OS window (or focuses it
    /// if already open), backed by [`child_window::ChildWindowSlot`].
    pub(crate) fn pop_out_mentions(&mut self, cx: &mut Context<Self>) {
        let app = cx.entity();
        let mention_store = self.mention_store.clone();
        let title = self.mentions_window_title();
        child_window::ChildWindowSlot::open_or_focus(
            self,
            |this| &mut this.mentions_window,
            child_window::ChildWindowSpec {
                title,
                size: popout::MENTIONS_WINDOW_SIZE,
                min_size: popout::POPOUT_MIN_SIZE,
                parent: self.main_window,
                persist: None,
            },
            (),
            |_, _, _, _, _| {},
            move |(), _window, cx| popout::MentionsWindow::new(app, mention_store, cx),
            |_, _, _, _, _| {},
            cx,
        );
    }

    /// Applies edited settings to tab `ix`: renames it, retitles any popouts,
    /// and if its channels changed reconnects or rebuilds the feed, then persists.
    pub(crate) fn apply_settings(&mut self, ix: usize, draft: TabConfig, cx: &mut Context<Self>) {
        let name = draft.name;
        let twitch = draft.twitch_channel;
        let kick = draft.kick_channel;
        let youtube = draft.youtube_channel;
        let tiktok = draft.tiktok_channel;

        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        let tab_id = tab.id;
        let channels_changed = tab.config.twitch_channel != twitch
            || tab.config.kick_channel != kick
            || tab.config.youtube_channel != youtube
            || tab.config.tiktok_channel != tiktok;
        let keep_log = channel_kept(&tab.config.twitch_channel, &twitch)
            && channel_kept(&tab.config.kick_channel, &kick)
            && channel_kept(&tab.config.youtube_channel, &youtube)
            && channel_kept(&tab.config.tiktok_channel, &tiktok);

        let mut config = tab.config.clone();
        config.twitch_channel = twitch;
        config.kick_channel = kick;
        config.youtube_channel = youtube;
        config.tiktok_channel = tiktok;
        config.name = name;

        if channels_changed && keep_log {
            self.tabs[ix].config = config.clone();
            self.update_tab_views(ix, cx, |view, cx| view.reconnect(config.clone(), true, cx));
            let channel = self.tabs[ix].view.read(cx).channel();
            if let Some(sink) = &self.tabs[ix].overlay_sink {
                sink.update(cx, |sink, cx| sink.rebind_model(&channel, false, cx));
            }
        } else if channels_changed {
            let mentions = self.tab_mentions(&config);
            let ignore = self.tab_ignore(&config);
            let suppress = self.tab_suppress(&config);
            let session = self.session.clone();
            let font_size = self.settings.font_size;
            let store = self.mention_store.clone();
            let view_config = config.clone();
            let Ok(view) = self.main_window.update(cx, |_, window, cx| {
                cx.new(|cx| {
                    ChatView::new(
                        session,
                        view_config,
                        font_size,
                        mentions,
                        ignore,
                        suppress,
                        tab_id,
                        store,
                        window,
                        cx,
                    )
                })
            }) else {
                return;
            };
            let prev_sink = self.tabs[ix].overlay_sink.take();
            let next_channel = view.read(cx).channel();
            self.tabs[ix] = Self::build_tab_entry(tab_id, config.clone(), view, prev_sink, cx);
            if let Some(sink) = &self.tabs[ix].overlay_sink {
                sink.update(cx, |sink, cx| sink.rebind_model(&next_channel, true, cx));
            }
            self.popouts.retain(|p| p.view.upgrade().is_some());
            for pop in &self.popouts {
                if pop.tab_id == tab_id
                    && let Some(pop_view) = pop.view.upgrade()
                {
                    pop_view.update(cx, |v, cx| v.reconnect(config.clone(), false, cx));
                }
            }
        } else {
            self.tabs[ix].config = config.clone();
        }
        self.retitle_tab_popouts(tab_id, &config, cx);
        self.persist(cx);
        cx.notify();
    }

    // --- Whispers feed routing ---

    pub(crate) fn handle_whisper_feed_event(
        &mut self,
        event: whispers::WhisperFeedEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            whispers::WhisperFeedEvent::Incoming(ev) => {
                let sender = if ev.from_user_name.is_empty() {
                    ev.from_user_login.clone()
                } else {
                    ev.from_user_name.clone()
                };
                let inserted = self.whisper_store.update(cx, |store, cx| {
                    store.push_incoming_dedup(
                        &ev.whisper_id,
                        ev.from_user_login.clone(),
                        ev.from_user_name.clone(),
                        ev.text.clone(),
                        ev.timestamp,
                        cx,
                    )
                });
                if !inserted {
                    return;
                }
                if !(self.show_whispers_tab(cx) && self.whispers_tab_selected) {
                    self.whispers_unread = true;
                }
                if settings::whisper_sound_enabled() {
                    sound::play(settings::SoundKind::Whisper);
                }
                let title = format!("Whisper from {sender}");
                toast::notify(settings::ToastKind::Whisper, &title, &ev.text);
                cx.notify();
            }
            whispers::WhisperFeedEvent::Outgoing(out) => {
                self.whisper_store.update(cx, |store, cx| {
                    store.push(
                        out.peer_login,
                        out.peer_name,
                        true,
                        out.text,
                        out.timestamp,
                        cx,
                    );
                });
                cx.notify();
            }
            whispers::WhisperFeedEvent::Reset => {
                self.whisper_store.update(cx, whispers::WhisperStore::clear);
                self.whispers_unread = false;
                self.whispers_tab_selected = false;
                cx.notify();
            }
        }
    }

    pub(crate) fn show_whispers_tab(&self, cx: &App) -> bool {
        if !self.settings.whispers_tab {
            return false;
        }
        let has_scope =
            session::twitch_has_any_scope(&["user:read:whispers", "user:manage:whispers"]);
        has_scope || !self.whisper_store.read(cx).is_empty()
    }
}
