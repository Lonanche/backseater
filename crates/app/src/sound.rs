//! Alert sound playback (bundled `ping.wav` + custom `.wav`/`.mp3`/`.ogg`
//! files with per-category volume), gated on streamer mode.

use crate::settings::SoundKind;

static DEFAULT_PING: &[u8] = include_bytes!("../assets/sounds/ping.wav");

#[cfg(windows)]
const SOUND_QUEUE_CAPACITY: usize = 4;

/// Plays the configured alert sound for `kind` unless streamer mode is muting sounds.
pub(crate) fn play(kind: SoundKind) {
    if crate::streamer_mode::is_active() && crate::settings::streamer_mute_sounds() {
        return;
    }
    let cfg = crate::settings::sound_config(kind);
    play_source(cfg.path.as_deref(), cfg.volume);
}

/// Previews a custom or default sound from Settings (bypasses streamer-mode mute).
pub(crate) fn preview(path: Option<&str>, volume: f32) {
    play_source(path, volume);
}

/// Signals the background sound worker thread to stop playback and exit cleanly.
pub fn shutdown() {
    #[cfg(windows)]
    shutdown_worker();
}

/// Re-arms sound playback after a [`shutdown`] that did not end up exiting the
/// process (e.g. a failed update restart). The worker thread will respawn lazily
/// on the next sound request.
pub(crate) fn resume() {
    #[cfg(windows)]
    resume_worker();
}

/// Scales uncompressed PCM (8-bit unsigned or 16-bit signed) WAV data by
/// `volume` (`0.0..=1.0`). Returns `None` if `bytes` is not a valid PCM WAV.
pub(crate) fn scale_wav_pcm(bytes: &[u8], volume: f32) -> Option<Vec<u8>> {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let volume = volume.clamp(0.0, 1.0);
    let mut pos = 12usize;
    let mut bits_per_sample: Option<u16> = None;
    let mut data_range: Option<(usize, usize)> = None;

    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().ok()?) as usize;
        let payload_start = pos + 8;
        let payload_end = payload_start.checked_add(size)?;
        if payload_end > bytes.len() {
            return None;
        }
        if id == b"fmt " && size >= 16 {
            let audio_format = u16::from_le_bytes([bytes[payload_start], bytes[payload_start + 1]]);
            if audio_format != 1 {
                return None;
            }
            bits_per_sample = Some(u16::from_le_bytes([
                bytes[payload_start + 14],
                bytes[payload_start + 15],
            ]));
        } else if id == b"data" {
            data_range = Some((payload_start, payload_end));
        }
        pos = payload_end + (size & 1);
    }

    let (start, end) = data_range?;
    let bits = bits_per_sample?;
    if !matches!(bits, 8 | 16) {
        return None;
    }
    let mut out = bytes.to_vec();
    if (volume - 1.0).abs() < f32::EPSILON {
        return Some(out);
    }
    match bits {
        8 => {
            for b in &mut out[start..end] {
                let centered = (*b as i16) - 128;
                let scaled = (centered as f32 * volume).round().clamp(-128.0, 127.0) as i16;
                *b = (scaled + 128) as u8;
            }
        }
        16 => {
            for pair in out[start..end].as_chunks_mut::<2>().0 {
                let sample = i16::from_le_bytes(*pair);
                let scaled = (sample as f32 * volume)
                    .round()
                    .clamp(i16::MIN as f32, i16::MAX as f32) as i16;
                *pair = scaled.to_le_bytes();
            }
        }
        _ => return None,
    }
    Some(out)
}

#[cfg(windows)]
struct SoundRequest {
    path: Option<std::path::PathBuf>,
    volume: f32,
}

#[cfg(windows)]
enum WorkerState {
    Uninit,
    Running {
        tx: std::sync::mpsc::SyncSender<SoundRequest>,
        handle: Option<std::thread::JoinHandle<()>>,
    },
    Stopped,
}

#[cfg(windows)]
static WORKER: std::sync::Mutex<WorkerState> = std::sync::Mutex::new(WorkerState::Uninit);

