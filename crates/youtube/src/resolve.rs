//! Resolving a tab's YouTube source string into a currently-live video id.
//!
//! The source can be many things a user might paste: an `@handle` (with or
//! without the `@`), a channel URL
//! (`/channel/UC…`, `/c/name`, `/user/name`, `/@handle`), or a direct video
//! reference (`watch?v=…`, `youtu.be/…`, `/live/…`, `/shorts/…`, `/embed/…`, or a
//! bare 11-char id). Direct video refs resolve instantly ([`extract_video_id`]).
//! For a channel we resolve its `UC…` id (from the channel page HTML) and then
//! probe the *current* live video via the embed live-stream endpoint
//! ([`probe_live_video_id`]) — so a tab set to a channel auto-follows whatever
//! it's streaming right now, and yields `None` when the channel is offline.

use std::sync::LazyLock;

use regex::Regex;

use crate::api::client;

/// An 11-char YouTube video id (`[A-Za-z0-9_-]{11}`).
static VIDEO_ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{11}$").unwrap());
/// A `UC…` channel id (24 chars).
static CHANNEL_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^UC[A-Za-z0-9_-]{22}$").unwrap());

/// Patterns that pull a canonical watch video id out of channel/embed page HTML,
/// tried in order (first match wins).
static EMBED_LIVE_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r#"<link rel="canonical" href="https://www\.youtube\.com/watch\?v=([A-Za-z0-9_-]{11})""#,
        r#"<meta property="og:url" content="https://www\.youtube\.com/watch\?v=([A-Za-z0-9_-]{11})""#,
        r#""canonicalBaseUrl":"\\?/watch\\?\?v=([A-Za-z0-9_-]{11})""#,
        r#"https://www\.youtube\.com/embed/([A-Za-z0-9_-]{11})"#,
        r#"\\?/embed\\?/([A-Za-z0-9_-]{11})"#,
    ]
    .iter()
    .map(|p| Regex::new(p).unwrap())
    .collect()
});

/// Patterns that pull the owner channel id (`UC…`) out of a channel page's HTML.
static CHANNEL_ID_HTML_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r#""channelId":"(UC[A-Za-z0-9_-]{22})""#,
        r#""externalId":"(UC[A-Za-z0-9_-]{22})""#,
        r#"<meta itemprop="identifier" content="(UC[A-Za-z0-9_-]{22})""#,
    ]
    .iter()
    .map(|p| Regex::new(p).unwrap())
    .collect()
});

/// Whether `s` looks like a bare video id.
pub fn is_video_id(s: &str) -> bool {
    VIDEO_ID_RE.is_match(s)
}

/// Whether `s` looks like a `UC…` channel id.
pub fn is_channel_id(s: &str) -> bool {
    CHANNEL_ID_RE.is_match(s)
}

/// Pulls a video id out of a direct reference (bare id or one of the URL forms).
/// Returns `None` for a channel/handle source (which needs a live probe instead).
pub fn extract_video_id(source: &str) -> Option<String> {
    let s = source.trim();
    if is_video_id(s) {
        return Some(s.to_string());
    }

    // Normalize to something url::Url-free parsing can slice. We avoid a URL crate
    // dep and just look for the well-known markers.
    let lower = s.to_ascii_lowercase();

    // watch?v=<id> (query parameter boundary: `?v=` or `&v=`, not `*v=` like `rev=`).
    if let Some(id) = capture_query_param(s, "v") {
        return Some(id);
    }
    // youtu.be/<id>
    if let Some(rest) = split_after(&lower, s, "youtu.be/") {
        return first_id_segment(rest);
    }
    // /live/<id>, /shorts/<id>, /embed/<id>
    for marker in ["/live/", "/shorts/", "/embed/"] {
        if let Some(rest) = split_after(&lower, s, marker) {
            if let Some(id) = first_id_segment(rest) {
                return Some(id);
            }
        }
    }
    None
}

