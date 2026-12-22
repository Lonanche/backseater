//! The shared **channel model**: the canonical message buffer + per-channel
//! resolved state for one channel set, shared by every view (tab or popped-out
//! window) looking at it.
//!
//! There is one model per joined channel; each view observes it and lays out
//! its own scrollback. A [`ChannelModel`] (a gpui `Entity`) owns the `rows`
//! buffer, the connection ([`Controller`]), and all per-channel state
//! (ban/delete strikes, 7TV cosmetics, pins, live status, picker emotes, mod
//! state). Each `ChatView` holds the same `Entity<ChannelModel>` and reconciles
//! its **own** virtualized `ListState` from the model's granular
//! [`ChannelEvent`]s — so two views on one channel share the buffer and
//! connection but keep independent scroll, selection, ignore/mention filters.
//!
//! The [`ChannelStore`] registry (a gpui global) dedupes by [`ChannelKey`]: the
//! first view of a channel connects; the model is handed out to later views of
//! the same key. It holds only `WeakEntity`s, so when the last `ChatView` on a
//! channel drops, the model drops — ending the drain task and closing the
//! connection — and the dead registry slot self-cleans.
//!
//! **Filtering is per-view, not here**: the model stores *every* message; each
//! view drops its own ignore-list matches and computes its own mention tint at
//! render, so two tabs with different ignore/highlight settings show different
//! subsets of the one shared buffer.

mod gifts;
mod retention;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use bks_core::{Message, Platform};
use bks_platform::{ChatEvent, EventKind, SuspiciousStatus};
use chrono::{DateTime, Utc};
use gpui::prelude::*;
use gpui::{App, Context, Entity, EventEmitter, Global, Task, WeakEntity};

use crate::chatview::{ActivePin, LiveInfo, Row, history_insert_index, row_key};
use crate::controller::Controller;
use crate::session::Session;
use crate::source_hub::DeliveredEvent;
use crate::{MAX_EVENTS, MAX_ROWS};

use gifts::{GiftPendingKey, PendingGift, adopt_preceding_gift_children, gift_group};

/// How long a channel-point reward message (Twitch IRC) waits for its pubsub
/// "X redeemed …" event (or vice-versa) before giving up and rendering alone.
/// The two arrive over separate sockets a beat apart; a couple seconds covers
/// the skew without holding an unpaired message visibly long.
const REWARD_PAIR_WINDOW: std::time::Duration = std::time::Duration::from_secs(3);
const MAX_EVENTS_PER_UPDATE: usize = 64;

fn drain_batch(
    first: DeliveredEvent,
    rx: &smol::channel::Receiver<DeliveredEvent>,
    mut push: impl FnMut(DeliveredEvent),
) {
    let started = std::time::Instant::now();
    push(first);
    for _ in 1..MAX_EVENTS_PER_UPDATE {
        if started.elapsed() >= std::time::Duration::from_millis(4) {
            break;
        }
        let Ok(event) = rx.try_recv() else {
            break;
        };
        push(event);
    }
}

/// A public channel event (sub/gift/raid/…) held in the model's retained
/// [`events`](ChannelModel::events) buffer, which — unlike the chat ring buffer —
/// isn't trimmed when chat fills up, so the events panel keeps its history through
/// a busy chat. Mirrors the fields of [`Row::Event`].
#[derive(Clone)]
pub struct RetainedEvent {
    pub platform: Platform,
    pub kind: EventKind,
    pub text: String,
    pub timestamp: DateTime<Utc>,
    pub message: Option<Arc<Message>>,
    /// Structured extras for the panel's compact rows (see [`bks_platform::EventDetails`]).
    pub details: bks_platform::EventDetails,
    /// For a mass gift's per-recipient event: the sequence number of the batch
    /// announcement it belongs to. Views collapsing gift batches hide these
    /// rows and list their recipients under the summary.
    pub group: Option<u64>,
    /// On a batch announcement: whether any per-recipient event has been grouped
    /// under it yet. Maintained here so the events panel's expandability check is
    /// a field read, not a scan of the whole retained buffer per visible summary
    /// row per frame.
    pub has_grouped_children: bool,
}

/// One message's suspicious-user (monitored/restricted) mark, kept in the
/// model's side-table and rendered as a tinted row + corner pill.
#[derive(Clone)]
pub struct SuspiciousMark {
    pub status: SuspiciousStatus,
    /// Ready-made extra context ("likely ban evader · banned in 2 shared
    /// channels"); empty when the platform sent none.
    pub detail: String,
}

/// Identifies a channel set: the normalized sources a tab is configured with.
/// Two tabs with the same sources share one model. Identity follows the source
/// registry, including case-sensitive YouTube video/channel ids.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct ChannelKey {
    pub twitch: String,
    pub kick: String,
    pub youtube: String,
    pub tiktok: String,
    /// Opaque donation-token key scoping third-party donation feeds to a
    /// specific tab (empty when no donation feed is configured).
    pub donation_key: String,
}

impl ChannelKey {
    pub fn new(twitch: &str, kick: &str, youtube: &str, tiktok: &str) -> Self {
        Self {
            twitch: crate::bridge::canonical_channel(Platform::Twitch, twitch),
            kick: crate::bridge::canonical_channel(Platform::Kick, kick),
            youtube: crate::bridge::canonical_channel(Platform::YouTube, youtube),
            tiktok: crate::bridge::canonical_channel(Platform::TikTok, tiktok),
            donation_key: String::new(),
        }
    }

    /// Builds a normalized [`ChannelKey`] from a tab configuration.
    pub fn from_tab(tab: &crate::tabs::TabConfig) -> Self {
        let mut key = Self::new(
            tab.channel(Platform::Twitch),
            tab.channel(Platform::Kick),
            tab.channel(Platform::YouTube),
            tab.channel(Platform::TikTok),
        );
        if let Some(dk) = &tab.donation_key {
            key.donation_key = dk.trim().to_string();
        }
        key
    }

    /// A key with no channels at all — an unconfigured tab, never shared.
    fn is_empty(&self) -> bool {
        self.twitch.is_empty()
            && self.kick.is_empty()
            && self.youtube.is_empty()
            && self.tiktok.is_empty()
            && self.donation_key.is_empty()
    }
}

/// A granular change to the model's `rows`, emitted so each observing view can
/// apply the *same* structural edit to its own `ListState` (which must stay in
/// lockstep with `rows` for the virtualized log).
#[derive(Clone)]
pub enum ChannelEvent {
    /// A row was appended at the end (index = its position at emit time; valid
    /// for `ListState` splicing since views apply events in emit order). For a
    /// message row the message rides along — subscribers run only after the
    /// whole update burst, when a ring trim may already have shifted (or
    /// dropped) the row, so they must not look it up by index.
    Appended {
        index: usize,
        msg: Option<std::sync::Arc<Message>>,
        is_message: bool,
        /// The row replays the join backlog (a historical message *or* event) —
        /// it must never flash the tab. Carried on the event because a
        /// historical event without an attached message has `msg: None`,
        /// indistinguishable from a live notice row.
        historical: bool,
        /// The model's [`rows_generation`](ChannelModel::rows_generation) right
        /// after this mutation.
        generation: u64,
    },
    /// A row was inserted at `index` (history backfill placement — insertion
    /// only ever happens for historical rows, so unlike
    /// [`Appended`](Self::Appended) it carries no `historical` flag).
    Inserted {
        index: usize,
        msg: Option<std::sync::Arc<Message>>,
        is_message: bool,
        generation: u64,
    },
    /// The front row was dropped (ring-buffer trim past `MAX_ROWS`).
    RemovedFront {
        generation: u64,
    },
    /// A retained event was appended to the [`events`](ChannelModel::events)
    /// buffer, identified by its stable sequence number.
    EventAppended {
        seq: u64,
    },
    /// Earlier per-recipient gift events were retroactively grouped under a
    /// mass-gift announcement that arrived after them.
    EventsGrouped {
        platform: Platform,
        seqs: Vec<u64>,
    },
    /// The events buffer trimmed old entries past `MAX_EVENTS`.
    EventsTrimmed,
    /// Only the matching rows need new measurements; other updates just repaint.
    RowsChanged(RowChange),
    Repaint,
    PinsChanged,
    ActivityChanged,
    RedemptionsChanged,
    EmotesChanged,
    StatusChanged,
    /// A viewer count changed (status bar / tooltip only; no log re-measure).
    ViewersChanged,
    /// A platform's chat-restriction modes changed (mode bar only).
    ChatModesChanged,
    /// A platform's stream just transitioned to live (`false` -> `true`).
    WentLive {
        platform: bks_core::Platform,
    },
    /// Streamlabs / StreamElements connection status changed for this channel.
    DonationStatusChanged,
    /// A message, author, or channel chat was deleted/banned/cleared.
    Struck {
        platform: Platform,
        target: StrikeTarget,
    },
}

