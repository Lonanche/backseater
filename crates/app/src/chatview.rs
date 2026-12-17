//! The per-tab chat feed view (`ChatView`): the virtualized log, input box,
//! usercard/emote popups, and reply bar for one channel connection. Owns its
//! connection via [`Controller`]; the app (`BackseaterApp`) hosts one per tab.
//! The emote picker lives in the [`picker`] child module.
//!
//! Split out of `main.rs`; the shared row types live here too since only this
//! view uses them.

mod activity;
mod bars;
mod card;
mod composer;
mod filtered;
mod layout;
mod log;
mod picker;
mod popups;
mod reply_thread;
mod search_view;
mod stream_tools;
mod types;
mod viewers;

#[cfg(test)]
mod gui_tests;
use std::collections::HashMap;

use bks_core::Message;
use gpui::prelude::*;
use gpui::{
    App, Context, Entity, FollowMode, ListAlignment, ListState, MouseButton, Pixels, Point,
    SharedString, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{InputEvent, InputState};
use gpui_component::scroll::ScrollableElement;
use gpui_component::{ActiveTheme, Sizable, h_flex, v_flex};

use crate::controller::Controller;
use crate::image_cache::LruImageCache;
use crate::session::Session;
use crate::tabs::{self, TabConfig};
use crate::{child_window, controller, render, search, selectable, usercard, viewerlist};
use log::LogView;
use picker::{EmoteCell, PickerRow};

use types::*;
pub(crate) use types::{
    ActivateRequested, ActivePin, DonationRowDetails, DonationSettingsRequested,
    DonationStatusChanged, FlashTarget, LiveInfo, Row, SettingsRequested, TabActivity, TabWentLive,
    event_row_key, filtered_event_seqs, history_insert_index, message_row_key, row_key,
};

/// One tab's chat feed + input. Owns its connection via [`Controller`].
pub(crate) struct ChatView {
    /// The shared channel model: the canonical row
    /// buffer + connection + per-channel state, shared with every other view on
    /// the same channel. This view observes it and reconciles its own
    /// [`list_state`] from the model's granular row-change events.
    channel: Entity<crate::channel_store::ChannelModel>,
    /// This view's key into the shared-channel registry (its channel set).
    channel_key: crate::channel_store::ChannelKey,
    /// Subscription to the model's row-change events (reconciles `list_state`).
    _channel_sub: gpui::Subscription,
    /// App-wide login, kept so [`reconnect`](Self::reconnect) can open a fresh
    /// connection with the same session.
    session: Session,
    /// Virtualized list backing the log: only on-screen rows are built per frame
    /// (a SumTree of cached item heights), kept in lockstep with the shared
    /// model's `rows` by applying each [`ChannelEvent`] as a matching `splice`.
    /// `ListAlignment::Bottom` + `FollowMode::Tail` give chat-style bottom-stick.
    list_state: ListState,
    input: Entity<InputState>,
    /// The last placeholder pushed onto the input ("Send a message to …"), so
    /// render only calls `set_placeholder` (which notifies) on a real change.
    input_placeholder: String,
    /// The shared connection handle (send/moderation), cloned from the model.
    controller: Controller,
    config: TabConfig,
    /// Chat font size in px (shared app preference, pushed in on change).
    font_size: f32,
    /// Drag-to-select state for the log, shared into each selectable text token.
    selection: selectable::Selection,
    /// Focus for the log so Ctrl/Cmd+C reaches its copy handler (taken on a
    /// mouse-down inside the log; clicking the input box hands focus back).
    focus: gpui::FocusHandle,
    /// Matches messages that mention the user (login names + custom terms); a
    /// match tints the row. Refreshed by the app on login/settings changes.
    mentions: bks_core::MentionMatcher,
    /// This tab's stable identity in the app's tab list (survives a channel-swap
    /// rebuild), tagging mentions pushed to the shared store.
    tab_id: u64,
    /// The app-wide mention feed (see [`crate::mentions`]): mention-matched live
    /// messages land there for the all-tabs panels + the global Mentions tab.
    mention_store: Entity<crate::mentions::MentionStore>,
    /// Mentions matched during the current drain burst, flushed to the shared
    /// store once the burst ends ([`push`](Self::push) has no `Context`).
    /// Live mentions matched this burst, with each message's per-term sound
    /// verdict (computed at match time, against the matcher that matched it).
    pending_mentions: Vec<(std::sync::Arc<Message>, bool)>,
    /// Tails + repaints the mentions panel when a mention arrives in *any* tab
    /// (the store notifies on every push; mentions are rare).
    _mention_sub: gpui::Subscription,
    /// Words/phrases (and regexes) whose messages are hidden from chat. Refreshed
    /// by the app when the ignore settings change.
    ignore: bks_core::IgnoreList,
    /// Words/phrases (and regexes) whose messages are dimmed (kept visible at low
    /// opacity) instead of hidden. Refreshed by the app when the suppress settings
    /// change.
    suppress: bks_core::SuppressList,
    /// Monotonically incremented whenever `mentions`, `ignore`, or `suppress` changes
    /// so `LogView`'s per-row filter cache invalidates cleanly.
    filter_generation: u64,
    /// Pins the user dismissed with the banner's ✕, keyed by `(platform,
    /// message id)` — dismissing hides *that one pin* for this session; the next
    /// pinned message shows again.
    dismissed_pins: std::collections::HashSet<(bks_core::Platform, String)>,
    /// Mass-gift summary rows (by event seq) the user expanded in the events
    /// panel to see the recipient list. Session-only, per view.
    expanded_gifts: std::collections::HashSet<u64>,
    /// Per-platform status-bar viewer-count animation: when a fresh count lands,
    /// the shown number counts up/down to it (Twitch-style) instead of snapping.
    /// Presentation-only, so it lives on the view (popouts animate their own).
    viewer_anims: HashMap<bks_core::Platform, ViewerAnim>,
    /// A viewer-anim repaint tick is already scheduled (one timer per view at a
    /// time, like the animated-emote wakeup coalescing).
    viewer_anim_tick_pending: bool,
    usercard_window: Option<gpui::AnyWindowHandle>,
    usercard_view: Option<gpui::WeakEntity<card::UserCardView>>,
    usercard_opening: bool,
    pending_usercard: Option<usercard::UserCard>,
    viewer_list_window: Option<gpui::AnyWindowHandle>,
    viewer_list_view: Option<gpui::WeakEntity<viewers::ViewerListView>>,
    viewer_list_opening: bool,
    search_window: Option<gpui::AnyWindowHandle>,
    search_view: Option<gpui::WeakEntity<search_view::SearchView>>,
    search_opening: bool,
    stream_tools_window: Option<gpui::AnyWindowHandle>,
    stream_tools_view: Option<gpui::WeakEntity<stream_tools::StreamToolsView>>,
    stream_tools_opening: bool,
    /// The main window this tab renders in — the usercard window positions
    /// itself near it.
    parent_window: gpui::AnyWindowHandle,
    /// The open emote-info popup, if any. Opened by clicking an emote in chat;
    /// closed by clicking anywhere outside it.
    emote_popup: Option<EmotePopup>,
    /// The link whose hover preview tooltip is armed/showing, if any. Driven by
    /// the render layer's link `on_hover` (a show-delay before it appears, a
    /// hide-grace after the pointer leaves). Only ever set when link previews are
    /// in Tooltip mode.
    link_preview: Option<LinkPreviewHover>,
    /// Bumped on every preview arm/disarm so a delayed show/hide timer that fired
    /// for a stale hover no-ops (same guard as the chip tooltip's generation).
    link_preview_gen: u64,
    /// The preview overlay layer's painted window-space origin, measured by a
    /// canvas inside it. gpui offsets an `absolute` overlay that's a flow child
    /// of the (non-`relative`) root by the stacked height of its flow siblings
    /// (the status bar + chrome), so the anchor (window coords) and the overlay's
    /// local coords differ by this; we subtract it when placing the card. Updated
    /// each paint; the 350ms show-delay means it's already correct before the
    /// card is visible.
    link_preview_offset: std::rc::Rc<std::cell::Cell<Point<Pixels>>>,
    /// The rendered height of the pinned-message cards floating over the log's
    /// top edge (0 when none show), canvas-measured each frame like
    /// [`link_preview_offset`]. A mention/search jump that reveals a row at the
    /// viewport's top scrolls this much further so the row isn't hidden under
    /// the cards.
    pin_overlay_height: std::rc::Rc<std::cell::Cell<Pixels>>,
    /// The message being replied to, if the user clicked a row's reply button. The
    /// next sent line threads under it (on the parent's platform); shown as a
    /// "replying to" bar above the input. Cleared on send or cancel.
    replying_to: Option<controller::ReplyTo>,
    /// When set, the thread panel is open showing the reply chain seeded from this
    /// message id, anchored above the "replying to" line the user clicked (window
    /// coords). Rebuilt from the live buffer each render so it grows as new replies
    /// arrive. Cleared on ✕ or a backdrop click.
    thread_panel: Option<ThreadPanel>,
    /// Caches the last reconstructed reply thread so `build_thread` (called from
    /// the reply bar + thread panel *every* render, i.e. per keystroke while
    /// replying) doesn't re-scan the whole buffer each time. Keyed by
    /// `(seed_id, rows_generation)` — rebuilt only when the seed or the buffer
    /// changes. `RefCell` because `build_thread` takes `&self` (render path).
    thread_cache: std::cell::RefCell<Option<(String, u64, Option<crate::thread::Thread>)>>,
    mentions_panel: filtered::FilteredMessages,
    /// While dragging a layout divider: which one, the two adjacent shares, and
    /// the pointer position at grab time, so each move applies a delta. `None`
    /// when not resizing.
    layout_drag: Option<LayoutDrag>,
    /// The layout grid's last-prepainted bounds (written by a measuring `canvas`
    /// inside it), so divider drags can convert pointer deltas to share
    /// fractions of the real panel area.
    grid_bounds: std::rc::Rc<std::cell::Cell<gpui::Bounds<Pixels>>>,
    /// Virtualized list backing the events panel — the retained buffer holds up
    /// to `MAX_EVENTS` rows, and the old plain scroll column rebuilt (and kept
    /// animating) every one of them each frame, which grew choppier the longer
    /// a session ran. Bottom-aligned + tail-following like the log; kept in
    /// lockstep with `events_shown`.
    events_list_state: ListState,
    /// The stable sequence numbers (see `ChannelModel::events_base`) of the
    /// retained events this view's panel shows (its kind filter applied), in
    /// order. Appended/trimmed via the model's `EventAppended`/`EventsTrimmed`;
    /// rebuilt wholesale on a filter change or reconnect.
    events_shown: std::collections::VecDeque<u64>,
    /// Scroll position of the mentions panel (tailed like the events panel).
    mentions_list_state: ListState,
    mentions_feed: crate::mentions::FeedList,
    pending_row_changes: Vec<crate::channel_store::RowChange>,
    /// Scroll position of the thread panel's message list, so it opens at the
    /// newest message with older ones scrollable above (chat order).
    thread_scroll: gpui::ScrollHandle,
    /// Scroll position of the reply bar's thread chain, same bottom-anchoring.
    reply_chain_scroll: gpui::ScrollHandle,
    /// Set when the thread panel opens (or the reply chain first appears): the
    /// next render snaps the corresponding list to its newest row. `Thread` for
    /// the panel, `Reply` for the composer's chain — cleared once applied.
    scroll_to_newest: ScrollToNewest,
    /// The logged-in user's personal Twitch emotes (sub/follower/global) —
    /// everything they can actually use, fetched lazily on the first picker
    /// open or `:`/Tab completion. Feeds the picker AND autocomplete.
    personal_emotes: Vec<std::sync::Arc<bks_core::Emote>>,
    /// The viewed Twitch channel's remaining native emotes (ones the user
    /// can't use — not subscribed), shown locked-style in the picker like
    /// Twitch web but deliberately NOT autocompleted (they'd send as text).
    channel_native_emotes: Vec<std::sync::Arc<bks_core::Emote>>,
    /// Whether the emote picker panel is open (toggled by its input-bar button).
    picker_open: bool,
    #[cfg(test)]
    picker_refresh_count: usize,
    /// Which platform's emotes the picker is currently showing (its tab).
    picker_tab: bks_core::Platform,
    /// Search box filtering the emote picker by name (substring, ci).
    picker_search: Entity<InputState>,
    /// Virtualizes the picker grid: one list item per *row* (a section header or a
    /// row of emotes), so only on-screen rows are built (large 7TV sets stay light).
    /// Kept in lockstep with `picker_rows`' length via `reset` on every refilter.
    picker_list_state: ListState,
    /// The picker's display rows for the active tab: section headers (grouped by
    /// emote provider) interleaved with rows of emotes, after the
    /// search filter. Recomputed when the search text, the tab, or the sets change.
    picker_rows: Vec<PickerRow>,
    /// Persistent [`EmoteCell`] views, keyed by `(url, name)` so live renames or
    /// aliases sharing a CDN URL still rebuild their cell name and click text.
    picker_cells: HashMap<(SharedString, SharedString), Entity<EmoteCell>>,
    /// Active Tab-completion cycle for the input box, if any.
    completion: Option<Completion>,
    /// The input autocomplete popup, when the word at the cursor is an
    /// `@`-mention or a `:`-emote (see [`InputPopup`]).
    popup: Option<InputPopup>,
    /// The duration selected in the open pin-confirmation dialog (`None` =
    /// until the stream ends). Reset to the default on each dialog open.
    pin_duration_choice: Option<u32>,
    /// The message id of the row currently showing its mod-button strip in
    /// "On hover" mode (`None` in the other modes / when no row is hovered).
    /// Tracked view-side and applied on the next log render — a group-hover
    /// display switch inside the row panics when hover flips mid-frame.
    hover_strip_row: Option<String>,
    /// A message the user jumped to (clicked in the mentions feed) that's briefly
    /// flashed in the log to catch the eye; cleared once faded. A repaint tick is
    /// re-armed while it's set (`flash_tick_pending`), like the viewer anim.
    flash: Option<FlashTarget>,
    /// A flash-fade repaint tick is already scheduled (one timer per view).
    flash_tick_pending: bool,
    /// A transient note shown over the log when a mention jump can't land (the
    /// message aged out of the buffer), with the time it appeared so it fades on
    /// the same tick as the row flash. View-local (not a shared model notice).
    jump_note: Option<(SharedString, std::time::Instant)>,
    /// Messages that arrived while this view was scrolled up off the bottom,
    /// shown on the "jump to latest" pill. A `Cell` because the log's render
    /// zeroes it once the view is tail-following again (a manual scroll back
    /// down re-engages the tail with no event to hook).
    unseen_messages: std::cell::Cell<usize>,
    /// The right-click message menu, while open.
    row_menu: Option<RowMenu>,
    /// Whether the pointer is over this view's chat-log region (tracked by the
    /// log wrapper's `on_hover`; the composer/input bar is outside it).
    log_hovered: bool,
    /// Hover-pause is engaged: appended rows are withheld from [`list_state`]
    /// (the shared model keeps them; [`unpause_log`](Self::unpause_log) splices
    /// the tail back in), so a tail-following log holds still under the pointer.
    /// Only ever engaged while following the tail — a view the user scrolled up
    /// doesn't move on appends anyway.
    log_paused: bool,
    /// An ignore-filter change while paused is applied when the log resumes.
    paused_needs_reset: bool,
    /// The model `rows_generation` this view's `list_state` seed covered.
    /// ⚠️ Replay guard: gpui delivers queued `cx.emit`s to subscribers created
    /// between emit and flush, so right after seeding, this view can receive
    /// the very events its seed already included — each would splice a phantom
    /// list item (the 2×-items / invisible-day-divider bug). Structural events
    /// at or below this generation are skipped; applied ones advance it.
    applied_rows_generation: u64,
    /// Same replay guard for the events panel: the next event sequence number
    /// this view expects (its seed covered everything below).
    applied_event_seq: u64,
    /// Set once the personal Twitch emotes have been fetched, so we only hit
    /// Helix the first time the picker opens (not on every toggle).
    emotes_fetched: bool,
    /// This tab's recently-sent input lines, newest first, capped at
    /// [`SENT_HISTORY_MAX`]. Up/Down (when no autocomplete popup is open) recalls
    /// them into the input to edit and resend, shell-style. `/commands` and chat
    /// lines both count; UI-only commands (`/chatters`) don't.
    sent_history: Vec<String>,
    /// While browsing `sent_history` with Up/Down, the index currently shown
    /// (0 = newest). `None` means we're on the live draft (not browsing).
    history_index: Option<usize>,
    /// The in-progress text stashed when history browsing starts, restored when
    /// you press Down past the newest entry (so browsing never loses your draft).
    history_draft: String,
    /// True for exactly the one Change event a programmatic history recall causes,
    /// so its `set_value` doesn't read as the user manually editing (which would
    /// end browsing). Consumed by the Change handler.
    history_setting: bool,
    /// Scoped image cache the chat log's emote/badge/icon `img()`s render through.
    /// Unlike gpui's global asset cache (which never evicts — every image ever
    /// drawn stays decoded in RAM for the process lifetime), this one tracks each
    /// image's last-drawn time *inside its `load`* (called by gpui for every image
    /// actually rendered each frame) and a timer sweep frees off-screen ones (see
    /// [`crate::image_cache`]). On-screen images are re-stamped every frame, so they
    /// are never evicted; off-screen ones re-decode transparently when scrolled
    /// back. This needs no per-image-kind bookkeeping in the UI.
    image_cache: Entity<LruImageCache>,
    /// The chat-log region as its own **cached child view** (see [`log`]): a
    /// picker-emote animation tick dirties this `ChatView` (ancestors are always
    /// dirtied), but the heavy log subtree reuses its cached prepaint/paint
    /// unless *it* was notified. Everything that changes log content must go
    /// through [`refresh_log`](Self::refresh_log).
    /// Which live activity card (Shared Chat, Hype Train, Poll, Prediction, …)
    /// is currently expanded under the activity strip.
    expanded_activity: Option<(bks_core::Platform, bks_platform::ActivitySlot)>,
    /// Dismissed `(platform, slot) -> id` so dismissing a poll/hype train
    /// hides that event without hiding the next one with a fresh id.
    dismissed_activities: HashMap<(bks_core::Platform, bks_platform::ActivitySlot), String>,
    /// Last seen id per `(platform, slot)` for optional auto-expand on new events.
    seen_activity_ids: HashMap<(bks_core::Platform, bks_platform::ActivitySlot), String>,
    /// Whether the 1s activity countdown timer is armed.
    activity_timer_pending: bool,
    log_view: Entity<LogView>,
    _input_sub: gpui::Subscription,
    _picker_search_sub: gpui::Subscription,
}

impl ChatView {
    #[allow(clippy::too_many_arguments)] // A constructor threading app context.
    pub(crate) fn new(
        session: Session,
        config: TabConfig,
        font_size: f32,
        mentions: bks_core::MentionMatcher,
        ignore: bks_core::IgnoreList,
        suppress: bks_core::SuppressList,
        tab_id: u64,
        mention_store: Entity<crate::mentions::MentionStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Bottom-aligned + tail-following: new rows stick to the bottom, and the
        // follow re-engages when the user scrolls back down. `overdraw` measures a
        // little beyond the viewport so scrolling doesn't pop in.
        let list_state = ListState::new(0, ListAlignment::Bottom, px(400.));
        list_state.set_follow_mode(FollowMode::Tail);
        // The log renders through its own cached child view (see `log`), so a
        // picker animation tick doesn't rebuild the log's rows.
        let weak_self = cx.entity().downgrade();
        let log_view = cx.new(|_| LogView::new(weak_self));
        // Repaint the log on scroll: the scrolled content and the "jump to
        // latest" pill both live in the cached `LogView`, which must be dirtied
        // explicitly or its cached paint (at the old scroll offset) is reused.
        {
            let weak = log_view.downgrade();
            list_state.set_scroll_handler(move |_ev, _window, cx| {
                let _ = weak.update(cx, |_, cx| cx.notify());
            });
        }
        // Join (or attach to) the shared channel model: the canonical row buffer
        // + connection, shared with every other view on the same channel.
        let channel_key = crate::channel_store::ChannelKey::from_tab(&config);
        let channel = crate::channel_store::get_or_create(
            channel_key.clone(),
            &config.twitch_channel,
            &config.kick_channel,
            &config.youtube_channel,
            &config.tiktok_channel,
            config.donation_key.as_deref(),
            session.clone(),
            cx,
        );
        let controller = channel.read(cx).controller.clone();
        // Seed list_state to the model's current rows (an attach to an already-live
        // channel starts with a full buffer), then reconcile each change onto our
        // OWN list_state (the shared model can't touch per-view scroll state).
        // The generation/seq watermarks make the subscription skip queued events
        // the seed already covered (see `applied_rows_generation`).
        list_state.reset(channel.read(cx).len());
        let applied_rows_generation = channel.read(cx).rows_generation();
        let _channel_sub = cx.subscribe(&channel, Self::on_channel_event);

        // The events panel is virtualized like the log; seed it with the shared
        // buffer's current events that pass this tab's kind filter.
        let events_list_state = ListState::new(0, ListAlignment::Bottom, px(200.));
        events_list_state.set_follow_mode(FollowMode::Tail);
        let events_shown = filtered_event_seqs(
            channel.read(cx),
            config.event_kinds,
            config.collapse_gift_subs,
            config.show_test_donations,
        );
        events_list_state.reset(events_shown.len());
        let applied_event_seq = channel.read(cx).next_event_seq();

        // The placeholder is kept current by `composer_placeholder` on render
        // ("Send a message to Twitch + Kick", a login hint when logged out).
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(" Send a message"));
        let _input_sub = cx.subscribe_in(&input, window, Self::on_input_event);

        let picker_search = cx.new(|cx| InputState::new(window, cx).placeholder("Search emotes…"));
        // Re-filter the grid as the user types in the search box.
        let _picker_search_sub =
            cx.subscribe_in(&picker_search, window, Self::on_picker_search_event);
        // Small overdraw on purpose: overdrawn rows are laid out + painted (just
        // clipped), so their emotes animate invisibly — a big overdraw nearly
        // doubles how many cells tick while the picker is open.
        let picker_list_state = ListState::new(0, ListAlignment::Top, px(40.));

        // Default the picker to the platform this tab actually has (Twitch when
        // present, else Kick, else YouTube), so a single-platform tab opens on its
        // own emotes.
        let picker_tab = if !config.twitch_channel.is_empty() {
            bks_core::Platform::Twitch
        } else if !config.kick_channel.is_empty() {
            bks_core::Platform::Kick
        } else if !config.youtube_channel.is_empty() {
            bks_core::Platform::YouTube
        } else {
            bks_core::Platform::TikTok
        };

        // The app-wide image cache (shared across all tabs + picker), disk-backed
        // and swept of off-screen images on a single timer (see `crate::image_cache`).
        let image_cache = LruImageCache::shared(EMOTE_LIFETIME, EMOTE_SWEEP_INTERVAL, cx);

        let _mention_sub = cx.observe(&mention_store, |_, _, cx| {
            cx.notify();
        });

        // A closed (or rebuilt) tab takes its usercard + viewer-list + search
        // windows with it.
        cx.on_release(|this: &mut Self, cx: &mut App| {
            if let Some(handle) = this.usercard_window.take() {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
            if let Some(handle) = this.viewer_list_window.take() {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
            if let Some(handle) = this.search_window.take() {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
            if let Some(handle) = this.stream_tools_window.take() {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
        })
        .detach();

        let mut this = Self {
            channel,
            channel_key,
            _channel_sub,
            session,
            list_state,
            input,
            input_placeholder: String::new(),
            controller,
            config,
            font_size,
            selection: selectable::Selection::new(),
            focus: cx.focus_handle(),
            mentions,
            tab_id,
            mention_store,
            pending_mentions: Vec::new(),
            _mention_sub,
            ignore,
            suppress,
            filter_generation: 0,
            dismissed_pins: std::collections::HashSet::new(),
            expanded_gifts: std::collections::HashSet::new(),
            viewer_anims: HashMap::new(),
            viewer_anim_tick_pending: false,
            usercard_window: None,
            usercard_view: None,
            usercard_opening: false,
            pending_usercard: None,
            viewer_list_window: None,
            viewer_list_view: None,
            viewer_list_opening: false,
            search_window: None,
            search_view: None,
            search_opening: false,
            stream_tools_window: None,
            stream_tools_view: None,
            stream_tools_opening: false,
            parent_window: window.window_handle(),
            emote_popup: None,
            link_preview: None,
            link_preview_gen: 0,
            link_preview_offset: std::rc::Rc::new(std::cell::Cell::new(Point::default())),
            pin_overlay_height: std::rc::Rc::new(std::cell::Cell::new(px(0.))),
            replying_to: None,
            thread_panel: None,
            thread_cache: std::cell::RefCell::new(None),
            mentions_panel: filtered::FilteredMessages::default(),
            layout_drag: None,
            grid_bounds: std::rc::Rc::new(std::cell::Cell::new(gpui::Bounds::default())),
            events_list_state,
            events_shown,
            mentions_list_state: crate::mentions::list_state(),
            mentions_feed: crate::mentions::FeedList::default(),
            pending_row_changes: Vec::new(),
            thread_scroll: gpui::ScrollHandle::new(),
            reply_chain_scroll: gpui::ScrollHandle::new(),
            scroll_to_newest: ScrollToNewest::default(),
            personal_emotes: Vec::new(),
            channel_native_emotes: Vec::new(),
            picker_open: false,
            #[cfg(test)]
            picker_refresh_count: 0,
            picker_tab,
            picker_search,
            picker_list_state,
            picker_rows: Vec::new(),
            picker_cells: HashMap::new(),
            completion: None,
            popup: None,
            pin_duration_choice: Some(controller::Controller::PIN_DURATION_SECS),
            hover_strip_row: None,
            flash: None,
            flash_tick_pending: false,
            jump_note: None,
            unseen_messages: std::cell::Cell::new(0),
            row_menu: None,
            log_hovered: false,
            log_paused: false,
            paused_needs_reset: false,
            applied_rows_generation,
            applied_event_seq,
            emotes_fetched: false,
            sent_history: Vec::new(),
            history_index: None,
            history_draft: String::new(),
            history_setting: false,
            image_cache,
            expanded_activity: None,
            dismissed_activities: HashMap::new(),
            seen_activity_ids: HashMap::new(),
            activity_timer_pending: false,
            log_view,
            _input_sub,
            _picker_search_sub,
        };
        // Fetch the personal Twitch emote set right away (saved logins load
        // before tabs are built) so autocomplete has cross-channel sub emotes
        // from the start, not on the first `:`/picker open.
        this.ensure_personal_emotes(cx);
        this.init_activity_state(false, cx);
        this
    }

    /// Handles a change to the shared channel model: reconcile our own
    /// `list_state` with the model's `rows` (each structural edit mirrored so the
    /// virtualized log stays in lockstep), tail the aux panels, schedule pin
    /// expiry, and repaint. This replaces the old per-view drain loop — the model
    /// owns the connection now.
    fn on_channel_event(
        &mut self,
        _model: Entity<crate::channel_store::ChannelModel>,
        event: &crate::channel_store::ChannelEvent,
        cx: &mut Context<Self>,
    ) {
        use crate::channel_store::ChannelEvent;
        // Replay guard: gpui flushes queued emits to subscribers created between
        // emit and flush, so a freshly-seeded view can receive the events its
        // seed already covered — applying them would splice phantom items (see
        // `applied_rows_generation`). Skip them; advance the watermark otherwise.
        if let ChannelEvent::Appended { generation, .. }
        | ChannelEvent::Inserted { generation, .. }
        | ChannelEvent::RemovedFront { generation } = event
        {
            if *generation <= self.applied_rows_generation {
                tracing::debug!(
                    "splice[{:?}]: replay-skip gen={generation} watermark={}",
                    cx.entity().entity_id(),
                    self.applied_rows_generation
                );
                return;
            }
            self.applied_rows_generation = *generation;
        }
        self.mentions_panel
            .apply(event, &self.mentions_list_state, |_, historical, msg| {
                !historical
                    && !msg.historical
                    && self.mentions.matches(&msg.raw_text)
                    && !self.ignore.matches_message(msg)
                    && !(msg.platform == bks_core::Platform::Twitch
                        && crate::session::is_twitch_blocked(
                            &msg.author.user_id,
                            &msg.author.login,
                        ))
            });
        match event {
            ChannelEvent::Appended {
                index,
                msg,
                historical,
                ..
            } => {
                // Engage hover-pause lazily too (not just on hover-enter): the
                // user may have scrolled back to the bottom while hovering.
                self.maybe_pause_log(cx);
                // While paused, appended rows are withheld from the list (the
                // unpause splices the missing tail back in); the view keeps
                // showing `rows[0..item_count]`, whose indices stay valid.
                if !self.log_paused {
                    // Lockstep self-heal: an unpaused view mirrors
                    // `rows[0..len]`, so a genuine append always lands at the
                    // end — `index == item_count`. Any mismatch means the list
                    // drifted (phantom or missing items); resync wholesale
                    // instead of splicing relative to a wrong baseline.
                    if *index != self.list_state.item_count() {
                        tracing::debug!(
                            "splice[{:?}]: resync — append idx={index} but count={}",
                            cx.entity().entity_id(),
                            self.list_state.item_count()
                        );
                        self.resync_log_to_model(cx);
                    } else {
                        self.list_state.splice(*index..*index, 1);
                        // If the previously-last row drew the trailing "new day
                        // started" band (a backlog older than the launch day),
                        // this append replaces it with a leading divider on the
                        // new row — re-measure the old last row so the band's
                        // height can't linger in the cache.
                        if *index > 0 {
                            let stale_band = self
                                .channel
                                .read(cx)
                                .rows
                                .iter()
                                .take(*index)
                                .rev()
                                .find_map(log::row_date)
                                .is_some_and(|d| d < chrono::Local::now().date_naive());
                            if stale_band {
                                self.list_state.splice(*index - 1..*index, 1);
                            }
                        }
                    }
                }
                // A new row may be a mention (for our terms) — flag the mentions
                // panel to tail + feed the all-tabs store.
                self.note_new_row(msg.as_ref(), *historical);
                if let Some(m) = msg.as_deref() {
                    self.arm_inline_preview(m, cx);
                    if !*historical
                        && !self.list_state.is_following_tail()
                        && !self.ignore.matches_message(m)
                        && !(m.platform == bks_core::Platform::Twitch
                            && crate::session::is_twitch_blocked(
                                &m.author.user_id,
                                &m.author.login,
                            ))
                    {
                        self.unseen_messages.set(self.unseen_messages.get() + 1);
                    }
                }
                // Live activity → the app marks this tab unread if it's inactive.
                // A historical row can also arrive via `Appended` (a backfilled
                // row newer than everything currently buffered lands at the end,
                // not through `Inserted`), so gate on the row's `historical`
                // flag rather than the event variant — the join backlog must
                // never mark a tab unread. A non-historical row (live chat, an
                // event, a notice/error) is genuinely new, so it signals.
                if !*historical {
                    cx.emit(TabActivity);
                }
            }
            ChannelEvent::Inserted { index, msg, .. } => {
                // History backfill sorts into place. While paused, an insert
                // inside the frozen prefix must apply (it shifts the rows the
                // frozen indices map to); one landing past it belongs to the
                // withheld tail instead.
                if !self.log_paused || *index <= self.list_state.item_count() {
                    let ix = (*index).min(self.list_state.item_count());
                    self.list_state.splice(ix..ix, 1);
                    self.selection.on_insert_row(ix, crate::ORDINAL_STRIDE);
                    // The insert may hand a day-divider band over to (or
                    // introduce one under) the next *dated* row — which can sit
                    // past undated notice rows — so re-measure through it.
                    self.remeasure_through_next_dated(ix + 1, cx);
                }
                self.note_new_row(msg.as_ref(), true);
                if let Some(m) = msg.as_deref() {
                    self.arm_inline_preview(m, cx);
                }
            }
            ChannelEvent::RemovedFront { .. } => {
                self.selection.on_remove_front(crate::ORDINAL_STRIDE);
                let count = self.list_state.item_count();
                if self.log_paused && count <= 1 {
                    // Every row that was visible when pause began has aged out
                    // of the ring buffer; re-snapshot at the current tail
                    // instead of letting the paused log drain to 0 blank rows.
                    self.paused_needs_reset = false;
                    self.resync_log_to_model(cx);
                } else if count > 0 {
                    // Applied even while paused: the frozen view tracks the shared
                    // buffer's front so `rows[ix]` lookups can't skew, and the
                    // trimmed rows are far above a bottom-anchored viewport.
                    self.list_state.splice(0..1, 0);
                    // The trim may have removed the buffer's first dated row, so
                    // the *new* first dated row's divider status can flip —
                    // re-measure from the front through it (it can sit past
                    // undated notice rows).
                    self.remeasure_through_next_dated(0, cx);
                }
            }
            ChannelEvent::EventAppended { seq } => {
                // Same replay guard as the row events: the seed already listed
                // everything below the watermark, so a queued replay would
                // duplicate the panel row.
                if *seq < self.applied_event_seq {
                    return;
                }
                self.applied_event_seq = *seq + 1;
                // Filter-passing events append to this view's events panel.
                // Looked up by stable sequence number: `None` means a burst
                // already trimmed it past MAX_EVENTS — nothing to show.
                let (sound, passes) = {
                    let channel = self.channel.read(cx);
                    match channel.event_at(*seq) {
                        // The per-kind alert ping (bell toggles in the events-
                        // panel settings): a mass gift's per-recipient rows stay
                        // silent (the batch announcement pings once), and the
                        // model's claim plays one ping per event no matter how
                        // many views share the channel (popouts/duplicate tabs).
                        Some(ev) => {
                            let allow_test = self.config.show_test_donations || !ev.details.is_test;
                            (
                                allow_test
                                    && self.config.event_sounds.enabled(ev.kind)
                                    && ev.group.is_none()
                                    && channel.claim_event_sound(*seq),
                                allow_test
                                    && self.config.event_kinds.enabled(ev.kind)
                                    && !(self.config.collapse_gift_subs && ev.group.is_some()),
                            )
                        }
                        None => (false, false),
                    }
                };
                if sound {
                    crate::sound::play(crate::settings::SoundKind::Event);
                }
                if passes {
                    let ix = self.events_shown.len();
                    self.events_shown.push_back(*seq);
                    self.events_list_state.splice(ix..ix, 1);
                    cx.emit(TabActivity);
                }
            }
            ChannelEvent::EventsTrimmed => {
                let base = self.channel.read(cx).events_base;
                while self.events_shown.front().is_some_and(|&s| s < base) {
                    self.events_shown.pop_front();
                    self.events_list_state.splice(0..1, 0);
                }
                self.expanded_gifts.retain(|&seq| seq >= base);
            }
            ChannelEvent::RowsChanged(change) => {
                self.queue_row_remeasure(change.clone(), cx);
            }
            ChannelEvent::EmotesChanged => {
                if self.picker_open {
                    self.refresh_picker_filter(cx);
                }
                self.refresh_emote_popup(cx);
                cx.notify();
                return;
            }
            ChannelEvent::Repaint => {}
            ChannelEvent::PinsChanged => {
                // Pins may have changed: drop dismissals whose pin is gone
                // (unpinned/replaced/expired) so the restore chip only ever
                // represents — and restores — pins that are still active.
                if !self.dismissed_pins.is_empty() {
                    let active: Vec<(bks_core::Platform, String)> = self
                        .channel
                        .read(cx)
                        .pins
                        .iter()
                        .map(|(p, pin)| (*p, pin.message.id.clone()))
                        .collect();
                    self.dismissed_pins.retain(|key| active.contains(key));
                }
            }
            // A viewer count moved: only the status bar (chrome outside the
            // cached log) reads it — repaint without touching the log's
            // measurements or its cached paint. This fires every ~30s per live
            // platform, so it must stay this cheap.
            ChannelEvent::ViewersChanged | ChannelEvent::StatusChanged => {
                cx.notify();
                return;
            }
            // Same deal for the mode bar above the composer: chrome outside the
            // cached log, repaint only.
            ChannelEvent::ChatModesChanged => {
                cx.notify();
                return;
            }
            ChannelEvent::ActivityChanged => {
                self.on_activity_changed(cx);
                return;
            }
            ChannelEvent::RedemptionsChanged => {
                self.refresh_stream_tools_redemptions(cx);
                return;
            }
            // A channel went live: the `Row::Live` push already arrived via
            // `Appended`; here we just tell the app to flash this tab's chip.
            // Nothing in this view re-measures, so it's repaint-only like the
            // count/mode events.
            ChannelEvent::WentLive { platform } => {
                cx.emit(TabWentLive {
                    platform: *platform,
                });
                cx.notify();
                return;
            }
            ChannelEvent::DonationStatusChanged => {
                cx.emit(DonationStatusChanged);
                cx.notify();
                return;
            }
        }
        self.flush_pending_mentions(cx);
        self.refresh_log(cx);
        cx.notify();
    }

    fn queue_row_remeasure(
        &mut self,
        change: crate::channel_store::RowChange,
        cx: &mut Context<Self>,
    ) {
        let scheduled = !self.pending_row_changes.is_empty();
        self.pending_row_changes.push(change);
        if scheduled {
            return;
        }
        let weak = cx.entity().downgrade();
        cx.defer(move |cx| {
            let _ = weak.update(cx, |this, cx| {
                let changes = std::mem::take(&mut this.pending_row_changes);
                let model = this.channel.read(cx);
                let mut start = None;
                let count = this.list_state.item_count().min(model.rows.len());
                for (ix, row) in model.rows.iter().take(count).enumerate() {
                    if changes.iter().any(|change| change.matches(row)) {
                        start.get_or_insert(ix);
                    } else if let Some(first) = start.take() {
                        this.list_state.remeasure_items(first..ix);
                    }
                }
                if let Some(first) = start {
                    this.list_state.remeasure_items(first..count);
                }
                this.mentions_list_state.remeasure();
                this.refresh_log(cx);
                cx.notify();
            });
        });
    }

    /// A newly-added message row (carried on its `Appended`/`Inserted` event —
    /// by delivery time a ring trim may have shifted it, so it must not be
    /// looked up by index): if it mentions us, tail the mentions panel + feed
    /// the all-tabs store. (The events panel follows the model's
    /// `EventAppended` instead — its list tails natively.)
    fn note_new_row(&mut self, msg: Option<&std::sync::Arc<Message>>, historical: bool) {
        let Some(msg) = msg else {
            return;
        };
        // The join backlog stays out of the mentions panel and the all-tabs
        // feed, so it must not light the unread indicator either — it used to,
        // leaving a lit dot over an empty panel on every launch.
        if historical
            || msg.historical
            || !self.mentions.matches(&msg.raw_text)
            || self.ignore.matches_message(msg)
            || (msg.platform == bks_core::Platform::Twitch
                && crate::session::is_twitch_blocked(&msg.author.user_id, &msg.author.login))
        {
            return;
        }
        let sound = self.mentions.sound_for(&msg.raw_text);
        self.pending_mentions
            .push((std::sync::Arc::clone(msg), sound));
    }

    /// Reconnects this tab to `config`'s channels — used when a platform is *added
    /// to* or *removed from* a tab. Re-points this view at the shared model for the
    /// new channel set (attaching to an existing one if another tab already has it,
    /// else connecting fresh). Dropping the old `channel`/subscription releases this
    /// view's hold on the previous model, which tears down if it was the last view.
    pub(crate) fn reconnect(&mut self, config: TabConfig, keep_log: bool, cx: &mut Context<Self>) {
        self.config = config;
        let old_channel = self.channel.clone();
        let key = crate::channel_store::ChannelKey::from_tab(&self.config);
        let channel = crate::channel_store::get_or_create(
            key.clone(),
            &self.config.twitch_channel,
            &self.config.kick_channel,
            &self.config.youtube_channel,
            &self.config.tiktok_channel,
            self.config.donation_key.as_deref(),
            self.session.clone(),
            cx,
        );
        if keep_log && channel != old_channel {
            let snapshot = old_channel.read(cx).scrollback_snapshot();
            channel.update(cx, |model, cx| model.seed_scrollback_if_empty(snapshot, cx));
        }
        self.controller = channel.read(cx).controller.clone();
        // A fresh model means a fresh list — any hover-pause freeze is moot.
        self.log_paused = false;
        self.paused_needs_reset = false;
        // Caches keyed on the old model's `rows_generation` would collide with
        // the new model's (each model counts from 0).
        self.mentions_panel.invalidate();
        self.mentions_list_state.reset(0);
        self.filter_generation = self.filter_generation.wrapping_add(1);
        let picker_platforms = self.picker_platforms();
        if !picker_platforms.contains(&self.picker_tab) {
            self.picker_tab = picker_platforms
                .first()
                .copied()
                .unwrap_or(bks_core::Platform::Twitch);
        }
        *self.thread_cache.borrow_mut() = None;
        self._channel_sub = cx.subscribe(&channel, Self::on_channel_event);
        self.channel_key = key;
        self.channel = channel;
        self.init_activity_state(true, cx);
        if let Some(card) = self
            .usercard_view
            .as_ref()
            .and_then(gpui::WeakEntity::upgrade)
        {
            card.update(cx, |card, cx| {
                card.reconnect(self.channel.clone(), self.font_size, cx)
            });
        }
        if self.config.twitch_channel.is_empty()
            || !self
                .channel
                .read(cx)
                .is_broadcaster(bks_core::Platform::Twitch)
        {
            if let Some(handle) = self.stream_tools_window.take() {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
            self.stream_tools_view = None;
        } else if let Some(tools) = self
            .stream_tools_view
            .as_ref()
            .and_then(gpui::WeakEntity::upgrade)
        {
            if let Some(handle) = self.stream_tools_window {
                let title = format!("Stream Tools - {}", self.config.twitch_channel);
                let _ = handle.update(cx, |_, window, _| window.set_window_title(&title));
            }
            let channel_model = self.channel.clone();
            let controller = self.controller.clone();
            tools.update(cx, |view, cx| {
                view.reconnect(&self.config.twitch_channel, channel_model, controller, cx);
            });
        }
        if self.config.twitch_channel.is_empty() {
            if let Some(handle) = self.viewer_list_window.take() {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
            self.viewer_list_view = None;
        } else if let Some(viewers) = self
            .viewer_list_view
            .as_ref()
            .and_then(gpui::WeakEntity::upgrade)
        {
            viewers.update(cx, |view, cx| {
                view.reconnect(&self.config.twitch_channel, self.controller.clone(), cx)
            });
        }
        // Seed the list from the new model + re-arm the replay guards (its
        // queued emits may include events this seed already covers); the event
        // watermark is re-armed by `rebuild_events_shown` below.
        self.resync_log_to_model(cx);
        // The native-emote sets are per-channel (the viewed channel's locked
        // set + its follower emotes) — refetch them for the new one.
        self.refresh_personal_emotes(cx);
        self.rebuild_events_shown(cx);
        if self.picker_open {
            self.refresh_picker_filter(cx);
        }
        self.refresh_log(cx);
        self.update_search_options(true, cx);
        cx.notify();
    }

    /// Re-derives the events panel's filtered rows from the shared buffer —
    /// after a kind-filter change or a reconnect to a different channel.
    fn rebuild_events_shown(&mut self, cx: &mut Context<Self>) {
        self.events_shown = filtered_event_seqs(
            self.channel.read(cx),
            self.config.event_kinds,
            self.config.collapse_gift_subs,
            self.config.show_test_donations,
        );
        self.events_list_state.reset(self.events_shown.len());
        self.mentions_list_state.remeasure();
        // The rebuild snapshots the buffer wholesale, so re-arm the replay
        // watermark — a queued `EventAppended` the snapshot already includes
        // would otherwise append its seq a second time.
        self.applied_event_seq = self.channel.read(cx).next_event_seq();
    }

    /// Updates mention matching for buffered and incoming messages.
    pub(crate) fn set_mentions(
        &mut self,
        mentions: bks_core::MentionMatcher,
        cx: &mut Context<Self>,
    ) {
        self.mentions = mentions;
        self.filter_generation = self.filter_generation.wrapping_add(1);
        // The mentions panel's cached matches were computed with the old terms.
        self.mentions_panel.invalidate();
        self.mentions_list_state.reset(0);
        self.update_search_options(false, cx);
    }

    /// Updates the ignore list. The log filters every row against this at render
    /// (a match renders as a height-0 row), so a live change re-heights already-
    /// buffered rows (full ↔ 0) — the virtualized list must re-measure, or gpui
    /// reuses the stale cached heights and leaves phantom gaps where a row is now
    /// hidden. The caller still repaints the log afterward.
    pub(crate) fn set_ignore(&mut self, ignore: bks_core::IgnoreList, cx: &mut Context<Self>) {
        self.ignore = ignore;
        self.filter_generation = self.filter_generation.wrapping_add(1);
        // The search window's result membership is filtered by this list, but
        // An ignore edit changes membership independently of incoming rows.
        self.update_search_options(true, cx);
        // Reset unless paused: a paused view must not re-measure (that snaps the
        // frozen view to the live bottom) — unpause_log resets when it resumes.
        if self.log_paused {
            self.paused_needs_reset = true;
        } else {
            self.resync_log_to_model(cx);
        }
    }

    /// Updates the suppress list — matching messages render dimmed instead of
    /// hidden. Unlike ignore this is purely a render concern, so a change
    /// re-dims already-buffered rows too (the caller repaints the log).
    pub(crate) fn set_suppress(
        &mut self,
        suppress: bks_core::SuppressList,
        cx: &mut Context<Self>,
    ) {
        self.suppress = suppress;
        self.filter_generation = self.filter_generation.wrapping_add(1);
        self.update_search_options(false, cx);
    }

    /// Switches the mentions panel between this tab's own mentions and the
    /// shared all-tabs feed (the settings checkbox pushes the app-side copy here).
    pub(crate) fn set_mentions_all(&mut self, all: bool, cx: &mut Context<Self>) {
        self.config.mentions_all_tabs = all;
        cx.notify();
    }

    /// Flushes mentions matched this burst into the shared store, tagged with
    /// this tab's id and each message's channel (its "#channel" jump tag).
    fn flush_pending_mentions(&mut self, cx: &mut Context<Self>) {
        if self.pending_mentions.is_empty() {
            return;
        }
        let view = cx.entity().downgrade();
        let tab_id = self.tab_id;
        let fallback = self.config.display_name();
        let msgs = std::mem::take(&mut self.pending_mentions);
        self.mention_store.update(cx, |store, cx| {
            for (msg, sound) in msgs {
                let source = if msg.channel.is_empty() {
                    fallback.clone()
                } else {
                    msg.channel.clone()
                };
                store.push(
                    crate::mentions::MentionEntry {
                        tab_id,
                        source: SharedString::from(source),
                        view: view.clone(),
                        msg,
                        sound,
                    },
                    cx,
                );
            }
        });
    }

    /// The tab's controller, so the account settings UI can act on its feed.
    pub(crate) fn controller(&self) -> &Controller {
        &self.controller
    }

    /// The latest live status for `platform`, for the tab strip's hover tooltip.
    /// `None` until the first poll for that platform lands.
    pub(crate) fn live_status(&self, platform: bks_core::Platform, cx: &App) -> Option<LiveInfo> {
        self.channel.read(cx).live_status.get(&platform).cloned()
    }

    /// The latest concurrent viewer count for `platform` (status bar + tooltip),
    /// `None` until a count lands or while offline.
    pub(crate) fn viewer_count(&self, platform: bks_core::Platform, cx: &App) -> Option<u64> {
        self.channel.read(cx).viewer_counts.get(&platform).copied()
    }

    /// Dirties the cached log child view so its rows re-render. Required after
    /// anything that changes what the log shows (new rows, fades, font size,
    /// palette, panel config) — a `.cached()` view reuses its old paint otherwise.
    pub(crate) fn refresh_log(&self, cx: &mut Context<Self>) {
        self.log_view.update(cx, |_, cx| cx.notify());
    }

    /// Resets the log list to mirror the model's rows wholesale AND re-arms the
    /// replay watermark. The reset covers the model's *current* state, so any
    /// structural events still queued behind it (gpui flushes emits late) must
    /// be skipped — without the re-arm each would splice a phantom item on top
    /// of rows the reset already counted. ⚠️ Every reset-to-model-len goes
    /// through here; in-place row remeasurement keeps
    /// the view's own count (see its comment).
    fn resync_log_to_model(&mut self, cx: &mut Context<Self>) {
        let model = self.channel.read(cx);
        let (len, generation) = (model.len(), model.rows_generation());
        self.list_state.reset(len);
        self.applied_rows_generation = generation;
    }

    /// Re-measures the rows from `from` up to and *including* the next dated
    /// row. A structural change just above `from` can move a day-divider band
    /// owned by the next dated row — which may sit past undated notice rows
    /// (Live/system), so re-measuring only the immediate neighbor left the
    /// divider clipped inside that row's stale cached height (the "divider
    /// missing until something re-measures" bug, seen in chats with a "went
    /// live" row between the backlog and today's chat).
    fn remeasure_through_next_dated(&mut self, from: usize, cx: &mut Context<Self>) {
        let count = self.list_state.item_count();
        if from >= count {
            return;
        }
        let mut end = from;
        for row in self
            .channel
            .read(cx)
            .rows
            .iter()
            .skip(from)
            .take(count - from)
        {
            end += 1;
            if log::row_date(row).is_some() {
                break;
            }
        }
        self.list_state.splice(from..end, end - from);
    }

    /// The log wrapper's hover tracking (the pause-on-hover feature). Entering
    /// engages the pause when eligible; leaving resumes — back to the newest
    /// message if the view was still following the tail, staying put if the
    /// user scrolled up themselves in the meantime.
    pub(crate) fn live_title(&self, platform: bks_core::Platform, cx: &App) -> Option<String> {
        self.channel
            .read(cx)
            .live_status
            .get(&platform)
            .map(|info| info.title.clone())
    }

    fn set_log_hovered(&mut self, hovered: bool, cx: &mut Context<Self>) {
        if self.log_hovered == hovered {
            return;
        }
        self.log_hovered = hovered;
        if hovered {
            self.maybe_pause_log(cx);
        } else if self.log_paused {
            self.unpause_log(cx);
        }
    }

    /// Engages hover-pause when the setting is on, the pointer is over the log,
    /// and the view is following the tail (a scrolled-up view doesn't move on
    /// appends, so there's nothing to pause). A no-op otherwise; called on
    /// hover-enter and again per appended row, so scrolling back to the bottom
    /// mid-hover pauses too.
    fn maybe_pause_log(&mut self, cx: &mut Context<Self>) {
        if !self.log_paused
            && self.log_hovered
            && crate::settings::pause_chat_on_hover()
            && self.list_state.is_following_tail()
        {
            self.log_paused = true;
            self.refresh_log(cx); // show the "paused" pill
            cx.notify();
        }
    }

    /// Ends hover-pause: splices the withheld tail into the list (the follow
    /// mode does the rest — still tail-following snaps to the newest row, a
    /// mid-pause manual scroll keeps its place), or applies a deferred
    /// ignore-filter change.
    fn unpause_log(&mut self, cx: &mut Context<Self>) {
        self.log_paused = false;
        let len = self.channel.read(cx).len();
        if self.paused_needs_reset {
            self.paused_needs_reset = false;
            self.resync_log_to_model(cx);
        } else {
            let shown = self.list_state.item_count();
            if len > shown {
                self.list_state.splice(shown..shown, len - shown);
                // The frozen last row may have drawn the trailing new-day band
                // — re-measure it now that rows follow it.
                if shown > 0 {
                    self.list_state.splice(shown - 1..shown, 1);
                }
            } else if len < shown {
                // Shouldn't happen (trims apply while paused) — resync anyway.
                self.resync_log_to_model(cx);
            }
        }
        self.refresh_log(cx);
        cx.notify();
    }

    /// Applies a new chat font size (called when the preference changes). Row
    /// heights change, so the list must re-measure (`reset` keeps the count).
    pub(crate) fn set_font_size(&mut self, font_size: f32, cx: &mut Context<Self>) {
        self.font_size = font_size;
        self.remeasure(cx);
    }

    pub(crate) fn refresh_panel_styles(&self, cx: &mut Context<Self>) {
        if let Some(viewers) = self
            .viewer_list_view
            .as_ref()
            .and_then(gpui::WeakEntity::upgrade)
        {
            viewers.update(cx, |view, cx| {
                view.list.remeasure();
                cx.notify();
            });
        }
        if let Some(card) = self
            .usercard_view
            .as_ref()
            .and_then(gpui::WeakEntity::upgrade)
        {
            card.update(cx, |card, cx| card.refresh(self.font_size, cx));
        }
        self.update_search_options(false, cx);
    }

    /// Re-measures every row after a preference changes its layout.
    pub(crate) fn remeasure(&mut self, cx: &mut Context<Self>) {
        self.refresh_panel_styles(cx);
        // The reset below syncs any hover-pause-withheld tail in, so clear
        // hover-pause state to stay consistent with the now-unfrozen list.
        self.log_paused = false;
        self.paused_needs_reset = false;
        self.resync_log_to_model(cx);
        self.events_list_state.reset(self.events_shown.len());
        self.mentions_panel.invalidate();
        self.mentions_list_state.reset(0);
        self.mentions_feed.remeasure();
        if let Some(card) = self
            .usercard_view
            .as_ref()
            .and_then(gpui::WeakEntity::upgrade)
        {
            card.update(cx, |_, cx| cx.notify());
        }
        self.update_search_options(true, cx);
        self.refresh_log(cx);
        cx.notify();
    }

    /// Ends hover-pause immediately if the user turned off pause-on-hover in
    /// Settings while a view was paused.
    pub(crate) fn on_pause_setting_changed(&mut self, cx: &mut Context<Self>) {
        if self.log_paused && !crate::settings::pause_chat_on_hover() {
            self.unpause_log(cx);
        }
    }

    /// Updates the events panel's filters (kind checklist, "events only",
    /// hide-sub-messages, gift collapsing) live.
    pub(crate) fn set_events_filter(
        &mut self,
        kinds: tabs::EventFilter,
        events_only: bool,
        hide_sub_messages: bool,
        collapse_gift_subs: bool,
        cx: &mut Context<Self>,
    ) {
        self.config.event_kinds = kinds;
        self.config.events_only = events_only;
        self.config.hide_sub_messages = hide_sub_messages;
        self.config.collapse_gift_subs = collapse_gift_subs;
        self.rebuild_events_shown(cx);
        // "Events only" adds/removes rows from the main log: re-measure.
        self.layout_changed(cx);
    }

    /// Replaces which event kinds play the alert ping (bell toggles in the
    /// events-panel settings). Arrival-time only — nothing rendered changes.
    pub(crate) fn set_event_sounds(&mut self, sounds: tabs::EventSounds) {
        self.config.event_sounds = sounds;
    }

    /// Toggles whether test donations appear in this tab's Events panel and log.
    pub(crate) fn set_show_test_donations(&mut self, show: bool, cx: &mut Context<Self>) {
        self.config.show_test_donations = show;
        self.rebuild_events_shown(cx);
        self.layout_changed(cx);
    }

    /// Live Streamlabs / StreamElements connection status for this tab's channel.
    pub(crate) fn donation_status(&self, cx: &gpui::App) -> crate::donations::DonationStatus {
        self.channel.read(cx).donation_status.clone()
    }

    /// Hot-reloads donation tokens on this tab's shared channel model.
    pub(crate) fn set_donation_tokens(
        &mut self,
        tokens: crate::donations::DonationTokens,
        cx: &mut Context<Self>,
    ) {
        self.channel
            .update(cx, |model, cx| model.set_donation_tokens(tokens, cx));
    }

    /// Fires a local test donation preview into this tab's Events panel.
    pub(crate) fn send_test_donation(
        &self,
        provider: bks_platform::DonationProvider,
        cx: &gpui::App,
    ) {
        self.channel.read(cx).send_test_donation(provider);
    }

    /// Jumps the log to a message by identity (a clicked mention row): scroll it
    /// into view (centered), then flash it briefly so the eye can find it. When
    /// the message has aged out of the ring buffer, shows a transient "no longer
    /// in chat history" note instead and leaves the log where it is. The tab is
    /// already active (the app selects it before calling this).
    pub(crate) fn jump_to_message(
        &mut self,
        platform: bks_core::Platform,
        msg_id: &str,
        cx: &mut Context<Self>,
    ) {
        // The index below comes from the full model, but a hover-paused list
        // only holds `rows[0..item_count]` — a search/mention click on a
        // withheld message would reveal an index the frozen list doesn't
        // have. Normally the pointer already left the log (which unpauses);
        // this flushes any pause that survived.
        if self.log_paused {
            self.unpause_log(cx);
        }
        let index = self.channel.read(cx).rows.iter().position(|row| {
            matches!(row, Row::Message { msg, .. } if msg.platform == platform && msg.id == msg_id)
        });
        match index {
            Some(ix) => {
                // The log lives in `FollowMode::Tail`: while it's actively
                // following, every layout forces the scroll to the end, which
                // would immediately undo the reveal below. A negative `scroll_by`
                // disengages tail-follow (like a user wheel-up) *without* leaving
                // Tail mode — so it still re-engages when scrolled back to the
                // bottom and the "Jump to latest" pill appears. Then reveal the
                // row centered so surrounding context is visible.
                if self.list_state.is_following_tail() {
                    self.list_state.scroll_by(px(-1.));
                }
                // The pinned-message cards float over the log's top edge, so a
                // reveal must keep the target below them. Two occlusion cases:
                // a target at/above the current scroll top gets revealed flush
                // with the viewport's top (note it before revealing — the
                // target is usually unmeasured then, so its bounds are
                // unknowable); a target already on-screen inside the covered
                // strip isn't moved by the reveal at all, but being on-screen
                // it has measured bounds (reflecting the just-set scroll) to
                // compute the exact shortfall from. Clamped at the buffer top —
                // best effort there, like the web clients.
                let lands_at_top = ix <= self.list_state.logical_scroll_top().item_ix;
                self.list_state.scroll_to_reveal_item(ix);
                let pin_headroom = self.pin_overlay_height.get();
                if pin_headroom > px(0.) {
                    if lands_at_top {
                        self.list_state.scroll_by(-pin_headroom - px(4.));
                    } else if let Some(bounds) = self.list_state.bounds_for_item(ix) {
                        let covered =
                            self.list_state.viewport_bounds().top() + pin_headroom + px(4.)
                                - bounds.top();
                        if covered > px(0.) {
                            self.list_state.scroll_by(-covered);
                        }
                    }
                }
                self.flash = Some(FlashTarget {
                    platform,
                    msg_id: msg_id.to_string(),
                    started_at: std::time::Instant::now(),
                });
                self.jump_note = None;
                self.schedule_flash_tick(cx);
                self.refresh_log(cx);
                cx.notify();
            }
            None => {
                self.jump_note = Some((
                    SharedString::from("That message is no longer in chat history"),
                    std::time::Instant::now(),
                ));
                self.schedule_flash_tick(cx);
                cx.notify();
            }
        }
    }

    /// The current flash strength for a message row, if it's the flashed target
    /// and still fading; `None` otherwise. Read by the log render to tint the row.
    pub(crate) fn flash_strength_for(
        &self,
        platform: bks_core::Platform,
        msg_id: &str,
    ) -> Option<f32> {
        let flash = self.flash.as_ref()?;
        if flash.platform != platform || flash.msg_id != msg_id {
            return None;
        }
        flash.strength()
    }

    pub(crate) fn jump_note(&self) -> Option<SharedString> {
        let (text, at) = self.jump_note.as_ref()?;
        (at.elapsed() < JUMP_NOTE_DURATION).then(|| text.clone())
    }

    /// Schedules a repaint tick while a flash fade or jump note is active —
    /// coalesced to one pending timer per view (like the viewer anim), clearing
    /// the target/note once it has fully faded.
    fn schedule_flash_tick(&mut self, cx: &mut Context<Self>) {
        if self.flash_tick_pending {
            return;
        }
        self.flash_tick_pending = true;
        cx.spawn(async move |view, cx| {
            cx.background_executor().timer(FLASH_TICK).await;
            let _ = view.update(cx, |view, cx| {
                view.flash_tick_pending = false;
                let flash_done = view.flash.as_ref().is_none_or(|f| f.strength().is_none());
                if flash_done {
                    view.flash = None;
                }
                let note_done = view
                    .jump_note
                    .as_ref()
                    .is_none_or(|(_, at)| at.elapsed() >= JUMP_NOTE_DURATION);
                if note_done {
                    view.jump_note = None;
                }
                // Re-arm while anything is still animating; otherwise let it settle.
                if !flash_done || !note_done {
                    view.schedule_flash_tick(cx);
                }
                view.refresh_log(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Forgets all resolved cosmetics on the shared channel (7TV-cosmetics toggle
    /// switched off) so the change shows immediately.
    pub(crate) fn clear_cosmetics(&mut self, cx: &mut Context<Self>) {
        self.channel.update(cx, |m, cx| m.clear_cosmetics(cx));
    }

    /// The held AutoMod row's Allow/Deny click: forward to Helix. The result
    /// comes back as an EventSub update, which resolves the row in place.
    pub(crate) fn automod_action(&mut self, message_id: String, allow: bool) {
        self.controller.automod_twitch(message_id, allow);
    }

    /// Opens (or replaces) the usercard for the chatter who authored message
    /// `msg_id`, then kicks off the async account-stats fetch (Twitch only). The
    /// clicked name passes only the message id; the chatter's identity is read
    /// from that message here (no need to clone it onto every row's click).
    pub(crate) fn open_usercard(
        &mut self,
        platform: bks_core::Platform,
        msg_id: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(msg) = self.message_by_id(platform, msg_id, cx) else {
            return; // Message scrolled out of the buffer before the click landed.
        };
        let mut card = usercard::UserCard::new(
            msg.author.login.clone(),
            msg.author.display_name.clone(),
            msg.author.user_id.clone(),
            msg.platform,
            msg.author.color.map(bks_core::Color::to_u32),
        );
        // A relayed shared-chat message carries the chatter's roles in the
        // *source* channel, not this one.
        if msg.source.is_none() {
            card.set_roles(&msg);
        }
        self.show_usercard(card, cx);
    }

    /// Shows `card` in the usercard window (shared by name clicks in chat and
    /// the viewer list) and starts the async account-stats fetch for it.
    fn show_usercard(&mut self, card: usercard::UserCard, cx: &mut Context<Self>) {
        if let Some((handle, view)) = self.usercard_window.zip(
            self.usercard_view
                .as_ref()
                .and_then(gpui::WeakEntity::upgrade),
        ) && child_window::focus_existing(
            handle,
            Some(&format!("{}'s Usercard", card.display_name)),
            cx,
        ) {
            let channel = self.channel.clone();
            let font_size = self.font_size;
            let _ = handle.update(cx, |_, window, cx| {
                view.update(cx, |view, cx| {
                    view.bind_channel(channel, font_size, cx);
                    view.set_card(card, window, cx);
                });
            });
            return;
        }
        if self.usercard_opening {
            self.pending_usercard = Some(card);
            return;
        }
        self.usercard_opening = true;
        self.pending_usercard = None;
        let view = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            card::open(view, card, cx).await;
        })
        .detach();
    }
}

impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // A tab with no channel set: prompt to configure it instead of an empty log.
        if !self.config.has_channel() {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .bg(cx.theme().background)
                .text_color(cx.theme().muted_foreground)
                .child(SharedString::from("This tab has no channel set."))
                .child(
                    Button::new("choose-channels")
                        .primary()
                        .label("Choose channels")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(SettingsRequested))),
                );
        }

        // Keep the input's placeholder naming where a message will go ("Send a
        // message to Twitch + Kick"), guarded so the (notifying) setter only
        // runs on a real change (send-target cycle, login flip).
        let placeholder = self.composer_placeholder();
        if placeholder != self.input_placeholder {
            self.input_placeholder = placeholder.clone();
            self.input.update(cx, |state, cx| {
                state.set_placeholder(placeholder, window, cx)
            });
        }

        let emote_popup_overlay = self.render_emote_popup(window, cx);
        let link_preview_overlay = self.render_link_preview(window, cx);
        let thread_panel_overlay = self.render_thread_panel(window, cx);
        let row_menu_overlay = self.render_row_menu(window, cx);

        let layout_grid = self.render_layout_grid(cx);

        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            // Ctrl+F opens this tab's chat-search window, via two routes.
            // With focus in the composer, the kit Input binds ctrl-f/cmd-f to
            // its `Search` action and its handler *consumes* it even for a
            // non-searchable single-line input (the early return doesn't
            // propagate), so — like the popup keys — a capture-phase listener
            // on this ancestor takes it before the input can (actions dispatch
            // before raw KeyDown listeners, so an `on_key_down` never fires
            // there).
            .capture_action(
                cx.listener(|this, _: &gpui_component::input::Search, _window, cx| {
                    this.open_search(cx);
                    cx.stop_propagation();
                }),
            )
            // With focus anywhere else (the log, ...) no input context is on
            // the focus path, the action binding doesn't apply, and the raw
            // keystroke reaches this bubble listener instead.
            .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, _window, cx| {
                let ks = &ev.keystroke;
                // Bare Ctrl/Cmd+F only — Ctrl+Shift/Alt+F are other chords
                // and must not be swallowed.
                if ks.key == "f"
                    && (ks.modifiers.control || ks.modifiers.platform)
                    && !ks.modifiers.shift
                    && !ks.modifiers.alt
                {
                    this.open_search(cx);
                    cx.stop_propagation();
                }
            }))
            // Live viewer-count status bar above the panels; pinned messages
            // float *inside* the chat log (see `render_pin_overlay`) and the
            // composer sits inside the chat panel (see `render_composer`).
            .children(self.render_status_bar(cx))
            .children(self.render_activity_strip(cx))
            .child(layout_grid)
            .children(emote_popup_overlay)
            // Always-on probe keeps the preview offset warm so the first tooltip
            // paints in the right place (no one-frame flash); the card overlay
            // only renders when a preview is showing.
            .child(self.link_preview_probe())
            .children(link_preview_overlay)
            .children(thread_panel_overlay)
            .children(row_menu_overlay)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bks_core::{Author, Message, Platform};
    use chrono::{TimeZone, Utc};
    use std::collections::VecDeque;

    fn msg_row(secs: i64, historical: bool) -> Row {
        let ts = Utc.timestamp_opt(secs, 0).unwrap();
        Row::Message {
            msg: std::sync::Arc::new(Message {
                id: format!("m{secs}"),
                platform: Platform::Twitch,
                channel: "c".into(),
                timestamp: ts,
                author: Author {
                    login: "u".into(),
                    display_name: "U".into(),
                    color: None,
                    badges: Vec::new(),
                    user_id: String::new(),
                },
                elements: Vec::new(),
                raw_text: String::new(),
                reply: None,
                first_message: false,
                highlighted: false,
                historical,
                is_action: false,
                returning_chatter: false,
                effect: None,
                reward_id: None,
                source: None,
            }),
            historical,
        }
    }

    /// Simulates `insert_message`'s placement using the same free function, to
    /// assert two history bursts interleave by timestamp and stay ahead of live.
    fn insert(rows: &mut VecDeque<Row>, secs: i64, historical: bool) {
        let ts = Utc.timestamp_opt(secs, 0).unwrap();
        if !historical {
            rows.push_back(msg_row(secs, false));
            return;
        }
        match history_insert_index(rows.iter(), ts) {
            Some(i) => rows.insert(i, msg_row(secs, true)),
            None => rows.push_back(msg_row(secs, true)),
        }
    }

    fn timestamps(rows: &VecDeque<Row>) -> Vec<i64> {
        rows.iter()
            .map(|r| match r {
                Row::Message { msg, .. } => msg.timestamp.timestamp(),
                _ => -1,
            })
            .collect()
    }

    #[test]
    fn two_history_bursts_interleave_by_timestamp() {
        let mut rows = VecDeque::new();
        // Twitch burst (oldest-first), then Kick burst (oldest-first).
        for s in [10, 30, 50] {
            insert(&mut rows, s, true);
        }
        for s in [20, 40, 60] {
            insert(&mut rows, s, true);
        }
        assert_eq!(timestamps(&rows), vec![10, 20, 30, 40, 50, 60]);
    }

    #[test]
    fn history_stays_ahead_of_live() {
        let mut rows = VecDeque::new();
        insert(&mut rows, 100, false); // a live message arrived first
        insert(&mut rows, 50, true); // late history backfill
        insert(&mut rows, 30, true);
        // History sorts among itself and sits before the live message.
        assert_eq!(timestamps(&rows), vec![30, 50, 100]);
    }

    fn event_row(secs: i64, historical: bool) -> Row {
        Row::Event {
            platform: Platform::Twitch,
            kind: bks_platform::EventKind::Sub,
            text: format!("e{secs}"),
            timestamp: Utc.timestamp_opt(secs, 0).unwrap(),
            message: None,
            accent: None,
            actor: None,
            source: None,
            donation: None,
            historical,
        }
    }

    #[test]
    fn historical_events_interleave_with_history_messages() {
        // A replayed sub (USERNOTICE from the backlog) sorts among historical
        // chat by timestamp — both as an insertion anchor and when placed.
        let mut rows = VecDeque::new();
        for s in [10, 30, 50] {
            insert(&mut rows, s, true);
        }
        let ev_ts = Utc.timestamp_opt(20, 0).unwrap();
        match history_insert_index(rows.iter(), ev_ts) {
            Some(i) => rows.insert(i, event_row(20, true)),
            None => rows.push_back(event_row(20, true)),
        }
        // A later history message from the other platform sorts *past* the
        // historical event (the event anchors the scan like a message).
        insert(&mut rows, 25, true);
        let kinds: Vec<i64> = rows
            .iter()
            .map(|r| match r {
                Row::Message { msg, .. } => msg.timestamp.timestamp(),
                Row::Event { timestamp, .. } => timestamp.timestamp(),
                _ => -1,
            })
            .collect();
        assert_eq!(kinds, vec![10, 20, 25, 30, 50]);
    }

    #[test]
    fn live_events_are_never_an_insertion_anchor() {
        // A live event (pushed at the end) behaves like a live message: history
        // inserts ahead of it, never after.
        let mut rows = VecDeque::new();
        rows.push_back(event_row(100, false));
        insert(&mut rows, 50, true);
        match rows.front() {
            Some(Row::Message { msg, .. }) => assert_eq!(msg.timestamp.timestamp(), 50),
            _ => panic!("history should sort ahead of a live event"),
        }
    }

    #[test]
    fn flash_strength_starts_full_and_fades_to_none() {
        // Fresh: near full strength.
        let fresh = FlashTarget {
            platform: Platform::Twitch,
            msg_id: "m".into(),
            started_at: std::time::Instant::now(),
        };
        let s = fresh.strength().expect("just started, still fading");
        assert!(s > 0.9, "a fresh flash should be near full, got {s}");

        // Past the fade window: gone (so the caller drops it).
        let old = FlashTarget {
            platform: Platform::Twitch,
            msg_id: "m".into(),
            started_at: std::time::Instant::now()
                - FLASH_DURATION
                - std::time::Duration::from_secs(1),
        };
        assert!(old.strength().is_none(), "a faded flash should report None");
    }

    #[test]
    fn word_start_finds_the_word_at_the_cursor() {
        assert_eq!(word_start("hello world", 11), 6);
        assert_eq!(word_start("hello world", 5), 0);
        assert_eq!(word_start("", 0), 0);
        assert_eq!(word_start("word", 4), 0);
        assert_eq!(word_start("a  b", 4), 3);
        // Multi-byte whitespace (a pasted no-break space): the offset must land
        // on a char boundary — `rfind + 1` sat mid-char and paniced the callers.
        let text = "foo\u{00A0}bar";
        let start = word_start(text, text.len());
        assert!(text.is_char_boundary(start));
        assert_eq!(&text[start..], "bar");
    }

    #[test]
    fn replace_word_splices_with_trailing_space() {
        // Replaces the word at `start`, keeps the suffix, one space between.
        assert_eq!(replace_word("hi ka tail", 3, "Kappa"), "hi Kappa tail");
        // At the end of the text: candidate + trailing space.
        assert_eq!(replace_word("hi ka", 3, "Kappa"), "hi Kappa ");
        // Existing spaces after the word collapse to the single inserted one.
        assert_eq!(replace_word("ka   x", 0, "Kappa"), "Kappa x");
    }

    #[test]
    fn starts_with_ci_matches_case_insensitively() {
        assert!(starts_with_ci("KappaPride", "kappa"));
        assert!(starts_with_ci("kappa", "KAPPA".to_lowercase().as_str()));
        assert!(starts_with_ci("Kappa", "")); // empty stem matches everything
        assert!(!starts_with_ci("Kap", "kappa")); // stem longer than name
        assert!(!starts_with_ci("PogChamp", "kappa"));
        // Non-ASCII lowercasing still matches.
        assert!(starts_with_ci("Ördög", "ördög"));
        // Greek final sigma: str::to_lowercase turns a trailing Σ into ς, the
        // per-char fold into σ — both must match either stem form.
        assert_eq!("ΝΙΚΟΣ".to_lowercase(), "νικος"); // trailing final sigma ς
        assert!(starts_with_ci("ΝΙΚΟΣ", &"ΝΙΚΟΣ".to_lowercase()));
        assert!(starts_with_ci("νικοσ", "νικος"));
        assert!(starts_with_ci("νικος", "νικοσ"));
    }

    #[test]
    fn live_messages_append_in_order() {
        let mut rows = VecDeque::new();
        insert(&mut rows, 1, false);
        insert(&mut rows, 2, false);
        insert(&mut rows, 3, false);
        assert_eq!(timestamps(&rows), vec![1, 2, 3]);
    }

    #[test]
    fn eased_count_interpolates_both_directions() {
        assert_eq!(eased_count(100, 200, 0.0), 100);
        assert_eq!(eased_count(100, 200, 1.0), 200);
        assert_eq!(eased_count(200, 100, 1.0), 100);
        let mid_up = eased_count(100, 200, 0.5);
        assert!(mid_up > 100 && mid_up < 200);
        let mid_down = eased_count(200, 100, 0.5);
        assert!(mid_down > 100 && mid_down < 200);
        // Out-of-range progress clamps to the endpoints.
        assert_eq!(eased_count(100, 200, 1.5), 200);
        assert_eq!(eased_count(100, 200, -0.5), 100);
        // A same-value "animation" holds steady.
        assert_eq!(eased_count(42, 42, 0.3), 42);
    }

    #[test]
    fn settled_viewer_anim_is_done_immediately() {
        let now = std::time::Instant::now();
        // A first/settled count (from == to) must not hold repaint ticks open.
        let settled = ViewerAnim {
            from: 42,
            to: 42,
            started: now,
        };
        assert!(settled.done(now));
        let rolling = ViewerAnim {
            from: 100,
            to: 200,
            started: now,
        };
        assert!(!rolling.done(now));
        assert!(rolling.done(now + VIEWER_ANIM_DURATION));
    }
}
