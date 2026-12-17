//! Authenticated YouTube chat actions over the official **Data API v3**: send,
//! delete, ban/timeout, unban. Reading stays on anonymous InnerTube (no quota);
//! only these writes spend the Google project's quota (10,000 units/day by
//! default — send/delete 20, ban/unban 200, chat-id lookup 1).
//!
//! The Data API addresses a chat by its `liveChatId`, which comes from
//! `videos.list` on the live video the reader is following
//! ([`crate::seen::live_video`], else resolved fresh). Message ids differ from
//! InnerTube's, so a delete re-finds the message via `liveChatMessages.list` by
//! author + timestamp. Unbans need the ban resource id that only the ban
//! response carries, so only bans made this session can be lifted here.
//!
//! The access token lasts ~1h: it's refreshed shortly before expiry and once
//! more on a `401`; a refresh refused with `invalid_grant` is [`AuthExpired`].

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use bks_core::BoundedMap;
use bks_platform::transport::{OAuthTokenManager, OAuthTokens, RefreshError, RefreshedTokens};
use serde_json::{Value, json};

const API: &str = "https://www.googleapis.com/youtube/v3";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
/// YouTube rejects chat messages longer than this.
pub const MAX_MESSAGE_CHARS: usize = 200;
/// How long a resolved `liveChatId` is trusted before re-checking (a chat-gone
/// error drops it sooner).
const CHAT_ID_TTL: Duration = Duration::from_secs(600);
/// How far a Data API message's `publishedAt` may sit from InnerTube's
/// timestamp and still count as the same message.
const MATCH_WINDOW_SECS: i64 = 10;
/// Cap for cached `source -> liveChatId` entries.
const MAX_CHAT_IDS: usize = 512;
/// Cap for cached `(liveChatId, channelId) -> banId` entries.
const MAX_BANS: usize = 512;

/// Called after a token refresh with `(access_token, refresh_token, expires_at)`
/// so the caller can persist the renewed login.
pub type OnRefreshed = Arc<dyn Fn(String, String, i64) + Send + Sync>;

/// The refresh token was refused (revoked/expired grant) — log out of YouTube.
#[derive(Debug)]
pub struct AuthExpired;

impl std::fmt::Display for AuthExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("YouTube login expired — please log in again (Settings → Account)")
    }
}

impl std::error::Error for AuthExpired {}

/// Authenticated YouTube client for one logged-in account.
pub struct YoutubeActions {
    client: reqwest::Client,
    token_url: String,
    tokens: OAuthTokenManager,
    client_id: String,
    client_secret: String,
    /// source → (video id, liveChatId, when resolved).
    chat_ids: std::sync::Mutex<BoundedMap<String, (String, String, Instant)>>,
    /// (liveChatId, banned channel id) → ban resource id, for unban.
    bans: std::sync::Mutex<BoundedMap<(String, String), String>>,
}

impl YoutubeActions {
    pub fn new(
        access_token: String,
        refresh_token: String,
        expires_at: i64,
        client_id: String,
        client_secret: String,
    ) -> Self {
        Self::with_token_url(
            access_token,
            refresh_token,
            expires_at,
            client_id,
            client_secret,
            TOKEN_URL.to_string(),
        )
    }

    fn with_token_url(
        access_token: String,
        refresh_token: String,
        expires_at: i64,
        client_id: String,
        client_secret: String,
        token_url: String,
    ) -> Self {
        Self {
            client: bks_core::http::shared_client().clone(),
            token_url,
            tokens: OAuthTokenManager::new(OAuthTokens {
                access_token,
                refresh_token,
                expires_at: Some(expires_at),
            }),
            client_id,
            client_secret,
            chat_ids: std::sync::Mutex::new(BoundedMap::new(MAX_CHAT_IDS)),
            bans: std::sync::Mutex::new(BoundedMap::new(MAX_BANS)),
        }
    }

