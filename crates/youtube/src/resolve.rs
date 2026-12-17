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

/// Matches the start of an embedded `ytInitialPlayerResponse` JSON object
/// assignment in YouTube watch/live HTML.
static INITIAL_PLAYER_RESPONSE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?:\bvar\s+ytInitialPlayerResponse|\bwindow\s*\[\s*["']ytInitialPlayerResponse["']\s*\]|\bytInitialPlayerResponse)\s*=\s*\{"#,
    )
    .unwrap()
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

    let url = parse_url_candidate(s)?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();

    // youtu.be/<id>
    if is_youtu_be_host(&host) {
        let seg = url.path_segments()?.next()?;
        return is_video_id(seg).then(|| seg.to_string());
    }

    if !is_youtube_video_host(&host) {
        return None;
    }

    let mut segments = url.path_segments()?;
    let first = segments.next()?;

    // /watch?v=<id>
    if first.eq_ignore_ascii_case("watch") {
        return url
            .query_pairs()
            .find(|(k, _)| k == "v")
            .map(|(_, v)| v.into_owned())
            .filter(|id| is_video_id(id));
    }

    // /live/<id>, /shorts/<id>, /embed/<id>
    if first.eq_ignore_ascii_case("live")
        || first.eq_ignore_ascii_case("shorts")
        || first.eq_ignore_ascii_case("embed")
    {
        let seg = segments.next()?;
        if first.eq_ignore_ascii_case("embed") && seg == "live_stream" {
            return None;
        }
        return is_video_id(seg).then(|| seg.to_string());
    }

    None
}

fn parse_url_candidate(s: &str) -> Option<reqwest::Url> {
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        reqwest::Url::parse(s).ok()
    } else if s.contains('/') || s.contains('?') {
        reqwest::Url::parse(&format!("https://{s}")).ok()
    } else {
        None
    }
}

fn is_youtube_host(host: &str) -> bool {
    host == "youtube.com" || host.ends_with(".youtube.com")
}

fn is_youtube_video_host(host: &str) -> bool {
    is_youtube_host(host)
        || host == "youtube-nocookie.com"
        || host.ends_with(".youtube-nocookie.com")
}

fn is_youtu_be_host(host: &str) -> bool {
    host == "youtu.be" || host == "www.youtu.be"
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
        if !is_youtube_host(&host) || !matches!(parsed.scheme(), "http" | "https") {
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
        // upcoming one. Its `liveBroadcastDetails.isLiveNow` flag is `false` in
        // those cases (and `playabilityStatus.status` is `LIVE_STREAM_OFFLINE`),
        // so only accept the scraped id when `ytInitialPlayerResponse` says it's
        // live right now. Otherwise the tab would report a channel online off its
        // last VOD.
        let player_response = extract_initial_player_response(&html);
        if player_response.as_ref().is_some_and(is_live_now_response) {
            if let Some(id) = first_match(&html, &EMBED_LIVE_RES).filter(|id| is_video_id(id)) {
                return Some(id);
            }
        } else if player_response
            .as_ref()
            .is_some_and(is_explicitly_offline_response)
        {
            return None;
        }
        // Fallback within the same fetch: scrape the `UC…` id and probe the embed
        // endpoint (covers channels whose /live page didn't carry the canonical).
        if let Some(channel_id) =
            first_match(&html, &CHANNEL_ID_HTML_RES).filter(|id| is_channel_id(id))
            && let Some(id) = probe_live_video_id(&channel_id).await
        {
            return Some(id);
        }
    }
    None
}

/// Extracts the embedded `ytInitialPlayerResponse` JSON object from a YouTube
/// HTML page, ignoring unrelated script blocks.
fn extract_initial_player_response(html: &str) -> Option<serde_json::Value> {
    for m in INITIAL_PLAYER_RESPONSE_RE.find_iter(html) {
        let json_start = m.end() - 1;
        let mut stream = serde_json::Deserializer::from_str(&html[json_start..])
            .into_iter::<serde_json::Value>();
        if let Some(Ok(val)) = stream.next()
            && val.is_object()
        {
            return Some(val);
        }
    }
    None
}