/// Identifies what was struck by a moderation delete/ban/clear event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StrikeTarget {
    Message(String),
    Author { login: String, cutoff_ms: i64 },
    ClearAll,
}

/// Match identities after the structural event batch has settled; indices in an
/// emitted event can already be stale when a ring-buffer trim is delivered.
#[derive(Clone)]
pub enum RowChange {
    All,
    Message(Platform, String),
    Author(Platform, String),
    /// Relayed (shared-chat) messages from one source channel.
    Source(Platform, String),
}

impl RowChange {
    pub fn matches(&self, row: &Row) -> bool {
        if matches!(self, Self::All) {
            return true;
        }
        if let Row::AutoMod { message_id, .. } = row {
            return matches!(self, Self::Message(Platform::Twitch, id) if id == message_id);
        }
        if let (
            Self::Source(platform, id),
            Row::Event {
                platform: ev_platform,
                source: Some(src),
                ..
            },
        ) = (self, row)
            && *platform == *ev_platform
            && src.id == *id
        {
            return true;
        }
        let Some(msg) = borrowed_message(row) else {
            return false;
        };
        match self {
            Self::All => true,
            Self::Message(platform, id) => *platform == msg.platform && *id == msg.id,
            Self::Author(platform, id) => *platform == msg.platform && *id == msg.author.user_id,
            Self::Source(platform, id) => {
                *platform == msg.platform && msg.source.as_ref().is_some_and(|s| s.id == *id)
            }
        }
    }
}

pub(super) fn borrowed_message(row: &Row) -> Option<&Message> {
    match row {
        Row::Message { msg, .. } => Some(msg),
        Row::Event {
            message: Some(msg), ..
        } => Some(msg),
        _ => None,
    }
}

/// Moderation roles the logged-in user holds for a channel on a platform.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ModRole {
    pub moderator: bool,
    pub broadcaster: bool,
}

/// One channel's shared model: the message buffer + connection + per-channel state.
pub struct ChannelModel {
    /// The canonical row buffer, shared by every view. Holds *all* messages
    /// (unfiltered); views apply their own ignore/mention at render.
    pub rows: VecDeque<Row>,
    /// Retained public events (sub/gift/raid/…) for the events panel, kept
    /// separately from `rows` so a busy chat trimming the ring buffer can't drop
    /// them.
    pub events: VecDeque<RetainedEvent>,
    /// How many events have been trimmed off the front of `events` over the
    /// model's life.
    pub events_base: u64,
    /// Mass-gift batches still expecting per-recipient events.
    pending_gifts: HashMap<GiftPendingKey, PendingGift>,
    /// Keys of rows present, so a reconnect's refetched history can't duplicate a
    /// row already shown (deduped once here, not per view).
    row_keys: HashSet<u64>,
    /// Bumped on every structural row mutation (push/insert/pop).
    rows_generation: u64,
    /// Single messages struck by a deletion, keyed platform → set of msg ids.
    struck_ids: HashMap<Platform, HashMap<String, ((), std::time::Instant)>>,
    /// Ban/timeout fades keyed platform → (lowercased login → cutoff time).
    struck_authors: HashMap<Platform, HashMap<String, (DateTime<Utc>, std::time::Instant)>>,
    /// Suspicious-user (Twitch "Low Trust") marks keyed platform → (msg id → (mark, recorded_at)).
    suspicious_ids: HashMap<Platform, HashMap<String, (SuspiciousMark, std::time::Instant)>>,
    /// Resolved 7TV cosmetics keyed platform → (user_id → cosmetics).
    cosmetics: HashMap<Platform, HashMap<String, (bks_emotes::Cosmetics, std::time::Instant)>>,
    last_side_table_prune: std::time::Instant,
    /// Active pinned message per platform (shown as a banner).
    pub pins: HashMap<Platform, ActivePin>,
    /// Live activity slots per platform (Shared Chat, Hype Train, Polls, Predictions, Goals, Charity).
    pub activities: HashMap<(Platform, bks_platform::ActivitySlot), bks_platform::StreamActivity>,
    /// Latest live status per platform (for the tab strip's hover tooltip).
    pub live_status: HashMap<Platform, LiveInfo>,
    /// Latest concurrent viewer count per platform (for the status bar).
    pub viewer_counts: HashMap<Platform, u64>,
    /// Active chat-restriction modes per platform (for the mode bar above the composer).
    pub chat_modes: HashMap<Platform, bks_platform::ChatModes>,
    /// Picker emote sets per platform (channel 7TV + native).
    pub emotes: HashMap<Platform, Arc<[Arc<bks_core::Emote>]>>,
    /// Per-platform moderation and broadcaster roles for the logged-in account.
    pub mod_roles: HashMap<Platform, ModRole>,
    /// Platforms whose rich moderator feed (Twitch EventSub) is live — suppresses
    /// the generic ban/timeout notice fallback.
    pub rich_mod_feed: HashSet<Platform>,
    /// Reward messages (Twitch IRC PRIVMSGs carrying a `custom-reward-id`) held
    /// back until their pubsub "X redeemed …" event arrives.
    pending_reward_msgs: HashMap<String, VecDeque<(Arc<Message>, bool)>>,
    /// Redeemers whose "X redeemed …" event was just rendered without its message.
    recent_reward_events: HashMap<String, std::time::Instant>,
    /// One past the last event sequence number the alert ping has played for.
    event_sound_mark: std::cell::Cell<u64>,
    /// Live connection status of Streamlabs / StreamElements donation feeds.
    pub donation_status: crate::donations::DonationStatus,
    /// Supervises the Streamlabs / StreamElements WebSocket tasks for this channel.
    donations: crate::donations::DonationHandle,
    /// Watches [`donations`](Self::donations) status changes.
    _donation_status_task: Task<()>,
    /// The connection handle (send/moderation), shared by every view.
    pub controller: Controller,
    /// Drains the connection's event stream into this model. Dropping the model
    /// (last view closed) drops this task, closing the connection.
    _drain: Task<()>,
}

impl EventEmitter<ChannelEvent> for ChannelModel {}

impl ChannelModel {
    /// The current row count (each view sizes its `ListState` to this).
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// The retained event with stable sequence number `seq`, or `None` if it
    /// has been trimmed.
    pub fn event_at(&self, seq: u64) -> Option<&RetainedEvent> {
        let ix = seq.checked_sub(self.events_base)?;
        self.events.get(ix as usize)
    }

