//! Headless interaction tests for the production chat view, using GPUI's test
//! platform. No saved accounts, settings, live connections, or disk image cache.

use std::sync::Arc;

use super::*;
use bks_core::{Emote, EmoteTooltip, Platform};
use bks_platform::ChatEvent;
use gpui::{Focusable, KeyDownEvent, Keystroke, Modifiers, TestAppContext, VisualTestContext};
use gpui_component::Root;

struct Harness {
    view: Entity<ChatView>,
    cx: VisualTestContext,
    // Controller tasks stay parked: this current-thread runtime is never driven.
    // Input events and rendering run on GPUI's deterministic test executor.
    _runtime: tokio::runtime::Runtime,
}

impl Harness {
    fn new(cx: &mut TestAppContext) -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let guard = runtime.enter();
        cx.update(|cx| {
            gpui_component::init(cx);
            LruImageCache::install_for_test(cx);
        });
        let mut view = None;
        let window = cx.add_window(|window, cx| {
            let session = Session::for_test();
            let channel = crate::channel_store::register_for_test(session.clone(), "fixture", cx);
            let mention_store = cx.new(|_| crate::mentions::MentionStore::default());
            let mut config = TabConfig::empty();
            config.twitch_channel = "fixture".into();
            let chat = cx.new(|cx| {
                ChatView::new(
                    session,
                    config,
                    14.,
                    Default::default(),
                    Default::default(),
                    Default::default(),
                    1,
                    mention_store,
                    window,
                    cx,
                )
            });
            channel.update(cx, |channel, cx| {
                channel.push(
                    crate::source_hub::DeliveredEvent::live(ChatEvent::Emotes {
                        platform: Platform::Twitch,
                        emotes: Arc::from([
                            Arc::new(emote("Kappa")),
                            Arc::new(emote("KappaPride")),
                        ]),
                    }),
                    cx,
                );
            });
            chat.read(cx)
                .input
                .read(cx)
                .focus_handle(cx)
                .focus(window, cx);
            view = Some(chat.clone());
            Root::new(chat, window, cx)
        });
        drop(guard);
        let mut harness = Self {
            view: view.unwrap(),
            cx: VisualTestContext::from_window(window.into(), cx),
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

    fn type_text(&mut self, text: &str) {
        self.cx.simulate_input(text);
        self.draw();
    }

    fn keys(&mut self, keys: &'static str) {
        for key in keys.split_whitespace() {
            // Dispatch physical keys without GPUI's simulated IME fallback,
            // which inserts a newline after a propagating single-line Enter.
            self.cx.simulate_event(KeyDownEvent {
                keystroke: Keystroke::parse(key).unwrap(),
                is_held: false,
                prefer_character_input: false,
            });
            self.draw();
        }
    }

    fn click(&mut self, selector: &'static str) {
        self.draw();
        let bounds = self
            .cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("missing rendered control: {selector}"));
        assert!(bounds.size.width > px(0.) && bounds.size.height > px(0.));
        self.cx
            .simulate_click(bounds.center(), Modifiers::default());
        self.draw();
    }

    fn text(&mut self) -> String {
        self.cx
            .update(|_, cx| self.view.read(cx).input.read(cx).value().to_string())
    }

    fn assert_composer_focused(&mut self) {
        self.cx.update(|window, cx| {
            assert!(
                self.view
                    .read(cx)
                    .input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            );
        });
    }

    fn assert_not_submitted(&mut self) {
        self.cx
            .update(|_, cx| assert!(self.view.read(cx).sent_history.is_empty()));
    }
}

fn emote(name: &str) -> Emote {
    Emote {
        id: name.into(),
        name: name.into(),
        // The offline cache leaves images blank; these tests exercise input.
        url: format!("test-emotes/{name}.png"),
        animated: false,
        tooltip: EmoteTooltip::provider("7TV"),
    }
}

#[gpui::test]
fn gui_tiktok_rows_cannot_be_replied_to_in_a_merged_tab(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    app.cx.update(|window, cx| {
        app.view.update(cx, |view, cx| {
            view.config.tiktok_channel = "creator".into();
            assert!(!view.config.read_only());
            let mut tiktok = (*chat_message(1)).clone();
            tiktok.platform = Platform::TikTok;
            view.channel.update(cx, |channel, cx| {
                channel.push(
                    crate::source_hub::DeliveredEvent::live(ChatEvent::Message(Arc::new(tiktok))),
                    cx,
                );
                channel.push(
                    crate::source_hub::DeliveredEvent::live(ChatEvent::Message(chat_message(2))),
                    cx,
                );
            });
            view.start_reply(Platform::TikTok, "1", window, cx);
            assert!(view.replying_to.is_none());
            view.start_reply(Platform::Twitch, "2", window, cx);
            assert_eq!(
                view.replying_to.as_ref().unwrap().platform,
                Platform::Twitch
            );
        });
    });
}

#[gpui::test]
fn gui_tiktok_only_tab_is_read_only_and_keeps_platform_emotes_separate(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    app.view.update(&mut app.cx, |view, cx| {
        view.config.twitch_channel.clear();
        view.config.tiktok_channel = "creator".into();
        view.picker.tab = Platform::TikTok;
        view.channel.update(cx, |channel, cx| {
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::Emotes {
                    platform: Platform::TikTok,
                    emotes: Arc::from([Arc::new(emote("TikTokWave"))]),
                }),
                cx,
            )
        });
        assert_eq!(view.picker_platforms(), vec![Platform::TikTok]);
        assert_eq!(view.picker_tab_emotes(cx)[0].name, "TikTokWave");
        assert_eq!(
            view.channel.read(cx).emotes(Platform::Twitch)[0].name,
            "Kappa"
        );
        assert!(view.composer_placeholder().contains("read-only"));
        cx.notify();
    });
    app.draw();
    app.cx.update(|window, cx| {
        app.view.update(cx, |view, cx| {
            view.input
                .update(cx, |input, cx| input.set_value("must not send", window, cx));
            view.on_input_event(
                &view.input.clone(),
                &InputEvent::PressEnter {
                    secondary: false,
                    shift: false,
                },
                window,
                cx,
            );
            assert!(view.sent_history.is_empty());
        });
    });
}

#[gpui::test]
fn gui_history_restores_the_draft_after_browsing_sent_messages(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    app.type_text("first message");
    app.keys("enter");
    assert_eq!(app.text(), "");
    app.type_text("second message");
    app.keys("enter");
    app.type_text("unfinished draft");

    app.keys("up");
    assert_eq!(app.text(), "second message");
    app.keys("up");
    assert_eq!(app.text(), "first message");
    app.keys("down");
    assert_eq!(app.text(), "second message");
    app.keys("down");
    assert_eq!(app.text(), "unfinished draft");
    app.assert_composer_focused();
}

