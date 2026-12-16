//! Minimal Twitch Helix REST client for moderation.
//!
//! Twitch removed `/ban`, `/timeout`, and delete from IRC (Feb 2023), so these
//! go through Helix with the logged-in user's OAuth token + client id. Each call
//! needs numeric user ids (broadcaster, moderator, target), which we resolve
//! from logins via `GET /helix/users`.

use std::collections::HashMap;

use anyhow::{Context, anyhow};
use bks_core::Emote;
use serde::Deserialize;

const HELIX: &str = "https://api.twitch.tv/helix";
/// Twitch emote CDN template; `{id}` is the emote id. Matches the size used for
/// native emotes elsewhere (dark theme, 2x).
pub(crate) const EMOTE_CDN: &str = "https://static-cdn.jtvnw.net/emoticons/v2";

/// An authenticated Helix client scoped to the logged-in moderator.
pub struct Helix {
    client: reqwest::Client,
    client_id: String,
    access_token: String,
    /// The logged-in user's id — the `moderator_id` for moderation calls.
    moderator_id: String,
    /// Resolved login → numeric id, cached because ids never change and every
    /// moderation/pin action re-resolves the (fixed) broadcaster login — without
    /// this each action paid an extra `/users` round trip. Sync mutex: never
    /// held across an await.
    user_ids: std::sync::Mutex<HashMap<String, String>>,
}

#[derive(Deserialize)]
struct UsersResponse {
    data: Vec<HelixUser>,
}

#[derive(Deserialize)]
struct UserEmotesResponse {
    data: Vec<HelixUserEmote>,
    #[serde(default)]
    pagination: Pagination,
}

#[derive(Default, Deserialize)]
struct Pagination {
    #[serde(default)]
    cursor: Option<String>,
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

impl Helix {
    pub fn new(client_id: String, access_token: String, moderator_id: String) -> Self {
        Self {
            client: crate::http::client(),
            client_id,
            access_token,
            moderator_id,
            user_ids: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// An authed request builder — the one place the Helix auth headers live.
    fn request(&self, method: reqwest::Method, url: String) -> reqwest::RequestBuilder {
        self.client
            .request(method, url)
            .header("Client-Id", &self.client_id)
            .bearer_auth(&self.access_token)
    }

    fn get(&self, url: String) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::GET, url)
    }

    /// Sends a GET request (without query args) and retries up to twice on
    /// HTTP 429 Too Many Requests, respecting Twitch's `Ratelimit-Reset` epoch
    /// header (capped to 10s so callers don't stall indefinitely).
    async fn send_get_with_ratelimit_retry(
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

    fn post(&self, url: String) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::POST, url)
    }

