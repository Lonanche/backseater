//! YouTube link-preview provider: resolves a `youtube.com`/`youtu.be` video link
//! to its title / channel / view count / thumbnail via one InnerTube `player`
//! call — keyless, no quota, the same path the live-chat reads use.
//!
//! This is the first [`LinkPreviewProvider`] impl. It reuses [`extract_video_id`]
//! (so it claims exactly the video URL shapes the connector already understands)
//! and a process-wide cached [`InnertubeContext`] (bootstrapped once, refreshed
//! if a fetch fails — the context can expire).

use async_trait::async_trait;
use bks_preview::{LinkPreview, LinkPreviewProvider, PreviewKind, PreviewTarget};
use serde_json::{Value, json};

use crate::api::{InnertubeContext, PLAYER_URL};
use crate::resolve::is_video_id;

/// The YouTube video preview provider. Register one in the app's provider list.
#[derive(Default)]
pub struct YoutubePreviewProvider;

impl YoutubePreviewProvider {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl LinkPreviewProvider for YoutubePreviewProvider {
    fn name(&self) -> &'static str {
        "youtube"
    }

    fn match_url(&self, url: &bks_preview::Url) -> Option<PreviewTarget> {
        let segments: Vec<_> = url.path().trim_matches('/').split('/').collect();
        let id = match (url.host_str()?, segments.as_slice()) {
            ("youtu.be" | "www.youtu.be", [id]) => (*id).to_string(),
            ("youtube.com" | "www.youtube.com" | "m.youtube.com", ["watch"]) => url
                .query_pairs()
                .find(|(key, _)| key == "v")?
                .1
                .into_owned(),
            (
                "youtube.com" | "www.youtube.com" | "m.youtube.com",
                ["live" | "shorts" | "embed", id],
            ) => (*id).to_string(),
            _ => return None,
        };
        is_video_id(&id).then_some(PreviewTarget {
            id,
            kind: PreviewKind::Video,
        })
    }

    async fn fetch(&self, target: &PreviewTarget) -> anyhow::Result<LinkPreview> {
        let ctx = InnertubeContext::shared().await?;
        let resp = match ctx
            .post(PLAYER_URL, &target.id, json!({ "videoId": target.id }))
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                // Only invalidate on explicit HTTP 400/401/403 context rejection
                // (cooldown + stamp guarded), never on transient network errors.
                InnertubeContext::invalidate_if_rejected(&ctx, &err).await;
                return Err(err);
            }
        };
        parse_player(&resp).ok_or_else(|| anyhow::anyhow!("no videoDetails in player response"))
    }
}

/// Builds a [`LinkPreview`] from an InnerTube `player` response's `videoDetails`.
/// `None` if the response carries no usable video details (private/removed video,
/// or an unexpected shape).
fn parse_player(resp: &Value) -> Option<LinkPreview> {
    let details = &resp["videoDetails"];
    let title = details["title"].as_str()?.to_string();
    if title.is_empty() {
        return None;
    }
    let author = details["author"].as_str().unwrap_or_default().to_string();
    let thumbnail_url = best_thumbnail(&details["thumbnail"]["thumbnails"]);
    let stats = details["viewCount"]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok())
        .map(|n| format!("{} views", bks_core::format_count_compact(n)));

    Some(LinkPreview {
        kind: PreviewKind::Video,
        title,
        author,
        thumbnail_url,
        stats,
        byline: None, // YouTube videos have no clipper/curator.
    })
}

/// The largest valid thumbnail URL in a `thumbnails[]` array (they're ordered
/// smallest→largest, but pick by width to be safe).
fn best_thumbnail(thumbnails: &Value) -> Option<String> {
    let arr = thumbnails.as_array()?;
    arr.iter()
        .filter_map(|t| {
            let url = bks_preview::allowed_thumbnail_url(
                t["url"].as_str()?,
                &["ytimg.com", "ggpht.com", "googleusercontent.com"],
            )?;
            Some((t["width"].as_u64().unwrap_or(0), url))
        })
        .max_by_key(|(w, _)| *w)
        .map(|(_, url)| url)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider() -> YoutubePreviewProvider {
        YoutubePreviewProvider::new()
    }

    fn match_str(p: &YoutubePreviewProvider, raw: &str) -> Option<PreviewTarget> {
        bks_preview::web_url(raw).and_then(|url| p.match_url(&url))
    }

    #[test]
    fn rejects_spoofed_hosts_and_non_web_links() {
        let provider = YoutubePreviewProvider::new();
        for url in [
            "https://example.org/youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com.evil.example/watch?v=dQw4w9WgXcQ",
            "https://youtube.com@evil.example/watch?v=dQw4w9WgXcQ",
            "ftp://youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com/watch?notv=dQw4w9WgXcQ",
        ] {
            assert!(
                match_str(&provider, url).is_none(),
                "unexpected preview for {url}"
            );
        }
    }

    #[test]
    fn matches_watch_and_short_urls() {
        let p = provider();
        assert_eq!(
            match_str(&p, "https://www.youtube.com/watch?v=dQw4w9WgXcQ").map(|t| t.id),
            Some("dQw4w9WgXcQ".to_string())
        );
        assert_eq!(
            match_str(&p, "https://youtu.be/dQw4w9WgXcQ?si=x").map(|t| t.id),
            Some("dQw4w9WgXcQ".to_string())
        );
        assert_eq!(
            match_str(&p, "youtube.com/live/dQw4w9WgXcQ").map(|t| t.id),
            Some("dQw4w9WgXcQ".to_string())
        );
    }

    #[test]
    fn does_not_match_non_youtube_or_channel() {
        let p = provider();
        // A bare 11-char word that isn't a YouTube URL must not be claimed.
        assert!(match_str(&p, "dQw4w9WgXcQ").is_none());
        assert!(match_str(&p, "https://twitch.tv/somechannel").is_none());
        // A channel/handle page has no video id.
        assert!(match_str(&p, "https://www.youtube.com/@somechannel").is_none());
    }

    #[test]
    fn parses_player_video_details() {
        let resp = json!({
            "videoDetails": {
                "title": "Never Gonna Give You Up",
                "author": "Rick Astley",
                "viewCount": "1600000000",
                "thumbnail": { "thumbnails": [
                    { "url": "https://i.ytimg.com/sm.jpg", "width": 120, "height": 90 },
                    { "url": "https://i.ytimg.com/lg.jpg", "width": 480, "height": 360 }
                ]}
            }
        });
        let preview = parse_player(&resp).expect("should parse");
        assert_eq!(preview.title, "Never Gonna Give You Up");
        assert_eq!(preview.author, "Rick Astley");
        assert_eq!(preview.stats.as_deref(), Some("1.6B views"));
        assert_eq!(
            preview.thumbnail_url.as_deref(),
            Some("https://i.ytimg.com/lg.jpg")
        );
    }

    #[test]
    fn missing_details_is_none() {
        assert!(parse_player(&json!({})).is_none());
        assert!(parse_player(&json!({ "videoDetails": { "title": "" } })).is_none());
    }
}
