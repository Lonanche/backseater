use bks_core::Message;
use bks_platform::EventKind;
use gpui::prelude::*;
use gpui::{
    Context, Entity, FollowMode, ListAlignment, ListState, Pixels, Point, SharedString, Window, px,
};
use gpui_component::menu::PopupMenu;

use crate::tabs;

use super::ChatView;

/// How long an image stays cached after it was last drawn. Past this, the eviction
/// sweep frees its frames (it re-loads from its URL when next drawn). Matches
/// Chatterino's `IMAGE_POOL_IMAGE_LIFETIME` (10 min). Long on purpose: gpui's image
/// loader re-downloads on a miss (no disk cache), so a short lifetime makes emotes
/// that scroll off and back churn the network and load slowly. 10 min means normal
/// scrolling never re-fetches, while a multi-hour session still bounds memory.
pub(super) const EMOTE_LIFETIME: std::time::Duration = std::time::Duration::from_secs(600);

/// How often the eviction sweep runs. Matches Chatterino's
/// `IMAGE_POOL_CLEANUP_INTERVAL` (1 min).
pub(super) const EMOTE_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// How long the status bar's viewer count takes to count from the old number to
/// a freshly pushed one, and how often it repaints while doing so (~20fps on its
/// own per-view coalesced timer — plenty for a rolling number; the animated
/// emotes run on their separate shared 20ms grid in `animated_img`).
pub(super) const VIEWER_ANIM_DURATION: std::time::Duration = std::time::Duration::from_millis(900);
pub(super) const VIEWER_ANIM_TICK: std::time::Duration = std::time::Duration::from_millis(50);

/// How long the pointer must rest on a link before its preview tooltip appears,
/// and the grace after leaving before it's hidden (a quick leave-and-return
/// keeps it up). Mirrors the tab-chip tooltip's timings.
pub(super) const LINK_PREVIEW_SHOW_DELAY: std::time::Duration =
    std::time::Duration::from_millis(350);
pub(super) const LINK_PREVIEW_HIDE_GRACE: std::time::Duration =
    std::time::Duration::from_millis(200);

/// Repaint cadence while a jumped-to row's flash fades (~30fps for a smooth
/// fade), and how long the aged-out "no longer in history" note lingers.
pub(super) const FLASH_TICK: std::time::Duration = std::time::Duration::from_millis(33);
pub(super) const JUMP_NOTE_DURATION: std::time::Duration = std::time::Duration::from_millis(4000);

/// One platform's in-flight viewer-count animation: the shown value eases from
/// `from` toward `to` over [`VIEWER_ANIM_DURATION`]. Retargeting mid-flight
/// restarts from the currently *shown* value, so a burst of updates stays smooth.
pub(super) struct ViewerAnim {
    pub(super) from: u64,
    pub(super) to: u64,
    pub(super) started: std::time::Instant,
}

impl ViewerAnim {
    pub(super) fn value_at(&self, now: std::time::Instant) -> u64 {
        let t = now.duration_since(self.started).as_secs_f32() / VIEWER_ANIM_DURATION.as_secs_f32();
        eased_count(self.from, self.to, t)
    }

    pub(super) fn done(&self, now: std::time::Instant) -> bool {
        // `from == to` is a first/settled count that never moves — without this,
        // its 900ms window would schedule repaint ticks for a static number.
        self.from == self.to || now.duration_since(self.started) >= VIEWER_ANIM_DURATION
    }
}

/// The count shown at progress `t` (0..=1) between `from` and `to`, ease-out
/// (fast start, settling into the final digits — the Twitch-style roll).
pub(super) fn eased_count(from: u64, to: u64, t: f32) -> u64 {
    if t >= 1.0 {
        return to;
    }
    let t = t.max(0.0);
    let eased = (1.0 - (1.0 - t) * (1.0 - t)) as f64;
    (from as f64 + (to as f64 - from as f64) * eased).round() as u64
}

/// Default size of the viewer-list child window (a narrow name column).
pub(super) const VIEWERLIST_WINDOW_SIZE: gpui::Size<Pixels> = gpui::Size {
    width: px(320.),
    height: px(560.),
};
/// Smallest the viewer-list window can be resized to.
pub(super) const VIEWERLIST_MIN_SIZE: gpui::Size<Pixels> = gpui::Size {
    width: px(240.),
    height: px(280.),
};