    fn put(&self, url: String) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::PUT, url)
    }

    fn delete(&self, url: String) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::DELETE, url)
    }

    fn patch(&self, url: String) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::PATCH, url)
    }

    /// Resolves a login to its numeric user id, cached after the first lookup
    /// (ids never change).
    pub async fn user_id(&self, login: &str) -> anyhow::Result<String> {
        let login = bks_core::channel_login(login);
        if let Some(id) = self.user_ids.lock().unwrap().get(&login) {
            return Ok(id.clone());
        }
        // `user_info` populates the cache on success.
        Ok(self.user_info(&login).await?.id)
    }

    /// Resolves a `(broadcaster, target)` login pair to ids concurrently — every
    /// moderation action needs both, and the two lookups are independent.
    async fn resolve_pair(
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
        self.user_ids.lock().unwrap().insert(login, info.id.clone());
        Ok(info)
    }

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
        self.emote_pages(url, "listing user emotes").await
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
    pub async fn personal_user_emotes(&self) -> anyhow::Result<std::sync::Arc<Vec<Emote>>> {
        use std::collections::HashMap;
        use std::sync::{Arc, OnceLock};
        use tokio::sync::Mutex;

        // Per-user entry: the shared fetch lock guards both the in-flight fetch
        // and the cached result, so concurrent callers coalesce onto one request.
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
    ) -> anyhow::Result<std::sync::Arc<Vec<Emote>>> {
        use std::collections::{HashMap, VecDeque};
        use std::sync::{Arc, OnceLock};
        use std::time::{Duration, Instant};
        use tokio::sync::Mutex;

        const TTL: Duration = Duration::from_secs(600);
        const MAX_ENTRIES: usize = 64;
        type Slot = Arc<Mutex<Option<(Instant, Arc<Vec<Emote>>)>>>;
        struct ChannelUserCache {
            entries: HashMap<(String, String), Slot>,
            order: VecDeque<(String, String)>,
        }
        static CACHE: OnceLock<Mutex<ChannelUserCache>> = OnceLock::new();

        let cache = CACHE.get_or_init(|| {
            Mutex::new(ChannelUserCache {
                entries: HashMap::new(),
                order: VecDeque::new(),
            })
        });
        let key = (self.moderator_id.clone(), broadcaster_id.to_string());
        let entry = {
            let mut map = cache.lock().await;
            if let Some(slot) = map.entries.get(&key) {
                slot.clone()
            } else {
                while map.entries.len() >= MAX_ENTRIES {
                    if let Some(old) = map.order.pop_front() {
                        map.entries.remove(&old);
                    } else {
                        break;
                    }
                }
                let slot = Arc::new(Mutex::new(None));
                map.entries.insert(key.clone(), slot.clone());
                map.order.push_back(key);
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
    /// web does (locked or not). Shares the `HelixUserEmote` shape (`GET
    /// /chat/emotes` returns the same fields).
    pub async fn channel_emotes(&self, broadcaster_id: &str) -> anyhow::Result<Vec<Emote>> {
        self.emote_pages(
            format!("{HELIX}/chat/emotes?broadcaster_id={broadcaster_id}"),
            "listing channel emotes",
        )
        .await
    }

    /// Follows a paginated Helix emote listing (`base_url` already carries its
    /// query string) and maps every page's entries to renderable [`Emote`]s —
    /// the shared body of [`user_emotes`](Self::user_emotes) and
    /// [`channel_emotes`](Self::channel_emotes), which return the same shape.
    async fn emote_pages(
        &self,
        base_url: String,
        what: &'static str,
    ) -> anyhow::Result<Vec<Emote>> {
        const MAX_EMOTE_PAGES: usize = 100;
        let mut emotes = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = std::collections::HashSet::new();
        for _ in 0..MAX_EMOTE_PAGES {
            let mut url = base_url.clone();
            if let Some(c) = &cursor {
                // The cursor is an opaque string; percent-encode it so a '+' or
                // '/' inside it can't be mangled in the query.
                url.push_str(&format!("&after={}", bks_core::encode_url_component(c)));
            }
            let resp: UserEmotesResponse = self
                .send_get_with_ratelimit_retry(&url, &[], what)
                .await?
                .error_for_status()?
                .json()
                .await?;
            for e in resp.data {
                let animated = e.format.iter().any(|f| f == "animated");
                let kind = if animated { "animated" } else { "static" };
                emotes.push(Emote {
                    url: format!("{EMOTE_CDN}/{}/{kind}/dark/2.0", e.id),
                    id: e.id,
                    name: e.name,
                    animated,
                    tooltip: bks_core::EmoteTooltip::provider("Twitch"),
                });
            }
            cursor = resp.pagination.cursor;
            let Some(next) = cursor.as_ref() else {
                break;
            };
            if !seen_cursors.insert(next.clone()) {
                break;
            }
        }
        Ok(emotes)
    }

    /// Bans (`duration` = `None`) or times out (`Some(secs)`) `target` in
    /// `broadcaster`. Both are logins, resolved to ids here.
    pub async fn ban(
        &self,
        broadcaster: &str,
        target: &str,
        duration: Option<u32>,
        reason: Option<&str>,
    ) -> anyhow::Result<()> {
        let (broadcaster_id, target_id) = self.resolve_pair(broadcaster, target).await?;

        let mut data = HashMap::new();
        data.insert("user_id", serde_json::Value::String(target_id));
        if let Some(secs) = duration {
            data.insert("duration", serde_json::Value::from(secs));
        }
        if let Some(reason) = reason {
            data.insert("reason", serde_json::Value::String(reason.to_string()));
        }
        let body = serde_json::json!({ "data": data });

        let url = format!(
            "{HELIX}/moderation/bans?broadcaster_id={broadcaster_id}&moderator_id={}",
            self.moderator_id
        );
        let resp = self
            .post(url)
            .json(&body)
            .send()
            .await
            .context("ban request")?;
        ensure_ok(resp, "ban").await
    }

    /// Unbans (or removes a timeout for) `target` in `broadcaster`. Both are
    /// logins, resolved to ids here.
    pub async fn unban(&self, broadcaster: &str, target: &str) -> anyhow::Result<()> {
        let (broadcaster_id, target_id) = self.resolve_pair(broadcaster, target).await?;
        let url = format!(
            "{HELIX}/moderation/bans?broadcaster_id={broadcaster_id}\
             &moderator_id={}&user_id={target_id}",
            self.moderator_id
        );
        let resp = self.delete(url).send().await.context("unban request")?;
        ensure_ok(resp, "unban").await
    }

    /// Grants moderator to `target` in `broadcaster` (broadcaster token only —
    /// only the channel owner can add/remove mods, so this 401/403s for a regular
    /// mod, surfaced as the error body). Both args are logins, resolved to ids.
    pub async fn add_moderator(&self, broadcaster: &str, target: &str) -> anyhow::Result<()> {
        self.set_role(
            "moderation/moderators",
            true,
            broadcaster,
            target,
            "add mod",
        )
        .await
    }

    /// Revokes moderator from `target` in `broadcaster` (broadcaster token only).
    pub async fn remove_moderator(&self, broadcaster: &str, target: &str) -> anyhow::Result<()> {
        self.set_role(
            "moderation/moderators",
            false,
            broadcaster,
            target,
            "remove mod",
        )
        .await
    }

    /// Grants VIP to `target` in `broadcaster` (broadcaster token only).
    pub async fn add_vip(&self, broadcaster: &str, target: &str) -> anyhow::Result<()> {
        self.set_role("channels/vips", true, broadcaster, target, "add VIP")
            .await
    }

    /// Revokes VIP from `target` in `broadcaster` (broadcaster token only).
    pub async fn remove_vip(&self, broadcaster: &str, target: &str) -> anyhow::Result<()> {
        self.set_role("channels/vips", false, broadcaster, target, "remove VIP")
            .await
    }

    /// Lists `broadcaster`'s channel moderators (`channel:manage:moderators`).
    /// Twitch requires `broadcaster_id` to match the logged-in token user.
    pub async fn moderators(&self, broadcaster: &str) -> anyhow::Result<Vec<Chatter>> {
        self.role_members("moderation/moderators", broadcaster, "moderators")
            .await
    }

    /// Lists `broadcaster`'s channel VIPs (`channel:manage:vips`). Twitch
    /// requires `broadcaster_id` to match the logged-in token user.
    pub async fn vips(&self, broadcaster: &str) -> anyhow::Result<Vec<Chatter>> {
        self.role_members("channels/vips", broadcaster, "VIPs")
            .await
    }

    async fn role_members(
        &self,
        endpoint: &str,
        broadcaster: &str,
        label: &str,
    ) -> anyhow::Result<Vec<Chatter>> {
        const MAX_ROLE_PAGES: usize = 50;
        let broadcaster_id = self.user_id(broadcaster).await?;
        if broadcaster_id != self.moderator_id {
            anyhow::bail!("Twitch only lets the broadcaster list channel {label}");
        }
        let mut members = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = std::collections::HashSet::new();
        for _ in 0..MAX_ROLE_PAGES {
            let mut url = format!("{HELIX}/{endpoint}?broadcaster_id={broadcaster_id}&first=100");
            if let Some(c) = &cursor {
                url.push_str("&after=");
                url.push_str(&bks_core::encode_url_component(c));
            }
            let resp = self
                .send_get_with_ratelimit_retry(&url, &[], "listing channel roles")
                .await?;
            let status = resp.status();
            if status == reqwest::StatusCode::FORBIDDEN {
                anyhow::bail!("Twitch only lets the broadcaster list channel {label}");
            }
            if status == reqwest::StatusCode::UNAUTHORIZED {
                anyhow::bail!(
                    "Twitch rejected the request (401) — log in again with Broadcaster \
                     permissions (Settings → Account → Permissions)"
                );
            }
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                anyhow::bail!("listing {label} failed ({status}): {body}");
            }
            let page: RoleMembersResponse = resp.json().await?;
            members.extend(page.data);
            cursor = page.pagination.cursor;
            let Some(next) = cursor.as_ref() else {
                break;
            };
            if !seen_cursors.insert(next.clone()) {
                break;
            }
        }
        Ok(members)
    }

    /// Grants (`POST`) or revokes (`DELETE`) a role at `endpoint` (moderators /
    /// VIPs share the same query shape) — the body of the four role methods.
    async fn set_role(
        &self,
        endpoint: &str,
        grant: bool,
        broadcaster: &str,
        target: &str,
        action: &str,
    ) -> anyhow::Result<()> {
        let (broadcaster_id, target_id) = self.resolve_pair(broadcaster, target).await?;
        let url = format!("{HELIX}/{endpoint}?broadcaster_id={broadcaster_id}&user_id={target_id}");
        let method = if grant {
            reqwest::Method::POST
        } else {
            reqwest::Method::DELETE
        };
        let resp = self
            .request(method, url)
            .send()
            .await
            .with_context(|| format!("{action} request"))?;
        ensure_ok(resp, action).await
    }

    /// Allows or denies a message AutoMod is holding for review. `message_id`
    /// comes from the EventSub `automod.message.hold` notification; the caller
    /// must moderate the channel it was held in (`moderator:manage:automod`).
    pub async fn manage_automod_message(
        &self,
        message_id: &str,
        allow: bool,
    ) -> anyhow::Result<()> {
        let body = serde_json::json!({
            "user_id": self.moderator_id,
            "msg_id": message_id,
            "action": if allow { "ALLOW" } else { "DENY" },
        });
        let url = format!("{HELIX}/moderation/automod/message");
        let resp = self
            .post(url)
            .json(&body)
            .send()
            .await
            .context("automod request")?;
        ensure_ok(
            resp,
            if allow {
                "automod allow"
            } else {
                "automod deny"
            },
        )
        .await
    }

    /// Sends `text` to `broadcaster`'s chat as the logged-in user via Helix
    /// (`user:write:chat`), returning the new message's id — the send path for
    /// `/pin`, which needs the real id to pin (IRC gives a sent message no id;
    /// the message still arrives in chat through the read connection as a
    /// normal PRIVMSG).
    pub async fn send_message(&self, broadcaster: &str, text: &str) -> anyhow::Result<String> {
        let broadcaster_id = self.user_id(broadcaster).await?;
        let body = serde_json::json!({
            "broadcaster_id": broadcaster_id,
            "sender_id": self.moderator_id,
            "message": text,
        });
        let url = format!("{HELIX}/chat/messages");
        let resp = self
            .post(url)
            .json(&body)
            .send()
            .await
            .context("send request")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("send failed ({status}): {body}");
        }
        let resp: SendMessageResponse = resp.json().await.context("send response")?;
        let sent = resp
            .data
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("send returned no message"))?;
        if !sent.is_sent {
            let reason = sent
                .drop_reason
                .map(|r| r.message)
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "message dropped".into());
            anyhow::bail!("{reason}");
        }
        Ok(sent.message_id)
    }

    /// Pins the message with `message_id` in `broadcaster`'s chat for
    /// `duration_secs` (Twitch clamps to 30–1800; `None` pins until the stream
    /// ends). One mod pin is active per channel — pinning replaces the current one.
    pub async fn pin_message(
        &self,
        broadcaster: &str,
        message_id: &str,
        duration_secs: Option<u32>,
    ) -> anyhow::Result<()> {
        let broadcaster_id = self.user_id(broadcaster).await?;
        let encoded_id = bks_core::encode_url_component(message_id);
        let mut url = format!(
            "{HELIX}/chat/pins?broadcaster_id={broadcaster_id}\
             &moderator_id={}&message_id={encoded_id}",
            self.moderator_id
        );
        if let Some(secs) = duration_secs {
            url.push_str(&format!("&duration_seconds={secs}"));
        }
        let resp = self.put(url).send().await.context("pin request")?;
        ensure_ok(resp, "pin").await
    }

    /// Unpins the pinned message with `message_id` in `broadcaster`'s chat.
    pub async fn unpin_message(&self, broadcaster: &str, message_id: &str) -> anyhow::Result<()> {
        let broadcaster_id = self.user_id(broadcaster).await?;
        let encoded_id = bks_core::encode_url_component(message_id);
        let url = format!(
            "{HELIX}/chat/pins?broadcaster_id={broadcaster_id}\
             &moderator_id={}&message_id={encoded_id}",
            self.moderator_id
        );
        let resp = self.delete(url).send().await.context("unpin request")?;
        ensure_ok(resp, "unpin").await
    }

    /// The channel's currently pinned message, if any — used to seed the pinned
    /// banner on join. Requires the caller to moderate `broadcaster_id`'s channel
    /// (`moderator:manage:chat_messages` covers the read); a 403 just means "not
    /// a mod there", which callers treat as "no seed".
    pub async fn pinned_message(&self, broadcaster_id: &str) -> anyhow::Result<Option<PinnedChat>> {
        let url = format!(
            "{HELIX}/chat/pins?broadcaster_id={broadcaster_id}&moderator_id={}",
            self.moderator_id
        );
        let resp = self
            .get(url)
            .send()
            .await
            .context("pinned-message lookup")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("pinned-message lookup failed ({status}): {body}");
        }
        let resp: PinsResponse = resp.json().await?;
        Ok(resp.data.into_iter().next())
    }

    /// The users currently connected to `broadcaster`'s chat, via
    /// `GET /chat/chatters` (paginated, 1000 per page). Twitch only exposes this
    /// to the broadcaster and their moderators (`moderator:read:chatters`) — the
    /// anonymous list the website shows rides its browser-integrity-gated GQL,
    /// which third-party clients can't use. Common failures are rephrased: a 403
    /// means "not a mod there", a 401 usually means a token from before the
    /// chatters scope was requested.
    pub async fn chatters(&self, broadcaster: &str) -> anyhow::Result<Chatters> {
        let broadcaster_id = self.user_id(broadcaster).await?;
        let mut chatters = Vec::new();
        let mut total: Option<u64> = None;
        let mut cursor: Option<String> = None;
        const MAX_CHATTER_PAGES: usize = 50;
        let mut seen_cursors = std::collections::HashSet::new();
        for _ in 0..MAX_CHATTER_PAGES {
            let mut url = format!(
                "{HELIX}/chat/chatters?broadcaster_id={broadcaster_id}\
                 &moderator_id={}&first=1000",
                self.moderator_id
            );
            if let Some(c) = &cursor {
                url.push_str("&after=");
                url.push_str(&bks_core::encode_url_component(c));
            }
            let resp = self.get(url).send().await.context("chatters request")?;
            let status = resp.status();
            if status == reqwest::StatusCode::FORBIDDEN {
                anyhow::bail!(
                    "Twitch only shows the viewer list to the broadcaster and \
                     moderators of the channel"
                );
            }
            if status == reqwest::StatusCode::UNAUTHORIZED {
                anyhow::bail!(
                    "Twitch rejected the request (401) — your login didn't grant \
                     the viewer list; log in again with at least Basic moderation \
                     (Settings → Account → Permissions)"
                );
            }
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                anyhow::bail!("chatters lookup failed ({status}): {body}");
            }
            let page: ChattersResponse = resp.json().await?;
            total.get_or_insert(page.total);
            chatters.extend(page.data);
            cursor = page.pagination.cursor;
            let Some(next) = cursor.as_ref() else {
                break;
            };
            if !seen_cursors.insert(next.clone()) {
                break;
            }
        }
        Ok(Chatters {
            total: total.unwrap_or(chatters.len() as u64),
            chatters,
        })
    }

    /// Deletes a single message by id in `broadcaster`.
    pub async fn delete_message(&self, broadcaster: &str, message_id: &str) -> anyhow::Result<()> {
        let broadcaster_id = self.user_id(broadcaster).await?;
        let encoded_id = bks_core::encode_url_component(message_id);
        let url = format!(
            "{HELIX}/moderation/chat?broadcaster_id={broadcaster_id}\
             &moderator_id={}&message_id={encoded_id}",
            self.moderator_id
        );
        let resp = self.delete(url).send().await.context("delete request")?;
        ensure_ok(resp, "delete").await
    }

    /// Clears `broadcaster`'s entire chat (the same endpoint as
    /// [`delete_message`](Self::delete_message), minus the message id).
    pub async fn clear_chat(&self, broadcaster: &str) -> anyhow::Result<()> {
        let broadcaster_id = self.user_id(broadcaster).await?;
        let url = format!(
            "{HELIX}/moderation/chat?broadcaster_id={broadcaster_id}&moderator_id={}",
            self.moderator_id
        );
        let resp = self.delete(url).send().await.context("clear request")?;
        ensure_ok(resp, "clear").await
    }

    /// Posts an announcement in `broadcaster`'s chat. `color` is one of
    /// blue/green/orange/purple (`None` = the channel's accent color). Needs
    /// `moderator:manage:announcements`.
    pub async fn announce(
        &self,
        broadcaster: &str,
        message: &str,
        color: Option<&str>,
    ) -> anyhow::Result<()> {
        let broadcaster_id = self.user_id(broadcaster).await?;
        let mut body = serde_json::json!({ "message": message });
        if let Some(color) = color {
            body["color"] = serde_json::Value::String(color.to_string());
        }
        let url = format!(
            "{HELIX}/chat/announcements?broadcaster_id={broadcaster_id}&moderator_id={}",
            self.moderator_id
        );
        let resp = self
            .post(url)
            .json(&body)
            .send()
            .await
            .context("announce request")?;
        ensure_ok(resp, "announce").await
    }

    /// Warns `target` in `broadcaster`'s chat with `reason` — the user must
    /// acknowledge it before chatting again. Needs `moderator:manage:warnings`.
    pub async fn warn(&self, broadcaster: &str, target: &str, reason: &str) -> anyhow::Result<()> {
        let (broadcaster_id, target_id) = self.resolve_pair(broadcaster, target).await?;
        let body = serde_json::json!({ "data": { "user_id": target_id, "reason": reason } });
        let url = format!(
            "{HELIX}/moderation/warnings?broadcaster_id={broadcaster_id}&moderator_id={}",
            self.moderator_id
        );
        let resp = self
            .post(url)
            .json(&body)
            .send()
            .await
            .context("warn request")?;
        ensure_ok(resp, "warn").await
    }

    /// Marks `target` as a suspicious user in `broadcaster`'s chat — restricted
    /// (messages withheld from chat, delivered to mods for review) or merely
    /// monitored. Needs `moderator:manage:suspicious_users`.
    pub async fn add_suspicious_user(
        &self,
        broadcaster: &str,
        target: &str,
        restricted: bool,
    ) -> anyhow::Result<()> {
        let (broadcaster_id, target_id) = self.resolve_pair(broadcaster, target).await?;
        let status = if restricted {
            "RESTRICTED"
        } else {
            "ACTIVE_MONITORING"
        };
        let body = serde_json::json!({ "user_id": target_id, "status": status });
        let url = format!(
            "{HELIX}/moderation/suspicious_users?broadcaster_id={broadcaster_id}&moderator_id={}",
            self.moderator_id
        );
        let resp = self
            .post(url)
            .json(&body)
            .send()
            .await
            .context("suspicious-user request")?;
        ensure_ok(resp, "suspicious user").await
    }

    /// Removes `target`'s suspicious-user treatment in `broadcaster`'s chat.
    /// Needs `moderator:manage:suspicious_users`.
    pub async fn remove_suspicious_user(
        &self,
        broadcaster: &str,
        target: &str,
    ) -> anyhow::Result<()> {
        let (broadcaster_id, target_id) = self.resolve_pair(broadcaster, target).await?;
        let url = format!(
            "{HELIX}/moderation/suspicious_users?broadcaster_id={broadcaster_id}\
             &moderator_id={}&user_id={target_id}",
            self.moderator_id
        );
        let resp = self
            .delete(url)
            .send()
            .await
            .context("suspicious-user request")?;
        ensure_ok(resp, "suspicious user").await
    }

    /// Patches `broadcaster`'s chat settings with the given (partial) `settings`
    /// body — only the fields present change. Needs
    /// `moderator:manage:chat_settings`. The typed toggles live on
    /// [`crate::TwitchActions`].
    pub async fn update_chat_settings(
        &self,
        broadcaster: &str,
        settings: serde_json::Value,
    ) -> anyhow::Result<()> {
        let broadcaster_id = self.user_id(broadcaster).await?;
        let url = format!(
            "{HELIX}/chat/settings?broadcaster_id={broadcaster_id}&moderator_id={}",
            self.moderator_id
        );
        let resp = self
            .patch(url)
            .json(&settings)
            .send()
            .await
            .context("chat-settings request")?;
        ensure_ok(resp, "chat settings").await
    }

    /// Sends an official shoutout for `target` in `broadcaster`'s chat. Needs
    /// `moderator:manage:shoutouts`; Twitch rate-limits these (surfaced as the
    /// error body).
    pub async fn shoutout(&self, broadcaster: &str, target: &str) -> anyhow::Result<()> {
        let (broadcaster_id, target_id) = self.resolve_pair(broadcaster, target).await?;
        let url = format!(
            "{HELIX}/chat/shoutouts?from_broadcaster_id={broadcaster_id}\
             &to_broadcaster_id={target_id}&moderator_id={}",
            self.moderator_id
        );
        let resp = self.post(url).send().await.context("shoutout request")?;
        ensure_ok(resp, "shoutout").await
    }

    /// Starts a raid from `broadcaster` to `target` (broadcaster token only —
    /// `channel:manage:raids`).
    pub async fn raid(&self, broadcaster: &str, target: &str) -> anyhow::Result<()> {
        let (broadcaster_id, target_id) = self.resolve_pair(broadcaster, target).await?;
        let url = format!(
            "{HELIX}/raids?from_broadcaster_id={broadcaster_id}&to_broadcaster_id={target_id}"
        );
        let resp = self.post(url).send().await.context("raid request")?;
        ensure_ok(resp, "raid").await
    }

    /// Cancels `broadcaster`'s pending raid (broadcaster token only).
    pub async fn cancel_raid(&self, broadcaster: &str) -> anyhow::Result<()> {
        let broadcaster_id = self.user_id(broadcaster).await?;
        let url = format!("{HELIX}/raids?broadcaster_id={broadcaster_id}");
        let resp = self.delete(url).send().await.context("unraid request")?;
        ensure_ok(resp, "unraid").await
    }

    /// Updates the logged-in user's Twitch chat name color (`PUT /chat/color`).
    /// Named colors work for all accounts; `#RRGGBB` requires Turbo/Prime.
    pub async fn update_chat_color(&self, color: &str) -> anyhow::Result<()> {
        let normalized = normalize_chat_color(color).map_err(anyhow::Error::msg)?;
        let encoded = bks_core::encode_url_component(&normalized);
        let url = format!(
            "{HELIX}/chat/color?user_id={}&color={encoded}",
            self.moderator_id
        );
        let resp = self.put(url).send().await.context("chat color request")?;
        ensure_ok(resp, "chat color").await
    }

    /// Lists users blocked by the logged-in Twitch account (`GET /users/blocks`),
    /// following pagination.
    pub async fn blocked_users(&self) -> anyhow::Result<Vec<Chatter>> {
        const MAX_BLOCK_PAGES: usize = 50;
        let mut blocked = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = std::collections::HashSet::new();
        for _ in 0..MAX_BLOCK_PAGES {
            let mut url = format!(
                "{HELIX}/users/blocks?broadcaster_id={}&first=100",
                self.moderator_id
            );
            if let Some(c) = &cursor {
                url.push_str("&after=");
                url.push_str(&bks_core::encode_url_component(c));
            }
            let resp = self
                .send_get_with_ratelimit_retry(&url, &[], "listing blocked users")
                .await?;
            if !resp.status().is_success() {
                return ensure_ok(resp, "list blocked users")
                    .await
                    .map(|()| Vec::new());
            }
            let page: RoleMembersResponse = resp.json().await?;
            blocked.extend(page.data);
            cursor = page.pagination.cursor;
            let Some(next) = cursor.as_ref() else {
                break;
            };
            if !seen_cursors.insert(next.clone()) {
                break;
            }
        }
        Ok(blocked)
    }

    /// Blocks `target` on the logged-in Twitch account (`PUT /users/blocks`),
    /// returning the target's numeric user id.
    pub async fn block_user(&self, target: &str) -> anyhow::Result<String> {
        let target_id = self.user_id(target).await?;
        if target_id == self.moderator_id {
            anyhow::bail!("you cannot block yourself");
        }
        let url = format!("{HELIX}/users/blocks?target_user_id={target_id}&source_context=chat");
        let resp = self.put(url).send().await.context("block request")?;
        ensure_ok(resp, "block").await?;
        Ok(target_id)
    }

    /// Unblocks `target` on the logged-in Twitch account (`DELETE /users/blocks`),
    /// returning the target's numeric user id.
    pub async fn unblock_user(&self, target: &str) -> anyhow::Result<String> {
        let target_id = self.user_id(target).await?;
        let url = format!("{HELIX}/users/blocks?target_user_id={target_id}");
        let resp = self.delete(url).send().await.context("unblock request")?;
        ensure_ok(resp, "unblock").await?;
        Ok(target_id)
    }

    /// Sends a whisper to `target` from the logged-in Twitch account
    /// (`POST /whispers`, requires `user:manage:whispers` + verified phone).
    pub async fn send_whisper(&self, target: &str, message: &str) -> anyhow::Result<UserInfo> {
        let message = message.trim();
        if message.is_empty() {
            anyhow::bail!("whisper message cannot be empty");
        }
        let info = self.user_info(target).await?;
        if info.id == self.moderator_id {
            anyhow::bail!("you cannot whisper yourself");
        }
        let url = format!(
            "{HELIX}/whispers?from_user_id={}&to_user_id={}",
            self.moderator_id, info.id
        );
        let resp = self
            .post(url)
            .json(&serde_json::json!({ "message": message }))
            .send()
            .await
            .context("whisper request")?;
        ensure_ok(resp, "whisper").await?;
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

    /// Fetches the active Shared Chat session for `broadcaster_id` (`GET
    /// /helix/shared_chat/session`), resolving each participant's login, display
    /// name, and avatar via `/helix/users`.
    pub async fn shared_chat_session(
        &self,
        broadcaster_id: &str,
    ) -> anyhow::Result<Option<bks_platform::SharedChatActivity>> {
        let resp: SharedChatSessionResponse = self
            .send_get_with_ratelimit_retry(
                &format!("{HELIX}/shared_chat/session"),
                &[("broadcaster_id", broadcaster_id)],
                "fetching shared chat session",
            )
            .await?
            .error_for_status()?
            .json()
            .await?;
        let Some(session) = resp.data.into_iter().next() else {
            return Ok(None);
        };
        if session.session_id.is_empty() || session.participants.is_empty() {
            return Ok(None);
        }
        let ids: Vec<String> = session
            .participants
            .iter()
            .map(|p| p.broadcaster_id.clone())
            .filter(|id| !id.is_empty())
            .collect();
        let profiles = self.users_by_ids(&ids).await.unwrap_or_default();
        Ok(Some(build_shared_chat_activity(session, &profiles)))
    }
}

