//! InnerTube plumbing for anonymous YouTube live-chat reads.
//!
//! YouTube's public web app talks to a private JSON API ("InnerTube") that needs
//! no API key or OAuth and has no quota — the same one the browser uses. Each
//! request carries an `INNERTUBE_API_KEY`, an `INNERTUBE_CLIENT_VERSION` and a
//! `visitorData` blob scraped from a bootstrap page ([`bootstrap`]), plus a
//! `context.client` object ([`client_context`]). We use it for the two calls the
//! live-chat read loop needs: `youtubei/v1/next` (initial continuation + live
//! metadata) and `youtubei/v1/live_chat/get_live_chat` (the polled message feed).
//!
//! Unlike Kick, YouTube's endpoints are not Cloudflare-fingerprint-gated, so a
//! plain rustls `reqwest` client passes — no browser-TLS emulation needed. We
//! still send browser-looking headers (UA, consent cookie) so responses match
//! what the web app gets.

use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Context;
use regex::Regex;
use reqwest::Client;
use serde_json::{Value, json};
use tokio::sync::Mutex;

/// A YouTube video watched by an anonymous browser to seed InnerTube — the
/// "Me at the zoo" embed. Its HTML carries the API key / client version /
/// visitor data we need for every later call.
const BOOTSTRAP_URL: &str = "https://www.youtube.com/embed/jNQXAC9IVRw";

pub const NEXT_URL: &str = "https://www.youtube.com/youtubei/v1/next?prettyPrint=false";
pub const GET_LIVE_CHAT_URL: &str =
    "https://www.youtube.com/youtubei/v1/live_chat/get_live_chat?prettyPrint=false";
/// Channel/tab contents (used for the Streams tab's "last live" info).
pub const BROWSE_URL: &str = "https://www.youtube.com/youtubei/v1/browse?prettyPrint=false";
/// Video metadata — its microformat carries `liveBroadcastDetails` (the live
/// start time for the uptime readout, which the `next` response lacks).
pub const PLAYER_URL: &str = "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";
/// Resolves a vanity URL (an `@handle` page) to its `UC…` browse id.
pub const RESOLVE_URL_URL: &str =
    "https://www.youtube.com/youtubei/v1/navigation/resolve_url?prettyPrint=false";
/// Live video metadata refresh — its `updateViewershipAction` carries the
/// concurrent "N watching now" count the watch page shows.
pub const UPDATED_METADATA_URL: &str =
    "https://www.youtube.com/youtubei/v1/updated_metadata?prettyPrint=false";

/// One process-wide client, shared across every YouTube read (pools connections).
/// Browser-looking default headers are baked in so responses match the web app.
static CLIENT: LazyLock<Client> = LazyLock::new(|| {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::USER_AGENT,
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
         (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36"
            .parse()
            .unwrap(),
    );
    headers.insert(
        reqwest::header::ACCEPT_LANGUAGE,
        "en-US,en;q=0.9".parse().unwrap(),
    );
    // Skip Google's consent interstitial (which otherwise replaces the page HTML).
    headers.insert(
        reqwest::header::COOKIE,
        "CONSENT=YES+cb.20210328-17-p0.en+FX+111; SOCS=CAI"
            .parse()
            .unwrap(),
    );
    bks_core::http::client_builder()
        .default_headers(headers)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                return attempt.error("too many redirects");
            }
            if attempt.previous().iter().any(|u| u.scheme() == "https")
                && attempt.url().scheme() != "https"
            {
                return attempt.error("refusing HTTPS to non-HTTPS redirect");
            }
            attempt.follow()
        }))
        .build()
        .expect("building youtube reqwest client")
});

/// The shared client, for the sibling modules that GET raw HTML (resolution).
pub fn client() -> &'static Client {
    &CLIENT
}

/// Non-2xx HTTP response from an InnerTube endpoint, preserving the status code
/// so callers only invalidate the cached context on auth/context rejections.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InnertubeHttpError {
    pub status: reqwest::StatusCode,
}