#[gpui::test]
fn gui_send_error_preserves_draft_and_failed_message_for_retry(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    app.type_text("message to retry");
    app.keys("enter");
    app.type_text("new draft");

    let reason = "Twitch: Wait 7 seconds before sending again.";
    app.cx.update(|_, cx| {
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::Error(reason.into())),
                cx,
            );
        });
    });
    app.draw();
    app.cx.update(|_, cx| {
        assert!(
            app.view
                .read(cx)
                .channel
                .read(cx)
                .rows
                .iter()
                .any(|row| matches!(row, Row::Error { text, action: None } if text == reason))
        );
    });
    assert_eq!(app.text(), "new draft");
    app.keys("up");
    assert_eq!(app.text(), "message to retry");
    app.keys("down");
    assert_eq!(app.text(), "new draft");
    app.assert_composer_focused();
}

#[gpui::test]
fn gui_action_error_stores_label_and_url_on_row(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    app.cx.update(|_, cx| {
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::ActionError(Box::new(
                    bks_platform::ActionError {
                        text: "Twitch: Verify your phone number.".into(),
                        action_label: "Open on Twitch ↗".into(),
                        action_url: "https://www.twitch.tv/chan".into(),
                    },
                ))),
                cx,
            );
        });
    });
    app.draw();
    app.cx.update(|_, cx| {
        assert!(app.view.read(cx).channel.read(cx).rows.iter().any(|row| {
            matches!(
                row,
                Row::Error {
                    text,
                    action: Some((label, url)),
                } if text == "Twitch: Verify your phone number."
                    && label == "Open on Twitch ↗"
                    && url == "https://www.twitch.tv/chan"
            )
        }));
    });
}

#[gpui::test]
fn gui_tab_cycles_emotes_without_moving_focus(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    app.type_text("Kap");
    app.keys("tab");
    assert_eq!(app.text(), "Kappa ");
    app.assert_composer_focused();
    app.keys("tab");
    assert_eq!(app.text(), "KappaPride ");
    app.assert_composer_focused();
    app.assert_not_submitted();
}

#[gpui::test]
fn gui_popup_arrows_and_enter_complete_without_sending(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    app.type_text(":Kap");
    app.cx.update(|_, cx| {
        assert_eq!(app.view.read(cx).popup.as_ref().unwrap().items.len(), 2);
    });
    app.keys("down enter");
    assert_eq!(app.text(), "KappaPride ");
    app.assert_not_submitted();
    app.assert_composer_focused();
}

#[gpui::test]
fn gui_escape_dismisses_completion_and_preserves_typed_text(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    app.type_text(":Kap");
    app.cx
        .update(|_, cx| assert!(app.view.read(cx).popup.is_some()));
    app.keys("escape");
    app.cx
        .update(|_, cx| assert!(app.view.read(cx).popup.is_none()));
    assert_eq!(app.text(), ":Kap");
    app.assert_not_submitted();
    app.assert_composer_focused();
}

#[gpui::test]
fn gui_picker_filters_inserts_and_closes_with_mouse_input(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    app.type_text("hello");
    app.click("emote-picker-toggle");
    assert!(app.cx.debug_bounds("emote-picker").is_some());
    app.click("picker-search");
    app.type_text("pride");
    app.cx.update(|_, cx| {
        let chat = app.view.read(cx);
        let names: Vec<_> = chat
            .picker
            .rows
            .iter()
            .filter_map(|row| match row {
                PickerRow::Emotes(emotes) => Some(emotes),
                _ => None,
            })
            .flatten()
            .map(|emote| emote.name.as_str())
            .collect();
        assert_eq!(names, ["KappaPride"]);
    });
    assert!(app.cx.debug_bounds("picker-emote-Kappa").is_none());
    app.click("picker-emote-KappaPride");
    assert_eq!(app.text(), "hello KappaPride ");
    app.assert_not_submitted();
    app.click("emote-picker-toggle");
    assert!(app.cx.debug_bounds("emote-picker").is_none());
}

fn chat_message(ix: usize) -> Arc<Message> {
    Arc::new(Message {
        id: ix.to_string(),
        platform: Platform::Twitch,
        channel: "fixture".into(),
        timestamp: chrono::Utc::now(),
        author: bks_core::Author {
            login: format!("user{ix}"),
            display_name: format!("User{ix}"),
            user_id: format!("user{ix}"),
            ..Default::default()
        },
        raw_text: "ping".into(),
        elements: vec![bks_core::MessageElement::Text {
            text: "ping".into(),
            color: None,
        }],
        reply: None,
        first_message: false,
        returning_chatter: false,
        is_action: false,
        highlighted: false,
        historical: false,
        reward_id: None,
        effect: None,
        source: None,
    })
}

#[gpui::test]
fn gui_chat_traffic_does_not_rebuild_open_picker(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    app.click("emote-picker-toggle");
    let before = app
        .cx
        .update(|_, cx| app.view.read(cx).picker.refresh_count);
    app.cx.update(|_, cx| {
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            for ix in 0..1100 {
                channel.push(
                    crate::source_hub::DeliveredEvent::live(ChatEvent::Message(chat_message(ix))),
                    cx,
                );
            }
        });
    });
    app.draw();
    app.cx.update(|_, cx| {
        assert_eq!(app.view.read(cx).picker.refresh_count, before);
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::Emotes {
                    platform: Platform::Twitch,
                    emotes: Arc::from([Arc::new(emote("NewEmote"))]),
                }),
                cx,
            )
        });
    });
    app.draw();
    app.cx
        .update(|_, cx| assert_eq!(app.view.read(cx).picker.refresh_count, before + 1));
}

#[gpui::test]
fn gui_metadata_updates_preserve_chat_scroll(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    app.cx.update(|_, cx| {
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            for ix in 0..200 {
                channel.push(
                    crate::source_hub::DeliveredEvent::live(ChatEvent::Message(chat_message(ix))),
                    cx,
                );
            }
        });
    });
    app.draw();
    app.cx.update(|_, cx| {
        app.view.update(cx, |view, cx| {
            view.pane(tabs::ChatPane::Primary)
                .list_state
                .scroll_to(gpui::ListOffset {
                    item_ix: 10,
                    offset_in_item: px(0.),
                });
            view.refresh_log(cx);
        });
    });
    app.draw();
    let before = app.cx.update(|_, cx| {
        app.view
            .read(cx)
            .pane(tabs::ChatPane::Primary)
            .list_state
            .logical_scroll_top()
    });
    app.cx.update(|_, cx| {
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::Emotes {
                    platform: Platform::Twitch,
                    emotes: Arc::from([]),
                }),
                cx,
            );
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::Cosmetics(Box::new(
                    bks_platform::CosmeticsEvent {
                        platform: Platform::Twitch,
                        user_id: "user10".into(),
                        paint: None,
                        badge: None,
                    },
                ))),
                cx,
            );
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::DeleteMessage {
                    platform: Platform::Twitch,
                    message_id: "10".into(),
                }),
                cx,
            );
        });
    });
    app.draw();
    app.cx.update(|_, cx| {
        let after = app
            .view
            .read(cx)
            .pane(tabs::ChatPane::Primary)
            .list_state
            .logical_scroll_top();
        assert_eq!(after.item_ix, before.item_ix);
        assert_eq!(after.offset_in_item, before.offset_in_item);
    });
}

