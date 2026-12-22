//! Side-table retention pruning and `keep_log` scrollback snapshots.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};

use bks_core::Platform;
use chrono::{DateTime, Utc};
use gpui::Context;

use crate::chatview::Row;

use super::gifts::{MAX_PENDING_GIFTS, PENDING_GIFT_TTL, prune_pending_gifts};
use super::{ChannelModel, RetainedEvent, SuspiciousMark, borrowed_message};

const SIDE_TABLE_PRUNE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
// Keep a short, bounded grace window for records arriving before their message.
const RECORD_GRACE: std::time::Duration = std::time::Duration::from_secs(120);
const MAX_PENDING_RECORDS: usize = 1024;

pub(super) fn prune_records<T>(
    maps: &mut HashMap<Platform, HashMap<String, (T, std::time::Instant)>>,
    now: std::time::Instant,
    grace: std::time::Duration,
    capacity: usize,
    referenced: impl Fn(Platform, &str) -> bool,
) {
    for (platform, records) in maps.iter_mut() {
        records
            .retain(|key, (_, at)| referenced(*platform, key) || now.duration_since(*at) < grace);
        if records.len() > capacity {
            let mut pending: Vec<_> = records
                .iter()
                .filter(|(key, _)| !referenced(*platform, key))
                .map(|(key, (_, at))| (key.clone(), *at))
                .collect();
            if pending.len() > capacity {
                pending.sort_unstable_by_key(|(_, at)| *at);
                for (key, _) in pending.iter().take(pending.len() - capacity) {
                    records.remove(key);
                }
            }
        }
    }
    maps.retain(|_, records| !records.is_empty());
}

/// Scrollback state carried over when a tab adds or removes a platform with
/// `keep_log` enabled so the removed platform's rows remain visible and the
/// kept platform's live messages/events aren't wiped or re-faded as historical.
pub(crate) struct ScrollbackSnapshot {
    rows: VecDeque<Row>,
    row_keys: HashSet<u64>,
    events: VecDeque<RetainedEvent>,
    events_base: u64,
    struck_ids: HashMap<Platform, HashMap<String, ((), std::time::Instant)>>,
    struck_authors: HashMap<Platform, HashMap<String, (DateTime<Utc>, std::time::Instant)>>,
    suspicious_ids: HashMap<Platform, HashMap<String, (SuspiciousMark, std::time::Instant)>>,
    cosmetics: HashMap<Platform, HashMap<String, (bks_emotes::Cosmetics, std::time::Instant)>>,
}

impl ChannelModel {
    pub(super) fn maybe_prune_side_tables(&mut self) {
        if self.last_side_table_prune.elapsed() >= SIDE_TABLE_PRUNE_INTERVAL {
            self.prune_side_tables();
        }
    }

