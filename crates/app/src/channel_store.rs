//! The shared **channel model**: the canonical message
//! buffer + per-channel resolved state for one channel set, shared by every view
//! (tab or popped-out window) looking at it.
//!
//! There is one model per joined channel; each view
//! observes it and lays out its own scrollback. A [`ChannelModel`]
//! (a gpui `Entity`) owns the `rows` buffer, the connection ([`Controller`]), and
//! all per-channel state (ban/delete strikes, 7TV cosmetics, pins, live status,
//! picker emotes, mod state). Each `ChatView` holds the same `Entity<ChannelModel>`
//! and reconciles its **own** virtualized `ListState` from the model's granular
//! [`ChannelEvent`]s — so two views on one channel share the buffer and connection
//! but keep independent scroll, selection, ignore/mention filters.
//!
//! The [`ChannelStore`] registry (a gpui global) dedupes by [`ChannelKey`]: the
//! first view of a channel connects; the model is handed out to later views of the
//! same key. It holds only `WeakEntity`s, so when the last `ChatView` on a channel
//! drops, the model drops — ending the drain task and closing the connection — and
//! the dead registry slot self-cleans.
//!
//! **Filtering is per-view, not here**: the model stores
//! *every* message; each view drops its own ignore-list matches and computes its
//! own mention tint at render, so two tabs with different ignore/highlight settings
//! show different subsets of the one shared buffer.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use bks_core::{Message, Platform};
use bks_platform::{ChatEvent, SuspiciousStatus};
use chrono::{DateTime, Utc};
use gpui::prelude::*;
use gpui::{App, Context, Entity, EventEmitter, Global, Task, WeakEntity};

use bks_platform::EventKind;

use crate::chatview::{ActivePin, LiveInfo, Row, history_insert_index, row_key};
use crate::controller::Controller;
use crate::session::Session;
use crate::source_hub::DeliveredEvent;
use crate::{MAX_EVENTS, MAX_ROWS};

/// How long a channel-point reward message (Twitch IRC) waits for its pubsub
/// "X redeemed …" event (or vice-versa) before giving up and rendering alone.
/// The two arrive over separate sockets a beat apart; a couple seconds covers
/// the skew without holding an unpaired message visibly long.
const REWARD_PAIR_WINDOW: std::time::Duration = std::time::Duration::from_secs(3);
const MAX_EVENTS_PER_UPDATE: usize = 64;
const SIDE_TABLE_PRUNE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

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
    /// Structured extras for the panel's compact rows (see [`EventDetails`]).
    pub details: bks_platform::EventDetails,
    /// For a mass gift's per-recipient event: the sequence number of the batch
    /// announcement it belongs to (see [`gift_group`]). Views collapsing gift
    /// batches hide these rows and list their recipients under the summary.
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
        /// after this mutation. ⚠️ Structural events carry it because gpui
        /// queues `cx.emit` and delivers the queue to subscribers that
        /// register *between emit and flush* — a view that seeds its
        /// `ListState` from the current rows and then subscribes receives
        /// replays of the very events its seed already covered, inflating the
        /// list with phantom trailing items (2× items over rows at startup —
        /// the invisible-day-divider bug). Views record the generation they
        /// seeded at and skip anything at or below it.
        generation: u64,
    },
    /// A row was inserted at `index` (history backfill placement — insertion
    /// only ever happens for historical rows, so unlike
    /// [`Appended`](Self::Appended) it carries no `historical` flag). Same
    /// stale-index caveat as `Appended`, same replay guard via `generation`.
    Inserted {
        index: usize,
        msg: Option<std::sync::Arc<Message>>,
        is_message: bool,
        /// See [`Appended`](Self::Appended)`::generation`.
        generation: u64,
    },
    /// The front row was dropped (ring-buffer trim past `MAX_ROWS`).
    RemovedFront {
        /// See [`Appended`](Self::Appended)`::generation`.
        generation: u64,
    },
    /// A retained event was appended to the [`events`](ChannelModel::events)
    /// buffer, identified by its stable sequence number (see
    /// [`events_base`](ChannelModel::events_base)) — carried because subscribers
    /// run after the whole update burst, when `events.back()` may already be a
    /// later event. Views append it to their events panel if it passes their
    /// kind filter.
    EventAppended {
        seq: u64,
    },
    /// Earlier per-recipient gift events were retroactively grouped under a
    /// mass-gift announcement that arrived after them (Twitch IRC occasionally
    /// delivers `subgift` notices ahead of `submysterygift`). Views collapsing
    /// gift subs drop these seqs from their visible events list.
    EventsGrouped {
        platform: Platform,
        seqs: Vec<u64>,
    },
    /// The events buffer trimmed old entries past `MAX_EVENTS` (`events_base`
    /// advanced). Views drop shown sequence numbers below the new base.
    EventsTrimmed,
    /// Only the matching rows need new measurements; other updates just repaint.
    RowsChanged(RowChange),
    Repaint,
    PinsChanged,
    ActivityChanged,
    RedemptionsChanged,
    EmotesChanged,
    StatusChanged,
    /// A viewer count changed. Split from [`RowsChanged`](Self::RowsChanged) because it
    /// fires steadily (every ~30s per live platform) and only the status bar /
    /// tooltip read it — views answer with a bare repaint, NOT the log re-measure
    /// `RowsChanged` triggers.
    ViewersChanged,
    /// A platform's chat-restriction modes changed (follower-only, emote-only,
    /// slow, ...). Like [`ViewersChanged`](Self::ViewersChanged): only the mode
    /// bar above the composer reads it, so views answer with a bare repaint,
    /// never the log re-measure `RowsChanged` triggers.
    ChatModesChanged,
    /// A platform's stream just transitioned to live (the `live` flag flipped
    /// false→true). Fired alongside the `Row::Live` push so the tab strip can
    /// flash the chip; a mere in-place `Live` update (a late start time, an
    /// offline seed) does not fire it.
    WentLive {
        platform: bks_core::Platform,
    },
    /// Streamlabs / StreamElements connection status changed for this channel.
    DonationStatusChanged,
    /// A message, author, or channel chat was deleted/banned/cleared (additive
    /// metadata alongside [`Repaint`](Self::Repaint) for overlay sinks).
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