/// Default size of the chat-search child window (Ctrl+F).
pub(super) const SEARCH_WINDOW_SIZE: gpui::Size<Pixels> = gpui::Size {
    width: px(560.),
    height: px(620.),
};
/// Smallest the search window can be resized to.
pub(super) const SEARCH_MIN_SIZE: gpui::Size<Pixels> = gpui::Size {
    width: px(300.),
    height: px(280.),
};

/// Structured donation metadata attached to a [`Row::Event`] emitted by a
/// Streamlabs or StreamElements token feed. Boxed on `Row::Event` so normal
/// chat rows stay compact.
#[derive(Clone, Debug)]
pub(crate) struct DonationRowDetails {
    pub(crate) provider: bks_platform::DonationProvider,
    pub(crate) amount: String,
    pub(crate) message: Option<String>,
    pub(crate) is_test: bool,
}

/// A row in the chat log: a real message or a connector notice. Message rows hold
/// an immutable [`Arc<Message>`] so the same message can be shared cheaply (the
/// coming shared-channel store); its removed/decorated state (struck on ban/
/// timeout/delete, 7TV cosmetics) lives in per-view side-tables ([`struck_ids`]/
/// [`struck_authors`]/[`cosmetics`]) resolved at render time, not mutated onto the
/// message.
#[derive(Clone)]
pub(crate) enum Row {
    Message {
        msg: std::sync::Arc<Message>,
        historical: bool,
    },
    System {
        platform: Option<bks_core::Platform>,
        text: String,
    },
    /// A user-facing error (login/send/moderation failure, a bad command, ...),
    /// shown as a distinct, selectable, copyable row so it can be pasted into a bug
    /// report. Carries the full error text and an optional `(label, url)` button.
    Error {
        text: String,
        action: Option<(String, String)>,
    },
    /// A public channel event (sub/gift/raid), shown as a highlighted row. The
    /// `kind` lets the events panel filter which kinds it lists. `message` is the
    /// chatter's attached sub message as a full message (author + badges + body),
    /// rendered as a normal chat line under the system text; `None` when the
    /// event has none. `timestamp` is shown by the events panel.
    Event {
        platform: bks_core::Platform,
        kind: EventKind,
        text: String,
        timestamp: chrono::DateTime<chrono::Utc>,
        message: Option<std::sync::Arc<Message>>,
        /// A platform-assigned highlight color (Twitch announcement colors)
        /// overriding the kind's default accent; see `EventDetails::accent`.
        accent: Option<u32>,
        /// The acting user's display name (`EventDetails::actor`) when the
        /// connector supplied one, so the log can make the leading name (e.g.
        /// the person redeeming / subscribing) clickable to open their usercard.
        actor: Option<String>,
        /// Shared-chat source channel id when the public event was relayed from
        /// another channel in a shared-chat session.
        source: Option<bks_core::MessageSource>,
        /// Third-party donation details (Streamlabs / StreamElements), when this
        /// row represents a live donation alert.
        donation: Option<Box<DonationRowDetails>>,
        /// Replayed from the join backlog (`EventDetails::historical`): sorted
        /// into the log by timestamp, rendered faded, never flashes the tab —
        /// like [`Message::historical`].
        historical: bool,
    },
    /// A stream going live or offline, shown as a highlighted notice row (green
    /// on live, muted on offline) with the platform icon.
    Live {
        platform: bks_core::Platform,
        live: bool,
        title: String,
    },
    /// A message AutoMod held for review (arrives only while the logged-in user
    /// moderates the channel, via the EventSub feed). Shows the chatter, the
    /// held text, and why, with Allow/Deny actions until `resolved` is set (a
    /// moderator acted, or the hold expired) — then a status line replaces the
    /// buttons. `message_id` keys the approve/deny call and the later update.
    AutoMod {
        historical: bool,
        message_id: String,
        user: String,
        text: String,
        reason: String,
        resolved: Option<(bks_platform::AutoModStatus, String)>,
    },
}

