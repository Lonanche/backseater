//! Shared HTTP client + emote cache for the REST emote providers (7TV/BTTV/FFZ).
//!
//! All three providers fetch a global set and per-channel sets from a REST API and
//! map them to [`Emote`]s. They share one `reqwest::Client` (so HTTP keep-alive /
//! connection pooling is reused) and one process-wide, URL-keyed cache, so the
//! (identical) global set isn't re-fetched once per connection and a channel's set
//! survives the reconnect storm a login flip causes (every tab re-joins). The
//! cache keys on the full request URL, which never collides across providers.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bks_core::Emote;

use crate::seventv::SeventvChannelMeta;

/// The preferred emote scale (`1` or `2`), from the shared `bks-core` setting (set
/// once at startup from the display DPI). Providers fetch this size — a larger
/// variant than the display needs is wasted bytes + decode + memory.
pub(crate) fn preferred_scale() -> u8 {
    bks_core::preferred_scale()
}

/// How long a cached fetch stays fresh. Emote sets change rarely; this only needs
/// to outlive a session's reconnect storms while still picking up changes if the
/// app runs for hours.
pub(crate) const CACHE_TTL: Duration = Duration::from_secs(600);

/// Upper bound on cached URLs so long sessions joining many channels stay bounded.
const MAX_CACHE_ENTRIES: usize = 512;

/// Upper bound on tracked per-URL invalidation epochs so long sessions stay bounded.
const MAX_EPOCH_ENTRIES: usize = 1024;

/// Payload stored atomically per URL: the shared `Arc`-interned emote slice
/// plus optional 7TV channel metadata so cache hits and coalesced waiters are
/// O(1) refcount bumps instead of deep-cloning thousands of `Emote`s, and
/// emotes + EventAPI metadata share one TTL, capacity cap, and invalidation epoch.
#[derive(Clone)]
pub(crate) struct CachedPayload {
    pub(crate) emotes: Arc<[Arc<Emote>]>,
    pub(crate) meta: Option<SeventvChannelMeta>,
}

impl Default for CachedPayload {
    fn default() -> Self {
        Self {
            emotes: Arc::from([]),
            meta: None,
        }
    }
}

/// A cached fetch: the payload plus when it was stored (for TTL).
type CacheEntry = (Instant, CachedPayload);
type InFlightMap = HashMap<String, Arc<tokio::sync::OnceCell<CachedPayload>>>;

/// Cached responses plus per-URL invalidation epochs under one mutex so
/// invalidating one URL never causes unrelated concurrent fetches to skip caching,
/// and epoch checks + cache insertions are atomic relative to `invalidate_url`.
#[derive(Default)]
struct CacheState {
    entries: HashMap<String, CacheEntry>,
    epochs: HashMap<String, u64>,
    next_epoch: u64,
    /// Highest epoch ever evicted from `epochs` so bounding `epochs` can never
    /// allow an older pre-invalidation fetch to write stale data.
    floor_epoch: u64,
}

impl CacheState {
    fn epoch(&self, url: &str) -> u64 {
        self.epochs.get(url).copied().unwrap_or(self.floor_epoch)
    }

    fn bump_epoch(&mut self, url: &str) {
        self.next_epoch = self.next_epoch.saturating_add(1);
        self.epochs.insert(url.to_string(), self.next_epoch);
        if self.epochs.len() > MAX_EPOCH_ENTRIES
            && let Some((oldest_key, oldest_epoch)) = self
                .epochs
                .iter()
                .min_by_key(|(_, epoch)| **epoch)
                .map(|(k, e)| (k.clone(), *e))
        {
            self.epochs.remove(&oldest_key);
            self.floor_epoch = self.floor_epoch.max(oldest_epoch);
        }
    }

    fn get_at(&self, url: &str, now: Instant) -> Option<CachedPayload> {
        self.entries.get(url).and_then(|(at, payload)| {
            (now.saturating_duration_since(*at) < CACHE_TTL).then(|| payload.clone())
        })
    }

