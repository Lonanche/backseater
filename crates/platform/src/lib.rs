//! The expandability seam. Every platform implements [`ChatSource`]; the UI
//! depends only on this trait and on [`ChatEvent`], never on a concrete platform.
//! Moderation actions are concrete per-platform types (`TwitchActions`,
//! `KickActions`) — their REST shapes differ too much to share one trait.

use std::sync::Arc;

use async_trait::async_trait;
use bks_core::{Badge, Emote, Message, NamePaint, Platform};
use chrono::{DateTime, Utc};
use tokio::sync::mpsc;
pub use tokio::sync::mpsc::error::TrySendError;

pub mod transport;

/// The kind of a public channel event, so the UI can filter events (e.g. an
/// events panel that only shows subs + raids). Connectors classify each event
/// they emit into one of these; the pre-formatted `text` is still what's shown.
/// `Other` covers events that don't fit a checklist category (rituals,
/// announcements, ...).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum EventKind {
    /// Subscription / resubscription (someone subscribing for themselves).
    Sub,
    /// Gifted subscription(s) (one or many, named or anonymous).
    Gift,
    /// A raid (Twitch) or host (Kick) — another channel sending its viewers over.
    Raid,
    /// Bits cheer (Twitch) or Kicks gifted (Kick).
    Bits,
    /// A third-party donation / tip (Streamlabs or StreamElements).
    Donation,
    /// A channel-points reward redemption.
    Reward,
    /// A Twitch watch streak (`viewermilestone` USERNOTICE) — a viewer watched
    /// several consecutive streams.
    WatchStreak,
    /// A moderator announcement (Twitch `/announce`): the chatter's message
    /// decorated with a highlight color (carried in [`EventDetails::accent`]).
    Announcement,
    /// Chests, drops, and emote unlocks (e.g. Twitch treasure chests / reward gifts).
    Unlock,
    /// A Twitch moderator anniversary (`modiversary` USERNOTICE).
    Modiversary,
    /// A stream ad break (scheduled or manually started).
    AdBreak,
    /// Anything else (rituals, bits-badge tiers, ...).
    Other,
}

impl EventKind {
    /// Every kind, for building a default "all enabled" checklist.
    pub const ALL: [EventKind; 12] = [
        EventKind::Sub,
        EventKind::Gift,
        EventKind::Raid,
        EventKind::Bits,
        EventKind::Donation,
        EventKind::Reward,
        EventKind::WatchStreak,
        EventKind::Announcement,
        EventKind::Unlock,
        EventKind::Modiversary,
        EventKind::AdBreak,
        EventKind::Other,
    ];

    /// A short human label for the events-panel checklist.
    pub fn label(self) -> &'static str {
        match self {
            EventKind::Sub => "Subscriptions",
            EventKind::Gift => "Gifts",
            EventKind::Raid => "Raids / Hosts",
            EventKind::Bits => "Bits / Kicks",
            EventKind::Donation => "Donations",
            EventKind::Reward => "Channel points",
            EventKind::WatchStreak => "Watch streaks",
            EventKind::Announcement => "Announcements",
            EventKind::Unlock => "Chests / Unlocks",
            EventKind::Modiversary => "Mod anniversaries",
            EventKind::AdBreak => "Ad breaks",
            EventKind::Other => "Other",
        }
    }
}

/// Identity of a joined channel, resolved once the connection is live. The
/// `id` is the platform's stable numeric/opaque channel id (Twitch room-id,
/// Kick chatroom id, ...) used to fetch per-channel resources like 3rd-party
/// emotes; `name` is the human-facing channel name used as a display/lookup key.
///
/// This replaces leaking a raw, platform-specific id through [`ChatEvent`]:
/// connectors fill it in however their platform provides it, and consumers
/// (e.g. emote loading) stay platform-agnostic.
#[derive(Clone, Debug)]
pub struct ChannelMeta {
    pub platform: Platform,
    pub id: String,
    pub name: String,
}

