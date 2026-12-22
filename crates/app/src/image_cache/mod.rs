//! A self-evicting, disk-backed image cache for the chat log.
//!
//! Two problems this solves:
//!
//! 1. **Unbounded RAM.** gpui's *global* asset cache never evicts — every image URL
//!    ever drawn stays decoded (BGRA, all frames) in RAM for the process lifetime,
//!    which over a long multi-channel session grows unbounded (animated emotes
//!    dominate). gpui's bundled `RetainAllImageCache` also never evicts despite its
//!    name. This [`ImageCache`] tracks decoded bytes and evicts least recently
//!    used off-screen images above a memory budget, plus age-based cleanup.
//!    Each image pins its entry through gpui element state, which survives cached
//!    view reuse even when `load` is not called again. Visible images stay resident;
//!    off-screen ones re-load when scrolled back.
//!
//! 2. **Re-download on every miss.** gpui's image loader fetches over HTTP on every
//!    cache miss (no disk cache) and re-decodes — so a short eviction lifetime makes
//!    emotes that scroll off and back churn the network and load slowly, and nothing
//!    survives a restart. So we keep a persistent on-disk byte cache keyed by
//!    URL hash and read disk-first: [`fetch::load_cached`] writes each
//!    fetched image to `<cache>/backseater-cache/images/<hash>` and, on a later miss,
//!    decodes straight from those bytes — no network. So a first load this session
//!    of a previously-seen emote, and any reload after eviction, is a fast local
//!    read; only a truly first-ever sighting hits the network.
//!
//! Remote images are decoded by [`decode::decode_frames`] (GIF/WebP-aware, mirroring
//! gpui's own loader) with source byte, canvas, and animation work limits. Frames
//! larger than the largest size we render are downscaled at decode time
//! ([`decode::max_decode_height`]). Decoded BGRA frames cost `w×h×4×frames` in
//! heap *and* GPU atlas for as long as the image is resident — a 500×500 46-frame
//! Kick GIF is 44 MB decoded for a ≤64px render; capped it's under 1 MB.
//!
//! The cache is **app-wide** (one instance shared by every tab via [`LruImageCache::shared`]),
//! so an emote loaded in one tab is reused everywhere without re-fetching or re-decoding.

mod decode;
mod disk;
mod fetch;

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::FutureExt;
use gpui::{
    App, AppContext, Asset, Entity, ImageCache, ImageCacheError, ImgResourceLoader, RenderImage,
    Resource, WeakEntity, Window, hash,
};

/// Soft limit: images still used by a window are retained even above this budget.
/// GPU atlas storage is additional to these decoded frame bytes.
const DECODED_CACHE_BUDGET: usize = 256 * 1024 * 1024;
const MEMORY_SWEEP_INTERVAL: Duration = Duration::from_secs(1);

/// How long to wait before retrying an image whose load failed, so a permanently
/// broken image (undecodable format, dead CDN) doesn't re-fetch every single frame
/// while still on screen, but a transient failure recovers on its own shortly.
const FAILED_RETRY_COOLDOWN: Duration = Duration::from_secs(10);

/// Pseudo-scheme marking a **poster** load: fetch/disk-cache the real URL's bytes
/// exactly like a normal load (same disk file — the compressed bytes are shared),
/// but decode **only the first frame**. Decoding an animated emote's full frame
/// set is what dominated CPU while fast-scrolling the picker (the thumbnails are
/// static, yet every scrolled-past emote paid the whole-animation decode); a
/// poster can display before the full animation finishes decoding. Both entries
/// share their in-flight compressed bytes through `fetch::image_bytes`.
pub(crate) const POSTER_PREFIX: &str = "poster://";

/// Loading or loaded image stored inside a [`Slot`].
enum CachedImage {
    Loading(futures::future::Shared<gpui::Task<Result<Arc<RenderImage>, ImageCacheError>>>),
    Loaded(Result<Arc<RenderImage>, ImageCacheError>),
}

impl CachedImage {
    fn get(&mut self) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        match self {
            Self::Loading(task) => {
                let result = task.clone().now_or_never()?;
                *self = Self::Loaded(result.clone());
                Some(result)
            }
            Self::Loaded(result) => Some(result.clone()),
        }
    }
}

/// One cache slot for a URL: either a (loading/loaded) gpui image, or a failure
/// awaiting retry after a cooldown.
enum Slot {
    /// A cached image load (in-flight or finished).
    Image(CachedImage),
    /// The last load failed at this instant; retried once the cooldown elapses.
    Failed(Instant),
}

/// Immutable per-URL animation frame schedule, computed once when a multi-frame
/// [`RenderImage`] finishes decoding so every visible instance of the same emote
/// shares one wall-clock phase without per-element timer state.
pub(crate) struct FrameTimeline {
    cumulative_ms: Vec<u64>,
    total_ms: u64,
}

impl FrameTimeline {
    /// Clamp zero/sub-10ms GIF/WebP frame delays (browsers normalize 0ms frames)
    /// so the animation clock always moves forward instead of spinning every repaint.
    const MIN_FRAME_DELAY_MS: u64 = 20;

    pub(crate) fn from_image(image: &RenderImage) -> Option<Arc<Self>> {
        let count = image.frame_count();
        if count <= 1 {
            return None;
        }
        let mut cumulative_ms = Vec::with_capacity(count);
        let mut total_ms = 0u64;
        for idx in 0..count {
            let ms = Duration::from(image.delay(idx))
                .as_millis()
                .max(u128::from(Self::MIN_FRAME_DELAY_MS));
            let delay_ms = u64::try_from(ms).unwrap_or(u64::MAX);
            total_ms = total_ms.saturating_add(delay_ms);
            cumulative_ms.push(total_ms);
        }
        (total_ms > 0).then(|| {
            Arc::new(Self {
                cumulative_ms,
                total_ms,
            })
        })
    }