#[derive(Default, Deserialize)]
struct SharedChatSessionResponse {
    #[serde(default)]
    data: Vec<SharedChatSessionData>,
}

#[derive(Default, Deserialize)]
struct SharedChatSessionData {
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    host_broadcaster_id: String,
    #[serde(default)]
    participants: Vec<SharedChatParticipantId>,
}

#[derive(Default, Deserialize)]
struct SharedChatParticipantId {
    #[serde(default)]
    broadcaster_id: String,
}

fn build_shared_chat_activity(
    session: SharedChatSessionData,
    profiles: &[UserInfo],
) -> bks_platform::SharedChatActivity {
    let mut participants: Vec<bks_platform::SharedChatParticipant> = session
        .participants
        .into_iter()
        .filter(|p| !p.broadcaster_id.is_empty())
        .map(|p| {
            let prof = profiles.iter().find(|u| u.id == p.broadcaster_id);
            let login = prof
                .map(|u| u.login.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| p.broadcaster_id.clone());
            let display_name = prof
                .map(|u| u.display_name.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| login.clone());
            let avatar_url = prof
                .map(|u| u.profile_image_url.clone())
                .filter(|s| !s.is_empty());
            let is_host = p.broadcaster_id == session.host_broadcaster_id;
            bks_platform::SharedChatParticipant {
                broadcaster_id: p.broadcaster_id,
                login,
                display_name,
                avatar_url,
                is_host,
            }
        })
        .collect();
    participants.sort_by_key(|p| !p.is_host);
    bks_platform::SharedChatActivity {
        session_id: session.session_id,
        host_broadcaster_id: session.host_broadcaster_id,
        participants,
    }
}