/// One platform's active pinned message (both Twitch and Kick allow a single
/// mod pin per channel), shown as a banner above the log until it's unpinned,
/// expires, or the user dismisses it.
#[derive(Clone)]
pub(crate) struct ActivePin {
    /// Display name of the pinning moderator (empty when unknown).
    pub(crate) pinned_by: String,
    /// The pinned chat message, rendered like a normal chat line in the banner.
    pub(crate) message: std::sync::Arc<Message>,
    /// When the pin expires; `None` = until unpinned / stream end.
    pub(crate) ends_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl ActivePin {
    pub(crate) fn expired(&self) -> bool {
        self.ends_at.is_some_and(|t| t <= chrono::Utc::now())
    }
}

/// A jumped-to message (from a clicked mention) briefly flashed so the eye can
/// find it after the log scrolls to reveal it. Keyed by the message's identity
/// (`platform` + `id`) so the log render can tint exactly that one row, with the
/// tint easing to transparent over [`FLASH_DURATION`] from `started_at`.
#[derive(Clone)]
pub(crate) struct FlashTarget {
    pub(crate) platform: bks_core::Platform,
    pub(crate) msg_id: String,
    pub(crate) started_at: std::time::Instant,
}

/// How long the jumped-to row's flash tint takes to fade out.
pub(crate) const FLASH_DURATION: std::time::Duration = std::time::Duration::from_millis(2500);

impl FlashTarget {
    /// Remaining flash strength (1.0 at `started_at`, 0.0 once faded), used as the
    /// tint's opacity. `None` once fully faded so the caller can drop the target.
    pub(crate) fn strength(&self) -> Option<f32> {
        let elapsed = self.started_at.elapsed();
        if elapsed >= FLASH_DURATION {
            return None;
        }
        let t = elapsed.as_secs_f32() / FLASH_DURATION.as_secs_f32();
        // Hold near full briefly, then ease out — a smoothstep on the back half.
        Some((1.0 - t) * (1.0 - t))
    }
}

/// The latest known live status for one platform of a tab, kept by the `ChatView`
/// so the tab strip can show a hover tooltip without polling a second time. Fed by
/// `ChatEvent::Live` (which only fires on a transition, so this holds the value
/// captured at the last live↔offline change). Uptime is `now - started_at`,
/// computed at tooltip-build time so it stays current.
#[derive(Clone, Debug)]
pub(crate) struct LiveInfo {
    pub(crate) live: bool,
    pub(crate) title: String,
    /// The stream's game/category, empty when offline or unknown.
    pub(crate) game: String,
    /// The live stream's own watch URL, when it differs from the channel page
    /// (YouTube's `watch?v=` link). The tooltip's header opens it while live.
    pub(crate) link: Option<String>,
    pub(crate) started_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The most recent past broadcast, shown in the offline tooltip. `None` when
    /// live or unknown.
    pub(crate) last_stream: Option<bks_platform::LastStream>,
}

/// A stable identity for rows that can legitimately arrive twice — a reconnect
/// (adding a platform to the tab) refetches the connected platforms' history. A
/// message keys on its platform + id; an event on platform + timestamp + text
/// (events carry no id, but Twitch history replays them with their original
/// send time, so the pair is stable). `None` for row kinds without a natural
/// key (system/error/live notices), which are never deduplicated.
pub(crate) fn row_key(row: &Row) -> Option<u64> {
    match row {
        Row::Message { msg, .. } if !msg.id.is_empty() => {
            Some(message_row_key(msg.platform, &msg.id))
        }
        Row::Event {
            platform,
            text,
            timestamp,
            ..
        } => Some(event_row_key(*platform, timestamp, text)),
        _ => None,
    }
}

/// [`row_key`]'s message arm, callable without a built `Row` — the store probes
/// it to learn whether a message id is already buffered (a suspicious-user mark
/// for a row already shown needs a re-measure, not an insert).
pub(crate) fn message_row_key(platform: bks_core::Platform, id: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (0u8, platform, id).hash(&mut h);
    h.finish()
}

/// [`row_key`]'s event arm, callable before a `Row::Event` is built — the store
/// probes it up front so a replayed duplicate can be skipped *entirely* (pushing
/// it into the events panel and only then having `row_push_back` silently drop
/// the log row would double the panel entry).
pub(crate) fn event_row_key(
    platform: bks_core::Platform,
    timestamp: &chrono::DateTime<chrono::Utc>,
    text: &str,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (1u8, platform, timestamp, text).hash(&mut h);
    h.finish()
}

/// Where a backfilled history row (message or event) with timestamp `ts` belongs
/// among existing `rows`: the index of the first row that is live or a *later*
/// historical row (so history stays timestamp-sorted and ahead of live chat), or
/// `None` to append. Rows without a timestamp (system/error/live notices) are
/// skipped. Free-standing (not a method) so the ordering can be unit-tested
/// without a GPUI `ChatView`.
pub(crate) fn history_insert_index<'a>(
    rows: impl Iterator<Item = &'a Row>,
    ts: chrono::DateTime<chrono::Utc>,
) -> Option<usize> {
    rows.enumerate()
        .find(|(_, row)| match row {
            Row::Message { msg, historical } => {
                !(*historical || msg.historical) || msg.timestamp > ts
            }
            Row::Event {
                historical,
                timestamp,
                ..
            } => !historical || *timestamp > ts,
            _ => false,
        })
        .map(|(i, _)| i)
}