    /// Returns `(frame_index, remaining_delay_until_next_frame)` for a process-wide
    /// elapsed millisecond counter.
    pub(crate) fn frame_at(&self, elapsed_ms: u64) -> (usize, Duration) {
        let phase = elapsed_ms % self.total_ms;
        let idx = self
            .cumulative_ms
            .partition_point(|&end| end <= phase)
            .min(self.cumulative_ms.len() - 1);
        let remaining = self.cumulative_ms[idx].saturating_sub(phase).max(1);
        (idx, Duration::from_millis(remaining))
    }
}

/// One cached slot, its decoded cost, and leases held by rendered windows.
struct Entry {
    slot: Slot,
    last_used: Instant,
    decoded_bytes: usize,
    timeline: Option<Arc<FrameTimeline>>,
    pin: Arc<()>,
    /// Views already awaiting a `Loading` slot's completion notification, so
    /// secondary windows/tabs/cells get notified without spawning duplicate tasks.
    waiters: Vec<(gpui::WindowId, gpui::EntityId)>,
}

struct ImagePin {
    _pin: Arc<()>,
    retry: Option<(Instant, gpui::Task<()>)>,
}

impl Entry {
    fn new(slot: Slot, now: Instant) -> Self {
        Self {
            slot,
            last_used: now,
            decoded_bytes: 0,
            timeline: None,
            pin: Arc::new(()),
            waiters: Vec::new(),
        }
    }

    fn mark_used(&mut self, hash: u64, now: Instant, window: &mut Window, cx: &mut App) {
        self.last_used = now;
        // Cached views recycle element state without re-running image layout.
        // A pin disappears only when the image leaves that window's next frame.
        window.with_global_id(("cached-image-pin", hash).into(), |id, window| {
            window.with_element_state(id, |state: Option<ImagePin>, window| {
                let mut state = state
                    .filter(|state| Arc::ptr_eq(&state._pin, &self.pin))
                    .unwrap_or_else(|| ImagePin {
                        _pin: self.pin.clone(),
                        retry: None,
                    });
                if let Slot::Failed(failed_at) = &self.slot
                    && state.retry.as_ref().is_none_or(|(at, _)| at != failed_at)
                {
                    let delay =
                        FAILED_RETRY_COOLDOWN.saturating_sub(now.duration_since(*failed_at));
                    let timer = cx.background_executor().timer(delay);
                    // Element state owns the task: scrolling away or closing
                    // the window cancels it. Refreshing the live window also
                    // retries static images inside cached views, without
                    // retaining or notifying a potentially released view.
                    state.retry = Some((
                        *failed_at,
                        window.spawn(cx, async move |cx| {
                            timer.await;
                            let _ = cx.update(|window, _| window.refresh());
                        }),
                    ));
                }
                ((), state)
            });
        });
    }

    fn is_visible(&self) -> bool {
        Arc::strong_count(&self.pin) > 1
    }

    fn account_image(&mut self, image: &RenderImage) -> usize {
        if self.decoded_bytes != 0 {
            return 0;
        }
        self.decoded_bytes = (0..image.frame_count())
            .filter_map(|frame| image.as_bytes(frame))
            .map(<[u8]>::len)
            .sum();
        self.timeline = FrameTimeline::from_image(image);
        self.decoded_bytes
    }
}

/// An [`ImageCache`] with a decoded-memory budget, age-based eviction, and a
/// persistent on-disk byte cache. Visible images are exempt from eviction.
pub struct LruImageCache {
    weak: WeakEntity<Self>,
    entries: HashMap<u64, Entry>,
    decoded_bytes: usize,
    budget: usize,
    #[cfg(test)]
    offline: bool,
    /// Off-screen images expire this long after they were last loaded by a view.
    lifetime: Duration,
}

/// Holds the single app-wide image cache as a gpui global, so every tab (and the
/// picker, usercards, ...) share one cache — an emote loaded anywhere is reused
/// everywhere without re-fetching or re-decoding.
struct GlobalImageCache(Entity<LruImageCache>);

impl gpui::Global for GlobalImageCache {}

impl LruImageCache {
    #[cfg(test)]
    pub(crate) fn install_for_test(cx: &mut App) {
        let cache = Self::new(Duration::from_secs(600), cx);
        cache.update(cx, |cache, _| cache.offline = true);
        cx.set_global(GlobalImageCache(cache));
    }

    #[cfg(test)]
    pub(crate) fn install_for_test_with_image(url: &str, image: Arc<RenderImage>, cx: &mut App) {
        let cache = Self::new(Duration::from_secs(600), cx);
        let gpui::ImageSource::Resource(resource) = gpui::ImageSource::from(url.to_string()) else {
            panic!("test image must use the resource cache");
        };
        let key = hash(&resource);
        cache.update(cx, |cache, _| {
            cache.offline = false;
            cache.entries.insert(
                key,
                Entry::new(Slot::Image(CachedImage::Loaded(Ok(image))), Instant::now()),
            );
        });
        cx.set_global(GlobalImageCache(cache));
    }

    /// The app-wide shared cache, created on first use. All callers get the same
    /// entity, so its eviction/disk cache is shared across the whole app. The first
    /// call starts the single periodic eviction sweep: ticks every
    /// [`MEMORY_SWEEP_INTERVAL`] (1s) only while over budget or loads are in
    /// flight, and sleeps for `sweep_interval` when idle (completed loads also
    /// account and trim immediately on completion).
    pub fn shared(lifetime: Duration, sweep_interval: Duration, cx: &mut App) -> Entity<Self> {
        if !cx.has_global::<GlobalImageCache>() {
            let cache = Self::new(lifetime, cx);
            cx.set_global(GlobalImageCache(cache.clone()));
            // One startup prune of the on-disk byte cache (age-based GC).
            crate::bridge::runtime().spawn_blocking(disk::prune_disk_cache);
            let fast_interval = sweep_interval.min(MEMORY_SWEEP_INTERVAL);
            let weak = cache.downgrade();
            cx.spawn(async move |cx| {
                let mut next_delay = sweep_interval;
                loop {
                    cx.background_executor().timer(next_delay).await;
                    let next = cx.update(|cx| match weak.upgrade() {
                        Some(cache) => {
                            let fast = cache.update(cx, |c, cx| {
                                c.sweep(cx);
                                c.needs_fast_sweep()
                            });
                            Some(if fast { fast_interval } else { sweep_interval })
                        }
                        None => None,
                    });
                    match next {
                        Some(delay) => next_delay = delay,
                        None => break, // cache gone (app shutting down)
                    }
                }
            })
            .detach();
        }
        cx.global::<GlobalImageCache>().0.clone()
    }