impl InnertubeHttpError {
    /// Whether this HTTP status signals a stale/rejected InnerTube context
    /// (`400 Bad Request`, `401 Unauthorized`, `403 Forbidden`).
    pub fn is_context_rejection(&self) -> bool {
        matches!(self.status.as_u16(), 400 | 401 | 403)
    }
}

impl std::fmt::Display for InnertubeHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "InnerTube request returned {}", self.status)
    }
}

impl std::error::Error for InnertubeHttpError {}

/// Returns whether `err` represents an HTTP 400/401/403 InnerTube rejection.
pub fn is_context_rejection(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<InnertubeHttpError>()
            .is_some_and(InnertubeHttpError::is_context_rejection)
    })
}

/// The InnerTube session parameters scraped from the bootstrap page. Every API
/// call needs the key (URL param) + client version (context) and sends the
/// visitor id as a header.
#[derive(Clone, Debug)]
pub struct InnertubeContext {
    pub api_key: String,
    pub client_version: String,
    pub visitor_data: String,
}

const CONTEXT_TTL: Duration = Duration::from_secs(1800);
/// Minimum interval between cache invalidations so concurrent or repeated
/// failures cannot trigger an HTML-scrape bootstrap storm.
const INVALIDATE_COOLDOWN: Duration = Duration::from_secs(30);

struct CachedContext {
    ctx: Arc<InnertubeContext>,
    fetched_at: Instant,
}

struct ContextCache {
    cached: Option<CachedContext>,
    last_invalidated: Option<Instant>,
}

impl ContextCache {
    const fn new() -> Self {
        Self {
            cached: None,
            last_invalidated: None,
        }
    }

    fn get_valid(&self, now: Instant) -> Option<Arc<InnertubeContext>> {
        let cached = self.cached.as_ref()?;
        (now.saturating_duration_since(cached.fetched_at) < CONTEXT_TTL).then(|| cached.ctx.clone())
    }

    fn store(&mut self, ctx: Arc<InnertubeContext>, now: Instant) {
        self.cached = Some(CachedContext {
            ctx,
            fetched_at: now,
        });
    }

    /// Invalidates the cached context only when:
    /// 1. `err` is an HTTP 400/401/403 auth/context rejection,
    /// 2. the cached entry is still the exact `failed_ctx` instance (stamp match
    ///    so concurrent failures from an old context never wipe a refreshed one),
    /// 3. [`INVALIDATE_COOLDOWN`] has elapsed since the previous invalidation.
    fn invalidate_if_rejected(
        &mut self,
        failed_ctx: &Arc<InnertubeContext>,
        err: &anyhow::Error,
        now: Instant,
    ) -> bool {
        if !is_context_rejection(err) {
            return false;
        }
        let Some(cached) = self.cached.as_ref() else {
            return false;
        };
        if !Arc::ptr_eq(&cached.ctx, failed_ctx) {
            return false;
        }
        if let Some(prev) = self.last_invalidated
            && now.saturating_duration_since(prev) < INVALIDATE_COOLDOWN
        {
            return false;
        }
        self.cached = None;
        self.last_invalidated = Some(now);
        true
    }
}

fn shared_context_slot() -> &'static Mutex<ContextCache> {
    static SLOT: OnceLock<Mutex<ContextCache>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(ContextCache::new()))
}

impl InnertubeContext {
    /// Returns a process-wide cached [`InnertubeContext`], refreshing after
    /// [`CONTEXT_TTL`] or when invalidated via [`Self::invalidate_if_rejected`].
    pub async fn shared() -> anyhow::Result<Arc<Self>> {
        let mut guard = shared_context_slot().lock().await;
        let now = Instant::now();
        if let Some(ctx) = guard.get_valid(now) {
            return Ok(ctx);
        }
        let ctx = Arc::new(Self::bootstrap().await?);
        guard.store(ctx.clone(), Instant::now());
        Ok(ctx)
    }

