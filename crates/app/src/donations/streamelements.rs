//! Real-time StreamElements tip client using the Astro WebSocket gateway
//! (`wss://astro.streamelements.com`) and the `/kappa/v2/channels/me` endpoint
//! to resolve the streamer's Channel ID from their JWT token automatically.
//!
//! Subscribes to both `channel.tips` (live completed tips) and
//! `channel.activities` (filtered to `type == "tip"`, which also carries
//! dashboard "Simulate / Test Tip" alerts), deduplicating by tip `_id` and a
//! short-window fingerprint so real tips never double-fire.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use bks_core::Platform;
use bks_platform::DonationProvider;
use bks_platform::transport::{KeepaliveAction, WsKeepalive};
use chrono::{DateTime, Utc};
use futures::{SinkExt, StreamExt};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use super::{
    DonationEvent, ProviderConnectionState, SeenIds, donation_to_chat_event, format_currency,
    parse_amount, percent_encode, update_provider_status,
};
use crate::source_hub::EventSink;

const SE_CHANNELS_ME_URL: &str = "https://api.streamelements.com/kappa/v2/channels/me";
const SE_ASTRO_WS_URL: &str = "wss://astro.streamelements.com";
const ASTRO_IDLE_PING: Duration = Duration::from_secs(60);
const ASTRO_PONG_GRACE: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChannelIdentity {
    pub id: String,
    pub display_name: String,
}

#[derive(Debug, PartialEq)]
pub(crate) enum AstroFrame {
    Welcome,
    Response {
        nonce: String,
        error: Option<String>,
    },
    Tip(DonationEvent),
    ReconnectToken(String),
    Ignore,
}

/// Parses the JSON returned by `GET /kappa/v2/channels/me`.
pub(crate) fn parse_channel_me(bytes: &[u8]) -> anyhow::Result<ChannelIdentity> {
    let val: serde_json::Value = serde_json::from_slice(bytes)?;
    let id = val
        .get("_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("StreamElements response missing channel _id"))?
        .to_string();
    let display_name = val
        .get("displayName")
        .or_else(|| val.get("username"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("StreamElements")
        .to_string();
    Ok(ChannelIdentity { id, display_name })
}

/// Parses one JSON text frame from `wss://astro.streamelements.com`.
pub(crate) fn parse_astro_frame(text: &str) -> AstroFrame {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(text) else {
        return AstroFrame::Ignore;
    };
    let Some(frame_type) = val.get("type").and_then(|v| v.as_str()) else {
        return AstroFrame::Ignore;
    };
    match frame_type {
        "welcome" => AstroFrame::Welcome,
        "response" => {
            let nonce = val
                .get("nonce")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let error = val
                .get("error")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    val.get("error")
                        .filter(|v| !v.is_null() && **v != serde_json::Value::Bool(false))
                        .map(|v| v.to_string())
                });
            AstroFrame::Response { nonce, error }
        }
        "message" => {
            let topic = val
                .get("topic")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let outer_id = val.get("id").and_then(|v| v.as_str()).unwrap_or_default();
            let outer_ts = val
                .get("ts")
                .and_then(|v| v.as_str())
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&Utc));
            let Some(data) = val.get("data") else {
                return AstroFrame::Ignore;
            };
            let tip = match topic {
                "channel.tips" => parse_tips_topic(data, outer_id, outer_ts),
                "channel.activities" => parse_activities_topic(data, outer_id, outer_ts),
                _ => None,
            };
            tip.map_or(AstroFrame::Ignore, AstroFrame::Tip)
        }
        "disconnect" | "reconnect" => val
            .get("data")
            .and_then(|d| d.get("reconnect_token"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|t| AstroFrame::ReconnectToken(t.to_string()))
            .unwrap_or(AstroFrame::Ignore),
        _ => AstroFrame::Ignore,
    }
}