    /// Returns the app-wide cache if [`shared`](Self::shared) has created it (it
    /// has, by the time anything renders). The [`AnimatedImage`](crate::animated_img)
    /// element loads through this.
    pub fn try_shared(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalImageCache>().map(|g| g.0.clone())
    }

    /// Creates the cache as an entity (the form gpui's `image_cache(..)` element
    /// wants). Frees all decoded frames when released. Prefer [`shared`](Self::shared).
    fn new(lifetime: Duration, cx: &mut App) -> Entity<Self> {
        let e = cx.new(|cx| LruImageCache {
            weak: cx.weak_entity(),
            entries: HashMap::new(),
            decoded_bytes: 0,
            budget: DECODED_CACHE_BUDGET,
            #[cfg(test)]
            offline: false,
            lifetime,
        });
        cx.observe_release(&e, |cache, cx| {
            for (_, entry) in std::mem::take(&mut cache.entries) {
                drop_slot(entry.slot, None, cx);
            }
        })
        .detach();
        e
    }

    /// Frees expired and over-budget off-screen images, including GPU textures
    /// in every window. Visible element-state pins override both eviction rules.
    fn sweep(&mut self, cx: &mut App) {
        for entry in self.entries.values_mut() {
            if entry.decoded_bytes == 0
                && let Slot::Image(item) = &mut entry.slot
                && let Some(Ok(image)) = item.get()
            {
                self.decoded_bytes += entry.account_image(&image);
            }
        }
        let now = Instant::now();
        let stale: Vec<u64> = self
            .entries
            .iter()
            .filter(|(_, e)| !e.is_visible() && now.duration_since(e.last_used) > self.lifetime)
            .map(|(&hash, _)| hash)
            .collect();
        for hash in stale {
            self.remove(hash, None, cx);
        }
        self.trim_to_budget(None, cx);
    }

    /// Whether the periodic sweep should keep polling at the fast 1s cadence:
    /// true only while decoded memory exceeds the soft budget (e.g. waiting for
    /// visible images to scroll off-screen) or while loads are still in flight.
    fn needs_fast_sweep(&self) -> bool {
        self.decoded_bytes > self.budget
            || self
                .entries
                .values()
                .any(|entry| matches!(entry.slot, Slot::Image(CachedImage::Loading(_))))
    }

    /// Accounts a completed load and immediately trims off-screen over-budget
    /// entries so budget enforcement doesn't wait for the idle 60s sweep.
    fn on_load_complete(&mut self, hash: u64, cx: &mut App) {
        let Some(entry) = self.entries.get_mut(&hash) else {
            return;
        };
        let added = if let Slot::Image(item) = &mut entry.slot
            && let Some(Ok(image)) = item.get()
        {
            entry.account_image(&image)
        } else {
            0
        };
        self.decoded_bytes += added;
        if added > 0 {
            self.trim_to_budget(None, cx);
        }
    }

    fn trim_to_budget(&mut self, mut window: Option<&mut Window>, cx: &mut App) {
        if self.decoded_bytes <= self.budget {
            return;
        }
        let mut candidates: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.decoded_bytes > 0 && !entry.is_visible())
            .map(|(&hash, entry)| (entry.last_used, hash))
            .collect();
        candidates.sort_unstable();
        for (_, hash) in candidates {
            self.remove(hash, window.as_deref_mut(), cx);
            if self.decoded_bytes <= self.budget {
                break;
            }
        }
    }

    fn remove(&mut self, hash: u64, window: Option<&mut Window>, cx: &mut App) {
        if let Some(entry) = self.entries.remove(&hash) {
            self.decoded_bytes -= entry.decoded_bytes;
            drop_slot(entry.slot, window, cx);
        }
    }
}

/// Frees a slot's decoded image (from every window), if it holds one that finished
/// loading. A failed slot has nothing to free.
fn drop_slot(slot: Slot, window: Option<&mut Window>, cx: &mut App) {
    if let Slot::Image(mut item) = slot
        && let Some(Ok(image)) = item.get()
    {
        cx.drop_image(image, window);
    }
}

/// Runs a remote image load (disk lookup → HTTP fetch → disk write → blocking
/// decode) entirely on [`crate::bridge::runtime`] and hands the finished
/// [`RenderImage`] back to GPUI once over a single `oneshot`. Dropping the
/// returned GPUI `Task` cancels the Tokio work via `tx.closed()`.
fn spawn_remote_load<F>(
    fut: F,
    cx: &App,
) -> futures::future::Shared<gpui::Task<Result<Arc<RenderImage>, ImageCacheError>>>
where
    F: Future<Output = Result<Arc<RenderImage>, ImageCacheError>> + Send + 'static,
{
    let (mut tx, rx) = tokio::sync::oneshot::channel();
    crate::bridge::runtime().spawn(async move {
        let result = tokio::select! {
            _ = tx.closed() => return,
            result = fut => result,
        };
        let _ = tx.send(result);
    });
    cx.background_executor()
        .spawn(async move {
            rx.await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("image load task dropped").into()))
        })
        .shared()
}

pub(crate) type LoadedImage = (Arc<RenderImage>, Option<Arc<FrameTimeline>>);