impl Helix {
    /// Fetches the latest poll for `broadcaster_id` (`GET /helix/polls`), returning
    /// `Some` when one is currently active.
    pub async fn active_poll(
        &self,
        broadcaster_id: &str,
    ) -> anyhow::Result<Option<bks_platform::PollActivity>> {
        let resp: HelixDataResponse<HelixPoll> = self
            .send_get_with_ratelimit_retry(
                &format!("{HELIX}/polls"),
                &[("broadcaster_id", broadcaster_id), ("first", "1")],
                "fetching polls",
            )
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(resp
            .data
            .into_iter()
            .next()
            .map(HelixPoll::into_activity)
            .filter(|p| p.status == bks_platform::PollStatus::Active))
    }

    /// Creates a Twitch poll (`POST /helix/polls`, `channel:manage:polls`).
    pub async fn create_poll(
        &self,
        broadcaster_id: &str,
        title: &str,
        choices: &[String],
        duration_secs: u32,
        channel_points_per_vote: Option<u64>,
    ) -> anyhow::Result<bks_platform::PollActivity> {
        let title = title.trim();
        anyhow::ensure!(!title.is_empty(), "poll title cannot be empty");
        anyhow::ensure!(
            (2..=5).contains(&choices.len()),
            "polls require 2 to 5 choices"
        );
        anyhow::ensure!(
            (15..=1800).contains(&duration_secs),
            "poll duration must be 15–1800 seconds"
        );
        let choice_objs: Vec<serde_json::Value> = choices
            .iter()
            .map(|c| serde_json::json!({ "title": c.trim() }))
            .collect();
        let mut body = serde_json::json!({
            "broadcaster_id": broadcaster_id,
            "title": title,
            "choices": choice_objs,
            "duration": duration_secs,
        });
        if let Some(pts) = channel_points_per_vote
            && pts > 0
        {
            body["channel_points_voting_enabled"] = serde_json::json!(true);
            body["channel_points_per_vote"] = serde_json::json!(pts);
        }
        let resp = self.patch_or_post_poll(true, body, "creating poll").await?;
        Ok(resp)
    }

