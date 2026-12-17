//! Settings interaction tests use real views with offline channels and disabled
//! fixture persistence. They never load accounts or write user configuration.

use super::*;
use gpui::{Focusable, TestAppContext, VisualTestContext};

struct Harness {
    app: Entity<BackseaterApp>,
    view: Entity<SettingsView>,
    cx: VisualTestContext,
    _runtime: tokio::runtime::Runtime,
}

impl Harness {
    fn new(panel: Panel, cx: &mut TestAppContext) -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let guard = runtime.enter();
        cx.update(|cx| {
            gpui_component::init(cx);
            crate::image_cache::LruImageCache::install_for_test(cx);
        });
        let mut app = None;
        cx.add_window(|window, cx| {
            let entity = cx.new(|cx| {
                let session = Session::for_test();
                let channel =
                    crate::channel_store::register_for_test(session.clone(), "fixture", cx);
                let mention_store = cx.new(|_| MentionStore::default());
                let tabs = (0..2)
                    .map(|ix| {
                        let mut config = TabConfig::empty();
                        config.name = format!("tab-{ix}");
                        config.twitch_channel = "fixture".into();
                        BackseaterApp::make_tab(
                            &session,
                            config,
                            14.,
                            Default::default(),
                            Default::default(),
                            Default::default(),
                            ix as u64 + 1,
                            &mention_store,
                            window,
                            cx,
                        )
                    })
                    .collect();
                drop(channel);
                let whisper_store = cx.new(|_| whispers::WhisperStore::default());
                let whisper_view = cx.new(|cx| {
                    whispers::WhisperTabView::new(
                        session.clone(),
                        whisper_store.clone(),
                        window,
                        cx,
                    )
                });
                BackseaterApp {
                    session,
                    tabs,
                    active: 0,
                    dragging: None,
                    chip_tip: None,
                    chip_hovered: None,
                    chip_tip_hovered: false,
                    chip_tip_gen: 0,
                    settings: Settings {
                        custom_mentions: vec!["remember this allocation".into()],
                        ..Default::default()
                    },
                    persistence_enabled: false,
                    settings_window: child_window::ChildWindowSlot::default(),
                    main_window: window.window_handle(),
                    focus_handle: cx.focus_handle(),
                    popouts: Vec::new(),
                    popout_views: Vec::new(),
                    mentions_window: None,
                    mentions_window_view: None,
                    mentions_opening: false,
                    _login_watch: cx.spawn(async |_, _| {}),
                    _block_watch: cx.spawn(async |_, _| {}),
                    obs_running: false,
                    _obs_watch: cx.spawn(async |_, _| {}),
                    streamer_banner_dismissed: false,
                    update_ready: None,
                    update_banner_dismissed: false,
                    updated_to: None,
                    _update_watch: cx.spawn(async |_, _| {}),
                    window_title: String::new(),
                    mention_store,
                    mentions_tab_selected: false,
                    mentions_feed: mentions::FeedList::default(),
                    mentions_unread: false,
                    whisper_view,
                    whispers_tab_selected: false,
                    whispers_unread: false,
                    _whisper_task: cx.spawn(async |_, _| {}),
                    _whisper_sub: cx.observe(&whisper_store, |_, _, _| {}),
                    whisper_store,
                    layout_save_task: None,
                    tab_flash_armed: false,
                    _mention_subs: Vec::new(),
                    overlay_hub: std::sync::Arc::new(crate::overlay::OverlayHub::new()),
                    overlay_server: crate::overlay::OverlayServerManager::new(),
                    overlay_status_tx: smol::channel::bounded(1).0,
                    _overlay_status_watch: cx.spawn(async |_, _| {}),
                }
            });
            app = Some(entity.clone());
            Root::new(entity, window, cx)
        });
        let app = app.unwrap();
        cx.update(|cx| {
            app.update(cx, |app, cx| app.show_settings_panel(panel, cx));
        });
        cx.run_until_parked();
        let (handle, view) = cx.update(|cx| {
            let app = app.read(cx);
            (
                app.settings_window.window().unwrap(),
                app.settings_window.view().unwrap(),
            )
        });
        drop(guard);
        let mut harness = Self {
            app,
            view,
            cx: VisualTestContext::from_window(handle, cx),
            _runtime: runtime,
        };
        harness.draw();
        harness
    }

    fn draw(&mut self) {
        self.cx.run_until_parked();
        self.cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
    }
}

