//! OS desktop notifications, gated on category preferences, Streamer Mode,
//! and Backseater not currently holding desktop focus.

use crate::settings::ToastKind;

#[cfg(windows)]
const TOAST_QUEUE_CAPACITY: usize = 16;

/// Sends a desktop notification when enabled for `kind`, Streamer Mode is off,
/// and the Backseater window is unfocused/minimized.
pub(crate) fn notify(kind: ToastKind, title: &str, body: &str) {
    if !crate::settings::toast_enabled_for(kind) || crate::streamer_mode::is_active() {
        return;
    }
    if is_app_focused() {
        return;
    }
    dispatch_toast(title, body);
}

/// Signals the background toast worker thread to remove any active tray icon,
/// destroy its message-only window, and exit cleanly.
pub fn shutdown() {
    #[cfg(windows)]
    shutdown_worker();
}

/// Re-arms desktop toasts after a [`shutdown`] that did not end up exiting the
/// process (e.g. a failed update restart). The worker thread will respawn lazily
/// on the next notification.
pub(crate) fn resume() {
    #[cfg(windows)]
    resume_worker();
}

/// Encodes `text` into `buf` as NUL-terminated UTF-16 without splitting scalar
/// values or overflowing `buf`.
pub(crate) fn write_utf16_z(text: &str, buf: &mut [u16]) {
    let Some(limit) = buf.len().checked_sub(1) else {
        return;
    };
    let mut pos = 0usize;
    let mut tmp = [0u16; 2];
    for ch in text.chars() {
        let encoded = ch.encode_utf16(&mut tmp);
        if pos + encoded.len() > limit {
            break;
        }
        buf[pos..pos + encoded.len()].copy_from_slice(encoded);
        pos += encoded.len();
    }
    buf[pos..].fill(0);
}

#[cfg(windows)]
fn is_app_focused() -> bool {
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId, IsIconic,
    };

    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_invalid() || unsafe { IsIconic(hwnd) }.as_bool() {
        return false;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    pid == unsafe { GetCurrentProcessId() }
}

#[cfg(not(windows))]
fn is_app_focused() -> bool {
    false
}

#[cfg(windows)]
enum WorkerState {
    Uninit,
    Running {
        tx: std::sync::mpsc::SyncSender<(String, String)>,
        handle: Option<std::thread::JoinHandle<()>>,
    },
    Stopped,
}

#[cfg(windows)]
static WORKER: std::sync::Mutex<WorkerState> = std::sync::Mutex::new(WorkerState::Uninit);

#[cfg(windows)]
static SHUTDOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(windows)]
fn dispatch_toast(title: &str, body: &str) {
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;

    if SHUTDOWN.load(Ordering::Acquire) {
        return;
    }

    let mut guard = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    let tx = match &mut *guard {
        WorkerState::Uninit => {
            let (tx, rx) = mpsc::sync_channel::<(String, String)>(TOAST_QUEUE_CAPACITY);
            let handle = std::thread::Builder::new()
                .name("bks-toast".into())
                .spawn(move || toast_worker(rx))
                .ok();
            *guard = WorkerState::Running { tx, handle };
            match &*guard {
                WorkerState::Running { tx, .. } => tx,
                _ => unreachable!(),
            }
        }
        WorkerState::Running { tx, .. } => tx,
        WorkerState::Stopped => return,
    };
    let _ = tx.try_send((title.to_string(), body.to_string()));
}

#[cfg(windows)]
fn shutdown_worker() {
    use std::sync::atomic::Ordering;

    SHUTDOWN.store(true, Ordering::Release);
    let running = {
        let mut guard = WORKER.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *guard, WorkerState::Stopped)
    };
    if let WorkerState::Running { tx, handle } = running {
        // Dropping `tx` disconnects `rx` immediately, waking `recv` / `recv_timeout`
        // so `NIM_DELETE` + `DestroyWindow` always run before process exit.
        drop(tx);
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

#[cfg(windows)]
fn resume_worker() {
    use std::sync::atomic::Ordering;

    let mut guard = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    if matches!(*guard, WorkerState::Stopped) {
        *guard = WorkerState::Uninit;
    }
    SHUTDOWN.store(false, Ordering::Release);
}

#[cfg(windows)]
fn toast_worker(rx: std::sync::mpsc::Receiver<(String, String)>) {
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Shell::{
        NIF_ICON, NIF_INFO, NIF_TIP, NIIF_INFO, NIIF_NOSOUND, NIM_ADD, NIM_DELETE, NIM_MODIFY,
        NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, HWND_MESSAGE, IDI_APPLICATION, LoadIconW, WINDOW_EX_STYLE,
        WINDOW_STYLE,
    };
    use windows::core::w;

    let hinstance = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("STATIC"),
            w!("BackseaterToast"),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance.into()),
            None,
        )
    }
    .unwrap_or(HWND::default());
    if hwnd.is_invalid() {
        return;
    }

    let hicon = unsafe { LoadIconW(None, IDI_APPLICATION) }.unwrap_or_default();
    let mut icon_added = false;

    loop {
        let msg = if icon_added {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(msg) => Some(msg),
                Err(mpsc_timeout) => {
                    if matches!(mpsc_timeout, std::sync::mpsc::RecvTimeoutError::Timeout) {
                        let nid = NOTIFYICONDATAW {
                            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                            hWnd: hwnd,
                            uID: 1,
                            ..Default::default()
                        };
                        unsafe {
                            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                        }
                        icon_added = false;
                        continue;
                    }
                    None
                }
            }
        } else {
            rx.recv().ok()
        };

        if SHUTDOWN.load(Ordering::Acquire) {
            break;
        }
        let Some((title, body)) = msg else {
            break;
        };

        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_INFO | NIF_TIP,
            hIcon: hicon,
            dwInfoFlags: NIIF_INFO | NIIF_NOSOUND,
            ..Default::default()
        };
        write_utf16_z("Backseater", &mut nid.szTip);
        if body.trim().is_empty() {
            write_utf16_z("Backseater", &mut nid.szInfoTitle);
            write_utf16_z(
                if title.trim().is_empty() {
                    "Notification"
                } else {
                    &title
                },
                &mut nid.szInfo,
            );
        } else {
            write_utf16_z(&title, &mut nid.szInfoTitle);
            write_utf16_z(&body, &mut nid.szInfo);
        }

        unsafe {
            if !icon_added {
                icon_added = Shell_NotifyIconW(NIM_ADD, &nid).as_bool();
            } else {
                let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
            }
        }
    }

    if icon_added {
        let nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            ..Default::default()
        };
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

#[cfg(not(windows))]
fn dispatch_toast(_title: &str, _body: &str) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_utf16_z_truncates_and_terminates_cleanly() {
        let mut small = [0xFFFFu16; 4];
        write_utf16_z("hello", &mut small);
        assert_eq!(&small, &[b'h' as u16, b'e' as u16, b'l' as u16, 0]);

        // An emoji (2 UTF-16 code units) must not split across the boundary.
        let mut sur = [0xFFFFu16; 4];
        write_utf16_z("ab🚀c", &mut sur);
        assert_eq!(&sur, &[b'a' as u16, b'b' as u16, 0, 0]);
    }
}