    /// Ends or archives a Twitch poll (`PATCH /helix/polls`).
    pub async fn end_poll(
        &self,
        broadcaster_id: &str,
        poll_id: &str,
        archive: bool,
    ) -> anyhow::Result<bks_platform::PollActivity> {
        let status = if archive { "ARCHIVED" } else { "TERMINATED" };
        let body = serde_json::json!({
            "broadcaster_id": broadcaster_id,
            "id": poll_id,
            "status": status,
        });
        self.patch_or_post_poll(false, body, "ending poll").await
    }

    async fn patch_or_post_poll(
        &self,
        is_post: bool,
        body: serde_json::Value,
        action: &str,
    ) -> anyhow::Result<bks_platform::PollActivity> {
        let url = format!("{HELIX}/polls");
        let req = if is_post {
            self.post(url)
        } else {
            self.client
                .patch(url)
                .header("Client-Id", &self.client_id)
                .bearer_auth(&self.access_token)
        };
        let resp = req.json(&body).send().await.context(action.to_string())?;
        if !resp.status().is_success() {
            ensure_ok(resp, action).await?;
            unreachable!();
        }
        let parsed: HelixDataResponse<HelixPoll> = resp.json().await?;
        parsed
            .data
            .into_iter()
            .next()
            .map(HelixPoll::into_activity)
            .ok_or_else(|| anyhow!("Twitch returned no poll"))
    }

    /// Fetches the latest prediction for `broadcaster_id` (`GET /helix/predictions`),
    /// returning `Some` when one is currently active or locked.
    pub async fn active_prediction(
        &self,
        broadcaster_id: &str,
    ) -> anyhow::Result<Option<bks_platform::PredictionActivity>> {
        let resp: HelixDataResponse<HelixPrediction> = self
            .send_get_with_ratelimit_retry(
                &format!("{HELIX}/predictions"),
                &[("broadcaster_id", broadcaster_id), ("first", "1")],
                "fetching predictions",
            )
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(resp
            .data
            .into_iter()
            .next()
            .map(HelixPrediction::into_activity)
            .filter(|p| {
                matches!(
                    p.status,
                    bks_platform::PredictionStatus::Active | bks_platform::PredictionStatus::Locked
                )
            }))
    }

    /// Creates a Twitch prediction (`POST /helix/predictions`).
    pub async fn create_prediction(
        &self,
        broadcaster_id: &str,
        title: &str,
        outcomes: &[String],
        prediction_window_secs: u32,
    ) -> anyhow::Result<bks_platform::PredictionActivity> {
        let title = title.trim();
        anyhow::ensure!(!title.is_empty(), "prediction title cannot be empty");
        anyhow::ensure!(
            (2..=10).contains(&outcomes.len()),
            "predictions require 2 to 10 outcomes"
        );
        anyhow::ensure!(
            (30..=1800).contains(&prediction_window_secs),
            "prediction window must be 30–1800 seconds"
        );
        let outcome_objs: Vec<serde_json::Value> = outcomes
            .iter()
            .map(|o| serde_json::json!({ "title": o.trim() }))
            .collect();
        let body = serde_json::json!({
            "broadcaster_id": broadcaster_id,
            "title": title,
            "outcomes": outcome_objs,
            "prediction_window": prediction_window_secs,
        });
        self.send_prediction_write(true, body, "creating prediction")
            .await
    }

    /// Locks, resolves, or cancels a Twitch prediction (`PATCH /helix/predictions`).
    pub async fn update_prediction(
        &self,
        broadcaster_id: &str,
        prediction_id: &str,
        status: &str,
        winning_outcome_id: Option<&str>,
    ) -> anyhow::Result<bks_platform::PredictionActivity> {
        let mut body = serde_json::json!({
            "broadcaster_id": broadcaster_id,
            "id": prediction_id,
            "status": status,
        });
        if let Some(win) = winning_outcome_id {
            body["winning_outcome_id"] = serde_json::json!(win);
        }
        self.send_prediction_write(false, body, "updating prediction")
            .await
    }

    async fn send_prediction_write(
        &self,
        is_post: bool,
        body: serde_json::Value,
        action: &str,
    ) -> anyhow::Result<bks_platform::PredictionActivity> {
        let url = format!("{HELIX}/predictions");
        let req = if is_post {
            self.post(url)
        } else {
            self.client
                .patch(url)
                .header("Client-Id", &self.client_id)
                .bearer_auth(&self.access_token)
        };
        let resp = req.json(&body).send().await.context(action.to_string())?;
        if !resp.status().is_success() {
            ensure_ok(resp, action).await?;
            unreachable!();
        }
        let parsed: HelixDataResponse<HelixPrediction> = resp.json().await?;
        parsed
            .data
            .into_iter()
            .next()
            .map(HelixPrediction::into_activity)
            .ok_or_else(|| anyhow!("Twitch returned no prediction"))
    }

    /// Updates the stream title (`PATCH /helix/channels`, `channel:manage:broadcast`).
    pub async fn update_channel_title(
        &self,
        broadcaster_id: &str,
        title: &str,
    ) -> anyhow::Result<()> {
        let title = title.trim();
        anyhow::ensure!(!title.is_empty(), "stream title cannot be empty");
        let url = format!("{HELIX}/channels?broadcaster_id={broadcaster_id}");
        let resp = self
            .client
            .patch(url)
            .header("Client-Id", &self.client_id)
            .bearer_auth(&self.access_token)
            .json(&serde_json::json!({ "title": title }))
            .send()
            .await
            .context("updating stream title")?;
        ensure_ok(resp, "update title").await
    }