#[gpui::test]
fn settings_editor_types_saves_and_cancels_in_its_own_window(cx: &mut TestAppContext) {
    let mut harness = Harness::new(Panel::App, cx);
    let count = harness.cx.update(|window, cx| {
        harness.view.update(cx, |view, cx| {
            view.settings_category = SettingsCategory::ModButtons;
            view.settings_inputs
                .mod_command
                .read(cx)
                .focus_handle(cx)
                .focus(window, cx);
            cx.notify();
        });
        harness.app.read(cx).settings.mod_buttons.len()
    });
    harness.draw();
    harness.cx.simulate_input("/timeout 1h test");
    harness.draw();
    harness.cx.update(|window, cx| {
        let view = harness.view.read(cx);
        assert_eq!(
            view.settings_inputs.mod_command.read(cx).value().as_str(),
            "/timeout 1h test"
        );
        assert!(
            view.settings_inputs
                .mod_command
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        );
        assert_eq!(harness.app.read(cx).settings.mod_buttons.len(), count);
        harness
            .view
            .update(cx, |view, cx| view.add_mod_button(window, cx));
    });
    harness.draw();
    harness.cx.update(|window, cx| {
        let app = harness.app.read(cx);
        assert_eq!(app.settings.mod_buttons.len(), count + 1);
        assert_eq!(app.settings.mod_buttons[count].command, "/timeout 1h test");
        harness.view.update(cx, |view, cx| {
            assert!(view.settings_inputs.mod_command.read(cx).value().is_empty());
            view.edit_mod_button(count, window, cx);
            view.settings_inputs
                .mod_command
                .update(cx, |input, cx| input.set_value("/ban", window, cx));
            view.cancel_mod_button_edit(window, cx);
        });
        assert_eq!(
            harness.app.read(cx).settings.mod_buttons[count].command,
            "/timeout 1h test"
        );
    });
}

#[gpui::test]
fn settings_tab_save_tracks_identity_through_reorder(cx: &mut TestAppContext) {
    let mut harness = Harness::new(Panel::Tab(0), cx);
    harness.cx.update(|window, cx| {
        harness.view.update(cx, |view, cx| {
            view.settings_inputs
                .name
                .update(cx, |input, cx| input.set_value("renamed", window, cx));
        });
        harness.app.update(cx, |app, cx| {
            app.move_tab(0, 1, cx);
            app.tabs[1].config.events_only = true;
        });
        // Save before the settings view consumes the reorder notification.
        harness
            .view
            .update(cx, |view, cx| view.apply_settings(0, cx));
        let app = harness.app.read(cx);
        assert_eq!(app.tabs[0].id, 2);
        assert_eq!(app.tabs[0].config.name, "tab-1");
        assert_eq!(app.tabs[1].id, 1);
        assert_eq!(app.tabs[1].config.name, "renamed");
        assert!(app.tabs[1].config.events_only);
    });
    harness.draw();
    harness.cx.update(|_, cx| {
        assert!(matches!(harness.view.read(cx).panel, Panel::Tab(1)));
    });
}

#[gpui::test]
fn settings_snapshot_ignores_unrelated_notifications_and_theme_draft_stays_local(
    cx: &mut TestAppContext,
) {
    let mut harness = Harness::new(Panel::App, cx);
    let pointer = harness
        .cx
        .update(|_, cx| harness.view.read(cx).settings.custom_mentions[0].as_ptr());
    harness
        .cx
        .update(|_, cx| harness.app.update(cx, |_, cx| cx.notify()));
    harness.draw();
    harness.cx.update(|window, cx| {
        assert_eq!(
            harness.view.read(cx).settings.custom_mentions[0].as_ptr(),
            pointer
        );
        harness.view.update(cx, |view, cx| {
            view.new_theme(window, cx);
            view.set_theme_color(ThemeColorField::ChatBg, 0x123456, cx);
            assert_eq!(view.theme_draft.as_ref().unwrap().chat_bg, 0x123456);
            view.cancel_theme_edit(cx);
            assert!(view.theme_draft.is_none());
        });
        assert!(harness.app.read(cx).settings.custom_themes.is_empty());
        assert_eq!(
            harness.app.read(cx).settings.theme,
            settings::ThemeChoice::Dark
        );
        // A relevant change does update the open view through its event subscription.
        harness
            .app
            .update(cx, |app, cx| app.set_mention_sound(false, cx));
    });
    harness.draw();
    harness
        .cx
        .update(|_, cx| assert!(!harness.view.read(cx).settings.mention_sound));
}