/// Live tab-completion state for the input box. Tracks the word being completed
/// and the candidate cycle so repeated Tab presses rotate through
/// matches. Reset whenever the input text diverges from the last
/// completion we wrote (i.e. the user typed something).
pub(super) struct Completion {
    /// Byte offset in the text where the completed word starts.
    pub(super) start: usize,
    /// The candidate completions (already including any `@`), in cycle order.
    pub(super) candidates: Vec<String>,
    /// Index of the candidate currently inserted.
    pub(super) index: usize,
    /// The full input text after our last insertion, so we can tell our own edit
    /// from the user typing (which restarts the cycle).
    pub(super) last_text: String,
}

/// The autocomplete popup over the input box: opens when the word at the
/// cursor starts with `@` (chatter mentions — the broadcaster + most recent
/// chatters, see [`ChatView::mention_candidates`]), `:` (emotes from the
/// send target's set(s), see [`ChatView::emote_popup_candidates`]), or `/` at
/// the start of the line (slash commands for the send target's platform, see
/// [`ChatView::command_popup`]). Up/Down move the highlight, Tab/Enter/click insert,
/// Escape dismisses; recomputed on every input change, so typing a space (the
/// word no longer starts with the trigger) closes it naturally. An empty
/// candidate list renders as its `empty_text` notice rather than hiding, so
/// the user can see why nothing completes.
pub(super) struct InputPopup {
    /// Byte offset of the trigger word's start in the input text.
    pub(super) start: usize,
    /// Every matching candidate. May be empty (shows `empty_text`).
    pub(super) items: Vec<PopupItem>,
    /// Index of the highlighted candidate.
    pub(super) selected: usize,
    /// Index of the first visible row: the popup shows a
    /// [`POPUP_VISIBLE_ITEMS`]-row window onto `items` that follows the
    /// highlight (and the mouse wheel), with "more" hints past each edge.
    pub(super) window_start: usize,
    /// What an empty `items` renders as — "No matches", or the explanation why
    /// commands are unavailable (Both send mode).
    pub(super) empty_text: SharedString,
}

