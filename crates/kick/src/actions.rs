//! Authenticated Kick actions over the public REST API: sending chat messages
//! and moderation (ban/timeout). Unlike Twitch (IRC sends on the read socket),
//! Kick sends are stateless HTTPS POSTs, independent of the Pusher read stream.
//!
//! Endpoints (all need a scoped user token):
//! - channels: `GET /public/v1/channels?slug=…`     (`channel:read`)
//! - send:     `POST /public/v1/chat`               `{broadcaster_user_id, content, type}` (`chat:write`)
//! - ban:      `POST /public/v1/moderation/bans`    `{broadcaster_user_id, user_id, duration?, reason?}` (`moderation:ban`)
//! - unban:    `DELETE /public/v1/moderation/bans`
//! - delete:   `DELETE /public/v1/chat/{message_id}` (`moderation:chat_message:manage`)
//!
//! Pin/unpin are intentionally **absent**: Kick's public API has no endpoints
//! for them, and the site API (`kick.com/api/v2/...`) only authenticates
//! kick.com *web session* tokens — it rejects public-API OAuth tokens
//! (verified live: 401 "Unauthenticated"; the web client's bearer is literally
//! its `session_token` cookie value). Disabled until Kick adds public
//! endpoints. (Delete used to be in that bucket too, until Kick added the
//! public endpoint above.)
//!
//! **Token refresh.** Kick access tokens are short-lived (~hours). Each authed
//! request that comes back `401` triggers one refresh through the broker
//! (`POST /kick/refresh` with the rotating refresh token), then the request is
//! retried once. A successful refresh fires the [`OnRefreshed`] callback so the
//! caller can persist the new tokens and keep the login alive. Concurrent `401`s
//! share the rotated tokens. Only an `invalid_grant` refresh response returns
//! [`AuthExpired`] and logs out; temporary failures preserve the login for retry.

use std::sync::Arc;

use anyhow::{Context, anyhow};
use bks_platform::transport::{
    OAuthTokenManager, OAuthTokens, OnTokenRefreshed, RefreshError, RefreshedTokens,
};
use serde::Deserialize;

const API_BASE: &str = "https://api.kick.com/public/v1";
const MAX_CACHED_BROADCASTER_IDS: usize = 512;

/// Fired after a successful token refresh with the rotated `(access, refresh)`
/// tokens, so the owner (the session) can persist them and update its snapshot.
pub type OnRefreshed = Arc<dyn Fn(String, String) + Send + Sync>;

/// Returned when the broker rejects a revoked or expired refresh token with
/// `invalid_grant`, so the caller should log out of Kick.
#[derive(Debug)]
pub struct AuthExpired;

impl std::fmt::Display for AuthExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Kick login expired — please log in again (Settings → Account)")
    }
}

impl std::error::Error for AuthExpired {}

/// Authenticated Kick REST client for one logged-in user. Refreshes its own token
/// on `401` via the broker.
pub struct KickActions {
    client: reqwest::Client,
    tokens: OAuthTokenManager,
    /// Public API base URL (no trailing slash). Overridden only in tests.
    api_base: String,
    /// Broker base URL (no trailing slash) used to refresh the token.
    broker_url: String,
    /// Resolved slug → broadcaster id, cached because the mapping never changes
    /// and every send/moderation call needs it — without this each chat message
    /// cost an extra channel-lookup round trip. Bounded and sync-locked (never
    /// held across an await).
    broadcaster_ids: std::sync::Mutex<bks_core::BoundedMap<String, u64>>,
}

#[derive(Deserialize)]
struct ChannelsResponse {
    data: Vec<ChannelEntry>,
}

#[derive(Deserialize)]
struct ChannelEntry {
    broadcaster_user_id: u64,
}

#[derive(Deserialize)]
struct RefreshResponse {
    access_token: String,
    refresh_token: String,
}

fn wrap_on_refreshed(cb: OnRefreshed) -> OnTokenRefreshed {
    Arc::new(move |tokens: OAuthTokens| cb(tokens.access_token, tokens.refresh_token))
}