/// Third-party tip / donation alert provider attached to a channel tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DonationProvider {
    Streamlabs,
    StreamElements,
}

impl DonationProvider {
    pub const ALL: [Self; 2] = [Self::Streamlabs, Self::StreamElements];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Streamlabs => "Streamlabs",
            Self::StreamElements => "StreamElements",
        }
    }

    pub const fn short_tag(self) -> &'static str {
        match self {
            Self::Streamlabs => "SL",
            Self::StreamElements => "SE",
        }
    }

    /// Brand accent color (packed `0xRRGGBB`), legible on both dark and light themes.
    pub const fn accent_color(self) -> u32 {
        match self {
            Self::Streamlabs => 0x10b981,
            Self::StreamElements => 0x3b82f6,
        }
    }

    /// Direct URL to the dashboard page where the streamer copies their token.
    pub const fn dashboard_url(self) -> &'static str {
        match self {
            Self::Streamlabs => "https://streamlabs.com/dashboard#/settings/api-settings",
            Self::StreamElements => "https://streamelements.com/dashboard/account/channels",
        }
    }
}

/// Structured extras a connector can attach to a public [`ChatEvent::Event`]
/// so the events panel can render compact rows ("UserX · resubbed · 12 mo")
/// and group a mass gift's per-recipient events under its announcement.
/// Everything is optional — a connector that only has the pre-formatted `text`
/// leaves this default and the panel falls back to showing `text`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EventDetails {
    /// Authoritative Bits total on a Twitch cheer (not a Bits badge milestone).
    pub bits: Option<u64>,
    /// Display name of the acting user (subscriber, gifter, raider, …), shown
    /// emphasized before `compact`.
    pub actor: Option<String>,
    /// Condensed description following the actor ("resubbed · 12 mo · Tier 1").
    pub compact: Option<String>,
    /// On a mass-gift announcement: how many subs were announced. Marks the
    /// event as a batch summary the panel can collapse recipients under.
    pub gift_count: Option<u32>,
    /// Platform correlation id tying a mass-gift announcement to its
    /// per-recipient events (Twitch's `msg-param-community-gift-id`). Absent
    /// for standalone direct gifts and platforms that don't emit one.
    pub gift_batch_id: Option<String>,
    /// Login key tying a batch announcement to its per-recipient events — the
    /// announcement and each of its gifts carry the same key (anonymous
    /// gifters share a fixed sentinel), so the store can group them.
    pub gifter: Option<String>,
    /// On a per-recipient gift: who received it. Grouped under the pending
    /// announcement from the same `gifter` when there is one.
    pub recipient: Option<String>,
    /// Recipients listed directly on the announcement, for platforms that send
    /// one event for the whole batch (Kick) instead of per-recipient events.
    pub recipients: Vec<String>,
    /// A platform-assigned highlight color for the row (0xRRGGBB) — Twitch's
    /// announcement colors (blue/green/orange/purple). `None` = the kind's
    /// default highlight (Twitch's PRIMARY is the channel's own accent color,
    /// which anonymous chat can't see, so it maps to `None` too).
    pub accent: Option<u32>,
    /// For a channel-point reward that requires text: the viewer's typed input
    /// (Twitch pubsub `redemption.user_input`). The store uses it to pair this
    /// event with the matching IRC message (which carries the badges/emotes),
    /// disambiguating when one user redeems more than once at a time. `None` for
    /// non-reward events and rewards without text.
    pub redeem_input: Option<String>,
    /// Replayed from the join backlog (like [`Message::historical`]): shown as a
    /// faded, timestamp-sorted log row but kept out of the events panel — the
    /// event happened before this session. Lives here (not on
    /// [`ChatEvent::Event`]) so live construction sites stay untouched.
    pub historical: bool,
    /// Shared-chat source channel id when a public event was relayed from
    /// another channel in a shared-chat session.
    pub source: Option<bks_core::MessageSource>,
    /// Third-party donation provider when this event came from a Streamlabs or
    /// StreamElements token feed.
    pub donation_provider: Option<DonationProvider>,
    /// Formatted donation amount (e.g. `"$25.00"`, `"€10.00"`).
    pub donation_amount: Option<String>,
    /// Optional donor comment attached to a third-party donation.
    pub donation_message: Option<String>,
    /// Whether the provider marked this event as a dashboard test/mock alert.
    pub is_test: bool,
}