fn parse_tips_topic(
    data: &serde_json::Value,
    outer_id: &str,
    outer_ts: Option<DateTime<Utc>>,
) -> Option<DonationEvent> {
    if let Some(status) = data.get("status").and_then(|v| v.as_str())
        && !status.is_empty()
        && !status.eq_ignore_ascii_case("success")
    {
        return None;
    }
    let donation = data.get("donation").unwrap_or(data);
    let donor = donation
        .get("user")
        .and_then(|u| {
            u.get("username")
                .or_else(|| u.get("displayName"))
                .or_else(|| u.get("name"))
                .and_then(|v| v.as_str())
        })
        .or_else(|| donation.get("username").and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Anonymous")
        .to_string();

    let amount = donation.get("amount").and_then(parse_amount)?;
    let currency = donation
        .get("currency")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("USD");

    let message = donation
        .get("message")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let is_test = data
        .get("isMock")
        .or_else(|| data.get("isTest"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let id = data
        .get("_id")
        .or_else(|| data.get("transactionId"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(outer_id)
        .to_string();

    let timestamp = data
        .get("createdAt")
        .and_then(|v| v.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .or(outer_ts)
        .unwrap_or_else(Utc::now);

    Some(DonationEvent {
        provider: DonationProvider::StreamElements,
        id,
        donor,
        amount_formatted: format_currency(amount, currency),
        message,
        timestamp,
        is_test,
    })
}

fn parse_activities_topic(
    data: &serde_json::Value,
    outer_id: &str,
    outer_ts: Option<DateTime<Utc>>,
) -> Option<DonationEvent> {
    let kind = data.get("type").and_then(|v| v.as_str())?;
    if !kind.eq_ignore_ascii_case("tip") {
        return None;
    }
    let inner = data.get("data")?;
    let donor = inner
        .get("displayName")
        .or_else(|| inner.get("username"))
        .or_else(|| inner.get("name"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Anonymous")
        .to_string();

    let amount = inner.get("amount").and_then(parse_amount)?;
    let currency = inner
        .get("currency")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("USD");

    let message = inner
        .get("message")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let is_test = data
        .get("isMock")
        .or_else(|| inner.get("isMock"))
        .or_else(|| data.get("isTest"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let id = data
        .get("activityId")
        .or_else(|| data.get("_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(outer_id)
        .to_string();

    let timestamp = data
        .get("createdAt")
        .and_then(|v| v.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .or(outer_ts)
        .unwrap_or_else(Utc::now);

    Some(DonationEvent {
        provider: DonationProvider::StreamElements,
        id,
        donor,
        amount_formatted: format_currency(amount, currency),
        message,
        timestamp,
        is_test,
    })
}

/// Short-window content deduper so subscribing to both `channel.tips` and
/// `channel.activities` cannot emit a duplicate even if the two payloads carry
/// different outer IDs.
#[derive(Default)]
struct TipDeduper {
    ids: SeenIds,
    recent_fingerprints: VecDeque<(String, Instant)>,
}

impl TipDeduper {
    fn accept(&mut self, ev: &DonationEvent) -> bool {
        if !ev.id.is_empty() && !self.ids.insert(&ev.id) {
            return false;
        }
        let now = Instant::now();
        while self
            .recent_fingerprints
            .front()
            .is_some_and(|(_, at)| now.duration_since(*at) > Duration::from_secs(8))
        {
            self.recent_fingerprints.pop_front();
        }
        let fp = format!(
            "{}|{}|{}",
            ev.donor.to_lowercase(),
            ev.amount_formatted,
            ev.message.as_deref().unwrap_or("")
        );
        if self.recent_fingerprints.iter().any(|(k, _)| *k == fp) {
            return false;
        }
        self.recent_fingerprints.push_back((fp, now));
        true
    }
}

enum ResolveError {
    Auth(String),
    Transient(String),
}

async fn resolve_channel(
    client: &reqwest::Client,
    jwt: &str,
) -> Result<ChannelIdentity, ResolveError> {
    let resp = client
        .get(SE_CHANNELS_ME_URL)
        .bearer_auth(jwt)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|err| ResolveError::Transient(format!("request failed: {err}")))?;

    let status = resp.status();
    if matches!(status.as_u16(), 401 | 403) {
        return Err(ResolveError::Auth(
            "Invalid StreamElements JWT token".into(),
        ));
    }
    if !status.is_success() {
        return Err(ResolveError::Transient(format!("HTTP {status}")));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|err| ResolveError::Transient(format!("reading response: {err}")))?;
    parse_channel_me(&bytes).map_err(|err| ResolveError::Transient(format!("{err:#}")))
}

/// Returns whether a StreamElements Astro subscribe error explicitly signals an
/// authentication/token rejection rather than a transient gateway failure.
fn is_auth_rejection_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    [
        "unauthorized",
        "unauthenticated",
        "forbidden",
        "invalid token",
        "invalid jwt",
        "invalid_token",
        "invalid_jwt",
        "expired token",
        "token expired",
        "jwt expired",
        "expired jwt",
        "jwt malformed",
        "malformed jwt",
        "malformed token",
        "bad token",
        "authentication failed",
        "auth failed",
        "not authorized",
        "access denied",
        "permission denied",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| matches!(word, "401" | "403"))
}

enum SessionOutcome {
    Reconnect {
        reason: String,
        reconnect_token: Option<String>,
    },
    FatalAuth(String),
    Closed,
}

/// Runs the StreamElements Astro listener until the sink closes, the task is
/// aborted, or StreamElements rejects the JWT token.
pub(crate) async fn run(
    jwt: String,
    platform: Platform,
    sink: EventSink,
    status_tx: watch::Sender<super::DonationStatus>,
) {
    let client = bks_core::http::shared_client();

    let mut backoff = Duration::from_secs(2);
    let mut identity: Option<ChannelIdentity> = None;
    let mut reconnect_token: Option<String> = None;
    let mut deduper = TipDeduper::default();

    loop {
        if sink.is_closed() {
            return;
        }
        update_provider_status(
            &status_tx,
            DonationProvider::StreamElements,
            ProviderConnectionState::Connecting,
        );

        let channel = match &identity {
            Some(ch) => ch.clone(),
            None => match resolve_channel(client, &jwt).await {
                Ok(ch) => {
                    identity = Some(ch.clone());
                    ch
                }
                Err(ResolveError::Auth(msg)) => {
                    tracing::warn!("StreamElements JWT auth failed: {msg}");
                    update_provider_status(
                        &status_tx,
                        DonationProvider::StreamElements,
                        ProviderConnectionState::Error(msg),
                    );
                    return;
                }
                Err(ResolveError::Transient(reason)) => {
                    tracing::warn!(
                        "StreamElements channel lookup failed ({reason}); retrying in {}s",
                        backoff.as_secs()
                    );
                    update_provider_status(
                        &status_tx,
                        DonationProvider::StreamElements,
                        ProviderConnectionState::Error(format!("Retrying ({reason})")),
                    );
                    tokio::select! {
                        _ = sink.closed() => return,
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                    continue;
                }
            },
        };

        let started = tokio::time::Instant::now();
        match run_once(
            &jwt,
            &channel,
            reconnect_token.as_deref(),
            platform,
            &sink,
            &status_tx,
            &mut deduper,
        )
        .await
        {
            SessionOutcome::Closed => return,
            SessionOutcome::FatalAuth(msg) => {
                tracing::warn!("StreamElements Astro auth failed: {msg}");
                update_provider_status(
                    &status_tx,
                    DonationProvider::StreamElements,
                    ProviderConnectionState::Error(msg),
                );
                return;
            }
            SessionOutcome::Reconnect {
                reason,
                reconnect_token: next_tok,
            } => {
                reconnect_token = next_tok;
                if started.elapsed() >= Duration::from_secs(30) {
                    backoff = Duration::from_secs(2);
                }
                tracing::warn!(
                    "StreamElements Astro disconnected ({reason}); retrying in {}s",
                    backoff.as_secs()
                );
                update_provider_status(
                    &status_tx,
                    DonationProvider::StreamElements,
                    ProviderConnectionState::Error(format!("Reconnecting ({reason})")),
                );
                tokio::select! {
                    _ = sink.closed() => return,
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        }
    }
}

async fn run_once(
    jwt: &str,
    channel: &ChannelIdentity,
    reconnect_token: Option<&str>,
    platform: Platform,
    sink: &EventSink,
    status_tx: &watch::Sender<super::DonationStatus>,
    deduper: &mut TipDeduper,
) -> SessionOutcome {
    let url = match reconnect_token {
        Some(tok) => format!("{SE_ASTRO_WS_URL}/?reconnect_token={}", percent_encode(tok)),
        None => SE_ASTRO_WS_URL.to_string(),
    };

    let (mut ws, _) = match tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async(&url),
    )
    .await
    {
        Ok(Ok(conn)) => conn,
        Ok(Err(err)) => {
            return SessionOutcome::Reconnect {
                reason: format!("connect failed: {err}"),
                reconnect_token: None,
            };
        }
        Err(_) => {
            return SessionOutcome::Reconnect {
                reason: "connection timed out".into(),
                reconnect_token: None,
            };
        }
    };

    let mut next_reconnect_token: Option<String> = None;
    let mut pending_outgoing: VecDeque<WsMessage> = VecDeque::new();
    let mut sub_ok_count = 0u8;
    let mut sub_err_count = 0u8;
    let mut auth_err: Option<String> = None;
    let mut keepalive = WsKeepalive::new(ASTRO_IDLE_PING, ASTRO_PONG_GRACE);
    let keepalive_sleep = keepalive.sleep();
    tokio::pin!(keepalive_sleep);

    loop {
        while let Some(msg) = pending_outgoing.pop_front() {
            if let Err(err) = ws.send(msg).await {
                return SessionOutcome::Reconnect {
                    reason: format!("send failed: {err}"),
                    reconnect_token: next_reconnect_token,
                };
            }
        }

        tokio::select! {
            biased;
            _ = sink.closed() => {
                let _ = ws.close(None).await;
                return SessionOutcome::Closed;
            }
            frame = ws.next() => {
                keepalive.on_activity();
                let Some(frame) = frame else {
                    return SessionOutcome::Reconnect {
                        reason: "socket closed".into(),
                        reconnect_token: next_reconnect_token,
                    };
                };
                match frame {
                    Ok(WsMessage::Text(text)) => match parse_astro_frame(&text) {
                        AstroFrame::Welcome => {
                            for (nonce, topic) in [
                                ("bks-tips", "channel.tips"),
                                ("bks-acts", "channel.activities"),
                            ] {
                                let payload = serde_json::json!({
                                    "type": "subscribe",
                                    "nonce": nonce,
                                    "data": {
                                        "topic": topic,
                                        "room": channel.id,
                                        "token": jwt,
                                        "token_type": "jwt",
                                    }
                                });
                                pending_outgoing.push_back(WsMessage::Text(payload.to_string().into()));
                            }
                        }
                        AstroFrame::Response { error: None, .. } => {
                            sub_ok_count = sub_ok_count.saturating_add(1);
                            update_provider_status(
                                status_tx,
                                DonationProvider::StreamElements,
                                ProviderConnectionState::Connected {
                                    detail: Some(channel.display_name.clone()),
                                },
                            );
                        }
                        AstroFrame::Response {
                            nonce,
                            error: Some(err),
                        } => {
                            tracing::warn!("StreamElements subscribe ({nonce}) rejected: {err}");
                            if is_auth_rejection_error(&err) && auth_err.is_none() {
                                auth_err = Some(err.clone());
                            }
                            sub_err_count = sub_err_count.saturating_add(1);
                            if sub_ok_count == 0 && sub_err_count >= 2 {
                                if let Some(auth_msg) = auth_err {
                                    return SessionOutcome::FatalAuth(auth_msg);
                                }
                                return SessionOutcome::Reconnect {
                                    reason: format!("subscribe rejected: {err}"),
                                    reconnect_token: None,
                                };
                            }
                        }
                        AstroFrame::Tip(ev) => {
                            if !deduper.accept(&ev) {
                                continue;
                            }
                            if sink.send(donation_to_chat_event(platform, ev)).await.is_err() {
                                return SessionOutcome::Closed;
                            }
                        }
                        AstroFrame::ReconnectToken(tok) => {
                            next_reconnect_token = Some(tok);
                        }
                        AstroFrame::Ignore => {}
                    },
                    Ok(WsMessage::Ping(data)) => {
                        pending_outgoing.push_back(WsMessage::Pong(data));
                    }
                    Ok(WsMessage::Close(frame)) => {
                        let reason = frame
                            .map(|f| format!("{} {}", f.code, f.reason))
                            .unwrap_or_else(|| "closed".into());
                        return SessionOutcome::Reconnect {
                            reason: reason.trim().to_string(),
                            reconnect_token: next_reconnect_token,
                        };
                    }
                    Ok(_) => {}
                    Err(err) => {
                        return SessionOutcome::Reconnect {
                            reason: format!("read error: {err}"),
                            reconnect_token: next_reconnect_token,
                        };
                    }
                }
            }
            _ = keepalive.wait_pinned(keepalive_sleep.as_mut()) => {
                match keepalive.on_timeout() {
                    KeepaliveAction::SendPing => {
                        pending_outgoing.push_back(WsMessage::Ping(Default::default()));
                    }
                    KeepaliveAction::TimedOut => {
                        return SessionOutcome::Reconnect {
                            reason: "heartbeat timed out".into(),
                            reconnect_token: next_reconnect_token,
                        };
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_channel_me_payload() {
        let body = br#"{"_id":"5ad23dcc18fff500d78c5348","displayName":"StreamerName","username":"streamername"}"#;
        let ch = parse_channel_me(body).unwrap();
        assert_eq!(ch.id, "5ad23dcc18fff500d78c5348");
        assert_eq!(ch.display_name, "StreamerName");
    }

    #[test]
    fn parses_astro_welcome_response_and_tips_topic() {
        assert_eq!(
            parse_astro_frame(r#"{"type":"welcome","data":{"client_id":"abc"}}"#),
            AstroFrame::Welcome
        );
        assert_eq!(
            parse_astro_frame(
                r#"{"type":"response","nonce":"bks-tips","data":{"topic":"channel.tips"}}"#
            ),
            AstroFrame::Response {
                nonce: "bks-tips".into(),
                error: None,
            }
        );
        let tip_msg = r#"{
            "id":"01JMFBZF7KSRDDXXV0EH7G8X6G",
            "ts":"2025-02-19T15:07:17Z",
            "type":"message",
            "topic":"channel.tips",
            "data":{
                "_id":"tip_123",
                "status":"success",
                "donation":{
                    "user":{"username":"Styler"},
                    "message":"Great stream!",
                    "amount":4.2,
                    "currency":"USD"
                }
            }
        }"#;
        let AstroFrame::Tip(ev) = parse_astro_frame(tip_msg) else {
            panic!("expected tip");
        };
        assert_eq!(ev.id, "tip_123");
        assert_eq!(ev.donor, "Styler");
        assert_eq!(ev.amount_formatted, "$4.20");
        assert_eq!(ev.message.as_deref(), Some("Great stream!"));
        assert!(!ev.is_test);
    }

    #[test]
    fn parses_activities_tip_and_deduplicates_with_tips_topic() {
        let act_msg = r#"{
            "id":"outer_2",
            "ts":"2025-02-19T15:07:17Z",
            "type":"message",
            "topic":"channel.activities",
            "data":{
                "type":"tip",
                "_id":"tip_123",
                "activityId":"tip_123",
                "isMock":true,
                "data":{
                    "displayName":"Styler",
                    "amount":4.2,
                    "currency":"USD",
                    "message":"Great stream!"
                }
            }
        }"#;
        let AstroFrame::Tip(ev) = parse_astro_frame(act_msg) else {
            panic!("expected activity tip");
        };
        assert!(ev.is_test);
        assert_eq!(ev.amount_formatted, "$4.20");

        // Non-tip activity (e.g. follow) is ignored.
        let follow = r#"{"type":"message","topic":"channel.activities","data":{"type":"follow","data":{"username":"X"}}}"#;
        assert_eq!(parse_astro_frame(follow), AstroFrame::Ignore);

        let mut deduper = TipDeduper::default();
        assert!(deduper.accept(&ev));
        assert!(!deduper.accept(&ev));
    }

    #[test]
    fn classifies_explicit_auth_errors_vs_transient_subscribe_errors() {
        for err in [
            "Unauthorized",
            "invalid token",
            "JWT expired",
            "HTTP 401",
            "403 Forbidden",
            "access denied",
        ] {
            assert!(
                is_auth_rejection_error(err),
                "expected auth rejection for {err:?}"
            );
        }
        for err in [
            "internal server error",
            "rate limit exceeded",
            "service unavailable",
            "gateway timeout",
            "room 40123 busy",
        ] {
            assert!(
                !is_auth_rejection_error(err),
                "transient error must not be treated as FatalAuth: {err:?}"
            );
        }
    }
}
