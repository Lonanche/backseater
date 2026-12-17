//! Shared window placement and lifecycle for panels with their own view state.
//! Create these from a plain App context: opening a window renders it immediately.

use gpui::prelude::*;
use gpui::{
    AnyWindowHandle, App, Bounds, DisplayId, Entity, FocusHandle, Global, KeyBinding, Pixels, Size,
    TitlebarOptions, WeakEntity, Window, WindowBounds, WindowOptions, div, point,
};
use gpui_component::Root;

gpui::actions!(child_window, [CloseWindow]);

struct ChildWindowKeymapInstalled;
impl Global for ChildWindowKeymapInstalled {}

fn ensure_keybindings(cx: &mut App) {
    if !cx.has_global::<ChildWindowKeymapInstalled>() {
        cx.set_global(ChildWindowKeymapInstalled);
        cx.bind_keys([KeyBinding::new("escape", CloseWindow, Some("ChildWindow"))]);
    }
}

struct ChildWindowShell<V: Render + 'static> {
    view: Entity<V>,
    focus_handle: FocusHandle,
}

impl<V: Render + 'static> Render for ChildWindowShell<V> {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        // Un-stick hover state once for every owned child window root instead of
        // repeating this inside each child view's `render`.
        crate::stale_hover::clear(window, cx);
        // Keep focus anchored inside this child shell so Escape still triggers
        // `CloseWindow` when an inner control (e.g. a category input) unmounts
        // or focus is cleared after a modal closes.
        if window.focused(cx).is_none() {
            window.focus(&self.focus_handle, cx);
        } else {
            let focus_handle = self.focus_handle.clone();
            window.defer(cx, move |window, cx| {
                let stale = window
                    .focused(cx)
                    .is_none_or(|cur| !cur.is_rendered(window));
                if stale {
                    window.focus(&focus_handle, cx);
                }
            });
        }
        div()
            .key_context("ChildWindow")
            .track_focus(&self.focus_handle)
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    if window.focused(cx).is_none() {
                        this.focus_handle.focus(window, cx);
                    }
                }),
            )
            .on_action(|_: &CloseWindow, window, _| window.remove_window())
            .size_full()
            .child(self.view.clone())
    }
}

/// The parent window's screen bounds and display id, used to position a child
/// window over it (see [`open_owned`] for why the display id must travel along). A
/// closed/invalid handle yields defaults (an empty rect on the primary display).
pub fn parent_bounds(parent: AnyWindowHandle, cx: &mut App) -> (Bounds<Pixels>, Option<DisplayId>) {
    parent
        .update(cx, |_, window, cx| {
            (window.bounds(), window.display(cx).map(|d| d.id()))
        })
        .unwrap_or_default()
}

/// The display id a child window at `bounds` should open on: hit-test the
/// bounds' center against the actual displays (so a parent straddling two
/// monitors still opens the child on the right one), falling back to
/// `parent_display`. ⚠️ This must be passed to `WindowOptions` — see [`open_owned`]
/// for the "opens big in the wrong place" bug that omitting it causes.
pub fn resolve_display(
    bounds: Bounds<Pixels>,
    parent_display: Option<DisplayId>,
    cx: &App,
) -> Option<DisplayId> {
    cx.displays()
        .into_iter()
        .find(|d| d.bounds().contains(&bounds.center()))
        .map(|d| d.id())
        .or(parent_display)
}

/// A rect of `size` centered on `parent` — child windows always open on top of
/// the chat window; the user drags them away from there.
pub fn centered_on(parent: Bounds<Pixels>, size: Size<Pixels>) -> Bounds<Pixels> {
    Bounds {
        origin: parent.center() - point(size.width / 2., size.height / 2.),
        size,
    }
}

/// Retitles (when `title` is given) and focuses an already-open child window.
/// Returns whether the handle was still alive — `false` means the user closed
/// the window under us and the caller should open a fresh one. The shared
/// "reuse" half of every open-or-focus site (usercard, viewer list, mentions).
pub fn focus_existing(handle: AnyWindowHandle, title: Option<&str>, cx: &mut App) -> bool {
    handle
        .update(cx, |_, window, _| {
            if let Some(title) = title {
                window.set_window_title(title);
            }
            window.activate_window();
        })
        .is_ok()
}