/// A channel's active chat-restriction modes, platform-agnostic. Always a
/// *full snapshot* — a connector whose platform sends partial updates (Twitch's
/// ROOMSTATE carries only the changed tag) merges them into its current state
/// before emitting, so the UI never needs platform-specific delta semantics.
/// The default (everything off) is the unrestricted state; the mode bar hides
/// when no platform has any mode active. Maps onto both Twitch (ROOMSTATE) and
/// Kick (`ChatroomUpdatedEvent`'s slow/subscribers/followers/emotes modes);
/// `unique` is Twitch-only (r9k) and simply stays `false` elsewhere.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChatModes {
    /// Messages may only contain emotes.
    pub emote_only: bool,
    /// Only subscribers may chat.
    pub subscribers_only: bool,
    /// Only followers may chat: `None` = off, `Some(d)` = on requiring a follow
    /// age of at least `d` (zero = any follower).
    pub followers_only: Option<std::time::Duration>,
    /// Minimum interval between one user's messages: `None` = off.
    pub slow: Option<std::time::Duration>,
    /// Only unique messages may be sent (Twitch r9k).
    pub unique: bool,
}

impl ChatModes {
    /// Whether any restriction is active (the bar only shows active ones).
    pub fn any(&self) -> bool {
        *self != Self::default()
    }
}

/// Something that happened in a channel. The connector pushes these onto a
/// [`ChatStream`]; the UI drains them.
#[derive(Clone, Debug)]
pub struct EventPayload {
    pub platform: Platform,
    pub kind: EventKind,
    pub text: String,
    pub timestamp: chrono::DateTime<chrono::Utc>,
    pub message: Option<Arc<Message>>,
    pub details: EventDetails,
}

