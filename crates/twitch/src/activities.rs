//! Shared Twitch stream-activity mapping (Poll, Prediction, Hype Train) across
//! Hermes PubSub, EventSub, and Helix REST payloads.

use bks_core::Platform;
use bks_platform::{
    ActivitySlot, ActivityUpdate, ChatEvent, HypeContributor, HypeTrainActivity, PollActivity,
    PollChoice, PollStatus, PredictionActivity, PredictionOutcome, PredictionStatus,
    StreamActivity,
};
use chrono::Utc;
use serde_json::Value;

/// Wraps a Twitch activity update in [`ChatEvent::Activity`].
pub(crate) fn activity_event(slot: ActivitySlot, activity: Option<StreamActivity>) -> ChatEvent {
    ChatEvent::Activity(Box::new(ActivityUpdate {
        platform: Platform::Twitch,
        slot,
        activity,
    }))
}

/// Maps Twitch Poll status strings (from Hermes, EventSub, or Helix) to [`PollStatus`].
pub(crate) fn parse_poll_status(raw: &str) -> PollStatus {
    match raw.to_ascii_uppercase().as_str() {
        "COMPLETED" => PollStatus::Completed,
        "TERMINATED" => PollStatus::Terminated,
        "ARCHIVED" => PollStatus::Archived,
        "MODERATED" => PollStatus::Moderated,
        "INVALID" => PollStatus::Invalid,
        _ => PollStatus::Active,
    }
}

/// Maps Twitch Prediction status strings (from Hermes, EventSub, or Helix) to
/// [`PredictionStatus`].
pub(crate) fn parse_prediction_status(raw: &str) -> PredictionStatus {
    match raw.to_ascii_uppercase().as_str() {
        "LOCKED" => PredictionStatus::Locked,
        "RESOLVED" | "RESOLVE_PENDING" => PredictionStatus::Resolved,
        "CANCELED" | "CANCELLED" | "CANCEL_PENDING" => PredictionStatus::Canceled,
        _ => PredictionStatus::Active,
    }
}

/// Canonicalizes a prediction outcome color (falling back to alternating
/// `"BLUE"` / `"PINK"` when absent or empty).
pub(crate) fn prediction_outcome_color(raw: Option<&str>, index: usize) -> String {
    raw.filter(|s| !s.is_empty())
        .map(str::to_ascii_uppercase)
        .unwrap_or_else(|| {
            if index.is_multiple_of(2) {
                "BLUE"
            } else {
                "PINK"
            }
            .to_string()
        })
}