#[gpui::test]
fn gui_mentions_build_only_the_visible_rows(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    app.cx.update(|_, cx| {
        app.view.update(cx, |view, cx| {
            view.set_mentions(
                bks_core::MentionMatcher::with_sound([("ping".into(), false)]),
                cx,
            );
            let mut layout = view.config.layout.clone();
            layout.set_enabled(tabs::PanelKind::Mentions, true);
            view.set_layout(layout, cx);
        });
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            for ix in 0..200 {
                channel.push(
                    crate::source_hub::DeliveredEvent::live(ChatEvent::Message(chat_message(ix))),
                    cx,
                );
            }
        });
    });
    app.draw();
    assert!(app.cx.debug_bounds("local-mention-0").is_none());
    assert!(app.cx.debug_bounds("local-mention-199").is_some());
    app.cx.update(|_, cx| {
        app.view
            .update(cx, |view, cx| view.set_mentions_all(true, cx))
    });
    app.draw();
    assert!(app.cx.debug_bounds("shared-mention-0").is_none());
    assert!(app.cx.debug_bounds("shared-mention-199").is_some());
}

#[gpui::test]
fn gui_mentions_use_the_configured_chat_font_size(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    app.cx.update(|_, cx| {
        app.view.update(cx, |view, cx| {
            view.set_mentions(
                bks_core::MentionMatcher::with_sound([("ping".into(), false)]),
                cx,
            );
            let mut layout = view.config.layout.clone();
            layout.set_enabled(tabs::PanelKind::Mentions, true);
            view.set_layout(layout, cx);
        });
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::Message(chat_message(0))),
                cx,
            )
        });
    });
    for all_tabs in [false, true] {
        for font_size in [18., 28.] {
            app.cx.update(|_, cx| {
                cx.set_global(selectable::TextStyleSamples::default());
                app.view.update(cx, |view, cx| {
                    view.set_mentions_all(all_tabs, cx);
                    view.set_font_size(font_size, cx);
                });
            });
            app.draw();
            let selector = if all_tabs {
                "shared-mention-0"
            } else {
                "local-mention-0"
            };
            assert!(app.cx.debug_bounds(selector).is_some());
            app.cx.update(|_, cx| {
                let samples = cx.global::<selectable::TextStyleSamples>().0.borrow();
                let body_sizes: Vec<_> = samples
                    .iter()
                    .filter_map(|(text, size)| (text.as_ref() == "ping").then_some(*size))
                    .collect();
                assert!(
                    body_sizes.len() >= 2,
                    "chat and mention text must both render"
                );
                assert!(
                    body_sizes.iter().all(|size| *size == px(font_size)),
                    "all_tabs={all_tabs}, expected {font_size}px, got {body_sizes:?}"
                );
            });
        }
    }
}

#[gpui::test]
fn gui_viewer_list_virtualizes_and_chat_does_not_refilter_it(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    let mut panel = None;
    let window = cx.add_window(|window, cx| {
        let view = cx.new(|cx| viewers::ViewerListView::new(&app.view, window, cx));
        view.update(cx, |view, cx| {
            view.resolve(
                Ok(bks_twitch::Chatters {
                    total: 5_000,
                    chatters: (0..5_000)
                        .map(|ix| bks_twitch::Chatter {
                            user_id: ix.to_string(),
                            user_login: format!("viewer{ix:04}"),
                            user_name: format!("Viewer{ix:04}"),
                        })
                        .collect(),
                }),
                cx,
            )
        });
        panel = Some(view.clone());
        Root::new(view, window, cx)
    });
    let panel = panel.unwrap();
    let mut window = VisualTestContext::from_window(window.into(), cx);
    window.run_until_parked();
    window.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    assert!(window.debug_bounds("viewer-row-0").is_some());
    assert!(window.debug_bounds("viewer-row-4999").is_none());
    app.cx.update(|_, cx| {
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            for ix in 0..100 {
                channel.push(
                    crate::source_hub::DeliveredEvent::live(ChatEvent::Message(chat_message(ix))),
                    cx,
                );
            }
        });
    });
    app.draw();
    window.run_until_parked();
    window.update(|window, cx| {
        assert_eq!(panel.read(cx).refilters, 1);
        assert_eq!(panel.read(cx).matches.len(), 5_000);
        let input = panel.read(cx).input.clone();
        input.read(cx).focus_handle(cx).focus(window, cx);
        window.draw(cx).clear(cx);
    });
    window.simulate_input("viewer4999");
    window.run_until_parked();
    window.update(|_, cx| {
        assert_eq!(panel.read(cx).matches.len(), 1);
        assert_eq!(panel.read(cx).list.item_count(), 1);
        assert_eq!(panel.read(cx).refilters, 1 + "viewer4999".len());
    });
}

#[gpui::test]
fn gui_search_repaints_deleted_messages_without_new_chat(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    app.cx.update(|_, cx| {
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::Message(chat_message(0))),
                cx,
            );
        });
    });
    app.draw();
    let window = cx.add_window(|window, cx| {
        let view = cx.new(|cx| search_view::SearchView::new(&app.view, window, cx));
        Root::new(view, window, cx)
    });
    let mut window = VisualTestContext::from_window(window.into(), cx);
    window.run_until_parked();
    window.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    assert!(window.debug_bounds("search-hit-0-struck-false").is_some());
    app.cx.update(|_, cx| {
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::DeleteMessage {
                    platform: Platform::Twitch,
                    message_id: "0".into(),
                }),
                cx,
            );
        });
    });
    window.run_until_parked();
    window.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    assert!(window.debug_bounds("search-hit-0-struck-true").is_some());
    assert!(window.debug_bounds("search-hit-0-struck-false").is_none());
}