    /// Searches Twitch categories (`GET /helix/search/categories`) returning
    /// `(id, name)` for the best match (exact case-insensitive match preferred).
    pub async fn search_category(&self, query: &str) -> anyhow::Result<Option<(String, String)>> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(None);
        }
        let resp: HelixDataResponse<HelixCategory> = self
            .send_get_with_ratelimit_retry(
                &format!("{HELIX}/search/categories"),
                &[("query", query), ("first", "5")],
                "searching categories",
            )
            .await?
            .error_for_status()?
            .json()
            .await?;
        let chosen = resp
            .data
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(query))
            .or_else(|| resp.data.first())
            .map(|c| (c.id.clone(), c.name.clone()));
        Ok(chosen)
    }

    /// Updates the stream category/game (`PATCH /helix/channels`,
    /// `channel:manage:broadcast`). `"none"` or `"clear"` clears the category.
    pub async fn update_channel_game(
        &self,
        broadcaster_id: &str,
        query: &str,
    ) -> anyhow::Result<String> {
        let trimmed = query.trim();
        let (game_id, canonical) = if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("none")
            || trimmed.eq_ignore_ascii_case("clear")
        {
            (String::new(), "No category".to_string())
        } else {
            self.search_category(trimmed)
                .await?
                .ok_or_else(|| anyhow!("no Twitch category matching '{trimmed}'"))?
        };
        let url = format!("{HELIX}/channels?broadcaster_id={broadcaster_id}");
        let resp = self
            .client
            .patch(url)
            .header("Client-Id", &self.client_id)
            .bearer_auth(&self.access_token)
            .json(&serde_json::json!({ "game_id": game_id }))
            .send()
            .await
            .context("updating stream category")?;
        ensure_ok(resp, "update category").await?;
        Ok(canonical)
    }

    /// Creates a VOD stream marker (`POST /helix/streams/markers`), returning its
    /// `position_seconds` offset into the broadcast.
    pub async fn create_stream_marker(
        &self,
        broadcaster_id: &str,
        description: Option<&str>,
    ) -> anyhow::Result<u64> {
        let mut body = serde_json::json!({ "user_id": broadcaster_id });
        if let Some(desc) = description.map(str::trim).filter(|s| !s.is_empty()) {
            let clipped: String = desc.chars().take(140).collect();
            body["description"] = serde_json::json!(clipped);
        }
        let resp = self
            .post(format!("{HELIX}/streams/markers"))
            .json(&body)
            .send()
            .await
            .context("creating stream marker")?;
        if !resp.status().is_success() {
            ensure_ok(resp, "create marker").await?;
            unreachable!();
        }
        let parsed: HelixDataResponse<HelixMarker> = resp.json().await?;
        Ok(parsed
            .data
            .into_iter()
            .next()
            .map_or(0, |m| m.position_seconds))
    }

    /// Runs a commercial break (`POST /helix/channels/commercial`,
    /// `channel:edit:commercial`). Returns the commercial duration in seconds.
    pub async fn start_commercial(&self, broadcaster_id: &str, length: u32) -> anyhow::Result<u32> {
        validate_commercial_length(length)?;
        let resp = self
            .post(format!("{HELIX}/channels/commercial"))
            .json(&serde_json::json!({
                "broadcaster_id": broadcaster_id,
                "length": length,
            }))
            .send()
            .await
            .context("starting commercial")?;
        if !resp.status().is_success() {
            ensure_ok(resp, "commercial").await?;
            unreachable!();
        }
        let parsed: HelixDataResponse<HelixCommercial> = resp.json().await?;
        Ok(parsed
            .data
            .into_iter()
            .next()
            .map_or(length, |c| c.length.max(1)))
    }

    /// Creates a clip of the live stream (`POST /helix/clips`, `clips:edit`),
    /// returning the clip edit URL.
    pub async fn create_clip(&self, broadcaster_id: &str) -> anyhow::Result<String> {
        let resp = self
            .post(format!("{HELIX}/clips?broadcaster_id={broadcaster_id}"))
            .send()
            .await
            .context("creating clip")?;
        if !resp.status().is_success() {
            ensure_ok(resp, "create clip").await?;
            unreachable!();
        }
        let parsed: HelixDataResponse<HelixClip> = resp.json().await?;
        parsed
            .data
            .into_iter()
            .next()
            .map(|c| c.edit_url)
            .filter(|u| !u.is_empty())
            .ok_or_else(|| anyhow!("Twitch returned no clip URL"))
    }

    /// Lists all `UNFULFILLED` Channel Points redemptions across the channel's
    /// custom rewards (`channel:manage:redemptions`), sorted newest-first.
    pub async fn pending_redemptions(
        &self,
        broadcaster_id: &str,
    ) -> anyhow::Result<Vec<CustomRewardRedemption>> {
        let rewards_resp = self
            .send_get_with_ratelimit_retry(
                &format!("{HELIX}/channel_points/custom_rewards"),
                &[
                    ("broadcaster_id", broadcaster_id),
                    ("only_manageable_rewards", "true"),
                ],
                "fetching custom rewards",
            )
            .await?;
        if !rewards_resp.status().is_success() {
            ensure_ok(rewards_resp, "fetching custom rewards").await?;
            unreachable!();
        }
        let rewards: HelixDataResponse<HelixCustomReward> = rewards_resp.json().await?;
        let mut all = Vec::new();
        for reward in rewards.data {
            let resp = self
                .send_get_with_ratelimit_retry(
                    &format!("{HELIX}/channel_points/custom_rewards/redemptions"),
                    &[
                        ("broadcaster_id", broadcaster_id),
                        ("reward_id", &reward.id),
                        ("status", "UNFULFILLED"),
                        ("first", "50"),
                    ],
                    "fetching pending redemptions",
                )
                .await;
            let Ok(resp) = resp else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let Ok(parsed) = resp.json::<HelixDataResponse<HelixRedemption>>().await else {
                continue;
            };
            for r in parsed.data {
                all.push(CustomRewardRedemption {
                    id: r.id,
                    reward_id: reward.id.clone(),
                    reward_title: if r.reward.title.is_empty() {
                        reward.title.clone()
                    } else {
                        r.reward.title
                    },
                    reward_cost: if r.reward.cost == 0 {
                        reward.cost
                    } else {
                        r.reward.cost
                    },
                    user_login: r.user_login,
                    user_name: r.user_name,
                    user_input: r.user_input,
                    status: r.status,
                    redeemed_at: r.redeemed_at,
                });
            }
        }
        all.sort_by(|a, b| b.redeemed_at.cmp(&a.redeemed_at));
        Ok(all)
    }

    /// Marks one custom reward redemption `FULFILLED` or `CANCELED` (refund).
    pub async fn update_redemption_status(
        &self,
        broadcaster_id: &str,
        reward_id: &str,
        redemption_id: &str,
        fulfill: bool,
    ) -> anyhow::Result<()> {
        let status = if fulfill { "FULFILLED" } else { "CANCELED" };
        let url = format!(
            "{HELIX}/channel_points/custom_rewards/redemptions?broadcaster_id={broadcaster_id}&reward_id={reward_id}&id={redemption_id}"
        );
        let resp = self
            .client
            .patch(url)
            .header("Client-Id", &self.client_id)
            .bearer_auth(&self.access_token)
            .json(&serde_json::json!({ "status": status }))
            .send()
            .await
            .context("updating redemption status")?;
        ensure_ok(resp, "update redemption").await
    }

    /// Fetches the channel's first active creator goal (`GET /helix/goals`).
    pub async fn creator_goal(
        &self,
        broadcaster_id: &str,
    ) -> anyhow::Result<Option<bks_platform::GoalActivity>> {
        let resp: HelixDataResponse<HelixGoal> = self
            .send_get_with_ratelimit_retry(
                &format!("{HELIX}/goals"),
                &[("broadcaster_id", broadcaster_id)],
                "fetching creator goals",
            )
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(resp.data.into_iter().next().map(HelixGoal::into_activity))
    }

    /// Fetches the active charity campaign (`GET /helix/charity/campaigns`).
    pub async fn charity_campaign(
        &self,
        broadcaster_id: &str,
    ) -> anyhow::Result<Option<bks_platform::CharityActivity>> {
        let resp: HelixDataResponse<HelixCharityCampaign> = self
            .send_get_with_ratelimit_retry(
                &format!("{HELIX}/charity/campaigns"),
                &[("broadcaster_id", broadcaster_id)],
                "fetching charity campaign",
            )
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(resp
            .data
            .into_iter()
            .next()
            .filter(|c| !c.id.is_empty())
            .map(HelixCharityCampaign::into_activity))
    }
}

/// Validates allowed Twitch commercial lengths (`30`, `60`, `90`, `120`, `150`, `180`).
pub fn validate_commercial_length(length: u32) -> anyhow::Result<u32> {
    anyhow::ensure!(
        matches!(length, 30 | 60 | 90 | 120 | 150 | 180),
        "commercial length must be 30, 60, 90, 120, 150, or 180 seconds"
    );
    Ok(length)
}

/// A Channel Points custom reward redemption for the Stream Tools queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomRewardRedemption {
    pub id: String,
    pub reward_id: String,
    pub reward_title: String,
    pub reward_cost: u64,
    pub user_login: String,
    pub user_name: String,
    pub user_input: String,
    pub status: String,
    pub redeemed_at: String,
}

#[derive(Default, Deserialize)]
struct HelixCategory {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
}

#[derive(Default, Deserialize)]
struct HelixMarker {
    #[serde(default)]
    position_seconds: u64,
}

#[derive(Default, Deserialize)]
struct HelixCommercial {
    #[serde(default)]
    length: u32,
}

#[derive(Default, Deserialize)]
struct HelixClip {
    #[serde(default)]
    edit_url: String,
}

#[derive(Default, Deserialize)]
struct HelixCustomReward {
    #[serde(default)]
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    cost: u64,
}

#[derive(Default, Deserialize)]
struct HelixRedemptionReward {
    #[serde(default)]
    title: String,
    #[serde(default)]
    cost: u64,
}

#[derive(Default, Deserialize)]
struct HelixRedemption {
    #[serde(default)]
    id: String,
    #[serde(default)]
    user_login: String,
    #[serde(default)]
    user_name: String,
    #[serde(default)]
    user_input: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    redeemed_at: String,
    #[serde(default)]
    reward: HelixRedemptionReward,
}

#[derive(Default, Deserialize)]
struct HelixGoal {
    #[serde(default)]
    id: String,
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    current_amount: u64,
    #[serde(default)]
    target_amount: u64,
}

impl HelixGoal {
    fn into_activity(self) -> bks_platform::GoalActivity {
        bks_platform::GoalActivity {
            id: self.id,
            kind: self.kind,
            description: self.description,
            current_amount: self.current_amount,
            target_amount: self.target_amount,
        }
    }
}

