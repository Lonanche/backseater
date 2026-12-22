//! Minimal Twitch Helix REST client for moderation, emotes, broadcast tools,
//! and stream activities.
//!
//! Twitch removed `/ban`, `/timeout`, and delete from IRC (Feb 2023), so these
//! go through Helix with the logged-in user's OAuth token + client id. Each call
//! needs numeric user ids (broadcaster, moderator, target), which we resolve
//! from logins via `GET /helix/users`.

mod activities;
mod broadcast;
mod emotes;
mod moderation;

use std::collections::HashSet;
use std::future::Future;

use anyhow::{Context, anyhow};
use bks_core::BoundedMap;
use serde::Deserialize;

pub use activities::{
    fetch_active_poll, fetch_active_prediction, fetch_charity_campaign, fetch_creator_goal,
    fetch_shared_chat_session,
};
pub use broadcast::{CustomRewardRedemption, validate_commercial_length};
pub use moderation::fetch_pinned_message;

pub(super) const HELIX: &str = "https://api.twitch.tv/helix";
/// Twitch emote CDN base; `{id}/{format}/dark/2.0` is used for emote listings
/// where static vs animated varies per emote.
pub(super) const EMOTE_CDN: &str = "https://static-cdn.jtvnw.net/emoticons/v2";

/// An authenticated Helix client scoped to the logged-in moderator.
pub struct Helix {
    client: reqwest::Client,
    client_id: String,
    access_token: String,
    /// The logged-in user's id — the `moderator_id` for moderation calls.
    pub(super) moderator_id: String,
    /// Resolved login → numeric id, cached (FIFO-bounded) because ids never
    /// change and every moderation/pin action re-resolves the (fixed)
    /// broadcaster login — without this each action paid an extra `/users`
    /// round trip. Sync mutex: never held across an await.
    user_ids: std::sync::Mutex<BoundedMap<String, String>>,
}

#[derive(Deserialize)]
struct UsersResponse {
    data: Vec<HelixUser>,
}

#[derive(Default, Deserialize)]
pub(super) struct Pagination {
    #[serde(default)]
    pub(super) cursor: Option<String>,
}

#[derive(Default, Deserialize)]
pub(super) struct HelixDataResponse<T> {
    #[serde(default)]
    pub(super) data: Vec<T>,
}

/// One decoded page returned by a [`Helix::paginate_cursor`] response parser.
pub(super) struct PaginatedPage<T> {
    pub(super) items: Vec<T>,
    pub(super) cursor: Option<String>,
    pub(super) total: Option<u64>,
}

#[derive(Deserialize)]
struct HelixUser {
    id: String,
    #[serde(default)]
    login: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    profile_image_url: String,
    #[serde(default)]
    created_at: String,
}

/// Public account info for the usercard: who they are and when the account was
/// made. `created_at` is the raw RFC-3339 string Helix returns.
#[derive(Clone, Debug)]
pub struct UserInfo {
    pub id: String,
    pub login: String,
    pub display_name: String,
    pub profile_image_url: String,
    pub created_at: String,
}

/// One user connected to a channel's chat or block list.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Chatter {
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub user_login: String,
    #[serde(default, alias = "display_name")]
    pub user_name: String,
}

/// The full viewer list of a channel: every page of chatters plus Twitch's
/// total count (they match unless the list changed mid-pagination).
#[derive(Clone, Debug, Default)]
pub struct Chatters {
    pub total: u64,
    pub chatters: Vec<Chatter>,
}

const MAX_USER_ID_CACHE: usize = 4096;

impl Helix {
    pub fn new(client_id: String, access_token: String, moderator_id: String) -> Self {
        Self {
            client: crate::http::client(),
            client_id,
            access_token,
            moderator_id,
            user_ids: std::sync::Mutex::new(BoundedMap::new(MAX_USER_ID_CACHE)),
        }
    }

    /// An authed request builder — the one place the Helix auth headers live.
    pub(super) fn request(&self, method: reqwest::Method, url: String) -> reqwest::RequestBuilder {
        self.client
            .request(method, url)
            .header("Client-Id", &self.client_id)
            .bearer_auth(&self.access_token)
    }