/// Opens a panel whose state and inputs belong to its own view and window.
#[allow(clippy::too_many_arguments)]
pub async fn open_owned<V: Render + 'static>(
    title: &str,
    size: Size<Pixels>,
    min_size: Size<Pixels>,
    parent: AnyWindowHandle,
    persist: Option<&'static str>,
    build: impl FnOnce(&mut Window, &mut gpui::Context<V>) -> V + 'static,
    cx: &mut gpui::AsyncApp,
) -> anyhow::Result<(AnyWindowHandle, Entity<V>)> {
    let title = title.to_owned();
    let (bounds, display_id) = cx.update(|cx| {
        ensure_keybindings(cx);
        let (parent_bounds, parent_display) = parent_bounds(parent, cx);
        let bounds = persist
            .and_then(|key| crate::window_state::child_bounds(key, cx))
            .unwrap_or_else(|| centered_on(parent_bounds, size));
        let display_id = resolve_display(bounds, parent_display, cx);
        (bounds, display_id)
    });
    let content = std::rc::Rc::new(std::cell::RefCell::new(None));
    let content_slot = content.clone();
    let handle = cx
        .open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                display_id,
                titlebar: Some(TitlebarOptions {
                    title: Some(title.into()),
                    ..Default::default()
                }),
                window_min_size: Some(min_size),
                is_minimizable: false,
                ..Default::default()
            },
            move |window, cx| {
                let view = cx.new(|cx| {
                    if let Some(key) = persist {
                        cx.observe_window_bounds(window, move |_, window, cx| {
                            crate::window_state::child_changed(
                                key,
                                window.window_bounds().get_bounds(),
                                cx,
                            );
                        })
                        .detach();
                    }
                    build(window, cx)
                });
                *content_slot.borrow_mut() = Some(view.clone());
                let focus_handle = cx.focus_handle();
                if window.focused(cx).is_none() {
                    window.focus(&focus_handle, cx);
                }
                let shell = cx.new(|_| ChildWindowShell { view, focus_handle });
                cx.new(|cx| Root::new(shell, window, cx))
            },
        )
        .await?;
    let view = content
        .borrow_mut()
        .take()
        .expect("window content initialized");
    Ok((handle.into(), view))
}

/// Geometry and metadata passed to [`ChildWindowSlot::open_or_focus`].
pub struct ChildWindowSpec {
    pub title: String,
    pub size: Size<Pixels>,
    pub min_size: Size<Pixels>,
    pub parent: AnyWindowHandle,
    pub persist: Option<&'static str>,
}

/// Owns the lifecycle of one secondary child window (`handle`, weak `view`,
/// in-flight `opening` guard, and optional coalesced `pending` payload `P`).
///
/// Centralizes focus-existing reuse, coalescing rapid re-opens while an async
/// window creation is in flight, automatic `observe_release` cleanup when the
/// user closes the window, and explicit teardown via [`close`](Self::close).
pub struct ChildWindowSlot<V: Render + 'static, P: 'static = ()> {
    window: Option<AnyWindowHandle>,
    view: Option<WeakEntity<V>>,
    opening: bool,
    pending: Option<P>,
}

impl<V: Render + 'static, P: 'static> Default for ChildWindowSlot<V, P> {
    fn default() -> Self {
        Self {
            window: None,
            view: None,
            opening: false,
            pending: None,
        }
    }
}

impl<V: Render + 'static, P: 'static> ChildWindowSlot<V, P> {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn window(&self) -> Option<AnyWindowHandle> {
        self.window
    }

    pub fn view(&self) -> Option<Entity<V>> {
        self.view.as_ref().and_then(WeakEntity::upgrade)
    }

    pub fn is_opening(&self) -> bool {
        self.opening
    }

    pub fn set_title(&self, title: &str, cx: &mut App) {
        if let Some(handle) = self.window {
            let _ = handle.update(cx, |_, window, _| window.set_window_title(title));
        }
    }