#[derive(Default, Deserialize)]
struct HelixMoneyAmount {
    #[serde(default)]
    value: u64,
    #[serde(default)]
    decimal_places: u32,
    #[serde(default)]
    currency: String,
}

#[derive(Default, Deserialize)]
struct HelixCharityCampaign {
    #[serde(default)]
    id: String,
    #[serde(default)]
    charity_name: String,
    #[serde(default)]
    charity_description: String,
    #[serde(default)]
    current_amount: HelixMoneyAmount,
    #[serde(default)]
    target_amount: Option<HelixMoneyAmount>,
}

impl HelixCharityCampaign {
    fn into_activity(self) -> bks_platform::CharityActivity {
        bks_platform::CharityActivity {
            id: self.id,
            charity_name: self.charity_name,
            description: self.charity_description,
            current_value: self.current_amount.value,
            decimal_places: self.current_amount.decimal_places,
            currency: self.current_amount.currency,
            target_value: self.target_amount.map(|t| t.value).filter(|&v| v > 0),
        }
    }
}

#[derive(Default, Deserialize)]
struct HelixDataResponse<T> {
    #[serde(default)]
    data: Vec<T>,
}

#[derive(Default, Deserialize)]
struct HelixPoll {
    #[serde(default)]
    id: String,
    #[serde(default)]
    broadcaster_id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    choices: Vec<HelixPollChoice>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    channel_points_voting_enabled: bool,
    #[serde(default)]
    channel_points_per_vote: u64,
    #[serde(default)]
    started_at: String,
    #[serde(default)]
    duration: i64,
}

#[derive(Default, Deserialize)]
struct HelixPollChoice {
    #[serde(default)]
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    votes: u64,
    #[serde(default)]
    channel_points_votes: u64,
    #[serde(default)]
    bits_votes: u64,
}

impl HelixPoll {
    fn into_activity(self) -> bks_platform::PollActivity {
        let status = match self.status.to_ascii_uppercase().as_str() {
            "COMPLETED" => bks_platform::PollStatus::Completed,
            "TERMINATED" => bks_platform::PollStatus::Terminated,
            "ARCHIVED" => bks_platform::PollStatus::Archived,
            "MODERATED" => bks_platform::PollStatus::Moderated,
            "INVALID" => bks_platform::PollStatus::Invalid,
            _ => bks_platform::PollStatus::Active,
        };
        let started_at = bks_core::parse_rfc3339(&self.started_at);
        let ends_at = started_at.map(|s| s + chrono::Duration::seconds(self.duration.max(0)));
        bks_platform::PollActivity {
            id: self.id,
            broadcaster_id: self.broadcaster_id,
            title: self.title,
            choices: self
                .choices
                .into_iter()
                .map(|c| bks_platform::PollChoice {
                    id: c.id,
                    title: c.title,
                    votes: c.votes,
                    channel_points_votes: c.channel_points_votes,
                    bits_votes: c.bits_votes,
                })
                .collect(),
            status,
            channel_points_voting_enabled: self.channel_points_voting_enabled,
            channel_points_per_vote: self.channel_points_per_vote,
            started_at,
            ends_at,
        }
    }
}

#[derive(Default, Deserialize)]
struct HelixPrediction {
    #[serde(default)]
    id: String,
    #[serde(default)]
    broadcaster_id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    outcomes: Vec<HelixPredictionOutcome>,
    #[serde(default)]
    winning_outcome_id: Option<String>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    prediction_window: i64,
    #[serde(default)]
    ended_at: Option<String>,
}

#[derive(Default, Deserialize)]
struct HelixPredictionOutcome {
    #[serde(default)]
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    color: String,
    #[serde(default)]
    users: u64,
    #[serde(default)]
    channel_points: u64,
}

impl HelixPrediction {
    fn into_activity(self) -> bks_platform::PredictionActivity {
        let status = match self.status.to_ascii_uppercase().as_str() {
            "LOCKED" => bks_platform::PredictionStatus::Locked,
            "RESOLVED" => bks_platform::PredictionStatus::Resolved,
            "CANCELED" | "CANCELLED" => bks_platform::PredictionStatus::Canceled,
            _ => bks_platform::PredictionStatus::Active,
        };
        let created_at = bks_core::parse_rfc3339(&self.created_at);
        let locks_at =
            created_at.map(|s| s + chrono::Duration::seconds(self.prediction_window.max(0)));
        let ended_at = self.ended_at.as_deref().and_then(bks_core::parse_rfc3339);
        bks_platform::PredictionActivity {
            id: self.id,
            broadcaster_id: self.broadcaster_id,
            title: self.title,
            outcomes: self
                .outcomes
                .into_iter()
                .enumerate()
                .map(|(ix, o)| bks_platform::PredictionOutcome {
                    id: o.id,
                    title: o.title,
                    color: if o.color.is_empty() {
                        if ix % 2 == 0 { "BLUE" } else { "PINK" }.to_string()
                    } else {
                        o.color.to_ascii_uppercase()
                    },
                    users: o.users,
                    channel_points: o.channel_points,
                })
                .collect(),
            winning_outcome_id: self.winning_outcome_id.filter(|s| !s.is_empty()),
            status,
            locks_at,
            ended_at,
        }
    }
}

/// Fetches the channel's active poll, if any (own-channel / poll-scope gated).
pub async fn fetch_active_poll(
    auth: &crate::EventsubAuth,
    broadcaster_id: &str,
) -> anyhow::Result<Option<bks_platform::PollActivity>> {
    let helix = Helix::new(
        auth.client_id.clone(),
        auth.token.clone(),
        auth.user_id.clone(),
    );
    helix.active_poll(broadcaster_id).await
}

