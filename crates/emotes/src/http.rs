//! Shared HTTP client + emote cache for the REST emote providers (7TV/BTTV/FFZ).
//!
//! All three providers fetch a global set and per-channel sets from a REST API and
//! map them to [`Emote`]s. They share one `reqwest::Client` (so HTTP keep-alive /
//! connection pooling is reused) and one process-wide, URL-keyed cache, so the
//! (identical) global set isn't re-fetched once per connection and a channel's set
//! survives the reconnect storm a login flip causes (every tab re-joins). The
//! cache keys on the full request URL, which never collides across providers.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bks_core::Emote;

/// The preferred emote scale (`1` or `2`), from the shared `bks-core` setting (set
/// once at startup from the display DPI). Providers fetch this size — a larger
/// variant than the display needs is wasted bytes + decode + memory.
pub(crate) fn preferred_scale() -> u8 {
    bks_core::preferred_scale()
}

/// How long a cached fetch stays fresh. Emote sets change rarely; this only needs
/// to outlive a session's reconnect storms while still picking up changes if the
/// app runs for hours.
const CACHE_TTL: Duration = Duration::from_secs(600);

/// Upper bound on cached URLs so long sessions joining many channels stay bounded.
const MAX_CACHE_ENTRIES: usize = 512;

/// A cached fetch: the emotes plus when they were stored (for TTL).
type CacheEntry = (Instant, Vec<Emote>);
type InFlightMap = HashMap<String, Arc<tokio::sync::OnceCell<Vec<Emote>>>>;

/// The process-wide cache of emote fetches keyed by request URL.
fn cache() -> &'static Mutex<HashMap<String, CacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn in_flight() -> &'static Mutex<InFlightMap> {
    static IN_FLIGHT: OnceLock<Mutex<InFlightMap>> = OnceLock::new();
    IN_FLIGHT.get_or_init(|| Mutex::new(HashMap::new()))
}

struct InFlightGuard {
    url: String,
    cell: Arc<tokio::sync::OnceCell<Vec<Emote>>>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut map = in_flight().lock().unwrap_or_else(|e| e.into_inner());
        if map
            .get(&self.url)
            .is_some_and(|existing| Arc::ptr_eq(existing, &self.cell))
        {
            map.remove(&self.url);
        }
    }
}

/// Returns the cached emotes for `url` if still within [`CACHE_TTL`].
pub(crate) fn cache_get(url: &str) -> Option<Vec<Emote>> {
    let map = cache().lock().unwrap_or_else(|e| e.into_inner());
    map.get(url)
        .and_then(|(at, emotes)| (at.elapsed() < CACHE_TTL).then(|| emotes.clone()))
}

/// Stores `emotes` for `url` with the current time as the freshness stamp,
/// evicting expired entries and keeping total entries within [`MAX_CACHE_ENTRIES`].
pub(crate) fn cache_put(url: &str, emotes: &[Emote]) {
    let mut map = cache().lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
    if !map.contains_key(url)
        && map.len() >= MAX_CACHE_ENTRIES
        && let Some(oldest_key) = map
            .iter()
            .min_by_key(|(_, (at, _))| *at)
            .map(|(k, _)| k.clone())
    {
        map.remove(&oldest_key);
    }
    map.insert(url.to_string(), (Instant::now(), emotes.to_vec()));
}

/// Bumped on every cache invalidation so an in-flight fetch that started
/// before `invalidate_url` cannot repopulate the cache with stale data.
static INVALIDATION_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Evicts `url` from both the response cache and any in-flight coalescing slot
/// (e.g. after live EventAPI updates so the next reload fetches fresh state).
pub fn invalidate_url(url: &str) {
    INVALIDATION_EPOCH.fetch_add(1, Ordering::AcqRel);
    in_flight()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(url);
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(url);
}

/// The shared scaffold of every provider fetch (7TV/BTTV/FFZ, global and
/// per-channel): serve from the process-wide cache, coalesce concurrent in-flight
/// requests for the same `url`, else GET `url`, optionally treat a 404 as an
/// empty set (`not_found_is_empty` — a channel with no account on the provider),
/// parse the JSON body, `map` it to emotes, and cache the result (an empty set
/// caches too, so a 404 isn't retried).
pub(crate) async fn fetch_cached<Resp: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
    not_found_is_empty: bool,
    map: impl FnOnce(Resp) -> Vec<Emote>,
) -> anyhow::Result<Vec<Emote>> {
    fetch_cached_with(client, url, not_found_is_empty, map, || {}).await
}

pub(crate) async fn fetch_cached_with<Resp: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
    not_found_is_empty: bool,
    map: impl FnOnce(Resp) -> Vec<Emote>,
    on_not_found: impl FnOnce(),
) -> anyhow::Result<Vec<Emote>> {
    if let Some(cached) = cache_get(url) {
        return Ok(cached);
    }
    let cell = {
        let mut inflight = in_flight().lock().unwrap_or_else(|e| e.into_inner());
        inflight
            .entry(url.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
            .clone()
    };
    let _guard = InFlightGuard {
        url: url.to_string(),
        cell: cell.clone(),
    };
    cell.get_or_try_init(|| async move {
        if let Some(cached) = cache_get(url) {
            return Ok(cached);
        }
        let epoch = INVALIDATION_EPOCH.load(Ordering::Acquire);
        let resp = client.get(url).send().await?;
        if not_found_is_empty && resp.status() == reqwest::StatusCode::NOT_FOUND {
            on_not_found();
            if INVALIDATION_EPOCH.load(Ordering::Acquire) == epoch {
                cache_put(url, &[]);
            }
            return Ok(Vec::new());
        }
        let body: Resp = resp.error_for_status()?.json().await?;
        let emotes = map(body);
        if INVALIDATION_EPOCH.load(Ordering::Acquire) == epoch {
            cache_put(url, &emotes);
        }
        Ok(emotes)
    })
    .await
    .cloned()
}

/// Returns the process-wide shared `reqwest::Client`.
pub(crate) fn shared_client() -> reqwest::Client {
    bks_core::http::shared_client().clone()
}

/// A **crate-wide** lock for tests that mutate the process-global [`PREFERRED_SCALE`].
/// All size-sensitive tests across every provider module acquire this so they run
/// serially relative to each other (the scale is one global; per-module locks
/// wouldn't serialize across modules). Held for the test's duration.
#[cfg(test)]
pub(crate) fn scale_test_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_round_trips_within_ttl() {
        let url = "https://example.test/cache-round-trip";
        assert!(cache_get(url).is_none());
        cache_put(
            url,
            &[Emote {
                id: "1".into(),
                name: "Kappa".into(),
                url: "u".into(),
                animated: false,
                tooltip: Default::default(),
            }],
        );
        let got = cache_get(url).expect("freshly cached value should be present");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].name, "Kappa");
        invalidate_url(url);
        assert!(cache_get(url).is_none());
    }

    #[test]
    fn cache_treats_empty_set_as_a_hit() {
        // A 404 channel caches `[]`; a later load must hit (return empty), not miss
        // and re-fetch.
        let url = "https://example.test/empty-set";
        cache_put(url, &[]);
        assert!(cache_get(url).is_some());
    }
}