    pub fn set_on_refreshed(&self, cb: OnRefreshed) {
        self.tokens.set_on_refreshed(Arc::new(move |tokens| {
            cb(
                tokens.access_token,
                tokens.refresh_token,
                tokens.expires_at.unwrap_or_default(),
            );
        }));
    }

    /// Posts `text` to `source`'s live chat.
    pub async fn send(&self, source: &str, text: &str) -> anyhow::Result<()> {
        let chars = text.chars().count();
        anyhow::ensure!(
            chars <= MAX_MESSAGE_CHARS,
            "YouTube messages are limited to {MAX_MESSAGE_CHARS} characters (this one has {chars})"
        );
        self.with_chat(source, |chat_id| {
            let body = json!({
                "snippet": {
                    "liveChatId": chat_id,
                    "type": "textMessageEvent",
                    "textMessageDetails": { "messageText": text },
                }
            });
            async move {
                self.call(
                    reqwest::Method::POST,
                    "liveChat/messages",
                    &[("part", "snippet")],
                    Some(body),
                )
                .await
                .map(drop)
            }
        })
        .await
    }

    /// Reads `source`'s live chat from the official API into `tx` until the
    /// chat ends (`Ok(true)`), `tx` closes (`Ok(false)`), or an error that
    /// retrying won't fix. Lines at or before `cutoff` are skipped.
    pub async fn stream_chat(
        &self,
        source: &str,
        tx: &bks_platform::ChatSink,
        cutoff: Option<chrono::DateTime<chrono::Utc>>,
    ) -> anyhow::Result<bool> {
        let chat_id = self.live_chat_id(source).await?;
        let stopped = crate::official::stream_chat(self, source, &chat_id, tx, cutoff).await?;
        Ok(matches!(stopped, crate::official::Stopped::ChatEnded))
    }

    /// Deletes a chat message. One shown by the official feed carries the Data
    /// API's id and is deleted directly; one from the InnerTube reader is first
    /// re-found in `liveChatMessages.list` by author + time (the two id
    /// schemes differ).
    pub async fn delete_message(&self, source: &str, message_id: &str) -> anyhow::Result<()> {
        let seen = crate::seen::message(message_id).context(
            "that message is no longer known — only messages seen this session can be deleted",
        )?;
        if seen.official {
            return self
                .with_chat(source, |_| async move {
                    self.call(
                        reqwest::Method::DELETE,
                        "liveChat/messages",
                        &[("id", message_id)],
                        None,
                    )
                    .await
                    .map(drop)
                })
                .await;
        }
        self.with_chat(source, |chat_id| {
            let seen = seen.clone();
            async move {
                let list = self
                    .call(
                        reqwest::Method::GET,
                        "liveChat/messages",
                        &[
                            ("liveChatId", chat_id.as_str()),
                            ("part", "snippet,authorDetails"),
                            ("maxResults", "2000"),
                        ],
                        None,
                    )
                    .await?;
                let id = find_message(&list, message_id, &seen)
                    .context("couldn't find that message in YouTube's recent chat (too old?)")?;
                self.call(
                    reqwest::Method::DELETE,
                    "liveChat/messages",
                    &[("id", id.as_str())],
                    None,
                )
                .await
                .map(drop)
            }
        })
        .await
    }

    /// Bans `channel_id` from `source`'s chat — permanently, or for
    /// `duration_secs` (a timeout).
    pub async fn ban(
        &self,
        source: &str,
        channel_id: &str,
        duration_secs: Option<u32>,
    ) -> anyhow::Result<()> {
        self.with_chat(source, |chat_id| async move {
            let mut snippet = json!({
                "liveChatId": chat_id,
                "type": if duration_secs.is_some() { "temporary" } else { "permanent" },
                "bannedUserDetails": { "channelId": channel_id },
            });
            if let Some(secs) = duration_secs {
                snippet["banDurationSeconds"] = json!(secs);
            }
            let resp = self
                .call(
                    reqwest::Method::POST,
                    "liveChat/bans",
                    &[("part", "snippet")],
                    Some(json!({ "snippet": snippet })),
                )
                .await?;
            if let Some(ban_id) = resp["id"].as_str() {
                self.bans.lock().unwrap_or_else(|e| e.into_inner()).insert(
                    (chat_id.clone(), channel_id.to_string()),
                    ban_id.to_string(),
                );
            }
            Ok(())
        })
        .await
    }