    /// Closes the child window (if open) and clears the slot state.
    pub fn close(&mut self, cx: &mut App) {
        self.view = None;
        self.pending = None;
        if let Some(handle) = self.window.take() {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
    }

    /// Reuses an existing child window (calling `on_reuse`), coalesces `payload`
    /// into `pending` if a window open is already in flight, or asynchronously
    /// opens a new owned child window via [`open_owned`], installs
    /// `observe_release` cleanup, and runs `on_opened` with any coalesced
    /// `pending` payload.
    #[allow(clippy::too_many_arguments)]
    pub fn open_or_focus<Owner: 'static>(
        owner: &mut Owner,
        slot: fn(&mut Owner) -> &mut Self,
        spec: ChildWindowSpec,
        payload: P,
        on_reuse: impl FnOnce(&mut Owner, AnyWindowHandle, Entity<V>, P, &mut gpui::Context<Owner>),
        build: impl FnOnce(P, &mut Window, &mut gpui::Context<V>) -> V + 'static,
        on_opened: impl FnOnce(Entity<Owner>, AnyWindowHandle, Entity<V>, Option<P>, &mut App) + 'static,
        cx: &mut gpui::Context<Owner>,
    ) {
        let existing = {
            let s = slot(owner);
            s.window.zip(s.view.as_ref().and_then(WeakEntity::upgrade))
        };
        if let Some((handle, view)) = existing {
            if focus_existing(handle, Some(&spec.title), cx) {
                let s = slot(owner);
                s.opening = false;
                s.pending = None;
                on_reuse(owner, handle, view, payload, cx);
                return;
            }
            let s = slot(owner);
            s.window = None;
            s.view = None;
        }
        let s = slot(owner);
        if s.opening {
            s.pending = Some(payload);
            return;
        }
        s.opening = true;
        s.pending = None;
        let weak_owner = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let opened = open_owned(
                &spec.title,
                spec.size,
                spec.min_size,
                spec.parent,
                spec.persist,
                move |window, cx| build(payload, window, cx),
                cx,
            )
            .await;
            match opened {
                Ok((handle, view)) => {
                    cx.update(|cx| {
                        let Some(owner_entity) = weak_owner.upgrade() else {
                            let _ = handle.update(cx, |_, window, _| window.remove_window());
                            return;
                        };
                        let coalesced = owner_entity.update(cx, |owner, cx| {
                            let s = slot(owner);
                            s.opening = false;
                            let coalesced = s.pending.take();
                            s.window = Some(handle);
                            s.view = Some(view.downgrade());
                            cx.observe_release(&view, move |owner, _, cx| {
                                let s = slot(owner);
                                if s.window == Some(handle) {
                                    s.window = None;
                                    s.view = None;
                                    cx.notify();
                                }
                            })
                            .detach();
                            coalesced
                        });
                        on_opened(owner_entity, handle, view, coalesced, cx);
                    });
                }
                Err(error) => {
                    cx.update(|cx| {
                        if let Some(owner_entity) = weak_owner.upgrade() {
                            owner_entity.update(cx, |owner, _| {
                                let s = slot(owner);
                                s.opening = false;
                                s.pending = None;
                            });
                        }
                    });
                    tracing::warn!("could not open child window {}: {error:#}", spec.title);
                }
            }
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext, px};

    struct DummyView;
    impl Render for DummyView {
        fn render(
            &mut self,
            _window: &mut Window,
            _cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            div()
        }
    }

    #[gpui::test]
    async fn escape_closes_owned_child_window_only(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let parent = cx.add_window(|window, cx| {
            let view = cx.new(|_| DummyView);
            Root::new(view, window, cx)
        });
        let mut async_cx = cx.to_async();
        let (child_handle, _) = open_owned(
            "Child",
            gpui::size(px(300.), px(200.)),
            gpui::size(px(200.), px(150.)),
            parent.into(),
            None,
            |_, _| DummyView,
            &mut async_cx,
        )
        .await
        .unwrap();
        assert_eq!(cx.update(|cx| cx.windows().len()), 2);

        let mut parent_visual = VisualTestContext::from_window(parent.into(), cx);
        parent_visual.update(|window, cx| window.draw(cx).clear(cx));
        parent_visual.simulate_keystrokes("escape");
        parent_visual.run_until_parked();
        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            2,
            "Escape on a non-child window must not close the child window"
        );