#[derive(Clone, Debug)]
pub struct LiveEvent {
    pub platform: Platform,
    pub historical: bool,
    pub live: bool,
    pub title: String,
    pub game: String,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub last_stream: Option<LastStream>,
    pub link: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CosmeticsEvent {
    pub platform: Platform,
    pub user_id: String,
    pub paint: Option<NamePaint>,
    pub badge: Option<Arc<Badge>>,
}

#[derive(Clone, Debug)]
pub struct AutoModHeldEvent {
    pub platform: Platform,
    pub historical: bool,
    pub message_id: String,
    pub user: String,
    pub text: String,
    pub reason: String,
    pub timestamp: chrono::DateTime<chrono::Utc>,
}

#[derive(Clone, Debug)]
pub struct ActionError {
    pub text: String,
    pub action_label: String,
    pub action_url: String,
}

#[derive(Clone, Debug)]
pub enum ChatEvent {
    /// A chat message (`Arc` so multi-tab fan-out shares one allocation).
    Message(Arc<Message>),
    /// A connector-generated status notice (connected, joined, ...). Informational
    /// only — the UI logs these rather than showing them in chat. Use [`ChatEvent::Error`]
    /// for problems the user should see and be able to copy.
    System(String),
    /// A user-facing error (login/send/moderation failure, a bad command, ...).
    /// Shown in the chat log as a distinct, selectable, copyable row — the kind of
    /// message a user would want to paste when reporting a problem.
    Error(String),
    /// A user-facing error with a contextual clickable action link (e.g.
    /// "Open on Twitch ↗" to verify or accept chat rules).
    ActionError(Box<ActionError>),
    /// A user-visible informational notice — moderation outcomes the user should
    /// see in chat ("mod timed out user for 10m", "mod deleted a message by user",
    /// ...). Shown as a muted system row, unlike [`ChatEvent::System`] (status
    /// chatter, log-only) and [`ChatEvent::Error`] (problems, highlighted).
    Notice(String),
    /// A platform-scoped informational notice (e.g. stream title/category
    /// updates) shown as a muted system row prefixed with `platform`'s icon so
    /// multi-platform tabs make clear which platform changed.
    PlatformNotice { platform: Platform, text: String },
    /// A public channel event (sub, resub, gift sub, raid, ...). Boxed to keep
    /// `ChatEvent` compact on hot queues.
    Event(Box<EventPayload>),
    ClearChat {
        platform: Platform,
        user: Option<String>,
        historical: bool,
        timestamp: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// A single message was deleted (by a mod or auto-moderation). The matching
    /// row is struck through + faded, like a ban fade but scoped to one message.
    /// `platform` disambiguates ids that could collide across platforms.
    DeleteMessage {
        platform: Platform,
        message_id: String,
    },
    /// A moderator pinned a chat message (or an existing pin was updated /
    /// re-observed on join).
    PinMessage {
        platform: Platform,
        pinned_by: String,
        message: Arc<Message>,
        ends_at: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// The platform's active pinned message was removed (unpinned by a mod or
    /// expired server-side). Clears the pinned banner for `platform`.
    UnpinMessage { platform: Platform },
    /// Whether a rich moderator event feed (Twitch EventSub `channel.moderate`)
    /// is live for `platform`.
    ModFeed { platform: Platform, active: bool },
    /// AutoMod (or a blocked term) held a chatter's message for review. Boxed to
    /// keep `ChatEvent` compact.
    AutoModHeld(Box<AutoModHeldEvent>),
    /// A held AutoMod message was resolved (a moderator allowed/denied it, or it
    /// expired untouched). The UI updates the matching held row in place.
    AutoModResolved {
        platform: Platform,
        message_id: String,
        status: AutoModStatus,
        /// Who resolved it (display name); empty when it expired.
        moderator: String,
    },
    /// A message from a user under the platform's suspicious-user treatment.
    Suspicious {
        platform: Platform,
        status: SuspiciousStatus,
        detail: String,
        message: Arc<Message>,
    },
    /// Channel identity, emitted once the connection is live (before or with the
    /// first message).
    Channel(ChannelMeta),
    /// Whether the logged-in user is a moderator (or broadcaster) in this
    /// channel, so the UI can offer moderation controls.
    ModStatus {
        platform: Platform,
        is_mod: bool,
        is_broadcaster: bool,
    },
    /// The emotes usable in this channel (3rd-party + native) on `platform`.
    Emotes {
        platform: Platform,
        emotes: Arc<[Arc<Emote>]>,
    },
    /// A chatter's resolved 7TV cosmetics (name paint and/or a 7TV badge). Boxed
    /// to keep `ChatEvent` compact.
    Cosmetics(Box<CosmeticsEvent>),
    /// A shared-chat source channel's info (avatar, badge set) finished loading.
    SourceResolved {
        platform: Platform,
        source_id: String,
    },
    /// A stream went live or offline. Boxed to keep `ChatEvent` compact.
    Live(Box<LiveEvent>),
    /// Hint from a push transport (Hermes `stream-up` or EventSub
    /// `stream.online`/`stream.offline`/`channel.update`) that live status
    /// changed and the poller should refresh immediately instead of waiting for
    /// the 30s tick.
    LiveRefresh { platform: Platform },
    /// The channel's chat-restriction modes changed on `platform`.
    ChatModes {
        platform: Platform,
        modes: ChatModes,
    },
    /// A periodic concurrent-viewer-count update for the platform's stream.
    Viewers {
        platform: Platform,
        count: Option<u64>,
    },
    /// Stream-level live activity (Shared Chat, Hype Train, Polls, Predictions,
    /// Goals, Charity). Boxed to keep `ChatEvent` compact.
    Activity(Box<ActivityUpdate>),
    /// Channel Points custom reward redemption added/updated — notifies the
    /// Stream Tools fulfillment queue to refresh.
    RedemptionsChanged { platform: Platform },
}

/// Which activity slot an update targets (at most one active entry per
/// `(Platform, ActivitySlot)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ActivitySlot {
    SharedChat,
    HypeTrain,
    Poll,
    Prediction,
    Goal,
    Charity,
}

/// Live activity payload routed from a platform feed to [`ChatEvent::Activity`].
#[derive(Clone, Debug, PartialEq)]
pub struct ActivityUpdate {
    pub platform: Platform,
    pub slot: ActivitySlot,
    /// `None` clears the slot (e.g. session ended / finalized and dismissed).
    pub activity: Option<StreamActivity>,
}

/// A participating channel in a Twitch Shared Chat session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedChatParticipant {
    pub broadcaster_id: String,
    pub login: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub is_host: bool,
}

/// Active Shared Chat session state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedChatActivity {
    pub session_id: String,
    pub host_broadcaster_id: String,
    pub participants: Vec<SharedChatParticipant>,
}

