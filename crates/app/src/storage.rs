//! App-owned persistence and cache paths (`<config>/backseater/<name>.json` and
//! `<cache>/backseater-cache/...`).
//!
//! Non-secret app state (settings, tabs, active tab, window bounds, emote cache)
//! lives here rather than in `bks-auth::store`, which is strictly for OAuth
//! credentials / OS keyring storage.
//!
//! Frequent UI-driven saves (`Settings::save`, `tabs::save`, `tabs::save_active`)
//! go through [`save_async`] — backed by a coalesced, generation-checked
//! latest-wins [`PersistenceWriter`] on a dedicated background thread — so UI
//! interactions (tab switch, tab drag, settings toggles) never block the GUI
//! thread on synchronous disk I/O + `fsync`. Call [`flush_all`] before exit so
//! all queued writes are durably persisted.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use anyhow::Context;
use serde::Serialize;
use serde::de::DeserializeOwned;

#[cfg(windows)]
fn os_config_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join("AppData").join("Roaming"))
        })
}

#[cfg(windows)]
fn os_cache_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join("AppData").join("Local"))
        })
}

#[cfg(target_os = "macos")]
fn os_config_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
        })
}

#[cfg(target_os = "macos")]
fn os_cache_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join("Library").join("Caches"))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn os_config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
        })
}

#[cfg(all(unix, not(target_os = "macos")))]
fn os_cache_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join(".cache"))
        })
}

fn config_dir() -> anyhow::Result<PathBuf> {
    Ok(os_config_dir()
        .context("no OS config dir")?
        .join("backseater"))
}

fn json_path(base_dir: &Path, name: &str) -> PathBuf {
    base_dir.join(format!("{name}.json"))
}

fn path(name: &str) -> anyhow::Result<PathBuf> {
    Ok(json_path(&config_dir()?, name))
}

/// The log file a run writes (overwritten each launch): next to the image
/// cache, outside Velopack's install folder (`<cache>/backseater-cache/backseater.log`).
pub fn log_file_path() -> anyhow::Result<PathBuf> {
    let dir = os_cache_dir()
        .context("no OS cache dir")?
        .join("backseater-cache");
    std::fs::create_dir_all(&dir).context("creating cache dir")?;
    Ok(dir.join("backseater.log"))
}

/// The on-disk image cache directory (`<cache>/backseater-cache/images`),
/// created if needed. Lives in the OS *cache* dir (not config) since it's
/// regenerable — safe for the OS to clear.
/// NOT `<cache>/backseater`: on Windows the cache dir is `%LocalAppData%`,
/// so that path is (case-insensitively) the Velopack install root
/// (`%LocalAppData%\Backseater`) — anything kept there is wiped by
/// uninstall/repair and clutters the install directory.
pub fn image_cache_dir() -> anyhow::Result<PathBuf> {
    let dir = os_cache_dir()
        .context("no OS cache dir")?
        .join("backseater-cache")
        .join("images");
    std::fs::create_dir_all(&dir).context("creating image cache dir")?;
    Ok(dir)
}

