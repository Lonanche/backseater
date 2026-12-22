//! Link previews: given a chat link, resolve a small render-agnostic card of
//! metadata (title / author / view count / thumbnail) for it.
//!
//! This is the *expandability seam* for link previews, mirroring the emote
//! provider seam. A [`LinkPreviewProvider`] answers "is this my kind of link,
//! and what's its metadata?" for one source (YouTube videos today; Twitch clips,
//! Kick clips, … later — each is one more provider, nothing else changes). The
//! result ([`LinkPreview`]) is *render-agnostic*: the same struct feeds a hover
//! tooltip today and (designed-for, not built) an inline in-chat card later.
//!
//! **No GUI, no runtime here.** The crate defines the trait, the data, and a
//! process-wide [`PreviewCache`] that dedupes fetches by provider and target (a link posted five
//! times, hovered twice, and shown inline all share one fetch). The *driving* of
//! the async fetch — spawning it on a tokio runtime and storing the result — is
//! the app's job (it owns the runtime, like the image cache), so this crate
//! stays dependency-light and testable.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
pub use url::{self, Url};

/// Parses a preview link before a provider checks its exact host and path.
pub fn web_url(input: &str) -> Option<url::Url> {
    if input.is_empty() || input.len() > 4096 {
        return None;
    }
    let url = if input.contains("://") {
        url::Url::parse(input).ok()?
    } else {
        // Fast-path scheme-less web links (`www.youtube.com/watch?v=...`) without
        // paying for a failing `Url::parse` first, while still rejecting
        // non-http schemes (`mailto:`, `foo:443/x`) and explicit ports.
        if input
            .split(['/', '?', '#'])
            .next()
            .is_some_and(|first| first.contains(':'))
        {
            return None;
        }
        url::Url::parse(&format!("https://{input}")).ok()?
    };
    (matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none())
    .then_some(url)
}

/// Validates a remote thumbnail URL returned by a preview API before passing it
/// to the image fetcher (prevents SSRF / tracking-beacon fetches in inline mode).
///
/// Requires `https://`, no userinfo, no custom port, a DNS domain (never a raw
/// IP literal), and a host equal to or a subdomain of one of `allowed_domains`.
pub fn allowed_thumbnail_url(input: &str, allowed_domains: &[&str]) -> Option<String> {
    if input.is_empty() || input.len() > 4096 {
        return None;
    }
    let url = url::Url::parse(input).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    let url::Host::Domain(host) = url.host()? else {
        return None;
    };
    let matches_domain = allowed_domains.iter().any(|allowed| {
        host == *allowed
            || (host.len() > allowed.len()
                && host.ends_with(allowed)
                && host.as_bytes()[host.len() - allowed.len() - 1] == b'.')
    });
    matches_domain.then(|| url.into())
}

/// What kind of thing a link points at — lets the UI label/style the card and
/// grows as providers are added.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PreviewKind {
    /// A video (YouTube watch/live/short, …).
    Video,
    /// A clip (Twitch clip, …) — reserved for the future clip provider.
    Clip,
}

/// The resolved metadata for a link — the only contract between a provider and
/// whatever renders the preview. Render-agnostic on purpose: a tooltip and an
/// inline card both just read these fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkPreview {
    pub kind: PreviewKind,
    /// The video/clip title.
    pub title: String,
    /// The channel / uploader / streamer name.
    pub author: String,
    /// A thumbnail image URL, if the source has one.
    pub thumbnail_url: Option<String>,
    /// A short human stats line ("1.2M views", "45K views"), if available.
    pub stats: Option<String>,
    /// An extra attribution line under the stats, if any — e.g. a clip's
    /// "Clipped by X" (the [`author`](Self::author) is the streamer; this is who
    /// made the clip). `None` for sources without one (e.g. YouTube videos).
    pub byline: Option<String>,
}