    fn prune_side_tables(&mut self) {
        let now = std::time::Instant::now();
        self.last_side_table_prune = now;
        if !self.pending_gifts.is_empty() {
            prune_pending_gifts(
                &mut self.pending_gifts,
                now,
                PENDING_GIFT_TTL,
                MAX_PENDING_GIFTS,
            );
        }
        let need_ids = !self.struck_ids.is_empty() || !self.suspicious_ids.is_empty();
        let need_authors = !self.struck_authors.is_empty();
        let need_users = !self.cosmetics.is_empty();
        if !need_ids && !need_authors && !need_users {
            return;
        }
        let mut ids: HashSet<(Platform, &str)> = HashSet::new();
        let mut authors: HashSet<(Platform, Cow<'_, str>)> = HashSet::new();
        let mut users: HashSet<(Platform, &str)> = HashSet::new();
        let messages = self
            .rows
            .iter()
            .filter_map(borrowed_message)
            .chain(
                self.events
                    .iter()
                    .filter_map(|event| event.message.as_deref()),
            )
            .chain(self.pins.values().map(|pin| pin.message.as_ref()));
        for msg in messages {
            if need_ids {
                ids.insert((msg.platform, msg.id.as_str()));
            }
            if need_authors {
                let login = msg.author.login.as_str();
                let norm = if login.is_ascii() && !login.bytes().any(|b| b.is_ascii_uppercase()) {
                    Cow::Borrowed(login)
                } else {
                    Cow::Owned(login.to_lowercase())
                };
                authors.insert((msg.platform, norm));
            }
            if need_users {
                users.insert((msg.platform, msg.author.user_id.as_str()));
            }
        }
        if !self.struck_ids.is_empty() {
            prune_records(
                &mut self.struck_ids,
                now,
                RECORD_GRACE,
                MAX_PENDING_RECORDS,
                |platform, key| ids.contains(&(platform, key)),
            );
        }
        if need_authors {
            prune_records(
                &mut self.struck_authors,
                now,
                RECORD_GRACE,
                MAX_PENDING_RECORDS,
                |platform, key| authors.contains(&(platform, Cow::Borrowed(key))),
            );
        }
        if !self.suspicious_ids.is_empty() {
            prune_records(
                &mut self.suspicious_ids,
                now,
                RECORD_GRACE,
                MAX_PENDING_RECORDS,
                |platform, key| ids.contains(&(platform, key)),
            );
        }
        if need_users {
            // Keep resolved styles at least as long as the bridge deduplicates authors.
            prune_records(
                &mut self.cosmetics,
                now,
                bks_emotes::COSMETICS_TTL,
                4096,
                |platform, key| users.contains(&(platform, key)),
            );
        }
    }

    /// Captures this model's current scrollback, retained events, and render
    /// side-tables for transfer to a newly created model on `keep_log` reconnect.
    pub(crate) fn scrollback_snapshot(&self) -> ScrollbackSnapshot {
        ScrollbackSnapshot {
            rows: self.rows.clone(),
            row_keys: self.row_keys.clone(),
            events: self.events.clone(),
            events_base: self.events_base,
            struck_ids: self.struck_ids.clone(),
            struck_authors: self.struck_authors.clone(),
            suspicious_ids: self.suspicious_ids.clone(),
            cosmetics: self.cosmetics.clone(),
        }
    }

    /// Seeds a freshly created empty model with prior scrollback from a `keep_log`
    /// reconnect. No-op if this model already received rows (e.g. shared with
    /// another tab) or if `snapshot` is empty.
    pub(crate) fn seed_scrollback_if_empty(
        &mut self,
        snapshot: ScrollbackSnapshot,
        cx: &mut Context<Self>,
    ) {
        if !self.rows.is_empty()
            || !self.events.is_empty()
            || (snapshot.rows.is_empty() && snapshot.events.is_empty())
        {
            return;
        }
        self.rows = snapshot.rows;
        self.row_keys = snapshot.row_keys;
        self.events = snapshot.events;
        self.events_base = snapshot.events_base;
        self.struck_ids = snapshot.struck_ids;
        self.struck_authors = snapshot.struck_authors;
        self.suspicious_ids = snapshot.suspicious_ids;
        self.cosmetics = snapshot.cosmetics;
        self.rows_generation += 1;
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_preserves_referenced_records_and_bounds_pending_records() {
        let now = std::time::Instant::now();
        let old = now - RECORD_GRACE;
        let mut entries = HashMap::new();
        entries.insert("retained".to_string(), ((), old));
        entries.insert("expired".to_string(), ((), old));
        for ix in 0..MAX_PENDING_RECORDS + 100 {
            entries.insert(format!("pending-{ix}"), ((), now));
        }
        let mut maps = HashMap::from([(Platform::Twitch, entries)]);
        prune_records(
            &mut maps,
            now,
            RECORD_GRACE,
            MAX_PENDING_RECORDS,
            |_, key| key == "retained",
        );
        assert!(maps[&Platform::Twitch].contains_key("retained"));
        assert!(!maps[&Platform::Twitch].contains_key("expired"));
        assert_eq!(maps[&Platform::Twitch].len(), MAX_PENDING_RECORDS + 1);
        prune_records(
            &mut maps,
            now + RECORD_GRACE,
            RECORD_GRACE,
            MAX_PENDING_RECORDS,
            |_, key| key == "retained",
        );
        assert_eq!(maps[&Platform::Twitch].len(), 1);
        prune_records(
            &mut maps,
            now + RECORD_GRACE,
            RECORD_GRACE,
            MAX_PENDING_RECORDS,
            |_, _| false,
        );
        assert!(maps.is_empty());
    }

    #[test]
    fn cosmetics_survive_the_lookup_deduplication_window() {
        let now = std::time::Instant::now();
        let mut maps = HashMap::from([(
            Platform::Twitch,
            HashMap::from([("returning-author".into(), ((), now - RECORD_GRACE))]),
        )]);
        prune_records(&mut maps, now, bks_emotes::COSMETICS_TTL, 4096, |_, _| {
            false
        });
        assert!(maps[&Platform::Twitch].contains_key("returning-author"));
        prune_records(
            &mut maps,
            now + bks_emotes::COSMETICS_TTL,
            bks_emotes::COSMETICS_TTL,
            4096,
            |_, _| false,
        );
        assert!(maps.is_empty());
    }
}