/// Deletes the whole image-cache tree (`<cache>/backseater-cache`). Called by
/// the app's Velopack uninstall hook so removing the app leaves no cache behind.
pub fn purge_image_cache() {
    if let Some(dir) = os_cache_dir().map(|d| d.join("backseater-cache")) {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(windows)]
fn is_retryable_rename_error(err: &std::io::Error) -> bool {
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;

    err.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(
            err.raw_os_error(),
            Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
        )
}

#[cfg(not(windows))]
fn is_retryable_rename_error(_err: &std::io::Error) -> bool {
    false
}

#[cfg(windows)]
fn is_retryable_read_error(err: &std::io::Error) -> bool {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;

    matches!(
        err.raw_os_error(),
        Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
    )
}

#[cfg(not(windows))]
fn is_retryable_read_error(_err: &std::io::Error) -> bool {
    false
}

fn rename_with_retry(tmp: &Path, path: &Path) -> std::io::Result<()> {
    const MAX_RETRIES: u32 = 5;
    let mut delay = std::time::Duration::from_millis(10);
    let mut attempt = 0u32;
    loop {
        match std::fs::rename(tmp, path) {
            Ok(()) => return Ok(()),
            Err(err) if attempt < MAX_RETRIES && is_retryable_rename_error(&err) => {
                attempt += 1;
                tracing::debug!(
                    attempt,
                    delay_ms = delay.as_millis() as u64,
                    "retrying atomic rename of {} after transient error: {err}",
                    path.display()
                );
                std::thread::sleep(delay);
                delay *= 2;
            }
            Err(err) => return Err(err),
        }
    }
}

fn read_with_retry(path: &Path) -> std::io::Result<Vec<u8>> {
    const MAX_RETRIES: u32 = 4;
    let mut delay = std::time::Duration::from_millis(10);
    let mut attempt = 0u32;
    loop {
        match std::fs::read(path) {
            Ok(bytes) => return Ok(bytes),
            Err(err) if attempt < MAX_RETRIES && is_retryable_read_error(&err) => {
                attempt += 1;
                tracing::debug!(
                    attempt,
                    delay_ms = delay.as_millis() as u64,
                    "retrying read of {} after transient sharing error: {err}",
                    path.display()
                );
                std::thread::sleep(delay);
                delay *= 2;
            }
            Err(err) => return Err(err),
        }
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(format!(".{}.{}.tmp", std::process::id(), seq));
    let tmp = PathBuf::from(tmp_name);

    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        let mut f = opts.open(&tmp)?;
        let res = f.write_all(bytes).and_then(|()| f.sync_all());
        drop(f);
        if let Err(err) = res {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
    }

    if let Err(err) = rename_with_retry(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn write_json_bytes(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).context("creating config dir")?;
    }
    write_atomic(path, bytes).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Error returned by [`load`], distinguishing I/O or OS-level read failures
/// from corrupt/unparseable JSON on disk.
#[derive(Debug)]
pub enum LoadError {
    /// Failed to resolve the config directory or read the file from disk
    /// (permissions, Windows sharing violation, disk error, etc.).
    Io(anyhow::Error),
    /// The file was read from disk, but its contents failed to parse as valid
    /// JSON for the target type.
    Parse(anyhow::Error),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) | Self::Parse(err) => write!(f, "{err:#}"),
        }
    }
}

impl std::error::Error for LoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) | Self::Parse(err) => Some(err.as_ref()),
        }
    }
}

fn load_path<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, LoadError> {
    match read_with_retry(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| {
            LoadError::Parse(anyhow::Error::new(e).context(format!("parsing {}", path.display())))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(LoadError::Io(
            anyhow::Error::new(e).context(format!("reading {}", path.display())),
        )),
    }
}

/// Loads saved JSON data from `<config>/backseater/<name>.json`, or `None` if
/// it does not exist yet.
pub fn load<T: DeserializeOwned>(name: &str) -> Result<Option<T>, LoadError> {
    let path = path(name).map_err(LoadError::Io)?;
    load_path(&path)
}

/// Renames a corrupt `<config>/backseater/<name>.json` aside to
/// `<name>.json.corrupt` so a subsequent default save doesn't permanently
/// destroy the user's file.
pub fn backup_corrupt(name: &str) {
    let Ok(src) = path(name) else { return };
    backup_corrupt_path(&src);
}

fn backup_corrupt_path(src: &Path) {
    if !src.exists() {
        return;
    }
    let mut dst_name = src.as_os_str().to_os_string();
    dst_name.push(".corrupt");
    let dst = PathBuf::from(dst_name);
    if let Err(err) = std::fs::rename(src, &dst) {
        tracing::warn!("could not back up corrupt {}: {err:#}", src.display());
    } else {
        tracing::warn!("backed up corrupt {} to {}", src.display(), dst.display());
    }
}

/// Removes `<config>/backseater/<name>.json`. Succeeds if it did not exist.
#[allow(dead_code)]
pub fn clear(name: &str) -> anyhow::Result<()> {
    let path = path(name)?;
    clear_path(&path)
}

#[allow(dead_code)]
fn clear_path(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
    }
}

/// Synchronously saves `value` as pretty JSON to `<config>/backseater/<name>.json`
/// via atomic temp-file + `sync_all` + rename. Synchronizes with any in-flight
/// [`PersistenceWriter`] job for the same `name` so an older queued write can
/// never overwrite this newer save.
pub fn save_sync<T: Serialize>(name: &str, value: &T) -> anyhow::Result<()> {
    let bytes = serde_json::to_string_pretty(value)?.into_bytes();
    if let Some(writer) = WRITER.get() {
        return writer.save_sync_bytes(name, &bytes);
    }
    let path = path(name)?;
    write_json_bytes(&path, &bytes)
}