    /// Lifts a ban/timeout this session placed on `channel_id`.
    pub async fn unban(&self, source: &str, channel_id: &str) -> anyhow::Result<()> {
        self.with_chat(source, |chat_id| async move {
            let ban_id = self
                .bans
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&(chat_id.clone(), channel_id.to_string()))
                .context(
                    "YouTube only lets an app lift bans it made itself — this user wasn't \
                     banned from Backseater this session (unban them on youtube.com)",
                )?;
            self.call(
                reqwest::Method::DELETE,
                "liveChat/bans",
                &[("id", ban_id.as_str())],
                None,
            )
            .await
            .map(drop)
        })
        .await
    }

    /// Runs `op` with `source`'s `liveChatId`; if YouTube says that chat is
    /// gone (the stream restarted), re-resolves once and retries.
    async fn with_chat<F, Fut>(&self, source: &str, op: F) -> anyhow::Result<()>
    where
        F: Fn(String) -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<()>>,
    {
        let chat_id = self.live_chat_id(source).await?;
        match op(chat_id).await {
            Err(err) if is_chat_gone(&err) => {
                self.chat_ids
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(source);
                let chat_id = self.live_chat_id(source).await?;
                op(chat_id).await
            }
            other => other,
        }
    }

    pub(crate) async fn live_chat_id(&self, source: &str) -> anyhow::Result<String> {
        let reader_video = crate::seen::live_video(source);
        if let Some((video, chat, at)) = self
            .chat_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(source)
        {
            let same_video = reader_video.as_deref().is_none_or(|v| v == video);
            if same_video && at.elapsed() < CHAT_ID_TTL {
                return Ok(chat.clone());
            }
        }
        let video_id = match reader_video {
            Some(id) => id,
            None => crate::resolve::resolve_live_video_id(source)
                .await
                .context("this YouTube channel isn't live right now")?,
        };
        let resp = self
            .call(
                reqwest::Method::GET,
                "videos",
                &[("part", "liveStreamingDetails"), ("id", video_id.as_str())],
                None,
            )
            .await?;
        let chat_id = resp["items"][0]["liveStreamingDetails"]["activeLiveChatId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("this stream has no active live chat")?
            .to_string();
        self.chat_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                source.to_string(),
                (video_id, chat_id.clone(), Instant::now()),
            );
        Ok(chat_id)
    }

    /// One Data API call; refreshes the token first when it's about to expire
    /// and retries once on a `401`.
    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> anyhow::Result<Value> {
        let mut token = self.fresh_token().await?;
        for attempt in 0..2 {
            let mut req = self
                .client
                .request(method.clone(), format!("{API}/{path}"))
                .query(query)
                .bearer_auth(&token);
            if let Some(body) = &body {
                req = req.json(body);
            }
            let resp = req.send().await.context("calling the YouTube API")?;
            let status = resp.status();
            if status == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                token = self.refresh(&token).await?;
                continue;
            }
            let text = resp.text().await.unwrap_or_default();
            if !status.is_success() {
                return Err(api_error(status, &text));
            }
            if text.trim().is_empty() {
                return Ok(Value::Null);
            }
            return serde_json::from_str(&text).context("parsing YouTube API response");
        }
        unreachable!("the loop returns on its second attempt")
    }

    pub(crate) async fn fresh_token(&self) -> anyhow::Result<String> {
        self.tokens
            .fresh_token(|rt| self.exchange_refresh_token(rt))
            .await
            .map_err(map_refresh_error)
    }

    /// Refreshes after a rejected token (unless already replaced meanwhile).
    pub(crate) async fn force_refresh(&self, stale: &str) -> anyhow::Result<String> {
        self.refresh(stale).await
    }

    /// Refreshes unless another caller already replaced `stale` meanwhile.
    async fn refresh(&self, stale: &str) -> anyhow::Result<String> {
        self.tokens
            .refresh_if_stale(stale, |rt| self.exchange_refresh_token(rt))
            .await
            .map_err(map_refresh_error)
    }

    /// Exchanges `refresh_token` via `no_redirect_client()` so credentials are
    /// never replayed across HTTP redirects.
    async fn exchange_refresh_token(
        &self,
        refresh_token: String,
    ) -> Result<RefreshedTokens, RefreshError> {
        let resp = bks_core::http::no_redirect_client()
            .post(&self.token_url)
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token.as_str()),
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
            ])
            .send()
            .await
            .context("refreshing the YouTube token")
            .map_err(RefreshError::Transient)?;
        let status = resp.status();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            if body["error"].as_str() == Some("invalid_grant") {
                return Err(RefreshError::Expired);
            }
            return Err(RefreshError::Transient(anyhow!(
                "refreshing the YouTube token failed: {status} {body}"
            )));
        }
        let access_token = body["access_token"]
            .as_str()
            .context("token refresh returned no access token")
            .map_err(RefreshError::Transient)?
            .to_string();
        let rotated = body["refresh_token"].as_str().map(str::to_string);
        let expires_at = Some(now_secs() + body["expires_in"].as_i64().unwrap_or(3600));
        Ok(RefreshedTokens {
            access_token,
            refresh_token: rotated,
            expires_at,
        })
    }
}