fn borrowed_message(row: &Row) -> Option<&Message> {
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
    /// them. Each `ChatEvent::Event` is pushed here *and* into `rows` (for the
    /// inline log line); this buffer is trimmed only at [`MAX_EVENTS`]. The events
    /// panel reads from here, not from the filtered `rows`.
    pub events: VecDeque<RetainedEvent>,
    /// How many events have been trimmed off the front of `events` over the
    /// model's life. An event's stable **sequence number** is `events_base +
    /// its current index`, so views can reference events across trims (their
    /// virtualized events panels store sequence numbers, not indices).
    pub events_base: u64,
    /// Mass-gift batches still expecting per-recipient events, keyed by batch
    /// id when the platform supplies one or else `(platform, gifter login)` →
    /// batch seq, gifts remaining, and last update instant (pruned via TTL +
    /// cap in [`prune_side_tables`]). See [`gift_group`].
    pending_gifts: HashMap<GiftPendingKey, PendingGift>,
    /// Keys of rows present, so a reconnect's refetched history can't duplicate a
    /// row already shown (deduped once here, not per view).
    row_keys: HashSet<u64>,
    /// Bumped on every structural row mutation (push/insert/pop). Lets a view
    /// cheaply detect whether `rows` changed since it last derived something from
    /// it — the thread-reply UI caches its reconstructed chain keyed on this so it
    /// isn't rebuilt per keystroke. Not tied to struck/side-table edits (those
    /// don't change row membership).
    rows_generation: u64,
    /// Single messages struck by a deletion, keyed platform → set of msg ids.
    /// Nested (not a `(Platform, String)` tuple key) so the per-row/per-frame
    /// [`is_struck`](Self::is_struck) lookup probes the inner set with a borrowed
    /// `&str` — no key `String` allocation on the hot render path.
    struck_ids: HashMap<Platform, HashMap<String, ((), std::time::Instant)>>,
    /// Ban/timeout fades keyed platform → (lowercased login → cutoff time): only
    /// that author's messages *at or before* the cutoff are struck. The cutoff is
    /// the clear's server-side timestamp (falling back to "now"), so once the
    /// timeout lapses — or a ban replayed from the join backlog was lifted before
    /// we joined — the user's newer messages render normally (the fade doesn't
    /// leak onto future chat). Nested for the same borrowed-`&str` lookup as
    /// `struck_ids`.
    struck_authors: HashMap<Platform, HashMap<String, (DateTime<Utc>, std::time::Instant)>>,
    /// Suspicious-user (Twitch "Low Trust") marks keyed platform → (msg id →
    /// (mark, recorded_at)), resolved at render like `struck_ids` (nested for
    /// the same borrowed-`&str` probe). Entries are pruned with their row on
    /// ring trim and via `prune_side_tables` if a monitored copy never lands.
    suspicious_ids: HashMap<Platform, HashMap<String, (SuspiciousMark, std::time::Instant)>>,
    /// Resolved 7TV cosmetics keyed platform → (user_id → cosmetics), applied at
    /// render time. Nested so the per-row lookup borrows `user_id` as `&str`
    /// (cosmetics resolve for most active chatters, so this ran per visible row
    /// per frame with a `to_string` on the old tuple key).
    cosmetics: HashMap<Platform, HashMap<String, (bks_emotes::Cosmetics, std::time::Instant)>>,
    last_side_table_prune: std::time::Instant,
    /// Active pinned message per platform (shown as a banner).
    pub pins: HashMap<Platform, ActivePin>,
    /// Live activity slots per platform (Shared Chat, Hype Train, Polls, Predictions, Goals, Charity).
    pub activities: HashMap<(Platform, bks_platform::ActivitySlot), bks_platform::StreamActivity>,
    /// Latest live status per platform (for the tab strip's hover tooltip).
    pub live_status: HashMap<Platform, LiveInfo>,
    /// Latest concurrent viewer count per platform (for the status bar), fed by
    /// the periodic `ChatEvent::Viewers` updates; absent = unknown or offline.
    pub viewer_counts: HashMap<Platform, u64>,
    /// Active chat-restriction modes per platform (for the mode bar above the
    /// composer); a platform with nothing restricted has no entry.
    pub chat_modes: HashMap<Platform, bks_platform::ChatModes>,
    /// Picker emote sets per platform (channel 7TV + native).
    pub emotes: HashMap<Platform, Arc<[Arc<bks_core::Emote>]>>,
    /// Per-platform moderation and broadcaster roles for the logged-in account.
    pub mod_roles: HashMap<Platform, ModRole>,
    /// Platforms whose rich moderator feed (Twitch EventSub) is live — suppresses
    /// the generic ban/timeout notice fallback.
    pub rich_mod_feed: HashSet<Platform>,
    /// Reward messages (Twitch IRC PRIVMSGs carrying a `custom-reward-id`) held
    /// back until their pubsub "X redeemed …" event arrives, so the message
    /// renders *under* that header as one row. Keyed by lowercased redeemer login
    /// → a FIFO queue, so one user redeeming twice in the window keeps both
    /// messages (a plain map would clobber the first). A held message with no
    /// event within the window is flushed as a normal chat row.
    pending_reward_msgs: HashMap<String, VecDeque<(Arc<Message>, bool)>>,
    /// Redeemers whose "X redeemed …" event was just rendered without its
    /// message (the rare case where pubsub beat IRC). Their reward message,
    /// arriving within the window, renders as a normal row *below* the already-
    /// shown event (correct order) instead of being held. Keyed by lowercased
    /// redeemer name → the instant the event rendered.
    recent_reward_events: HashMap<String, std::time::Instant>,
    /// One past the last event sequence number the alert ping has played for.
    /// Interior-mutable so views can claim it from their (read-borrowed) event
    /// subscription: several views may share this model (a tab plus its
    /// popouts/duplicates), each with its own sound filter, and the first
    /// sound-enabled view to claim wins so one event pings once app-wide.
    event_sound_mark: std::cell::Cell<u64>,
    /// Live connection status of Streamlabs / StreamElements donation feeds.
    pub donation_status: crate::donations::DonationStatus,
    /// Supervises the Streamlabs / StreamElements WebSocket tasks for this channel.
    donations: crate::donations::DonationHandle,
    /// Watches [`donations`](Self::donations) status changes and reflects them into
    /// [`donation_status`](Self::donation_status) + [`ChannelEvent::DonationStatusChanged`].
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
    /// matter how many views observe this model. Sound-enabled views call it
    /// from their `EventAppended` handler; since an emit's subscribers all see
    /// one event before the next, a monotonic mark suffices.
    pub fn claim_event_sound(&self, seq: u64) -> bool {
        if self.event_sound_mark.get() > seq {
            return false;
        }
        self.event_sound_mark.set(seq + 1);
        true
    }

    /// Whether the logged-in user can moderate (pin/ban/timeout) on `platform`.
    /// Both flags hold real mod status: Twitch from IRC USERSTATE, Kick from the
    /// controller's own-usercard lookup (+ our own messages' badges) — see the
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
    /// fixed order. The mod-button strip reserves one slot per button
    /// applicable to *any* of them (ghost slots where a button doesn't apply
    /// to a row's own platform), so rows of different platforms in a merged
    /// feed keep their message text horizontally aligned — see
    /// `render::ModStrip`.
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

    /// Whether the logged-in user *owns* `platform`'s channel — a stricter tier
    /// than [`can_moderate`](Self::can_moderate), gating broadcaster-only
    /// actions (`/raid`, `/mod`, `/vip`). Cached in [`mod_roles`](Self::mod_roles)
    /// for every platform (Twitch from USERSTATE, Kick from `ModStatus`/init,
    /// YouTube from channel-owner resolution) so checks are a single map read.
    pub fn is_broadcaster(&self, platform: Platform) -> bool {
        self.mod_roles
            .get(&platform)
            .is_some_and(|role| role.broadcaster)
    }

    pub fn is_struck(&self, msg: &Message) -> bool {
        // Runs per visible row per frame; the nested maps let us probe with a
        // borrowed `&str`, so a struck channel costs no key allocation here.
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
        // Keys are stored lowercased. Producer logins already arrive lowercase
        // (Twitch IRC logins by protocol, Kick's builder lowercases), so the
        // common probe borrows the login as-is — this runs for every visible
        // row per frame while anyone on the platform is struck, so the
        // `to_lowercase` allocation is kept off that path and only fires for a
        // login that actually carries uppercase.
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

    /// The suspicious-user mark on a message, if any (resolved at render time
    /// like [`is_struck`](Self::is_struck)).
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
        // Per visible row per frame; the nested map borrows `user_id` as `&str`
        // so this allocates nothing even once cosmetics are resolved.
        if !bks_emotes::paints_enabled() || self.cosmetics.is_empty() || user_id.is_empty() {
            return None;
        }
        self.cosmetics
            .get(&platform)?
            .get(user_id)
            .map(|(value, _)| value)
    }

    fn maybe_prune_side_tables(&mut self) {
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
            // A trimmed row's suspicious mark goes with it (the side-table
            // otherwise only grows).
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

    /// A counter bumped on every structural `rows` mutation; a view can cache a
    /// value derived from `rows` and rebuild it only when this changes.
    pub fn rows_generation(&self) -> u64 {
        self.rows_generation
    }

    /// The sequence number the *next* retained event will get (`events_base` +
    /// current length) — the seed value for a view's `EventAppended` replay
    /// watermark (see [`ChannelEvent::Appended`]'s `generation` doc).
    pub fn next_event_seq(&self) -> u64 {
        self.events_base + self.events.len() as u64
    }

    /// Where a historical row with timestamp `ts` belongs in `rows` — like
    /// [`history_insert_index`], with an O(1) fast path for the dominant case:
    /// the join backlog arrives oldest-first, so each row lands *after* the
    /// current last row. When that last row is historical and not newer, no
    /// earlier anchor can exist either (historical rows always insert ahead of
    /// live messages/events, so a historical tail row means no live anchors
    /// anywhere), skipping the front scan that made an 800-line backlog O(n²).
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

    /// Inserts a message row, keeping backfilled history timestamp-sorted (so
    /// Twitch + Kick history interleave chronologically and stay ahead of live).
    /// Routes a channel-point reward message (Twitch `custom-reward-id`). If its
    /// "X redeemed …" event just rendered (pubsub beat IRC), show it now as a
    /// normal row — it lands directly below that event. Otherwise hold it, keyed
    /// by the redeemer, until the event arrives and attaches it; a matching event
    /// within [`REWARD_PAIR_WINDOW`] merges the two, and a flush after that window
    /// renders any still-unpaired message as a plain row (a reward that emits no
    /// community-points event).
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
                // Flush only *this* timer's specific held message (by id) so an
                // already-paired redemption's timer cannot prematurely flush a
                // second redemption from the same user.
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

    /// Takes a reward message held for `key`, preferring the one whose text
    /// matches `want_text` (the event's `user_input`) so a user redeeming more
    /// than once at a time pairs each event with the right message; falls back to
    /// the oldest (FIFO) when there's no text match — Twitch may normalize the
    /// input, and identical redemptions are indistinguishable anyway. Removes the
    /// queue entry once empty so the map doesn't retain empty deques.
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

    /// A live (non-historical) public event: pairs a channel-point reward with
    /// its IRC message, retains the event for the events panel, and appends the
    /// inline log row. (The historical branch in [`push`](Self::push) bypasses
    /// all of this — a backlog replay only gets a sorted log row.)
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
        // A channel-point reward's message arrives separately over IRC. If
        // it's already waiting, attach it so it renders under this header;
        // otherwise remember that the event showed first, so the message
        // (arriving shortly) renders as a normal row below it.
        if kind == EventKind::Reward
            && let Some(name) = details.actor.as_deref()
        {
            let key = name.to_lowercase();
            let want = details.redeem_input.as_deref();
            if let Some(reward_msg) = self.take_pending_reward_msg(&key, want) {
                message = Some(reward_msg);
            } else {
                // Drop entries whose message never arrived so the map
                // can't grow unbounded (a text reward should always
                // emit a message, but be defensive).
                self.recent_reward_events
                    .retain(|_, at| at.elapsed() < REWARD_PAIR_WINDOW);
                self.recent_reward_events
                    .insert(key, std::time::Instant::now());
            }
        }
        // Retain the event in its own buffer (survives chat-ring trimming)
        // for the events panel, then also push the inline log row.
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
        // The first grouped child marks its announcement, so the panel knows the
        // summary row is expandable without rescanning the buffer at render.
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

    /// Fades the target's chat *up to the ban moment* (a ban/timeout strikes their
    /// past messages). The cutoff — the clear's server-side timestamp, falling
    /// back to `now` when the platform doesn't send one — is what stops the fade
    /// leaking onto future chat: once the timeout lapses (or a replayed-from-
    /// history ban was lifted before we joined) the user's newer messages carry a
    /// later timestamp than the cutoff, so [`is_struck`] renders them normally.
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

    /// Resolves a held AutoMod row in place (a status line replaces its buttons).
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

    /// Schedules a wakeup at the given platform's current timed pin's expiry, which
    /// drops it from the banner (re-checked against the then-current pin, so a
    /// replaced/unpinned pin's stale wakeup is a no-op). Renders also skip an
    /// expired pin, so this only matters for a quiet chat where nothing repaints.
    fn schedule_pin_expiry(&self, platform: Platform, cx: &mut Context<Self>) {
        let Some(pin) = self.pins.get(&platform) else {
            return;
        };
        let Some(ends_at) = pin.ends_at else { return };
        let msg_id = pin.message.id.clone();
        let wait = (ends_at - chrono::Utc::now())
            .to_std()
            .unwrap_or_default()
            // A little past the deadline so the expiry check can't race it.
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

    /// Applies one connector event to the shared model. This is the *model half*
    /// of the old `ChatView::push`: everything that is channel state (rows, strikes,
    /// cosmetics, pins, live, emotes, mod status). Per-view concerns (ignore,
    /// mention tint, event-kind filter, panel tailing) are NOT here — views do them.
    ///
    /// Returns whether any model state changed; callers draining a batch coalesce
    /// `cx.notify()` once per batch rather than once per event.
    pub fn push(&mut self, delivered: DeliveredEvent, cx: &mut Context<Self>) -> bool {
        let seed_historical = delivered.historical;
        // Fast path: handle reference-friendly and no-op/duplicate events directly
        // off `Arc<ChatEvent>` without cloning the shared replay event.
        let mut changed = match delivered.event.as_ref() {
            ChatEvent::Message(msg) => {
                // Global ignore drops the message before it ever enters the shared
                // buffer (so it's gone from every view). Per-tab ignore is separate
                // and hides at render (the message stays for other tabs). A message
                // ignored globally can't be un-ignored per-tab, which is intended.
                if crate::settings::global_ignored(msg) {
                    return false;
                }
                let historical = seed_historical || msg.historical;
                // A channel-point reward message (Twitch `custom-reward-id`) is
                // paired with its "X redeemed …" event so it renders under that
                // header. Hold it here unless the event already showed for this
                // redeemer (then it renders as a normal row *below* the event).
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
                // The generic "X was timed out / banned" notice is posted only when
                // no richer source will (`rich_mod_feed`: Twitch's EventSub feed once
                // live, Kick always — seeded at construction). A historical clear is silent.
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
                // Only a real flip re-measures the log (`RowsChanged` remeasures every
                // view's list) — Kick re-asserts this from each of our own
                // messages, and Twitch on every reconnect.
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
                // Deduped: Twitch's Hermes push re-sends an unchanged number
                // every ~30s, which must not fan out repaints. A count for a
                // platform known to be offline is a late frame racing the
                // offline transition — dropped so it can't resurrect a stale
                // entry the offline `Live` just cleared.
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
                // Deduped: a reconnect's first ROOMSTATE re-emits the snapshot
                // unconditionally (so a mode toggled while disconnected can't
                // go stale), which must not fan out repaints when nothing moved.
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
            // Skip cloning replay-duplicate events before entering the owned path.
            ChatEvent::Event(ev)
                if self.row_keys.contains(&crate::chatview::event_row_key(
                    ev.platform,
                    &ev.timestamp,
                    &ev.text,
                )) =>
            {
                return false;
            }
            // Owned-payload variants: unwrap when uniquely owned, else clone once.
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
                        // A backlog replay: timestamp-sorted into the log like a
                        // historical message (faded at render), but deliberately NOT
                        // retained for the events panel — it predates the session, and
                        // the panel would misread it as live activity. Gift grouping
                        // and reward pairing are live/panel concerns, skipped with it.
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
                        // Record the mark first so the row renders marked from its very
                        // first layout when the normal copy hasn't arrived yet.
                        self.suspicious_ids.entry(platform).or_default().insert(
                            message.id.clone(),
                            (SuspiciousMark { status, detail }, std::time::Instant::now()),
                        );
                        let already_shown = !message.id.is_empty()
                            && self
                                .row_keys
                                .contains(&crate::chatview::message_row_key(platform, &message.id));
                        if already_shown {
                            // The monitored user's copy is already in the log — the mark
                            // adds the corner pill (a height change), so re-measure.
                            cx.emit(ChannelEvent::RowsChanged(RowChange::Message(
                                platform,
                                message.id.clone(),
                            )));
                            true
                        } else if status == SuspiciousStatus::Restricted {
                            // A restricted user's message is withheld from the normal
                            // read connection — this carried copy is the only one.
                            // (`row_keys` dedupes if Twitch ever starts echoing it.)
                            if !crate::settings::global_ignored(&message) {
                                let historical = seed_historical || message.historical;
                                self.insert_message(message, historical, cx)
                            } else {
                                false
                            }
                        } else {
                            // A monitored copy not yet buffered arrives via the read
                            // connection moments later and renders marked from the start.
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
                        // A timed pin needs a wakeup to clear the banner when it expires,
                        // even if chat is otherwise quiet. The model owns the pins, so it
                        // schedules this itself (not per-view).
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
                        // Post a live/offline *notice row* only when the flag actually
                        // flips (an in-place update — a late start time, or Kick's offline
                        // seed on join — updates state silently).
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
                        // A stale viewer count makes no sense once offline (the polls
                        // also emit `Viewers(None)`, but push-based transitions don't).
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
                            // Going live (not offline) fans out for the tab-strip flash.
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
        // Ring-buffer trim (once, in the model).
        while self.rows.len() > MAX_ROWS {
            self.row_pop_front(cx);
            changed = true;
        }
        changed
    }
}

// Keep a short, bounded grace window for records arriving before their message.
const RECORD_GRACE: std::time::Duration = std::time::Duration::from_secs(120);
const MAX_PENDING_RECORDS: usize = 1024;
const PENDING_GIFT_TTL: std::time::Duration = std::time::Duration::from_secs(120);
const MAX_PENDING_GIFTS: usize = 256;
/// How far back (by event timestamp) a mass-gift announcement looks to
/// retroactively adopt per-recipient `subgift` rows that arrived ahead of it.
const RETROACTIVE_GIFT_WINDOW: chrono::TimeDelta = chrono::TimeDelta::seconds(15);
/// Maximum number of recent retained events scanned during retroactive gift
/// adoption so a huge burst never walks the entire `MAX_EVENTS` buffer.
const MAX_RETROACTIVE_GIFT_SCAN: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum GiftPendingKey {
    Batch {
        platform: Platform,
        batch_id: String,
    },
    Gifter {
        platform: Platform,
        gifter: String,
    },
}

struct PendingGift {
    seq: u64,
    remaining: u32,
    updated_at: std::time::Instant,
}

fn prune_pending_gifts(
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

fn prune_records<T>(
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

/// The message of a new row, cloned to ride its `Appended`/`Inserted` event
/// (an `Arc` bump for chat rows): a plain chat message, or a sub/resub event's
/// attached chatter message — it can mention someone like any chat line.
fn row_message(row: &Row) -> Option<std::sync::Arc<Message>> {
    match row {
        Row::Message { msg, .. } => Some(Arc::clone(msg)),
        Row::Event {
            message: Some(msg), ..
        } => Some(Arc::clone(msg)),
        _ => None,
    }
}

/// Whether a new row replays the join backlog (rides the row's
/// `Appended`/`Inserted` event — see [`ChannelEvent::Appended`]).
fn row_historical(row: &Row) -> bool {
    match row {
        Row::Message { msg, historical } => *historical || msg.historical,
        Row::Event { historical, .. } | Row::AutoMod { historical, .. } => *historical,
        _ => false,
    }
}

/// The process-wide registry of live channel models, keyed by [`ChannelKey`].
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
    // Reuse a live model for this key.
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

/// Builds a fresh model: opens the connection and spawns the drain task that feeds
/// the model. The drain lives on the model entity, so dropping the model ends it.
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
                    break; // model dropped (last view closed)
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
            // Kick's connector always posts its own rich ban/timeout/unban notices
            // (`kick/connector.rs`), so it's a "rich mod feed" from the start —
            // seeded here so the generic-notice suppression below needn't name it.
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

/// Retroactively groups recent ungrouped per-recipient gift events that
/// arrived before their mass-gift announcement (Twitch IRC dispatches
/// `submysterygift` and its `subgift` notices from parallel workers, so some or
/// all children occasionally land first).
///
/// Returns the ascending sequence numbers of the adopted child events.
fn adopt_preceding_gift_children(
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
fn gift_group(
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
    #[test]
    fn tiktok_identity_is_normalized_and_part_of_the_shared_channel_key() {
        let key = super::ChannelKey::new("", "", "", "@Creator");
        assert!(!key.is_empty());
        assert_eq!(
            key,
            super::ChannelKey::new("", "", "", "https://www.tiktok.com/@creator/live")
        );
        assert_ne!(key, super::ChannelKey::new("", "", "", "another"));
        assert_ne!(key, super::ChannelKey::new("", "", "", ""));
    }
    use super::*;
    use bks_platform::EventDetails;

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
        // Different gifter: no group.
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
        // Same gifter, different platform: no group.
        assert_eq!(
            gift_group(&mut pending, &child("rich", "a"), Platform::Kick, 3, 0, now),
            None
        );
        // Events without gift data never touch the map.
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
        // Twitch sends "is gifting 1 sub" + one per-recipient event; the child
        // must fold under the announcement or both rows would show.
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
        // Direct single gift (no batch id) from the same gifter is not swallowed.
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

        // Over-capacity eviction keeps the newest entries.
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
                // All 5 individual subgifts arrive BEFORE the 5-sub summary.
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
                // Direct single gift without batch id right before the bomb.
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
                // 2 children of batch "b5" arrive before summary, 3 arrive after.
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
            // Direct single gift at seq 0 stays ungrouped.
            assert_eq!(model.event_at(0).unwrap().group, None);
            // Summary at seq 3 groups seqs 1, 2 (before) and 4, 5, 6 (after).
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