    fn put_at(&mut self, url: &str, payload: CachedPayload, now: Instant, capacity: usize) {
        self.entries
            .retain(|_, (at, _)| now.saturating_duration_since(*at) < CACHE_TTL);
        if !self.entries.contains_key(url)
            && self.entries.len() >= capacity
            && let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest_key);
        }
        self.entries.insert(url.to_string(), (now, payload));
    }

    fn put(&mut self, url: &str, payload: CachedPayload) {
        self.put_at(url, payload, Instant::now(), MAX_CACHE_ENTRIES);
    }
}

/// The process-wide cache of emote fetches keyed by request URL.
fn cache() -> &'static Mutex<CacheState> {
    static CACHE: OnceLock<Mutex<CacheState>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(CacheState::default()))
}

fn in_flight() -> &'static Mutex<InFlightMap> {
    static IN_FLIGHT: OnceLock<Mutex<InFlightMap>> = OnceLock::new();
    IN_FLIGHT.get_or_init(|| Mutex::new(HashMap::new()))
}

struct InFlightGuard {
    url: String,
    cell: Arc<tokio::sync::OnceCell<CachedPayload>>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut map = in_flight().lock().unwrap_or_else(|e| e.into_inner());
        // Only remove the coalescing slot once the fetch completed (`initialized()`)
        // or no other waiter holds a reference (`strong_count <= 2`: this guard +
        // the map entry). Dropping/cancelling a secondary waiter while the leader
        // (or another waiter) is still active leaves the slot intact so new callers
        // continue coalescing instead of firing duplicate HTTP requests.
        if map
            .get(&self.url)
            .is_some_and(|existing| Arc::ptr_eq(existing, &self.cell))
            && (self.cell.initialized() || Arc::strong_count(&self.cell) <= 2)
        {
            map.remove(&self.url);
        }
    }
}

/// Returns the cached payload (emotes + optional 7TV metadata) for `url` if
/// still within [`CACHE_TTL`].
pub(crate) fn cache_get_payload(url: &str) -> Option<CachedPayload> {
    let state = cache().lock().unwrap_or_else(|e| e.into_inner());
    state.get_at(url, Instant::now())
}

/// Returns the cached emotes for `url` if still within [`CACHE_TTL`].
#[cfg(test)]
pub(crate) fn cache_get(url: &str) -> Option<Arc<[Arc<Emote>]>> {
    cache_get_payload(url).map(|p| p.emotes)
}

/// Returns the cached 7TV channel metadata for `url` if still within [`CACHE_TTL`].
pub(crate) fn cache_get_meta(url: &str) -> Option<SeventvChannelMeta> {
    cache_get_payload(url).and_then(|p| p.meta)
}

/// Stores `emotes` for `url` with the current time as the freshness stamp,
/// evicting expired entries and keeping total entries within [`MAX_CACHE_ENTRIES`].
#[cfg(test)]
pub(crate) fn cache_put(url: &str, emotes: &[Emote]) {
    cache_put_payload(
        url,
        CachedPayload {
            emotes: emotes.iter().cloned().map(Arc::new).collect(),
            meta: None,
        },
    );
}

#[cfg(test)]
pub(crate) fn cache_put_payload(url: &str, payload: CachedPayload) {
    let mut state = cache().lock().unwrap_or_else(|e| e.into_inner());
    state.put(url, payload);
}

fn cache_epoch(url: &str) -> u64 {
    cache().lock().unwrap_or_else(|e| e.into_inner()).epoch(url)
}

/// Stores `payload` for `url` only if `url` has not been invalidated since
/// `expected_epoch`. Returns `true` if stored, `false` if skipped due to a
/// concurrent invalidation of `url`.
fn cache_put_if_epoch(url: &str, payload: &CachedPayload, expected_epoch: u64) -> bool {
    let mut state = cache().lock().unwrap_or_else(|e| e.into_inner());
    if state.epoch(url) == expected_epoch {
        state.put(url, payload.clone());
        true
    } else {
        false
    }
}