impl KickActions {
    /// Builds a client. `refresh_token` + `broker_url` let it refresh an expired
    /// access token transparently; pass them from the saved [`Credentials`].
    pub fn new(access_token: String, refresh_token: String, broker_url: String) -> Self {
        Self {
            client: bks_core::http::shared_client().clone(),
            tokens: OAuthTokenManager::new(OAuthTokens {
                access_token,
                refresh_token,
                expires_at: None,
            }),
            api_base: API_BASE.to_string(),
            broker_url,
            broadcaster_ids: std::sync::Mutex::new(bks_core::BoundedMap::new(
                MAX_CACHED_BROADCASTER_IDS,
            )),
        }
    }

    /// Sets the callback invoked with `(access_token, refresh_token)` after a
    /// successful refresh, so the owner can persist them.
    pub async fn set_on_refreshed(&self, cb: OnRefreshed) {
        self.tokens.set_on_refreshed(wrap_on_refreshed(cb));
    }

    /// The current access token (snapshot).
    async fn access_token(&self) -> String {
        self.tokens.access_token().await
    }

    /// Runs an authed request builder, retrying once through a token refresh if it
    /// comes back `401`. `build` is called fresh for each attempt (a `RequestBuilder`
    /// can't be cloned reliably with a body) with the current access token.
    async fn send_authed(
        &self,
        action: &str,
        build: impl Fn(&reqwest::Client, &str) -> reqwest::RequestBuilder,
    ) -> anyhow::Result<reqwest::Response> {
        let token = self.access_token().await;
        let resp = build(&self.client, &token)
            .send()
            .await
            .with_context(|| format!("kick {action} request"))?;
        if resp.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Ok(resp);
        }
        // Refresh once and retry; temporary refresh failures keep the login.
        let token = self.refresh(&token).await?;
        build(&self.client, &token)
            .send()
            .await
            .with_context(|| format!("kick {action} retry"))
    }

    /// Attaches the token-refresh callback synchronously at construction time
    /// so an early 401 refresh can never race callback registration.
    pub fn with_on_refreshed(mut self, cb: OnRefreshed) -> Self {
        self.tokens = self.tokens.with_on_refreshed(wrap_on_refreshed(cb));
        self
    }

    /// Overrides the Kick public API base URL (no trailing slash) for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_api_base(mut self, api_base: impl Into<String>) -> Self {
        self.api_base = api_base.into().trim_end_matches('/').to_string();
        self
    }

    /// Exchanges the refresh token for a new access token via the broker, updates
    /// the in-memory tokens, and notifies the persist callback. The refresh token
    /// rotates, so the new one must be saved too.
    async fn refresh(&self, rejected_token: &str) -> anyhow::Result<String> {
        let broker_url = self.broker_url.clone();
        self.tokens
            .refresh_if_stale(rejected_token, |refresh_token| async move {
                let broker = validate_broker_url(&broker_url).map_err(RefreshError::Transient)?;
                let body = serde_json::json!({ "refresh_token": refresh_token });
                let response = bks_core::http::no_redirect_client()
                    .post(format!("{broker}/kick/refresh"))
                    .json(&body)
                    .send()
                    .await
                    .context("refreshing Kick token")
                    .map_err(RefreshError::Transient)?;
                let status = response.status();
                if !status.is_success() {
                    let error: serde_json::Value = response.json().await.unwrap_or_default();
                    if matches!(status.as_u16(), 400 | 401) && error["error"] == "invalid_grant" {
                        return Err(RefreshError::Expired);
                    }
                    return Err(RefreshError::Transient(anyhow!(
                        "Kick token refresh temporarily failed (HTTP {status})"
                    )));
                }
                let new: RefreshResponse = response
                    .json()
                    .await
                    .context("parsing refreshed Kick token")
                    .map_err(RefreshError::Transient)?;
                Ok(RefreshedTokens {
                    access_token: new.access_token,
                    refresh_token: Some(new.refresh_token),
                    expires_at: None,
                })
            })
            .await
            .map_err(|err| match err {
                RefreshError::Expired => anyhow!(AuthExpired),
                RefreshError::Transient(err) => err,
            })
    }

    async fn lookup_channel_user_id(
        &self,
        slug: &str,
        action: &str,
    ) -> anyhow::Result<Option<u64>> {
        let url = format!(
            "{}/channels?slug={}",
            self.api_base,
            bks_core::encode_url_component(slug)
        );
        let resp = self
            .send_authed(action, |client, token| client.get(&url).bearer_auth(token))
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let resp = resp.error_for_status()?;
        let body: ChannelsResponse = resp.json().await?;
        Ok(body.data.into_iter().next().map(|c| c.broadcaster_user_id))
    }

    /// Resolves a channel slug to its broadcaster user id (needed as
    /// `broadcaster_user_id` for send + moderation). Cached after the first
    /// lookup — the id never changes, and this runs before every send.
    pub async fn broadcaster_id(&self, slug: &str) -> anyhow::Result<u64> {
        let slug = bks_core::channel_login(slug);
        if let Some(&id) = self
            .broadcaster_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&slug)
        {
            return Ok(id);
        }
        let id = self
            .lookup_channel_user_id(&slug, "channel lookup")
            .await?
            .ok_or_else(|| anyhow!("no such Kick channel '{slug}'"))?;
        self.broadcaster_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(slug, id);
        Ok(id)
    }

    /// Resolves an arbitrary Kick username to its numeric user id via
    /// `GET /public/v1/channels?slug=…`. Retries once with `_` replaced by `-`
    /// when the initial lookup returns no match (Kick's slug quirk). Does not
    /// store into `broadcaster_ids` so arbitrary lookups never bloat that map.
    pub async fn resolve_user_id(&self, username: &str) -> anyhow::Result<u64> {
        let slug = username
            .trim()
            .trim_start_matches(['@', '#'])
            .trim()
            .to_lowercase();
        if slug.is_empty() {
            anyhow::bail!("no Kick user '{}' found", username.trim());
        }
        if let Some(id) = self.lookup_channel_user_id(&slug, "user lookup").await? {
            return Ok(id);
        }
        if slug.contains('_') {
            let hyphenated = slug.replace('_', "-");
            if let Some(id) = self
                .lookup_channel_user_id(&hyphenated, "user lookup")
                .await?
            {
                return Ok(id);
            }
        }
        Err(anyhow!("no Kick user '{slug}' found"))
    }

    /// Sends a chat message to `broadcaster_id` as the logged-in user. When
    /// `reply_to_message_id` is set, the message threads as a reply (Kick's public
    /// chat API `reply_to_message_id` field).
    pub async fn send(
        &self,
        broadcaster_id: u64,
        text: &str,
        reply_to_message_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let mut body = serde_json::json!({
            "broadcaster_user_id": broadcaster_id,
            "content": text,
            "type": "user",
        });
        if let Some(id) = reply_to_message_id {
            body["reply_to_message_id"] = serde_json::Value::String(id.to_string());
        }
        let url = format!("{}/chat", self.api_base);
        let resp = self
            .send_authed("send", |client, token| {
                client.post(&url).bearer_auth(token).json(&body)
            })
            .await?;
        ensure_ok(resp, "send").await
    }

    /// Bans (`duration_minutes` = `None`) or times out a user in a channel.
    pub async fn ban(
        &self,
        broadcaster_id: u64,
        target_id: u64,
        duration_minutes: Option<u32>,
        reason: Option<&str>,
    ) -> anyhow::Result<()> {
        let mut body = serde_json::Map::new();
        body.insert("broadcaster_user_id".into(), broadcaster_id.into());
        body.insert("user_id".into(), target_id.into());
        if let Some(mins) = duration_minutes {
            body.insert("duration".into(), mins.into());
        }
        if let Some(reason) = reason {
            body.insert("reason".into(), reason.into());
        }
        let body = serde_json::Value::Object(body);
        let url = format!("{}/moderation/bans", self.api_base);
        let resp = self
            .send_authed("ban", |client, token| {
                client.post(&url).bearer_auth(token).json(&body)
            })
            .await?;
        ensure_ok(resp, "ban").await
    }

    /// Deletes one chat message via the public API
    /// (`DELETE /public/v1/chat/{message_id}`, scope
    /// `moderation:chat_message:manage`). Keys on the message id alone — no
    /// broadcaster/chatroom id needed.
    pub async fn delete_message(&self, message_id: &str) -> anyhow::Result<()> {
        let url = format!(
            "{}/chat/{}",
            self.api_base,
            bks_core::encode_url_component(message_id)
        );
        let resp = self
            .send_authed("delete", |client, token| {
                client.delete(&url).bearer_auth(token)
            })
            .await?;
        // The delete scope is newer than the rest — a token from before it was
        // requested fails here while everything else still works, so point at
        // the fix instead of dumping the raw rejection.
        if matches!(resp.status().as_u16(), 401 | 403) {
            anyhow::bail!(
                "kick delete failed ({}): the login may predate the delete permission — \
                 log out and back in (Settings → Account)",
                resp.status()
            );
        }
        ensure_ok(resp, "delete").await
    }

    /// Unbans (or removes a timeout for) a user in a channel.
    pub async fn unban(&self, broadcaster_id: u64, target_id: u64) -> anyhow::Result<()> {
        let body = serde_json::json!({
            "broadcaster_user_id": broadcaster_id,
            "user_id": target_id,
        });
        let url = format!("{}/moderation/bans", self.api_base);
        let resp = self
            .send_authed("unban", |client, token| {
                client.delete(&url).bearer_auth(token).json(&body)
            })
            .await?;
        ensure_ok(resp, "unban").await
    }
}

