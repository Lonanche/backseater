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
//!    URL hash and read disk-first: [`load_cached`] writes each
//!    fetched image to `<cache>/backseater-cache/images/<hash>` and, on a later miss,
//!    decodes straight from those bytes — no network. So a first load this session
//!    of a previously-seen emote, and any reload after eviction, is a fast local
//!    read; only a truly first-ever sighting hits the network.
//!
//! Remote images are decoded by [`decode_frames`] (GIF/WebP-aware, mirroring gpui's
//! own loader) with source byte, canvas, and animation work limits. Frames larger
//! than the largest size we render are downscaled at decode time
//! ([`max_decode_height`]). Decoded BGRA
//! frames cost `w×h×4×frames` in heap *and* GPU atlas for as long as the image is
//! resident — a 500×500 46-frame Kick GIF is 44 MB decoded for a ≤64px render;
//! capped it's under 1 MB. (Freeing decoded frames after GPU upload
//! isn't expressible in gpui's public API — the atlas is keyed by
//! `RenderImage.id`, whose frames live behind the same `Arc` you must keep to
//! paint — so the decode-time cap is the memory lever.)
//!
//! The cache is **app-wide** (one instance shared by every tab via [`shared`]), so an
//! emote loaded in one tab is reused everywhere without re-fetching or re-decoding.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use futures::FutureExt;
use gpui::{
    App, AppContext, Asset, Entity, ImageCache, ImageCacheError, ImgResourceLoader, RenderImage,
    Resource, Window, hash,
};

const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_IMAGE_DIMENSION: u32 = 4096;
const MAX_FRAME_PIXELS: u64 = 4 * 1024 * 1024;
const MAX_ANIMATION_PIXELS: u64 = 64 * 1024 * 1024;
const MAX_DECODED_BYTES: usize = 16 * 1024 * 1024;
const MAX_ANIMATION_FRAMES: usize = 512;
/// Soft limit: images still used by a window are retained even above this budget.
/// GPU atlas storage is additional to these decoded frame bytes.
const DECODED_CACHE_BUDGET: usize = 256 * 1024 * 1024;
const MEMORY_SWEEP_INTERVAL: Duration = Duration::from_secs(1);

fn load_semaphore() -> &'static async_lock::Semaphore {
    static SEM: std::sync::OnceLock<async_lock::Semaphore> = std::sync::OnceLock::new();
    SEM.get_or_init(|| async_lock::Semaphore::new(32))
}

/// Max concurrent image downloads. Opening the picker renders hundreds of emotes
/// at once; without a cap every uncached one fires an HTTP GET simultaneously and
/// the CDN throttles them to a crawl (observed: a 44 KB emote taking 10 s because
/// it was queued behind a flood). Browsers cap ~6 connections per host; we cap
/// total in-flight downloads so a burst drains a few-at-a-time at full speed
/// instead of all-at-once at a trickle. Acquired in [`fetch_bytes`].
const MAX_CONCURRENT_FETCHES: usize = 32;

/// The global download-concurrency limiter (see [`MAX_CONCURRENT_FETCHES`]).
fn fetch_semaphore() -> &'static async_lock::Semaphore {
    static SEM: std::sync::OnceLock<async_lock::Semaphore> = std::sync::OnceLock::new();
    SEM.get_or_init(|| async_lock::Semaphore::new(MAX_CONCURRENT_FETCHES))
}

/// Max concurrent image *decodes*. Decoding an animated emote unpacks every frame
/// to BGRA (sync work on a background-pool thread); opening the picker makes
/// dozens of emotes visible at once, and uncapped that queues them all
/// simultaneously — saturating every core for seconds (the "open the picker" CPU
/// spike). A small cap does the same total work while leaving cores free for the
/// UI; emotes fill in progressively instead of all-at-once-after-a-freeze.
/// Pinned to 1: fast-scrolling the picker with always-animated cells decodes
/// every scrolled-past emote's full animation, and this bounds that churn to a
/// single core (~9% on a 12-thread CPU vs ~18% at 2, ~30% at 4). Posters have a
/// separate single-decode allowance so thumbnails can progress during animations.
const MAX_CONCURRENT_DECODES: usize = 1;