    /// Hot-reloads this channel's Streamlabs / StreamElements donation feeds
    /// without reconnecting any chat platforms.
    pub fn set_donation_tokens(
        &mut self,
        tokens: crate::donations::DonationTokens,
        cx: &mut Context<Self>,
    ) {
        self.donations.apply_tokens(tokens);
        self.donation_status = self.donations.status();
        cx.emit(ChannelEvent::DonationStatusChanged);
        cx.notify();
    }

    /// Fires a local test donation preview into this channel's Events panel.
    pub fn send_test_donation(&self, provider: bks_platform::DonationProvider) {
        self.donations.send_test_donation(provider);
    }

    /// Claims the alert ping for event `seq`: true exactly once per event no
    /// matter how many views observe this model.
    pub fn claim_event_sound(&self, seq: u64) -> bool {
        if self.event_sound_mark.get() > seq {
            return false;
        }
        self.event_sound_mark.set(seq + 1);
        true
    }

    /// Returns the cached picker emotes for `platform` (empty slice if none yet).
    pub fn emotes(&self, platform: Platform) -> &[Arc<bks_core::Emote>] {
        self.emotes.get(&platform).map(Arc::as_ref).unwrap_or(&[])
    }

    /// Whether the logged-in user moderates `platform`'s channel.
    pub fn can_moderate(&self, platform: Platform) -> bool {
        self.mod_roles
            .get(&platform)
            .is_some_and(|role| role.moderator)
    }

    /// The platforms of this channel the logged-in user can moderate, in a
    /// fixed order.
    pub fn mod_platforms(&self) -> Vec<Platform> {
        [Platform::Twitch, Platform::Kick, Platform::YouTube]
            .into_iter()
            .filter(|p| match p {
                Platform::Twitch => self.controller.has_twitch(),
                Platform::Kick => self.controller.has_kick(),
                Platform::YouTube => self.controller.has_youtube(),
                _ => false,
            })
            .filter(|p| self.can_moderate(*p))
            .collect()
    }

    /// Whether the logged-in user *owns* `platform`'s channel.
    pub fn is_broadcaster(&self, platform: Platform) -> bool {
        self.mod_roles
            .get(&platform)
            .is_some_and(|role| role.broadcaster)
    }

    pub fn is_struck(&self, msg: &Message) -> bool {
        if self.struck_ids.is_empty() && self.struck_authors.is_empty() {
            return false;
        }
        if self
            .struck_ids
            .get(&msg.platform)
            .is_some_and(|ids| ids.contains_key(msg.id.as_str()))
        {
            return true;
        }
        let Some(authors) = self.struck_authors.get(&msg.platform) else {
            return false;
        };
        let login = &msg.author.login;
        let cutoff = if login.chars().any(char::is_uppercase) {
            authors.get(&login.to_lowercase())
        } else {
            authors.get(login.as_str())
        };
        cutoff.is_some_and(|&(cutoff, _)| msg.timestamp <= cutoff)
    }

    /// The suspicious-user mark on a message, if any.
    pub fn suspicious_for(&self, msg: &Message) -> Option<&SuspiciousMark> {
        if self.suspicious_ids.is_empty() || msg.id.is_empty() {
            return None;
        }
        self.suspicious_ids
            .get(&msg.platform)?
            .get(msg.id.as_str())
            .map(|(mark, _)| mark)
    }

    /// The cosmetics resolved for a chatter, if any (applied at render time).
    pub fn cosmetics_for(
        &self,
        platform: Platform,
        user_id: &str,
    ) -> Option<&bks_emotes::Cosmetics> {
        if !bks_emotes::paints_enabled() || self.cosmetics.is_empty() || user_id.is_empty() {
            return None;
        }
        self.cosmetics
            .get(&platform)?
            .get(user_id)
            .map(|(value, _)| value)
    }

    /// Forgets all resolved cosmetics (7TV-cosmetics toggle turned off).
    pub fn clear_cosmetics(&mut self, cx: &mut Context<Self>) {
        self.cosmetics.clear();
        cx.emit(ChannelEvent::RowsChanged(RowChange::All));
        cx.notify();
    }

    // --- Buffer mutations (each emits a ChannelEvent so views reconcile) ---

    fn row_push_back(&mut self, row: Row, cx: &mut Context<Self>) -> bool {
        if !self.note_row_key(&row) {
            return false;
        }
        let ix = self.rows.len();
        let msg = row_message(&row);
        let is_message = matches!(row, Row::Message { .. });
        let historical = row_historical(&row);
        self.rows.push_back(row);
        self.rows_generation += 1;
        cx.emit(ChannelEvent::Appended {
            index: ix,
            msg,
            is_message,
            historical,
            generation: self.rows_generation,
        });
        true
    }

    fn row_insert(&mut self, ix: usize, row: Row, cx: &mut Context<Self>) -> bool {
        if !self.note_row_key(&row) {
            return false;
        }
        let msg = row_message(&row);
        let is_message = matches!(row, Row::Message { .. });
        self.rows.insert(ix, row);
        self.rows_generation += 1;
        cx.emit(ChannelEvent::Inserted {
            index: ix,
            msg,
            is_message,
            generation: self.rows_generation,
        });
        true
    }

    fn row_pop_front(&mut self, cx: &mut Context<Self>) {
        if let Some(row) = self.rows.pop_front() {
            if let Some(key) = row_key(&row) {
                self.row_keys.remove(&key);
            }
            if let Row::Message { msg, .. } = &row
                && let Some(ids) = self.suspicious_ids.get_mut(&msg.platform)
            {
                ids.remove(msg.id.as_str());
            }
            self.rows_generation += 1;
            cx.emit(ChannelEvent::RemovedFront {
                generation: self.rows_generation,
            });
        }
    }

    /// A counter bumped on every structural `rows` mutation.
    pub fn rows_generation(&self) -> u64 {
        self.rows_generation
    }

    /// The sequence number the *next* retained event will get (`events_base` +
    /// current length).
    pub fn next_event_seq(&self) -> u64 {
        self.events_base + self.events.len() as u64
    }

    fn historical_insert_ix(&self, ts: DateTime<Utc>) -> Option<usize> {
        match self.rows.back() {
            Some(Row::Message { msg, historical })
                if (*historical || msg.historical) && msg.timestamp <= ts =>
            {
                None
            }
            Some(Row::Event {
                historical: true,
                timestamp,
                ..
            }) if *timestamp <= ts => None,
            _ => history_insert_index(self.rows.iter(), ts),
        }
    }

    /// Records `row`'s key; `false` means an identical row is already present.
    fn note_row_key(&mut self, row: &Row) -> bool {
        match row_key(row) {
            Some(key) => self.row_keys.insert(key),
            None => true,
        }
    }

    fn handle_reward_message(
        &mut self,
        msg: Arc<Message>,
        historical: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let key = msg.author.display_name.to_lowercase();
        let recent = self
            .recent_reward_events
            .get(&key)
            .is_some_and(|at| at.elapsed() < REWARD_PAIR_WINDOW);
        if recent {
            self.recent_reward_events.remove(&key);
            return self.insert_message(msg, historical, cx);
        }
        let msg_id = msg.id.clone();
        self.pending_reward_msgs
            .entry(key.clone())
            .or_default()
            .push_back((msg, historical));
        cx.spawn(async move |model, cx| {
            cx.background_executor().timer(REWARD_PAIR_WINDOW).await;
            let _ = model.update(cx, |model, cx| {
                if let Some((msg, historical)) = model.take_pending_reward_msg_by_id(&key, &msg_id)
                    && model.insert_message(msg, historical, cx)
                {
                    cx.notify();
                }
            });
        })
        .detach();
        false
    }