impl LruImageCache {
    fn load_inner(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<LoadedImage, ImageCacheError>> {
        #[cfg(test)]
        if self.offline {
            return None;
        }
        let hash = hash(resource);
        let now = Instant::now();

        if let Some(entry) = self.entries.get_mut(&hash) {
            match &mut entry.slot {
                Slot::Image(item) => match item.get() {
                    // A failed load must NOT stay cached: a transient network blip or
                    // a decode race would otherwise leave the image blank forever (it
                    // stays `Loaded(Err)` and every re-draw returns the same error).
                    // Mark it failed-now so we retry after a cooldown (not every frame).
                    Some(Err(err)) => {
                        tracing::warn!("image: load failed (will retry after cooldown): {err:#}");
                        entry.slot = Slot::Failed(now);
                        entry.waiters.clear();
                        entry.mark_used(hash, now, window, cx);
                        return None;
                    }
                    Some(Ok(image)) => {
                        entry.waiters.clear();
                        entry.mark_used(hash, now, window, cx);
                        let added = entry.account_image(&image);
                        let timeline = entry.timeline.clone();
                        self.decoded_bytes += added;
                        if added > 0 {
                            self.trim_to_budget(Some(window), cx);
                        }
                        return Some(Ok((image, timeline)));
                    }
                    None => {
                        let loading_task = match item {
                            CachedImage::Loading(task) => Some(task.clone()),
                            CachedImage::Loaded(_) => None,
                        };
                        entry.mark_used(hash, now, window, cx);
                        // A second view/window hit an in-flight load: register
                        // its view for notification on completion so cached
                        // views (LogView, EmoteCell, popouts) don't stay blank.
                        if let Some(task) = loading_task {
                            let entity = window.current_view();
                            let waiter = (window.window_handle().window_id(), entity);
                            if !entry.waiters.contains(&waiter) {
                                entry.waiters.push(waiter);
                                window
                                    .spawn(cx, async move |cx| {
                                        _ = task.await;
                                        cx.on_next_frame(move |_, cx| cx.notify(entity));
                                    })
                                    .detach();
                            }
                        }
                        return None;
                    }
                },
                // Previously failed: retry once the cooldown elapses, else stay blank
                // (without re-spawning a fetch every frame).
                Slot::Failed(at) => {
                    if now.duration_since(*at) < FAILED_RETRY_COOLDOWN {
                        entry.mark_used(hash, now, window, cx);
                        return None;
                    }
                    self.entries.remove(&hash); // cooldown over → fall through to retry
                }
            }
        }

        // Miss: spawn the load and store a Loading entry (so concurrent draws of the
        // same image share one fetch/decode). The view is notified when it finishes.
        // Only remote URLs go through the disk cache + our decoder; embedded/path
        // resources (bundled Kick badges, the platform icon) decode via gpui's own
        // loader — they're small statics, identical either way.
        let task = match resource {
            // Poster: the picker's static thumbnails — shared bytes, first-frame
            // decode (see [`POSTER_PREFIX`]). Its own slot (the hash covers the
            // prefix), so the cell's full animation is a separate entry.
            Resource::Uri(uri) if uri.starts_with(POSTER_PREFIX) => {
                let url = uri[POSTER_PREFIX.len()..].to_string();
                let file = disk::cache_file(&url);
                spawn_remote_load(fetch::load_poster(url, file), cx)
            }
            Resource::Uri(uri) => {
                let url = uri.to_string();
                let file = disk::cache_file(&url);
                spawn_remote_load(fetch::load_cached(url, file), cx)
            }
            other => {
                let fut = <ImgResourceLoader as Asset>::load(other.clone(), cx);
                cx.background_executor().spawn(fut).shared()
            }
        };
        let entity = window.current_view();
        let waiter = (window.window_handle().window_id(), entity);
        let mut entry = Entry::new(Slot::Image(CachedImage::Loading(task.clone())), now);
        entry.waiters.push(waiter);
        entry.mark_used(hash, now, window, cx);
        self.entries.insert(hash, entry);

        let weak_cache = self.weak.clone();
        let task_for_account = task.clone();
        cx.spawn(async move |cx| {
            _ = task_for_account.await;
            cx.update(|cx| {
                if let Some(cache) = weak_cache.upgrade() {
                    cache.update(cx, |cache, cx| cache.on_load_complete(hash, cx));
                }
            });
        })
        .detach();

        window
            .spawn(cx, async move |cx| {
                _ = task.await;
                cx.on_next_frame(move |_, cx| cx.notify(entity));
            })
            .detach();

        None
    }
}

impl ImageCache for LruImageCache {
    fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        self.load_inner(resource, window, cx)
            .map(|res| res.map(|(img, _)| img))
    }
}

/// Loads `url` through the app-wide cache along with its precomputed animation
/// schedule — the load path of the [`AnimatedImage`](crate::animated_img)
/// element. `None` while loading or during a failure cooldown.
pub(crate) fn load_animated_image(
    url: &gpui::SharedString,
    window: &mut Window,
    cx: &mut App,
) -> Option<Result<LoadedImage, ImageCacheError>> {
    let cache = LruImageCache::try_shared(cx)?;
    // Parse the way `img()` does: http(s) URLs become `Resource::Uri` (fetched +
    // disk-cached), anything else `Resource::Embedded` (the bundled Kick badge
    // paths like "kick/badges/moderator.webp", served by `assets.rs`).
    let gpui::ImageSource::Resource(resource) = gpui::ImageSource::from(url.clone()) else {
        return None;
    };
    cache.update(cx, |cache, cx| cache.load_inner(&resource, window, cx))
}

#[cfg(test)]
mod tests {
    use super::decode::{
        MAX_ANIMATION_FRAMES, MAX_IMAGE_BYTES, MAX_IMAGE_DIMENSION, decode_frames, decode_poster,
        finish_frame, max_decode_height,
    };
    use super::disk::{
        DISK_PRUNE_WRITE_THRESHOLD, prune_disk_cache_dir, read_cached_bytes, should_trigger_prune,
        stable_url_hash,
    };
    use super::fetch::{
        load_cached, load_poster, read_response_bytes, test_decode_semaphore, validate_image_host,
    };
    use super::*;
    use gpui::{IntoElement, ParentElement, Render, Styled, TestAppContext};

