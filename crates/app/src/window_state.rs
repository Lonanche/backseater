//! Persisted window geometry: the main window and the usercard window reopen
//! at the position/size the user left them (saved to
//! `<config>/backseater/windows.json`).
//!
//! Observers ([`main_changed`] / [`child_changed`]) record every move/resize
//! into a process-wide snapshot; disk writes are debounced via a single
//! replaceable GPUI [`Task`] (a drag fires a burst of bounds events) and routed
//! through [`crate::storage::save_async`], then [`flush`]ed when a window closes
//! so nothing is lost to an in-flight debounce at quit. Saved bounds whose
//! center is no longer on any connected display are ignored at open (monitor
//! unplugged) — the window falls back to its default placement.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use gpui::{App, Bounds, Global, Pixels, Point, Size, Task, WindowBounds, WindowOptions, px};
use gpui_component::TitleBar;
use serde::{Deserialize, Serialize};

/// Smallest the main window may be shrunk to (a hard floor so the tab strip +
/// title bar controls always fit).
const MAIN_MIN_SIZE: Size<Pixels> = Size {
    width: px(480.),
    height: px(320.),
};

const STORE_NAME: &str = "windows";
/// Coalesces the burst of bounds events a drag/resize fires into one write.
const SAVE_DEBOUNCE: Duration = Duration::from_millis(750);

/// One window's saved rect, in the same logical-pixel screen coordinates gpui's
/// `window_bounds()` reports and `WindowOptions::window_bounds` accepts.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedBounds {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl From<Bounds<Pixels>> for SavedBounds {
    fn from(b: Bounds<Pixels>) -> Self {
        Self {
            x: b.origin.x.into(),
            y: b.origin.y.into(),
            w: b.size.width.into(),
            h: b.size.height.into(),
        }
    }
}

impl SavedBounds {
    pub fn to_bounds(self) -> Bounds<Pixels> {
        Bounds {
            origin: Point {
                x: px(self.x),
                y: px(self.y),
            },
            size: Size {
                width: px(self.w),
                height: px(self.h),
            },
        }
    }
}

/// Everything persisted to `windows.json`. `main` holds the main window's
/// *restore* bounds (its windowed rect even while maximized — that's what
/// gpui's `window_bounds()` reports); child windows are keyed by a stable name
/// (today just the usercard).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct WindowStates {
    main: Option<SavedBounds>,
    main_maximized: bool,
    children: HashMap<String, SavedBounds>,
}

struct WindowStateStore {
    states: WindowStates,
    dirty: bool,
}

static STATE: OnceLock<Mutex<WindowStateStore>> = OnceLock::new();

#[derive(Default)]
struct DebouncedSaveSlot {
    task: Option<Task<()>>,
}

impl Global for DebouncedSaveSlot {}

fn lock_state() -> MutexGuard<'static, WindowStateStore> {
    STATE
        .get_or_init(|| {
            let states = match crate::storage::load::<WindowStates>(STORE_NAME) {
                Ok(Some(states)) => states,
                Ok(None) => WindowStates::default(),
                Err(err) => {
                    tracing::warn!("failed to load window bounds (using defaults): {err:#}");
                    WindowStates::default()
                }
            };
            Mutex::new(WindowStateStore {
                states,
                dirty: false,
            })
        })
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// `WindowOptions` for opening the main window: the saved bounds (and maximized
/// state) when they're still on a connected display, else the defaults.
pub fn main_window_options(cx: &mut App) -> WindowOptions {
    let (saved, maximized) = {
        let s = lock_state();
        (s.states.main, s.states.main_maximized)
    };
    // Transparent OS caption + a min size: the kit `TitleBar` draws our own
    // caption (login status + gear), and on Windows still hands the min/max/close
    // buttons back to the OS via `window_control_area`.
    let base = WindowOptions {
        titlebar: Some(TitleBar::title_bar_options()),
        window_min_size: Some(MAIN_MIN_SIZE),
        ..Default::default()
    };
    let Some(bounds) = saved
        .map(SavedBounds::to_bounds)
        .filter(|b| on_screen(b, cx))
    else {
        return base;
    };
    WindowOptions {
        window_bounds: Some(if maximized {
            WindowBounds::Maximized(bounds)
        } else {
            WindowBounds::Windowed(bounds)
        }),
        // ⚠️ Without the display id, gpui validates the bounds against the
        // *primary* monitor and silently swaps them for its default bounds
        // when their center is elsewhere (same bug as `child_window::open_owned`).
        display_id: crate::child_window::resolve_display(bounds, None, cx),
        ..base
    }
}

