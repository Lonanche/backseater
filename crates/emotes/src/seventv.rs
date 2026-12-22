//! 7TV emote provider. Fetches global + per-channel emote sets from the 7TV v3
//! REST API and maps them to [`Emote`]s. Mirrors the C++ Backseater's
//! `SeventvEmotes`: global comes from `/emote-sets/global`, channel emotes from
//! `/users/{platform}/{id}` (Twitch uses the numeric `room-id`; Kick uses the
//! channel's numeric user id). Global emotes are shared across platforms.

use std::sync::Arc;

use async_trait::async_trait;
use bks_core::Emote;
use serde::Deserialize;

use crate::EmoteProvider;
use crate::http::{
    cache_get_meta, clone_emotes, fetch_cached_payload, fetch_cached_shared, invalidate_url,
    shared_client,
};

const GLOBAL_URL: &str = "https://7tv.io/v3/emote-sets/global";
const TWITCH_USER_URL: &str = "https://7tv.io/v3/users/twitch/";
const KICK_USER_URL: &str = "https://7tv.io/v3/users/kick/";
const YOUTUBE_USER_URL: &str = "https://7tv.io/v3/users/youtube/";

/// One entry in an emote set's `emotes` array. `name` is the (possibly aliased)
/// name shown in chat; `data` carries the image host shared across aliases.
#[derive(Deserialize)]
pub(crate) struct ActiveEmote {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) data: Option<EmoteData>,
}

#[derive(Deserialize)]
pub(crate) struct EmoteData {
    #[serde(default)]
    pub(crate) animated: bool,
    pub(crate) host: Host,
    /// The emote's creator, shown in the tooltip as "By: <name>". Absent for some
    /// emotes (deleted/anonymous owners), in which case the line is omitted.
    #[serde(default)]
    pub(crate) owner: Option<Owner>,
}

#[derive(Deserialize)]
pub(crate) struct Owner {
    #[serde(default)]
    pub(crate) display_name: String,
    #[serde(default)]
    pub(crate) username: String,
}

impl Owner {
    /// The name to credit: the display name if set, else the username; `None` if
    /// neither is present (so the tooltip drops the "By:" line).
    pub(crate) fn name(self) -> Option<String> {
        let name = if self.display_name.is_empty() {
            self.username
        } else {
            self.display_name
        };
        (!name.is_empty()).then_some(name)
    }
}

#[derive(Deserialize)]
pub(crate) struct Host {
    /// Protocol-relative base, e.g. `//cdn.7tv.app/emote/<id>`.
    pub(crate) url: String,
    #[serde(default)]
    pub(crate) files: Vec<File>,
}

#[derive(Deserialize)]
pub(crate) struct File {
    pub(crate) name: String,
    pub(crate) format: String,
}

#[derive(Deserialize)]
struct EmoteSet {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    emotes: Vec<ActiveEmote>,
}

#[derive(Deserialize)]
struct UserObject {
    #[serde(default)]
    id: String,
}

#[derive(Deserialize)]
struct UserResponse {
    emote_set: Option<EmoteSet>,
    #[serde(default)]
    user: Option<UserObject>,
}

/// Live-update metadata discovered while loading a channel's 7TV emote set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeventvChannelMeta {
    pub emote_set_id: Option<String>,
    pub emote_set_name: Option<String>,
    pub user_id: Option<String>,
    pub cache_url: String,
}

fn map_user_response(user: UserResponse, url: &str) -> (Vec<Emote>, Option<SeventvChannelMeta>) {
    let user_id = user.user.map(|u| u.id).filter(|id| !id.is_empty());
    match user.emote_set {
        Some(set) => {
            let emote_set_id = set.id.filter(|id| !id.is_empty());
            let emote_set_name = set.name.filter(|n| !n.is_empty());
            let meta = (emote_set_id.is_some() || user_id.is_some()).then(|| SeventvChannelMeta {
                emote_set_id,
                emote_set_name,
                user_id,
                cache_url: url.to_string(),
            });
            (collect(set.emotes), meta)
        }
        None => {
            let meta = user_id.map(|uid| SeventvChannelMeta {
                emote_set_id: None,
                emote_set_name: None,
                user_id: Some(uid),
                cache_url: url.to_string(),
            });
            (Vec::new(), meta)
        }
    }
}

pub struct SeventvProvider {
    client: reqwest::Client,
    /// The platform segment of the per-channel user lookup URL, e.g.
    /// `TWITCH_USER_URL` or `KICK_USER_URL`. Global emotes are platform-agnostic.
    user_url: &'static str,
}