/// The global decode-concurrency limiter (see [`MAX_CONCURRENT_DECODES`]).
fn decode_semaphore() -> &'static async_lock::Semaphore {
    static SEM: std::sync::OnceLock<async_lock::Semaphore> = std::sync::OnceLock::new();
    SEM.get_or_init(|| async_lock::Semaphore::new(MAX_CONCURRENT_DECODES))
}

fn poster_decode_semaphore() -> &'static async_lock::Semaphore {
    static SEM: std::sync::OnceLock<async_lock::Semaphore> = std::sync::OnceLock::new();
    SEM.get_or_init(|| async_lock::Semaphore::new(1))
}

/// How long to wait before retrying an image whose load failed, so a permanently
/// broken image (undecodable format, dead CDN) doesn't re-fetch every single frame
/// while still on screen, but a transient failure recovers on its own shortly.
const FAILED_RETRY_COOLDOWN: Duration = Duration::from_secs(10);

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

    /// The app-wide shared cache, created on first use. All callers get the same
    /// entity, so its eviction/disk cache is shared across the whole app. The first
    /// call starts the single periodic eviction sweep. Memory pressure is checked
    /// at least once per second, including loads that completed after scrolling away.
    pub fn shared(lifetime: Duration, sweep_interval: Duration, cx: &mut App) -> Entity<Self> {
        if !cx.has_global::<GlobalImageCache>() {
            let cache = Self::new(lifetime, cx);
            cx.set_global(GlobalImageCache(cache.clone()));
            // One startup prune of the on-disk byte cache (age-based GC).
            crate::bridge::runtime().spawn_blocking(prune_disk_cache);
            let weak = cache.downgrade();
            cx.spawn(async move |cx| {
                loop {
                    cx.background_executor()
                        .timer(sweep_interval.min(MEMORY_SWEEP_INTERVAL))
                        .await;
                    let alive = cx.update(|cx| match weak.upgrade() {
                        Some(cache) => {
                            cache.update(cx, |c, cx| c.sweep(cx));
                            true
                        }
                        None => false,
                    });
                    if !alive {
                        break; // cache gone (app shutting down)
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
        let e = cx.new(|_cx| LruImageCache {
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

/// Deterministic 128-bit FNV-1a hash of a URL so disk-cache filenames remain
/// stable across compiler and GPUI upgrades.
fn stable_url_hash(url: &str) -> u128 {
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
fn cache_file(url: &str) -> Option<PathBuf> {
    let dir = bks_auth::store::image_cache_dir().ok()?;
    Some(dir.join(format!("{:032x}", stable_url_hash(url))))
}

/// Pseudo-scheme marking a **poster** load: fetch/disk-cache the real URL's bytes
/// exactly like a normal load (same disk file — the compressed bytes are shared),
/// but decode **only the first frame**. Decoding an animated emote's full frame
/// set is what dominated CPU while fast-scrolling the picker (the thumbnails are
/// static, yet every scrolled-past emote paid the whole-animation decode); a
/// poster can display before the full animation finishes decoding. Both entries
/// share their in-flight compressed bytes through `image_bytes`.
pub(crate) const POSTER_PREFIX: &str = "poster://";

/// Frames taller than this (device px) are downscaled at decode time, preserving
/// aspect ratio. The cap is the largest size we ever render an image from this
/// cache — the emote popup / tooltip preview (≤72 logical px) — times the display
/// scale. 7TV/BTTV/FFZ emotes are already fetched at 1x/2x (≤64px tall) and pass
/// through untouched; this exists for sources with no small variant (Kick's
/// `fullsize`-only emote CDN, legacy 4x files in the disk cache), whose decoded
/// BGRA frames (`w×h×4×frames`, held in heap + GPU atlas while resident) would
/// otherwise be tens of MB *each*.
fn max_decode_height() -> u32 {
    80 * bks_core::preferred_scale() as u32
}

/// Caps height at [`max_decode_height`] and width at eight times that, preserving
/// ordinary wide emotes while bounding extreme aspect ratios. Keeps aspect, then
/// swizzles RGBA→BGRA like gpui's own loader. Every decoded frame passes through
/// here exactly once.
fn finish_frame(frame: image::Frame) -> image::Frame {
    let cap = max_decode_height();
    let width_cap = cap * 8;
    let delay = frame.delay();
    let mut buf = frame.into_buffer();
    let (w, h) = buf.dimensions();
    if w > width_cap || h > cap {
        let scale = (width_cap as f64 / w as f64).min(cap as f64 / h as f64);
        let new_w = ((w as f64 * scale) as u32).max(1);
        let new_h = ((h as f64 * scale) as u32).max(1);
        buf = image::imageops::resize(&buf, new_w, new_h, image::imageops::FilterType::Triangle);
    }
    for px in buf.as_chunks_mut::<4>().0 {
        px.swap(0, 2); // RGBA -> BGRA
    }
    image::Frame::from_parts(buf, 0, 0, delay)
}

/// Shorthand for wrapping an [`image::ImageError`] the way gpui's loader does.
fn image_err(err: image::ImageError) -> ImageCacheError {
    ImageCacheError::Image(Arc::new(err))
}

fn image_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(64 * 1024 * 1024);
    limits
}

fn check_decoder(decoder: &mut impl image::ImageDecoder) -> anyhow::Result<()> {
    let (w, h) = decoder.dimensions();
    anyhow::ensure!(
        u64::from(w) * u64::from(h) <= MAX_FRAME_PIXELS,
        "image has too many pixels"
    );
    decoder.set_limits(image_limits())?;
    Ok(())
}

fn decode_static(bytes: &[u8]) -> Result<image::RgbaImage, ImageCacheError> {
    check_image_size(bytes.len())?;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(anyhow::Error::from)?;
    reader.limits(image_limits());
    let mut decoder = reader.into_decoder().map_err(image_err)?;
    check_decoder(&mut decoder)?;
    Ok(image::DynamicImage::from_decoder(decoder)
        .map_err(image_err)?
        .into_rgba8())
}

/// Decodes `bytes` into a [`RenderImage`] — animated GIF/WebP yield all frames,
/// everything else one. Mirrors gpui's `ImageAssetLoader` (skip individually
/// corrupt animation frames, error only when *all* fail), plus the
/// [`finish_frame`] downscale. `label` is only for log context.
fn decode_frames(bytes: &[u8], label: &str) -> Result<Arc<RenderImage>, ImageCacheError> {
    use image::codecs::gif::GifDecoder;
    use image::codecs::webp::WebPDecoder;
    use image::{AnimationDecoder, ImageFormat};
    use std::io::Cursor;

    check_image_size(bytes.len())?;
    let format = image::guess_format(bytes).map_err(image_err)?;
    let frames: Vec<image::Frame> = match format {
        ImageFormat::Gif => {
            let mut decoder = GifDecoder::new(Cursor::new(bytes)).map_err(image_err)?;
            check_decoder(&mut decoder)?;
            collect_animation_frames(decoder.into_frames(), label)?
        }
        ImageFormat::WebP => {
            let mut decoder = WebPDecoder::new(Cursor::new(bytes)).map_err(image_err)?;
            check_decoder(&mut decoder)?;
            if decoder.has_animation() {
                let _ = decoder.set_background_color(image::Rgba([0, 0, 0, 0]));
                collect_animation_frames(decoder.into_frames(), label)?
            } else {
                let rgba = image::DynamicImage::from_decoder(decoder)
                    .map_err(image_err)?
                    .into_rgba8();
                vec![finish_frame(image::Frame::new(rgba))]
            }
        }
        _ => {
            let rgba = decode_static(bytes)?;
            vec![finish_frame(image::Frame::new(rgba))]
        }
    };
    Ok(Arc::new(RenderImage::new(frames)))
}

/// Collects an animation's frames, skipping individually corrupt ones (some CDN
/// GIFs have a bad trailing frame). Over-budget animations become static posters;
/// errors only if none decode.
fn collect_animation_frames(
    frames: image::Frames<'_>,
    label: &str,
) -> Result<Vec<image::Frame>, ImageCacheError> {
    let mut out = Vec::new();
    let mut decoded_bytes = 0usize;
    let mut decoded_pixels = 0u64;
    for (index, frame) in frames.enumerate() {
        if index >= MAX_ANIMATION_FRAMES {
            out.truncate(1);
            break;
        }
        match frame {
            Ok(frame) => {
                let (w, h) = frame.buffer().dimensions();
                decoded_pixels += u64::from(w) * u64::from(h);
                if decoded_pixels > MAX_ANIMATION_PIXELS {
                    out.truncate(1);
                    break;
                }
                let frame = finish_frame(frame);
                decoded_bytes += frame.buffer().as_raw().len();
                if decoded_bytes > MAX_DECODED_BYTES {
                    out.truncate(1);
                    break;
                }
                out.push(frame);
            }
            Err(err) => {
                tracing::debug!("image: skipping corrupt animation frame in {label}: {err}")
            }
        }
    }
    if out.is_empty() {
        return Err(anyhow::anyhow!("animation could not be decoded: all frames failed").into());
    }
    Ok(out)
}

/// Decodes only the first frame of `bytes` into a single-frame [`RenderImage`]
/// (downscaled + swizzled like every frame), with the same source limits.
fn decode_poster(bytes: &[u8]) -> Result<Arc<RenderImage>, ImageCacheError> {
    let rgba = decode_static(bytes)?;
    let frame = finish_frame(image::Frame::new(rgba));
    Ok(Arc::new(RenderImage::new(vec![frame])))
}

/// Resolves a `poster://` load: bytes from the shared disk cache (or the network,
/// written through for the full-decode path to reuse), then a first-frame-only
/// decode, under the same resource limits as animation loads.
async fn load_poster(
    url: String,
    cache: Option<PathBuf>,
) -> Result<Arc<RenderImage>, ImageCacheError> {
    let _load = load_semaphore().acquire().await;
    let bytes = image_bytes(&url, cache.clone()).await?;
    let _permit = poster_decode_semaphore().acquire().await;
    let result = decode_poster(&bytes);
    if result.is_err()
        && let Some(path) = cache
    {
        crate::bridge::runtime().spawn_blocking(move || {
            let _ = std::fs::remove_file(path);
        });
    }
    result
}

/// How long an unused file survives in the on-disk cache. Without a prune the
/// directory grows forever (every emote ever seen, across all sessions); mtime
/// is refreshed at most once per day on disk hits ([`touch`]), so this is time
/// since last *use*.
const DISK_CACHE_MAX_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// Maximum total size of the on-disk image cache (oldest-used files are evicted
/// first on startup when exceeded).
const DISK_CACHE_MAX_BYTES: u64 = 512 * 1024 * 1024;
/// Minimum elapsed age before bumping a disk-cache entry's mtime, avoiding a
/// metadata write on every hot cache hit.
const TOUCH_MIN_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// Leftover `.tmp` files older than this are swept at startup.
const TMP_MAX_AGE: Duration = Duration::from_secs(60 * 60);

/// Best-effort mtime bump so the prune sees this file as recently used.
fn touch(path: &std::path::Path) {
    let now = std::time::SystemTime::now();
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

/// Deletes cache files not used (mtime) within `max_age`, orphaned `.tmp` files
/// older than `TMP_MAX_AGE`, and oldest-mtime files when total bytes exceed
/// `max_bytes`.
fn prune_disk_cache_dir(
    dir: &std::path::Path,
    now: std::time::SystemTime,
    max_age: Duration,
    max_bytes: u64,
) -> u32 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0u32;
    let mut survivors: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
    let mut total_bytes = 0u64;

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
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

/// Deletes stale or over-quota files in the on-disk cache. Run once at startup
/// on the tokio blocking pool — it's pure filesystem work.
fn prune_disk_cache() {
    let Ok(dir) = bks_auth::store::image_cache_dir() else {
        return;
    };
    let removed = prune_disk_cache_dir(
        &dir,
        std::time::SystemTime::now(),
        DISK_CACHE_MAX_AGE,
        DISK_CACHE_MAX_BYTES,
    );
    if removed > 0 {
        tracing::info!("image cache: pruned {removed} disk files");
    }
}

/// Resolves a URL into a [`RenderImage`], reading from the on-disk byte cache when
/// present and only hitting the network on a disk miss (writing the bytes through
/// for next time). Decoding is ours ([`decode_frames`]: gpui's logic + the
/// downscale cap), runs on the background executor this future is spawned on, and
/// holds a decode-semaphore permit so a picker burst can't saturate every core.
async fn load_cached(
    url: String,
    cache: Option<PathBuf>,
) -> Result<Arc<RenderImage>, ImageCacheError> {
    let _load = load_semaphore().acquire().await;
    let bytes = image_bytes(&url, cache.clone()).await?;
    let _permit = decode_semaphore().acquire().await;
    let result = decode_frames(&bytes, &url);
    if result.is_err()
        && let Some(path) = cache
    {
        crate::bridge::runtime().spawn_blocking(move || {
            let _ = std::fs::remove_file(path);
        });
    }
    result.inspect_err(|err| tracing::warn!("image: decode failed for {url} ({err:#})"))
}

type ByteFuture = futures::future::BoxFuture<'static, Result<Arc<Vec<u8>>, Arc<str>>>;

/// Poster and animation entries share one disk read/download for the real URL.
/// Weak futures neither retain compressed bytes nor keep abandoned downloads alive.
async fn image_bytes(url: &str, cache: Option<PathBuf>) -> anyhow::Result<Arc<Vec<u8>>> {
    static PENDING: std::sync::OnceLock<
        std::sync::Mutex<HashMap<String, futures::future::WeakShared<ByteFuture>>>,
    > = std::sync::OnceLock::new();
    let pending = PENDING.get_or_init(Default::default);
    let future = {
        let mut pending = pending.lock().unwrap();
        pending.retain(|_, task| task.upgrade().is_some());
        if let Some(task) = pending.get(url).and_then(|task| task.upgrade()) {
            task
        } else {
            let key = url.to_string();
            let url = key.clone();
            let task: ByteFuture = async move {
                read_image_bytes(&url, cache)
                    .await
                    .map(Arc::new)
                    .map_err(|err| Arc::<str>::from(format!("{err:#}")))
            }
            .boxed();
            let task = task.shared();
            pending.insert(key, task.downgrade().expect("unpolled future"));
            task
        }
    };
    future.await.map_err(|err| anyhow::anyhow!("{err}"))
}

async fn read_image_bytes(url: &str, cache: Option<PathBuf>) -> anyhow::Result<Vec<u8>> {
    if let Some(path) = cache.clone() {
        let url_owned = url.to_string();
        let disk_hit = crate::bridge::runtime()
            .spawn_blocking(move || -> Option<Vec<u8>> {
                if !path.exists() {
                    return None;
                }
                match read_cached_bytes(&path) {
                    Ok(bytes) => {
                        touch(&path);
                        Some(bytes)
                    }
                    Err(err) => {
                        tracing::warn!("image: disk read failed for {url_owned}: {err:#}");
                        let _ = std::fs::remove_file(&path);
                        None
                    }
                }
            })
            .await
            .ok()
            .flatten();
        if let Some(bytes) = disk_hit {
            return Ok(bytes);
        }
    }
    let bytes = fetch_bytes(url).await?;
    if let Some(path) = cache {
        let bytes_for_disk = bytes.clone();
        let url_owned = url.to_string();
        if let Ok(Err(err)) = crate::bridge::runtime()
            .spawn_blocking(move || write_cache_file_atomic(&path, &bytes_for_disk))
            .await
        {
            tracing::warn!("image: disk write failed for {url_owned}: {err:#}");
        }
    }
    Ok(bytes)
}

/// Writes a disk-cache entry via a sibling temp file + rename so concurrent
/// readers never observe a half-written/truncated file.
fn write_cache_file_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(format!(".{}.{}.tmp", std::process::id(), seq));
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, bytes)?;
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

/// One shared `reqwest::Client` for image downloads, with connection pooling +
/// HTTP/2. Driven on [`crate::bridge::runtime`] (multi-threaded), NOT gpui's
/// `reqwest_client` — that one pins all requests to a single tokio worker thread,
/// which throttled emote downloads to ~10–50 KB/s under a picker burst.
fn image_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .use_rustls_tls()
            .user_agent("backseater/0.1")
            // Validate every redirect hop so a public CDN URL cannot 302 to
            // loopback, link-local, or private network addresses.
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 10 {
                    return attempt.error("too many image redirects");
                }
                if let Err(err) = validate_remote_image_url(attempt.url().as_str()) {
                    return attempt.error(err);
                }
                attempt.follow()
            }))
            // Timeouts, since reqwest's default has none: a hung download would
            // otherwise hold one of the MAX_CONCURRENT_FETCHES permits forever —
            // 32 hung fetches and all image loading stops for the session.
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .expect("building image http client")
    })
}

fn is_public_ipv4(ip: std::net::Ipv4Addr) -> bool {
    !ip.is_loopback()
        && !ip.is_private()
        && !ip.is_link_local()
        && !ip.is_unspecified()
        && !ip.is_broadcast()
}

fn validate_image_host(parsed: &reqwest::Url) -> anyhow::Result<()> {
    match parsed.host() {
        Some(gpui::http_client::Host::Domain(host)) => {
            let h = host.to_ascii_lowercase();
            anyhow::ensure!(
                h != "localhost" && !h.ends_with(".localhost"),
                "refusing loopback image host"
            );
        }
        Some(gpui::http_client::Host::Ipv4(ip)) => {
            anyhow::ensure!(is_public_ipv4(ip), "refusing non-public IPv4 image host");
        }
        Some(gpui::http_client::Host::Ipv6(ip)) => {
            anyhow::ensure!(
                !ip.is_loopback()
                    && !ip.is_unspecified()
                    && !ip.is_unique_local()
                    && !ip.is_unicast_link_local()
                    && ip.to_ipv4_mapped().is_none_or(is_public_ipv4),
                "refusing non-public IPv6 image host"
            );
        }
        None => anyhow::bail!("image url missing host"),
    }
    Ok(())
}

/// Defense-in-depth URL validation for remote image fetches: allows only
/// HTTP(S) without embedded credentials and blocks loopback / private /
/// link-local targets in production.
fn validate_remote_image_url(url: &str) -> anyhow::Result<()> {
    let parsed = reqwest::Url::parse(url).context("invalid image url")?;
    anyhow::ensure!(
        matches!(parsed.scheme(), "http" | "https"),
        "unsupported image scheme: {}",
        parsed.scheme()
    );
    anyhow::ensure!(
        parsed.username().is_empty() && parsed.password().is_none(),
        "image url must not contain credentials"
    );
    #[cfg(not(test))]
    validate_image_host(&parsed)?;
    Ok(())
}

/// Fetches the raw bytes of `url` on our own multi-threaded runtime + pooled
/// client, holding a concurrency permit (see [`MAX_CONCURRENT_FETCHES`]). The work
/// runs on `bridge::runtime()`; the result is handed back to the gpui-executor
/// caller over a oneshot channel.
async fn fetch_bytes(url: &str) -> anyhow::Result<Vec<u8>> {
    validate_remote_image_url(url)?;
    let url = url.to_string();
    let (mut tx, rx) = tokio::sync::oneshot::channel();
    crate::bridge::runtime().spawn(async move {
        let download = async {
            let _permit = fetch_semaphore().acquire().await;
            let resp = image_client().get(&url).send().await?;
            read_response_bytes(resp).await
        };
        let result = tokio::select! {
            _ = tx.closed() => return,
            result = download => result,
        };
        let _ = tx.send(result);
    });
    rx.await.context("image download task dropped")?
}

fn check_image_size(size: usize) -> anyhow::Result<()> {
    anyhow::ensure!(
        size <= MAX_IMAGE_BYTES,
        "image file exceeds {MAX_IMAGE_BYTES} bytes"
    );
    Ok(())
}

fn read_cached_bytes(path: &std::path::Path) -> anyhow::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    check_image_size(bytes.len())?;
    Ok(bytes)
}

async fn read_response_bytes(mut response: reqwest::Response) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(response.status().is_success(), "http {}", response.status());
    if let Some(length) = response.content_length() {
        anyhow::ensure!(length <= MAX_IMAGE_BYTES as u64, "image response too large");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        check_image_size(bytes.len().saturating_add(chunk.len()))?;
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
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
            entry.mark_used(hash, now, window, cx);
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
                        let added = entry.account_image(&image);
                        let timeline = entry.timeline.clone();
                        self.decoded_bytes += added;
                        if added > 0 {
                            self.trim_to_budget(Some(window), cx);
                        }
                        return Some(Ok((image, timeline)));
                    }
                    None => {
                        // A second view/window hit an in-flight load: register
                        // its view for notification on completion so cached
                        // views (LogView, EmoteCell, popouts) don't stay blank.
                        if let CachedImage::Loading(task) = item {
                            let entity = window.current_view();
                            let waiter = (window.window_handle().window_id(), entity);
                            if !entry.waiters.contains(&waiter) {
                                entry.waiters.push(waiter);
                                let task = task.clone();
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
                let file = cache_file(&url);
                let fut = load_poster(url, file);
                cx.background_executor().spawn(fut).shared()
            }
            Resource::Uri(uri) => {
                let url = uri.to_string();
                let file = cache_file(&url);
                let fut = load_cached(url, file);
                cx.background_executor().spawn(fut).shared()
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
}
