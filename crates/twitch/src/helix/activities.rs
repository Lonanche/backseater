//! Helix stream activity endpoints: Shared Chat, Polls, Predictions, Creator
//! Goals, and Charity Campaigns.

use anyhow::{Context, anyhow};
use serde::Deserialize;

use super::{HELIX, Helix, HelixDataResponse, UserInfo, ensure_ok};
use crate::activities::{parse_poll_status, parse_prediction_status, prediction_outcome_color};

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
        let status = parse_poll_status(&self.status);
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
        let status = parse_prediction_status(&self.status);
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
                    color: prediction_outcome_color(Some(o.color.as_str()), ix),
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

impl Helix {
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
        self.patch_or_post_poll(true, body, "creating poll").await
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
            self.patch(url)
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
            self.patch(url)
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn goal_and_charity_helix_json_parse() {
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