/// One candidate in the input autocomplete popup.
pub(super) enum PopupItem {
    /// A chatter name (no `@`); inserted as `@Name `.
    Mention(String),
    /// An emote, its row showing the image; inserted as its bare name.
    Emote(std::sync::Arc<bks_core::Emote>),
    /// A slash command under one spelling (aliases are their own rows), its
    /// row showing usage + description; inserted as `/name `.
    Command(crate::commands::CommandMatch),
    /// A named Twitch `/color` candidate with its RGB swatch preview.
    Color(&'static str, u32),
}

impl PopupItem {
    /// The text this candidate inserts in place of the trigger word.
    pub(super) fn insert_text(&self) -> String {
        match self {
            PopupItem::Mention(name) => format!("@{name}"),
            PopupItem::Emote(e) => e.name.clone(),
            PopupItem::Command(m) => format!("/{}", m.name),
            PopupItem::Color(name, _) => (*name).to_string(),
        }
    }
}

/// Rows the input popup shows at once; the rest scroll into view as the
/// selection moves past an edge (Up/Down wrap, mouse wheel too).
pub(super) const POPUP_VISIBLE_ITEMS: usize = 4;

/// How many recently-sent input lines each tab keeps for Up/Down recall.
pub(super) const SENT_HISTORY_MAX: usize = 5;

/// An in-progress drag of a layout divider: the two adjacent shares at grab
/// time plus the grab position, so each move applies an absolute delta (no
/// accumulation drift).
#[derive(Clone, Copy)]
pub(super) enum LayoutDrag {
    /// Resizing columns `left` and `left + 1`.
    Column {
        left: usize,
        start: (f32, f32),
        x: Pixels,
    },
    /// Resizing panels `above` and `above + 1` within column `col`.
    Row {
        col: usize,
        above: usize,
        start: (f32, f32),
        y: Pixels,
    },
}

/// An open emote-info popup: a small card (image + name/provider/author, and an
/// "Open on 7TV" link for 7TV emotes) anchored near where the emote was clicked.
/// Lighter than the draggable usercard — it's a transient info bubble closed by
/// clicking anywhere outside it.
pub(super) struct EmotePopup {
    pub(super) name: SharedString,
    pub(super) url: SharedString,
    /// The provider line ("7TV Emote", "Twitch Emote", …); empty if unknown.
    pub(super) provider: SharedString,
    /// "By: <author>" when known (7TV), else empty.
    pub(super) author: SharedString,
    /// The 7TV emote-page URL, set only for 7TV emotes (drives the link button).
    pub(super) seventv_url: Option<String>,
    /// The emote's 7TV id, when known — used to match a still-loading link popup to
    /// its fetch result so a later click supersedes an earlier one.
    pub(super) emote_id: String,
    /// Set while a clicked 7TV *link* is still being resolved to an emote; the
    /// popup shows a loading state until the fetch fills the fields in.
    pub(super) loading: bool,
    /// Top-left anchor (the click position), clamped on render to stay on-screen.
    pub(super) anchor: Point<Pixels>,
}

impl EmotePopup {
    /// Builds a popup from a clicked emote and the pointer position. 7TV emotes
    /// get a link to their page on 7tv.app (keyed by the emote id).
    pub(super) fn from_emote(emote: &bks_core::Emote, anchor: Point<Pixels>) -> Self {
        let provider = if emote.tooltip.provider.is_empty() {
            String::new()
        } else {
            format!("{} Emote", emote.tooltip.provider)
        };
        let author = emote
            .tooltip
            .author
            .as_ref()
            .map(|a| format!("By: {a}"))
            .unwrap_or_default();
        let seventv_url = (emote.tooltip.provider == "7TV")
            .then(|| format!("https://7tv.app/emotes/{}", emote.id));
        Self {
            name: SharedString::from(emote.name.clone()),
            url: SharedString::from(emote.url.clone()),
            provider: SharedString::from(provider),
            author: SharedString::from(author),
            seventv_url,
            emote_id: emote.id.clone(),
            loading: false,
            anchor,
        }
    }

    /// A placeholder popup shown immediately when a 7TV link is clicked, before
    /// the emote's data has loaded. `id` is the emote id parsed from the URL.
    pub(super) fn loading(id: String, anchor: Point<Pixels>) -> Self {
        Self {
            name: SharedString::from("loading…"),
            url: SharedString::default(),
            provider: SharedString::from("7TV Emote"),
            author: SharedString::default(),
            seventv_url: Some(format!("https://7tv.app/emotes/{id}")),
            emote_id: id,
            loading: true,
            anchor,
        }
    }
}

/// An armed link-preview hover: the link URL whose preview tooltip is (about to
/// be) shown, and the pointer position to anchor it near. Set when the pointer
/// enters a previewable link and the show-delay elapses; cleared after the
/// hide-grace once the pointer leaves. See [`ChatView::arm_link_preview`].
pub(super) struct LinkPreviewHover {
    pub(super) url: String,
    pub(super) anchor: Point<Pixels>,
    /// Whether the tooltip card is showing yet (the show-delay elapsed). Until
    /// then the fetch may already be running but nothing is drawn.
    pub(super) shown: bool,
    /// Whether the pointer is currently over this link. A link renders as several
    /// pieces (wrapping), so the pointer briefly leaves one and enters the next;
    /// the hide-grace clears the preview only if this is still false when it
    /// fires, so crossing a seam doesn't flicker the tooltip away.
    pub(super) hovering: bool,
}

/// The open thread panel: the id of the message whose "replying to" line was
/// clicked (the chain is rebuilt from the buffer around it each render) and the
/// click position in window coords, so the panel anchors above that line rather
/// than floating in the middle of the chat.
pub(super) struct ThreadPanel {
    pub(super) seed_id: String,
    pub(super) anchor: Point<Pixels>,
}

/// Which just-opened thread views owe a one-shot "scroll to the newest row" on
/// the next render, so they open at the bottom (chat order) instead of the top.
/// Each flag is set when its view opens and cleared once the scroll is applied.
#[derive(Default)]
pub(super) struct ScrollToNewest {
    /// The thread panel's message list.
    pub(super) panel: bool,
    /// The reply bar's thread chain.
    pub(super) reply_chain: bool,
}

/// Selects which [`ScrollToNewest`] flag [`ChatView::open_at_bottom`] consumes.
#[derive(Clone, Copy)]
pub(super) enum ScrollTarget {
    Panel,
    ReplyChain,
}

/// Per-tab message filters bundled behind an [`Arc`](std::sync::Arc) so
/// `ChatView`, `SearchView`, and the mentions panel share one immutable copy
/// without cloning three regex/term matchers on every update, and share one
/// canonical ignore + Twitch-block check.
#[derive(Clone, Default)]
pub(crate) struct TabFilters {
    pub(super) mentions: bks_core::MentionMatcher,
    pub(super) ignore: bks_core::IgnoreList,
    pub(super) suppress: bks_core::SuppressList,
}

impl TabFilters {
    pub(crate) fn new(
        mentions: bks_core::MentionMatcher,
        ignore: bks_core::IgnoreList,
        suppress: bks_core::SuppressList,
    ) -> Self {
        Self {
            mentions,
            ignore,
            suppress,
        }
    }