/// A link a provider claimed, carrying the provider-specific id it extracted so
/// [`LinkPreviewProvider::fetch`] doesn't re-parse the URL.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PreviewTarget {
    /// The extracted id (e.g. a YouTube video id).
    pub id: String,
    pub kind: PreviewKind,
}

/// One source of link previews. Implementors match a URL to their kind and fetch
/// its metadata. Mirrors `EmoteProvider`: adding a source = implement this and
/// push it into the registered provider list.
// async-trait emits redundant #[must_use] attributes flagged by Clippy 1.99.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait LinkPreviewProvider: Send + Sync {
    /// A short name for logs (e.g. "youtube").
    fn name(&self) -> &'static str;

    /// Whether `url` is this provider's kind of link, and if so the target to
    /// fetch. `None` = not mine. `url` has already been parsed and validated by
    /// [`web_url`].
    fn match_url(&self, url: &url::Url) -> Option<PreviewTarget>;

    /// Fetches the preview for a target this provider claimed.
    async fn fetch(&self, target: &PreviewTarget) -> anyhow::Result<LinkPreview>;
}

/// How long a resolved preview stays fresh before it's re-fetched.
const TTL: Duration = Duration::from_secs(30 * 60);
/// A failed fetch is cached (negative) only briefly so a transient error can
/// retry soon, but a burst of the same bad link doesn't hammer the network.
const NEGATIVE_TTL: Duration = Duration::from_secs(60);

const MAX_ENTRIES: usize = 512;
const MAX_PENDING: usize = 64;
const PENDING_TTL: Duration = Duration::from_secs(60);

type CacheKey = (usize, PreviewTarget);

enum EntryState {
    Pending(u64),
    Ready(Arc<LinkPreview>),
    Failed,
}

struct Entry {
    state: EntryState,
    created: Instant,
    last_used: Instant,
}

impl Entry {
    fn fresh(&self, now: Instant) -> bool {
        let ttl = match self.state {
            EntryState::Pending(_) => PENDING_TTL,
            EntryState::Ready(_) => TTL,
            EntryState::Failed => NEGATIVE_TTL,
        };
        now.duration_since(self.created) < ttl
    }

    fn lookup(&self) -> Lookup {
        match &self.state {
            EntryState::Pending(_) => Lookup::Pending,
            EntryState::Ready(p) => Lookup::Ready(p.clone()),
            EntryState::Failed => Lookup::Failed,
        }
    }
}

pub enum Lookup {
    Ready(Arc<LinkPreview>),
    Unsupported,
    Pending,
    Failed,
}

#[derive(Default)]
struct CacheState {
    entries: HashMap<CacheKey, Entry>,
    pending_count: usize,
    generation: u64,
}

/// Bounded cache keyed by the provider's canonical target, not tracking URLs.
pub struct PreviewCache {
    providers: Vec<Box<dyn LinkPreviewProvider>>,
    state: Arc<Mutex<CacheState>>,
}

/// Identifies one fetch so a late completion cannot overwrite a newer attempt.
///
/// Dropping a `PreviewRequest` without passing it to [`PreviewCache::store`]
/// (e.g. when a fetch task is cancelled or panics) clears its matching
/// `Pending` slot so future lookups can retry immediately.
pub struct PreviewRequest {
    key: CacheKey,
    generation: u64,
    state: Weak<Mutex<CacheState>>,
    completed: bool,
}

impl Drop for PreviewRequest {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let mut cache = lock_state(&state);
        if matches!(
            cache.entries.get(&self.key).map(|entry| &entry.state),
            Some(EntryState::Pending(g)) if *g == self.generation
        ) {
            cache.entries.remove(&self.key);
            cache.pending_count = cache.pending_count.saturating_sub(1);
        }
    }
}

fn lock_state(state: &Mutex<CacheState>) -> MutexGuard<'_, CacheState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub struct LookupResult {
    pub state: Lookup,
    pub to_fetch: Option<PreviewRequest>,
}

