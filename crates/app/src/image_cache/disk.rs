//! On-disk byte cache for remote images (`<cache>/backseater-cache/images/<hash>`):
//! deterministic URL hashing, atomic writes, bounded reads, mtime touching, and
//! startup age/size pruning.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use super::decode::{MAX_IMAGE_BYTES, check_image_size};

/// How long an unused file survives in the on-disk cache. Without a prune the
/// directory grows forever (every emote ever seen, across all sessions); mtime
/// is refreshed at most once per day on disk hits ([`touch`]), so this is time
/// since last *use*.
pub(super) const DISK_CACHE_MAX_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// Maximum total size of the on-disk image cache (oldest-used files are evicted
/// first on startup when exceeded).
pub(super) const DISK_CACHE_MAX_BYTES: u64 = 512 * 1024 * 1024;
/// Trigger an incremental background prune once cumulative bytes written since
/// the last prune cross this threshold, keeping long-running sessions bounded
/// by [`DISK_CACHE_MAX_BYTES`] without pruning on every write.
pub(super) const DISK_PRUNE_WRITE_THRESHOLD: u64 = 32 * 1024 * 1024;
/// Minimum elapsed age before bumping a disk-cache entry's mtime, avoiding a
/// metadata write on every hot cache hit.
const TOUCH_MIN_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// Leftover `.tmp` files older than this are swept at startup.
const TMP_MAX_AGE: Duration = Duration::from_secs(60 * 60);

static BYTES_WRITTEN_SINCE_PRUNE: AtomicU64 = AtomicU64::new(0);
static PRUNE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// Process-cached on-disk image cache directory so `cache_file` (called on the
/// UI thread during layout for uncached URLs) never runs synchronous
/// `std::fs::create_dir_all` repeatedly.
fn cached_image_dir() -> Option<&'static Path> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| crate::storage::image_cache_dir().ok())
        .as_deref()
}

/// Deterministic 128-bit FNV-1a hash of a URL so disk-cache filenames remain
/// stable across compiler and GPUI upgrades.
pub(super) fn stable_url_hash(url: &str) -> u128 {
    const OFFSET_BASIS: u128 = 0x6c62272e07bb014262b821756295c58d;
    const PRIME: u128 = 0x0000000001000000000000000000013b;
    let mut h = OFFSET_BASIS;
    for &b in url.as_bytes() {
        h ^= u128::from(b);
        h = h.wrapping_mul(PRIME);
    }
    h
}

/// The on-disk cache file for `url` (`<cache>/backseater-cache/images/<hex hash>`), or
/// `None` if the cache dir can't be created.
pub(super) fn cache_file(url: &str) -> Option<PathBuf> {
    let dir = cached_image_dir()?;
    Some(dir.join(format!("{:032x}", stable_url_hash(url))))
}

/// Best-effort mtime bump so the prune sees this file as recently used.
pub(super) fn touch(path: &Path) {
    let now = SystemTime::now();
    if let Ok(meta) = std::fs::metadata(path)
        && let Ok(mtime) = meta.modified()
        && now
            .duration_since(mtime)
            .is_ok_and(|age| age < TOUCH_MIN_AGE)
    {
        return;
    }
    if let Ok(f) = std::fs::OpenOptions::new().append(true).open(path) {
        let _ = f.set_modified(now);
    }
}

pub(super) fn read_cached_bytes(path: &Path) -> anyhow::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    check_image_size(bytes.len())?;
    Ok(bytes)
}

/// Writes a disk-cache entry via a sibling temp file + rename so concurrent
/// readers never observe a half-written/truncated file.
pub(super) fn write_cache_file_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(format!(".{}.{}.tmp", std::process::id(), seq));
    let tmp = PathBuf::from(tmp);
    if let Err(err) = std::fs::write(&tmp, bytes) {
        if err.kind() == std::io::ErrorKind::NotFound
            && let Some(parent) = path.parent()
        {
            std::fs::create_dir_all(parent)?;
            std::fs::write(&tmp, bytes)?;
        } else {
            return Err(err);
        }
    }
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(_) => {
            // On Windows, `rename` may fail if another reader/writer holds the
            // target; clean up our temp file so it never lingers.
            let _ = std::fs::remove_file(&tmp);
            Ok(())
        }
    }
}

/// Pure threshold check for cumulative disk-cache writes: adds `written` to
/// `counter` and returns `true` (resetting `counter`) when `threshold` is reached.
pub(super) fn should_trigger_prune(counter: &AtomicU64, written: u64, threshold: u64) -> bool {
    let total = counter
        .fetch_add(written, Ordering::Relaxed)
        .saturating_add(written);
    if total >= threshold {
        counter.store(0, Ordering::Relaxed);
        true
    } else {
        false
    }
}

/// Records `written` bytes persisted to the on-disk cache and runs an
/// incremental prune on the current blocking worker once cumulative writes
/// cross [`DISK_PRUNE_WRITE_THRESHOLD`].
pub(super) fn maybe_prune_after_write(written: u64) {
    if should_trigger_prune(
        &BYTES_WRITTEN_SINCE_PRUNE,
        written,
        DISK_PRUNE_WRITE_THRESHOLD,
    ) {
        prune_disk_cache();
    }
}

/// Deletes cache files not used (mtime) within `max_age`, orphaned `.tmp` files
/// older than `TMP_MAX_AGE`, and oldest-mtime files when total bytes exceed
/// `max_bytes`.
pub(super) fn prune_disk_cache_dir(
    dir: &Path,
    now: SystemTime,
    max_age: Duration,
    max_bytes: u64,
) -> u32 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0u32;
    let mut survivors: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total_bytes = 0u64;

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let age = now.duration_since(mtime).unwrap_or_default();
        let is_tmp = path.extension().is_some_and(|ext| ext == "tmp");
        let stale = if is_tmp {
            age > TMP_MAX_AGE
        } else {
            age > max_age
        };
        if stale {
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
            continue;
        }
        let len = meta.len();
        total_bytes = total_bytes.saturating_add(len);
        survivors.push((path, len, mtime));
    }

    if total_bytes > max_bytes {
        survivors.sort_unstable_by_key(|(_, _, mtime)| *mtime);
        for (path, len, _) in survivors {
            if total_bytes <= max_bytes {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total_bytes = total_bytes.saturating_sub(len);
                removed += 1;
            }
        }
    }

    removed
}

/// Deletes stale or over-quota files in the on-disk cache. Guarded so at most
/// one prune runs at a time across startup and write-triggered sweeps.
pub(super) fn prune_disk_cache() {
    if PRUNE_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    struct ResetGuard;
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            PRUNE_IN_FLIGHT.store(false, Ordering::Release);
        }
    }
    let _guard = ResetGuard;

    let Some(dir) = cached_image_dir() else {
        return;
    };
    let removed = prune_disk_cache_dir(
        dir,
        SystemTime::now(),
        DISK_CACHE_MAX_AGE,
        DISK_CACHE_MAX_BYTES,
    );
    if removed > 0 {
        tracing::info!("image cache: pruned {removed} disk files");
    }
}