    /// Whether `msg` is hidden from chat/mentions/search: either matched by
    /// this tab's ignore list or authored by a Twitch-blocked user.
    pub(crate) fn is_hidden(&self, msg: &Message) -> bool {
        self.ignore.matches_message(msg)
            || (msg.platform == bks_core::Platform::Twitch
                && crate::session::is_twitch_blocked(&msg.author.user_id, &msg.author.login))
    }

    /// Whether `msg` should render dimmed (suppress list).
    pub(crate) fn is_suppressed(&self, msg: &Message) -> bool {
        self.suppress.matches_message(msg)
    }

    /// Whether `msg` matches any of this tab's mention terms.
    pub(crate) fn is_mentioned(&self, msg: &Message) -> bool {
        self.mentions.matches(&msg.raw_text)
    }

    /// Whether the matched mention term(s) want the alert ping sound.
    pub(crate) fn mention_sound(&self, msg: &Message) -> bool {
        self.mentions.sound_for(&msg.raw_text)
    }
}

/// Emitted by a [`ChatView`] whenever the user mutates its panel layout inside
/// the view (divider drag, panel-header arrow move, or aux-panel remove), so
/// the app can sync and debounce-persist `TabConfig::layout` without polling
/// every tab on every render frame.
pub(crate) struct LayoutChanged;

impl gpui::EventEmitter<LayoutChanged> for ChatView {}

/// Emitted by a [`ChatView`] when new *live* activity (a chat message or a
/// public event) lands in its channel, so the app can mark the owning tab
/// unread when it isn't the active one. Emitted from the log's own
/// `Appended`/`EventAppended` handling (not backfilled history), so it survives
/// channel-swap rebuilds (the app subscribes to the stable `ChatView`, not the
/// swappable inner model).
pub(crate) struct TabActivity;

impl gpui::EventEmitter<TabActivity> for ChatView {}

/// Emitted when one of this view's channels goes live (a false→true `live`
/// transition), so the app can briefly flash the owning tab's chip. Carries the
/// platform for the flash tint. Like [`TabActivity`], it rides the stable
/// `ChatView` so the app's subscription survives channel-swap rebuilds.
pub(crate) struct TabWentLive {
    pub platform: bks_core::Platform,
}

impl gpui::EventEmitter<TabWentLive> for ChatView {}

/// Emitted when a clicked search-result row needs this view's tab brought to
/// the front (the user may have switched tabs since opening the search
/// window); the app answers by re-selecting the owning tab. Activating the
/// hosting OS window is the view's own job (`parent_window`), so a popout's
/// search works without the app's help.
pub(crate) struct ActivateRequested;

impl gpui::EventEmitter<ActivateRequested> for ChatView {}

/// Emitted by an unconfigured tab's "Choose channels" button; the app answers
/// by opening that tab's settings window.
pub(crate) struct SettingsRequested;

impl gpui::EventEmitter<SettingsRequested> for ChatView {}

/// Emitted by the Events panel's donation status pill; the app answers by
/// opening this tab's settings directly on the Donations page.
pub(crate) struct DonationSettingsRequested;

impl gpui::EventEmitter<DonationSettingsRequested> for ChatView {}

/// Emitted when Streamlabs / StreamElements connection status changes on this
/// view's channel model so the Settings window refreshes its live status pills.
pub(crate) struct DonationStatusChanged;

impl gpui::EventEmitter<DonationStatusChanged> for ChatView {}

/// The open right-click message menu: the kit menu entity, where it was
/// opened (window coordinates), and the subscription that clears it on dismiss.
pub(super) struct RowMenu {
    pub(super) menu: Entity<PopupMenu>,
    pub(super) position: Point<Pixels>,
    pub(super) _dismiss: gpui::Subscription,
}

/// The open per-pane chat filter popover, anchored near its trigger button.
pub(super) struct FilterPopup {
    pub(super) pane: tabs::ChatPane,
    pub(super) anchor: Point<Pixels>,
}

/// Byte offset where the word ending at `cursor` starts: just past the last
/// whitespace before the cursor, or 0. The one place the "word at the cursor"
/// scan lives (Tab completion, the autocomplete popup, and the `:`-stem check
/// all need it). Steps past the whitespace by its real UTF-8 width — `rfind + 1`
/// landed mid-character on multi-byte whitespace (a pasted no-break space), and
/// the callers' slice at that offset paniced.
pub(super) fn word_start(text: &str, cursor: usize) -> usize {
    text[..cursor]
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace())
        .map(|(i, ch)| i + ch.len_utf8())
        .unwrap_or(0)
}

