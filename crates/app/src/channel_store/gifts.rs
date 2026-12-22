//! Mass-gift batch grouping (forward and retroactive) and pending-batch pruning.

use std::collections::{HashMap, VecDeque};

use bks_core::Platform;
use chrono::{DateTime, Utc};

use super::RetainedEvent;

pub(super) const PENDING_GIFT_TTL: std::time::Duration = std::time::Duration::from_secs(120);
pub(super) const MAX_PENDING_GIFTS: usize = 256;
/// How far back (by event timestamp) a mass-gift announcement looks to
/// retroactively adopt per-recipient `subgift` rows that arrived ahead of it.
const RETROACTIVE_GIFT_WINDOW: chrono::TimeDelta = chrono::TimeDelta::seconds(15);
/// Maximum number of recent retained events scanned during retroactive gift
/// adoption so a huge burst never walks the entire `MAX_EVENTS` buffer.
const MAX_RETROACTIVE_GIFT_SCAN: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum GiftPendingKey {
    Batch {
        platform: Platform,
        batch_id: String,
    },
    Gifter {
        platform: Platform,
        gifter: String,
    },
}

pub(super) struct PendingGift {
    pub(super) seq: u64,
    pub(super) remaining: u32,
    pub(super) updated_at: std::time::Instant,
}

pub(super) fn prune_pending_gifts(
    pending: &mut HashMap<GiftPendingKey, PendingGift>,
    now: std::time::Instant,
    ttl: std::time::Duration,
    cap: usize,
) {
    pending.retain(|_, entry| now.saturating_duration_since(entry.updated_at) < ttl);
    if pending.len() > cap {
        let mut by_age: Vec<_> = pending
            .iter()
            .map(|(key, entry)| (key.clone(), entry.updated_at))
            .collect();
        by_age.sort_unstable_by_key(|(_, at)| *at);
        for (key, _) in by_age.into_iter().take(pending.len() - cap) {
            pending.remove(&key);
        }
    }
}

/// Retroactively groups recent ungrouped per-recipient gift events that
/// arrived before their mass-gift announcement (Twitch IRC dispatches
/// `submysterygift` and its `subgift` notices from parallel workers, so some or
/// all children occasionally land first).
///
/// Returns the ascending sequence numbers of the adopted child events.
pub(super) fn adopt_preceding_gift_children(
    events: &mut VecDeque<RetainedEvent>,
    events_base: u64,
    platform: Platform,
    summary_ts: DateTime<Utc>,
    details: &bks_platform::EventDetails,
    summary_seq: u64,
) -> Vec<u64> {
    let Some(count) = details.gift_count.filter(|&c| c > 0) else {
        return Vec::new();
    };
    let summary_batch = details.gift_batch_id.as_deref();
    let summary_gifter = details.gifter.as_deref();
    if summary_batch.is_none() && summary_gifter.is_none() {
        return Vec::new();
    }

    let mut adopted = Vec::new();
    for (scanned, (ix, ev)) in events.iter_mut().enumerate().rev().enumerate() {
        if scanned >= MAX_RETROACTIVE_GIFT_SCAN || adopted.len() >= count as usize {
            break;
        }
        if ev.platform != platform {
            continue;
        }
        let delta = summary_ts - ev.timestamp;
        if delta > RETROACTIVE_GIFT_WINDOW {
            break;
        }
        if delta < -RETROACTIVE_GIFT_WINDOW {
            continue;
        }
        // Without a batch id, stop at an earlier batch announcement from the
        // same gifter so we never reach across a previous bomb's boundary.
        if summary_batch.is_none()
            && ev.details.gift_count.is_some()
            && ev.details.gifter.as_deref() == summary_gifter
        {
            break;
        }
        if ev.group.is_some() || ev.details.gift_count.is_some() || ev.details.recipient.is_none() {
            continue;
        }
        let matches = match summary_batch {
            Some(batch_id) => ev.details.gift_batch_id.as_deref() == Some(batch_id),
            None => summary_gifter.is_some() && ev.details.gifter.as_deref() == summary_gifter,
        };
        if matches {
            ev.group = Some(summary_seq);
            adopted.push(events_base + ix as u64);
        }
    }
    adopted.reverse();
    adopted
}