/// Enqueues `value` for coalesced background persistence to
/// `<config>/backseater/<name>.json`. Multiple rapid writes for the same file
/// collapse to the latest payload so UI interactions never block on disk I/O.
pub fn save_async<T: Serialize>(name: &str, value: &T) -> anyhow::Result<()> {
    let bytes = serde_json::to_string_pretty(value)?.into_bytes();
    global_writer()?.enqueue_bytes(name, bytes);
    Ok(())
}

/// Blocks until every pending and in-flight background write queued via
/// [`save_async`] has completed on disk. Safe to call when nothing was queued
/// (returns immediately without starting a thread).
pub fn flush_all() {
    if let Some(writer) = WRITER.get() {
        writer.flush_all();
    }
}

#[derive(Default)]
struct FileSlot {
    generation: u64,
    persisted_gen: u64,
    in_flight: Option<u64>,
    pending: Option<(u64, Vec<u8>)>,
}

struct WriterState {
    slots: HashMap<String, FileSlot>,
    shutdown: bool,
    worker_alive: bool,
}

fn take_next_pending(state: &mut WriterState) -> Option<(String, u64, Vec<u8>)> {
    state
        .slots
        .iter_mut()
        .find(|(_, slot)| slot.in_flight.is_none() && slot.pending.is_some())
        .map(|(name, slot)| {
            let (generation, bytes) = slot.pending.take().unwrap();
            slot.in_flight = Some(generation);
            (name.clone(), generation, bytes)
        })
}

struct WriterInner {
    base_dir: PathBuf,
    state: Mutex<WriterState>,
    work_cv: Condvar,
    flush_cv: Condvar,
}

/// Coalesced background persistence writer with per-file latest-wins generation
/// tracking and synchronous flush support.
pub struct PersistenceWriter {
    inner: Arc<WriterInner>,
}

impl PersistenceWriter {
    fn new(base_dir: PathBuf) -> Self {
        let inner = Arc::new(WriterInner {
            base_dir,
            state: Mutex::new(WriterState {
                slots: HashMap::new(),
                shutdown: false,
                worker_alive: true,
            }),
            work_cv: Condvar::new(),
            flush_cv: Condvar::new(),
        });
        let worker_inner = Arc::clone(&inner);
        if let Err(err) = std::thread::Builder::new()
            .name("bks-persistence".into())
            .spawn(move || writer_loop(worker_inner))
        {
            tracing::error!(
                "failed to spawn persistence worker thread; falling back to synchronous saves: {err}"
            );
            let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            state.worker_alive = false;
            inner.flush_cv.notify_all();
        }
        Self { inner }
    }

    #[cfg(test)]
    fn new_without_worker(base_dir: PathBuf) -> Self {
        let inner = Arc::new(WriterInner {
            base_dir,
            state: Mutex::new(WriterState {
                slots: HashMap::new(),
                shutdown: false,
                worker_alive: false,
            }),
            work_cv: Condvar::new(),
            flush_cv: Condvar::new(),
        });
        Self { inner }
    }