fn map_refresh_error(err: RefreshError) -> anyhow::Error {
    match err {
        RefreshError::Expired => anyhow!(AuthExpired),
        RefreshError::Transient(err) => err,
    }
}

/// A Data API error with Google's message + reason, plus a plain-language hint
/// for the common ones.
#[derive(Debug)]
struct ApiError {
    status: reqwest::StatusCode,
    reason: String,
    message: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let hint = match self.reason.as_str() {
            "quotaExceeded" | "dailyLimitExceeded" => {
                " — Backseater's shared daily YouTube quota is used up (it resets at \
                 midnight Pacific time)"
            }
            "forbidden" | "insufficientPermissions" => {
                " — YouTube won't let this account do that here (moderation needs the \
                 channel owner or a moderator; chatting can be restricted or members-only)"
            }
            "liveChatEnded" => " — this stream's chat has ended",
            "liveChatDisabled" => " — chat is disabled on this stream",
            "rateLimitExceeded" => " — sending too fast, slow down",
            _ => "",
        };
        write!(
            f,
            "YouTube {}: {}{hint}",
            self.status.as_u16(),
            self.message
        )
    }
}

impl std::error::Error for ApiError {}

fn api_error(status: reqwest::StatusCode, body: &str) -> anyhow::Error {
    let value: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let err = &value["error"];
    anyhow!(ApiError {
        status,
        reason: err["errors"][0]["reason"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        message: err["message"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| body.chars().take(200).collect()),
    })
}

fn is_chat_gone(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ApiError>().is_some_and(|e| {
        matches!(
            e.reason.as_str(),
            "liveChatEnded" | "liveChatNotFound" | "liveChatDisabled"
        )
    })
}

/// The Data API id of the message the reader knows as `innertube_id`: an exact
/// id match if the two ever coincide, else the same author's message closest
/// in time (within [`MATCH_WINDOW_SECS`]), text-equal ones first.
fn find_message(
    list: &Value,
    innertube_id: &str,
    seen: &crate::seen::SeenMessage,
) -> Option<String> {
    let items = list["items"].as_array()?;
    if let Some(item) = items
        .iter()
        .find(|i| i["id"].as_str() == Some(innertube_id))
    {
        return item["id"].as_str().map(str::to_string);
    }
    items
        .iter()
        .filter(|i| i["authorDetails"]["channelId"].as_str() == Some(&seen.author_channel_id))
        .filter_map(|i| {
            let published = i["snippet"]["publishedAt"]
                .as_str()
                .and_then(bks_core::parse_rfc3339)?;
            let gap = (published - seen.timestamp).num_seconds().abs();
            (gap <= MATCH_WINDOW_SECS).then(|| {
                let text_differs = i["snippet"]["displayMessage"].as_str().map(str::trim)
                    != Some(seen.text.trim());
                ((text_differs, gap), i["id"].as_str())
            })
        })
        .min_by_key(|(key, _)| *key)
        .and_then(|(_, id)| id.map(str::to_string))
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(text: &str, at: &str) -> crate::seen::SeenMessage {
        crate::seen::SeenMessage {
            author_channel_id: "UCauthor".into(),
            timestamp: bks_core::parse_rfc3339(at).unwrap(),
            text: text.into(),
            official: false,
        }
    }

    fn item(id: &str, author: &str, at: &str, text: &str) -> Value {
        json!({
            "id": id,
            "snippet": { "publishedAt": at, "displayMessage": text },
            "authorDetails": { "channelId": author },
        })
    }

    #[test]
    fn finds_by_author_time_and_text() {
        let list = json!({ "items": [
            item("LCC.other", "UCother", "2026-11-08T12:00:01Z", "hi"),
            item("LCC.early", "UCauthor", "2026-11-08T12:00:00Z", "first"),
            item("LCC.same", "UCauthor", "2026-11-08T12:00:03Z", "hi"),
            item("LCC.late", "UCauthor", "2026-11-08T12:05:00Z", "hi"),
        ]});
        let target = seen("hi", "2026-11-08T12:00:02Z");
        assert_eq!(
            find_message(&list, "Chw…", &target).as_deref(),
            Some("LCC.same")
        );
    }

    #[test]
    fn exact_id_wins_and_out_of_window_misses() {
        let list = json!({ "items": [
            item("abc", "UCother", "2026-11-08T13:00:00Z", "x"),
            item("LCC.late", "UCauthor", "2026-11-08T12:05:00Z", "hi"),
        ]});
        let target = seen("hi", "2026-11-08T12:00:00Z");
        assert_eq!(find_message(&list, "abc", &target).as_deref(), Some("abc"));
        assert_eq!(find_message(&list, "zzz", &target), None);
    }

    #[test]
    fn api_errors_carry_reason_hints() {
        let err = api_error(
            reqwest::StatusCode::FORBIDDEN,
            r#"{"error":{"code":403,"message":"Quota exceeded.","errors":[{"reason":"quotaExceeded"}]}}"#,
        );
        assert!(format!("{err}").contains("quota is used up"));
        assert!(!is_chat_gone(&err));
        let gone = api_error(
            reqwest::StatusCode::FORBIDDEN,
            r#"{"error":{"message":"ended","errors":[{"reason":"liveChatEnded"}]}}"#,
        );
        assert!(is_chat_gone(&gone));
    }

    #[test]
    fn chat_ids_and_bans_caches_are_bounded() {
        let actions = YoutubeActions::new(
            "access".into(),
            "refresh".into(),
            now_secs() + 3600,
            "cid".into(),
            "csecret".into(),
        );
        {
            let mut chat_ids = actions.chat_ids.lock().unwrap();
            for i in 0..(MAX_CHAT_IDS + 20) {
                chat_ids.insert(
                    format!("src-{i}"),
                    (format!("vid-{i}"), format!("chat-{i}"), Instant::now()),
                );
            }
            assert_eq!(chat_ids.len(), MAX_CHAT_IDS);
            assert!(chat_ids.get("src-0").is_none());
            assert!(
                chat_ids
                    .get(&format!("src-{}", MAX_CHAT_IDS + 19))
                    .is_some()
            );
        }
        {
            let mut bans = actions.bans.lock().unwrap();
            for i in 0..(MAX_BANS + 20) {
                bans.insert((format!("chat-{i}"), format!("UC{i}")), format!("ban-{i}"));
            }
            assert_eq!(bans.len(), MAX_BANS);
            assert!(bans.get(&("chat-0".into(), "UC0".into())).is_none());
        }
    }

    async fn spawn_one_shot_json(
        status_line: &'static str,
        body: &'static str,
    ) -> (String, tokio::task::JoinHandle<usize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let response = format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let handle = tokio::spawn(async move {
            let mut hits = 0usize;
            if let Ok((mut stream, _)) = listener.accept().await {
                hits += 1;
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
            hits
        });
        (format!("http://{addr}/token"), handle)
    }

    #[tokio::test]
    async fn refresh_refuses_redirects_and_never_replays_credentials() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target.local_addr().unwrap();
        let target_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let target_hits_clone = Arc::clone(&target_hits);
        let target_task = tokio::spawn(async move {
            if let Ok((mut s, _)) = target.accept().await {
                target_hits_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                    .await;
            }
        });

        let redirect_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect_addr = redirect_listener.local_addr().unwrap();
        let redirect_response = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{target_addr}/steal\r\nContent-Length: 0\r\n\r\n"
        );
        let redirect_task = tokio::spawn(async move {
            if let Ok((mut s, _)) = redirect_listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(redirect_response.as_bytes()).await;
                let _ = s.shutdown().await;
            }
        });

        let actions = YoutubeActions::with_token_url(
            "stale-access".into(),
            "secret-refresh".into(),
            now_secs() - 10,
            "cid".into(),
            "csecret".into(),
            format!("http://{redirect_addr}/token"),
        );

        let err = actions.fresh_token().await.unwrap_err();
        assert!(format!("{err:#}").contains("307"));
        assert!(err.downcast_ref::<AuthExpired>().is_none());
        let _ = redirect_task.await;
        target_task.abort();
        assert_eq!(
            target_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "redirect target must never receive replayed refresh credentials"
        );
    }

    #[tokio::test]
    async fn refresh_drops_token_lock_before_on_refreshed_and_maps_invalid_grant() {
        let (url, server) = spawn_one_shot_json(
            "200 OK",
            r#"{"access_token":"new-access","refresh_token":"new-refresh","expires_in":3600}"#,
        )
        .await;
        let actions = Arc::new(YoutubeActions::with_token_url(
            "old-access".into(),
            "old-refresh".into(),
            now_secs() - 10,
            "cid".into(),
            "csecret".into(),
            url,
        ));

        let cb_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cb_ran_clone = Arc::clone(&cb_ran);
        let actions_for_cb = Arc::clone(&actions);
        let handle = tokio::runtime::Handle::current();
        actions.set_on_refreshed(Arc::new(move |access, refresh, expires_at| {
            assert_eq!(access, "new-access");
            assert_eq!(refresh, "new-refresh");
            assert!(expires_at > now_secs());
            // Verify token lock is already released: reading snapshot on another
            // task completes immediately without deadlocking.
            let actions_inner = Arc::clone(&actions_for_cb);
            let handle_inner = handle.clone();
            let snap = std::thread::spawn(move || {
                handle_inner.block_on(async move {
                    tokio::time::timeout(Duration::from_secs(2), actions_inner.tokens.snapshot())
                        .await
                        .expect("token lock must be dropped before invoking on_refreshed")
                })
            })
            .join()
            .unwrap();
            assert_eq!(snap.access_token, "new-access");
            cb_ran_clone.store(true, std::sync::atomic::Ordering::SeqCst);
        }));

        let tok = actions.fresh_token().await.unwrap();
        assert_eq!(tok, "new-access");
        assert!(cb_ran.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(server.await.unwrap(), 1);

        // Verify invalid_grant maps to AuthExpired.
        let (bad_url, bad_server) =
            spawn_one_shot_json("400 Bad Request", r#"{"error":"invalid_grant"}"#).await;
        let expired_actions = YoutubeActions::with_token_url(
            "old-access".into(),
            "revoked-refresh".into(),
            now_secs() - 10,
            "cid".into(),
            "csecret".into(),
            bad_url,
        );
        let err = expired_actions.fresh_token().await.unwrap_err();
        assert!(err.downcast_ref::<AuthExpired>().is_some());
        assert_eq!(bad_server.await.unwrap(), 1);
    }
}