/// Replaces the word starting at `start` (up to the next whitespace) with
/// `insert` plus a trailing space, keeping any text that
/// followed it — the shared splice of Tab completion and the popup's insert.
pub(super) fn replace_word(text: &str, start: usize, insert: &str) -> String {
    let word_end = text[start..]
        .find(char::is_whitespace)
        .map(|i| start + i)
        .unwrap_or(text.len());
    let suffix = text[word_end..].trim_start_matches(' ');
    format!("{}{insert} {suffix}", &text[..start])
}

/// Whether `name` starts with `stem_lc` (an *already-lowercased* stem),
/// case-insensitively, without allocating a lowercased copy of `name` — this
/// runs per emote/chatter per keystroke while autocompleting, where the old
/// `name.to_lowercase().starts_with(..)` allocated for every candidate.
/// Both sides fold the Greek final sigma to the medial form: `str::to_lowercase`
/// (which produced the stem) is context-sensitive and yields 'ς' at word end,
/// while the per-char fold here always yields 'σ' — without the fold a name
/// ending in 'Σ' never matched its own typed stem.
pub(super) fn starts_with_ci(name: &str, stem_lc: &str) -> bool {
    let fold = |c: char| if c == 'ς' { 'σ' } else { c };
    let mut name_chars = name.chars().flat_map(char::to_lowercase).map(fold);
    stem_lc
        .chars()
        .map(fold)
        .all(|c| name_chars.next() == Some(c))
}

/// The stable sequence numbers of the model's retained events that pass
/// `filter` — seeds a view's events panel (see [`ChatView::events_shown`]).
pub(crate) fn filtered_event_seqs(
    model: &crate::channel_store::ChannelModel,
    filter: tabs::EventFilter,
    collapse_gifts: bool,
    show_test_donations: bool,
) -> std::collections::VecDeque<u64> {
    model
        .events
        .iter()
        .enumerate()
        .filter(|(_, ev)| filter.enabled(ev.kind))
        .filter(|(_, ev)| show_test_donations || !ev.details.is_test)
        // Collapsing hides a mass gift's per-recipient rows; their names show
        // under the batch's summary row instead.
        .filter(|(_, ev)| !(collapse_gifts && ev.group.is_some()))
        .map(|(i, _)| model.events_base + i as u64)
        .collect()
}

/// A fresh Bottom-aligned, tail-following list state for the search window's
/// virtualized results — one per window open, so it starts glued to the newest
/// row (a Bottom list with no scroll history shows its end) like the log.
pub(super) fn fresh_search_list_state() -> ListState {
    let state = ListState::new(0, ListAlignment::Bottom, px(200.));
    state.set_follow_mode(FollowMode::Tail);
    state
}

