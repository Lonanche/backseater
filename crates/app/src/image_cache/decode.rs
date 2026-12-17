//! Bounded image decoding (static, animated GIF/WebP, and first-frame posters),
//! downscaling to our largest display height, RGBA→BGRA swizzling, and global
//! decode concurrency limits.

use std::sync::Arc;

use gpui::{ImageCacheError, RenderImage};

pub(super) const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
pub(super) const MAX_IMAGE_DIMENSION: u32 = 4096;
const MAX_FRAME_PIXELS: u64 = 4 * 1024 * 1024;
const MAX_ANIMATION_PIXELS: u64 = 64 * 1024 * 1024;
const MAX_DECODED_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_ANIMATION_FRAMES: usize = 512;

/// Max concurrent image *decodes*. Decoding an animated emote unpacks every frame
/// to BGRA (sync work on a blocking-pool thread); opening the picker makes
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
pub(super) fn decode_semaphore() -> &'static async_lock::Semaphore {
    static SEM: std::sync::OnceLock<async_lock::Semaphore> = std::sync::OnceLock::new();
    SEM.get_or_init(|| async_lock::Semaphore::new(MAX_CONCURRENT_DECODES))
}

pub(super) fn poster_decode_semaphore() -> &'static async_lock::Semaphore {
    static SEM: std::sync::OnceLock<async_lock::Semaphore> = std::sync::OnceLock::new();
    SEM.get_or_init(|| async_lock::Semaphore::new(1))
}

pub(super) fn check_image_size(size: usize) -> anyhow::Result<()> {
    anyhow::ensure!(
        size <= MAX_IMAGE_BYTES,
        "image file exceeds {MAX_IMAGE_BYTES} bytes"
    );
    Ok(())
}

/// Frames taller than this (device px) are downscaled at decode time, preserving
/// aspect ratio. The cap is the largest size we ever render an image from this
/// cache — the emote popup / tooltip preview (≤72 logical px) — times the display
/// scale. 7TV/BTTV/FFZ emotes are already fetched at 1x/2x (≤64px tall) and pass
/// through untouched; this exists for sources with no small variant (Kick's
/// `fullsize`-only emote CDN, legacy 4x files in the disk cache), whose decoded
/// BGRA frames (`w×h×4×frames`, held in heap + GPU atlas while resident) would
/// otherwise be tens of MB *each*.
pub(super) fn max_decode_height() -> u32 {
    80 * bks_core::preferred_scale() as u32
}

/// Caps height at [`max_decode_height`] and width at eight times that, preserving
/// ordinary wide emotes while bounding extreme aspect ratios. Keeps aspect, then
/// swizzles RGBA→BGRA like gpui's own loader. Every decoded frame passes through
/// here exactly once.
pub(super) fn finish_frame(frame: image::Frame) -> image::Frame {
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
pub(super) fn decode_frames(
    bytes: &[u8],
    label: &str,
) -> Result<Arc<RenderImage>, ImageCacheError> {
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
pub(super) fn decode_poster(bytes: &[u8]) -> Result<Arc<RenderImage>, ImageCacheError> {
    let rgba = decode_static(bytes)?;
    let frame = finish_frame(image::Frame::new(rgba));
    Ok(Arc::new(RenderImage::new(vec![frame])))
}