/// The saved rect for the child window `key`, if it's still on a connected
/// display.
pub fn child_bounds(key: &str, cx: &App) -> Option<Bounds<Pixels>> {
    let saved = *lock_state().states.children.get(key)?;
    Some(saved.to_bounds()).filter(|b| on_screen(b, cx))
}

/// Whether a saved rect's center still lies on some connected display.
fn on_screen(bounds: &Bounds<Pixels>, cx: &App) -> bool {
    cx.displays()
        .into_iter()
        .any(|d| d.bounds().contains(&bounds.center()))
}

/// Records the main window's bounds after a move/resize. Takes the full
/// `WindowBounds` so a maximized window saves its restore rect + the flag
/// (reopening restores maximized with the right un-maximize size); fullscreen
/// is transient and saves as windowed at the restore rect.
pub fn main_changed(wb: WindowBounds, cx: &mut App) {
    let (bounds, maximized) = match wb {
        WindowBounds::Windowed(b) => (b, false),
        WindowBounds::Maximized(b) => (b, true),
        WindowBounds::Fullscreen(b) => (b, false),
    };
    let saved = SavedBounds::from(bounds);
    {
        let mut s = lock_state();
        if s.states.main == Some(saved) && s.states.main_maximized == maximized {
            return;
        }
        s.states.main = Some(saved);
        s.states.main_maximized = maximized;
        s.dirty = true;
    }
    save_soon(cx);
}

/// Records a child window's bounds under `key` after a move/resize.
pub fn child_changed(key: &'static str, bounds: Bounds<Pixels>, cx: &mut App) {
    let saved = SavedBounds::from(bounds);
    {
        let mut s = lock_state();
        if s.states.children.get(key) == Some(&saved) {
            return;
        }
        s.states.children.insert(key.to_string(), saved);
        s.dirty = true;
    }
    save_soon(cx);
}

fn enqueue_if_dirty() {
    let snapshot = {
        let mut s = lock_state();
        if !s.dirty {
            return;
        }
        s.dirty = false;
        s.states.clone()
    };
    if let Err(err) = crate::storage::save_async(STORE_NAME, &snapshot) {
        tracing::warn!("failed to save window bounds: {err:#}");
        lock_state().dirty = true;
    }
}

fn save_soon(cx: &mut App) {
    // Replace any pending debounce task so a continuous drag keeps at most one
    // timer alive instead of detaching a new 750ms task per pixel.
    let task = cx.spawn(async move |cx| {
        cx.background_executor().timer(SAVE_DEBOUNCE).await;
        cx.update(|cx| {
            if cx.has_global::<DebouncedSaveSlot>() {
                cx.global_mut::<DebouncedSaveSlot>().task = None;
            }
        });
        enqueue_if_dirty();
    });
    if !cx.has_global::<DebouncedSaveSlot>() {
        cx.set_global(DebouncedSaveSlot::default());
    }
    cx.global_mut::<DebouncedSaveSlot>().task = Some(task);
}

/// Enqueues the latest snapshot immediately if anything changed since the last
/// queued write, bypassing the debounce timer. Called on every window close (and
/// before restart) ahead of [`crate::storage::flush_all`] so a close or quit
/// can't outrun the debounce.
pub fn flush() {
    enqueue_if_dirty();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_bounds_round_trip_preserves_geometry() {
        let orig = Bounds {
            origin: Point {
                x: px(120.5),
                y: px(-40.0),
            },
            size: Size {
                width: px(1280.0),
                height: px(720.0),
            },
        };
        let saved = SavedBounds::from(orig);
        assert_eq!(saved.to_bounds(), orig);
    }

    #[gpui::test]
    fn save_soon_replaces_single_debounce_task(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            save_soon(cx);
            assert!(cx.global::<DebouncedSaveSlot>().task.is_some());
            // Calling again replaces the previous task rather than accumulating detached tasks.
            save_soon(cx);
            assert!(cx.global::<DebouncedSaveSlot>().task.is_some());
            // Cancelling the slot leaves no pending task.
            cx.global_mut::<DebouncedSaveSlot>().task = None;
            assert!(cx.global::<DebouncedSaveSlot>().task.is_none());
        });
    }
}