#[gpui::test]
fn gui_mentions_and_search_do_not_rescan_history_on_live_arrivals(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    app.cx.update(|_, cx| {
        app.view.update(cx, |view, cx| {
            view.set_mentions(bks_core::MentionMatcher::new(["ping".into()]), cx);
            let mut layout = view.config.layout.clone();
            layout.set_enabled(tabs::PanelKind::Mentions, true);
            view.set_layout(layout, cx);
        })
    });
    app.draw();
    let mut search = None;
    let window = cx.add_window(|window, cx| {
        let view = cx.new(|cx| search_view::SearchView::new(&app.view, window, cx));
        search = Some(view.clone());
        Root::new(view, window, cx)
    });
    let search = search.unwrap();
    let search_window = VisualTestContext::from_window(window.into(), cx);
    search_window.run_until_parked();
    let initial_rebuilds = app
        .cx
        .update(|_, cx| app.view.read(cx).mentions_panel.read(cx).local.rebuilds);
    for batch in 0..3 {
        app.cx.update(|_, cx| {
            let channel = app.view.read(cx).channel.clone();
            channel.update(cx, |channel, cx| {
                for ix in batch * 500..(batch + 1) * 500 {
                    channel.push(
                        crate::source_hub::DeliveredEvent::live(ChatEvent::Message(chat_message(
                            ix,
                        ))),
                        cx,
                    );
                }
            });
        });
        app.draw();
        search_window.run_until_parked();
    }
    app.cx.update(|_, cx| {
        let view = app.view.read(cx);
        let mentions_local = &view.mentions_panel.read(cx).local;
        assert_eq!(mentions_local.rebuilds, initial_rebuilds);
        assert_eq!(mentions_local.rows.len(), crate::MAX_ROWS);
        assert_eq!(mentions_local.rows.front().unwrap().id, "500");
        let search = search.read(cx);
        assert_eq!(search.results.rebuilds, 1);
        assert_eq!(search.results.rows.len(), crate::MAX_ROWS);
        assert_eq!(search.results.rows.front().unwrap().id, "500");
    });
}

#[gpui::test]
fn gui_live_emote_updates_refresh_picker_and_colon_autocomplete(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    let mut e_keep = emote("catStay");
    e_keep.id = "1".into();
    e_keep.url = "https://cdn/1.webp".into();
    let mut e_rename = emote("catBefore");
    e_rename.id = "2".into();
    e_rename.url = "https://cdn/2.webp".into();
    let mut e_remove = emote("catGone");
    e_remove.id = "3".into();
    e_remove.url = "https://cdn/3.webp".into();

    app.cx.update(|window, cx| {
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::Emotes {
                    platform: Platform::Twitch,
                    emotes: Arc::from([
                        Arc::new(e_keep.clone()),
                        Arc::new(e_rename.clone()),
                        Arc::new(e_remove.clone()),
                    ]),
                }),
                cx,
            );
        });
        app.view.update(cx, |view, cx| {
            view.picker_open = true;
            view.refresh_picker_filter(cx);
            view.input.update(cx, |input, cx| {
                input.set_value(":cat", window, cx);
            });
            view.update_input_popup(cx);
            let popup = view.popup.as_ref().expect("popup should open");
            let labels: Vec<String> = popup.items.iter().map(|i| i.insert_text()).collect();
            assert!(labels.iter().any(|s| s == "catStay"));
            assert!(labels.iter().any(|s| s == "catBefore"));
            assert!(labels.iter().any(|s| s == "catGone"));
        });
    });

    // Push a live updated set: keep catStay, rename catBefore -> catAfter (same URL),
    // remove catGone, and add catAdded.
    let mut e_renamed = emote("catAfter");
    e_renamed.id = "2".into();
    e_renamed.url = "https://cdn/2.webp".into();
    let mut e_added = emote("catAdded");
    e_added.id = "4".into();
    e_added.url = "https://cdn/4.webp".into();

    app.cx.update(|_, cx| {
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::Emotes {
                    platform: Platform::Twitch,
                    emotes: Arc::from([Arc::new(e_keep), Arc::new(e_renamed), Arc::new(e_added)]),
                }),
                cx,
            );
        });
    });
    app.draw();

    app.cx.update(|_, cx| {
        let view = app.view.read(cx);
        let url2 = SharedString::from("https://cdn/2.webp");
        let old_key = (url2.clone(), SharedString::from("catBefore"));
        let new_key = (url2, SharedString::from("catAfter"));
        assert!(!view.picker.cells.contains_key(&old_key));
        let renamed_cell = view
            .picker
            .cells
            .get(&new_key)
            .expect("renamed cell must exist under new (url, name) key");
        assert_eq!(renamed_cell.read(cx).name.as_ref(), "catAfter");
        let added_key = (
            SharedString::from("https://cdn/4.webp"),
            SharedString::from("catAdded"),
        );
        assert!(view.picker.cells.contains_key(&added_key));
        let gone_key = (
            SharedString::from("https://cdn/3.webp"),
            SharedString::from("catGone"),
        );
        assert!(!view.picker.cells.contains_key(&gone_key));

        let popup = view
            .popup
            .as_ref()
            .expect("colon popup must remain open and refresh");
        let labels: Vec<String> = popup.items.iter().map(|i| i.insert_text()).collect();
        assert!(labels.iter().any(|s| s == "catStay"));
        assert!(labels.iter().any(|s| s == "catAfter"));
        assert!(labels.iter().any(|s| s == "catAdded"));
        assert!(!labels.iter().any(|s| s == "catBefore"));
        assert!(!labels.iter().any(|s| s == "catGone"));
    });
}

#[gpui::test]
fn activity_strip_renders_expands_and_dismisses_shared_chat_and_hype_train(
    cx: &mut TestAppContext,
) {
    let mut app = Harness::new(cx);
    app.cx.update(|_, cx| {
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::Activity(Box::new(
                    bks_platform::ActivityUpdate {
                        platform: Platform::Twitch,
                        slot: bks_platform::ActivitySlot::SharedChat,
                        activity: Some(bks_platform::StreamActivity::SharedChat(
                            bks_platform::SharedChatActivity {
                                session_id: "sc-1".into(),
                                host_broadcaster_id: "1".into(),
                                participants: vec![
                                    bks_platform::SharedChatParticipant {
                                        broadcaster_id: "1".into(),
                                        login: "host".into(),
                                        display_name: "Host".into(),
                                        avatar_url: None,
                                        is_host: true,
                                    },
                                    bks_platform::SharedChatParticipant {
                                        broadcaster_id: "2".into(),
                                        login: "guest".into(),
                                        display_name: "Guest".into(),
                                        avatar_url: None,
                                        is_host: false,
                                    },
                                ],
                            },
                        )),
                    },
                ))),
                cx,
            );
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::Activity(Box::new(
                    bks_platform::ActivityUpdate {
                        platform: Platform::Twitch,
                        slot: bks_platform::ActivitySlot::HypeTrain,
                        activity: Some(bks_platform::StreamActivity::HypeTrain(
                            bks_platform::HypeTrainActivity {
                                id: "ht-1".into(),
                                level: 2,
                                total: 1500,
                                progress: 400,
                                goal: 1000,
                                expires_at: None,
                                cooldown_ends_at: None,
                                top_contributions: Vec::new(),
                                is_golden_kappa: false,
                                is_treasure: false,
                                ended: false,
                            },
                        )),
                    },
                ))),
                cx,
            );
        });
    });
    app.draw();

    app.cx.update(|_, cx| {
        let view = app.view.read(cx);
        let ch = view.channel.read(cx);
        assert_eq!(ch.activities.len(), 2);
        assert!(view.expanded_activity.is_none());
    });

    app.view.update(&mut app.cx, |view, cx| {
        view.expanded_activity = Some((Platform::Twitch, bks_platform::ActivitySlot::HypeTrain));
        cx.notify();
    });
    app.draw();
}

