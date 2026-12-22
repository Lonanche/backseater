//! Remote image fetching, SSRF URL validation, in-flight download deduplication,
//! and the decoupled Tokio fetch→disk→decode pipeline.
//!
//! Network concurrency ([`MAX_CONCURRENT_FETCHES`]) is acquired only during the
//! HTTP download and released immediately when bytes finish arriving, so
//! downloads 33..N pipeline smoothly while earlier images queue behind the
//! single-permit decode semaphores in [`super::decode`]. All disk I/O, HTTP
//! I/O, and blocking frame decodes stay on the Tokio runtime and hand the
//! finished [`RenderImage`] back to GPUI once.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context as _;
use futures::FutureExt;
use gpui::{ImageCacheError, RenderImage};

use super::decode::{
    MAX_IMAGE_BYTES, decode_frames, decode_poster, decode_semaphore, poster_decode_semaphore,
};
use super::disk::{maybe_prune_after_write, read_cached_bytes, touch, write_cache_file_atomic};

/// Max concurrent image downloads. Opening the picker renders hundreds of emotes
/// at once; without a cap every uncached one fires an HTTP GET simultaneously and
/// the CDN throttles them to a crawl (observed: a 44 KB emote taking 10 s because
/// it was queued behind a flood). Browsers cap ~6 connections per host; we cap
/// total in-flight downloads so a burst drains a few-at-a-time at full speed
/// instead of all-at-once at a trickle. Acquired in [`fetch_bytes`] and released
/// immediately once the download finishes.
const MAX_CONCURRENT_FETCHES: usize = 32;

/// The global download-concurrency limiter (see [`MAX_CONCURRENT_FETCHES`]).
fn fetch_semaphore() -> &'static async_lock::Semaphore {
    static SEM: std::sync::OnceLock<async_lock::Semaphore> = std::sync::OnceLock::new();
    SEM.get_or_init(|| async_lock::Semaphore::new(MAX_CONCURRENT_FETCHES))
}

/// One shared `reqwest::Client` for image downloads, with connection pooling +
/// HTTP/2. Driven on [`crate::bridge::runtime`] (multi-threaded), NOT gpui's
/// `reqwest_client` — that one pins all requests to a single tokio worker thread,
/// which throttled emote downloads to ~10–50 KB/s under a picker burst.
fn image_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        crate::http_client::base_client_builder("backseater/0.1")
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

pub(super) fn validate_image_host(parsed: &reqwest::Url) -> anyhow::Result<()> {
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

pub(super) async fn read_response_bytes(response: reqwest::Response) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(response.status().is_success(), "http {}", response.status());
    crate::http_client::read_response_bytes_capped(response, MAX_IMAGE_BYTES).await
}

/// Fetches the raw bytes of `url` on Tokio, holding one of
/// [`MAX_CONCURRENT_FETCHES`] permits only for the duration of the HTTP download.
async fn fetch_bytes(url: &str) -> anyhow::Result<Vec<u8>> {
    validate_remote_image_url(url)?;
    let _permit = fetch_semaphore().acquire().await;
    let resp = image_client().get(url).send().await?;
    read_response_bytes(resp).await
}

async fn read_image_bytes(url: &str, cache: Option<PathBuf>) -> anyhow::Result<Arc<Vec<u8>>> {
    if let Some(path) = cache.clone() {
        let url_owned = url.to_string();
        let disk_hit = tokio::task::spawn_blocking(move || -> Option<Vec<u8>> {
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
            return Ok(Arc::new(bytes));
        }
    }
    let bytes = Arc::new(fetch_bytes(url).await?);
    if let Some(path) = cache {
        let bytes_for_disk = Arc::clone(&bytes);
        let url_owned = url.to_string();
        // Write to disk detached in parallel with decode (sharing the Arc buffer
        // without cloning up to 8 MiB of compressed bytes).
        tokio::task::spawn_blocking(move || {
            match write_cache_file_atomic(&path, &bytes_for_disk) {
                Ok(()) => maybe_prune_after_write(bytes_for_disk.len() as u64),
                Err(err) => {
                    tracing::warn!("image: disk write failed for {url_owned}: {err:#}");
                }
            }
        });
    }
    Ok(bytes)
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
        let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.retain(|_, task| task.upgrade().is_some());
        if let Some(task) = pending.get(url).and_then(|task| task.upgrade()) {
            task
        } else {
            let key = url.to_string();
            let url = key.clone();
            let task: ByteFuture = async move {
                read_image_bytes(&url, cache)
                    .await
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

/// Resolves a `poster://` load on Tokio: bytes from the shared disk cache (or
/// the network, written through for the full-decode path to reuse), then a
/// first-frame-only decode on Tokio's blocking pool under `poster_decode_semaphore`.
pub(super) async fn load_poster(
    url: String,
    cache: Option<PathBuf>,
) -> Result<Arc<RenderImage>, ImageCacheError> {
    let bytes = image_bytes(&url, cache.clone()).await?;
    let _permit = poster_decode_semaphore().acquire().await;
    let result = tokio::task::spawn_blocking(move || decode_poster(&bytes))
        .await
        .unwrap_or_else(|err| Err(anyhow::anyhow!("poster decode task failed: {err}").into()));
    if result.is_err()
        && let Some(path) = cache
    {
        tokio::task::spawn_blocking(move || {
            let _ = std::fs::remove_file(path);
        });
    }
    result
}

/// Resolves a URL into a [`RenderImage`] on Tokio, reading from the on-disk byte
/// cache when present and only hitting the network on a disk miss (writing the
/// bytes through for next time). Decoding runs on Tokio's blocking pool under
/// `decode_semaphore`, decoupled from `fetch_semaphore`.
pub(super) async fn load_cached(
    url: String,
    cache: Option<PathBuf>,
) -> Result<Arc<RenderImage>, ImageCacheError> {
    let bytes = image_bytes(&url, cache.clone()).await?;
    let _permit = decode_semaphore().acquire().await;
    let url_for_decode = url.clone();
    let result = tokio::task::spawn_blocking(move || decode_frames(&bytes, &url_for_decode))
        .await
        .unwrap_or_else(|err| Err(anyhow::anyhow!("image decode task failed: {err}").into()));
    if result.is_err()
        && let Some(path) = cache
    {
        tokio::task::spawn_blocking(move || {
            let _ = std::fs::remove_file(path);
        });
    }
    result.inspect_err(|err| tracing::warn!("image: decode failed for {url} ({err:#})"))
}

#[cfg(test)]
pub(super) use super::decode::decode_semaphore as test_decode_semaphore;