/// The base channel-page URL a non-video source denotes (e.g.
/// `https://www.youtube.com/@handle` or `…/channel/UC…`). Resolution appends
/// `/live` to it to find the current live video, and scrapes it for the `UC…` id
/// as an embed-probe fallback; [`crate::streams`] resolves it to a channel id
/// for the last-stream browse.
pub(crate) fn channel_page_url(source: &str) -> Option<String> {
    let s = source.trim();
    if s.is_empty() {
        return None;
    }
    // A bare @handle → the canonical handle page (reject path/query/fragment
    // chars so untrusted text cannot alter the URL path).
    if let Some(handle) = s.strip_prefix('@') {
        if handle.is_empty()
            || handle.contains(['/', '?', '#', '\\'])
            || handle.contains(char::is_whitespace)
        {
            return None;
        }
        return Some(format!("https://www.youtube.com/@{handle}"));
    }
    // A bare `UC…` channel id → the channel page.
    if is_channel_id(s) {
        return Some(format!("https://www.youtube.com/channel/{s}"));
    }
    // Any youtube.com URL (/@handle, /channel/UC…, /c/name, /user/name) →
    // parse properly and verify the actual host (preventing SSRF like
    // `http://127.0.0.1/youtube.com/@x`), then strip query/fragment and
    // trailing /live|/streams|/featured|/videos so we can append `/live`.
    let candidate = if s.to_ascii_lowercase().starts_with("http://")
        || s.to_ascii_lowercase().starts_with("https://")
    {
        s.to_string()
    } else if s.to_ascii_lowercase().contains("youtube.com/") {
        format!("https://{s}")
    } else {
        String::new()
    };
    if !candidate.is_empty() {
        let mut parsed = reqwest::Url::parse(&candidate).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        let is_youtube_host = host == "youtube.com" || host.ends_with(".youtube.com");
        if !is_youtube_host || !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
        parsed.set_query(None);
        parsed.set_fragment(None);
        let url = parsed.as_str().trim_end_matches('/');
        for suffix in ["/live", "/streams", "/featured", "/videos"] {
            if let Some(base) = url.strip_suffix(suffix) {
                return Some(base.to_string());
            }
        }
        return Some(url.to_string());
    }
    // A bare channel name without the `@` (e.g. `TheBurntPeanut`) — treat it as
    // a handle. Reject anything URL-shaped or carrying path/query chars.
    if !s.contains(['/', '?', '#', '\\']) && !s.contains(char::is_whitespace) {
        return Some(format!("https://www.youtube.com/@{s}"));
    }
    None
}

/// Resolves `source` to a currently-live video id, or `None` when it's not a
/// live stream (channel offline, or a fixed video that isn't live). Network
/// errors also surface as `None` (the caller retries).
pub async fn resolve_live_video_id(source: &str) -> Option<String> {
    if let Some(id) = extract_video_id(source) {
        return Some(id);
    }
    let base = channel_page_url(source)?;

    // Primary path: the channel's `/live` page redirects to (and carries a
    // canonical link for) the current live broadcast when one is running. This is
    // far more reliable than the embed endpoint (which often omits the id).
    let live_url = format!("{base}/live");
    if let Some(html) = get_text(&live_url).await {
        // The `/live` page redirects to the channel's most recent live-type video
        // even when nothing is live *now* — an ended broadcast or a scheduled
        // upcoming one. Its `liveBroadcastDetails.isLiveNow`/`isLiveNow` flag is
        // `false` in those cases (and the page carries `LIVE_STREAM_OFFLINE`), so
        // only accept the scraped id when the page says it's live right now.
        // Otherwise the tab would report a channel online off its last VOD.
        if is_live_now(&html) {
            if let Some(id) = first_match(&html, &EMBED_LIVE_RES).filter(|id| is_video_id(id)) {
                return Some(id);
            }
        } else if is_explicitly_offline(&html) {
            return None;
        }
        // Fallback within the same fetch: scrape the `UC…` id and probe the embed
        // endpoint (covers channels whose /live page didn't carry the canonical).
        if let Some(channel_id) =
            first_match(&html, &CHANNEL_ID_HTML_RES).filter(|id| is_channel_id(id))
        {
            if let Some(id) = probe_live_video_id(&channel_id).await {
                return Some(id);
            }
        }
    }
    None
}