impl SeventvProvider {
    /// A provider that resolves channel emotes by Twitch numeric id.
    pub fn new() -> Self {
        Self {
            client: shared_client(),
            user_url: TWITCH_USER_URL,
        }
    }

    /// A provider that resolves channel emotes by Kick numeric user id.
    pub fn for_kick() -> Self {
        Self {
            client: shared_client(),
            user_url: KICK_USER_URL,
        }
    }

    /// A provider that resolves channel emotes by YouTube channel id (`UC…`).
    pub fn for_youtube() -> Self {
        Self {
            client: shared_client(),
            user_url: YOUTUBE_USER_URL,
        }
    }

    /// Returns the URL used to look up `channel_id` on 7TV.
    pub fn channel_url(&self, channel_id: &str) -> String {
        format!(
            "{}{}",
            self.user_url,
            bks_core::encode_url_component(channel_id)
        )
    }

    async fn load_channel_payload(
        &self,
        channel_id: &str,
    ) -> anyhow::Result<crate::http::CachedPayload> {
        let url = self.channel_url(channel_id);
        let url_for_map = url.clone();
        // Cached per channel URL together with EventAPI metadata so a reconnect
        // reuses both atomically without split-brain eviction/invalidation.
        // A channel with no 7TV account returns 404; treated as "no emotes" and
        // clears any stale EventAPI metadata previously cached for this URL.
        fetch_cached_payload(&self.client, &url, true, move |user: UserResponse| {
            map_user_response(user, &url_for_map)
        })
        .await
    }

    /// Fetches the channel's 7TV emotes along with the active emote set's EventAPI
    /// subscription metadata (when the channel has an active 7TV emote set).
    pub async fn load_channel_meta(
        &self,
        channel_id: &str,
    ) -> anyhow::Result<(Vec<Emote>, Option<SeventvChannelMeta>)> {
        let payload = self.load_channel_payload(channel_id).await?;
        Ok((clone_emotes(&payload.emotes), payload.meta))
    }

    /// Returns cached EventAPI metadata captured during a prior `load_channel`
    /// for `channel_id`, if the channel has an active 7TV emote set or user id.
    pub fn cached_channel_meta(&self, channel_id: &str) -> Option<SeventvChannelMeta> {
        let url = self.channel_url(channel_id);
        cache_get_meta(&url)
    }

    /// Drops any cached emotes and [`SeventvChannelMeta`] entry for `channel_id`
    /// atomically so the next `load_channel_meta` refreshes both from 7TV.
    pub fn invalidate_channel_meta(&self, channel_id: &str) {
        let url = self.channel_url(channel_id);
        invalidate_url(&url);
    }
}

impl Default for SeventvProvider {
    fn default() -> Self {
        Self::new()
    }
}

/// Preferred emote sizes, most-wanted first, for the display's scale. 7TV serves
/// `1x`–`4x`; we match the render size: at 100% DPI chat renders
/// emotes ~26px so `1x` (~32px) is exact and smallest; at >100% we prefer `2x`. We
/// avoid `4x`/`3x` by default — 4–16× the bytes (1–5 MB animated GIFs) + decode +
/// heap for no visible gain. Falls back up/down across sizes if the ideal is absent.
fn size_preference() -> [&'static str; 4] {
    if crate::http::preferred_scale() >= 2 {
        ["2x", "3x", "1x", "4x"]
    } else {
        ["1x", "2x", "3x", "4x"]
    }
}

/// Picks the best file of `format` by [`size_preference`] and builds an absolute
/// `https:` URL. Falls back across sizes (a smaller real file beats none), and if no
/// filename matches a known size prefix, takes the last (largest) of that format.
/// Returns `None` if no file of `format` exists at all.
pub(crate) fn largest_url(host: &Host, format: &str) -> Option<String> {
    let matches_format = |f: &&File| f.format.eq_ignore_ascii_case(format);
    let file = size_preference()
        .iter()
        .find_map(|size| {
            host.files
                .iter()
                .filter(matches_format)
                .find(|f| f.name.starts_with(size))
        })
        .or_else(|| host.files.iter().rfind(matches_format))?;
    Some(format!("https:{}/{}", host.url, file.name))
}

/// Chooses the best renderable URL for an emote, preferring **WEBP** for both static
/// and animated (it's smaller on the wire/disk than GIF — no 256-color palette, better
/// compression), falling back to GIF if WEBP isn't offered. The `animated` flag no
/// longer changes the format: our patched gpui decodes + animates animated WEBP via the
/// same frame-cycling path as GIF (the old "gpui only animates GIF" limitation was the
/// pre-patch frame-advance gating, now removed). We skip AVIF — gpui can't decode it.
pub(crate) fn best_image_url(host: &Host, _animated: bool) -> Option<String> {
    largest_url(host, "WEBP").or_else(|| largest_url(host, "GIF"))
}