    pub(super) fn get(&self, url: String) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::GET, url)
    }

    /// Sends a GET request and retries up to twice on HTTP 429 Too Many
    /// Requests, respecting Twitch's `Ratelimit-Reset` epoch header (capped to
    /// 10s so callers don't stall indefinitely).
    pub(super) async fn send_get_with_ratelimit_retry(
        &self,
        url: &str,
        query: &[(&str, &str)],
        what: &'static str,
    ) -> anyhow::Result<reqwest::Response> {
        const MAX_RETRIES: usize = 2;
        for attempt in 0..=MAX_RETRIES {
            let mut req = self.get(url.to_string());
            if !query.is_empty() {
                req = req.query(query);
            }
            let resp = req.send().await.context(what)?;
            if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS && attempt < MAX_RETRIES {
                let wait = ratelimit_delay(resp.headers());
                tracing::debug!("twitch helix 429 on {what}; retrying in {wait:?}");
                tokio::time::sleep(wait).await;
                continue;
            }
            return Ok(resp);
        }
        unreachable!()
    }

    /// Follows cursor-paginated Helix GET endpoints using
    /// [`Self::send_get_with_ratelimit_retry`], guarding against repeated
    /// cursors and capping at `max_pages`.
    pub(super) async fn paginate_cursor<T, F, Fut>(
        &self,
        base_url: &str,
        max_pages: usize,
        what: &'static str,
        mut parse_response: F,
    ) -> anyhow::Result<(Vec<T>, Option<u64>)>
    where
        F: FnMut(reqwest::Response) -> Fut,
        Fut: Future<Output = anyhow::Result<PaginatedPage<T>>>,
    {
        let mut items = Vec::new();
        let mut total: Option<u64> = None;
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();
        for _ in 0..max_pages {
            let mut url = base_url.to_string();
            if let Some(c) = &cursor {
                // Cursors are opaque strings; percent-encode so '+'/'/' stay intact.
                url.push_str("&after=");
                url.push_str(&bks_core::encode_url_component(c));
            }
            let resp = self.send_get_with_ratelimit_retry(&url, &[], what).await?;
            let page = parse_response(resp).await?;
            if let Some(t) = page.total {
                total.get_or_insert(t);
            }
            items.extend(page.items);
            cursor = page.cursor;
            let Some(next) = cursor.as_ref() else {
                break;
            };
            if !seen_cursors.insert(next.clone()) {
                break;
            }
        }
        Ok((items, total))
    }

    pub(super) fn post(&self, url: String) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::POST, url)
    }

    pub(super) fn put(&self, url: String) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::PUT, url)
    }

    pub(super) fn delete(&self, url: String) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::DELETE, url)
    }

    pub(super) fn patch(&self, url: String) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::PATCH, url)
    }

    /// Resolves a login to its numeric user id, cached after the first lookup
    /// (ids never change).
    pub async fn user_id(&self, login: &str) -> anyhow::Result<String> {
        let login = bks_core::channel_login(login);
        if let Some(id) = self
            .user_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&login)
        {
            return Ok(id.clone());
        }
        // `user_info` populates the cache on success.
        Ok(self.user_info(&login).await?.id)
    }

    /// Resolves a `(broadcaster, target)` login pair to ids concurrently — every
    /// moderation action needs both, and the two lookups are independent.
    pub(super) async fn resolve_pair(
        &self,
        broadcaster: &str,
        target: &str,
    ) -> anyhow::Result<(String, String)> {
        let (b, t) = tokio::join!(self.user_id(broadcaster), self.user_id(target));
        Ok((b?, t?))
    }

    /// The logged-in user's own id (the `user_id`/`moderator_id` every call
    /// acts as).
    pub fn own_user_id(&self) -> &str {
        &self.moderator_id
    }

    /// Fetches public account info (id, display name, avatar, creation date) for
    /// the usercard. Works with the logged-in user's token (no extra scope).
    pub async fn user_info(&self, login: &str) -> anyhow::Result<UserInfo> {
        let login = bks_core::channel_login(login);
        let resp: UsersResponse = self
            .send_get_with_ratelimit_retry(
                &format!("{HELIX}/users"),
                &[("login", login.as_str())],
                "looking up user",
            )
            .await?
            .error_for_status()?
            .json()
            .await?;
        let info = resp
            .data
            .into_iter()
            .next()
            .map(|u| UserInfo {
                id: u.id,
                login: u.login,
                display_name: u.display_name,
                profile_image_url: u.profile_image_url,
                created_at: u.created_at,
            })
            .ok_or_else(|| anyhow!("no such user '{login}'"))?;
        self.user_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(login, info.id.clone());
        Ok(info)
    }

    /// Batch-fetches public user profiles for up to 100 numeric ids per request
    /// (`GET /helix/users?id=...`).
    pub async fn users_by_ids(&self, ids: &[String]) -> anyhow::Result<Vec<UserInfo>> {
        let mut out = Vec::new();
        for chunk in ids.chunks(100) {
            let query: Vec<(&str, &str)> = chunk.iter().map(|id| ("id", id.as_str())).collect();
            if query.is_empty() {
                continue;
            }
            let resp: UsersResponse = self
                .send_get_with_ratelimit_retry(
                    &format!("{HELIX}/users"),
                    &query,
                    "fetching users by id",
                )
                .await?
                .error_for_status()?
                .json()
                .await?;
            for u in resp.data {
                out.push(UserInfo {
                    id: u.id,
                    login: u.login,
                    display_name: u.display_name,
                    profile_image_url: u.profile_image_url,
                    created_at: u.created_at,
                });
            }
        }
        Ok(out)
    }
}

