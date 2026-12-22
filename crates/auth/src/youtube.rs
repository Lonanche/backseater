//! YouTube login: Google's **authorization-code + PKCE** flow for desktop
//! apps, with a loopback redirect (`http://127.0.0.1:<port>`).
//!
//! Google classes desktop OAuth clients as *public*: their "client secret"
//! ships inside every installed app and isn't treated as confidential, so —
//! unlike Kick — no broker is needed; PKCE protects the code exchange. The
//! token endpoint still expects the secret, so it rides along with the id.
//!
//! The client is the built-in one compiled into release builds; the
//! `BKS_YOUTUBE_CLIENT_ID` / `BKS_YOUTUBE_CLIENT_SECRET` env vars override it
//! at runtime (how a local dev build, which has none built in, logs in).

use anyhow::{Context, anyhow};
use serde::{Deserialize, Serialize};

use crate::server;

pub const CLIENT_ID_ENV: &str = "BKS_YOUTUBE_CLIENT_ID";
pub const CLIENT_SECRET_ENV: &str = "BKS_YOUTUBE_CLIENT_SECRET";

/// The built-in desktop OAuth client, baked in at **compile time** from the
/// `BKS_BUILTIN_YOUTUBE_CLIENT_ID` / `_SECRET` build env vars (CI sets them
/// from repository secrets for release builds). Not confidential — Google
/// treats a desktop client's secret as public — but kept out of the repo so
/// forks and scrapers don't spend the project's quota. A build without them
/// (local `cargo run`, fork PRs) has no built-in client and needs the runtime
/// env vars to log in.
const DEFAULT_CLIENT_ID: &str = match option_env!("BKS_BUILTIN_YOUTUBE_CLIENT_ID") {
    Some(id) => id,
    None => "",
};
const DEFAULT_CLIENT_SECRET: &str = match option_env!("BKS_BUILTIN_YOUTUBE_CLIENT_SECRET") {
    Some(secret) => secret,
    None => "",
};

const AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";
const CHANNELS_URL: &str = "https://www.googleapis.com/youtube/v3/channels";
/// Send messages + delete messages + ban/unban (`liveChatMessages`/`liveChatBans`).
const SCOPE: &str = "https://www.googleapis.com/auth/youtube.force-ssl";
const STORE_NAME: &str = "youtube_credentials";

/// A Google OAuth desktop client (id + its non-confidential secret).
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoogleClient {
    pub id: String,
    pub secret: String,
}

impl std::fmt::Debug for GoogleClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GoogleClient")
            .field("id", &self.id)
            .field("secret", &"[REDACTED]")
            .finish()
    }
}

impl GoogleClient {
    fn is_complete(&self) -> bool {
        !self.id.trim().is_empty() && !self.secret.trim().is_empty()
    }
}

/// A logged-in YouTube session. Access tokens last ~1h, so the refresh token +
/// the client that minted it are kept to renew them.
#[derive(Clone, Serialize, Deserialize)]
pub struct Credentials {
    pub access_token: String,
    pub refresh_token: String,
    /// Unix seconds when `access_token` expires.
    pub expires_at: i64,
    /// The account's own channel (`UC…`) — what its chat messages carry.
    pub channel_id: String,
    pub channel_title: String,
    pub client: GoogleClient,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("access_token", &"[REDACTED]")
            .field("refresh_token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .field("channel_id", &self.channel_id)
            .field("channel_title", &self.channel_title)
            .field("client", &self.client)
            .finish()
    }
}

/// The client to log in with: the env override if set, else the built-in one
/// — `None` in a build that has neither.
pub fn active_client() -> Option<GoogleClient> {
    let env = GoogleClient {
        id: std::env::var(CLIENT_ID_ENV).unwrap_or_default(),
        secret: std::env::var(CLIENT_SECRET_ENV).unwrap_or_default(),
    };
    if env.is_complete() {
        return Some(env);
    }
    let built_in = GoogleClient {
        id: DEFAULT_CLIENT_ID.into(),
        secret: DEFAULT_CLIENT_SECRET.into(),
    };
    built_in.is_complete().then_some(built_in)
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
}

