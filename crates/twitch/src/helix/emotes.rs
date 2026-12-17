//! Helix emote listings and app-wide coalesced caches.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use bks_core::{BoundedMap, Emote};
use serde::Deserialize;
use tokio::sync::Mutex;

use super::{EMOTE_CDN, HELIX, Helix, PaginatedPage, Pagination};

#[derive(Deserialize)]
struct UserEmotesResponse {
    data: Vec<HelixUserEmote>,
    #[serde(default)]
    pagination: Pagination,
}

#[derive(Deserialize)]
struct HelixUserEmote {
    id: String,
    name: String,
    /// Available render formats (`"static"`, `"animated"`); used to pick the
    /// CDN path and flag the emote as animated.
    #[serde(default)]
    format: Vec<String>,
}

impl Helix {
    /// Fetches the emotes the logged-in user can use (channel subs, follower
    /// emotes, global Twitch emotes, ...), following pagination. Each becomes a
    /// renderable [`Emote`] with a CDN url; animated ones are flagged so the
    /// picker (and rendering) can pick the right variant. Passing the viewed
    /// channel's `broadcaster_id` guarantees that channel's follower emotes are
    /// included (Twitch only promises them with the param).
    pub async fn user_emotes(&self, broadcaster_id: Option<&str>) -> anyhow::Result<Vec<Emote>> {
        let mut url = format!("{HELIX}/chat/emotes/user?user_id={}", self.moderator_id);
        if let Some(b) = broadcaster_id {
            url.push_str(&format!("&broadcaster_id={b}"));
        }
        self.emote_pages(&url, "listing user emotes").await
    }

    /// The logged-in user's *global* personal emote set (`user_emotes(None)` —
    /// no `broadcaster_id`), fetched **once per app** and shared across every
    /// tab. This listing is identical for every tab (it's the account's own
    /// usable emotes, independent of the viewed channel) and paginates over many
    /// pages for an emote-rich account — one fetch per tab at launch bursts
    /// hundreds of Helix calls → 429. The cache is keyed by the logged-in
    /// `user_id`; a per-key `tokio::Mutex` coalesces the launch burst onto a
    /// single fetch (later tabs await the same result rather than racing their
    /// own). A failed fetch is not cached, so it retries on the next open.
    pub async fn personal_user_emotes(&self) -> anyhow::Result<Arc<Vec<Emote>>> {
        type Cache = Mutex<HashMap<String, Arc<Mutex<Option<Arc<Vec<Emote>>>>>>>;
        static CACHE: OnceLock<Cache> = OnceLock::new();

        let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let entry = {
            let mut map = cache.lock().await;
            map.entry(self.moderator_id.clone())
                .or_insert_with(|| Arc::new(Mutex::new(None)))
                .clone()
        };

        let mut guard = entry.lock().await;
        if let Some(cached) = guard.as_ref() {
            return Ok(cached.clone());
        }
        let emotes = Arc::new(self.user_emotes(None).await?);
        *guard = Some(emotes.clone());
        Ok(emotes)
    }

    /// Cached, in-flight-coalesced variant of `user_emotes(Some(broadcaster_id))`
    /// so opening/switching Twitch tabs does not re-paginate every personal
    /// emote for the same channel within a 10-minute window.
    pub async fn channel_user_emotes(
        &self,
        broadcaster_id: &str,
    ) -> anyhow::Result<Arc<Vec<Emote>>> {
        const TTL: Duration = Duration::from_secs(600);
        const MAX_ENTRIES: usize = 64;
        type Slot = Arc<Mutex<Option<(Instant, Arc<Vec<Emote>>)>>>;
        static CACHE: OnceLock<Mutex<BoundedMap<(String, String), Slot>>> = OnceLock::new();

        let cache = CACHE.get_or_init(|| Mutex::new(BoundedMap::new(MAX_ENTRIES)));
        let key = (self.moderator_id.clone(), broadcaster_id.to_string());
        let entry = {
            let mut map = cache.lock().await;
            if let Some(slot) = map.get(&key) {
                slot.clone()
            } else {
                let slot = Arc::new(Mutex::new(None));
                map.insert(key, Arc::clone(&slot));
                slot
            }
        };

        let mut guard = entry.lock().await;
        if let Some((at, cached)) = guard.as_ref()
            && at.elapsed() < TTL
        {
            return Ok(cached.clone());
        }
        let emotes = Arc::new(self.user_emotes(Some(broadcaster_id)).await?);
        *guard = Some((Instant::now(), emotes.clone()));
        Ok(emotes)
    }

    /// Fetches a channel's own emote set (sub tiers, follower, bits) by numeric
    /// `broadcaster_id`, following pagination. Unlike [`user_emotes`](Self::user_emotes)
    /// this is not scoped to what the caller can *use* — it lists the channel's
    /// emotes regardless of subscription, so the picker can show them like Twitch
    /// web does (locked or not).
    pub async fn channel_emotes(&self, broadcaster_id: &str) -> anyhow::Result<Vec<Emote>> {
        let url = format!("{HELIX}/chat/emotes?broadcaster_id={broadcaster_id}");
        self.emote_pages(&url, "listing channel emotes").await
    }

    /// Follows a paginated Helix emote listing (`base_url` already carries its
    /// query string) and maps every page's entries to renderable [`Emote`]s.
    async fn emote_pages(&self, base_url: &str, what: &'static str) -> anyhow::Result<Vec<Emote>> {
        const MAX_EMOTE_PAGES: usize = 100;
        let (raw, _) = self
            .paginate_cursor(base_url, MAX_EMOTE_PAGES, what, |resp| async move {
                let page: UserEmotesResponse = resp.error_for_status()?.json().await?;
                Ok(PaginatedPage {
                    items: page.data,
                    cursor: page.pagination.cursor,
                    total: None,
                })
            })
            .await?;
        let emotes = raw
            .into_iter()
            .map(|e| {
                let animated = e.format.iter().any(|f| f == "animated");
                let kind = if animated { "animated" } else { "static" };
                Emote {
                    url: format!("{EMOTE_CDN}/{}/{kind}/dark/2.0", e.id),
                    id: e.id,
                    name: e.name,
                    animated,
                    tooltip: bks_core::EmoteTooltip::provider("Twitch"),
                }
            })
            .collect();
        Ok(emotes)
    }
}