/// Evicts `url` from both the response cache (including any attached 7TV
/// metadata) and any in-flight coalescing slot (e.g. after live EventAPI
/// updates so the next reload fetches fresh state).
pub fn invalidate_url(url: &str) {
    // Lock `in_flight` before `cache` so removing the coalescing slot, evicting
    // the cached response, and bumping `url`'s epoch happen atomically relative
    // to new fetches. (No other call holds both locks simultaneously.)
    let mut inflight = in_flight().lock().unwrap_or_else(|e| e.into_inner());
    let mut state = cache().lock().unwrap_or_else(|e| e.into_inner());
    inflight.remove(url);
    state.entries.remove(url);
    state.bump_epoch(url);
}

pub(crate) enum FetchOutcome {
    Loaded {
        emotes: Vec<Emote>,
        meta: Option<SeventvChannelMeta>,
    },
    NotFound,
}

/// Single-flight + TTL-cache + per-URL invalidation scaffold shared by
/// [`fetch_cached_payload`], [`fetch_cached`], and unit tests.
pub(crate) async fn fetch_single_flight<F, Fut>(
    url: &str,
    fetch: F,
) -> anyhow::Result<CachedPayload>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = anyhow::Result<FetchOutcome>>,
{
    if let Some(cached) = cache_get_payload(url) {
        return Ok(cached);
    }
    let cell = {
        let mut inflight = in_flight().lock().unwrap_or_else(|e| e.into_inner());
        inflight
            .entry(url.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
            .clone()
    };
    let guard = InFlightGuard {
        url: url.to_string(),
        cell,
    };
    guard
        .cell
        .get_or_try_init(|| async move {
            if let Some(cached) = cache_get_payload(url) {
                return Ok(cached);
            }
            let epoch = cache_epoch(url);
            let payload = match fetch().await? {
                FetchOutcome::NotFound => CachedPayload::default(),
                FetchOutcome::Loaded { emotes, meta } => CachedPayload {
                    emotes: emotes.into_iter().map(Arc::new).collect(),
                    meta,
                },
            };
            cache_put_if_epoch(url, &payload, epoch);
            Ok(payload)
        })
        .await
        .cloned()
}

/// The shared scaffold of every provider fetch (7TV/BTTV/FFZ, global and
/// per-channel): serve from the process-wide cache, coalesce concurrent in-flight
/// requests for the same `url`, else GET `url`, optionally treat a 404 as an
/// empty set (`not_found_is_empty` — a channel with no account on the provider),
/// parse the JSON body, `map` it to emotes, and cache the result (an empty set
/// caches too, so a 404 isn't retried). Returns an `Arc<[Arc<Emote>]>` so hits
/// and coalesced waiters are O(1) refcount bumps.
pub(crate) async fn fetch_cached_shared<Resp: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
    not_found_is_empty: bool,
    map: impl FnOnce(Resp) -> Vec<Emote>,
) -> anyhow::Result<Arc<[Arc<Emote>]>> {
    let payload =
        fetch_cached_payload(client, url, not_found_is_empty, |body| (map(body), None)).await?;
    Ok(payload.emotes)
}

/// Convenience wrapper cloning emotes out of [`fetch_cached_shared`] for
/// callers that require owned `Vec<Emote>`.
pub(crate) fn clone_emotes(shared: &[Arc<Emote>]) -> Vec<Emote> {
    shared.iter().map(|e| (**e).clone()).collect()
}