    /// Enqueues serialized JSON bytes for `name`, superseding any older pending
    /// payload for the same file. Falls back to a synchronous write if the
    /// background worker thread is not running.
    pub fn enqueue_bytes(&self, name: &str, bytes: Vec<u8>) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.worker_alive {
            drop(state);
            if let Err(err) = self.save_sync_bytes(name, &bytes) {
                tracing::warn!("fallback synchronous save failed for {name}: {err:#}");
            }
            return;
        }
        let slot = state.slots.entry(name.to_string()).or_default();
        slot.generation += 1;
        let generation = slot.generation;
        slot.pending = Some((generation, bytes));
        self.inner.work_cv.notify_one();
    }

    /// Writes `bytes` synchronously while superseding any pending async payload
    /// and waiting for any in-flight background write on the same `name`.
    pub fn save_sync_bytes(&self, name: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        // Wait if the worker is currently writing this exact file.
        loop {
            let busy = state
                .slots
                .get(name)
                .is_some_and(|slot| slot.in_flight.is_some());
            if !busy {
                break;
            }
            state = self
                .inner
                .flush_cv
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
        let slot = state.slots.entry(name.to_string()).or_default();
        slot.generation += 1;
        let generation = slot.generation;
        slot.pending = None;
        slot.in_flight = Some(generation);
        drop(state);

        let path = json_path(&self.inner.base_dir, name);
        let result = write_json_bytes(&path, bytes);

        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = state.slots.get_mut(name) {
            if result.is_ok() {
                slot.persisted_gen = slot.persisted_gen.max(generation);
            }
            slot.in_flight = None;
        }
        self.inner.flush_cv.notify_all();
        self.inner.work_cv.notify_one();
        result
    }

    /// Blocks until every queued and in-flight write has finished.
    /// If the background worker failed to spawn (or exited), drains any pending
    /// writes synchronously instead of waiting on `flush_cv` forever.
    pub fn flush_all(&self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        self.inner.work_cv.notify_one();
        loop {
            if !state.worker_alive {
                if let Some((name, generation, bytes)) = take_next_pending(&mut state) {
                    drop(state);
                    let path = json_path(&self.inner.base_dir, &name);
                    let result = write_json_bytes(&path, &bytes);
                    if let Err(ref err) = result {
                        tracing::warn!("fallback flush save failed for {name}: {err:#}");
                    }
                    state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(slot) = state.slots.get_mut(&name) {
                        if result.is_ok() {
                            slot.persisted_gen = slot.persisted_gen.max(generation);
                        }
                        slot.in_flight = None;
                    }
                    self.inner.flush_cv.notify_all();
                    continue;
                }
                if state.slots.values().any(|slot| slot.in_flight.is_some()) {
                    state = self
                        .inner
                        .flush_cv
                        .wait(state)
                        .unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                break;
            }
            if !state
                .slots
                .values()
                .any(|slot| slot.pending.is_some() || slot.in_flight.is_some())
            {
                break;
            }
            state = self
                .inner
                .flush_cv
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Drop for PersistenceWriter {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.shutdown = true;
        self.inner.work_cv.notify_all();
    }
}

struct WorkerExitGuard {
    inner: Arc<WriterInner>,
    active_name: Option<String>,
}

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(name) = self.active_name.take()
            && let Some(slot) = state.slots.get_mut(&name)
        {
            slot.in_flight = None;
        }
        state.worker_alive = false;
        self.inner.flush_cv.notify_all();
    }
}

fn writer_loop(inner: Arc<WriterInner>) {
    let mut exit_guard = WorkerExitGuard {
        inner: Arc::clone(&inner),
        active_name: None,
    };
    loop {
        let next = {
            let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(job) = take_next_pending(&mut state) {
                    break Some(job);
                }
                if state.shutdown {
                    break None;
                }
                state = inner.work_cv.wait(state).unwrap_or_else(|e| e.into_inner());
            }
        };

        let Some((name, generation, bytes)) = next else {
            break;
        };

        exit_guard.active_name = Some(name.clone());
        let path = json_path(&inner.base_dir, &name);
        let result = write_json_bytes(&path, &bytes);
        if let Err(ref err) = result {
            tracing::warn!("background save failed for {name}: {err:#}");
        }

        let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        exit_guard.active_name = None;
        if let Some(slot) = state.slots.get_mut(&name) {
            if result.is_ok() {
                slot.persisted_gen = slot.persisted_gen.max(generation);
            }
            slot.in_flight = None;
        }
        inner.flush_cv.notify_all();
    }
}

static WRITER: OnceLock<PersistenceWriter> = OnceLock::new();

