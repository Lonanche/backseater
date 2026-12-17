//! 7TV emote provider. Fetches global + per-channel emote sets from the 7TV v3
//! REST API and maps them to [`Emote`]s. Mirrors the C++ Backseater's
//! `SeventvEmotes`: global comes from `/emote-sets/global`, channel emotes from
//! `/users/{platform}/{id}` (Twitch uses the numeric `room-id`; Kick uses the
//! channel's numeric user id). Global emotes are shared across platforms.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bks_core::Emote;
use serde::Deserialize;

use crate::EmoteProvider;
use crate::http::{CACHE_TTL, fetch_cached, fetch_cached_with, shared_client};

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

const MAX_META_CACHE_ENTRIES: usize = 256;
const META_CACHE_TTL: Duration = CACHE_TTL;

struct MetaCache {
    entries: HashMap<String, (Instant, SeventvChannelMeta)>,
    capacity: usize,
    ttl: Duration,
}

impl MetaCache {
    fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            capacity,
            ttl,
        }
    }

    fn get(&mut self, url: &str, now: Instant) -> Option<SeventvChannelMeta> {
        let expired = self
            .entries
            .get(url)
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= self.ttl);
        if expired {
            self.entries.remove(url);
            return None;
        }
        self.entries.get(url).map(|(_, meta)| meta.clone())
    }

    fn put(&mut self, url: &str, meta: Option<SeventvChannelMeta>, now: Instant) {
        let ttl = self.ttl;
        self.entries
            .retain(|_, (at, _)| now.saturating_duration_since(*at) < ttl);
        let Some(meta) = meta else {
            self.entries.remove(url);
            return;
        };
        if !self.entries.contains_key(url)
            && self.entries.len() >= self.capacity
            && let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest_key);
        }
        self.entries.insert(url.to_string(), (now, meta));
    }

    fn remove(&mut self, url: &str) {
        self.entries.remove(url);
    }
}

fn meta_cache() -> &'static Mutex<MetaCache> {
    static META: OnceLock<Mutex<MetaCache>> = OnceLock::new();
    META.get_or_init(|| Mutex::new(MetaCache::new(MAX_META_CACHE_ENTRIES, META_CACHE_TTL)))
}

fn meta_cache_get(url: &str) -> Option<SeventvChannelMeta> {
    meta_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(url, Instant::now())
}

fn meta_cache_put(url: &str, meta: Option<SeventvChannelMeta>) {
    meta_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .put(url, meta, Instant::now());
}

fn meta_cache_remove(url: &str) {
    meta_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(url);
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

    /// Fetches the channel's 7TV emotes along with the active emote set's EventAPI
    /// subscription metadata (when the channel has an active 7TV emote set).
    pub async fn load_channel_meta(
        &self,
        channel_id: &str,
    ) -> anyhow::Result<(Vec<Emote>, Option<SeventvChannelMeta>)> {
        let emotes = self.load_channel(channel_id).await?;
        let meta = self.cached_channel_meta(channel_id);
        Ok((emotes, meta))
    }

    /// Returns cached EventAPI metadata captured during a prior `load_channel`
    /// for `channel_id`, if the channel has an active 7TV emote set or user id.
    pub fn cached_channel_meta(&self, channel_id: &str) -> Option<SeventvChannelMeta> {
        let url = self.channel_url(channel_id);
        meta_cache_get(&url)
    }

    /// Drops any cached [`SeventvChannelMeta`] entry for `channel_id` so the next
    /// `load_channel_meta` refreshes it from the fetched response.
    pub fn invalidate_channel_meta(&self, channel_id: &str) {
        let url = self.channel_url(channel_id);
        meta_cache_remove(&url);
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
        // The global set is identical for every channel/connection — the shared
        // cache serves it after the first fetch (at most once per TTL).
        fetch_cached(&self.client, GLOBAL_URL, false, |set: EmoteSet| {
            collect(set.emotes)
        })
        .await
    }

    async fn load_channel(&self, channel_id: &str) -> anyhow::Result<Vec<Emote>> {
        let url = self.channel_url(channel_id);
        let url_for_map = url.clone();
        let url_for_not_found = url.clone();
        // Cached per channel URL so a reconnect (e.g. a login flip re-joining
        // every tab) reuses the set instead of re-fetching it. A channel with no
        // 7TV account returns 404; treated as "no emotes" and clears any stale
        // EventAPI metadata previously cached for this URL.
        fetch_cached_with(
            &self.client,
            &url,
            true,
            move |user: UserResponse| {
                let user_id = user.user.map(|u| u.id).filter(|id| !id.is_empty());
                match user.emote_set {
                    Some(set) => {
                        let emote_set_id = set.id.filter(|id| !id.is_empty());
                        let emote_set_name = set.name.filter(|n| !n.is_empty());
                        let meta = (emote_set_id.is_some() || user_id.is_some()).then(|| {
                            SeventvChannelMeta {
                                emote_set_id,
                                emote_set_name,
                                user_id,
                                cache_url: url_for_map.clone(),
                            }
                        });
                        meta_cache_put(&url_for_map, meta);
                        collect(set.emotes)
                    }
                    None => {
                        let meta = user_id.map(|uid| SeventvChannelMeta {
                            emote_set_id: None,
                            emote_set_name: None,
                            user_id: Some(uid),
                            cache_url: url_for_map.clone(),
                        });
                        meta_cache_put(&url_for_map, meta);
                        Vec::new()
                    }
                }
            },
            move || {
                meta_cache_remove(&url_for_not_found);
            },
        )
        .await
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
    fn meta_cache_enforces_capacity_and_ttl() {
        let mut cache = MetaCache::new(2, Duration::from_secs(60));
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        let t2 = t0 + Duration::from_secs(2);

        cache.put("u1", Some(sample_meta("1", "u1")), t0);
        cache.put("u2", Some(sample_meta("2", "u2")), t1);
        // Inserting a 3rd entry evicts the oldest ("u1").
        cache.put("u3", Some(sample_meta("3", "u3")), t2);
        assert_eq!(cache.entries.len(), 2);
        assert!(cache.get("u1", t2).is_none());
        assert!(cache.get("u2", t2).is_some());
        assert!(cache.get("u3", t2).is_some());

        // Past TTL: entries expire and are evicted on read.
        let expired = t2 + Duration::from_secs(60);
        assert!(cache.get("u2", expired).is_none());
        assert!(cache.get("u3", expired).is_none());
        assert!(cache.entries.is_empty());
    }

    #[tokio::test]
    async fn not_found_response_clears_stale_meta_cache_entry() {
        let url = "https://7tv.io/v3/users/twitch/test-404-meta-clear";
        crate::http::invalidate_url(url);
        meta_cache_put(url, Some(sample_meta("stale", url)));
        assert!(meta_cache_get(url).is_some());

        let url_for_404 = url.to_string();
        let emotes = crate::http::fetch_single_flight_with(
            url,
            || async { Ok(crate::http::FetchOutcome::NotFound) },
            move || meta_cache_remove(&url_for_404),
        )
        .await
        .unwrap();

        assert!(emotes.is_empty());
        assert!(
            meta_cache_get(url).is_none(),
            "404 response must clear stale meta_cache entry"
        );
        crate::http::invalidate_url(url);
    }
}