/// Standard Twitch chat name colors (canonical Helix snake_case name + RGB).
pub const TWITCH_CHAT_COLORS: &[(&str, u32)] = &[
    ("blue", 0x0000FF),
    ("blue_violet", 0x8A2BE2),
    ("cadet_blue", 0x5F9EA0),
    ("chocolate", 0xD2691E),
    ("coral", 0xFF7F50),
    ("dodger_blue", 0x1E90FF),
    ("firebrick", 0xB22222),
    ("golden_rod", 0xDAA520),
    ("green", 0x008000),
    ("hot_pink", 0xFF69B4),
    ("orange_red", 0xFF4500),
    ("red", 0xFF0000),
    ("sea_green", 0x2E8B57),
    ("spring_green", 0x00FF7F),
    ("yellow_green", 0x9ACD32),
];

/// Validates and canonicalizes a Twitch `/color` argument into either a
/// standard Helix snake_case color name or `#RRGGBB` (Turbo/Prime).
pub fn normalize_chat_color(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if let Some(hex) = trimmed.strip_prefix('#') {
        if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(format!("#{}", hex.to_ascii_uppercase()));
        }
        return Err("hex colors must use #RRGGBB format".to_string());
    }
    let key: String = trimmed
        .chars()
        .filter(|c| *c != '_' && *c != ' ')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if let Some((canonical, _)) = TWITCH_CHAT_COLORS.iter().find(|(name, _)| {
        let mut norm = name.chars().filter(|c| *c != '_');
        let mut input_chars = key.chars();
        loop {
            match (norm.next(), input_chars.next()) {
                (Some(a), Some(b)) if a == b => {}
                (None, None) => break true,
                _ => break false,
            }
        }
    }) {
        return Ok((*canonical).to_string());
    }
    Err("use a standard Twitch color (e.g. blue, dodger_blue) or #RRGGBB (Turbo/Prime)".to_string())
}

/// Turns a non-2xx Helix response into an error carrying its body (Helix puts a
/// useful `message` field there), so failures aren't just "400 Bad Request".
pub(super) async fn ensure_ok(resp: reqwest::Response, action: &str) -> anyhow::Result<()> {
    if resp.status().is_success() {
        return Ok(());
    }
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    Err(anyhow!("{action} failed ({status}): {body}"))
}

fn ratelimit_delay(headers: &reqwest::header::HeaderMap) -> std::time::Duration {
    let default = std::time::Duration::from_secs(2);
    let Some(reset) = headers
        .get("ratelimit-reset")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
    else {
        return default;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    std::time::Duration::from_secs(reset.saturating_sub(now).clamp(1, 10))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_chat_color_accepts_names_aliases_and_hex() {
        assert_eq!(normalize_chat_color("blue").as_deref(), Ok("blue"));
        assert_eq!(
            normalize_chat_color("BlueViolet").as_deref(),
            Ok("blue_violet")
        );
        assert_eq!(
            normalize_chat_color("goldenrod").as_deref(),
            Ok("golden_rod")
        );
        assert_eq!(
            normalize_chat_color("golden_rod").as_deref(),
            Ok("golden_rod")
        );
        assert_eq!(
            normalize_chat_color("dodger_blue").as_deref(),
            Ok("dodger_blue")
        );
        assert_eq!(normalize_chat_color("#9146ff").as_deref(), Ok("#9146FF"));
        assert!(normalize_chat_color("#fff").is_err());
        assert!(normalize_chat_color("chartreuse").is_err());
    }
}
