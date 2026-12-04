//! Live concurrent viewer count, used as the **one-time seed** for the status
//! bar when a stream is first observed live.
//!
//! Ongoing live counts are pushed by Hermes (`video-playback-by-id`, see
//! [`crate::pubsub`]), but Twitch only sends a frame every ~30s — so the bar
//! would sit at a bare "LIVE" until the first push. When authenticated, we ask
//! Twitch Helix (`GET /helix/streams?user_login=…`) for a fresh count; when
//! unauthenticated, callers can use the cached `viewersCount` already returned
//! by IVR's `/v2/twitch/user` endpoint. (Anonymous `gql.twitch.tv` queries now
//! return empty `data: {}` without browser Client-Integrity tokens.)

use anyhow::Context;
use serde::Deserialize;

const HELIX_STREAMS_URL: &str = "https://api.twitch.tv/helix/streams";

#[derive(Deserialize)]
struct StreamsResponse {
    #[serde(default)]
    data: Vec<HelixStream>,
}

#[derive(Deserialize)]
struct HelixStream {
    #[serde(default)]
    viewer_count: Option<u64>,
}

/// Fetches the channel's current concurrent viewer count.
///
/// Uses Helix when `auth` is provided (authoritative, fresh count), and falls
/// back to IVR's `/v2/twitch/user` when `auth` is `None`. `Ok(None)` when
/// offline or the count is missing.
pub async fn fetch_viewer_count(
    channel: &str,
    auth: Option<&crate::EventsubAuth>,
) -> anyhow::Result<Option<u64>> {
    let login = bks_core::channel_login(channel);
    if login.is_empty() {
        return Ok(None);
    }
    let Some(auth) = auth else {
        return Ok(crate::ivr::fetch_live_status(&login).await?.viewers_count);
    };
    let resp: StreamsResponse = crate::http::client()
        .get(HELIX_STREAMS_URL)
        .query(&[("user_login", login.as_str())])
        .header("Client-Id", &auth.client_id)
        .bearer_auth(&auth.token)
        .send()
        .await
        .context("requesting Helix stream viewer count")?
        .error_for_status()
        .context("Helix stream viewer-count request failed")?
        .json()
        .await
        .context("parsing Helix stream viewer-count response")?;

    let count = viewer_count_from(resp);
    tracing::debug!("twitch viewer count for {login}: {count:?}");
    Ok(count)
}

/// Pure mapping from the Helix shape, so it's unit-testable without the network.
fn viewer_count_from(resp: StreamsResponse) -> Option<u64> {
    resp.data.into_iter().next()?.viewer_count
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> Option<u64> {
        viewer_count_from(serde_json::from_str(json).unwrap())
    }

    #[test]
    fn live_stream_yields_count() {
        let json = r#"{"data":[{"id":"123","viewer_count":8564}]}"#;
        assert_eq!(parse(json), Some(8564));
    }

    #[test]
    fn offline_or_missing_yields_none() {
        assert_eq!(parse(r#"{"data":[]}"#), None);
        assert_eq!(parse(r#"{"data":[{}]}"#), None);
        assert_eq!(parse(r#"{}"#), None);
    }
}