    /// Invalidates the shared [`InnertubeContext`] cache only if `err` is an
    /// HTTP 400/401/403 auth/context rejection for the currently cached `ctx`
    /// and outside the invalidation cooldown window.
    pub async fn invalidate_if_rejected(ctx: &Arc<Self>, err: &anyhow::Error) -> bool {
        if !is_context_rejection(err) {
            return false;
        }
        let mut guard = shared_context_slot().lock().await;
        guard.invalidate_if_rejected(ctx, err, Instant::now())
    }

    /// Scrapes a fresh context from the bootstrap embed page. Errors if any of the
    /// three fields is missing (YouTube changed the page or served a consent wall).
    pub async fn bootstrap() -> anyhow::Result<Self> {
        let resp = CLIENT
            .get(BOOTSTRAP_URL)
            .header(reqwest::header::REFERER, "https://www.youtube.com/")
            .send()
            .await
            .context("fetching YouTube bootstrap page")?
            .error_for_status()
            .context("YouTube bootstrap page returned HTTP error")?;
        let html = resp
            .text()
            .await
            .context("reading YouTube bootstrap page")?;

        let api_key = extract(&html, &API_KEY_RE);
        let client_version = extract(&html, &CLIENT_VERSION_RE);
        let visitor_data = extract(&html, &VISITOR_DATA_RE);

        match (api_key, client_version, visitor_data) {
            (Some(api_key), Some(client_version), Some(visitor_data)) => Ok(Self {
                api_key,
                client_version,
                visitor_data,
            }),
            _ => anyhow::bail!("could not extract InnerTube context from YouTube bootstrap page"),
        }
    }

    /// The `context.client` object every InnerTube request wraps its payload in.
    fn client_context(&self) -> Value {
        json!({
            "clientName": "WEB",
            "clientVersion": self.client_version,
            "hl": "en",
            "gl": "US",
        })
    }

    /// POSTs an InnerTube request: merges `body` with the client context, attaches
    /// the API key, visitor id, and a watch-page referer, and returns the parsed
    /// JSON. `url` is one of [`NEXT_URL`] / [`GET_LIVE_CHAT_URL`].
    pub async fn post(
        &self,
        url: &str,
        referer_video_id: &str,
        body: Value,
    ) -> anyhow::Result<Value> {
        let mut root = json!({
            "context": { "client": self.client_context() },
        });
        // Merge caller fields (videoId / continuation) into the root object.
        if let (Some(root_obj), Some(body_obj)) = (root.as_object_mut(), body.as_object()) {
            for (k, v) in body_obj {
                root_obj.insert(k.clone(), v.clone());
            }
        }

        let url = format!("{url}&key={}", self.api_key);
        let resp = CLIENT
            .post(url)
            .header("X-Goog-Visitor-Id", &self.visitor_data)
            .header(
                reqwest::header::REFERER,
                format!("https://www.youtube.com/watch?v={referer_video_id}"),
            )
            .json(&root)
            .send()
            .await
            .context("posting InnerTube request")?;
        if !resp.status().is_success() {
            return Err(InnertubeHttpError {
                status: resp.status(),
            }
            .into());
        }
        resp.json().await.context("parsing InnerTube response")
    }
}

