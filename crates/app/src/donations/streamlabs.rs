//! Real-time Streamlabs Socket API client (Engine.IO v3 / Socket.IO over WebSocket).
//!
//! Streamlabs exposes real-time donations on `wss://sockets.streamlabs.com/socket.io/`
//! using Engine.IO v3 (`EIO=3&transport=websocket&token=<socket_token>`).
//!
//! Wire framing handled here:
//! - `0{...}` — Engine.IO open (supplies `pingInterval` / `pingTimeout`)
//! - `2` / `3` — Engine.IO ping / pong keepalive
//! - `40` — Socket.IO namespace connected (auth accepted)
//! - `41` — Socket.IO disconnect
//! - `42["event", {...}]` — Socket.IO event packet carrying Streamlabs events
//! - `44...` — Socket.IO connect error (e.g. invalid socket token — stops retrying)

use std::collections::VecDeque;
use std::time::Duration;

use bks_core::Platform;
use bks_platform::DonationProvider;
use chrono::{DateTime, Utc};
use futures::{SinkExt, StreamExt};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use super::{
    DonationEvent, ProviderConnectionState, SeenIds, donation_to_chat_event, format_currency,
    parse_amount, percent_encode, update_provider_status,
};
use crate::source_hub::EventSink;

const STREAMLABS_WS_BASE: &str = "wss://sockets.streamlabs.com/socket.io/";
const DEFAULT_PING_INTERVAL: Duration = Duration::from_secs(25);
const DEFAULT_PING_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, PartialEq)]
pub(crate) enum StreamlabsPacket {
    Open {
        ping_interval: Duration,
        ping_timeout: Duration,
    },
    Close,
    Ping,
    Pong,
    Connected,
    Disconnected,
    Error(String),
    Donations(Vec<DonationEvent>),
    Ignore,
}

/// Parses one Engine.IO v3 / Socket.IO text frame from Streamlabs.
pub(crate) fn parse_packet(text: &str) -> StreamlabsPacket {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return StreamlabsPacket::Ignore;
    }
    if trimmed == "2" {
        return StreamlabsPacket::Ping;
    }
    if trimmed == "3" {
        return StreamlabsPacket::Pong;
    }
    if trimmed == "1" {
        return StreamlabsPacket::Close;
    }
    if let Some(json) = trimmed.strip_prefix('0') {
        let mut ping_interval = DEFAULT_PING_INTERVAL;
        let mut ping_timeout = DEFAULT_PING_TIMEOUT;
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(json) {
            if let Some(ms) = val.get("pingInterval").and_then(|v| v.as_u64())
                && ms >= 5_000
            {
                ping_interval = Duration::from_millis(ms);
            }
            if let Some(ms) = val.get("pingTimeout").and_then(|v| v.as_u64())
                && ms >= 3_000
            {
                ping_timeout = Duration::from_millis(ms);
            }
        }
        return StreamlabsPacket::Open {
            ping_interval,
            ping_timeout,
        };
    }
    if trimmed == "40" || trimmed.starts_with("40{") || trimmed.starts_with("40,") {
        return StreamlabsPacket::Connected;
    }
    if trimmed == "41" || trimmed.starts_with("41,") {
        return StreamlabsPacket::Disconnected;
    }
    if let Some(rest) = trimmed.strip_prefix("44") {
        let msg = extract_error_text(rest)
            .unwrap_or_else(|| "Invalid Streamlabs Socket API token".to_string());
        return StreamlabsPacket::Error(msg);
    }
    if let Some(rest) = trimmed.strip_prefix("42") {
        return match parse_sio_event(rest) {
            Some(donations) if !donations.is_empty() => StreamlabsPacket::Donations(donations),
            _ => StreamlabsPacket::Ignore,
        };
    }
    StreamlabsPacket::Ignore
}