/// Fetches the channel's active/locked prediction, if any.
pub async fn fetch_active_prediction(
    auth: &crate::EventsubAuth,
    broadcaster_id: &str,
) -> anyhow::Result<Option<bks_platform::PredictionActivity>> {
    let helix = Helix::new(
        auth.client_id.clone(),
        auth.token.clone(),
        auth.user_id.clone(),
    );
    helix.active_prediction(broadcaster_id).await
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

#[derive(Deserialize)]
struct RoleMembersResponse {
    #[serde(default)]
    data: Vec<Chatter>,
    #[serde(default)]
    pagination: Pagination,
}

#[derive(Deserialize)]
struct ChattersResponse {
    #[serde(default)]
    data: Vec<Chatter>,
    #[serde(default)]
    pagination: Pagination,
    #[serde(default)]
    total: u64,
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

#[derive(Deserialize)]
struct SendMessageResponse {
    #[serde(default)]
    data: Vec<SentMessage>,
}

/// One entry of `POST /helix/chat/messages`: the sent message's id, or why it
/// was dropped (AutoMod, chat modes, ...).
#[derive(Default, Deserialize)]
struct SentMessage {
    #[serde(default)]
    message_id: String,
    #[serde(default)]
    is_sent: bool,
    #[serde(default)]
    drop_reason: Option<DropReason>,
}

#[derive(Default, Deserialize)]
struct DropReason {
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct PinsResponse {
    #[serde(default)]
    data: Vec<PinnedChat>,
}

/// One entry of `GET /helix/chat/pins`: the pinned message with its sender, who
/// pinned it, and the expiry. All fields defaulted — the endpoint is new and a
/// partial parse still seeds a usable banner.
#[derive(Default, Deserialize)]
pub struct PinnedChat {
    #[serde(default)]
    pub message_id: String,
    #[serde(default)]
    sender_user_id: String,
    #[serde(default)]
    sender_user_login: String,
    #[serde(default)]
    sender_user_name: String,
    #[serde(default)]
    pub pinned_by_user_name: String,
    #[serde(default)]
    message: PinnedChatBody,
    /// RFC-3339; when the message was pinned.
    #[serde(default)]
    starts_at: String,
    /// RFC-3339; empty/null when pinned until the stream ends.
    #[serde(default)]
    ends_at: Option<String>,
}

#[derive(Default, Deserialize)]
struct PinnedChatBody {
    #[serde(default)]
    text: String,
    #[serde(default)]
    fragments: Vec<PinnedChatFragment>,
}

#[derive(Default, Deserialize)]
struct PinnedChatFragment {
    #[serde(default)]
    text: String,
    #[serde(default)]
    emote: Option<PinnedChatEmote>,
}

#[derive(Default, Deserialize)]
struct PinnedChatEmote {
    #[serde(default)]
    id: String,
}

impl PinnedChat {
    /// When the pin expires; `None` = until unpinned / stream end.
    pub fn ends_at(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        bks_core::parse_rfc3339(self.ends_at.as_deref().unwrap_or_default())
    }

    /// The pinned message as a renderable [`bks_core::Message`] (text + native
    /// emote fragments; no badges — the banner doesn't need them).
    pub fn to_message(&self) -> bks_core::Message {
        let mut elements: Vec<bks_core::MessageElement> = Vec::new();
        for fragment in &self.message.fragments {
            match &fragment.emote {
                Some(emote) if !emote.id.is_empty() => {
                    elements.push(bks_core::MessageElement::Emote(std::sync::Arc::new(
                        Emote {
                            url: format!("{EMOTE_CDN}/{}/default/dark/2.0", emote.id),
                            id: emote.id.clone(),
                            name: fragment.text.clone(),
                            animated: false,
                            tooltip: bks_core::EmoteTooltip::provider("Twitch"),
                        },
                    )));
                }
                _ if !fragment.text.is_empty() => {
                    elements.push(bks_core::MessageElement::Text {
                        text: fragment.text.clone(),
                        color: None,
                    });
                }
                _ => {}
            }
        }
        if elements.is_empty() && !self.message.text.is_empty() {
            elements.push(bks_core::MessageElement::Text {
                text: self.message.text.clone(),
                color: None,
            });
        }
        bks_core::Message {
            id: self.message_id.clone(),
            platform: bks_core::Platform::Twitch,
            channel: String::new(),
            // The sent time isn't in the response; the pin time is close enough
            // for the banner's timestamp.
            timestamp: bks_core::parse_rfc3339(&self.starts_at).unwrap_or_else(chrono::Utc::now),
            author: bks_core::Author {
                login: self.sender_user_login.clone(),
                display_name: if self.sender_user_name.is_empty() {
                    self.sender_user_login.clone()
                } else {
                    self.sender_user_name.clone()
                },
                color: None,
                badges: Vec::new(),
                user_id: self.sender_user_id.clone(),
            },
            raw_text: self.message.text.clone(),
            elements: bks_core::mentionize(bks_core::linkify(elements)),
            reply: None,
            first_message: false,
            highlighted: false,
            historical: false,
            is_action: false,
            returning_chatter: false,
            effect: None,
            reward_id: None,
            source: None,
        }
    }
}

/// Fetches `broadcaster_id`'s currently pinned message with the logged-in
/// user's credentials (`auth`), for seeding the pinned banner on join. Returns
/// the message plus who pinned it and the expiry; `Ok(None)` when nothing is
/// pinned. Errors (including the 403 a non-moderator gets) are the caller's to
/// log-and-ignore — an unseeded banner is the normal fallback.
pub async fn fetch_pinned_message(
    auth: &crate::EventsubAuth,
    broadcaster_id: &str,
) -> anyhow::Result<
    Option<(
        bks_core::Message,
        String,
        Option<chrono::DateTime<chrono::Utc>>,
    )>,
> {
    let helix = Helix::new(
        auth.client_id.clone(),
        auth.token.clone(),
        auth.user_id.clone(),
    );
    let pin = helix.pinned_message(broadcaster_id).await?;
    Ok(pin.map(|p| {
        let ends_at = p.ends_at();
        (p.to_message(), p.pinned_by_user_name, ends_at)
    }))
}

/// Convenience wrapper for the bridge's background seed task: fetches the
/// channel's active Shared Chat session if one exists.
pub async fn fetch_shared_chat_session(
    auth: &crate::EventsubAuth,
    broadcaster_id: &str,
) -> anyhow::Result<Option<bks_platform::SharedChatActivity>> {
    let helix = Helix::new(
        auth.client_id.clone(),
        auth.token.clone(),
        auth.user_id.clone(),
    );
    helix.shared_chat_session(broadcaster_id).await
}

/// Fetches the channel's active creator goal, if any (`channel:read:goals`).
pub async fn fetch_creator_goal(
    auth: &crate::EventsubAuth,
    broadcaster_id: &str,
) -> anyhow::Result<Option<bks_platform::GoalActivity>> {
    let helix = Helix::new(
        auth.client_id.clone(),
        auth.token.clone(),
        auth.user_id.clone(),
    );
    helix.creator_goal(broadcaster_id).await
}

/// Fetches the channel's active charity campaign, if any (`channel:read:charity`).
pub async fn fetch_charity_campaign(
    auth: &crate::EventsubAuth,
    broadcaster_id: &str,
) -> anyhow::Result<Option<bks_platform::CharityActivity>> {
    let helix = Helix::new(
        auth.client_id.clone(),
        auth.token.clone(),
        auth.user_id.clone(),
    );
    helix.charity_campaign(broadcaster_id).await
}

/// Turns a non-2xx Helix response into an error carrying its body (Helix puts a
/// useful `message` field there), so failures aren't just "400 Bad Request".
async fn ensure_ok(resp: reqwest::Response, action: &str) -> anyhow::Result<()> {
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

    #[test]
    fn shared_chat_session_merges_profiles_and_sorts_host_first() {
        let resp: SharedChatSessionResponse = serde_json::from_value(serde_json::json!({
            "data": [{
                "session_id": "s-1",
                "host_broadcaster_id": "10",
                "participants": [
                    { "broadcaster_id": "20" },
                    { "broadcaster_id": "10" }
                ]
            }]
        }))
        .unwrap();
        let profiles = vec![
            UserInfo {
                id: "10".into(),
                login: "host".into(),
                display_name: "Host".into(),
                profile_image_url: "https://cdn/host.png".into(),
                created_at: String::new(),
            },
            UserInfo {
                id: "20".into(),
                login: "guest".into(),
                display_name: "Guest".into(),
                profile_image_url: "https://cdn/guest.png".into(),
                created_at: String::new(),
            },
        ];
        let act = build_shared_chat_activity(resp.data.into_iter().next().unwrap(), &profiles);
        assert_eq!(act.session_id, "s-1");
        assert!(act.participants[0].is_host);
        assert_eq!(act.participants[0].login, "host");
        assert_eq!(
            act.participants[1].avatar_url.as_deref(),
            Some("https://cdn/guest.png")
        );
    }

    #[test]
    fn poll_and_prediction_helix_json_parse() {
        let poll_resp: HelixDataResponse<HelixPoll> = serde_json::from_value(serde_json::json!({
            "data": [{
                "id": "p1",
                "broadcaster_id": "42",
                "title": "Win?",
                "status": "ACTIVE",
                "duration": 120,
                "started_at": "2025-01-01T00:00:00Z",
                "choices": [
                    { "id": "c1", "title": "Yes", "votes": 10, "channel_points_votes": 2, "bits_votes": 0 }
                ]
            }]
        }))
        .unwrap();
        let poll = poll_resp.data.into_iter().next().unwrap().into_activity();
        assert_eq!(poll.status, bks_platform::PollStatus::Active);
        assert_eq!(poll.choices[0].votes, 10);

        let pred_resp: HelixDataResponse<HelixPrediction> =
            serde_json::from_value(serde_json::json!({
                "data": [{
                    "id": "pr1",
                    "broadcaster_id": "42",
                    "title": "Boss kill?",
                    "status": "LOCKED",
                    "prediction_window": 90,
                    "created_at": "2025-01-01T00:00:00Z",
                    "outcomes": [
                        { "id": "o1", "title": "Y", "color": "BLUE", "users": 3, "channel_points": 300 }
                    ]
                }]
            }))
            .unwrap();
        let pred = pred_resp.data.into_iter().next().unwrap().into_activity();
        assert_eq!(pred.status, bks_platform::PredictionStatus::Locked);
        assert_eq!(pred.outcomes[0].channel_points, 300);
    }

    #[test]
    fn commercial_validation_and_goal_charity_redemption_parse() {
        assert!(validate_commercial_length(30).is_ok());
        assert!(validate_commercial_length(180).is_ok());
        assert!(validate_commercial_length(45).is_err());

        let goal: HelixDataResponse<HelixGoal> = serde_json::from_value(serde_json::json!({
            "data": [{
                "id": "g1",
                "type": "subscription",
                "description": "Road to 100",
                "current_amount": 42,
                "target_amount": 100
            }]
        }))
        .unwrap();
        let g = goal.data.into_iter().next().unwrap().into_activity();
        assert_eq!(g.kind, "subscription");
        assert_eq!(g.current_amount, 42);

        let charity: HelixDataResponse<HelixCharityCampaign> =
            serde_json::from_value(serde_json::json!({
                "data": [{
                    "id": "ch1",
                    "charity_name": "Save Pets",
                    "charity_description": "Help pets",
                    "current_amount": { "value": 12500, "decimal_places": 2, "currency": "USD" },
                    "target_amount": { "value": 50000, "decimal_places": 2, "currency": "USD" }
                }]
            }))
            .unwrap();
        let c = charity.data.into_iter().next().unwrap().into_activity();
        assert_eq!(c.charity_name, "Save Pets");
        assert_eq!(c.current_value, 12500);
        assert_eq!(c.target_value, Some(50000));
    }
}