/// Whether a `/live` (or embed) page explicitly marks the broadcast as offline
/// or not currently live (ended VOD or upcoming/scheduled stream).
fn is_explicitly_offline(html: &str) -> bool {
    html.contains("LIVE_STREAM_OFFLINE") || html.contains(r#""isLiveNow":false"#)
}

/// Whether a `/live` (or embed) page describes a broadcast that is live *right
/// now*. YouTube serves the same page for a live, ended, or upcoming broadcast,
/// distinguished by `isLiveNow` (the `isLive`/`isLiveContent` flags are `true`
/// for *any* live-type video, so they can't be used). We require an affirmative
/// `isLiveNow`; its absence or a `LIVE_STREAM_OFFLINE` status means not live.
fn is_live_now(html: &str) -> bool {
    if html.contains(r#""isLiveNow":true"#) {
        return true;
    }
    // No affirmative live-now flag → treat an explicit offline/false as not live.
    // (An embed-probe page may omit the flag entirely; `probe_live_video_id`'s
    // canonical scrape covers that, but the primary `/live` page always carries it.)
    false
}

/// Probes the channel's current live video via the embed live-stream endpoint.
/// A secondary path — the `/live` canonical is preferred. `None` if not live.
async fn probe_live_video_id(channel_id: &str) -> Option<String> {
    let url = format!("https://www.youtube.com/embed/live_stream?channel={channel_id}");
    let html = get_text(&url).await?;
    if is_explicitly_offline(&html) {
        return None;
    }
    first_match(&html, &EMBED_LIVE_RES).filter(|id| is_video_id(id))
}

/// GETs a URL as text with a channel referer, following redirects. `None` on error.
async fn get_text(url: &str) -> Option<String> {
    match client()
        .get(url)
        .header(reqwest::header::REFERER, "https://www.youtube.com/")
        .send()
        .await
    {
        Ok(resp) => match resp.error_for_status() {
            Ok(ok) => ok.text().await.ok(),
            Err(err) => {
                tracing::debug!("youtube GET {url} status error: {err:#}");
                None
            }
        },
        Err(err) => {
            tracing::debug!("youtube GET {url} failed: {err:#}");
            None
        }
    }
}

/// The first capture group of the first matching regex in `res`.
fn first_match(text: &str, res: &[Regex]) -> Option<String> {
    res.iter().find_map(|re| {
        re.captures(text)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
    })
}

/// The value of query parameter `key` (`?key=` or `&key=`) up to `&`/`#`/`/`, if
/// it is a valid video id. Requires a real query delimiter so `rev=` doesn't match `v=`.
fn capture_query_param(s: &str, key: &str) -> Option<String> {
    let (_, query) = s.split_once('?')?;
    let query = query.split('#').next().unwrap_or(query);
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                let seg = v.split('/').next().unwrap_or("");
                if is_video_id(seg) {
                    return Some(seg.to_string());
                }
            }
        }
    }
    None
}

/// Locates `marker` (matched case-insensitively via `lower`) in the original `s`
/// and returns the original-cased remainder after it.
fn split_after<'a>(lower: &str, s: &'a str, marker: &str) -> Option<&'a str> {
    lower.find(marker).map(|i| &s[i + marker.len()..])
}