/// Returns the first capture group of `re` in `text`, if any.
fn extract(text: &str, re: &Regex) -> Option<String> {
    re.captures(text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .filter(|s| !s.is_empty())
}

static API_KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""INNERTUBE_API_KEY":"([^"]+)""#).unwrap());
static CLIENT_VERSION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""INNERTUBE_CLIENT_VERSION":"([^"]+)""#).unwrap());
static VISITOR_DATA_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""visitorData":"([^"]+)""#).unwrap());

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::StatusCode;

    fn sample_ctx(key: &str) -> Arc<InnertubeContext> {
        Arc::new(InnertubeContext {
            api_key: key.to_string(),
            client_version: "2.20260101.00.00".to_string(),
            visitor_data: "visitor".to_string(),
        })
    }

    fn http_err(status: StatusCode) -> anyhow::Error {
        InnertubeHttpError { status }.into()
    }

    #[test]
    fn only_invalidates_on_400_401_403_not_transient_errors() {
        let now = Instant::now();
        let mut cache = ContextCache::new();
        let ctx = sample_ctx("k1");
        cache.store(ctx.clone(), now);

        // Generic network/parse errors and non-auth HTTP errors must not invalidate.
        assert!(!cache.invalidate_if_rejected(&ctx, &anyhow::anyhow!("connection reset"), now));
        assert!(!cache.invalidate_if_rejected(&ctx, &http_err(StatusCode::TOO_MANY_REQUESTS), now));
        assert!(!cache.invalidate_if_rejected(
            &ctx,
            &http_err(StatusCode::INTERNAL_SERVER_ERROR),
            now
        ));
        assert!(!cache.invalidate_if_rejected(
            &ctx,
            &http_err(StatusCode::SERVICE_UNAVAILABLE),
            now
        ));
        assert!(!cache.invalidate_if_rejected(&ctx, &http_err(StatusCode::NOT_FOUND), now));
        assert!(cache.get_valid(now).is_some());

        // Wrapped 401/403/400 errors trigger invalidation.
        let wrapped_403 = http_err(StatusCode::FORBIDDEN).context("calling next");
        assert!(cache.invalidate_if_rejected(&ctx, &wrapped_403, now));
        assert!(cache.get_valid(now).is_none());

        // 400 and 401 also classify as context rejections.
        assert!(is_context_rejection(&http_err(StatusCode::BAD_REQUEST)));
        assert!(is_context_rejection(&http_err(StatusCode::UNAUTHORIZED)));
        assert!(is_context_rejection(&http_err(StatusCode::FORBIDDEN)));
    }

    #[test]
    fn stamp_and_cooldown_prevent_concurrent_thrashing() {
        let t0 = Instant::now();
        let mut cache = ContextCache::new();
        let ctx1 = sample_ctx("k1");
        cache.store(ctx1.clone(), t0);

        // First 403 invalidates ctx1.
        assert!(cache.invalidate_if_rejected(&ctx1, &http_err(StatusCode::FORBIDDEN), t0));
        assert!(cache.get_valid(t0).is_none());

        // A concurrent caller refreshes ctx2 immediately after.
        let t1 = t0 + Duration::from_secs(1);
        let ctx2 = sample_ctx("k2");
        cache.store(ctx2.clone(), t1);

        // A late concurrent failure from old ctx1 must NOT invalidate ctx2 (even past cooldown).
        let t_late = t0 + INVALIDATE_COOLDOWN + Duration::from_secs(5);
        assert!(!cache.invalidate_if_rejected(&ctx1, &http_err(StatusCode::FORBIDDEN), t_late));
        assert!(cache.get_valid(t_late).is_some());

        // A failure on ctx2 within cooldown is suppressed so HTML scrapes can't thrash.
        let t_soon = t0 + Duration::from_secs(5);
        assert!(!cache.invalidate_if_rejected(&ctx2, &http_err(StatusCode::BAD_REQUEST), t_soon));
        assert!(cache.get_valid(t_soon).is_some());

        // Once cooldown elapses, a rejection on ctx2 invalidates cleanly.
        assert!(cache.invalidate_if_rejected(&ctx2, &http_err(StatusCode::UNAUTHORIZED), t_late));
        assert!(cache.get_valid(t_late).is_none());
    }

    #[test]
    fn cached_context_expires_after_ttl() {
        let t0 = Instant::now();
        let mut cache = ContextCache::new();
        cache.store(sample_ctx("k1"), t0);
        assert!(
            cache
                .get_valid(t0 + CONTEXT_TTL - Duration::from_secs(1))
                .is_some()
        );
        assert!(cache.get_valid(t0 + CONTEXT_TTL).is_none());
    }
}