    fn ready_entry(widths: &[u32], now: Instant) -> Entry {
        let frames = widths
            .iter()
            .map(|&width| image::Frame::new(image::RgbaImage::new(width, 1)))
            .collect::<Vec<_>>();
        Entry::new(
            Slot::Image(CachedImage::Loaded(Ok(Arc::new(RenderImage::new(frames))))),
            now,
        )
    }

    #[gpui::test]
    fn budget_accounts_all_frames_and_evicts_least_recently_used(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let cache = LruImageCache::new(Duration::from_secs(600), cx);
            cache.update(cx, |cache, cx| {
                cache.budget = 24;
                let now = Instant::now();
                for (key, age) in [(1, 30), (2, 20), (3, 10)] {
                    cache
                        .entries
                        .insert(key, ready_entry(&[1, 2], now - Duration::from_secs(age)));
                }
                cache.sweep(cx);
                assert_eq!(cache.decoded_bytes, 24);
                assert!(!cache.entries.contains_key(&1));
                assert!(cache.entries.contains_key(&2));
                assert!(cache.entries.contains_key(&3));

                cache.entries.get_mut(&2).unwrap().last_used = now;
                cache.entries.insert(4, ready_entry(&[3], now));
                cache.sweep(cx);
                assert_eq!(cache.decoded_bytes, 24);
                assert!(!cache.entries.contains_key(&3));
                assert!(cache.entries.contains_key(&2));
                assert!(cache.entries.contains_key(&4));
                cache.sweep(cx);
                assert_eq!(cache.decoded_bytes, 24, "sweeps do not double-count");
            });
        });
    }

    #[gpui::test]
    fn visible_images_survive_budget_and_age_until_all_windows_release_them(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let cache = LruImageCache::new(Duration::from_secs(1), cx);
            cache.update(cx, |cache, cx| {
                cache.budget = 1;
                let entry = ready_entry(&[2, 2], Instant::now() - Duration::from_secs(2));
                let first_window = entry.pin.clone();
                let second_window = entry.pin.clone();
                cache.entries.insert(1, entry);
                cache.sweep(cx);
                assert_eq!(cache.decoded_bytes, 16);
                drop(first_window);
                cache.sweep(cx);
                assert_eq!(cache.decoded_bytes, 16);
                drop(second_window);
                cache.sweep(cx);
                assert!(cache.entries.is_empty());
                assert_eq!(cache.decoded_bytes, 0);
            });
        });
    }

    #[gpui::test]
    fn sweep_accounts_completed_loads_without_another_draw(cx: &mut TestAppContext) {
        let cache = cx.update(|cx| {
            let cache = LruImageCache::new(Duration::from_secs(600), cx);
            let task = cx
                .background_executor()
                .spawn(async {
                    Ok(Arc::new(RenderImage::new(vec![image::Frame::new(
                        image::RgbaImage::new(2, 2),
                    )])))
                })
                .shared();
            cache.update(cx, |cache, _| {
                cache.budget = 8;
                cache.entries.insert(
                    1,
                    Entry::new(Slot::Image(CachedImage::Loading(task)), Instant::now()),
                );
            });
            cache
        });
        cx.run_until_parked();
        cx.update(|cx| {
            cache.update(cx, |cache, cx| {
                cache.sweep(cx);
                assert!(cache.entries.is_empty());
                assert_eq!(cache.decoded_bytes, 0);
            });
        });
    }

    struct PinnedImageView {
        cache: Entity<LruImageCache>,
        show_image: bool,
        renders: usize,
    }

    impl Render for PinnedImageView {
        fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
            self.renders += 1;
            let count = if self.show_image { 3usize } else { 0 };
            gpui::div()
                .size_full()
                .children((0..count).flat_map(|index| {
                    [
                        gpui::img("image-cache-test")
                            .size(gpui::px(10.))
                            .image_cache(&self.cache)
                            .into_any_element(),
                        crate::animated_img::animated_img(
                            ("animated-pin-test", index),
                            "image-cache-test",
                            gpui::px(10.),
                        )
                        .into_any_element(),
                    ]
                }))
        }
    }

    struct CachedImageRoot(Entity<PinnedImageView>);

    impl Render for CachedImageRoot {
        fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
            let mut style = gpui::StyleRefinement::default();
            style.size.width = Some(gpui::px(10.).into());
            style.size.height = Some(gpui::px(10.).into());
            gpui::div().child(gpui::AnyView::from(self.0.clone()).cached(style))
        }
    }

    #[gpui::test]
    fn cached_view_keeps_image_pinned_without_loading_it_again(cx: &mut TestAppContext) {
        let (cache, view, key) = cx.update(|cx| {
            let cache = LruImageCache::new(Duration::from_secs(1), cx);
            cx.set_global(GlobalImageCache(cache.clone()));
            let gpui::ImageSource::Resource(resource) = gpui::ImageSource::from("image-cache-test")
            else {
                panic!("test image must use the resource cache");
            };
            let key = hash(&resource);
            cache.update(cx, |cache, _| {
                cache.entries.insert(key, ready_entry(&[1], Instant::now()));
                cache.budget = 0;
            });
            let view = cx.new(|_| PinnedImageView {
                cache: cache.clone(),
                show_image: true,
                renders: 0,
            });
            (cache, view, key)
        });
        let (_, visual) = cx.add_window_view(|_, _| CachedImageRoot(view.clone()));
        visual.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
            assert!(cache.read(cx).entries[&key].is_visible());
            let renders = view.read(cx).renders;
            window.draw(cx).clear(cx);
            assert_eq!(
                view.read(cx).renders,
                renders,
                "second frame reuses the view"
            );
        });
        visual.cx.update(|cx| {
            cache.update(cx, |cache, cx| {
                cache.entries.get_mut(&key).unwrap().last_used =
                    Instant::now() - Duration::from_secs(2);
                cache.sweep(cx);
                assert!(cache.entries.contains_key(&key));
            });
            view.update(cx, |view, cx| {
                view.show_image = false;
                cx.notify();
            });
        });
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        visual.cx.update(|cx| {
            cache.update(cx, |cache, cx| {
                cache.sweep(cx);
                assert!(!cache.entries.contains_key(&key));
                assert_eq!(cache.decoded_bytes, 0);
            });
        });
    }

    #[gpui::test]
    fn repeated_images_remain_pinned_until_the_last_window_stops_showing_them(
        cx: &mut TestAppContext,
    ) {
        let (cache, key) = cx.update(|cx| {
            let cache = LruImageCache::new(Duration::from_secs(600), cx);
            cx.set_global(GlobalImageCache(cache.clone()));
            let gpui::ImageSource::Resource(resource) = gpui::ImageSource::from("image-cache-test")
            else {
                panic!("test image must use the resource cache");
            };
            let key = hash(&resource);
            cache.update(cx, |cache, _| {
                cache.entries.insert(key, ready_entry(&[1], Instant::now()));
                cache.budget = 0;
            });
            (cache, key)
        });
        let mut views = Vec::new();
        for _ in 0..2 {
            let view = cx.update(|cx| {
                cx.new(|_| PinnedImageView {
                    cache: cache.clone(),
                    show_image: true,
                    renders: 0,
                })
            });
            let window = cx.add_window(|_, _| CachedImageRoot(view.clone()));
            let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
            visual.run_until_parked();
            visual.update(|window, cx| {
                window.draw(cx).clear(cx);
                let renders = view.read(cx).renders;
                window.draw(cx).clear(cx);
                assert_eq!(view.read(cx).renders, renders);
            });
            views.push((view, visual));
        }
        for (index, (view, visual)) in views.iter_mut().enumerate() {
            visual.update(|window, cx| {
                view.update(cx, |view, cx| {
                    view.show_image = false;
                    cx.notify();
                });
                window.refresh();
                window.draw(cx).clear(cx);
            });
            visual.cx.update(|cx| {
                cache.update(cx, |cache, cx| {
                    cache.sweep(cx);
                    if index == 0 {
                        assert!(cache.entries[&key].is_visible());
                        assert_eq!(cache.decoded_bytes, 4);
                    } else {
                        assert!(cache.entries.is_empty());
                        assert_eq!(cache.decoded_bytes, 0);
                    }
                });
            });
        }
    }

    fn failed_image_cache(cx: &mut App) -> (Entity<LruImageCache>, u64) {
        let cache = LruImageCache::new(Duration::from_secs(600), cx);
        cx.set_global(GlobalImageCache(cache.clone()));
        let gpui::ImageSource::Resource(resource) = gpui::ImageSource::from("image-cache-test")
        else {
            panic!("test image must use the resource cache");
        };
        let key = hash(&resource);
        cache.update(cx, |cache, _| {
            cache.entries.insert(
                key,
                Entry::new(
                    Slot::Image(CachedImage::Loaded(Err(anyhow::anyhow!(
                        "temporary image failure"
                    )
                    .into()))),
                    Instant::now(),
                ),
            );
        });
        (cache, key)
    }

    #[gpui::test]
    fn failed_images_wake_cached_windows_even_after_the_first_window_closes(
        cx: &mut TestAppContext,
    ) {
        let (cache, key) = cx.update(failed_image_cache);
        let mut views = Vec::new();
        for _ in 0..2 {
            let view = cx.update(|cx| {
                cx.new(|_| PinnedImageView {
                    cache: cache.clone(),
                    show_image: true,
                    renders: 0,
                })
            });
            let window = cx.add_window(|_, _| CachedImageRoot(view.clone()));
            let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
            visual.run_until_parked();
            visual.update(|window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
                assert!(matches!(cache.read(cx).entries[&key].slot, Slot::Failed(_)));
            });
            views.push((view, visual));
        }
        views[0].1.update(|window, _| window.remove_window());
        let (view, visual) = &mut views[1];
        let renders = visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            cache.update(cx, |cache, _| {
                // Make the next load succeed without a download or a notify.
                cache.entries.get_mut(&key).unwrap().slot = ready_entry(&[1], Instant::now()).slot;
            });
            view.read(cx).renders
        });
        visual.executor().advance_clock(FAILED_RETRY_COOLDOWN);
        visual.run_until_parked();
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert!(
                view.read(cx).renders > renders,
                "cooldown refreshes the cached view"
            );
            assert_eq!(cache.read(cx).decoded_bytes, 4);
        });
    }

    #[gpui::test]
    fn offscreen_failed_images_cancel_their_retry_wakeups(cx: &mut TestAppContext) {
        let (cache, key) = cx.update(failed_image_cache);
        let view = cx.update(|cx| {
            cx.new(|_| PinnedImageView {
                cache: cache.clone(),
                show_image: true,
                renders: 0,
            })
        });
        let (_, visual) = cx.add_window_view(|_, _| CachedImageRoot(view.clone()));
        let renders = visual.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
            assert!(matches!(cache.read(cx).entries[&key].slot, Slot::Failed(_)));
            view.update(cx, |view, cx| {
                view.show_image = false;
                cx.notify();
            });
            window.refresh();
            window.draw(cx).clear(cx);
            assert!(!cache.read(cx).entries[&key].is_visible());
            view.read(cx).renders
        });
        visual.executor().advance_clock(FAILED_RETRY_COOLDOWN * 3);
        visual.run_until_parked();
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert_eq!(
                view.read(cx).renders,
                renders,
                "offscreen failures do not poll"
            );
        });
    }

    fn gif(width: u32, height: u32, count: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut bytes);
            for _ in 0..count {
                encoder
                    .encode_frame(image::Frame::new(image::RgbaImage::new(width, height)))
                    .unwrap();
            }
        }
        bytes
    }

    #[tokio::test]
    async fn poster_and_animation_share_one_cold_download() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/emote.gif", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        let bytes = gif(8, 8, 2);
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                let mut read = 0;
                while !request[..read].ends_with(b"\r\n\r\n") {
                    let received = socket.read(&mut request[read..]).await.unwrap();
                    assert!(received > 0, "incomplete HTTP request");
                    read += received;
                }
                count.fetch_add(1, Ordering::Relaxed);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                socket.write_all(header.as_bytes()).await.unwrap();
                socket.write_all(&bytes).await.unwrap();
            }
        });
        let (poster, animation) =
            tokio::join!(load_poster(url.clone(), None), load_cached(url, None));
        assert_eq!(poster.unwrap().frame_count(), 1);
        assert_eq!(animation.unwrap().frame_count(), 2);
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        server.abort();
    }

    #[tokio::test]
    async fn downloads_pipeline_while_decode_semaphore_is_saturated() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let bytes = gif(4, 4, 2);
        let served = Arc::new(tokio::sync::Notify::new());
        let served_tx = served.clone();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut req = [0u8; 2048];
                let mut read = 0;
                while !req[..read].ends_with(b"\r\n\r\n") {
                    let n = socket.read(&mut req[read..]).await.unwrap();
                    assert!(n > 0);
                    read += n;
                }
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                socket.write_all(header.as_bytes()).await.unwrap();
                socket.write_all(&bytes).await.unwrap();
                served_tx.notify_one();
            }
        });

        // Saturate the single-permit animation decoder.
        let decode_permit = test_decode_semaphore().acquire().await;

        // A queued `load_cached` must still complete its HTTP download while the
        // decoder is busy, and a poster load must finish end-to-end immediately.
        let url_anim = format!("http://{addr}/anim.gif");
        let url_poster = format!("http://{addr}/poster.gif");
        let anim_task = tokio::spawn(load_cached(url_anim, None));
        tokio::time::timeout(Duration::from_secs(5), served.notified())
            .await
            .expect("HTTP download should not wait on decode_semaphore");

        let poster = tokio::time::timeout(Duration::from_secs(5), load_poster(url_poster, None))
            .await
            .expect("poster load should complete while animation decode is busy")
            .unwrap();
        assert_eq!(poster.frame_count(), 1);

        // Releasing the decode permit lets the already-downloaded animation finish.
        drop(decode_permit);
        let anim = tokio::time::timeout(Duration::from_secs(5), anim_task)
            .await
            .expect("animation decode finishes once permit is released")
            .unwrap()
            .unwrap();
        assert_eq!(anim.frame_count(), 2);
        server.abort();
    }

    #[test]
    fn wide_images_are_scaled_and_animation_delays_survive() {
        let delay = image::Delay::from_numer_denom_ms(20, 1);
        let frame = image::Frame::from_parts(image::RgbaImage::new(4096, 1), 0, 0, delay);
        let frame = finish_frame(frame);
        assert_eq!(frame.buffer().dimensions(), (max_decode_height() * 8, 1));
        assert_eq!(frame.delay(), delay);
        let ordinary = finish_frame(image::Frame::new(image::RgbaImage::new(128, 32)));
        assert_eq!(ordinary.buffer().dimensions(), (128, 32));
    }

    #[test]
    fn animations_over_the_frame_budget_become_posters() {
        let bytes = gif(8, 8, MAX_ANIMATION_FRAMES + 1);
        assert_eq!(decode_frames(&bytes, "test").unwrap().frame_count(), 1);
        assert_eq!(
            decode_frames(&gif(8, 8, 2), "test").unwrap().frame_count(),
            2
        );
    }

    #[test]
    fn both_loaders_reject_excessive_canvas_dimensions() {
        let mut bytes = gif(1, 1, 1);
        bytes[6..8].copy_from_slice(&(MAX_IMAGE_DIMENSION as u16 + 1).to_le_bytes());
        assert!(decode_frames(&bytes, "test").is_err());
        assert!(decode_poster(&bytes).is_err());
        bytes[6..8].copy_from_slice(&(MAX_IMAGE_DIMENSION as u16).to_le_bytes());
        bytes[8..10].copy_from_slice(&(MAX_IMAGE_DIMENSION as u16).to_le_bytes());
        assert!(decode_frames(&bytes, "test").is_err());
        assert!(decode_poster(&bytes).is_err());
    }

    #[test]
    fn oversized_disk_entries_are_rejected() {
        let path = std::env::temp_dir().join(format!(
            "backseater-image-limit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_IMAGE_BYTES as u64 + 1).unwrap();
        drop(file);
        let result = read_cached_bytes(&path);
        std::fs::remove_file(&path).unwrap();
        assert!(result.is_err());
    }

    async fn response(header: String, body: Vec<u8>) -> reqwest::Response {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = socket.read(&mut buf).await.unwrap();
                if n == 0 {
                    return;
                }
                request.extend_from_slice(&buf[..n]);
            }
            if socket.write_all(header.as_bytes()).await.is_ok() {
                let _ = socket.write_all(&body).await;
            }
        });
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
            .get(format!("http://{address}"))
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn enforces_download_limit_with_and_without_content_length() {
        let resp = response(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                MAX_IMAGE_BYTES + 1
            ),
            vec![],
        )
        .await;
        assert!(
            read_response_bytes(resp)
                .await
                .unwrap_err()
                .to_string()
                .contains("too large")
        );
        let mut body = format!("{:x}\r\n", MAX_IMAGE_BYTES + 1).into_bytes();
        body.resize(body.len() + MAX_IMAGE_BYTES + 1, b'x');
        body.extend_from_slice(b"\r\n0\r\n\r\n");
        let resp = response(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".into(),
            body,
        )
        .await;
        assert!(
            read_response_bytes(resp)
                .await
                .unwrap_err()
                .to_string()
                .contains("exceeds")
        );
        let resp = response(
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n".into(),
            b"ok".to_vec(),
        )
        .await;
        assert_eq!(read_response_bytes(resp).await.unwrap(), b"ok");
    }

    #[test]
    fn stable_url_hash_is_deterministic() {
        let a = stable_url_hash("https://cdn.7tv.app/emote/01F6MQ33G0000A4H2N5S49M8R7/2x.webp");
        let b = stable_url_hash("https://cdn.7tv.app/emote/01F6MQ33G0000A4H2N5S49M8R7/2x.webp");
        assert_eq!(a, b);
        assert_eq!(format!("{a:032x}").len(), 32);
        assert_ne!(
            a,
            stable_url_hash("https://cdn.7tv.app/emote/01F6MQ33G0000A4H2N5S49M8R7/1x.webp")
        );
    }

    #[test]
    fn prune_disk_cache_enforces_age_and_byte_quota() {
        let dir = std::env::temp_dir().join(format!(
            "backseater-prune-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let now = std::time::SystemTime::now();

        let make = |name: &str, len: usize, age_secs: u64| {
            let p = dir.join(name);
            let f = std::fs::File::create(&p).unwrap();
            f.set_len(len as u64).unwrap();
            f.set_modified(now - Duration::from_secs(age_secs)).unwrap();
        };

        make("expired", 10, 200);
        make("old_tmp.1.2.tmp", 10, 4000);
        make("older_surviving", 60, 100);
        make("middle_surviving", 60, 50);
        make("newest_surviving", 60, 10);

        // Max age 150s removes "expired"; max_bytes 130 removes "older_surviving" (leaves 120 bytes).
        let removed = prune_disk_cache_dir(&dir, now, Duration::from_secs(150), 130);
        assert_eq!(removed, 3);
        assert!(!dir.join("expired").exists());
        assert!(!dir.join("old_tmp.1.2.tmp").exists());
        assert!(!dir.join("older_surviving").exists());
        assert!(dir.join("middle_surviving").exists());
        assert!(dir.join("newest_surviving").exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn frame_timeline_computes_lockstep_frames_and_clamps_zero_delays() {
        let frames = vec![
            image::Frame::from_parts(
                image::RgbaImage::new(1, 1),
                0,
                0,
                image::Delay::from_numer_denom_ms(0, 1),
            ),
            image::Frame::from_parts(
                image::RgbaImage::new(1, 1),
                0,
                0,
                image::Delay::from_numer_denom_ms(100, 1),
            ),
        ];
        let img = RenderImage::new(frames);
        let tl = FrameTimeline::from_image(&img).expect("multi-frame timeline");
        // Frame 0 clamped to 20ms, frame 1 is 100ms → total 120ms.
        assert_eq!(tl.frame_at(0), (0, Duration::from_millis(20)));
        assert_eq!(tl.frame_at(15), (0, Duration::from_millis(5)));
        assert_eq!(tl.frame_at(20), (1, Duration::from_millis(100)));
        assert_eq!(tl.frame_at(119), (1, Duration::from_millis(1)));
        // Loops cleanly at total_ms.
        assert_eq!(tl.frame_at(120), (0, Duration::from_millis(20)));
    }

    #[test]
    fn validate_image_host_blocks_private_and_ipv4_mapped_ipv6() {
        for blocked in [
            "http://localhost/a.png",
            "https://sub.localhost/a.png",
            "http://127.0.0.1/a.png",
            "http://169.254.169.254/latest/meta-data",
            "http://[::1]/a.png",
            "http://[::ffff:127.0.0.1]/a.png",
            "http://[::ffff:169.254.169.254]/a.png",
            "http://[::ffff:10.0.0.1]/a.png",
        ] {
            let url = reqwest::Url::parse(blocked).unwrap();
            assert!(validate_image_host(&url).is_err(), "should block {blocked}");
        }
        let ok = reqwest::Url::parse("https://cdn.7tv.app/emote/abc/1x.webp").unwrap();
        assert!(validate_image_host(&ok).is_ok());
    }

    #[gpui::test]
    fn needs_fast_sweep_is_false_when_idle_and_true_when_over_budget_or_loading(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let cache = LruImageCache::new(Duration::from_secs(600), cx);
            cache.update(cx, |cache, cx| {
                cache.budget = 16;
                assert!(
                    !cache.needs_fast_sweep(),
                    "empty cache sleeps at idle cadence"
                );

                // Within budget and loaded -> idle cadence.
                let entry = ready_entry(&[2], Instant::now()); // 8 bytes
                cache.entries.insert(1, entry);
                cache.sweep(cx);
                assert_eq!(cache.decoded_bytes, 8);
                assert!(!cache.needs_fast_sweep());

                // Pinned visible entry over budget -> fast cadence until it scrolls off.
                let over = ready_entry(&[8], Instant::now()); // 32 bytes
                let _pin = over.pin.clone();
                cache.entries.insert(2, over);
                cache.sweep(cx);
                assert!(cache.decoded_bytes > cache.budget);
                assert!(cache.needs_fast_sweep());
                drop(_pin);
                cache.sweep(cx);
                assert!(cache.decoded_bytes <= cache.budget);
                assert!(!cache.needs_fast_sweep());

                // In-flight load -> fast cadence.
                let (_tx, rx) =
                    tokio::sync::oneshot::channel::<Result<Arc<RenderImage>, ImageCacheError>>();
                let loading = cx
                    .background_executor()
                    .spawn(async move {
                        rx.await
                            .unwrap_or_else(|_| Err(anyhow::anyhow!("dropped").into()))
                    })
                    .shared();
                cache.entries.insert(
                    3,
                    Entry::new(Slot::Image(CachedImage::Loading(loading)), Instant::now()),
                );
                assert!(cache.needs_fast_sweep());
            });
        });
    }

    #[test]
    fn disk_prune_threshold_triggers_and_resets_counter() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let counter = AtomicU64::new(0);
        let threshold = DISK_PRUNE_WRITE_THRESHOLD;
        assert!(!should_trigger_prune(&counter, threshold / 2, threshold));
        assert_eq!(counter.load(Ordering::Relaxed), threshold / 2);
        assert!(should_trigger_prune(&counter, threshold / 2, threshold));
        assert_eq!(counter.load(Ordering::Relaxed), 0);
        assert!(!should_trigger_prune(&counter, 1024, threshold));
    }
}