        let mut child_visual = VisualTestContext::from_window(child_handle, cx);
        child_visual.update(|window, cx| window.draw(cx).clear(cx));
        child_visual.simulate_keystrokes("escape");
        child_visual.run_until_parked();
        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            1,
            "Escape in the child window should trigger CloseWindow"
        );
    }

    struct SwapFocusView {
        show_input: bool,
        child_focus: FocusHandle,
    }

    impl Render for SwapFocusView {
        fn render(
            &mut self,
            _window: &mut Window,
            _cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            let mut root = div().size_full();
            if self.show_input {
                root = root.child(div().track_focus(&self.child_focus));
            }
            root
        }
    }

    #[gpui::test]
    async fn escape_still_closes_child_window_after_focused_control_unmounts(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_component::init);
        let parent = cx.add_window(|window, cx| {
            let view = cx.new(|_| DummyView);
            Root::new(view, window, cx)
        });
        let child_focus = cx.update(|cx| cx.focus_handle());
        let focus_clone = child_focus.clone();
        let mut async_cx = cx.to_async();
        let (child_handle, child_view) = open_owned(
            "Child",
            gpui::size(px(300.), px(200.)),
            gpui::size(px(200.), px(150.)),
            parent.into(),
            None,
            move |window, cx| {
                focus_clone.focus(window, cx);
                SwapFocusView {
                    show_input: true,
                    child_focus: focus_clone,
                }
            },
            &mut async_cx,
        )
        .await
        .unwrap();

        let mut child_visual = VisualTestContext::from_window(child_handle, cx);
        child_visual.update(|window, cx| window.draw(cx).clear(cx));
        child_visual.update(|window, cx| {
            assert!(child_focus.is_focused(window));
            child_view.update(cx, |v, cx| {
                v.show_input = false;
                cx.notify();
            });
            window.refresh();
            window.draw(cx).clear(cx);
        });
        child_visual.run_until_parked();
        child_visual.simulate_keystrokes("escape");
        child_visual.run_until_parked();
        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            1,
            "Escape should still close the child window after its focused child unmounted"
        );
    }

    struct PayloadChild {
        value: String,
    }

    impl Render for PayloadChild {
        fn render(
            &mut self,
            _window: &mut Window,
            _cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            div()
        }
    }

    struct SlotHost {
        parent: AnyWindowHandle,
        slot: ChildWindowSlot<PayloadChild, String>,
        reuse_count: usize,
    }

    impl Render for SlotHost {
        fn render(
            &mut self,
            _window: &mut Window,
            _cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            div()
        }
    }

    impl SlotHost {
        fn open(&mut self, value: &str, cx: &mut gpui::Context<Self>) {
            ChildWindowSlot::open_or_focus(
                self,
                |this| &mut this.slot,
                ChildWindowSpec {
                    title: format!("Child - {value}"),
                    size: gpui::size(px(300.), px(200.)),
                    min_size: gpui::size(px(200.), px(150.)),
                    parent: self.parent,
                    persist: None,
                },
                value.to_string(),
                |this, _, view, payload, cx| {
                    this.reuse_count += 1;
                    view.update(cx, |v, _| v.value = payload);
                },
                |payload, _, _| PayloadChild { value: payload },
                |_, handle, view, pending, cx| {
                    if let Some(pending) = pending {
                        let _ = handle.update(cx, |_, window, _| {
                            window.set_window_title(&format!("Child - {pending}"));
                        });
                        view.update(cx, |v, _| v.value = pending);
                    }
                },
                cx,
            );
        }
    }

    #[gpui::test]
    async fn child_window_slot_coalesces_pending_reuses_and_clears_on_close(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_component::init);
        let mut host = None;
        let parent = cx.add_window(|window, cx| {
            let h = cx.new(|_| SlotHost {
                parent: window.window_handle(),
                slot: ChildWindowSlot::new(),
                reuse_count: 0,
            });
            host = Some(h.clone());
            Root::new(h, window, cx)
        });
        let host = host.unwrap();
        let mut visual = VisualTestContext::from_window(parent.into(), cx);

        // First open starts async task; second open while in flight coalesces into `pending`.
        visual.update(|_, cx| {
            host.update(cx, |h, cx| {
                h.open("first", cx);
                assert!(h.slot.is_opening());
                h.open("second", cx);
                assert!(h.slot.is_opening());
            });
        });
        visual.run_until_parked();

        let child_handle = visual.update(|_, cx| {
            let h = host.read(cx);
            assert!(!h.slot.is_opening());
            assert_eq!(h.reuse_count, 0);
            let child = h.slot.view().expect("child view registered");
            assert_eq!(
                child.read(cx).value,
                "second",
                "pending payload must be applied after async open completes"
            );
            h.slot.window().expect("child window handle registered")
        });
        assert_eq!(cx.update(|cx| cx.windows().len()), 2);

        // Re-opening while alive focuses & reuses existing child instead of opening a third window.
        visual.update(|_, cx| {
            host.update(cx, |h, cx| h.open("third", cx));
        });
        visual.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows().len()), 2);
        visual.update(|_, cx| {
            let h = host.read(cx);
            assert_eq!(h.reuse_count, 1);
            assert_eq!(h.slot.view().unwrap().read(cx).value, "third");
        });

        // Closing the child window clears the slot via observe_release.
        let mut child_visual = VisualTestContext::from_window(child_handle, cx);
        child_visual.update(|window, cx| window.draw(cx).clear(cx));
        child_visual.simulate_keystrokes("escape");
        child_visual.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
        visual.update(|_, cx| {
            let h = host.read(cx);
            assert!(h.slot.window().is_none());
            assert!(h.slot.view().is_none());
        });

        // Re-opening after close works cleanly, and explicit `close` tears it down.
        visual.update(|_, cx| {
            host.update(cx, |h, cx| h.open("fourth", cx));
        });
        visual.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows().len()), 2);
        visual.update(|_, cx| {
            host.update(cx, |h, cx| h.slot.close(cx));
        });
        visual.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
        visual.update(|_, cx| {
            let h = host.read(cx);
            assert!(h.slot.window().is_none());
            assert!(h.slot.view().is_none());
        });
    }
}