impl PreviewCache {
    pub fn new(providers: Vec<Box<dyn LinkPreviewProvider>>) -> Self {
        Self {
            providers,
            state: Arc::new(Mutex::new(CacheState::default())),
        }
    }

    fn match_provider(&self, url: &str) -> Option<CacheKey> {
        let parsed = web_url(url)?;
        self.providers
            .iter()
            .enumerate()
            .find_map(|(i, p)| p.match_url(&parsed).map(|target| (i, target)))
    }

    pub fn lookup(&self, url: &str) -> LookupResult {
        let Some(key) = self.match_provider(url) else {
            return LookupResult {
                state: Lookup::Unsupported,
                to_fetch: None,
            };
        };
        let now = Instant::now();
        let mut cache = lock_state(&self.state);
        // Fast O(1) hit path: check per-entry freshness without scanning the map.
        if let Some(entry) = cache.entries.get_mut(&key) {
            if entry.fresh(now) {
                entry.last_used = now;
                return LookupResult {
                    state: entry.lookup(),
                    to_fetch: None,
                };
            }
            if let Some(removed) = cache.entries.remove(&key)
                && matches!(removed.state, EntryState::Pending(_))
            {
                cache.pending_count = cache.pending_count.saturating_sub(1);
            }
        }
        // Single-pass lazy expiry purge on miss (keeping `pending_count` exact
        // and simultaneously tracking the oldest non-pending eviction candidate
        // when at capacity so we never do multiple O(N) scans per miss).
        let at_cap = cache.entries.len() >= MAX_ENTRIES;
        let mut oldest: Option<(Instant, CacheKey)> = None;
        if !cache.entries.is_empty() {
            let state = &mut *cache;
            let pending_count = &mut state.pending_count;
            state.entries.retain(|k, entry| {
                if !entry.fresh(now) {
                    if matches!(entry.state, EntryState::Pending(_)) {
                        *pending_count = pending_count.saturating_sub(1);
                    }
                    return false;
                }
                if at_cap
                    && !matches!(entry.state, EntryState::Pending(_))
                    && oldest.as_ref().is_none_or(|(ts, _)| entry.last_used < *ts)
                {
                    oldest = Some((entry.last_used, k.clone()));
                }
                true
            });
        }
        if cache.pending_count >= MAX_PENDING {
            return LookupResult {
                state: Lookup::Failed,
                to_fetch: None,
            };
        }
        if cache.entries.len() >= MAX_ENTRIES
            && let Some((_, oldest_key)) = oldest
        {
            cache.entries.remove(&oldest_key);
        }
        cache.generation += 1;
        let generation = cache.generation;
        cache.pending_count += 1;
        cache.entries.insert(
            key.clone(),
            Entry {
                state: EntryState::Pending(generation),
                created: now,
                last_used: now,
            },
        );
        LookupResult {
            state: Lookup::Pending,
            to_fetch: Some(PreviewRequest {
                key,
                generation,
                state: Arc::downgrade(&self.state),
                completed: false,
            }),
        }
    }

    pub fn lookup_peek(&self, url: &str) -> Lookup {
        let Some(key) = self.match_provider(url) else {
            return Lookup::Unsupported;
        };
        let cache = lock_state(&self.state);
        match cache.entries.get(&key) {
            Some(entry) if entry.fresh(Instant::now()) => entry.lookup(),
            _ => Lookup::Failed,
        }
    }

    pub async fn fetch(&self, request: &PreviewRequest) -> anyhow::Result<LinkPreview> {
        self.providers[request.key.0].fetch(&request.key.1).await
    }