/// Assigns a mass gift's per-recipient event to its batch announcement.
///
/// Twitch sends a community gift as one "X is gifting 50 subs" USERNOTICE and
/// 50 individual "gifted a sub to Y" USERNOTICEs. When `gift_batch_id`
/// (`msg-param-community-gift-id`) is present, batches key on it so concurrent
/// anonymous bombs and direct single gifts never collide; otherwise the store
/// falls back to counting per `(platform, gifter)` (Chatterino's approach).
/// `already_adopted` is the number of preceding out-of-order children already
/// grouped under this announcement by [`adopt_preceding_gift_children`].
pub(super) fn gift_group(
    pending: &mut HashMap<GiftPendingKey, PendingGift>,
    details: &bks_platform::EventDetails,
    platform: Platform,
    next_seq: u64,
    already_adopted: u32,
    now: std::time::Instant,
) -> Option<u64> {
    if let Some(count) = details.gift_count {
        let key = if let Some(batch_id) = details.gift_batch_id.clone() {
            GiftPendingKey::Batch { platform, batch_id }
        } else {
            let gifter = details.gifter.clone()?;
            GiftPendingKey::Gifter { platform, gifter }
        };
        let remaining = count.saturating_sub(already_adopted);
        // Even a count-1 batch registers (unless its child already arrived):
        // its one per-recipient event must group under the announcement or
        // both would show.
        if remaining > 0 {
            pending.insert(
                key,
                PendingGift {
                    seq: next_seq,
                    remaining,
                    updated_at: now,
                },
            );
        } else {
            pending.remove(&key);
        }
        return None;
    }
    details.recipient.as_ref()?;
    let key = details
        .gift_batch_id
        .as_ref()
        .map(|batch_id| GiftPendingKey::Batch {
            platform,
            batch_id: batch_id.clone(),
        })
        .filter(|k| pending.contains_key(k))
        .or_else(|| {
            details
                .gifter
                .as_ref()
                .map(|gifter| GiftPendingKey::Gifter {
                    platform,
                    gifter: gifter.clone(),
                })
                .filter(|k| pending.contains_key(k))
        })?;
    if let Some(entry) = pending.get_mut(&key) {
        let group = Some(entry.seq);
        entry.remaining -= 1;
        entry.updated_at = now;
        if entry.remaining == 0 {
            pending.remove(&key);
        }
        return group;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use bks_platform::EventDetails;

    fn summary(gifter: &str, count: u32) -> EventDetails {
        EventDetails {
            gift_count: Some(count),
            gifter: Some(gifter.to_string()),
            ..Default::default()
        }
    }

    fn child(gifter: &str, recipient: &str) -> EventDetails {
        EventDetails {
            gifter: Some(gifter.to_string()),
            recipient: Some(recipient.to_string()),
            ..Default::default()
        }
    }

    fn summary_with_batch(gifter: &str, count: u32, batch_id: &str) -> EventDetails {
        EventDetails {
            gift_count: Some(count),
            gift_batch_id: Some(batch_id.to_string()),
            gifter: Some(gifter.to_string()),
            ..Default::default()
        }
    }

    fn child_with_batch(gifter: &str, recipient: &str, batch_id: &str) -> EventDetails {
        EventDetails {
            gift_batch_id: Some(batch_id.to_string()),
            gifter: Some(gifter.to_string()),
            recipient: Some(recipient.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn gift_children_group_under_their_announcement() {
        let mut pending = HashMap::new();
        let p = Platform::Twitch;
        let now = std::time::Instant::now();
        assert_eq!(
            gift_group(&mut pending, &summary("rich", 2), p, 10, 0, now),
            None
        );
        assert_eq!(
            gift_group(&mut pending, &child("rich", "a"), p, 11, 0, now),
            Some(10)
        );
        assert_eq!(
            gift_group(&mut pending, &child("rich", "b"), p, 12, 0, now),
            Some(10)
        );
        // Batch exhausted: a later single gift from the same gifter is its own row.
        assert_eq!(
            gift_group(&mut pending, &child("rich", "c"), p, 13, 0, now),
            None
        );
    }

    #[test]
    fn unrelated_gifters_and_platforms_do_not_group() {
        let mut pending = HashMap::new();
        let now = std::time::Instant::now();
        assert_eq!(
            gift_group(
                &mut pending,
                &summary("rich", 5),
                Platform::Twitch,
                1,
                0,
                now
            ),
            None
        );
        assert_eq!(
            gift_group(
                &mut pending,
                &child("other", "a"),
                Platform::Twitch,
                2,
                0,
                now
            ),
            None
        );
        assert_eq!(
            gift_group(&mut pending, &child("rich", "a"), Platform::Kick, 3, 0, now),
            None
        );
        assert_eq!(
            gift_group(
                &mut pending,
                &EventDetails::default(),
                Platform::Twitch,
                4,
                0,
                now,
            ),
            None
        );
    }

    #[test]
    fn count_one_batch_still_groups_its_single_child() {
        let mut pending = HashMap::new();
        let p = Platform::Twitch;
        let now = std::time::Instant::now();
        assert_eq!(
            gift_group(&mut pending, &summary("rich", 1), p, 1, 0, now),
            None
        );
        assert_eq!(
            gift_group(&mut pending, &child("rich", "a"), p, 2, 0, now),
            Some(1)
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn batch_id_isolates_concurrent_anonymous_bombs_and_direct_gifts() {
        let mut pending = HashMap::new();
        let p = Platform::Twitch;
        let now = std::time::Instant::now();
        assert_eq!(
            gift_group(
                &mut pending,
                &summary_with_batch("ananonymousgifter", 2, "b1"),
                p,
                10,
                0,
                now
            ),
            None
        );
        assert_eq!(
            gift_group(
                &mut pending,
                &summary_with_batch("ananonymousgifter", 1, "b2"),
                p,
                11,
                0,
                now
            ),
            None
        );
        assert_eq!(
            gift_group(
                &mut pending,
                &child("ananonymousgifter", "direct"),
                p,
                12,
                0,
                now
            ),
            None
        );
        assert_eq!(
            gift_group(
                &mut pending,
                &child_with_batch("ananonymousgifter", "u2", "b2"),
                p,
                13,
                0,
                now
            ),
            Some(11)
        );
        assert_eq!(
            gift_group(
                &mut pending,
                &child_with_batch("ananonymousgifter", "u1a", "b1"),
                p,
                14,
                0,
                now
            ),
            Some(10)
        );
        assert_eq!(
            gift_group(
                &mut pending,
                &child_with_batch("ananonymousgifter", "u1b", "b1"),
                p,
                15,
                0,
                now
            ),
            Some(10)
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn pending_gifts_prunes_stale_and_over_capacity_batches() {
        let mut pending = HashMap::new();
        let t0 = std::time::Instant::now();
        gift_group(
            &mut pending,
            &summary("stale", 5),
            Platform::Twitch,
            1,
            0,
            t0,
        );
        let t1 = t0 + std::time::Duration::from_secs(10);
        gift_group(
            &mut pending,
            &summary("fresh", 5),
            Platform::Twitch,
            2,
            0,
            t1,
        );
        prune_pending_gifts(
            &mut pending,
            t0 + PENDING_GIFT_TTL,
            PENDING_GIFT_TTL,
            MAX_PENDING_GIFTS,
        );
        assert!(!pending.contains_key(&GiftPendingKey::Gifter {
            platform: Platform::Twitch,
            gifter: "stale".into(),
        }));
        assert!(pending.contains_key(&GiftPendingKey::Gifter {
            platform: Platform::Twitch,
            gifter: "fresh".into(),
        }));

        pending.clear();
        for ix in 0..10u32 {
            let at = t0 + std::time::Duration::from_secs(u64::from(ix));
            gift_group(
                &mut pending,
                &summary(&format!("g{ix}"), 5),
                Platform::Twitch,
                u64::from(ix),
                0,
                at,
            );
        }
        prune_pending_gifts(
            &mut pending,
            t0 + std::time::Duration::from_secs(15),
            PENDING_GIFT_TTL,
            4,
        );
        assert_eq!(pending.len(), 4);
        assert!(!pending.contains_key(&GiftPendingKey::Gifter {
            platform: Platform::Twitch,
            gifter: "g0".into(),
        }));
        assert!(pending.contains_key(&GiftPendingKey::Gifter {
            platform: Platform::Twitch,
            gifter: "g9".into(),
        }));
    }
}
