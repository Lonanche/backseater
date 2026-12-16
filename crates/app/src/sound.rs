//! Alert sound playback (bundled `ping.wav` + custom `.wav`/`.mp3`/`.ogg`
//! files with per-category volume), gated on streamer mode.

use crate::settings::SoundKind;

static DEFAULT_PING: &[u8] = include_bytes!("../assets/sounds/ping.wav");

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
fn play_source(path: Option<&str>, volume: f32) {
    let volume = volume.clamp(0.0, 1.0);
    if volume <= 0.001 {
        return;
    }
    let Some(path) = path.map(str::trim).filter(|p| !p.is_empty()) else {
        play_wav_bytes(DEFAULT_PING, volume);
        return;
    };
    let path_ref = std::path::Path::new(path);
    let is_wav = path_ref
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("wav"));
    if is_wav
        && let Ok(bytes) = std::fs::read(path_ref)
        && play_wav_bytes(&bytes, volume)
    {
        return;
    }
    if path_ref.exists() && play_media_file(path_ref, volume) {
        return;
    }
    play_wav_bytes(DEFAULT_PING, volume);
}

#[cfg(windows)]
fn play_wav_bytes(bytes: &[u8], volume: f32) -> bool {
    use std::sync::{Mutex, OnceLock};
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
    use windows::core::PCWSTR;

    static ACTIVE_WAV: OnceLock<Mutex<Vec<u8>>> = OnceLock::new();
    let Some(scaled) = scale_wav_pcm(bytes, volume) else {
        return false;
    };
    let lock = ACTIVE_WAV.get_or_init(|| Mutex::new(Vec::new()));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    // Stop any currently playing async memory buffer before replacing its bytes.
    unsafe {
        let _ = PlaySoundW(PCWSTR::null(), None, SND_ASYNC);
    }
    *guard = scaled;
    let ok = unsafe {
        PlaySoundW(
            PCWSTR(guard.as_ptr().cast()),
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
fn play_media_file(path: &std::path::Path, volume: f32) -> bool {
    use std::sync::OnceLock;
    use std::sync::mpsc;

    static TX: OnceLock<mpsc::Sender<(std::path::PathBuf, f32)>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<(std::path::PathBuf, f32)>();
        std::thread::Builder::new()
            .name("bks-sound".into())
            .spawn(move || media_player_thread(rx))
            .ok();
        tx
    });
    tx.send((path.to_path_buf(), volume)).is_ok()
}

#[cfg(windows)]
fn media_player_thread(rx: std::sync::mpsc::Receiver<(std::path::PathBuf, f32)>) {
    use windows::Foundation::Uri;
    use windows::Media::Core::MediaSource;
    use windows::Media::Playback::MediaPlayer;
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
    use windows::core::HSTRING;

    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
    let Ok(player) = MediaPlayer::new() else {
        tracing::debug!("failed to initialize WinRT MediaPlayer for custom audio");
        return;
    };
    while let Ok((path, volume)) = rx.recv() {
        let Some(uri_str) = file_uri_for_path(&path) else {
            play_wav_bytes(DEFAULT_PING, volume);
            continue;
        };
        let Ok(uri) = Uri::CreateUri(&HSTRING::from(uri_str)) else {
            play_wav_bytes(DEFAULT_PING, volume);
            continue;
        };
        let Ok(source) = MediaSource::CreateFromUri(&uri) else {
            play_wav_bytes(DEFAULT_PING, volume);
            continue;
        };
        let _ = player.SetVolume(f64::from(volume.clamp(0.0, 1.0)));
        if player.SetSource(&source).is_ok() {
            let _ = player.Play();
        } else {
            play_wav_bytes(DEFAULT_PING, volume);
        }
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