#[gpui::test]
fn settings_lazily_builds_font_combobox_and_reuses_theme_editor_entities(cx: &mut TestAppContext) {
    let mut harness = Harness::new(Panel::App, cx);
    // Opening Settings on Account does not eagerly enumerate fonts or build the 12 theme entities.
    harness.cx.update(|_, cx| {
        let view = harness.view.read(cx);
        assert!(view.font_combobox.is_none());
        assert!(view.theme_editor.is_none());
    });

    // Switching to Appearance lazily constructs the font combobox, leaving theme editor unbuilt.
    harness.cx.update(|_, cx| {
        harness.view.update(cx, |view, cx| {
            view.settings_category = SettingsCategory::Appearance;
            cx.notify();
        });
    });
    harness.draw();
    let font_entity_id = harness.cx.update(|_, cx| {
        let view = harness.view.read(cx);
        assert!(view.theme_editor.is_none());
        view.font_combobox
            .as_ref()
            .expect("Appearance render should initialize font_combobox")
            .entity_id()
    });
    // Subsequent Appearance renders reuse the same combobox entity.
    harness.draw();
    harness.cx.update(|_, cx| {
        assert_eq!(
            harness
                .view
                .read(cx)
                .font_combobox
                .as_ref()
                .unwrap()
                .entity_id(),
            font_entity_id
        );
    });

    // Visiting Themes with no active custom draft still does not allocate theme editor entities.
    harness.cx.update(|_, cx| {
        harness.view.update(cx, |view, cx| {
            view.settings_category = SettingsCategory::Themes;
            cx.notify();
        });
    });
    harness.draw();
    harness.cx.update(|_, cx| {
        assert!(harness.view.read(cx).theme_editor.is_none());
    });

    // Starting a new theme lazily allocates the 12 entities once and saves via typed app methods.
    let (name_id, picker_ids) = harness.cx.update(|window, cx| {
        harness.view.update(cx, |view, cx| {
            view.new_theme(window, cx);
            let editor = view
                .theme_editor
                .as_ref()
                .expect("new_theme should allocate theme_editor");
            assert_eq!(editor.pickers.len(), ThemeColorField::ALL.len());
            let name_id = editor.name.entity_id();
            let picker_ids: Vec<_> = editor.pickers.iter().map(|p| p.entity_id()).collect();
            editor
                .name
                .update(cx, |input, cx| input.set_value("Ocean", window, cx));
            view.set_theme_color(ThemeColorField::ChatBg, 0x112233, cx);
            view.save_theme(window, cx);
            (name_id, picker_ids)
        })
    });
    harness.draw();

    // Verify saved custom theme persisted and live color edit updates it via typed method.
    harness.cx.update(|_, cx| {
        let app = harness.app.read(cx);
        assert_eq!(
            app.settings.theme,
            settings::ThemeChoice::Custom("Ocean".into())
        );
        assert_eq!(app.settings.custom_themes.len(), 1);
        assert_eq!(app.settings.custom_themes[0].chat_bg, 0x112233);

        harness.view.update(cx, |view, cx| {
            view.set_theme_color(ThemeColorField::ChatBg, 0x223344, cx);
        });
        assert_eq!(
            harness.app.read(cx).settings.custom_themes[0].chat_bg,
            0x223344
        );
    });
    harness.draw();

    // Switching to a new draft and back to editing "Ocean" reuses the exact same 12 entities.
    harness.cx.update(|window, cx| {
        harness.view.update(cx, |view, cx| {
            view.new_theme(window, cx);
            let editor = view.theme_editor.as_ref().unwrap();
            assert_eq!(editor.name.entity_id(), name_id);
            assert_eq!(
                editor
                    .pickers
                    .iter()
                    .map(|p| p.entity_id())
                    .collect::<Vec<_>>(),
                picker_ids
            );
            assert!(editor.name.read(cx).value().is_empty());

            view.edit_theme("Ocean", window, cx);
            let editor = view.theme_editor.as_ref().unwrap();
            assert_eq!(editor.name.entity_id(), name_id);
            assert_eq!(
                editor
                    .pickers
                    .iter()
                    .map(|p| p.entity_id())
                    .collect::<Vec<_>>(),
                picker_ids
            );
            assert_eq!(editor.name.read(cx).value().as_str(), "Ocean");
            assert_eq!(
                hsla_to_packed(editor.pickers[0].read(cx).value().unwrap()),
                0x223344
            );

            // Deleting the active custom theme falls back to Dark via delete_custom_theme.
            view.delete_theme("Ocean", window, cx);
        });
        let app = harness.app.read(cx);
        assert!(app.settings.custom_themes.is_empty());
        assert_eq!(app.settings.theme, settings::ThemeChoice::Dark);
    });
}