#[gpui::test]
fn activity_strip_renders_interactive_poll_and_prediction_cards(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    app.cx.update(|_, cx| {
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::ModStatus {
                    platform: Platform::Twitch,
                    is_mod: true,
                    is_broadcaster: true,
                }),
                cx,
            );
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::Activity(Box::new(
                    bks_platform::ActivityUpdate {
                        platform: Platform::Twitch,
                        slot: bks_platform::ActivitySlot::Poll,
                        activity: Some(bks_platform::StreamActivity::Poll(
                            bks_platform::PollActivity {
                                id: "poll-test".into(),
                                broadcaster_id: "1".into(),
                                title: "Map vote".into(),
                                choices: vec![
                                    bks_platform::PollChoice {
                                        id: "c1".into(),
                                        title: "Mirage".into(),
                                        votes: 14,
                                        channel_points_votes: 0,
                                        bits_votes: 0,
                                    },
                                    bks_platform::PollChoice {
                                        id: "c2".into(),
                                        title: "Dust2".into(),
                                        votes: 6,
                                        channel_points_votes: 0,
                                        bits_votes: 0,
                                    },
                                ],
                                status: bks_platform::PollStatus::Active,
                                channel_points_voting_enabled: false,
                                channel_points_per_vote: 0,
                                started_at: None,
                                ends_at: None,
                            },
                        )),
                    },
                ))),
                cx,
            );
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::Activity(Box::new(
                    bks_platform::ActivityUpdate {
                        platform: Platform::Twitch,
                        slot: bks_platform::ActivitySlot::Prediction,
                        activity: Some(bks_platform::StreamActivity::Prediction(
                            bks_platform::PredictionActivity {
                                id: "pred-test".into(),
                                broadcaster_id: "1".into(),
                                title: "Clutch round?".into(),
                                outcomes: vec![
                                    bks_platform::PredictionOutcome {
                                        id: "o1".into(),
                                        title: "YES".into(),
                                        color: "BLUE".into(),
                                        users: 5,
                                        channel_points: 1000,
                                    },
                                    bks_platform::PredictionOutcome {
                                        id: "o2".into(),
                                        title: "NO".into(),
                                        color: "PINK".into(),
                                        users: 3,
                                        channel_points: 500,
                                    },
                                ],
                                winning_outcome_id: None,
                                status: bks_platform::PredictionStatus::Locked,
                                locks_at: None,
                                ended_at: None,
                            },
                        )),
                    },
                ))),
                cx,
            );
        });
    });

    app.view.update(&mut app.cx, |view, cx| {
        view.expanded_activity = Some((Platform::Twitch, bks_platform::ActivitySlot::Poll));
        cx.notify();
    });
    app.draw();

    app.view.update(&mut app.cx, |view, cx| {
        view.expanded_activity = Some((Platform::Twitch, bks_platform::ActivitySlot::Prediction));
        cx.notify();
    });
    app.draw();

    app.cx.update(|_, cx| {
        let ch = app.view.read(cx).channel.read(cx);
        assert!(ch.is_broadcaster(Platform::Twitch));
        assert!(
            ch.activities
                .contains_key(&(Platform::Twitch, bks_platform::ActivitySlot::Poll))
        );
        assert!(
            ch.activities
                .contains_key(&(Platform::Twitch, bks_platform::ActivitySlot::Prediction))
        );
    });
}

#[gpui::test]
fn activity_strip_renders_goal_charity_and_stream_tools_tabs(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    app.cx.update(|_, cx| {
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::ModStatus {
                    platform: Platform::Twitch,
                    is_mod: true,
                    is_broadcaster: true,
                }),
                cx,
            );
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::Activity(Box::new(
                    bks_platform::ActivityUpdate {
                        platform: Platform::Twitch,
                        slot: bks_platform::ActivitySlot::Goal,
                        activity: Some(bks_platform::StreamActivity::Goal(
                            bks_platform::GoalActivity {
                                id: "goal-1".into(),
                                kind: "follower".into(),
                                description: "Road to Partner".into(),
                                current_amount: 75,
                                target_amount: 100,
                            },
                        )),
                    },
                ))),
                cx,
            );
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::Activity(Box::new(
                    bks_platform::ActivityUpdate {
                        platform: Platform::Twitch,
                        slot: bks_platform::ActivitySlot::Charity,
                        activity: Some(bks_platform::StreamActivity::Charity(
                            bks_platform::CharityActivity {
                                id: "charity-1".into(),
                                charity_name: "Save the Trees".into(),
                                description: "Planting trees".into(),
                                current_value: 12500,
                                decimal_places: 2,
                                currency: "USD".into(),
                                target_value: Some(50000),
                            },
                        )),
                    },
                ))),
                cx,
            );
        });
    });

    app.view.update(&mut app.cx, |view, cx| {
        view.expanded_activity = Some((Platform::Twitch, bks_platform::ActivitySlot::Goal));
        cx.notify();
    });
    app.draw();

    app.view.update(&mut app.cx, |view, cx| {
        view.expanded_activity = Some((Platform::Twitch, bks_platform::ActivitySlot::Charity));
        cx.notify();
    });
    app.draw();

    // Construct a StreamToolsView window and render all three tabs cleanly.
    let mut st_handle = None;
    let tools_cx = app.cx.add_window(|window, cx| {
        let host = app.view.clone();
        let st =
            cx.new(|cx| crate::chatview::stream_tools::StreamToolsView::new(&host, window, cx));
        st_handle = Some(st.clone());
        Root::new(st, window, cx)
    });
    let st = st_handle.unwrap();
    let _ = tools_cx.update(&mut app.cx, |_, window, cx| {
        st.update(cx, |this, cx| {
            this.set_tab_for_test(
                crate::chatview::stream_tools::StreamToolsTab::Predictions,
                cx,
            );
            this.set_tab_for_test(
                crate::chatview::stream_tools::StreamToolsTab::Redemptions,
                cx,
            );
        });
        window.refresh();
    });
}