/// One option on a Twitch Poll.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PollChoice {
    pub id: String,
    pub title: String,
    pub votes: u64,
    pub channel_points_votes: u64,
    pub bits_votes: u64,
}

/// Lifecycle state of a Twitch Poll.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollStatus {
    Active,
    Completed,
    Terminated,
    Archived,
    Moderated,
    Invalid,
}

/// Active or recently ended Poll state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PollActivity {
    pub id: String,
    pub broadcaster_id: String,
    pub title: String,
    pub choices: Vec<PollChoice>,
    pub status: PollStatus,
    pub channel_points_voting_enabled: bool,
    pub channel_points_per_vote: u64,
    pub started_at: Option<DateTime<Utc>>,
    pub ends_at: Option<DateTime<Utc>>,
}

/// One outcome of a Twitch Prediction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PredictionOutcome {
    pub id: String,
    pub title: String,
    /// `"BLUE"` or `"PINK"` (or fallback index color).
    pub color: String,
    pub users: u64,
    pub channel_points: u64,
}

/// Lifecycle state of a Twitch Prediction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PredictionStatus {
    Active,
    Locked,
    Resolved,
    Canceled,
}

/// Active or recently ended Prediction state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PredictionActivity {
    pub id: String,
    pub broadcaster_id: String,
    pub title: String,
    pub outcomes: Vec<PredictionOutcome>,
    pub winning_outcome_id: Option<String>,
    pub status: PredictionStatus,
    pub locks_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
}

/// Top contributor on a Hype Train.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HypeContributor {
    pub user_name: String,
    pub total: u64,
    pub kind: String,
}

/// Active or cooling-down Hype Train state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HypeTrainActivity {
    pub id: String,
    pub level: u32,
    pub total: u64,
    pub progress: u64,
    pub goal: u64,
    pub expires_at: Option<DateTime<Utc>>,
    pub cooldown_ends_at: Option<DateTime<Utc>>,
    pub top_contributions: Vec<HypeContributor>,
    pub is_golden_kappa: bool,
    pub is_treasure: bool,
    pub ended: bool,
}

/// Active creator goal (Followers / Subscriptions).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoalActivity {
    pub id: String,
    pub kind: String,
    pub description: String,
    pub current_amount: u64,
    pub target_amount: u64,
}

/// Active charity fundraising campaign.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CharityActivity {
    pub id: String,
    pub charity_name: String,
    pub description: String,
    pub current_value: u64,
    pub decimal_places: u32,
    pub currency: String,
    pub target_value: Option<u64>,
}

/// Current state of one activity slot for a channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamActivity {
    SharedChat(SharedChatActivity),
    Poll(PollActivity),
    Prediction(PredictionActivity),
    HypeTrain(HypeTrainActivity),
    Goal(GoalActivity),
    Charity(CharityActivity),
}

