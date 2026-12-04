//! The channel's most recent past broadcast, fetched from Twitch Helix.
//!
//! IVR's `lastBroadcast` gives only a start time + title; Helix's archive VOD
//! endpoint (`GET /helix/videos?user_id=…&type=archive&first=1`) also has the
//! broadcast's **duration** — enough for the offline tooltip's accurate
//! "last seen X ago" timestamp. Channels with VOD archiving disabled return no
//! videos (and unauthenticated sessions skip Helix and fall back to IVR's
//! `lastBroadcast`).

use anyhow::Context;
use bks_platform::LastStream;
use serde::Deserialize;

const HELIX_VIDEOS_URL: &str = "https://api.twitch.tv/helix/videos";

#[derive(Deserialize)]
struct VideosResponse {
    #[serde(default)]
    data: Vec<HelixVideo>,
}

#[derive(Deserialize)]
struct HelixVideo {
    #[serde(default)]
    title: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    duration: String,
}

/// Fetches the channel's most recent past broadcast (its newest archive VOD)
/// via Helix using the broadcaster's numeric `user_id` and the logged-in user's
/// OAuth credentials. `Ok(None)` when the channel has none (VODs disabled /
/// never streamed).
pub async fn fetch_last_stream(
    user_id: &str,
    auth: &crate::EventsubAuth,
) -> anyhow::Result<Option<LastStream>> {
    if user_id.is_empty() {
        return Ok(None);
    }
    let resp: VideosResponse = crate::http::client()
        .get(HELIX_VIDEOS_URL)
        .query(&[("user_id", user_id), ("type", "archive"), ("first", "1")])
        .header("Client-Id", &auth.client_id)
        .bearer_auth(&auth.token)
        .send()
        .await
        .context("requesting last archive VOD")?
        .error_for_status()
        .context("last-archive request failed")?
        .json()
        .await
        .context("parsing last-archive response")?;

    Ok(last_stream_from_response(resp))
}

/// Pure mapping from the Helix shape, so it's unit-testable without the network.
fn last_stream_from_response(resp: VideosResponse) -> Option<LastStream> {
    let video = resp.data.into_iter().next()?;
    let started_at = bks_core::parse_rfc3339(&video.created_at)?;
    let ended_at = parse_helix_duration(&video.duration)
        .map(|secs| started_at + chrono::Duration::seconds(secs));
    Some(LastStream {
        started_at,
        ended_at,
        title: video.title,
        game: String::new(),
    })
}

/// Parses Twitch Helix's `duration` string (e.g. `"6h26m14s"`, `"34m12s"`,
/// `"45s"`) into total seconds. Returns `None` if empty or malformed.
fn parse_helix_duration(raw: &str) -> Option<i64> {
    if raw.is_empty() {
        return None;
    }
    let mut total: i64 = 0;
    let mut current: Option<i64> = None;
    let mut saw_unit = false;
    for byte in raw.bytes() {
        match byte {
            b'0'..=b'9' => {
                let digit = i64::from(byte - b'0');
                current = Some(current.unwrap_or(0).checked_mul(10)?.checked_add(digit)?);
            }
            b'h' | b'm' | b's' => {
                let value = current.take()?;
                let scale = match byte {
                    b'h' => 3600,
                    b'm' => 60,
                    b's' => 1,
                    _ => unreachable!(),
                };
                total = total.checked_add(value.checked_mul(scale)?)?;
                saw_unit = true;
            }
            _ => return None,
        }
    }
    (saw_unit && current.is_none()).then_some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> Option<LastStream> {
        last_stream_from_response(serde_json::from_str(json).unwrap())
    }

    #[test]
    fn archive_vod_maps_to_last_stream() {
        let json = r#"{"data":[{
            "title":"Games and shit!",
            "created_at":"2026-07-02T13:00:40Z",
            "duration":"6h2m9s"
        }]}"#;
        let last = parse(json).expect("a last stream");
        assert_eq!(last.title, "Games and shit!");
        assert_eq!(last.game, "");
        assert_eq!(
            last.ended_at.unwrap() - last.started_at,
            chrono::Duration::seconds(21729)
        );
    }

    #[test]
    fn missing_pieces_yield_none() {
        assert!(parse(r#"{"data":[]}"#).is_none());
        assert!(parse(r#"{}"#).is_none());
    }

    #[test]
    fn parses_helix_duration_variants() {
        assert_eq!(
            parse_helix_duration("6h26m14s"),
            Some(6 * 3600 + 26 * 60 + 14)
        );
        assert_eq!(parse_helix_duration("34m12s"), Some(34 * 60 + 12));
        assert_eq!(parse_helix_duration("45s"), Some(45));
        assert_eq!(parse_helix_duration("2h"), Some(7200));
        assert_eq!(parse_helix_duration("1h5s"), Some(3605));
        assert_eq!(parse_helix_duration("0s"), Some(0));
        assert_eq!(parse_helix_duration(""), None);
        assert_eq!(parse_helix_duration("12"), None);
        assert_eq!(parse_helix_duration("10d"), None);
        assert_eq!(parse_helix_duration("hms"), None);
    }

    #[test]
    fn unparseable_duration_keeps_start_time() {
        let json = r#"{"data":[{
            "title":"t","created_at":"2026-07-02T13:00:40Z","duration":""
        }]}"#;
        let last = parse(json).unwrap();
        assert_eq!(last.ended_at, None);
    }
}