fn role_msg(
    id: &str,
    badge_ids: &[&str],
    elements: Vec<bks_core::MessageElement>,
) -> Arc<bks_core::Message> {
    let badges = badge_ids
        .iter()
        .map(|bid| {
            Arc::new(bks_core::Badge {
                id: (*bid).into(),
                url: String::new(),
                title: None,
                info: None,
            })
        })
        .collect();
    Arc::new(bks_core::Message {
        id: id.into(),
        platform: Platform::Twitch,
        channel: "fixture".into(),
        timestamp: chrono::Utc::now(),
        author: bks_core::Author {
            login: format!("u_{id}"),
            display_name: format!("User_{id}"),
            color: None,
            badges,
            user_id: format!("uid_{id}"),
        },
        raw_text: String::new(),
        elements,
        reply: None,
        first_message: false,
        returning_chatter: false,
        is_action: false,
        highlighted: false,
        historical: false,
        reward_id: None,
        effect: None,
        source: None,
    })
}

fn text_el(s: &str) -> bks_core::MessageElement {
    bks_core::MessageElement::Text {
        text: s.into(),
        color: None,
    }
}

#[gpui::test]
fn gui_split_chat_filters_panes_independently(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    app.cx.update(|_, cx| {
        app.view.update(cx, |view, cx| {
            view.toggle_split_chat(cx);
            view.set_chat_filter(
                tabs::ChatPane::Split,
                bks_core::ChatFilter {
                    only_moderators: true,
                    only_vips: true,
                    only_subscribers: true,
                    hide_emote_only: true,
                    ..Default::default()
                },
                cx,
            );
        });
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            for msg in [
                role_msg("pleb", &[], vec![text_el("hello")]),
                role_msg("mod", &["moderator/1"], vec![text_el("mod msg")]),
                role_msg("vip", &["vip/1"], vec![text_el("vip msg")]),
                role_msg("sub", &["subscriber/6"], vec![text_el("sub msg")]),
                role_msg(
                    "mod-emote",
                    &["moderator/1"],
                    vec![bks_core::MessageElement::Emote(Arc::new(emote("Kappa")))],
                ),
            ] {
                channel.push(
                    crate::source_hub::DeliveredEvent::live(ChatEvent::Message(msg)),
                    cx,
                );
            }
        });
    });
    app.draw();

    // Primary pane shows all 5 messages.
    for sel in [
        "chat-row-0-pleb",
        "chat-row-0-mod",
        "chat-row-0-vip",
        "chat-row-0-sub",
        "chat-row-0-mod-emote",
    ] {
        assert!(
            app.cx.debug_bounds(sel).is_some(),
            "primary pane missing {sel}"
        );
    }

    // Split pane shows only mod/vip/sub non-emote-only messages.
    for sel in ["chat-row-1-mod", "chat-row-1-vip", "chat-row-1-sub"] {
        assert!(
            app.cx.debug_bounds(sel).is_some(),
            "split pane missing {sel}"
        );
    }
    assert!(app.cx.debug_bounds("chat-row-1-pleb").is_none());
    assert!(app.cx.debug_bounds("chat-row-1-mod-emote").is_none());
}

#[gpui::test]
fn gui_primary_chat_filter_hides_and_restores_messages_live(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    app.cx.update(|_, cx| {
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            for msg in [
                role_msg("pleb", &[], vec![text_el("ordinary")]),
                role_msg("mod-text", &["moderator/1"], vec![text_el("important")]),
                role_msg(
                    "mod-emote",
                    &["moderator/1"],
                    vec![bks_core::MessageElement::Emote(Arc::new(emote("Kappa")))],
                ),
            ] {
                channel.push(
                    crate::source_hub::DeliveredEvent::live(ChatEvent::Message(msg)),
                    cx,
                );
            }
        });
    });
    app.draw();
    assert!(app.cx.debug_bounds("chat-row-0-pleb").is_some());
    assert!(app.cx.debug_bounds("chat-row-0-mod-text").is_some());
    assert!(app.cx.debug_bounds("chat-row-0-mod-emote").is_some());

    app.cx.update(|_, cx| {
        app.view.update(cx, |view, cx| {
            view.set_chat_filter(
                tabs::ChatPane::Primary,
                bks_core::ChatFilter {
                    only_moderators: true,
                    hide_emote_only: true,
                    ..Default::default()
                },
                cx,
            );
        });
    });
    app.draw();
    assert!(app.cx.debug_bounds("chat-row-0-pleb").is_none());
    assert!(app.cx.debug_bounds("chat-row-0-mod-text").is_some());
    assert!(app.cx.debug_bounds("chat-row-0-mod-emote").is_none());

    app.cx.update(|_, cx| {
        app.view.update(cx, |view, cx| {
            view.set_chat_filter(tabs::ChatPane::Primary, bks_core::ChatFilter::default(), cx);
        });
    });
    app.draw();
    assert!(app.cx.debug_bounds("chat-row-0-pleb").is_some());
    assert!(app.cx.debug_bounds("chat-row-0-mod-text").is_some());
    assert!(app.cx.debug_bounds("chat-row-0-mod-emote").is_some());
}

#[gpui::test]
fn gui_split_chat_close_clears_split_pane(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    app.cx.update(|_, cx| {
        app.view.update(cx, |view, cx| view.toggle_split_chat(cx));
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::Message(role_msg(
                    "msg1",
                    &["moderator/1"],
                    vec![text_el("hello")],
                ))),
                cx,
            );
        });
    });
    app.draw();
    assert!(app.cx.debug_bounds("chat-row-0-msg1").is_some());
    assert!(app.cx.debug_bounds("chat-row-1-msg1").is_some());

    app.cx.update(|_, cx| {
        app.view.update(cx, |view, cx| view.toggle_split_chat(cx));
    });
    app.draw();
    assert!(app.cx.debug_bounds("chat-row-0-msg1").is_some());
    assert!(app.cx.debug_bounds("chat-row-1-msg1").is_none());
}