/// The first path segment of `rest` (up to `/` or `?`), if it's a valid video id.
fn first_id_segment(rest: &str) -> Option<String> {
    let seg = rest.split(['/', '?', '&']).next()?;
    is_video_id(seg).then(|| seg.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_video_id() {
        assert_eq!(
            extract_video_id("dQw4w9WgXcQ").as_deref(),
            Some("dQw4w9WgXcQ")
        );
    }

    #[test]
    fn watch_url() {
        assert_eq!(
            extract_video_id("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=5").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            extract_video_id("https://www.youtube.com/watch?feature=share&v=dQw4w9WgXcQ")
                .as_deref(),
            Some("dQw4w9WgXcQ")
        );
        // Query params merely ending in `v=` must not match `v=`.
        assert_eq!(
            extract_video_id("https://www.youtube.com/@chan?rev=dQw4w9WgXcQ"),
            None
        );
    }

    #[test]
    fn youtu_be_short_url() {
        assert_eq!(
            extract_video_id("https://youtu.be/dQw4w9WgXcQ?si=abc").as_deref(),
            Some("dQw4w9WgXcQ")
        );
    }

    #[test]
    fn live_and_embed_paths() {
        assert_eq!(
            extract_video_id("youtube.com/live/dQw4w9WgXcQ").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            extract_video_id("https://www.youtube.com/embed/dQw4w9WgXcQ").as_deref(),
            Some("dQw4w9WgXcQ")
        );
    }

    #[test]
    fn handle_is_not_a_video_id() {
        assert_eq!(extract_video_id("@somechannel"), None);
        assert_eq!(
            extract_video_id("https://www.youtube.com/@somechannel"),
            None
        );
    }

    #[test]
    fn channel_page_url_normalizes() {
        // Bare handle and channel id → canonical channel pages.
        assert_eq!(
            channel_page_url("@handle").as_deref(),
            Some("https://www.youtube.com/@handle")
        );
        assert_eq!(
            channel_page_url("UCuAXFkgsw1L7xaCfnd5JJOw").as_deref(),
            Some("https://www.youtube.com/channel/UCuAXFkgsw1L7xaCfnd5JJOw")
        );
        // A URL already pointing at /live is stripped back to the base (so we can
        // re-append /live cleanly) — not doubled.
        assert_eq!(
            channel_page_url("https://www.youtube.com/@TheBurntPeanut/live").as_deref(),
            Some("https://www.youtube.com/@TheBurntPeanut")
        );
        assert_eq!(
            channel_page_url("https://www.youtube.com/channel/UCuAXFkgsw1L7xaCfnd5JJOw/streams")
                .as_deref(),
            Some("https://www.youtube.com/channel/UCuAXFkgsw1L7xaCfnd5JJOw")
        );
        // A query string is dropped.
        assert_eq!(
            channel_page_url("https://www.youtube.com/c/SomeName?foo=bar").as_deref(),
            Some("https://www.youtube.com/c/SomeName")
        );
        // A scheme-less youtube.com URL gets https:// (kept as typed, no www added).
        assert_eq!(
            channel_page_url("youtube.com/@handle").as_deref(),
            Some("https://youtube.com/@handle")
        );
        // A bare channel name without the `@` is treated as a handle.
        assert_eq!(
            channel_page_url("TheBurntPeanut").as_deref(),
            Some("https://www.youtube.com/@TheBurntPeanut")
        );
        // But path-ish strings that aren't YouTube URLs are rejected, not mangled.
        assert_eq!(channel_page_url("example.com/foo"), None);
        // Non-YouTube hosts carrying `youtube.com/` in path/query/userinfo must
        // be rejected to prevent SSRF with Google cookies.
        assert_eq!(
            channel_page_url("http://127.0.0.1:8080/youtube.com/@x"),
            None
        );
        assert_eq!(
            channel_page_url("https://evil.example/youtube.com/@x"),
            None
        );
        assert_eq!(channel_page_url("https://notyoutube.com/@x"), None);
        assert_eq!(channel_page_url("@handle/../../admin"), None);
        assert_eq!(channel_page_url("@handle?foo=1"), None);
    }

    #[test]
    fn is_live_now_gate() {
        // A live page: affirmative isLiveNow.
        assert!(is_live_now(
            r#"…"liveBroadcastDetails":{"isLiveNow":true}…"#
        ));
        // An ended broadcast the /live page redirects to.
        assert!(!is_live_now(
            r#"…"liveBroadcastDetails":{"isLiveNow":false}…"status":"LIVE_STREAM_OFFLINE"…"#
        ));
        // An upcoming/scheduled stream (Posty's actual case) — isLive/isLiveContent
        // are true but isLiveNow is false, so it must not count as live.
        assert!(!is_live_now(
            r#"…"isLive":true…"isLiveNow":false…"isLiveContent":true…"isUpcoming":true…"#
        ));
        // No live-now flag at all → not live.
        assert!(!is_live_now(r#"…some unrelated page…"#));
    }

    #[test]
    fn channel_id_validation() {
        assert!(is_channel_id("UCuAXFkgsw1L7xaCfnd5JJOw"));
        assert!(!is_channel_id("UCtoo_short"));
        assert!(!is_video_id("UCuAXFkgsw1L7xaCfnd5JJOw"));
        assert!(is_video_id("dQw4w9WgXcQ"));
    }
}