/// Parses a Poll JSON payload from either Hermes PubSub or EventSub.
pub(crate) fn poll_from_json(
    default_broadcaster_id: &str,
    default_status: &str,
    data: &Value,
) -> Option<PollActivity> {
    let poll = if data["poll"].is_object() {
        &data["poll"]
    } else {
        data
    };
    let id = poll["poll_id"]
        .as_str()
        .or_else(|| poll["id"].as_str())?
        .to_string();
    let broadcaster_id = poll["owned_by"]
        .as_str()
        .or_else(|| poll["broadcaster_user_id"].as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(default_broadcaster_id)
        .to_string();
    let title = poll["title"].as_str().unwrap_or_default().to_string();
    let status = parse_poll_status(poll["status"].as_str().unwrap_or(default_status));
    let choices = poll["choices"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|c| {
                    let (votes, cp, bits) = if c["votes"].is_object() {
                        let v = &c["votes"];
                        let cp = v["channel_points"].as_u64().unwrap_or(0);
                        let bits = v["bits"].as_u64().unwrap_or(0);
                        let total = v["total"].as_u64().unwrap_or(cp + bits);
                        (total, cp, bits)
                    } else {
                        let cp = c["channel_points_votes"].as_u64().unwrap_or(0);
                        let bits = c["bits_votes"].as_u64().unwrap_or(0);
                        let total = c["votes"].as_u64().unwrap_or(cp + bits);
                        (total, cp, bits)
                    };
                    PollChoice {
                        id: c["choice_id"]
                            .as_str()
                            .or_else(|| c["id"].as_str())
                            .unwrap_or_default()
                            .to_string(),
                        title: c["title"].as_str().unwrap_or_default().to_string(),
                        votes,
                        channel_points_votes: cp,
                        bits_votes: bits,
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let (channel_points_voting_enabled, channel_points_per_vote) =
        if poll["settings"]["channel_points_votes"].is_object() {
            let cp = &poll["settings"]["channel_points_votes"];
            (
                cp["is_enabled"].as_bool().unwrap_or(false),
                cp["cost"].as_u64().unwrap_or(0),
            )
        } else {
            let cp = &poll["channel_points_voting"];
            (
                cp["is_enabled"].as_bool().unwrap_or(false),
                cp["amount_per_vote"].as_u64().unwrap_or(0),
            )
        };
    let started_at = poll["started_at"]
        .as_str()
        .and_then(bks_core::parse_rfc3339);
    let ends_at = poll["ends_at"]
        .as_str()
        .or_else(|| poll["ended_at"].as_str())
        .and_then(bks_core::parse_rfc3339)
        .or_else(|| {
            poll["remaining_duration_milliseconds"]
                .as_i64()
                .map(|ms| Utc::now() + chrono::Duration::milliseconds(ms.max(0)))
        })
        .or_else(|| {
            started_at
                .zip(poll["duration_seconds"].as_i64())
                .map(|(start, dur)| start + chrono::Duration::seconds(dur.max(0)))
        });
    Some(PollActivity {
        id,
        broadcaster_id,
        title,
        choices,
        status,
        channel_points_voting_enabled,
        channel_points_per_vote,
        started_at,
        ends_at,
    })
}

/// Parses a Prediction JSON payload from either Hermes PubSub or EventSub.
pub(crate) fn prediction_from_json(
    default_broadcaster_id: &str,
    default_status: &str,
    data: &Value,
) -> Option<PredictionActivity> {
    let ev = if data["event"].is_object() {
        &data["event"]
    } else {
        data
    };
    let id = ev["id"].as_str()?.to_string();
    let broadcaster_id = ev["channel_id"]
        .as_str()
        .or_else(|| ev["broadcaster_user_id"].as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(default_broadcaster_id)
        .to_string();
    let title = ev["title"].as_str().unwrap_or_default().to_string();
    let status = parse_prediction_status(ev["status"].as_str().unwrap_or(default_status));
    let winning_outcome_id = ev["winning_outcome_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let outcomes = ev["outcomes"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .enumerate()
                .map(|(ix, o)| PredictionOutcome {
                    id: o["id"].as_str().unwrap_or_default().to_string(),
                    title: o["title"].as_str().unwrap_or_default().to_string(),
                    color: prediction_outcome_color(o["color"].as_str(), ix),
                    users: o["total_users"]
                        .as_u64()
                        .or_else(|| o["users"].as_u64())
                        .unwrap_or(0),
                    channel_points: o["total_points"]
                        .as_u64()
                        .or_else(|| o["channel_points"].as_u64())
                        .unwrap_or(0),
                })
                .collect()
        })
        .unwrap_or_default();
    let created_at = ev["created_at"].as_str().and_then(bks_core::parse_rfc3339);
    let locks_at = ev["locks_at"]
        .as_str()
        .and_then(bks_core::parse_rfc3339)
        .or_else(|| {
            created_at
                .zip(ev["prediction_window_seconds"].as_i64())
                .map(|(start, secs)| start + chrono::Duration::seconds(secs.max(0)))
        });
    let ended_at = ev["ended_at"].as_str().and_then(bks_core::parse_rfc3339);
    Some(PredictionActivity {
        id,
        broadcaster_id,
        title,
        outcomes,
        winning_outcome_id,
        status,
        locks_at,
        ended_at,
    })
}

/// Parses a Hype Train JSON payload from either Hermes PubSub or EventSub.
///
/// Pass `fallback_id: Some(format!("ht-{channel_id}"))` for Hermes payloads
/// where `id` may be omitted, or `None` for EventSub where `id` is required.
pub(crate) fn hype_train_from_json(
    fallback_id: Option<String>,
    data: &Value,
    ended: bool,
) -> Option<HypeTrainActivity> {
    let id = data["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(fallback_id)?;
    let prog = &data["progress"];
    let level_val = if prog.is_object() {
        &prog["level"]
    } else {
        &data["level"]
    };
    let level = level_val["value"]
        .as_u64()
        .or_else(|| level_val.as_u64())
        .or_else(|| data["level"].as_u64())
        .unwrap_or(1) as u32;
    let total = prog["total"]
        .as_u64()
        .or_else(|| data["total"].as_u64())
        .unwrap_or(0);
    let progress = prog["value"]
        .as_u64()
        .or_else(|| data["progress"].as_u64())
        .unwrap_or(0);
    let goal = prog["goal"]
        .as_u64()
        .or_else(|| level_val["goal"].as_u64())
        .or_else(|| data["goal"].as_u64())
        .unwrap_or(100);
    let expires_at = data["expires_at"]
        .as_str()
        .and_then(bks_core::parse_rfc3339)
        .or_else(|| {
            data["remaining_seconds"]
                .as_i64()
                .map(|s| Utc::now() + chrono::Duration::seconds(s.max(0)))
        });
    let cooldown_ends_at = if ended {
        data["cooldown_ends_at"]
            .as_str()
            .and_then(bks_core::parse_rfc3339)
            .or_else(|| {
                data["cooldown_duration_seconds"]
                    .as_i64()
                    .map(|s| Utc::now() + chrono::Duration::seconds(s.max(0)))
            })
    } else {
        None
    };
    let mut top_contributions = Vec::new();
    for key in ["top_contributions", "all_time_high"] {
        if let Some(arr) = data[key].as_array() {
            for item in arr {
                let total_pts = item["total"].as_u64().unwrap_or(0);
                let user_name = item["user_display_name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .or_else(|| item["user_name"].as_str().filter(|s| !s.is_empty()))
                    .or_else(|| item["user_login"].as_str().filter(|s| !s.is_empty()))
                    .unwrap_or_default()
                    .to_string();
                let kind = item["type"].as_str().unwrap_or_default().to_string();
                if !user_name.is_empty() && total_pts > 0 {
                    top_contributions.push(HypeContributor {
                        user_name,
                        total: total_pts,
                        kind,
                    });
                }
            }
            if !top_contributions.is_empty() {
                break;
            }
        }
    }
    let kind_str = data["hype_train_type"]
        .as_str()
        .or_else(|| data["type"].as_str())
        .unwrap_or_default();
    let is_golden_kappa =
        data["is_golden_kappa_train"].as_bool().unwrap_or(false) || kind_str == "golden_kappa";
    let is_treasure = kind_str == "treasure";
    Some(HypeTrainActivity {
        id,
        level: level.max(1),
        total,
        progress,
        goal: goal.max(1),
        expires_at,
        cooldown_ends_at,
        top_contributions,
        is_golden_kappa,
        is_treasure,
        ended,
    })
}