fn global_writer() -> anyhow::Result<&'static PersistenceWriter> {
    if let Some(writer) = WRITER.get() {
        return Ok(writer);
    }
    let dir = config_dir()?;
    Ok(WRITER.get_or_init(|| PersistenceWriter::new(dir)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bks-app-storage-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn persistence_writer_coalesces_latest_wins_and_flushes() {
        let dir = temp_dir("coalesce");
        let writer = PersistenceWriter::new(dir.clone());

        for i in 0..50u32 {
            writer.enqueue_bytes("active_tab", format!("{i}").into_bytes());
        }
        writer.enqueue_bytes("settings", br#"{"font_size":20}"#.to_vec());
        writer.flush_all();

        let active: u32 = load_path(&json_path(&dir, "active_tab"))
            .unwrap()
            .expect("active_tab written");
        assert_eq!(active, 49);

        let settings: serde_json::Value = load_path(&json_path(&dir, "settings"))
            .unwrap()
            .expect("settings written");
        assert_eq!(settings, serde_json::json!({"font_size": 20}));

        // Sync save supersedes any queued async write.
        writer.enqueue_bytes("active_tab", b"1".to_vec());
        writer.save_sync_bytes("active_tab", b"99").unwrap();
        writer.flush_all();
        let active: u32 = load_path(&json_path(&dir, "active_tab"))
            .unwrap()
            .expect("active_tab overwritten synchronously");
        assert_eq!(active, 99);

        // No stray `.tmp` files remain.
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!entries.iter().any(|name| name.ends_with(".tmp")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_corrupt_and_clear_work_on_paths() {
        let dir = temp_dir("corrupt");
        let file = json_path(&dir, "settings");
        std::fs::write(&file, "{broken").unwrap();
        assert!(load_path::<serde_json::Value>(&file).is_err());

        backup_corrupt_path(&file);
        assert!(!file.exists());
        assert!(dir.join("settings.json.corrupt").exists());

        write_json_bytes(&file, b"{\"ok\":true}").unwrap();
        assert_eq!(
            load_path::<serde_json::Value>(&file).unwrap(),
            Some(serde_json::json!({"ok": true}))
        );
        clear_path(&file).unwrap();
        assert_eq!(load_path::<serde_json::Value>(&file).unwrap(), None);
        clear_path(&file).unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_path_distinguishes_parse_errors_from_io_errors() {
        let dir = temp_dir("load-errors");

        // Missing file -> Ok(None).
        let missing = json_path(&dir, "missing");
        assert!(matches!(load_path::<serde_json::Value>(&missing), Ok(None)));

        // Corrupt JSON syntax -> LoadError::Parse.
        let bad_json = json_path(&dir, "bad_json");
        std::fs::write(&bad_json, "{not valid json").unwrap();
        assert!(matches!(
            load_path::<serde_json::Value>(&bad_json),
            Err(LoadError::Parse(_))
        ));

        // Invalid UTF-8 bytes inside file -> LoadError::Parse (corrupt content, not I/O).
        let bad_utf8 = json_path(&dir, "bad_utf8");
        std::fs::write(&bad_utf8, [0xffu8, 0xfe, 0x00]).unwrap();
        assert!(matches!(
            load_path::<serde_json::Value>(&bad_utf8),
            Err(LoadError::Parse(_))
        ));

        // Unreadable path (directory where a file is expected) -> LoadError::Io.
        let as_dir = json_path(&dir, "actually_a_dir");
        std::fs::create_dir(&as_dir).unwrap();
        assert!(matches!(
            load_path::<serde_json::Value>(&as_dir),
            Err(LoadError::Io(_))
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flush_all_never_deadlocks_when_worker_failed_to_spawn() {
        let dir = temp_dir("no-worker");
        let writer = PersistenceWriter::new_without_worker(dir.clone());

        // Enqueue falls back to synchronous persistence when worker is absent.
        writer.enqueue_bytes("settings", br#"{"font_size":19}"#.to_vec());
        writer.flush_all();
        let loaded: serde_json::Value = load_path(&json_path(&dir, "settings"))
            .unwrap()
            .expect("settings written via fallback");
        assert_eq!(loaded, serde_json::json!({"font_size": 19}));

        // Even if a pending slot was already queued before the worker died,
        // `flush_all` drains it synchronously instead of waiting on `flush_cv`.
        {
            let mut state = writer.inner.state.lock().unwrap();
            let slot = state.slots.entry("tabs".into()).or_default();
            slot.generation += 1;
            slot.pending = Some((slot.generation, br#"[1,2,3]"#.to_vec()));
        }
        writer.flush_all();
        let tabs: Vec<u32> = load_path(&json_path(&dir, "tabs"))
            .unwrap()
            .expect("pending tabs drained by flush_all");
        assert_eq!(tabs, vec![1, 2, 3]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