#[gpui::test]
fn gui_split_chat_mentions_filter_shows_only_active_chat_mentions(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    let msg_with_text = |id: &str, badges: &[&str], text: &str| {
        let mut msg = role_msg(id, badges, vec![text_el(text)]);
        Arc::make_mut(&mut msg).raw_text = text.into();
        msg
    };

    app.cx.update(|_, cx| {
        app.view.update(cx, |view, cx| {
            view.set_mentions(bks_core::MentionMatcher::new(["streamer".into()]), cx);
            view.toggle_split_chat(cx);
            view.set_chat_filter(
                tabs::ChatPane::Split,
                bks_core::ChatFilter {
                    only_moderators: true,
                    only_mentions: true,
                    ..Default::default()
                },
                cx,
            );
        });

        let other_mention = msg_with_text("other-tab-mention", &[], "hey streamer from elsewhere");
        let mention_store = app.view.read(cx).mention_store.clone();
        mention_store.update(cx, |store, cx| {
            store.push(
                crate::mentions::MentionEntry {
                    tab_id: 999,
                    source: "other_channel".into(),
                    view: app.view.downgrade(),
                    msg: other_mention,
                    sound: false,
                },
                cx,
            );
        });

        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            for msg in [
                msg_with_text("pleb", &[], "just chatting"),
                msg_with_text("mention-here", &[], "hey streamer look"),
                msg_with_text("mod-msg", &["moderator/1"], "keeping chat clean"),
                msg_with_text("banana-msg", &[], "hey banana look"),
            ] {
                channel.push(
                    crate::source_hub::DeliveredEvent::live(ChatEvent::Message(msg)),
                    cx,
                );
            }
        });
    });
    app.draw();

    // Primary pane shows all messages from this chat, never another tab's mention.
    for sel in [
        "chat-row-0-pleb",
        "chat-row-0-mention-here",
        "chat-row-0-mod-msg",
        "chat-row-0-banana-msg",
    ] {
        assert!(
            app.cx.debug_bounds(sel).is_some(),
            "primary pane missing {sel}"
        );
    }
    assert!(
        app.cx
            .debug_bounds("chat-row-0-other-tab-mention")
            .is_none()
    );

    // Split pane shows only mods OR active-chat mentions (excluding other tabs).
    assert!(app.cx.debug_bounds("chat-row-1-mention-here").is_some());
    assert!(app.cx.debug_bounds("chat-row-1-mod-msg").is_some());
    assert!(app.cx.debug_bounds("chat-row-1-pleb").is_none());
    assert!(app.cx.debug_bounds("chat-row-1-banana-msg").is_none());
    assert!(
        app.cx
            .debug_bounds("chat-row-1-other-tab-mention")
            .is_none()
    );

    // Restrict split pane to active-chat mentions alone: mod-msg is hidden.
    app.cx.update(|_, cx| {
        app.view.update(cx, |view, cx| {
            view.set_chat_filter(
                tabs::ChatPane::Split,
                bks_core::ChatFilter {
                    only_mentions: true,
                    ..Default::default()
                },
                cx,
            );
        });
    });
    app.draw();
    assert!(app.cx.debug_bounds("chat-row-1-mention-here").is_some());
    assert!(app.cx.debug_bounds("chat-row-1-mod-msg").is_none());
    assert!(app.cx.debug_bounds("chat-row-1-banana-msg").is_none());

    // Changing mention terms live re-measures panes filtered by `only_mentions`.
    app.cx.update(|_, cx| {
        app.view.update(cx, |view, cx| {
            view.set_mentions(bks_core::MentionMatcher::new(["banana".into()]), cx);
        });
    });
    app.draw();
    assert!(app.cx.debug_bounds("chat-row-1-mention-here").is_none());
    assert!(app.cx.debug_bounds("chat-row-1-banana-msg").is_some());
}

#[gpui::test]
fn gui_split_chat_hide_bots_filters_twitch_and_kick_bot_badges(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    app.cx.update(|_, cx| {
        app.view.update(cx, |view, cx| {
            view.toggle_split_chat(cx);
            view.set_chat_filter(
                tabs::ChatPane::Split,
                bks_core::ChatFilter {
                    only_moderators: true,
                    hide_bots: true,
                    ..Default::default()
                },
                cx,
            );
        });
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            let human_mod = role_msg("human-mod", &["moderator/1"], vec![text_el("hello")]);
            let twitch_bot = role_msg(
                "twitch-bot",
                &["moderator/1", "bot-badge/1"],
                vec![text_el("!commands")],
            );
            let mut kick_bot =
                role_msg("kick-bot", &["moderator", "bot"], vec![text_el("!uptime")]);
            Arc::make_mut(&mut kick_bot).platform = Platform::Kick;
            for msg in [human_mod, twitch_bot, kick_bot] {
                channel.push(
                    crate::source_hub::DeliveredEvent::live(ChatEvent::Message(msg)),
                    cx,
                );
            }
        });
    });
    app.draw();

    for sel in [
        "chat-row-0-human-mod",
        "chat-row-0-twitch-bot",
        "chat-row-0-kick-bot",
    ] {
        assert!(
            app.cx.debug_bounds(sel).is_some(),
            "primary pane missing {sel}"
        );
    }
    assert!(app.cx.debug_bounds("chat-row-1-human-mod").is_some());
    assert!(app.cx.debug_bounds("chat-row-1-twitch-bot").is_none());
    assert!(app.cx.debug_bounds("chat-row-1-kick-bot").is_none());
}