/// Sizes a layout column/panel by its fractional share: `flex_grow` on a zero
/// basis distributes the free space proportionally, so shares keep meaning even
/// with the fixed-px dividers between the cells.
pub(super) fn set_share(style: &mut gpui::StyleRefinement, share: f32) {
    style.flex_grow = Some(share.max(0.01));
    style.flex_shrink = Some(1.0);
    style.flex_basis = Some(px(0.).into());
}

/// Drag handle for the layout dividers; renders nothing (the visible divider
/// is the element it's attached to). Its distinct type lets the drag handlers filter.
#[derive(Clone)]
pub(super) struct PanelDivider;

impl Render for PanelDivider {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

/// Grouped transient overlay / popover state owned by [`ChatView`].
/// (`filter_popup` remains directly on `ChatView` for sibling-module access.)
#[derive(Default)]
pub(super) struct PopupState {
    /// The open emote-info popup, if any. Opened by clicking an emote in chat;
    /// closed by clicking anywhere outside it.
    pub(super) emote_popup: Option<EmotePopup>,
    /// The link whose hover preview tooltip is armed/showing, if any.
    pub(super) link_preview: Option<LinkPreviewHover>,
    /// Generation guard so stale show/hide timers no-op.
    pub(super) link_preview_gen: u64,
    /// The right-click message menu, while open.
    pub(super) row_menu: Option<RowMenu>,
}

/// Grouped layout-divider drag state owned by [`ChatView`].
pub(super) struct LayoutDragState {
    /// Active divider drag, if any.
    pub(super) active: Option<LayoutDrag>,
    /// Whether a divider drag mutated shares not yet emitted via [`LayoutChanged`].
    pub(super) dirty: bool,
    /// Debounced [`LayoutChanged`] emitter task.
    pub(super) emit_task: Option<gpui::Task<()>>,
    /// The layout grid's last-prepainted bounds (written by a measuring `canvas`),
    /// converting pointer deltas into share fractions.
    pub(super) grid_bounds: std::rc::Rc<std::cell::Cell<gpui::Bounds<Pixels>>>,
}

impl Default for LayoutDragState {
    fn default() -> Self {
        Self {
            active: None,
            dirty: false,
            emit_task: None,
            grid_bounds: std::rc::Rc::new(std::cell::Cell::new(gpui::Bounds::default())),
        }
    }
}

/// Grouped reply-thread panel + scroll + reconstruction cache owned by [`ChatView`].
/// (`replying_to`, `scroll_to_newest`, and `scroll_to_newest_attempts` remain
/// directly on `ChatView` for sibling-module access.)
pub(super) struct ThreadState {
    /// Open thread panel anchored above the clicked "replying to" line, if any.
    pub(super) panel: Option<ThreadPanel>,
    /// Memoized last reconstructed thread keyed by `(seed_id, rows_generation)`.
    pub(super) cache: std::cell::RefCell<Option<(String, u64, Option<crate::thread::Thread>)>>,
    /// Scroll position of the thread panel's message list.
    pub(super) panel_scroll: gpui::ScrollHandle,
    /// Scroll position of the reply bar's thread chain.
    pub(super) reply_chain_scroll: gpui::ScrollHandle,
}

impl Default for ThreadState {
    fn default() -> Self {
        Self {
            panel: None,
            cache: std::cell::RefCell::new(None),
            panel_scroll: gpui::ScrollHandle::new(),
            reply_chain_scroll: gpui::ScrollHandle::new(),
        }
    }
}

/// Grouped mention-jump flash & aged-out notice state owned by [`ChatView`].
#[derive(Default)]
pub(super) struct JumpFlashState {
    /// Message row briefly flashed after jumping to it.
    pub(super) target: Option<FlashTarget>,
    /// Coalescing flag so only one flash/note fade timer is pending at a time.
    pub(super) tick_pending: bool,
    /// Transient note shown when a jumped-to message has aged out of the buffer.
    pub(super) note: Option<(SharedString, std::time::Instant)>,
}

/// Grouped child-window slots owned exclusively by `chatview/{card,search_view}.rs`.
/// (`viewer_list` and `stream_tools` remain directly on `ChatView` for
/// sibling-module access.)
#[derive(Default)]
pub(super) struct OwnedChildWindows {
    pub(super) usercard:
        crate::child_window::ChildWindowSlot<super::card::UserCardView, crate::usercard::UserCard>,
    pub(super) search: crate::child_window::ChildWindowSlot<super::search_view::SearchView>,
}
