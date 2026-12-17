//! Twitch clip link-preview provider: resolves a clip link to its title /
//! curator / view count / thumbnail via IVR's public clip endpoint
//! (`api.ivr.fi/v2/twitch/clip/{slug}` — no auth, no Helix).
//!
//! Registered alongside the YouTube provider in the app's preview list; adding it
//! needs no other change (the [`LinkPreviewProvider`] seam).

use async_trait::async_trait;
use bks_preview::{LinkPreview, LinkPreviewProvider, PreviewKind, PreviewTarget};
use serde::Deserialize;

use crate::http::client;

const IVR_CLIP_URL: &str = "https://api.ivr.fi/v2/twitch/clip";

/// The Twitch clip preview provider.
#[derive(Default)]
pub struct TwitchClipPreviewProvider;

impl TwitchClipPreviewProvider {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl LinkPreviewProvider for TwitchClipPreviewProvider {
    fn name(&self) -> &'static str {
        "twitch-clip"
    }

    fn match_url(&self, url: &bks_preview::Url) -> Option<PreviewTarget> {
        clip_slug(url).map(|slug| PreviewTarget {
            id: slug,
            kind: PreviewKind::Clip,
        })
    }

    async fn fetch(&self, target: &PreviewTarget) -> anyhow::Result<LinkPreview> {
        let url = format!(
            "{IVR_CLIP_URL}/{}",
            bks_core::encode_url_component(&target.id)
        );
        let resp: IvrClipResponse = client()
            .get(url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        preview_from_response(resp)
    }
}

fn preview_from_response(resp: IvrClipResponse) -> anyhow::Result<LinkPreview> {
    let clip = resp.clip.ok_or_else(|| anyhow::anyhow!("clip not found"))?;
    let title = clip.title.unwrap_or_default();
    if title.is_empty() {
        anyhow::bail!("clip has no title");
    }
    // The clip's broadcaster is the channel; the curator is who clipped it.
    let author = clip
        .broadcaster
        .and_then(|b| b.display_name)
        .unwrap_or_default();
    let stats = clip
        .view_count
        .map(|n| format!("{} views", bks_core::format_count_compact(n)));
    let byline = clip
        .curator
        .and_then(|c| c.display_name)
        .filter(|s| !s.is_empty())
        .map(|name| format!("Clipped by {name}"));
    let thumbnail_url = [clip.medium, clip.small, clip.tiny]
        .into_iter()
        .flatten()
        .find_map(|s| bks_preview::allowed_thumbnail_url(&s, &["twitch.tv", "jtvnw.net"]));

    Ok(LinkPreview {
        kind: PreviewKind::Clip,
        title,
        author,
        thumbnail_url,
        stats,
        byline,
    })
}

/// Extracts a clip slug from the Twitch clip URL forms, or `None` if not a clip
/// link. Handles: `clips.twitch.tv/<slug>`, `(www|m).twitch.tv/<chan>/clip/<slug>`,
/// and `(www|m).twitch.tv/clip/<slug>`. A slug is the first path segment after the
/// marker, stripped of any query string.
fn clip_slug(url: &bks_preview::Url) -> Option<String> {
    let segments: Vec<_> = url.path().trim_matches('/').split('/').collect();
    let slug = match (url.host_str()?, segments.as_slice()) {
        ("clips.twitch.tv", [slug]) => *slug,
        ("twitch.tv" | "www.twitch.tv" | "m.twitch.tv", ["clip", slug])
        | ("twitch.tv" | "www.twitch.tv" | "m.twitch.tv", [_, "clip", slug]) => *slug,
        _ => return None,
    };
    (!slug.is_empty()
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)))
    .then(|| slug.to_string())
}

#[derive(Deserialize)]
struct IvrClipResponse {
    #[serde(default)]
    clip: Option<IvrClip>,
}

#[derive(Deserialize)]
struct IvrClip {
    #[serde(default)]
    title: Option<String>,
    #[serde(default, rename = "viewCount")]
    view_count: Option<u64>,
    #[serde(default)]
    broadcaster: Option<IvrClipChannel>,
    /// Who made the clip (shown as "Clipped by X").
    #[serde(default)]
    curator: Option<IvrClipChannel>,
    #[serde(default)]
    medium: Option<String>,
    #[serde(default)]
    small: Option<String>,
    #[serde(default)]
    tiny: Option<String>,
}