impl StreamActivity {
    pub fn slot(&self) -> ActivitySlot {
        match self {
            Self::SharedChat(_) => ActivitySlot::SharedChat,
            Self::Poll(_) => ActivitySlot::Poll,
            Self::Prediction(_) => ActivitySlot::Prediction,
            Self::HypeTrain(_) => ActivitySlot::HypeTrain,
            Self::Goal(_) => ActivitySlot::Goal,
            Self::Charity(_) => ActivitySlot::Charity,
        }
    }

    pub fn id(&self) -> &str {
        match self {
            Self::SharedChat(s) => &s.session_id,
            Self::Poll(p) => &p.id,
            Self::Prediction(p) => &p.id,
            Self::HypeTrain(h) => &h.id,
            Self::Goal(g) => &g.id,
            Self::Charity(c) => &c.id,
        }
    }
}

/// The treatment level of a platform's suspicious-user marking (Twitch's "Low
/// Trust" feature): a monitored user chats normally while mods see the flag; a
/// restricted user's messages are withheld from everyone but mods.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuspiciousStatus {
    Monitored,
    Restricted,
}

/// How a held AutoMod message was resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoModStatus {
    Approved,
    Denied,
    /// Nobody acted within Twitch's review window.
    Expired,
}

/// A channel's most recent past broadcast, for the offline tab tooltip. Generic
/// (platform-agnostic) so it can ride [`ChatEvent::Live`]; a connector fills it
/// from its own source (Kick from the VODs endpoint, Twitch from IVR's
/// `lastBroadcast`).
#[derive(Clone, Debug, PartialEq)]
pub struct LastStream {
    /// When that stream began.
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// When it ended (start + duration). `None` when the source doesn't report
    /// a duration (Twitch/IVR) — the tooltip then shows only how long ago it
    /// started, not how long it ran.
    pub ended_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The stream's title (empty when unknown).
    pub title: String,
    /// The stream's category/game (empty when unknown).
    pub game: String,
}

/// A stream of [`ChatEvent`]s for one joined channel.
pub type ChatStream = mpsc::Receiver<ChatEvent>;

/// The sending half a connector keeps to publish events.
pub type ChatSink = mpsc::Sender<ChatEvent>;

/// Bounded queues propagate backpressure without discarding moderation events.
pub fn chat_channel() -> (ChatSink, ChatStream) {
    mpsc::channel(1024)
}

/// Reading and sending chat. Every platform connector implements this; the UI
/// depends only on the trait, never a concrete platform.
// async-trait emits redundant #[must_use] attributes flagged by Clippy 1.99.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait ChatSource: Send + Sync {
    /// Connect to a channel and return its event stream.
    async fn join(&self, channel: &str) -> anyhow::Result<ChatStream>;

    /// Send a chat message, optionally as a reply to `reply_parent_id` (the parent
    /// message's platform id) so it threads in chat. The default errors; connectors
    /// that support sending (e.g. authenticated Twitch) override it.
    async fn send(
        &self,
        _channel: &str,
        _text: &str,
        _reply_parent_id: Option<&str>,
    ) -> anyhow::Result<()> {
        anyhow::bail!("sending is not supported on this connection")
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    #[tokio::test]
    async fn full_queue_backpressures_without_losing_moderation_events() {
        let (tx, mut rx) = chat_channel();
        for _ in 0..1024 {
            tx.send(ChatEvent::Notice("queued".into())).await.unwrap();
        }
        let send = tokio::spawn(async move {
            tx.send(ChatEvent::DeleteMessage {
                platform: Platform::Twitch,
                message_id: "deleted".into(),
            })
            .await
        });
        tokio::task::yield_now().await;
        assert!(!send.is_finished());
        rx.recv().await.unwrap();
        send.await.unwrap().unwrap();
        for _ in 1..1024 {
            rx.recv().await.unwrap();
        }
        assert!(
            matches!(rx.recv().await, Some(ChatEvent::DeleteMessage { message_id, .. }) if message_id == "deleted")
        );
    }

    #[test]
    fn chat_event_enum_stays_compact() {
        assert!(std::mem::size_of::<ChatEvent>() <= 72);
    }
}