#[gpui::test]
fn gui_cached_events_and_mentions_skip_rebuilds_on_composer_and_log_ticks(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);
    // Helper that renders dirty views without calling `window.refresh()`
    // (which forces GPUI to invalidate every `.cached()` view in the window).
    let draw_dirty = |app: &mut Harness| {
        app.cx.run_until_parked();
        app.cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
    };

    app.cx.update(|_, cx| {
        app.view.update(cx, |view, cx| {
            view.set_mentions(bks_core::MentionMatcher::new(["alertme".into()]), cx);
            let mut layout = view.config.layout.clone();
            layout.set_enabled(tabs::PanelKind::Events, true);
            layout.set_enabled(tabs::PanelKind::Mentions, true);
            view.set_layout(layout, cx);
        });
    });
    draw_dirty(&mut app);
    // Prime keyboard input modality once (GPUI calls `window.refresh()` on the
    // first Mouse -> Keyboard modality transition).
    app.cx.simulate_input("a");
    draw_dirty(&mut app);

    let (ev_before, mn_before) = app.cx.update(|_, cx| {
        let view = app.view.read(cx);
        (
            view.events_panel.read(cx).render_count,
            view.mentions_panel.read(cx).render_count,
        )
    });
    assert!(ev_before > 0);
    assert!(mn_before > 0);

    // 1. Composer keystrokes dirty InputState + ChatView, NOT EventsPanelView or MentionsPanelView.
    for ch in ["b", "c", "d", "e"] {
        app.cx.simulate_input(ch);
        draw_dirty(&mut app);
    }
    app.cx.update(|_, cx| {
        let view = app.view.read(cx);
        assert_eq!(
            view.events_panel.read(cx).render_count,
            ev_before,
            "composer keystrokes must not rebuild EventsPanelView"
        );
        assert_eq!(
            view.mentions_panel.read(cx).render_count,
            mn_before,
            "composer keystrokes must not rebuild MentionsPanelView"
        );
    });

    // 2. Animated-emote tick in LogView (notifying LogView directly) must not rebuild either panel.
    app.cx.update(|_, cx| {
        let log_view = app
            .view
            .read(cx)
            .pane(tabs::ChatPane::Primary)
            .log_view
            .clone();
        log_view.update(cx, |_, cx| cx.notify());
    });
    draw_dirty(&mut app);
    app.cx.update(|_, cx| {
        let view = app.view.read(cx);
        assert_eq!(
            view.events_panel.read(cx).render_count,
            ev_before,
            "LogView ticks must not rebuild EventsPanelView"
        );
        assert_eq!(
            view.mentions_panel.read(cx).render_count,
            mn_before,
            "LogView ticks must not rebuild MentionsPanelView"
        );
    });

    // 3. A non-mention chat message must not rebuild EventsPanelView or MentionsPanelView.
    app.cx.update(|_, cx| {
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::Message(chat_message(1))),
                cx,
            );
        });
    });
    draw_dirty(&mut app);
    app.cx.update(|_, cx| {
        let view = app.view.read(cx);
        assert_eq!(
            view.events_panel.read(cx).render_count,
            ev_before,
            "plain chat traffic must not rebuild EventsPanelView"
        );
        assert_eq!(
            view.mentions_panel.read(cx).render_count,
            mn_before,
            "non-mention chat traffic must not rebuild MentionsPanelView"
        );
    });

    // 4. A live event updates EventsPanelView without rebuilding MentionsPanelView.
    app.cx.update(|_, cx| {
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::Event(Box::new(
                    bks_platform::EventPayload {
                        platform: Platform::Twitch,
                        kind: bks_platform::EventKind::Sub,
                        text: "Alice subscribed".into(),
                        timestamp: chrono::Utc::now(),
                        message: None,
                        details: bks_platform::EventDetails::default(),
                    },
                ))),
                cx,
            );
        });
    });
    draw_dirty(&mut app);
    let ev_after_event = app.cx.update(|_, cx| {
        let view = app.view.read(cx);
        let ev_count = view.events_panel.read(cx).render_count;
        assert!(
            ev_count > ev_before,
            "live event must re-render EventsPanelView"
        );
        assert_eq!(
            view.mentions_panel.read(cx).render_count,
            mn_before,
            "live event must not rebuild MentionsPanelView"
        );
        ev_count
    });

    // 5. A mention message updates MentionsPanelView without rebuilding EventsPanelView.
    app.cx.update(|_, cx| {
        let mut msg = (*chat_message(2)).clone();
        msg.raw_text = "hey alertme check this".into();
        let channel = app.view.read(cx).channel.clone();
        channel.update(cx, |channel, cx| {
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::Message(Arc::new(msg))),
                cx,
            );
        });
    });
    draw_dirty(&mut app);
    app.cx.update(|_, cx| {
        let view = app.view.read(cx);
        assert_eq!(
            view.events_panel.read(cx).render_count,
            ev_after_event,
            "mention message must not rebuild EventsPanelView"
        );
        assert!(
            view.mentions_panel.read(cx).render_count > mn_before,
            "mention message must re-render MentionsPanelView"
        );
    });
    assert!(app.cx.debug_bounds("local-mention-2").is_some());
}

#[gpui::test]
fn gui_popup_overlays_keep_card_clicks_and_dismiss_on_backdrop(cx: &mut TestAppContext) {
    let mut app = Harness::new(cx);

    // 1. Emote popup: clicking inside the card does NOT dismiss; backdrop click DOES.
    app.cx.update(|_, cx| {
        app.view.update(cx, |view, cx| {
            view.popups.emote_popup = Some(EmotePopup::from_emote(
                &emote("Kappa"),
                gpui::point(px(200.), px(200.)),
            ));
            cx.notify();
        });
    });
    app.draw();
    assert!(app.cx.debug_bounds("emote-popup-card").is_some());
    app.click("emote-popup-card");
    app.cx.update(|_, cx| {
        assert!(
            app.view.read(cx).popups.emote_popup.is_some(),
            "clicking inside emote popup card must not dismiss it"
        );
    });
    app.cx
        .simulate_click(gpui::point(px(10.), px(10.)), Modifiers::default());
    app.draw();
    app.cx.update(|_, cx| {
        assert!(
            app.view.read(cx).popups.emote_popup.is_none(),
            "clicking backdrop must dismiss emote popup"
        );
    });

    // 2. Filter popup: clicking inside the card does NOT dismiss; backdrop click DOES.
    app.cx.update(|_, cx| {
        app.view.update(cx, |view, cx| {
            view.open_filter_popup(tabs::ChatPane::Primary, gpui::point(px(200.), px(200.)), cx);
        });
    });
    app.draw();
    assert!(app.cx.debug_bounds("filter-popup-card").is_some());
    app.click("filter-popup-card");
    app.cx.update(|_, cx| {
        assert!(
            app.view.read(cx).filter_popup.is_some(),
            "clicking inside filter popup card must not dismiss it"
        );
    });
    app.cx
        .simulate_click(gpui::point(px(10.), px(10.)), Modifiers::default());
    app.draw();
    app.cx.update(|_, cx| {
        assert!(
            app.view.read(cx).filter_popup.is_none(),
            "clicking backdrop must dismiss filter popup"
        );
    });

    // 3. Thread panel: clicking inside the card does NOT dismiss; backdrop click DOES.
    app.cx.update(|_, cx| {
        let channel = app.view.read(cx).channel.clone();
        let root = chat_message(100);
        let mut reply = (*chat_message(101)).clone();
        reply.reply = Some(Box::new(bks_core::ReplyParent {
            author: root.author.display_name.clone(),
            text: root.raw_text.clone(),
            elements: root.elements.clone(),
            parent_id: Some(root.id.clone()),
            thread_root_id: Some(root.id.clone()),
        }));
        channel.update(cx, |channel, cx| {
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::Message(root)),
                cx,
            );
            channel.push(
                crate::source_hub::DeliveredEvent::live(ChatEvent::Message(Arc::new(reply))),
                cx,
            );
        });
        app.view.update(cx, |view, cx| {
            view.open_thread_panel("101", gpui::point(px(300.), px(420.)), cx);
        });
    });
    app.draw();
    assert!(app.cx.debug_bounds("thread-panel-card").is_some());
    app.click("thread-panel-card");
    app.cx.update(|_, cx| {
        assert!(
            app.view.read(cx).thread.panel.is_some(),
            "clicking inside thread panel card must not dismiss it"
        );
    });
    app.cx
        .simulate_click(gpui::point(px(10.), px(10.)), Modifiers::default());
    app.draw();
    app.cx.update(|_, cx| {
        assert!(
            app.view.read(cx).thread.panel.is_none(),
            "clicking backdrop must dismiss thread panel"
        );
    });
}