/// Validates a Kick OAuth broker base URL before sending refresh tokens to it.
fn validate_broker_url(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = reqwest::Url::parse(trimmed).context("invalid Kick broker URL")?;
    #[cfg(not(any(test, feature = "test-support")))]
    anyhow::ensure!(
        parsed.scheme() == "https",
        "Kick broker URL must use https://"
    );
    #[cfg(any(test, feature = "test-support"))]
    anyhow::ensure!(
        matches!(parsed.scheme(), "http" | "https"),
        "Kick broker URL must use http:// or https://"
    );
    anyhow::ensure!(parsed.host_str().is_some(), "Kick broker URL missing host");
    anyhow::ensure!(
        parsed.username().is_empty() && parsed.password().is_none(),
        "Kick broker URL must not contain credentials"
    );
    anyhow::ensure!(
        parsed.query().is_none() && parsed.fragment().is_none(),
        "Kick broker URL must not contain query or fragment"
    );
    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

/// Turns a non-2xx response into an error carrying the body (Kick puts the
/// reason there), so failures aren't just a bare status code.
async fn ensure_ok(resp: reqwest::Response, action: &str) -> anyhow::Result<()> {
    if resp.status().is_success() {
        return Ok(());
    }
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    Err(anyhow!("kick {action} failed ({status}): {body}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn read_http_request(socket: &mut tokio::net::TcpStream) -> String {
        let mut request = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            let n = socket.read(&mut buf).await.unwrap();
            assert!(n > 0);
            request.extend_from_slice(&buf[..n]);
            if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                let header = String::from_utf8_lossy(&request[..end]);
                let length = header
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if request.len() >= end + 4 + length {
                    break;
                }
            }
        }
        String::from_utf8(request).unwrap()
    }

    async fn mock_server(
        responses: Vec<(u16, &'static str)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut requests = Vec::with_capacity(responses.len());
            for (status, body) in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut socket).await;
                let response = format!(
                    "HTTP/1.1 {status} Response\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                requests.push(req);
            }
            requests
        });
        (url, server)
    }

    async fn broker(status: u16, body: &'static str) -> (String, tokio::task::JoinHandle<String>) {
        let (url, server) = mock_server(vec![(status, body)]).await;
        let server = tokio::spawn(async move { server.await.unwrap().into_iter().next().unwrap() });
        (url, server)
    }

    #[tokio::test]
    async fn simultaneous_unauthorized_requests_share_one_refresh() {
        let (url, server) =
            broker(200, r#"{"access_token":"new","refresh_token":"rotated"}"#).await;
        let actions = KickActions::new("old".into(), "refresh".into(), url);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = calls.clone();
        actions
            .set_on_refreshed(Arc::new(move |access, refresh| {
                assert_eq!((access.as_str(), refresh.as_str()), ("new", "rotated"));
                count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }))
            .await;
        let (first, second) = tokio::join!(actions.refresh("old"), actions.refresh("old"));
        first.unwrap();
        second.unwrap();
        assert_eq!(actions.access_token().await, "new");
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(
            server
                .await
                .unwrap()
                .contains(r#""refresh_token":"refresh""#)
        );
    }

    #[tokio::test]
    async fn temporary_refresh_failure_preserves_login_and_tokens() {
        let (url, server) = broker(503, r#"{"error":"upstream_unreachable"}"#).await;
        let actions = KickActions::new("old".into(), "refresh".into(), url);
        let error = actions.refresh("old").await.unwrap_err();
        assert!(error.downcast_ref::<AuthExpired>().is_none());
        assert_eq!(actions.access_token().await, "old");
        assert_eq!(actions.tokens.snapshot().await.refresh_token, "refresh");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn refresh_refuses_redirects_without_replaying_refresh_token() {
        let target_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_url = format!("http://{}/steal", target_listener.local_addr().unwrap());
        let target_hit = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let target_hit_flag = target_hit.clone();
        let target_task = tokio::spawn(async move {
            if let Ok((mut socket, _)) = target_listener.accept().await {
                target_hit_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ = read_http_request(&mut socket).await;
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    )
                    .await;
            }
        });

        let redirect_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let broker_url = format!("http://{}", redirect_listener.local_addr().unwrap());
        let redirect_task = tokio::spawn(async move {
            let (mut socket, _) = redirect_listener.accept().await.unwrap();
            let req = read_http_request(&mut socket).await;
            let response = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: {target_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            req
        });

        let actions = KickActions::new("old".into(), "secret-refresh".into(), broker_url);
        let err = actions.refresh("old").await.unwrap_err();
        assert!(err.downcast_ref::<AuthExpired>().is_none());
        assert!(err.to_string().contains("307"), "unexpected error: {err}");
        assert_eq!(actions.access_token().await, "old");
        assert_eq!(
            actions.tokens.snapshot().await.refresh_token,
            "secret-refresh"
        );
        let req = redirect_task.await.unwrap();
        assert!(req.contains(r#""refresh_token":"secret-refresh""#));
        assert!(
            !target_hit.load(std::sync::atomic::Ordering::SeqCst),
            "refresh must never follow redirects or replay the refresh token"
        );
        target_task.abort();
    }

    #[tokio::test]
    async fn invalid_grant_requires_login_again() {
        let (url, server) = broker(400, r#"{"error":"invalid_grant"}"#).await;
        let actions = KickActions::new("old".into(), "refresh".into(), url);
        assert!(
            actions
                .refresh("old")
                .await
                .unwrap_err()
                .downcast_ref::<AuthExpired>()
                .is_some()
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn resolve_user_id_returns_id_normalizes_input_and_leaves_broadcaster_ids_empty() {
        let (url, server) = mock_server(vec![
            (200, r#"{"data":[{"broadcaster_user_id":42}]}"#),
            (200, r#"{"data":[{"broadcaster_user_id":99}]}"#),
        ])
        .await;
        let actions = KickActions::new("tok".into(), "ref".into(), "https://broker.invalid".into())
            .with_api_base(url);

        assert_eq!(actions.resolve_user_id("  @SomeUser  ").await.unwrap(), 42);
        assert_eq!(actions.resolve_user_id("#OtherUser").await.unwrap(), 99);
        assert!(actions.broadcaster_ids.lock().unwrap().is_empty());

        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("GET /channels?slug=someuser "));
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains("authorization: bearer tok")
        );
        assert!(requests[1].starts_with("GET /channels?slug=otheruser "));
    }

    #[tokio::test]
    async fn resolve_user_id_errors_on_empty_result_or_blank_input() {
        let (url, server) = mock_server(vec![(200, r#"{"data":[]}"#)]).await;
        let actions = KickActions::new("tok".into(), "ref".into(), "https://broker.invalid".into())
            .with_api_base(url);

        let err = actions.resolve_user_id("GhostUser").await.unwrap_err();
        assert!(
            err.to_string().contains("no Kick user 'ghostuser' found"),
            "unexpected error: {err}"
        );
        assert!(actions.resolve_user_id("   ").await.is_err());
        assert!(actions.resolve_user_id("@").await.is_err());
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn resolve_user_id_retries_underscores_as_hyphens() {
        let (url, server) = mock_server(vec![
            (200, r#"{"data":[]}"#),
            (200, r#"{"data":[{"broadcaster_user_id":9001}]}"#),
        ])
        .await;
        let actions = KickActions::new("tok".into(), "ref".into(), "https://broker.invalid".into())
            .with_api_base(url);

        assert_eq!(
            actions.resolve_user_id("Some_User_Name").await.unwrap(),
            9001
        );
        assert!(actions.broadcaster_ids.lock().unwrap().is_empty());

        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("GET /channels?slug=some_user_name "));
        assert!(requests[1].starts_with("GET /channels?slug=some-user-name "));

        let (miss_url, miss_server) =
            mock_server(vec![(200, r#"{"data":[]}"#), (200, r#"{"data":[]}"#)]).await;
        let actions = KickActions::new("tok".into(), "ref".into(), "https://broker.invalid".into())
            .with_api_base(miss_url);
        let err = actions.resolve_user_id("Missing_User").await.unwrap_err();
        assert!(
            err.to_string()
                .contains("no Kick user 'missing_user' found"),
            "unexpected error: {err}"
        );
        assert_eq!(miss_server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn resolve_user_id_refreshes_token_on_401() {
        let (broker_url, broker_server) = broker(
            200,
            r#"{"access_token":"new-tok","refresh_token":"rotated-ref"}"#,
        )
        .await;
        let (api_url, api_server) = mock_server(vec![
            (401, r#"{"error":"unauthorized"}"#),
            (200, r#"{"data":[{"broadcaster_user_id":777}]}"#),
        ])
        .await;
        let actions =
            KickActions::new("old-tok".into(), "old-ref".into(), broker_url).with_api_base(api_url);

        assert_eq!(actions.resolve_user_id("target").await.unwrap(), 777);

        let api_requests = api_server.await.unwrap();
        assert!(
            api_requests[0]
                .to_ascii_lowercase()
                .contains("authorization: bearer old-tok")
        );
        assert!(
            api_requests[1]
                .to_ascii_lowercase()
                .contains("authorization: bearer new-tok")
        );
        assert!(
            broker_server
                .await
                .unwrap()
                .contains(r#""refresh_token":"old-ref""#)
        );
    }

    #[tokio::test]
    async fn broadcaster_id_cache_is_bounded_and_recovers_from_poison() {
        let actions = KickActions::new("tok".into(), "ref".into(), "https://broker.invalid".into());
        {
            let mut map = actions
                .broadcaster_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for i in 0..(MAX_CACHED_BROADCASTER_IDS + 20) {
                map.insert(format!("chan{i}"), i as u64);
            }
            assert_eq!(map.len(), MAX_CACHED_BROADCASTER_IDS);
            assert!(!map.contains_key("chan0"));
            assert_eq!(
                map.get(&format!("chan{}", MAX_CACHED_BROADCASTER_IDS + 19)),
                Some(&((MAX_CACHED_BROADCASTER_IDS + 19) as u64))
            );
        }
        // Poison the mutex and ensure `broadcaster_id` still reads cached entries cleanly.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = actions.broadcaster_ids.lock().unwrap();
            panic!("intentional poison");
        }));
        let last_slug = format!("chan{}", MAX_CACHED_BROADCASTER_IDS + 19);
        assert_eq!(
            actions.broadcaster_id(&last_slug).await.unwrap(),
            (MAX_CACHED_BROADCASTER_IDS + 19) as u64
        );
    }
}