/// Same as [`fetch_cached`], but also caches and returns optional
/// [`SeventvChannelMeta`] atomically alongside the emote list.
pub(crate) async fn fetch_cached_payload<Resp: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
    not_found_is_empty: bool,
    map: impl FnOnce(Resp) -> (Vec<Emote>, Option<SeventvChannelMeta>),
) -> anyhow::Result<CachedPayload> {
    fetch_single_flight(url, || async move {
        let resp = client.get(url).send().await?;
        if not_found_is_empty && resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(FetchOutcome::NotFound);
        }
        let body: Resp = resp.error_for_status()?.json().await?;
        let (emotes, meta) = map(body);
        Ok(FetchOutcome::Loaded { emotes, meta })
    })
    .await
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

    fn test_emote(name: &str) -> Emote {
        Emote {
            id: name.into(),
            name: name.into(),
            url: format!("https://cdn.test/{name}.webp"),
            animated: false,
            tooltip: Default::default(),
        }
    }

    #[tokio::test]
    async fn cancelling_secondary_waiter_keeps_inflight_leader_coalescing() {
        use std::future::Future;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::Poll;

        let url = "https://example.test/cancel-secondary-waiter";
        invalidate_url(url);

        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());

        let leader = {
            let calls = Arc::clone(&calls);
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            tokio::spawn(async move {
                fetch_single_flight(url, move || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    started.notify_one();
                    release.notified().await;
                    Ok(FetchOutcome::Loaded {
                        emotes: vec![test_emote("LeaderEmote")],
                        meta: None,
                    })
                })
                .await
                .unwrap()
            })
        };

        // Wait until the leader is actively inside its fetch.
        started.notified().await;

        // Attach a secondary waiter, poll it once so it registers its InFlightGuard
        // and parks on the leader's OnceCell, then cancel/drop it mid-flight.
        {
            let calls_w = Arc::clone(&calls);
            let secondary = fetch_single_flight(url, move || async move {
                calls_w.fetch_add(1, Ordering::SeqCst);
                Ok(FetchOutcome::Loaded {
                    emotes: vec![test_emote("SecondaryEmote")],
                    meta: None,
                })
            });
            tokio::pin!(secondary);
            std::future::poll_fn(|cx| {
                assert!(secondary.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            // `secondary` is dropped here while `leader` is still in flight.
        }

        // A third caller arriving after the secondary waiter was dropped MUST still
        // coalesce onto `leader` rather than triggering a duplicate fetch.
        let calls_third = Arc::clone(&calls);
        let third = fetch_single_flight(url, move || async move {
            calls_third.fetch_add(1, Ordering::SeqCst);
            Ok(FetchOutcome::Loaded {
                emotes: vec![test_emote("DuplicateEmote")],
                meta: None,
            })
        });
        tokio::pin!(third);
        std::future::poll_fn(|cx| {
            assert!(
                third.as_mut().poll(cx).is_pending(),
                "third caller must wait on active leader rather than starting a fresh fetch"
            );
            Poll::Ready(())
        })
        .await;

        release.notify_one();

        let (r1, r3) = tokio::join!(leader, third);
        assert_eq!(r1.unwrap().emotes[0].name, "LeaderEmote");
        assert_eq!(r3.unwrap().emotes[0].name, "LeaderEmote");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "dropping a secondary waiter must not trigger a duplicate fetch"
        );
        invalidate_url(url);
    }

    #[tokio::test]
    async fn invalidate_url_uses_per_url_epoch_without_affecting_unrelated_fetches() {
        let url_a = "https://example.test/per-url-epoch-a";
        let url_b = "https://example.test/per-url-epoch-b";
        invalidate_url(url_a);
        invalidate_url(url_b);

        let started_a = Arc::new(tokio::sync::Notify::new());
        let started_b = Arc::new(tokio::sync::Notify::new());
        let release_a = Arc::new(tokio::sync::Notify::new());
        let release_b = Arc::new(tokio::sync::Notify::new());

        let meta_a = SeventvChannelMeta {
            emote_set_id: Some("set_a".into()),
            emote_set_name: Some("Set A".into()),
            user_id: Some("user_a".into()),
            cache_url: url_a.into(),
        };
        let meta_b = SeventvChannelMeta {
            emote_set_id: Some("set_b".into()),
            emote_set_name: Some("Set B".into()),
            user_id: Some("user_b".into()),
            cache_url: url_b.into(),
        };

        let fetch_a = {
            let started_a = Arc::clone(&started_a);
            let release_a = Arc::clone(&release_a);
            let meta_a = meta_a.clone();
            tokio::spawn(async move {
                fetch_single_flight(url_a, move || async move {
                    started_a.notify_one();
                    release_a.notified().await;
                    Ok(FetchOutcome::Loaded {
                        emotes: vec![test_emote("StaleA")],
                        meta: Some(meta_a),
                    })
                })
                .await
                .unwrap()
            })
        };

        let fetch_b = {
            let started_b = Arc::clone(&started_b);
            let release_b = Arc::clone(&release_b);
            let meta_b = meta_b.clone();
            tokio::spawn(async move {
                fetch_single_flight(url_b, move || async move {
                    started_b.notify_one();
                    release_b.notified().await;
                    Ok(FetchOutcome::Loaded {
                        emotes: vec![test_emote("FreshB")],
                        meta: Some(meta_b),
                    })
                })
                .await
                .unwrap()
            })
        };

        // Wait until both fetches have captured their starting epochs.
        started_a.notified().await;
        started_b.notified().await;

        // Invalidate ONLY `url_a` while both fetches are in flight.
        invalidate_url(url_a);

        release_a.notify_one();
        release_b.notify_one();
        let (res_a, res_b) = tokio::join!(fetch_a, fetch_b);
        assert_eq!(res_a.unwrap().emotes[0].name, "StaleA");
        assert_eq!(res_b.unwrap().emotes[0].name, "FreshB");

        // `url_a` was invalidated mid-flight -> NEITHER emotes NOR metadata may be cached.
        assert!(
            cache_get(url_a).is_none(),
            "invalidated URL must not repopulate cache with stale in-flight data"
        );
        assert!(
            cache_get_meta(url_a).is_none(),
            "invalidated URL must not repopulate metadata with stale in-flight data"
        );
        // `url_b` was NOT invalidated -> BOTH emotes AND metadata MUST still be cached!
        let cached_b = cache_get_payload(url_b).expect("unrelated concurrent fetch must be cached");
        assert_eq!(cached_b.emotes[0].name, "FreshB");
        assert_eq!(cached_b.meta, Some(meta_b));

        invalidate_url(url_a);
        invalidate_url(url_b);
    }

    #[test]
    fn unified_cache_evicts_and_expires_emotes_and_meta_atomically() {
        let mut state = CacheState::default();
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        let t2 = t0 + Duration::from_secs(2);

        let payload = |id: &str, url: &str| CachedPayload {
            emotes: Arc::from([Arc::new(test_emote(id))]),
            meta: Some(SeventvChannelMeta {
                emote_set_id: Some(format!("set_{id}")),
                emote_set_name: Some(format!("Set {id}")),
                user_id: Some(format!("user_{id}")),
                cache_url: url.into(),
            }),
        };

        state.put_at("u1", payload("1", "u1"), t0, 2);
        state.put_at("u2", payload("2", "u2"), t1, 2);
        // Inserting a 3rd entry evicts the oldest ("u1") — both emotes & meta together.
        state.put_at("u3", payload("3", "u3"), t2, 2);
        assert!(state.get_at("u1", t2).is_none());
        assert_eq!(
            state
                .get_at("u2", t2)
                .unwrap()
                .meta
                .unwrap()
                .emote_set_id
                .as_deref(),
            Some("set_2")
        );
        assert_eq!(
            state
                .get_at("u3", t2)
                .unwrap()
                .meta
                .unwrap()
                .emote_set_id
                .as_deref(),
            Some("set_3")
        );

        // Past TTL: both emotes and metadata expire simultaneously.
        let expired = t2 + CACHE_TTL;
        assert!(state.get_at("u2", expired).is_none());
        assert!(state.get_at("u3", expired).is_none());
    }
}