fn loopback_redirect_uri(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

fn authorize_url(client_id: &str, redirect_uri: &str, challenge: &str, state: &str) -> String {
    // `access_type=offline` + `prompt=consent` → Google always returns a
    // refresh token, even on a re-login of an already-consented account.
    format!(
        "{AUTHORIZE_URL}?response_type=code&client_id={}&redirect_uri={}\
         &scope={}&code_challenge={challenge}&code_challenge_method=S256\
         &state={state}&access_type=offline&prompt=consent",
        bks_core::encode_url_component(client_id),
        bks_core::encode_url_component(redirect_uri),
        bks_core::encode_url_component(SCOPE),
    )
}

/// Runs the full login: PKCE + browser consent, code exchange, own-channel
/// lookup. Fails when the Google account has no YouTube channel (it couldn't
/// chat anyway).
pub async fn login(client: GoogleClient) -> anyhow::Result<Credentials> {
    let pkce = server::PkcePair::generate();

    // RFC 8252 §7.3: Google desktop OAuth clients allow any ephemeral loopback
    // port (`127.0.0.1:0`), so port collisions never break login.
    let redirect = server::run_redirect_flow("YouTube", 0, false, "code", |port, state| {
        let redirect_uri = loopback_redirect_uri(port);
        authorize_url(&client.id, &redirect_uri, &pkce.challenge, state)
    })
    .await?;
    let redirect_uri = loopback_redirect_uri(redirect.port);

    let tokens: TokenResponse = token_request(&[
        ("grant_type", "authorization_code"),
        ("code", &redirect.value),
        ("code_verifier", &pkce.verifier),
        ("redirect_uri", &redirect_uri),
        ("client_id", &client.id),
        ("client_secret", &client.secret),
    ])
    .await
    .context("exchanging Google auth code")?;
    let refresh_token = tokens
        .refresh_token
        .context("Google returned no refresh token")?;
    let (channel_id, channel_title) = fetch_own_channel(&tokens.access_token).await?;

    Ok(Credentials {
        access_token: tokens.access_token,
        refresh_token,
        expires_at: expiry(tokens.expires_in),
        channel_id,
        channel_title,
        client,
    })
}

/// Best-effort revoke on logout, so the grant doesn't linger in the user's
/// Google account permissions.
pub async fn revoke(creds: &Credentials) {
    let result = crate::http_client()
        .post(REVOKE_URL)
        .form(&[("token", creds.refresh_token.as_str())])
        .send()
        .await
        .and_then(reqwest::Response::error_for_status);
    if let Err(err) = result {
        tracing::debug!("revoking YouTube token failed: {err:#}");
    }
}

async fn token_request(form: &[(&str, &str)]) -> anyhow::Result<TokenResponse> {
    let resp = crate::http_client()
        .post(TOKEN_URL)
        .form(form)
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(anyhow!("{status}: {}", google_error_text(&body)));
    }
    Ok(resp.json().await?)
}

/// The `error` / `error_description` of a Google OAuth error body, else the raw body.
fn google_error_text(body: &str) -> String {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return body.to_string();
    };
    match (value["error"].as_str(), value["error_description"].as_str()) {
        (Some(err), Some(desc)) => format!("{err} ({desc})"),
        (Some(err), None) => err.to_string(),
        _ => body.to_string(),
    }
}

async fn fetch_own_channel(access_token: &str) -> anyhow::Result<(String, String)> {
    let resp: serde_json::Value = crate::http_client()
        .get(CHANNELS_URL)
        .query(&[("part", "snippet"), ("mine", "true")])
        .bearer_auth(access_token)
        .send()
        .await
        .context("looking up the YouTube channel")?
        .error_for_status()
        .context("YouTube channel lookup failed")?
        .json()
        .await?;
    let item = resp["items"]
        .as_array()
        .and_then(|items| items.first())
        .context("this Google account has no YouTube channel — create one to chat")?;
    let id = item["id"].as_str().unwrap_or_default().to_string();
    let title = item["snippet"]["title"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    anyhow::ensure!(!id.is_empty(), "YouTube returned a channel without an id");
    Ok((id, title))
}

fn expiry(expires_in: Option<i64>) -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default();
    now.saturating_add(expires_in.unwrap_or(3600))
}

pub fn save(creds: &Credentials) -> anyhow::Result<()> {
    crate::store::save_secret(STORE_NAME, creds)
}

pub fn load() -> anyhow::Result<Option<Credentials>> {
    crate::store::load_secret(STORE_NAME)
}

pub fn clear() -> anyhow::Result<()> {
    crate::store::clear_secret(STORE_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_google_codes() {
        assert_eq!(server::percent_decode("4%2F0AbC-d_e"), "4/0AbC-d_e");
        assert_eq!(server::percent_decode("a+b%20c"), "a b c");
        assert_eq!(server::percent_decode("trailing%2"), "trailing%2");
    }

    #[test]
    fn google_error_text_prefers_description() {
        assert_eq!(
            google_error_text(r#"{"error":"invalid_grant","error_description":"Bad Request"}"#),
            "invalid_grant (Bad Request)"
        );
        assert_eq!(google_error_text("plain"), "plain");
    }

    #[tokio::test]
    async fn ephemeral_loopback_port_builds_matching_authorize_url() {
        let listener = server::bind(0).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_ne!(port, 0);

        let redirect = loopback_redirect_uri(port);
        assert_eq!(redirect, format!("http://127.0.0.1:{port}"));

        let url = authorize_url("cid", &redirect, "chal", "st");
        assert!(
            url.contains(&format!("redirect_uri=http%3A%2F%2F127.0.0.1%3A{port}")),
            "got: {url}"
        );
    }

    #[test]
    fn expiry_saturates_instead_of_overflowing() {
        assert_eq!(expiry(Some(i64::MAX)), i64::MAX);
        assert!(expiry(None) > 0);
    }
}