pub(crate) fn to_emote(active: ActiveEmote) -> Option<Emote> {
    let data = active.data?;
    let url = best_image_url(&data.host, data.animated)?;
    let author = data.owner.and_then(Owner::name);
    Some(Emote {
        id: active.id,
        name: active.name,
        url,
        animated: data.animated,
        tooltip: bks_core::EmoteTooltip {
            provider: "7TV".into(),
            author,
        },
    })
}

fn collect(emotes: Vec<ActiveEmote>) -> Vec<Emote> {
    emotes.into_iter().filter_map(to_emote).collect()
}

#[async_trait]
impl EmoteProvider for SeventvProvider {
    fn name(&self) -> &'static str {
        "7TV"
    }

    async fn load_global(&self) -> anyhow::Result<Vec<Emote>> {
        Ok(clone_emotes(&self.load_global_shared().await?))
    }

    async fn load_channel(&self, channel_id: &str) -> anyhow::Result<Vec<Emote>> {
        let (emotes, _) = self.load_channel_meta(channel_id).await?;
        Ok(emotes)
    }

    async fn load_global_shared(&self) -> anyhow::Result<Arc<[Arc<Emote>]>> {
        // The global set is identical for every channel/connection — the shared
        // cache serves it after the first fetch (at most once per TTL).
        fetch_cached_shared(&self.client, GLOBAL_URL, false, |set: EmoteSet| {
            collect(set.emotes)
        })
        .await
    }

    async fn load_channel_shared(&self, channel_id: &str) -> anyhow::Result<Arc<[Arc<Emote>]>> {
        Ok(self.load_channel_payload(channel_id).await?.emotes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::http::scale_test_guard as scale_guard;

    fn host(files: &[(&str, &str)]) -> Host {
        Host {
            url: "//cdn.7tv.app/emote/abc".into(),
            files: files
                .iter()
                .map(|(name, format)| File {
                    name: (*name).into(),
                    format: (*format).into(),
                })
                .collect(),
        }
    }

    #[test]
    fn static_emote_prefers_1x_webp_at_100_dpi() {
        let _g = scale_guard();
        bks_core::set_preferred_scale(1);
        // At 100% DPI we pick 1x (smallest, exact at native render size).
        let h = host(&[
            ("1x.webp", "WEBP"),
            ("2x.webp", "WEBP"),
            ("4x.webp", "WEBP"),
        ]);
        assert_eq!(
            best_image_url(&h, false).as_deref(),
            Some("https://cdn.7tv.app/emote/abc/1x.webp")
        );
    }

    #[test]
    fn static_emote_prefers_2x_webp_at_hidpi() {
        let _g = scale_guard();
        bks_core::set_preferred_scale(2);
        let h = host(&[
            ("1x.webp", "WEBP"),
            ("2x.webp", "WEBP"),
            ("4x.webp", "WEBP"),
        ]);
        assert_eq!(
            best_image_url(&h, false).as_deref(),
            Some("https://cdn.7tv.app/emote/abc/2x.webp")
        );
        bks_core::set_preferred_scale(1); // restore default for other tests
    }

    #[test]
    fn animated_emote_prefers_webp_over_gif() {
        let _g = scale_guard();
        bks_core::set_preferred_scale(1);
        // Both formats offered → prefer WEBP (smaller), at the 1x size.
        let h = host(&[
            ("1x.webp", "WEBP"),
            ("2x.webp", "WEBP"),
            ("1x.gif", "GIF"),
            ("2x.gif", "GIF"),
        ]);
        assert_eq!(
            best_image_url(&h, true).as_deref(),
            Some("https://cdn.7tv.app/emote/abc/1x.webp")
        );
    }

    #[test]
    fn falls_back_to_gif_without_webp() {
        let _g = scale_guard();
        bks_core::set_preferred_scale(1);
        // Only GIF offered → use it.
        let h = host(&[("1x.gif", "GIF"), ("2x.gif", "GIF")]);
        assert_eq!(
            best_image_url(&h, true).as_deref(),
            Some("https://cdn.7tv.app/emote/abc/1x.gif")
        );
    }

    #[test]
    fn falls_back_to_4x_when_no_smaller_size() {
        let _g = scale_guard();
        bks_core::set_preferred_scale(1);
        // Only 4x offered → use it (a real file beats none).
        let h = host(&[("4x.webp", "WEBP")]);
        assert_eq!(
            best_image_url(&h, true).as_deref(),
            Some("https://cdn.7tv.app/emote/abc/4x.webp")
        );
    }

    #[test]
    fn best_image_url_none_without_renderable_format() {
        let h = host(&[("1x.avif", "AVIF")]);
        assert_eq!(best_image_url(&h, false), None);
        assert_eq!(best_image_url(&h, true), None);
    }

    #[test]
    fn provider_targets_platform_specific_user_url() {
        assert_eq!(SeventvProvider::new().user_url, TWITCH_USER_URL);
        assert_eq!(SeventvProvider::for_kick().user_url, KICK_USER_URL);
    }

    #[test]
    fn parses_emote_set_and_skips_dataless() {
        let _g = scale_guard();
        bks_core::set_preferred_scale(1);
        let json = r#"{
            "emotes": [
                {"id":"1","name":"qaixxAim","data":{"animated":true,"owner":{"display_name":"Alice"},"host":{"url":"//cdn.7tv.app/emote/1","files":[{"name":"2x.gif","format":"GIF"},{"name":"2x.webp","format":"WEBP"}]}}},
                {"id":"2","name":"Broken"}
            ]
        }"#;
        let set: EmoteSet = serde_json::from_str(json).unwrap();
        let emotes = collect(set.emotes);
        assert_eq!(emotes.len(), 1);
        assert_eq!(emotes[0].name, "qaixxAim");
        assert!(emotes[0].animated);
        // Animated, but WEBP is preferred over GIF now (smaller); only 2x offered.
        assert_eq!(emotes[0].url, "https://cdn.7tv.app/emote/1/2x.webp");
        // Tooltip facts: 7TV provider + the owner's display name as author.
        assert_eq!(emotes[0].tooltip.provider, "7TV");
        assert_eq!(emotes[0].tooltip.author.as_deref(), Some("Alice"));
    }

    #[test]
    fn owner_falls_back_to_username_then_none() {
        let only_username = Owner {
            display_name: String::new(),
            username: "bob".into(),
        };
        assert_eq!(only_username.name().as_deref(), Some("bob"));
        let display = Owner {
            display_name: "Bob".into(),
            username: "bob".into(),
        };
        assert_eq!(display.name().as_deref(), Some("Bob"));
        let empty = Owner {
            display_name: String::new(),
            username: String::new(),
        };
        assert_eq!(empty.name(), None);
    }

    fn sample_meta(id: &str, url: &str) -> SeventvChannelMeta {
        SeventvChannelMeta {
            emote_set_id: Some(format!("set_{id}")),
            emote_set_name: Some(format!("Set {id}")),
            user_id: Some(format!("user_{id}")),
            cache_url: url.to_string(),
        }
    }

    #[test]
    fn invalidate_url_atomically_evicts_cached_channel_meta() {
        let provider = SeventvProvider::new();
        let channel_id = "test-atomic-invalidate";
        let url = provider.channel_url(channel_id);
        invalidate_url(&url);

        crate::http::cache_put_payload(
            &url,
            crate::http::CachedPayload {
                emotes: Arc::from([]),
                meta: Some(sample_meta("1", &url)),
            },
        );
        assert!(provider.cached_channel_meta(channel_id).is_some());

        invalidate_url(&url);
        assert!(
            provider.cached_channel_meta(channel_id).is_none(),
            "http::invalidate_url must evict 7TV channel metadata atomically"
        );
        assert!(crate::http::cache_get(&url).is_none());
    }

    #[tokio::test]
    async fn not_found_response_clears_stale_meta_cache_entry() {
        let url = "https://7tv.io/v3/users/twitch/test-404-meta-clear";
        invalidate_url(url);
        crate::http::cache_put_payload(
            url,
            crate::http::CachedPayload {
                emotes: Arc::from([]),
                meta: Some(sample_meta("stale", url)),
            },
        );
        assert!(cache_get_meta(url).is_some());

        // Invalidate so the 404 fetch runs and replaces the cached payload.
        invalidate_url(url);
        let payload = crate::http::fetch_single_flight(url, || async {
            Ok(crate::http::FetchOutcome::NotFound)
        })
        .await
        .unwrap();

        assert!(payload.emotes.is_empty());
        assert!(payload.meta.is_none());
        assert!(
            cache_get_meta(url).is_none(),
            "404 response must store empty metadata instead of keeping stale meta"
        );
        invalidate_url(url);
    }
}