#[cfg(windows)]
static SHUTDOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(windows)]
fn play_source(path: Option<&str>, volume: f32) {
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;

    let volume = volume.clamp(0.0, 1.0);
    if volume <= 0.001 || SHUTDOWN.load(Ordering::Acquire) {
        return;
    }
    let path = path
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from);

    let mut guard = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    let tx = match &mut *guard {
        WorkerState::Uninit => {
            let (tx, rx) = mpsc::sync_channel::<SoundRequest>(SOUND_QUEUE_CAPACITY);
            let handle = std::thread::Builder::new()
                .name("bks-sound".into())
                .spawn(move || sound_worker_thread(rx))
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
    let _ = tx.try_send(SoundRequest { path, volume });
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
        // Dropping `tx` closes the channel immediately so an idle worker wakes up.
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
fn sound_worker_thread(rx: std::sync::mpsc::Receiver<SoundRequest>) {
    use std::sync::atomic::Ordering;
    use windows::Media::Playback::MediaPlayer;
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC};
    use windows::core::PCWSTR;

    let mut active_wav = Vec::new();
    let mut winrt_initialized = false;
    let mut player: Option<MediaPlayer> = None;

    while let Ok(req) = rx.recv() {
        if SHUTDOWN.load(Ordering::Acquire) {
            break;
        }
        play_on_worker(
            req.path.as_deref(),
            req.volume,
            &mut active_wav,
            &mut winrt_initialized,
            &mut player,
        );
    }

    // Stop any async memory-backed WAV before `active_wav` is dropped.
    unsafe {
        let _ = PlaySoundW(PCWSTR::null(), None, SND_ASYNC);
    }
}

#[cfg(windows)]
fn play_on_worker(
    path: Option<&std::path::Path>,
    volume: f32,
    active_wav: &mut Vec<u8>,
    winrt_initialized: &mut bool,
    player: &mut Option<windows::Media::Playback::MediaPlayer>,
) {
    let Some(path_ref) = path else {
        play_wav_bytes(DEFAULT_PING, volume, active_wav);
        return;
    };
    let is_wav = path_ref
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("wav"));
    if is_wav
        && let Ok(bytes) = std::fs::read(path_ref)
        && play_wav_bytes(&bytes, volume, active_wav)
    {
        return;
    }
    if path_ref.exists() && play_media_file(path_ref, volume, winrt_initialized, player) {
        return;
    }
    play_wav_bytes(DEFAULT_PING, volume, active_wav);
}

#[cfg(windows)]
fn play_wav_bytes(bytes: &[u8], volume: f32, active_wav: &mut Vec<u8>) -> bool {
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
    use windows::core::PCWSTR;

    let Some(scaled) = scale_wav_pcm(bytes, volume) else {
        return false;
    };
    // Stop any currently playing async memory buffer before replacing its bytes.
    unsafe {
        let _ = PlaySoundW(PCWSTR::null(), None, SND_ASYNC);
    }
    *active_wav = scaled;
    let ok = unsafe {
        PlaySoundW(
            PCWSTR(active_wav.as_ptr().cast()),
            None,
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        )
    };
    if !ok.as_bool() {
        tracing::debug!("alert wav failed to play");
        return false;
    }
    true
}

#[cfg(windows)]
fn play_media_file(
    path: &std::path::Path,
    volume: f32,
    winrt_initialized: &mut bool,
    player: &mut Option<windows::Media::Playback::MediaPlayer>,
) -> bool {
    use windows::Foundation::Uri;
    use windows::Media::Core::MediaSource;
    use windows::Media::Playback::MediaPlayer;
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
    use windows::core::HSTRING;

    if !*winrt_initialized {
        *winrt_initialized = true;
        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }
        match MediaPlayer::new() {
            Ok(p) => *player = Some(p),
            Err(_) => {
                tracing::debug!("failed to initialize WinRT MediaPlayer for custom audio");
                return false;
            }
        }
    }
    let Some(player) = player.as_ref() else {
        return false;
    };
    let Some(uri_str) = file_uri_for_path(path) else {
        return false;
    };
    let Ok(uri) = Uri::CreateUri(&HSTRING::from(uri_str)) else {
        return false;
    };
    let Ok(source) = MediaSource::CreateFromUri(&uri) else {
        return false;
    };
    let _ = player.SetVolume(f64::from(volume.clamp(0.0, 1.0)));
    if player.SetSource(&source).is_ok() {
        let _ = player.Play();
        true
    } else {
        false
    }
}

#[cfg(windows)]
fn file_uri_for_path(path: &std::path::Path) -> Option<String> {
    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = abs.to_string_lossy();
    let normalized = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        std::path::PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(local) = raw.strip_prefix(r"\\?\") {
        std::path::PathBuf::from(local)
    } else {
        abs
    };
    reqwest::Url::from_file_path(&normalized)
        .ok()
        .map(String::from)
}

#[cfg(not(windows))]
fn play_source(_path: Option<&str>, _volume: f32) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_wav_pcm_scales_default_ping_and_rejects_invalid_headers() {
        assert!(scale_wav_pcm(b"not-a-wav", 0.5).is_none());
        let full = scale_wav_pcm(DEFAULT_PING, 1.0).expect("bundled ping.wav is PCM");
        assert_eq!(full, DEFAULT_PING);
        let half = scale_wav_pcm(DEFAULT_PING, 0.5).expect("half scale");
        assert_eq!(half.len(), DEFAULT_PING.len());
        let silent = scale_wav_pcm(DEFAULT_PING, 0.0).expect("zero scale");
        assert_eq!(silent.len(), DEFAULT_PING.len());
        // Sample bytes past the 44-byte header should become zero at 0.0 volume.
        assert!(silent[44..].iter().all(|&b| b == 0 || b == 128));
    }
}