    pub fn store(&self, mut request: PreviewRequest, result: anyhow::Result<LinkPreview>) {
        request.completed = true;
        let provider = self.providers[request.key.0].name();
        let mut cache = lock_state(&self.state);
        let Some(entry) = cache.entries.get_mut(&request.key) else {
            return;
        };
        if !matches!(entry.state, EntryState::Pending(g) if g == request.generation) {
            return;
        }
        entry.state = match result {
            Ok(preview) => EntryState::Ready(Arc::new(preview)),
            Err(err) => {
                tracing::debug!("link preview fetch failed ({provider}): {err:#}");
                EntryState::Failed
            }
        };
        entry.created = Instant::now();
        entry.last_used = entry.created;
        cache.pending_count = cache.pending_count.saturating_sub(1);
    }

    pub fn is_supported(&self, url: &str) -> bool {
        self.match_provider(url).is_some()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct FakeProvider;

    #[async_trait]
    impl LinkPreviewProvider for FakeProvider {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn match_url(&self, url: &url::Url) -> Option<PreviewTarget> {
            if url.host_str()? != "fake.test" {
                return None;
            }
            let id = url.path().trim_matches('/');
            (!id.is_empty()).then(|| PreviewTarget {
                id: id.to_string(),
                kind: PreviewKind::Video,
            })
        }
        async fn fetch(&self, target: &PreviewTarget) -> anyhow::Result<LinkPreview> {
            Ok(LinkPreview {
                kind: PreviewKind::Video,
                title: format!("title {}", target.id),
                author: "chan".into(),
                thumbnail_url: None,
                stats: None,
                byline: None,
            })
        }
    }

    fn cache() -> PreviewCache {
        PreviewCache::new(vec![Box::new(FakeProvider)])
    }

    #[test]
    fn unsupported_url_is_unsupported() {
        let c = cache();
        assert!(matches!(
            c.lookup("https://x.com").state,
            Lookup::Unsupported
        ));
        assert!(!c.is_supported("https://x.com"));
        assert!(c.is_supported("https://fake.test/abc"));
        assert!(c.is_supported("fake.test/abc"));
    }

    #[test]
    fn rejects_non_web_urls_before_calling_providers() {
        struct CountingProvider(Arc<AtomicUsize>);

        #[async_trait]
        impl LinkPreviewProvider for CountingProvider {
            fn name(&self) -> &'static str {
                "counting"
            }
            fn match_url(&self, _url: &url::Url) -> Option<PreviewTarget> {
                self.0.fetch_add(1, Ordering::SeqCst);
                None
            }
            async fn fetch(&self, _target: &PreviewTarget) -> anyhow::Result<LinkPreview> {
                unreachable!()
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let c = PreviewCache::new(vec![Box::new(CountingProvider(Arc::clone(&calls)))]);
        for bad in [
            "ftp://fake.test/abc",
            "https://user@fake.test/abc",
            "https://fake.test:8443/abc",
        ] {
            assert!(!c.is_supported(bad));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(!c.is_supported("https://fake.test/abc"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn first_lookup_starts_fetch_second_is_pending() {
        let c = cache();
        let first = c.lookup("https://fake.test/abc");
        assert!(matches!(first.state, Lookup::Pending));
        assert!(
            first.to_fetch.is_some(),
            "first lookup should start a fetch"
        );

        // A second lookup while in flight must NOT start another fetch (dedupe).
        let second = c.lookup("https://fake.test/abc");
        assert!(matches!(second.state, Lookup::Pending));
        assert!(
            second.to_fetch.is_none(),
            "in-flight fetch must not restart"
        );
    }

    #[test]
    fn dropping_request_without_store_clears_pending_slot() {
        let c = cache();
        {
            let first = c.lookup("https://fake.test/aborted");
            assert!(first.to_fetch.is_some());
            assert!(matches!(
                c.lookup_peek("https://fake.test/aborted"),
                Lookup::Pending
            ));
        }
        // Dropped without calling `store`: next lookup starts a fresh fetch.
        assert!(matches!(
            c.lookup_peek("https://fake.test/aborted"),
            Lookup::Failed
        ));
        let retry = c.lookup("https://fake.test/aborted");
        assert!(retry.to_fetch.is_some());
    }

    #[test]
    fn dropping_superseded_request_preserves_newer_pending_slot() {
        let c = cache();
        let old = c.lookup("https://fake.test/old").to_fetch.unwrap();
        lock_state(&c.state)
            .entries
            .get_mut(&old.key)
            .unwrap()
            .created = Instant::now() - PENDING_TTL;
        let _new = c.lookup("https://fake.test/old").to_fetch.unwrap();
        drop(old);
        assert!(matches!(
            c.lookup_peek("https://fake.test/old"),
            Lookup::Pending
        ));
    }

    #[test]
    fn store_then_lookup_is_ready() {
        let c = cache();
        let request = c.lookup("https://fake.test/abc").to_fetch.unwrap();
        c.store(
            request,
            Ok(LinkPreview {
                kind: PreviewKind::Video,
                title: "hello".into(),
                author: "chan".into(),
                thumbnail_url: None,
                stats: Some("5 views".into()),
                byline: None,
            }),
        );
        match c.lookup("https://fake.test/abc").state {
            Lookup::Ready(p) => {
                assert_eq!(p.title, "hello");
                assert_eq!(p.stats.as_deref(), Some("5 views"));
            }
            _ => panic!("expected Ready after store"),
        }
    }

    #[test]
    fn failed_fetch_is_negative_cached() {
        let c = cache();
        let request = c.lookup("https://fake.test/abc").to_fetch.unwrap();
        c.store(request, Err(anyhow::anyhow!("boom")));
        let after = c.lookup("https://fake.test/abc");
        assert!(matches!(after.state, Lookup::Failed));
        assert!(
            after.to_fetch.is_none(),
            "negative cache must not immediately retry"
        );
    }

    #[test]
    fn canonical_targets_share_pending_and_ready_entries() {
        let c = cache();
        let request = c
            .lookup("https://fake.test/clip?tracking=one")
            .to_fetch
            .unwrap();
        assert!(
            c.lookup("https://fake.test/clip?tracking=two")
                .to_fetch
                .is_none()
        );
        c.store(request, Err(anyhow::anyhow!("missing")));
        assert!(matches!(
            c.lookup("https://fake.test/clip?tracking=three").state,
            Lookup::Failed
        ));
        assert_eq!(lock_state(&c.state).entries.len(), 1);
    }

    #[test]
    fn cache_hit_does_not_scan_unrelated_expired_entries() {
        let c = cache();
        let r1 = c.lookup("https://fake.test/hot").to_fetch.unwrap();
        c.store(r1, Err(anyhow::anyhow!("missing")));
        let r2 = c.lookup("https://fake.test/stale").to_fetch.unwrap();
        let stale_key = r2.key.clone();
        c.store(r2, Err(anyhow::anyhow!("missing")));
        lock_state(&c.state)
            .entries
            .get_mut(&stale_key)
            .unwrap()
            .created = Instant::now() - NEGATIVE_TTL;

        // Cache hit on "hot" takes the O(1) path without scanning/removing "stale".
        assert!(matches!(
            c.lookup("https://fake.test/hot").state,
            Lookup::Failed
        ));
        assert_eq!(lock_state(&c.state).entries.len(), 2);

        // A miss/insert lazily purges "stale".
        let _r3 = c.lookup("https://fake.test/new").to_fetch.unwrap();
        assert!(!lock_state(&c.state).entries.contains_key(&stale_key));
    }

    #[test]
    fn expires_unvisited_entries_and_rejects_late_completions() {
        let c = cache();
        let old = c.lookup("https://fake.test/old").to_fetch.unwrap();
        lock_state(&c.state)
            .entries
            .get_mut(&old.key)
            .unwrap()
            .created = Instant::now() - PENDING_TTL;
        let new = c.lookup("https://fake.test/old").to_fetch.unwrap();
        c.store(old, Err(anyhow::anyhow!("late completion")));
        assert!(matches!(
            c.lookup_peek("https://fake.test/old"),
            Lookup::Pending
        ));
        c.store(new, Err(anyhow::anyhow!("new completion")));
        lock_state(&c.state)
            .entries
            .values_mut()
            .next()
            .unwrap()
            .created = Instant::now() - NEGATIVE_TTL;
        let _another = c.lookup("https://fake.test/another");
        assert_eq!(lock_state(&c.state).entries.len(), 1);
    }

    #[test]
    fn bounds_completed_entries_and_pending_work() {
        let c = cache();
        for i in 0..MAX_ENTRIES + 20 {
            let request = c
                .lookup(&format!("https://fake.test/{i}"))
                .to_fetch
                .unwrap();
            c.store(request, Err(anyhow::anyhow!("missing")));
        }
        assert_eq!(lock_state(&c.state).entries.len(), MAX_ENTRIES);
        let mut in_flight = Vec::with_capacity(MAX_PENDING);
        for i in 0..MAX_PENDING {
            let req = c
                .lookup(&format!("https://fake.test/pending{i}"))
                .to_fetch
                .expect("should accept up to MAX_PENDING in-flight fetches");
            in_flight.push(req);
        }
        assert!(c.lookup("https://fake.test/overflow").to_fetch.is_none());
        assert_eq!(lock_state(&c.state).entries.len(), MAX_ENTRIES);
        drop(in_flight);
    }

    #[test]
    fn capacity_eviction_keeps_recently_used_entries() {
        let c = cache();
        for i in 0..MAX_ENTRIES {
            let request = c
                .lookup(&format!("https://fake.test/{i}"))
                .to_fetch
                .unwrap();
            c.store(request, Err(anyhow::anyhow!("missing")));
        }
        c.lookup("https://fake.test/0");
        let _new = c.lookup("https://fake.test/new");
        let cache = lock_state(&c.state);
        assert!(
            cache
                .entries
                .contains_key(&c.match_provider("https://fake.test/0").unwrap())
        );
        assert!(
            !cache
                .entries
                .contains_key(&c.match_provider("https://fake.test/1").unwrap())
        );
    }

    #[test]
    fn recovers_cleanly_from_poisoned_mutex() {
        let c = Arc::new(cache());
        let state = Arc::clone(&c.state);
        let _ = std::thread::spawn(move || {
            let _guard = state.lock().unwrap();
            panic!("poison cache mutex");
        })
        .join();
        assert!(c.state.is_poisoned());
        let req = c.lookup("https://fake.test/recovered").to_fetch.unwrap();
        c.store(req, Err(anyhow::anyhow!("ok")));
        assert!(matches!(
            c.lookup_peek("https://fake.test/recovered"),
            Lookup::Failed
        ));
    }

    #[test]
    fn allowed_thumbnail_url_enforces_https_and_domain_allowlist() {
        assert_eq!(
            allowed_thumbnail_url("https://i.ytimg.com/vi/abc/hqdefault.jpg", &["ytimg.com"])
                .as_deref(),
            Some("https://i.ytimg.com/vi/abc/hqdefault.jpg")
        );
        assert_eq!(
            allowed_thumbnail_url("https://ytimg.com/x.jpg", &["ytimg.com"]).as_deref(),
            Some("https://ytimg.com/x.jpg")
        );
        for bad in [
            "",
            "http://i.ytimg.com/x.jpg",
            "https://127.0.0.1/x.jpg",
            "https://[::1]/x.jpg",
            "https://evil-ytimg.com/x.jpg",
            "https://i.ytimg.com.evil.example/x.jpg",
            "https://user@i.ytimg.com/x.jpg",
            "https://i.ytimg.com:8443/x.jpg",
        ] {
            assert!(
                allowed_thumbnail_url(bad, &["ytimg.com"]).is_none(),
                "should reject {bad}"
            );
        }
    }
}