fn extract_error_text(payload: &str) -> Option<String> {
    let payload = payload.trim();
    if payload.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(payload) {
        if let Some(s) = val.as_str() {
            let s = s.trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
        if let Some(s) = val.get("message").and_then(|v| v.as_str()) {
            let s = s.trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    Some(payload.trim_matches('"').to_string())
}

fn parse_sio_event(json: &str) -> Option<Vec<DonationEvent>> {
    let arr = serde_json::from_str::<serde_json::Value>(json).ok()?;
    let items = arr.as_array()?;
    let event_name = items.first()?.as_str()?;
    if event_name != "event" {
        return None;
    }
    let payload = items.get(1)?;
    // Only Streamlabs-native donations (skip `for: "twitch_account"`, etc.).
    if let Some(for_platform) = payload.get("for").and_then(|v| v.as_str())
        && !for_platform.is_empty()
        && !for_platform.eq_ignore_ascii_case("streamlabs")
    {
        return None;
    }
    let ev_type = payload.get("type").and_then(|v| v.as_str())?;
    if !ev_type.eq_ignore_ascii_case("donation") {
        return None;
    }
    let outer_id = payload
        .get("event_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default();

    let message_field = payload.get("message")?;
    let mut out = Vec::new();
    match message_field {
        serde_json::Value::Array(entries) => {
            for (ix, item) in entries.iter().enumerate() {
                if let Some(ev) = parse_donation_item(item, outer_id, ix) {
                    out.push(ev);
                }
            }
        }
        serde_json::Value::Object(_) => {
            if let Some(ev) = parse_donation_item(message_field, outer_id, 0) {
                out.push(ev);
            }
        }
        _ => {}
    }
    Some(out)
}

fn parse_donation_item(
    item: &serde_json::Value,
    outer_id: &str,
    index: usize,
) -> Option<DonationEvent> {
    let donor = item
        .get("name")
        .and_then(|v| v.as_str())
        .or_else(|| item.get("from").and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Anonymous")
        .to_string();

    let currency = item
        .get("currency")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("USD");

    let amount_formatted = item
        .get("formatted_amount")
        .or_else(|| item.get("formattedAmount"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            item.get("amount")
                .and_then(parse_amount)
                .map(|a| format_currency(a, currency))
        })?;

    let message = item
        .get("message")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let is_test = item
        .get("isTest")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let id = item
        .get("_id")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or_else(|| {
            item.get("id").and_then(|v| {
                v.as_str()
                    .map(str::to_string)
                    .or_else(|| v.as_u64().map(|n| n.to_string()))
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if !outer_id.is_empty() {
                format!("{outer_id}:{index}")
            } else {
                format!(
                    "sl-{}-{donor}-{amount_formatted}",
                    Utc::now().timestamp_millis()
                )
            }
        });

    let timestamp = item
        .get("createdAt")
        .or_else(|| item.get("created_at"))
        .and_then(|v| v.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(Utc::now);

    Some(DonationEvent {
        provider: DonationProvider::Streamlabs,
        id,
        donor,
        amount_formatted,
        message,
        timestamp,
        is_test,
    })
}

enum SessionOutcome {
    /// Transient disconnect or network failure — reconnect with backoff.
    Reconnect(String),
    /// Auth error (bad/revoked token) — stop until the user edits the token.
    FatalAuth(String),
    /// Channel sink closed (tab closed).
    Closed,
}

/// Runs the Streamlabs Socket API listener until the sink closes, the task is
/// aborted, or Streamlabs rejects the token as invalid.
pub(crate) async fn run(
    token: String,
    platform: Platform,
    sink: EventSink,
    status_tx: watch::Sender<super::DonationStatus>,
) {
    let mut backoff = Duration::from_secs(2);
    let mut seen = SeenIds::default();

    loop {
        if sink.is_closed() {
            return;
        }
        update_provider_status(
            &status_tx,
            DonationProvider::Streamlabs,
            ProviderConnectionState::Connecting,
        );
        let started = tokio::time::Instant::now();
        match run_once(&token, platform, &sink, &status_tx, &mut seen).await {
            SessionOutcome::Closed => return,
            SessionOutcome::FatalAuth(err) => {
                tracing::warn!("Streamlabs donation auth failed: {err}");
                update_provider_status(
                    &status_tx,
                    DonationProvider::Streamlabs,
                    ProviderConnectionState::Error(err),
                );
                return;
            }
            SessionOutcome::Reconnect(reason) => {
                tracing::warn!(
                    "Streamlabs socket disconnected ({reason}); retrying in {}s",
                    backoff.as_secs()
                );
                if started.elapsed() >= Duration::from_secs(30) {
                    backoff = Duration::from_secs(2);
                }
                update_provider_status(
                    &status_tx,
                    DonationProvider::Streamlabs,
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
    token: &str,
    platform: Platform,
    sink: &EventSink,
    status_tx: &watch::Sender<super::DonationStatus>,
    seen: &mut SeenIds,
) -> SessionOutcome {
    let encoded = percent_encode(token);
    let url = format!("{STREAMLABS_WS_BASE}?token={encoded}&EIO=3&transport=websocket");

    let (mut ws, _) = match tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async(&url),
    )
    .await
    {
        Ok(Ok(conn)) => conn,
        Ok(Err(tokio_tungstenite::tungstenite::Error::Http(resp)))
            if matches!(resp.status().as_u16(), 401 | 403) =>
        {
            return SessionOutcome::FatalAuth("Invalid Streamlabs Socket API token".into());
        }
        Ok(Err(err)) => return SessionOutcome::Reconnect(format!("connect failed: {err}")),
        Err(_) => return SessionOutcome::Reconnect("connection timed out".into()),
    };

    let mut ping_interval = DEFAULT_PING_INTERVAL;
    let mut ping_timeout = DEFAULT_PING_TIMEOUT;
    let mut next_ping = tokio::time::Instant::now() + ping_interval;
    let mut awaiting_pong_deadline: Option<tokio::time::Instant> = None;
    let mut pending_outgoing: VecDeque<WsMessage> = VecDeque::new();

    loop {
        while let Some(msg) = pending_outgoing.pop_front() {
            if let Err(err) = ws.send(msg).await {
                return SessionOutcome::Reconnect(format!("send failed: {err}"));
            }
        }

        let pong_wait = async {
            match awaiting_pong_deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };

        tokio::select! {
            biased;
            _ = sink.closed() => {
                let _ = ws.close(None).await;
                return SessionOutcome::Closed;
            }
            frame = ws.next() => {
                let Some(frame) = frame else {
                    return SessionOutcome::Reconnect("socket closed".into());
                };
                match frame {
                    Ok(WsMessage::Text(text)) => {
                        match parse_packet(&text) {
                            StreamlabsPacket::Open {
                                ping_interval: pi,
                                ping_timeout: pt,
                            } => {
                                ping_interval = pi;
                                ping_timeout = pt;
                                next_ping = tokio::time::Instant::now() + ping_interval;
                            }
                            StreamlabsPacket::Connected => {
                                update_provider_status(
                                    status_tx,
                                    DonationProvider::Streamlabs,
                                    ProviderConnectionState::Connected { detail: None },
                                );
                            }
                            StreamlabsPacket::Ping => {
                                pending_outgoing.push_back(WsMessage::Text("3".into()));
                            }
                            StreamlabsPacket::Pong => {
                                awaiting_pong_deadline = None;
                            }
                            StreamlabsPacket::Close | StreamlabsPacket::Disconnected => {
                                return SessionOutcome::Reconnect("server closed session".into());
                            }
                            StreamlabsPacket::Error(msg) => {
                                return SessionOutcome::FatalAuth(msg);
                            }
                            StreamlabsPacket::Donations(donations) => {
                                for ev in donations {
                                    if !seen.insert(&ev.id) {
                                        continue;
                                    }
                                    if sink.send(donation_to_chat_event(platform, ev)).await.is_err() {
                                        return SessionOutcome::Closed;
                                    }
                                }
                            }
                            StreamlabsPacket::Ignore => {}
                        }
                    }
                    Ok(WsMessage::Ping(data)) => {
                        pending_outgoing.push_back(WsMessage::Pong(data));
                    }
                    Ok(WsMessage::Pong(_)) => {
                        awaiting_pong_deadline = None;
                    }
                    Ok(WsMessage::Close(frame)) => {
                        let reason = frame
                            .map(|f| format!("{} {}", f.code, f.reason))
                            .unwrap_or_else(|| "closed".into());
                        return SessionOutcome::Reconnect(reason.trim().to_string());
                    }
                    Ok(_) => {}
                    Err(err) => return SessionOutcome::Reconnect(format!("read error: {err}")),
                }
            }
            _ = tokio::time::sleep_until(next_ping) => {
                pending_outgoing.push_back(WsMessage::Text("2".into()));
                next_ping = tokio::time::Instant::now() + ping_interval;
                if awaiting_pong_deadline.is_none() {
                    awaiting_pong_deadline = Some(tokio::time::Instant::now() + ping_timeout + Duration::from_secs(10));
                }
            }
            _ = pong_wait => {
                return SessionOutcome::Reconnect("heartbeat timed out".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_engine_io_open_and_control_packets() {
        assert_eq!(
            parse_packet(r#"0{"sid":"abc","upgrades":[],"pingInterval":25000,"pingTimeout":5000}"#),
            StreamlabsPacket::Open {
                ping_interval: Duration::from_millis(25_000),
                ping_timeout: Duration::from_millis(5_000),
            }
        );
        assert_eq!(parse_packet("40"), StreamlabsPacket::Connected);
        assert_eq!(parse_packet("2"), StreamlabsPacket::Ping);
        assert_eq!(parse_packet("3"), StreamlabsPacket::Pong);
        assert_eq!(
            parse_packet(r#"44"Invalid token""#),
            StreamlabsPacket::Error("Invalid token".into())
        );
    }

    #[test]
    fn parses_donation_event_and_skips_non_donation_or_other_platform() {
        let frame = r#"42["event",{"type":"donation","for":"streamlabs","event_id":"evt_1","message":[{"id":96164121,"name":"JohnDoe","amount":"10.00","formatted_amount":"$10.00","message":"Great stream!","currency":"USD","isTest":true}]}]"#;
        let StreamlabsPacket::Donations(list) = parse_packet(frame) else {
            panic!("expected donations");
        };
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].donor, "JohnDoe");
        assert_eq!(list[0].amount_formatted, "$10.00");
        assert_eq!(list[0].message.as_deref(), Some("Great stream!"));
        assert_eq!(list[0].id, "96164121");
        assert!(list[0].is_test);

        // Non-donation event (Twitch follow relayed through Streamlabs) is ignored.
        let follow =
            r#"42["event",{"type":"follow","for":"twitch_account","message":[{"name":"Viewer"}]}]"#;
        assert_eq!(parse_packet(follow), StreamlabsPacket::Ignore);
    }

    #[test]
    fn falls_back_to_numeric_amount_when_formatted_amount_is_missing() {
        let frame = r#"42["event",{"type":"donation","message":[{"_id":"abc","from":"Alice","amount":5.5,"currency":"EUR","message":""}]}]"#;
        let StreamlabsPacket::Donations(list) = parse_packet(frame) else {
            panic!("expected donations");
        };
        assert_eq!(list[0].donor, "Alice");
        assert_eq!(list[0].amount_formatted, "€5.50");
        assert_eq!(list[0].message, None);
        assert_eq!(list[0].id, "abc");
    }
}