#[gpui::test]
fn settings_selects_sync_only_when_snapshot_changes_and_mutations_use_app_methods(
    cx: &mut TestAppContext,
) {
    let mut harness = Harness::new(Panel::App, cx);
    harness.cx.update(|_, cx| {
        let view = harness.view.read(cx);
        assert_eq!(view.snapshot_rev, 0);
        assert_eq!(view.synced_selects_rev, 0);
    });

    // Unrelated renders do not bump snapshot_rev or re-sync selects.
    harness
        .cx
        .update(|_, cx| harness.view.update(cx, |_, cx| cx.notify()));
    harness.draw();
    harness.cx.update(|_, cx| {
        let view = harness.view.read(cx);
        assert_eq!(view.snapshot_rev, 0);
        assert_eq!(view.synced_selects_rev, 0);
    });

    // Changing a select-backed setting bumps snapshot_rev and syncs selects once.
    harness.cx.update(|_, cx| {
        harness.app.update(cx, |app, cx| {
            app.set_chat_modes_placement(settings::ChatModesPlacement::Bottom, cx);
            app.set_streamer_mode(settings::StreamerModeChoice::On, cx);
        });
    });
    harness.draw();
    harness.cx.update(|_, cx| {
        let view = harness.view.read(cx);
        assert_eq!(view.snapshot_rev, 1);
        assert_eq!(view.synced_selects_rev, 1);
        let want_cm = settings::ChatModesPlacement::ALL
            .iter()
            .position(|v| *v == settings::ChatModesPlacement::Bottom)
            .unwrap();
        let want_sm = settings::StreamerModeChoice::ALL
            .iter()
            .position(|v| *v == settings::StreamerModeChoice::On)
            .unwrap();
        assert_eq!(
            view.settings_chat_modes
                .read(cx)
                .selected_index(cx)
                .map(|ix| ix.row),
            Some(want_cm)
        );
        assert_eq!(
            view.settings_streamer
                .read(cx)
                .selected_index(cx)
                .map(|ix| ix.row),
            Some(want_sm)
        );
    });

    // Test mod-button move, remove, reset and twitch login scope persistence via SettingsView.
    harness.cx.update(|_, cx| {
        harness.view.update(cx, |view, cx| {
            view.reset_mod_buttons(cx);
        });
    });
    harness.draw();
    harness.cx.update(|_, cx| {
        let first_cmd = harness.app.read(cx).settings.mod_buttons[0].command.clone();
        let second_cmd = harness.app.read(cx).settings.mod_buttons[1].command.clone();
        harness.view.update(cx, |view, cx| {
            view.move_mod_button(0, 1, cx);
        });
        assert_eq!(
            harness.app.read(cx).settings.mod_buttons[0].command,
            second_cmd
        );
        assert_eq!(
            harness.app.read(cx).settings.mod_buttons[1].command,
            first_cmd
        );

        let before = harness.app.read(cx).settings.mod_buttons.len();
        harness.view.update(cx, |view, cx| {
            view.remove_mod_button(0, cx);
        });
        assert_eq!(harness.app.read(cx).settings.mod_buttons.len(), before - 1);

        let choice = bks_auth::twitch::ScopeChoice {
            preset: bks_auth::twitch::ScopePreset::BasicModeration,
            broadcaster: true,
            whispers: false,
        };
        harness.view.update(cx, |view, cx| {
            view.twitch_perm_choice = choice;
            view.confirm_twitch_login(cx);
        });
        assert_eq!(
            harness.app.read(cx).settings.twitch_login_scopes,
            Some(choice)
        );
    });
}

#[gpui::test]
fn tab_settings_split_chat_and_filters_update_live_view(cx: &mut TestAppContext) {
    let mut harness = Harness::new(Panel::Tab(0), cx);
    harness.cx.update(|_, cx| {
        harness.view.update(cx, |view, cx| {
            view.tab_settings_category = TabSettingsCategory::Panels;
            cx.notify();
        });
    });
    harness.draw();

    let split_filter = bks_core::ChatFilter {
        only_moderators: true,
        only_vips: true,
        only_subscribers: true,
        hide_emote_only: true,
        ..Default::default()
    };
    harness.cx.update(|_, cx| {
        harness.app.update(cx, |app, cx| {
            app.set_panel_shown(0, tabs::PanelKind::SplitChat, true, cx);
            app.set_chat_filter(0, tabs::ChatPane::Split, split_filter, cx);
        });
    });
    harness.draw();

    harness.cx.update(|_, cx| {
        let app = harness.app.read(cx);
        assert!(
            app.tabs[0]
                .config
                .layout
                .contains(tabs::PanelKind::SplitChat)
        );
        assert_eq!(app.tabs[0].config.split_chat_filter, split_filter);
        let live_view = app.tabs[0].view.read(cx);
        assert!(live_view.has_split_chat());
        assert_eq!(live_view.chat_filter(tabs::ChatPane::Split), split_filter);
    });
}
