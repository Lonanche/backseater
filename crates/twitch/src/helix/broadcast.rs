//! Helix broadcast management: title/category, markers, commercials, clips, and
//! Channel Points custom reward redemptions.

use anyhow::{Context, anyhow};
use futures_util::stream::{self, StreamExt};
use serde::Deserialize;

use super::{HELIX, Helix, HelixDataResponse, ensure_ok};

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

impl Helix {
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
            .patch(url)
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
            .patch(url)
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
        const MAX_CONCURRENT_REWARD_FETCHES: usize = 6;
        let per_reward: Vec<Vec<CustomRewardRedemption>> = stream::iter(rewards.data)
            .map(|reward| async move {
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
                    return Vec::new();
                };
                if !resp.status().is_success() {
                    return Vec::new();
                }
                let Ok(parsed) = resp.json::<HelixDataResponse<HelixRedemption>>().await else {
                    return Vec::new();
                };
                parsed
                    .data
                    .into_iter()
                    .map(|r| CustomRewardRedemption {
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
                    })
                    .collect()
            })
            .buffer_unordered(MAX_CONCURRENT_REWARD_FETCHES)
            .collect()
            .await;
        let mut all: Vec<CustomRewardRedemption> = per_reward.into_iter().flatten().collect();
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
            .patch(url)
            .json(&serde_json::json!({ "status": status }))
            .send()
            .await
            .context("updating redemption status")?;
        ensure_ok(resp, "update redemption").await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commercial_length_validation() {
        assert!(validate_commercial_length(30).is_ok());
        assert!(validate_commercial_length(180).is_ok());
        assert!(validate_commercial_length(45).is_err());
    }
}