fn is_explicitly_offline_response(player: &serde_json::Value) -> bool {
    player["playabilityStatus"]["status"].as_str() == Some("LIVE_STREAM_OFFLINE")
        || player["microformat"]["playerMicroformatRenderer"]["liveBroadcastDetails"]["isLiveNow"]
            .as_bool()
            == Some(false)
        || player["videoDetails"]["isUpcoming"].as_bool() == Some(true)
}

fn is_live_now_response(player: &serde_json::Value) -> bool {
    if player["playabilityStatus"]["status"].as_str() == Some("LIVE_STREAM_OFFLINE")
        || player["videoDetails"]["isUpcoming"].as_bool() == Some(true)
    {
        return false;
    }
    player["microformat"]["playerMicroformatRenderer"]["liveBroadcastDetails"]["isLiveNow"]
        .as_bool()
        == Some(true)
}

/// Whether a `/live` (or embed) page's `ytInitialPlayerResponse` explicitly
/// marks the broadcast as offline or not currently live (ended VOD or
/// upcoming/scheduled stream).
fn is_explicitly_offline(html: &str) -> bool {
    extract_initial_player_response(html)
        .as_ref()
        .is_some_and(is_explicitly_offline_response)
}

/// Whether a `/live` (or embed) page's `ytInitialPlayerResponse` describes a
/// broadcast that is live *right now*. YouTube serves the same page for a live,
/// ended, or upcoming broadcast, distinguished by `isLiveNow` (the
/// `isLive`/`isLiveContent` flags are `true` for *any* live-type video, so they
/// can't be used). We require an affirmative `isLiveNow` inside
/// `ytInitialPlayerResponse`; its absence or a `LIVE_STREAM_OFFLINE` status
/// means not live.
#[cfg(test)]
fn is_live_now(html: &str) -> bool {
    extract_initial_player_response(html)
        .as_ref()
        .is_some_and(is_live_now_response)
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
    fn extract_video_id_edge_cases() {
        // Shorts, nocookie embeds, fragments, scheme-less watch/youtu.be, uppercase path/host.
        assert_eq!(
            extract_video_id("https://www.youtube.com/shorts/dQw4w9WgXcQ?feature=share").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            extract_video_id("https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            extract_video_id("youtu.be/dQw4w9WgXcQ#t=10").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            extract_video_id("HTTPS://M.YOUTUBE.COM/WATCH?v=dQw4w9WgXcQ#t=5").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            extract_video_id("youtube.com/LIVE/dQw4w9WgXcQ/").as_deref(),
            Some("dQw4w9WgXcQ")
        );

        // Non-YouTube hosts, embed/live_stream endpoint, channel paths, non-http schemes must not match.
        assert_eq!(
            extract_video_id("https://evil.example/watch?v=dQw4w9WgXcQ"),
            None
        );
        assert_eq!(
            extract_video_id("https://evil.example/youtu.be/dQw4w9WgXcQ"),
            None
        );
        assert_eq!(
            extract_video_id("https://notyoutube.com/live/dQw4w9WgXcQ"),
            None
        );
        assert_eq!(
            extract_video_id(
                "https://www.youtube.com/embed/live_stream?channel=UCuAXFkgsw1L7xaCfnd5JJOw"
            ),
            None
        );
        assert_eq!(
            extract_video_id("https://www.youtube.com/@chan?v=dQw4w9WgXcQ"),
            None
        );
        assert_eq!(extract_video_id("https://www.youtube.com/@chan/live"), None);
        assert_eq!(
            extract_video_id("ftp://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            None
        );
    }

    #[test]
    fn is_live_now_gate() {
        // A live page: affirmative isLiveNow inside ytInitialPlayerResponse.
        let live_html = r#"<html><script>var ytInitialPlayerResponse = {"playabilityStatus":{"status":"OK"},"microformat":{"playerMicroformatRenderer":{"liveBroadcastDetails":{"isLiveNow":true}}},"videoDetails":{"title":"Hello } \"world\""}};</script></html>"#;
        assert!(is_live_now(live_html));
        assert!(!is_explicitly_offline(live_html));

        // window["ytInitialPlayerResponse"] form also works.
        let win_html = r#"<script>window["ytInitialPlayerResponse"] = {"playabilityStatus":{"status":"OK"},"microformat":{"playerMicroformatRenderer":{"liveBroadcastDetails":{"isLiveNow":true}}}};</script>"#;
        assert!(is_live_now(win_html));
        assert!(!is_explicitly_offline(win_html));

        // An ended broadcast the /live page redirects to.
        let ended_html = r#"<script>var ytInitialPlayerResponse = {"playabilityStatus":{"status":"LIVE_STREAM_OFFLINE"},"microformat":{"playerMicroformatRenderer":{"liveBroadcastDetails":{"isLiveNow":false}}}};</script>"#;
        assert!(!is_live_now(ended_html));
        assert!(is_explicitly_offline(ended_html));

        // An upcoming/scheduled stream — isLive/isLiveContent are true but
        // isLiveNow is false and isUpcoming is true, so it must not count as live.
        let upcoming_html = r#"<script>var ytInitialPlayerResponse = {"playabilityStatus":{"status":"LIVE_STREAM_OFFLINE"},"videoDetails":{"isLive":true,"isLiveContent":true,"isUpcoming":true},"microformat":{"playerMicroformatRenderer":{"liveBroadcastDetails":{"isLiveNow":false}}}};</script>"#;
        assert!(!is_live_now(upcoming_html));
        assert!(is_explicitly_offline(upcoming_html));

        // Unrelated embedded JSON blocks outside ytInitialPlayerResponse (e.g.
        // recommended live videos in ytInitialData) must NOT cause false positives.
        let unrelated_live = r#"<script>var ytInitialData = {"liveBroadcastDetails":{"isLiveNow":true}}; var ytInitialPlayerResponse = {"playabilityStatus":{"status":"OK"},"microformat":{"playerMicroformatRenderer":{"liveBroadcastDetails":{"isLiveNow":false}}}};</script>"#;
        assert!(!is_live_now(unrelated_live));
        assert!(is_explicitly_offline(unrelated_live));

        // Unrelated LIVE_STREAM_OFFLINE outside ytInitialPlayerResponse must NOT
        // mark an actually live player response offline.
        let unrelated_offline = r#"<script>var ytInitialData = {"status":"LIVE_STREAM_OFFLINE","isLiveNow":false}; var ytInitialPlayerResponse = {"playabilityStatus":{"status":"OK"},"microformat":{"playerMicroformatRenderer":{"liveBroadcastDetails":{"isLiveNow":true}}}};</script>"#;
        assert!(is_live_now(unrelated_offline));
        assert!(!is_explicitly_offline(unrelated_offline));

        // No ytInitialPlayerResponse at all → neither live nor explicitly offline.
        assert!(!is_live_now(
            r#"<script>var other = {"isLiveNow":true};</script>"#
        ));
        assert!(!is_explicitly_offline(
            r#"<script>var other = {"status":"LIVE_STREAM_OFFLINE"};</script>"#
        ));
    }

    #[test]
    fn channel_id_validation() {
        assert!(is_channel_id("UCuAXFkgsw1L7xaCfnd5JJOw"));
        assert!(!is_channel_id("UCtoo_short"));
        assert!(!is_video_id("UCuAXFkgsw1L7xaCfnd5JJOw"));
        assert!(is_video_id("dQw4w9WgXcQ"));
    }
}