#[derive(Deserialize)]
struct IvrClipChannel {
    #[serde(default, rename = "displayName")]
    display_name: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider() -> TwitchClipPreviewProvider {
        TwitchClipPreviewProvider::new()
    }

    fn match_str(p: &TwitchClipPreviewProvider, raw: &str) -> Option<PreviewTarget> {
        bks_preview::web_url(raw).and_then(|url| p.match_url(&url))
    }

    #[test]
    fn rejects_spoofed_hosts_and_non_web_links() {
        let provider = TwitchClipPreviewProvider::new();
        for url in [
            "https://example.org/clips.twitch.tv/RealClipSlug",
            "https://clips.twitch.tv.evil.example/RealClipSlug",
            "https://evil.example/?next=https://twitch.tv/user/clip/RealClipSlug",
            "https://clips.twitch.tv@evil.example/RealClipSlug",
            "ftp://clips.twitch.tv/RealClipSlug",
            "https://clips.twitch.tv:8443/RealClipSlug",
        ] {
            assert!(
                match_str(&provider, url).is_none(),
                "unexpected preview for {url}"
            );
        }
    }

    #[test]
    fn matches_clip_url_forms() {
        let p = provider();
        assert_eq!(
            match_str(
                &p,
                "https://clips.twitch.tv/AwkwardHelplessSalamanderSwiftRage"
            )
            .map(|t| t.id)
            .as_deref(),
            Some("AwkwardHelplessSalamanderSwiftRage")
        );
        assert_eq!(
            match_str(
                &p,
                "https://www.twitch.tv/somestreamer/clip/GoodClip-Slug_123?filter=clips"
            )
            .map(|t| t.id)
            .as_deref(),
            Some("GoodClip-Slug_123")
        );
        assert_eq!(
            match_str(&p, "https://m.twitch.tv/clip/AnotherSlug")
                .map(|t| t.id)
                .as_deref(),
            Some("AnotherSlug")
        );
    }

    #[test]
    fn does_not_match_non_clip_twitch_or_other_hosts() {
        let p = provider();
        // A plain channel page is not a clip.
        assert!(match_str(&p, "https://www.twitch.tv/somestreamer").is_none());
        // A VOD is not a clip.
        assert!(match_str(&p, "https://www.twitch.tv/videos/123456789").is_none());
        // A `/clip/` path on some other host must not be claimed.
        assert!(match_str(&p, "https://example.com/clip/whatever").is_none());
        // A YouTube link is the other provider's job.
        assert!(match_str(&p, "https://youtu.be/dQw4w9WgXcQ").is_none());
    }

    #[test]
    fn parses_clip_response() {
        let json = r#"{"clip":{
            "title":"insane play",
            "viewCount":34000,
            "broadcaster":{"id":"1","displayName":"SomeStreamer"},
            "curator":{"id":"2","displayName":"Clipper"},
            "medium":"https://clips-media.twitch.tv/x-preview-480x272.jpg"
        }}"#;
        let preview = preview_from_response(serde_json::from_str(json).unwrap()).unwrap();
        assert_eq!(preview.title, "insane play");
        assert_eq!(preview.author, "SomeStreamer");
        assert_eq!(preview.stats.as_deref(), Some("34K views"));
        assert_eq!(preview.byline.as_deref(), Some("Clipped by Clipper"));
        assert_eq!(
            preview.thumbnail_url.as_deref(),
            Some("https://clips-media.twitch.tv/x-preview-480x272.jpg")
        );
    }

    #[test]
    fn falls_back_to_smaller_thumbnail_and_handles_missing_clip() {
        let json = r#"{"clip":{"title":"short","medium":"http://127.0.0.1/bad.jpg","small":"https://static-cdn.jtvnw.net/small.jpg"}}"#;
        let preview = preview_from_response(serde_json::from_str(json).unwrap()).unwrap();
        assert_eq!(
            preview.thumbnail_url.as_deref(),
            Some("https://static-cdn.jtvnw.net/small.jpg")
        );
        assert!(preview.byline.is_none());

        assert!(preview_from_response(serde_json::from_str(r#"{"clip":null}"#).unwrap()).is_err());
    }
}