    fn take_pending_reward_msg_by_id(
        &mut self,
        key: &str,
        msg_id: &str,
    ) -> Option<(Arc<Message>, bool)> {
        let queue = self.pending_reward_msgs.get_mut(key)?;
        let msg = if !msg_id.is_empty() {
            queue
                .iter()
                .position(|(m, _)| m.id == msg_id)
                .and_then(|i| queue.remove(i))
        } else {
            queue.pop_front()
        };
        if queue.is_empty() {
            self.pending_reward_msgs.remove(key);
        }
        msg
    }

    fn take_pending_reward_msg(
        &mut self,
        key: &str,
        want_text: Option<&str>,
    ) -> Option<Arc<Message>> {
        let queue = self.pending_reward_msgs.get_mut(key)?;
        let msg = want_text
            .and_then(|want| queue.iter().position(|(m, _)| m.raw_text == want))
            .and_then(|i| queue.remove(i))
            .or_else(|| queue.pop_front())
            .map(|(m, _)| m);
        if queue.is_empty() {
            self.pending_reward_msgs.remove(key);
        }
        msg
    }

    fn insert_message(
        &mut self,
        msg: Arc<Message>,
        historical: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let historical = historical || msg.historical;
        if !historical {
            return self.row_push_back(Row::Message { msg, historical }, cx);
        }
        match self.historical_insert_ix(msg.timestamp) {
            Some(i) => self.row_insert(i, Row::Message { msg, historical }, cx),
            None => self.row_push_back(Row::Message { msg, historical }, cx),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_live_event(
        &mut self,
        platform: Platform,
        kind: EventKind,
        text: String,
        timestamp: DateTime<Utc>,
        mut message: Option<Arc<Message>>,
        details: bks_platform::EventDetails,
        cx: &mut Context<Self>,
    ) {
        if kind == EventKind::Reward
            && let Some(name) = details.actor.as_deref()
        {
            let key = name.to_lowercase();
            let want = details.redeem_input.as_deref();
            if let Some(reward_msg) = self.take_pending_reward_msg(&key, want) {
                message = Some(reward_msg);
            } else {
                self.recent_reward_events
                    .retain(|_, at| at.elapsed() < REWARD_PAIR_WINDOW);
                self.recent_reward_events
                    .insert(key, std::time::Instant::now());
            }
        }
        let next_seq = self.events_base + self.events.len() as u64;
        let now = std::time::Instant::now();
        let adopted = if details.gift_count.is_some_and(|c| c > 0) {
            adopt_preceding_gift_children(
                &mut self.events,
                self.events_base,
                platform,
                timestamp,
                &details,
                next_seq,
            )
        } else {
            Vec::new()
        };
        let group = gift_group(
            &mut self.pending_gifts,
            &details,
            platform,
            next_seq,
            adopted.len() as u32,
            now,
        );
        if let Some(g) = group
            && let Some(ix) = g.checked_sub(self.events_base)
            && let Some(summary) = self.events.get_mut(ix as usize)
        {
            summary.has_grouped_children = true;
        }
        let accent = details.accent;
        let actor = details.actor.clone();
        let source = details.source.clone();
        let donation = details.donation_provider.map(|provider| {
            Box::new(crate::chatview::DonationRowDetails {
                provider,
                amount: details.donation_amount.clone().unwrap_or_default(),
                message: details.donation_message.clone(),
                is_test: details.is_test,
            })
        });
        let has_grouped_children = !adopted.is_empty();
        self.events.push_back(RetainedEvent {
            platform,
            kind,
            text: text.clone(),
            timestamp,
            message: message.clone(),
            details,
            group,
            has_grouped_children,
        });
        if !adopted.is_empty() {
            cx.emit(ChannelEvent::EventsGrouped {
                platform,
                seqs: adopted,
            });
        }
        cx.emit(ChannelEvent::EventAppended { seq: next_seq });
        let mut trimmed = false;
        while self.events.len() > MAX_EVENTS {
            self.events.pop_front();
            self.events_base += 1;
            trimmed = true;
        }
        if trimmed {
            cx.emit(ChannelEvent::EventsTrimmed);
        }
        self.row_push_back(
            Row::Event {
                platform,
                kind,
                text,
                timestamp,
                message,
                accent,
                actor,
                source,
                donation,
                historical: false,
            },
            cx,
        );
    }

    fn mark_banned(
        &mut self,
        platform: Platform,
        login: &str,
        timestamp: Option<DateTime<Utc>>,
        cx: &mut Context<Self>,
    ) {
        let cutoff = timestamp.unwrap_or_else(Utc::now);
        let lower = login.to_lowercase();
        self.struck_authors
            .entry(platform)
            .or_default()
            .insert(lower.clone(), (cutoff, std::time::Instant::now()));
        cx.emit(ChannelEvent::Repaint);
        cx.emit(ChannelEvent::Struck {
            platform,
            target: StrikeTarget::Author {
                login: lower,
                cutoff_ms: cutoff.timestamp_millis(),
            },
        });
    }

    fn mark_deleted(&mut self, platform: Platform, message_id: &str, cx: &mut Context<Self>) {
        self.struck_ids
            .entry(platform)
            .or_default()
            .insert(message_id.to_string(), ((), std::time::Instant::now()));
        cx.emit(ChannelEvent::Repaint);
        cx.emit(ChannelEvent::Struck {
            platform,
            target: StrikeTarget::Message(message_id.to_string()),
        });
    }

    fn resolve_automod(
        &mut self,
        message_id: &str,
        status: bks_platform::AutoModStatus,
        moderator: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        for row in &mut self.rows {
            if let Row::AutoMod {
                message_id: id,
                resolved,
                ..
            } = row
                && id == message_id
            {
                *resolved = Some((status, moderator.to_string()));
                cx.emit(ChannelEvent::RowsChanged(RowChange::Message(
                    Platform::Twitch,
                    message_id.to_string(),
                )));
                return true;
            }
        }
        false
    }

    fn schedule_pin_expiry(&self, platform: Platform, cx: &mut Context<Self>) {
        let Some(pin) = self.pins.get(&platform) else {
            return;
        };
        let Some(ends_at) = pin.ends_at else { return };
        let msg_id = pin.message.id.clone();
        let wait = (ends_at - chrono::Utc::now()).to_std().unwrap_or_default()
            + std::time::Duration::from_millis(50);
        cx.spawn(async move |model, cx| {
            cx.background_executor().timer(wait).await;
            let _ = model.update(cx, |model, cx| {
                let expired = model
                    .pins
                    .get(&platform)
                    .is_some_and(|p| p.message.id == msg_id && p.expired());
                if expired {
                    model.pins.remove(&platform);
                    cx.emit(ChannelEvent::PinsChanged);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Applies one connector event to the shared model. Returns whether any
    /// model state changed; callers draining a batch coalesce `cx.notify()`.
    pub fn push(&mut self, delivered: DeliveredEvent, cx: &mut Context<Self>) -> bool {
        let seed_historical = delivered.historical;
        let mut changed = match delivered.event.as_ref() {
            ChatEvent::Message(msg) => {
                if crate::settings::global_ignored(msg) {
                    return false;
                }
                let historical = seed_historical || msg.historical;
                let msg = Arc::clone(msg);
                if msg.reward_id.is_some() {
                    self.handle_reward_message(msg, historical, cx)
                } else {
                    self.insert_message(msg, historical, cx)
                }
            }
            ChatEvent::System(text) => {
                tracing::info!("{text}");
                return false;
            }
            ChatEvent::LiveRefresh { .. } | ChatEvent::Channel(_) => return false,
            ChatEvent::ClearChat {
                platform,
                user,
                historical,
                timestamp,
            } => {
                let platform = *platform;
                let historical = *historical;
                let timestamp = *timestamp;
                let mut mutated = false;
                if let Some(u) = user.as_deref() {
                    self.mark_banned(platform, u, timestamp, cx);
                    mutated = true;
                } else if !(seed_historical || historical) {
                    cx.emit(ChannelEvent::Struck {
                        platform,
                        target: StrikeTarget::ClearAll,
                    });
                    mutated = true;
                }
                if !(seed_historical || historical) && !self.rich_mod_feed.contains(&platform) {
                    let note = match user.as_deref() {
                        Some(u) if platform == Platform::YouTube => {
                            format!("{u} was hidden or timed out")
                        }
                        Some(u) => format!("{u} was timed out / banned"),
                        None => "chat was cleared".to_string(),
                    };
                    mutated |= self.row_push_back(
                        Row::System {
                            platform: None,
                            text: note,
                        },
                        cx,
                    );
                }
                mutated
            }
            ChatEvent::ModFeed { platform, active } => {
                if *active {
                    self.rich_mod_feed.insert(*platform)
                } else {
                    self.rich_mod_feed.remove(platform)
                }
            }
            ChatEvent::AutoModResolved {
                message_id,
                status,
                moderator,
                ..
            } => self.resolve_automod(message_id, *status, moderator, cx),
            ChatEvent::ModStatus {
                platform,
                is_mod,
                is_broadcaster,
            } => {
                let platform = *platform;
                let changed = if matches!(
                    platform,
                    Platform::Twitch | Platform::Kick | Platform::YouTube
                ) {
                    let role = self.mod_roles.entry(platform).or_default();
                    let next = ModRole {
                        moderator: *is_mod,
                        broadcaster: *is_broadcaster,
                    };
                    let changed = *role != next;
                    *role = next;
                    changed
                } else {
                    false
                };
                if changed {
                    cx.emit(ChannelEvent::RowsChanged(RowChange::All));
                }
                changed
            }
            ChatEvent::DeleteMessage {
                platform,
                message_id,
            } => {
                self.mark_deleted(*platform, message_id, cx);
                true
            }
            ChatEvent::UnpinMessage { platform } => {
                let removed = self.pins.remove(platform).is_some();
                if removed {
                    cx.emit(ChannelEvent::PinsChanged);
                }
                removed
            }
            ChatEvent::Viewers { platform, count } => {
                let platform = *platform;
                let changed = match *count {
                    Some(n) => {
                        let live = self.live_status.get(&platform).is_none_or(|s| s.live);
                        live && self.viewer_counts.insert(platform, n) != Some(n)
                    }
                    None => self.viewer_counts.remove(&platform).is_some(),
                };
                if changed {
                    cx.emit(ChannelEvent::ViewersChanged);
                }
                changed
            }
            ChatEvent::ChatModes { platform, modes } => {
                let platform = *platform;
                let modes = *modes;
                let changed = if modes.any() {
                    self.chat_modes.insert(platform, modes) != Some(modes)
                } else {
                    self.chat_modes.remove(&platform).is_some()
                };
                if changed {
                    cx.emit(ChannelEvent::ChatModesChanged);
                }
                changed
            }
            ChatEvent::Emotes { platform, emotes } => {
                self.emotes.insert(*platform, Arc::clone(emotes));
                cx.emit(ChannelEvent::EmotesChanged);
                true
            }
            ChatEvent::Activity(ev) => {
                let key = (ev.platform, ev.slot);
                let changed = match &ev.activity {
                    Some(bks_platform::StreamActivity::HypeTrain(ht)) if ht.ended => {
                        self.activities.remove(&key).is_some()
                    }
                    Some(act) => {
                        if self.activities.get(&key) == Some(act) {
                            false
                        } else {
                            self.activities.insert(key, act.clone());
                            true
                        }
                    }
                    None => self.activities.remove(&key).is_some(),
                };
                if changed {
                    cx.emit(ChannelEvent::ActivityChanged);
                }
                changed
            }
            ChatEvent::RedemptionsChanged { .. } => {
                if !seed_historical {
                    cx.emit(ChannelEvent::RedemptionsChanged);
                    true
                } else {
                    false
                }
            }
            ChatEvent::Event(ev)
                if self.row_keys.contains(&crate::chatview::event_row_key(
                    ev.platform,
                    &ev.timestamp,
                    &ev.text,
                )) =>
            {
                return false;
            }
            _ => {
                let event = match Arc::try_unwrap(delivered.event) {
                    Ok(ev) => ev,
                    Err(arc) => (*arc).clone(),
                };
                match event {
                    ChatEvent::Notice(text) => self.row_push_back(
                        Row::System {
                            platform: None,
                            text,
                        },
                        cx,
                    ),
                    ChatEvent::PlatformNotice { platform, text } => self.row_push_back(
                        Row::System {
                            platform: Some(platform),
                            text,
                        },
                        cx,
                    ),
                    ChatEvent::Error(text) => {
                        self.row_push_back(Row::Error { text, action: None }, cx)
                    }
                    ChatEvent::ActionError(err) => self.row_push_back(
                        Row::Error {
                            text: err.text,
                            action: Some((err.action_label, err.action_url)),
                        },
                        cx,
                    ),
                    ChatEvent::Event(ev) => {
                        let bks_platform::EventPayload {
                            platform,
                            kind,
                            text,
                            timestamp,
                            message,
                            details,
                        } = *ev;
                        if seed_historical || details.historical {
                            let donation = details.donation_provider.map(|provider| {
                                Box::new(crate::chatview::DonationRowDetails {
                                    provider,
                                    amount: details.donation_amount.unwrap_or_default(),
                                    message: details.donation_message,
                                    is_test: details.is_test,
                                })
                            });
                            let row = Row::Event {
                                platform,
                                kind,
                                text,
                                timestamp,
                                message,
                                accent: details.accent,
                                actor: details.actor,
                                source: details.source,
                                donation,
                                historical: true,
                            };
                            match self.historical_insert_ix(timestamp) {
                                Some(i) => self.row_insert(i, row, cx),
                                None => self.row_push_back(row, cx),
                            }
                        } else {
                            self.push_live_event(
                                platform, kind, text, timestamp, message, details, cx,
                            );
                            true
                        }
                    }
                    ChatEvent::AutoModHeld(ev) => {
                        let bks_platform::AutoModHeldEvent {
                            historical,
                            message_id,
                            user,
                            text,
                            reason,
                            ..
                        } = *ev;
                        let is_hist = seed_historical || historical;
                        if !is_hist {
                            if crate::settings::automod_sound_enabled() {
                                crate::sound::play(crate::settings::SoundKind::AutoMod);
                            }
                            let title = format!("AutoMod held a message from {user}");
                            crate::toast::notify(
                                crate::settings::ToastKind::AutoMod,
                                &title,
                                &text,
                            );
                        }
                        self.row_push_back(
                            Row::AutoMod {
                                historical: is_hist,
                                message_id,
                                user,
                                text,
                                reason,
                                resolved: None,
                            },
                            cx,
                        )
                    }
                    ChatEvent::Suspicious {
                        platform,
                        status,
                        detail,
                        message,
                    } => {
                        self.suspicious_ids.entry(platform).or_default().insert(
                            message.id.clone(),
                            (SuspiciousMark { status, detail }, std::time::Instant::now()),
                        );
                        let already_shown = !message.id.is_empty()
                            && self
                                .row_keys
                                .contains(&crate::chatview::message_row_key(platform, &message.id));
                        if already_shown {
                            cx.emit(ChannelEvent::RowsChanged(RowChange::Message(
                                platform,
                                message.id.clone(),
                            )));
                            true
                        } else if status == SuspiciousStatus::Restricted {
                            if !crate::settings::global_ignored(&message) {
                                let historical = seed_historical || message.historical;
                                self.insert_message(message, historical, cx)
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    }
                    ChatEvent::PinMessage {
                        platform,
                        pinned_by,
                        message,
                        ends_at,
                    } => {
                        self.pins.insert(
                            platform,
                            ActivePin {
                                pinned_by,
                                message,
                                ends_at,
                            },
                        );
                        cx.emit(ChannelEvent::PinsChanged);
                        if ends_at.is_some() {
                            self.schedule_pin_expiry(platform, cx);
                        }
                        true
                    }
                    ChatEvent::Live(ev) => {
                        let bks_platform::LiveEvent {
                            platform,
                            historical,
                            live,
                            title,
                            game,
                            started_at,
                            last_stream,
                            link,
                        } = *ev;
                        let historical = seed_historical || historical;
                        let prev_info = self.live_status.get(&platform);
                        let prev_live = prev_info.map(|p| p.live);
                        let flag_changed = match prev_live {
                            Some(prev) => prev != live,
                            None => live,
                        };
                        let (game, started_at, link) = if live && prev_live == Some(true) {
                            let prev = prev_info.expect("prev_live == Some(true)");
                            (
                                if game.is_empty() {
                                    prev.game.clone()
                                } else {
                                    game
                                },
                                started_at.or(prev.started_at),
                                link.or_else(|| prev.link.clone()),
                            )
                        } else {
                            (game, started_at, link)
                        };
                        self.live_status.insert(
                            platform,
                            LiveInfo {
                                live,
                                title: title.clone(),
                                game,
                                started_at,
                                last_stream,
                                link,
                            },
                        );
                        if !live {
                            self.viewer_counts.remove(&platform);
                        }
                        if flag_changed && !historical {
                            self.row_push_back(
                                Row::Live {
                                    platform,
                                    live,
                                    title,
                                },
                                cx,
                            );
                            if live {
                                cx.emit(ChannelEvent::WentLive { platform });
                            }
                        } else {
                            cx.emit(ChannelEvent::StatusChanged);
                        }
                        true
                    }
                    ChatEvent::Cosmetics(ev) => {
                        let bks_platform::CosmeticsEvent {
                            platform,
                            user_id,
                            paint,
                            badge,
                        } = *ev;
                        self.cosmetics.entry(platform).or_default().insert(
                            user_id.clone(),
                            (
                                bks_emotes::Cosmetics { paint, badge },
                                std::time::Instant::now(),
                            ),
                        );
                        cx.emit(ChannelEvent::RowsChanged(RowChange::Author(
                            platform, user_id,
                        )));
                        true
                    }
                    ChatEvent::SourceResolved {
                        platform,
                        source_id,
                    } => {
                        cx.emit(ChannelEvent::RowsChanged(RowChange::Source(
                            platform, source_id,
                        )));
                        true
                    }
                    _ => unreachable!("handled in reference match above"),
                }
            }
        };
        while self.rows.len() > MAX_ROWS {
            self.row_pop_front(cx);
            changed = true;
        }
        changed
    }
}

fn row_message(row: &Row) -> Option<std::sync::Arc<Message>> {
    match row {
        Row::Message { msg, .. } => Some(Arc::clone(msg)),
        Row::Event {
            message: Some(msg), ..
        } => Some(Arc::clone(msg)),
        _ => None,
    }
}

fn row_historical(row: &Row) -> bool {
    match row {
        Row::Message { msg, historical } => *historical || msg.historical,
        Row::Event { historical, .. } | Row::AutoMod { historical, .. } => *historical,
        _ => false,
    }
}

/// Holds only weak refs so a model drops when its last view closes.
#[derive(Default)]
struct ChannelStore {
    channels: HashMap<ChannelKey, WeakEntity<ChannelModel>>,
}

impl Global for ChannelStore {}

/// Returns the shared [`ChannelModel`] for `key`, connecting on first use. Later
/// views of the same key get the same entity (shared buffer + connection). An
/// empty key (unconfigured tab) always gets a fresh, unregistered model.
#[allow(clippy::too_many_arguments)]
pub fn get_or_create(
    key: ChannelKey,
    config_twitch: &str,
    config_kick: &str,
    config_youtube: &str,
    config_tiktok: &str,
    donation_key: Option<&str>,
    session: Session,
    cx: &mut App,
) -> Entity<ChannelModel> {
    if !cx.has_global::<ChannelStore>() {
        cx.set_global(ChannelStore::default());
    }
    if !key.is_empty()
        && let Some(weak) = cx.global::<ChannelStore>().channels.get(&key)
        && let Some(model) = weak.upgrade()
    {
        return model;
    }

    let donation_tokens = crate::donations::store::get_tokens(donation_key);
    let model = build_model(
        config_twitch,
        config_kick,
        config_youtube,
        config_tiktok,
        donation_tokens,
        session,
        cx,
    );
    if !key.is_empty() {
        let store = cx.global_mut::<ChannelStore>();
        store.channels.retain(|_, weak| weak.upgrade().is_some());
        store.channels.insert(key, model.downgrade());
    }
    model
}

fn build_model(
    twitch: &str,
    kick: &str,
    youtube: &str,
    tiktok: &str,
    donation_tokens: crate::donations::DonationTokens,
    session: Session,
    cx: &mut App,
) -> Entity<ChannelModel> {
    let (rx, controller, donations) =
        crate::bridge::connect(session, twitch, kick, youtube, tiktok, donation_tokens);
    model_from_connection(rx, controller, donations, cx)
}

fn model_from_connection(
    rx: smol::channel::Receiver<DeliveredEvent>,
    controller: Controller,
    donations: crate::donations::DonationHandle,
    cx: &mut App,
) -> Entity<ChannelModel> {
    let initial_donation_status = donations.status();
    let mut status_rx = donations.subscribe_status();
    let (status_tx_ui, status_rx_ui) =
        smol::channel::bounded::<crate::donations::DonationStatus>(16);
    controller.runtime().spawn(async move {
        while status_rx.changed().await.is_ok() {
            let next = status_rx.borrow_and_update().clone();
            if status_tx_ui.send(next).await.is_err() {
                break;
            }
        }
    });
    cx.new(|cx| {
        let drain = cx.spawn(async move |weak: WeakEntity<ChannelModel>, cx| {
            while let Ok(event) = rx.recv().await {
                let ok = weak.update(cx, |model, cx| {
                    let mut changed = false;
                    drain_batch(event, &rx, |event| {
                        changed |= model.push(event, cx);
                    });
                    model.maybe_prune_side_tables();
                    if changed {
                        cx.notify();
                    }
                });
                if ok.is_err() {
                    break;
                }
                if !rx.is_empty() {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(1))
                        .await;
                }
            }
        });
        let donation_status_task = cx.spawn(async move |weak: WeakEntity<ChannelModel>, cx| {
            while let Ok(status) = status_rx_ui.recv().await {
                let ok = weak.update(cx, |model, cx| {
                    if model.donation_status != status {
                        model.donation_status = status;
                        cx.emit(ChannelEvent::DonationStatusChanged);
                        cx.notify();
                    }
                });
                if ok.is_err() {
                    break;
                }
            }
        });
        let mut mod_roles = HashMap::new();
        if controller.kick_is_broadcaster() {
            mod_roles.insert(
                Platform::Kick,
                ModRole {
                    moderator: true,
                    broadcaster: true,
                },
            );
        }
        ChannelModel {
            rows: VecDeque::new(),
            events: VecDeque::new(),
            events_base: 0,
            pending_gifts: HashMap::new(),
            row_keys: HashSet::new(),
            rows_generation: 0,
            struck_ids: HashMap::new(),
            struck_authors: HashMap::new(),
            suspicious_ids: HashMap::new(),
            cosmetics: HashMap::new(),
            last_side_table_prune: std::time::Instant::now(),
            pins: HashMap::new(),
            activities: HashMap::new(),
            live_status: HashMap::new(),
            viewer_counts: HashMap::new(),
            chat_modes: HashMap::new(),
            emotes: HashMap::new(),
            mod_roles,
            rich_mod_feed: HashSet::from([Platform::Kick]),
            pending_reward_msgs: HashMap::new(),
            recent_reward_events: HashMap::new(),
            event_sound_mark: std::cell::Cell::new(0),
            donation_status: initial_donation_status,
            donations,
            _donation_status_task: donation_status_task,
            controller,
            _drain: drain,
        }
    })
}

/// Registers an offline channel using the production model and event drain.
#[cfg(test)]
pub(crate) fn register_for_test(
    session: Session,
    twitch: &str,
    cx: &mut App,
) -> Entity<ChannelModel> {
    let (tx, rx) = smol::channel::bounded(1024);
    let rt = tokio::runtime::Handle::current();
    let donations =
        crate::donations::DonationHandle::inert(rt.clone(), Platform::Twitch, tx.clone().into());
    let controller = Controller::new(session, tx, rt, twitch.into(), String::new());
    let model = model_from_connection(rx, controller, donations, cx);
    let mut store = ChannelStore::default();
    store
        .channels
        .insert(ChannelKey::new(twitch, "", "", ""), model.downgrade());
    cx.set_global(store);
    model
}

#[cfg(test)]
mod tests {
    use super::*;
    use bks_platform::EventDetails;

    #[test]
    fn tiktok_identity_is_normalized_and_part_of_the_shared_channel_key() {
        let key = ChannelKey::new("", "", "", "@Creator");
        assert!(!key.is_empty());
        assert_eq!(
            key,
            ChannelKey::new("", "", "", "https://www.tiktok.com/@creator/live")
        );
        assert_ne!(key, ChannelKey::new("", "", "", "another"));
        assert_ne!(key, ChannelKey::new("", "", "", ""));
    }

    #[gpui::test]
    fn replayed_live_status_and_public_events_do_not_emit_alerts(cx: &mut gpui::TestAppContext) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();
        let model = cx.update(|cx| register_for_test(Session::for_test(), "fixture", cx));
        let alerts = std::rc::Rc::new(std::cell::Cell::new(0));
        let live_events = std::rc::Rc::new(std::cell::Cell::new(0));
        let _subscription = cx.update(|cx| {
            let alerts = alerts.clone();
            let live_events = live_events.clone();
            cx.subscribe(&model, move |_, event: &ChannelEvent, _| match event {
                ChannelEvent::WentLive { .. } => alerts.set(alerts.get() + 1),
                ChannelEvent::EventAppended { .. } => live_events.set(live_events.get() + 1),
                _ => {}
            })
        });
        let live = |live| {
            ChatEvent::Live(Box::new(bks_platform::LiveEvent {
                platform: Platform::Twitch,
                historical: false,
                live,
                title: "stream title".into(),
                game: "category".into(),
                started_at: None,
                last_stream: None,
                link: None,
            }))
        };
        let event = ChatEvent::Event(Box::new(bks_platform::EventPayload {
            platform: Platform::Twitch,
            kind: EventKind::Sub,
            text: "a subscription".into(),
            timestamp: Utc::now(),
            message: None,
            details: EventDetails::default(),
        }));
        cx.update(|cx| {
            model.update(cx, |model, cx| {
                model.push(DeliveredEvent::historical(live(true)), cx);
                assert!(model.live_status[&Platform::Twitch].live);
                assert_eq!(model.live_status[&Platform::Twitch].title, "stream title");
                assert!(
                    model.rows.is_empty(),
                    "live-state seed added a transition row"
                );
                model.push(DeliveredEvent::historical(event.clone()), cx);
                model.push(DeliveredEvent::historical(event), cx);
                assert_eq!(model.rows.len(), 1, "replayed public event was duplicated");
                assert!(
                    model.events.is_empty(),
                    "historical event entered the live panel"
                );
                assert!(matches!(
                    model.rows[0],
                    Row::Event {
                        historical: true,
                        ..
                    }
                ));
            })
        });
        assert_eq!(alerts.get(), 0);
        assert_eq!(live_events.get(), 0);
        cx.update(|cx| {
            model.update(cx, |model, cx| {
                model.push(DeliveredEvent::historical(live(false)), cx);
                model.push(DeliveredEvent::live(live(true)), cx);
                assert_eq!(model.rows.len(), 2);
            })
        });
        assert_eq!(alerts.get(), 1, "real transitions must still alert");
    }

    #[test]
    fn bursts_are_processed_in_bounded_ordered_batches() {
        let (tx, rx) = smol::channel::bounded(MAX_EVENTS_PER_UPDATE * 3);
        for i in 0..MAX_EVENTS_PER_UPDATE * 3 {
            tx.try_send(DeliveredEvent::live(ChatEvent::Notice(i.to_string())))
                .unwrap();
        }
        let mut received = Vec::new();
        while let Ok(first) = rx.try_recv() {
            let before = received.len();
            drain_batch(first, &rx, |event| {
                if let ChatEvent::Notice(text) = event.event.as_ref() {
                    received.push(text.parse::<usize>().unwrap());
                }
            });
            assert!(received.len() - before <= MAX_EVENTS_PER_UPDATE);
        }
        assert_eq!(received, (0..MAX_EVENTS_PER_UPDATE * 3).collect::<Vec<_>>());
    }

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

    #[gpui::test]
    fn gift_children_arriving_before_summary_group_retroactively(cx: &mut gpui::TestAppContext) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();
        let model = cx.update(|cx| register_for_test(Session::for_test(), "fixture", cx));
        let grouped = std::rc::Rc::new(std::cell::RefCell::new(Vec::<Vec<u64>>::new()));
        let _subscription = cx.update(|cx| {
            let grouped = grouped.clone();
            cx.subscribe(&model, move |_, event: &ChannelEvent, _| {
                if let ChannelEvent::EventsGrouped { seqs, .. } = event {
                    grouped.borrow_mut().push(seqs.clone());
                }
            })
        });

        let ts = DateTime::from_timestamp_millis(1_700_000_000_000).unwrap();
        let recipients = ["zatibzz", "tp24zzz", "echofelloff", "MerlKJ", "jackxd47"];
        cx.update(|cx| {
            model.update(cx, |model, cx| {
                for name in recipients {
                    model.push(
                        DeliveredEvent::live(ChatEvent::Event(Box::new(
                            bks_platform::EventPayload {
                                platform: Platform::Twitch,
                                kind: EventKind::Gift,
                                text: format!("k3yappin gifted a Tier 1 sub to {name}!"),
                                timestamp: ts,
                                message: None,
                                details: child("k3yappin", name),
                            },
                        ))),
                        cx,
                    );
                }
                model.push(
                    DeliveredEvent::live(ChatEvent::Event(Box::new(bks_platform::EventPayload {
                        platform: Platform::Twitch,
                        kind: EventKind::Gift,
                        text: "k3yappin is gifting 5 Tier 1 Subs!".into(),
                        timestamp: ts + chrono::TimeDelta::milliseconds(50),
                        message: None,
                        details: summary("k3yappin", 5),
                    }))),
                    cx,
                );
            });
        });

        cx.update(|cx| {
            let model = model.read(cx);
            assert_eq!(model.events.len(), 6);
            for seq in 0..5u64 {
                assert_eq!(model.event_at(seq).unwrap().group, Some(5));
            }
            let summary_ev = model.event_at(5).unwrap();
            assert_eq!(summary_ev.group, None);
            assert!(summary_ev.has_grouped_children);
            assert!(model.pending_gifts.is_empty());
        });
        assert_eq!(*grouped.borrow(), vec![vec![0, 1, 2, 3, 4]]);
    }

    #[gpui::test]
    fn gift_batch_split_before_and_after_summary_groups_all_children(
        cx: &mut gpui::TestAppContext,
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();
        let model = cx.update(|cx| register_for_test(Session::for_test(), "fixture", cx));
        let ts = DateTime::from_timestamp_millis(1_700_000_000_000).unwrap();

        cx.update(|cx| {
            model.update(cx, |model, cx| {
                model.push(
                    DeliveredEvent::live(ChatEvent::Event(Box::new(bks_platform::EventPayload {
                        platform: Platform::Twitch,
                        kind: EventKind::Gift,
                        text: "k3yappin gifted a sub to direct!".into(),
                        timestamp: ts,
                        message: None,
                        details: child("k3yappin", "direct"),
                    }))),
                    cx,
                );
                for name in ["a", "b"] {
                    model.push(
                        DeliveredEvent::live(ChatEvent::Event(Box::new(
                            bks_platform::EventPayload {
                                platform: Platform::Twitch,
                                kind: EventKind::Gift,
                                text: format!("k3yappin gifted a sub to {name}!"),
                                timestamp: ts,
                                message: None,
                                details: child_with_batch("k3yappin", name, "b5"),
                            },
                        ))),
                        cx,
                    );
                }
                model.push(
                    DeliveredEvent::live(ChatEvent::Event(Box::new(bks_platform::EventPayload {
                        platform: Platform::Twitch,
                        kind: EventKind::Gift,
                        text: "k3yappin is gifting 5 Tier 1 Subs!".into(),
                        timestamp: ts,
                        message: None,
                        details: summary_with_batch("k3yappin", 5, "b5"),
                    }))),
                    cx,
                );
                for name in ["c", "d", "e"] {
                    model.push(
                        DeliveredEvent::live(ChatEvent::Event(Box::new(
                            bks_platform::EventPayload {
                                platform: Platform::Twitch,
                                kind: EventKind::Gift,
                                text: format!("k3yappin gifted a sub to {name}!"),
                                timestamp: ts,
                                message: None,
                                details: child_with_batch("k3yappin", name, "b5"),
                            },
                        ))),
                        cx,
                    );
                }
            });
        });

        cx.update(|cx| {
            let model = model.read(cx);
            assert_eq!(model.event_at(0).unwrap().group, None);
            assert_eq!(model.event_at(1).unwrap().group, Some(3));
            assert_eq!(model.event_at(2).unwrap().group, Some(3));
            assert_eq!(model.event_at(3).unwrap().group, None);
            assert!(model.event_at(3).unwrap().has_grouped_children);
            assert_eq!(model.event_at(4).unwrap().group, Some(3));
            assert_eq!(model.event_at(5).unwrap().group, Some(3));
            assert_eq!(model.event_at(6).unwrap().group, Some(3));
            assert!(model.pending_gifts.is_empty());
        });
    }

    #[test]
    fn donation_key_scopes_channel_key_to_specific_tab() {
        let mut plain = crate::tabs::TabConfig::empty();
        plain.twitch_channel = "streamer".into();
        let mut with_donations = plain.clone();
        with_donations.donation_key = Some("don_tab1".into());
        let mut other_tab = plain.clone();
        other_tab.donation_key = Some("don_tab2".into());

        assert_ne!(
            ChannelKey::from_tab(&plain),
            ChannelKey::from_tab(&with_donations)
        );
        assert_ne!(
            ChannelKey::from_tab(&with_donations),
            ChannelKey::from_tab(&other_tab)
        );
        assert_eq!(
            ChannelKey::from_tab(&with_donations),
            ChannelKey::from_tab(&with_donations)
        );
    }

    #[gpui::test]
    fn donation_events_retain_details_and_filter_test_donations(cx: &mut gpui::TestAppContext) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();
        let model = cx.update(|cx| register_for_test(Session::for_test(), "fixture", cx));
        let make_ev = |is_test: bool, text: &str| {
            ChatEvent::Event(Box::new(bks_platform::EventPayload {
                platform: Platform::Twitch,
                kind: EventKind::Donation,
                text: text.into(),
                timestamp: Utc::now(),
                message: None,
                details: EventDetails {
                    actor: Some("GenerousViewer".into()),
                    compact: Some("donated $10.00".into()),
                    accent: Some(bks_platform::DonationProvider::Streamlabs.accent_color()),
                    donation_provider: Some(bks_platform::DonationProvider::Streamlabs),
                    donation_amount: Some("$10.00".into()),
                    donation_message: Some("Keep it up!".into()),
                    is_test,
                    ..Default::default()
                },
            }))
        };
        cx.update(|cx| {
            model.update(cx, |model, cx| {
                model.push(DeliveredEvent::live(make_ev(false, "real tip")), cx);
                model.push(DeliveredEvent::live(make_ev(true, "test tip")), cx);
                assert_eq!(model.events.len(), 2);
                assert_eq!(
                    model.events[0].details.donation_provider,
                    Some(bks_platform::DonationProvider::Streamlabs)
                );
                assert_eq!(
                    model.events[0].details.donation_amount.as_deref(),
                    Some("$10.00")
                );
                assert_eq!(
                    model.events[0].details.donation_message.as_deref(),
                    Some("Keep it up!")
                );
                let all = crate::tabs::EventFilter::default();
                assert_eq!(
                    crate::chatview::filtered_event_seqs(model, all, true, true).len(),
                    2
                );
                assert_eq!(
                    crate::chatview::filtered_event_seqs(model, all, true, false).len(),
                    1
                );
                let mut no_don = all;
                *no_don.toggle_mut(EventKind::Donation) = false;
                assert_eq!(
                    crate::chatview::filtered_event_seqs(model, no_don, true, true).len(),
                    0
                );
            })
        });
    }

    #[gpui::test]
    fn moderation_events_emit_struck_target(cx: &mut gpui::TestAppContext) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();
        let model = cx.update(|cx| register_for_test(Session::for_test(), "fixture", cx));
        let struck = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let _subscription = cx.update(|cx| {
            let struck = struck.clone();
            cx.subscribe(&model, move |_, event: &ChannelEvent, _| {
                if let ChannelEvent::Struck { platform, target } = event {
                    struck.borrow_mut().push((*platform, target.clone()));
                }
            })
        });

        let ts = DateTime::from_timestamp_millis(1_700_000_000_123).unwrap();
        cx.update(|cx| {
            model.update(cx, |model, cx| {
                model.push(
                    DeliveredEvent::live(ChatEvent::DeleteMessage {
                        platform: Platform::Twitch,
                        message_id: "msg-42".into(),
                    }),
                    cx,
                );
                model.push(
                    DeliveredEvent::live(ChatEvent::ClearChat {
                        platform: Platform::Kick,
                        user: Some("BadUser".into()),
                        historical: false,
                        timestamp: Some(ts),
                    }),
                    cx,
                );
                model.push(
                    DeliveredEvent::live(ChatEvent::ClearChat {
                        platform: Platform::Twitch,
                        user: None,
                        historical: false,
                        timestamp: None,
                    }),
                    cx,
                );
            });
        });

        let events = struck.borrow();
        assert_eq!(
            *events,
            vec![
                (Platform::Twitch, StrikeTarget::Message("msg-42".into())),
                (
                    Platform::Kick,
                    StrikeTarget::Author {
                        login: "baduser".into(),
                        cutoff_ms: 1_700_000_000_123,
                    }
                ),
                (Platform::Twitch, StrikeTarget::ClearAll),
            ]
        );
    }
}
