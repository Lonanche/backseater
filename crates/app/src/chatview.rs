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
    App, Context, Entity, FollowMode, ListAlignment, ListState, MouseButton, Pixels, SharedString,
    Window, div, px,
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
use picker::{PickerCellCache, PickerRow};

use types::*;
pub(crate) use types::{
    ActivateRequested, ActivePin, DonationRowDetails, DonationSettingsRequested,
    DonationStatusChanged, FlashTarget, LayoutChanged, LiveInfo, Row, SettingsRequested,
    TabActivity, TabFilters, TabWentLive, event_row_key, filtered_event_seqs, history_insert_index,
    message_row_key, row_key,
};

/// Per-chat-pane UI state (primary "Chat" or secondary "Chat 2").
pub(super) struct ChatPaneState {
    /// Virtualized list backing this pane's log: only on-screen rows are built
    /// per frame, kept in lockstep with the shared model's `rows` via
    /// [`ChannelEvent`] splices.
    pub(super) list_state: ListState,
    /// Drag-to-select state for this pane, shared into its selectable text tokens.
    pub(super) selection: selectable::Selection,
    /// Focus handle for this pane so Ctrl/Cmd+C reaches its copy handler.
    pub(super) focus: gpui::FocusHandle,
    /// Messages that arrived while this pane was scrolled up off the bottom.
    pub(super) unseen_messages: std::cell::Cell<usize>,
    /// Whether the pointer is over this pane's chat-log region.
    pub(super) hovered: bool,
    /// Hover-pause is engaged on this pane: appended rows are withheld from
    /// `list_state` until unpause.
    pub(super) paused: bool,
    /// A filter/ignore change while paused is applied when this pane resumes.
    pub(super) paused_needs_reset: bool,
    /// Message id currently showing its mod-button strip in "On hover" mode.
    pub(super) hover_strip_row: Option<String>,
    /// The model `rows_generation` this pane's `list_state` seed covered.
    pub(super) applied_rows_generation: u64,
    /// This pane's cached child log view.
    pub(in crate::chatview) log_view: Entity<LogView>,
}

impl ChatPaneState {
    fn new(
        pane: tabs::ChatPane,
        weak_self: gpui::WeakEntity<ChatView>,
        initial_len: usize,
        generation: u64,
        cx: &mut Context<ChatView>,
    ) -> Self {
        let list_state = ListState::new(0, ListAlignment::Bottom, px(400.));
        list_state.set_follow_mode(FollowMode::Tail);
        let log_view = cx.new(|_| LogView::new(weak_self, pane));
        {
            let weak = log_view.downgrade();
            list_state.set_scroll_handler(move |_ev, _window, cx| {
                let _ = weak.update(cx, |_, cx| cx.notify());
            });
        }
        list_state.reset(initial_len);
        Self {
            list_state,
            selection: selectable::Selection::new(),
            focus: cx.focus_handle(),
            unseen_messages: std::cell::Cell::new(0),
            hovered: false,
            paused: false,
            paused_needs_reset: false,
            hover_strip_row: None,
            applied_rows_generation: generation,
            log_view,
        }
    }
}

/// One tab's chat feed + input. Owns its connection via [`Controller`].
pub(crate) struct ChatView {
    /// The shared channel model: the canonical row
    /// buffer + connection + per-channel state, shared with every other view on
    /// the same channel. This view observes it and reconciles each pane's
    /// `list_state` from the model's granular row-change events.
    channel: Entity<crate::channel_store::ChannelModel>,
    /// This view's key into the shared-channel registry (its channel set).
    channel_key: crate::channel_store::ChannelKey,
    /// Subscription to the model's row-change events (reconciles `list_state`).
    _channel_sub: gpui::Subscription,
    /// App-wide login, kept so [`reconnect`](Self::reconnect) can open a fresh
    /// connection with the same session.
    session: Session,
    /// Per-pane log state (`[Primary, Split]`).
    panes: [ChatPaneState; 2],
    /// View-level replay guard for side effects (mentions, previews, unread
    /// activity) across `ChannelEvent` flushes; independent of per-pane filter resets.
    view_rows_generation: u64,
    input: Entity<InputState>,
    /// The last placeholder pushed onto the input ("Send a message to …"), so
    /// render only calls `set_placeholder` (which notifies) on a real change.
    input_placeholder: std::borrow::Cow<'static, str>,
    /// The shared connection handle (send/moderation), cloned from the model.
    controller: Controller,
    config: TabConfig,
    /// Chat font size in px (shared app preference, pushed in on change).
    font_size: f32,
    /// Shared per-tab filters (`MentionMatcher`, `IgnoreList`, `SuppressList`)
    /// bundled behind an `Arc` so `ChatView`, `SearchView`, and the mentions
    /// panel share one copy and one canonical ignore + Twitch-block check.
    pub(super) filters: std::sync::Arc<TabFilters>,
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
    /// Monotonically incremented whenever `filters` changes so `LogView`'s
    /// per-row filter cache invalidates cleanly.
    filter_generation: u64,
    /// Pins the user dismissed with the banner's ✕, keyed by `(platform,
    /// message id)` — dismissing hides *that one pin* for this session; the next
    /// pinned message shows again.
    dismissed_pins: std::collections::HashSet<(bks_core::Platform, String)>,
    /// Mass-gift summary rows (by event seq) the user expanded in the events
    /// panel to see the recipient list. Session-only, per view.
    expanded_gifts: std::collections::HashSet<u64>,
    /// Cached joined recipient strings for expanded mass-gift summary rows
    /// (keyed by summary event seq), invalidated when new children arrive,
    /// events trim/group, or collapse settings change.
    expanded_gift_names: std::cell::RefCell<HashMap<u64, String>>,
    /// Per-platform status-bar viewer-count animation: when a fresh count lands,
    /// the shown number counts up/down to it (Twitch-style) instead of snapping.
    /// Presentation-only, so it lives on the view (popouts animate their own).
    viewer_anims: HashMap<bks_core::Platform, ViewerAnim>,
    /// A viewer-anim repaint tick is already scheduled (one timer per view at a
    /// time, like the animated-emote wakeup coalescing).
    viewer_anim_tick_pending: bool,
    usercard: child_window::ChildWindowSlot<card::UserCardView, usercard::UserCard>,
    viewer_list: child_window::ChildWindowSlot<viewers::ViewerListView>,
    search: child_window::ChildWindowSlot<search_view::SearchView>,
    stream_tools: child_window::ChildWindowSlot<stream_tools::StreamToolsView>,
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
    /// The rendered height of the pinned-message cards floating over the log's
    /// top edge (0 when none show), canvas-measured each frame. A mention/search
    /// jump that reveals a row at the viewport's top scrolls this much further
    /// so the row isn't hidden under the cards.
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
    /// Whether an active or recent divider drag mutated layout shares that have
    /// not yet been emitted via [`LayoutChanged`].
    layout_drag_dirty: bool,
    /// Debounced [`LayoutChanged`] emitter for divider drags (cancelled and
    /// flushed immediately on drag-end, or fires after a short pause if the
    /// pointer releases outside the window).
    layout_drag_emit: Option<gpui::Task<()>>,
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
    /// Bounded retry counter per [`ScrollTarget`] (`[Panel, ReplyChain]`) so
    /// [`open_at_bottom`](Self::open_at_bottom) cannot spin `cx.notify()` if a
    /// scroll container remains 0-height.
    scroll_to_newest_attempts: [u8; 2],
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
    /// Bounded LRU cache of lazily-created [`EmoteCell`] views, keyed by
    /// `(url, name)` so live renames or aliases sharing a CDN URL rebuild
    /// cleanly while off-screen emotes don't eagerly allocate entities.
    picker_cells: PickerCellCache,
    /// Active Tab-completion cycle for the input box, if any.
    completion: Option<Completion>,
    /// The input autocomplete popup, when the word at the cursor is an
    /// `@`-mention or a `:`-emote (see [`InputPopup`]).
    popup: Option<InputPopup>,
    /// The duration selected in the open pin-confirmation dialog (`None` =
    /// until the stream ends). Reset to the default on each dialog open.
    pin_duration_choice: Option<u32>,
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
    /// The right-click message menu, while open.
    row_menu: Option<RowMenu>,
    /// The open per-pane chat filter popover, if any.
    filter_popup: Option<FilterPopup>,
    /// Same replay guard for the events panel: the next event sequence number
    /// this view expects (its seed covered everything below).
    applied_event_seq: u64,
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
        // Seed active pane(s) to the model's current rows (an attach to an
        // already-live channel starts with a full buffer), then reconcile each
        // change onto each pane's OWN `list_state`.
        let initial_len = channel.read(cx).len();
        let view_rows_generation = channel.read(cx).rows_generation();
        let has_split = config.layout.contains(tabs::PanelKind::SplitChat);
        let weak_self = cx.entity().downgrade();
        let primary = ChatPaneState::new(
            tabs::ChatPane::Primary,
            weak_self.clone(),
            initial_len,
            view_rows_generation,
            cx,
        );
        let split = ChatPaneState::new(
            tabs::ChatPane::Split,
            weak_self,
            if has_split { initial_len } else { 0 },
            if has_split { view_rows_generation } else { 0 },
            cx,
        );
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

        // A closed (or rebuilt) tab takes its usercard + viewer-list + search +
        // stream-tools windows with it.
        cx.on_release(|this: &mut Self, cx: &mut App| {
            this.usercard.close(cx);
            this.viewer_list.close(cx);
            this.search.close(cx);
            this.stream_tools.close(cx);
        })
        .detach();

        let mut this = Self {
            channel,
            channel_key,
            _channel_sub,
            session,
            panes: [primary, split],
            view_rows_generation,
            input,
            input_placeholder: std::borrow::Cow::Borrowed(""),
            controller,
            config,
            font_size,
            filters: std::sync::Arc::new(TabFilters::new(mentions, ignore, suppress)),
            tab_id,
            mention_store,
            pending_mentions: Vec::new(),
            _mention_sub,
            filter_generation: 0,
            dismissed_pins: std::collections::HashSet::new(),
            expanded_gifts: std::collections::HashSet::new(),
            expanded_gift_names: std::cell::RefCell::new(HashMap::new()),
            viewer_anims: HashMap::new(),
            viewer_anim_tick_pending: false,
            usercard: child_window::ChildWindowSlot::default(),
            viewer_list: child_window::ChildWindowSlot::default(),
            search: child_window::ChildWindowSlot::default(),
            stream_tools: child_window::ChildWindowSlot::default(),
            parent_window: window.window_handle(),
            emote_popup: None,
            link_preview: None,
            link_preview_gen: 0,
            pin_overlay_height: std::rc::Rc::new(std::cell::Cell::new(px(0.))),
            replying_to: None,
            thread_panel: None,
            thread_cache: std::cell::RefCell::new(None),
            mentions_panel: filtered::FilteredMessages::default(),
            layout_drag: None,
            layout_drag_dirty: false,
            layout_drag_emit: None,
            grid_bounds: std::rc::Rc::new(std::cell::Cell::new(gpui::Bounds::default())),
            events_list_state,
            events_shown,
            mentions_list_state: crate::mentions::list_state(),
            mentions_feed: crate::mentions::FeedList::default(),
            pending_row_changes: Vec::new(),
            thread_scroll: gpui::ScrollHandle::new(),
            reply_chain_scroll: gpui::ScrollHandle::new(),
            scroll_to_newest: ScrollToNewest::default(),
            scroll_to_newest_attempts: [0, 0],
            picker_open: false,
            #[cfg(test)]
            picker_refresh_count: 0,
            picker_tab,
            picker_search,
            picker_list_state,
            picker_rows: Vec::new(),
            picker_cells: PickerCellCache::default(),
            completion: None,
            popup: None,
            pin_duration_choice: Some(controller::Controller::PIN_DURATION_SECS),
            flash: None,
            flash_tick_pending: false,
            jump_note: None,
            row_menu: None,
            filter_popup: None,
            applied_event_seq,
            sent_history: Vec::new(),
            history_index: None,
            history_draft: String::new(),
            history_setting: false,
            image_cache,
            expanded_activity: None,
            dismissed_activities: HashMap::new(),
            seen_activity_ids: HashMap::new(),
            activity_timer_pending: false,
            _input_sub,
            _picker_search_sub,
        };
        // Fetch the personal Twitch emote set right away (saved logins load
        // before tabs are built) so autocomplete has cross-channel sub emotes
        // from the start, not on the first `:`/picker open.
        this.ensure_personal_emotes(cx);
        this.init_activity_state(false, cx);
        this.sync_viewer_anims(cx);
        this
    }

    pub(super) fn pane(&self, pane: tabs::ChatPane) -> &ChatPaneState {
        &self.panes[pane.index()]
    }

    pub(super) fn pane_mut(&mut self, pane: tabs::ChatPane) -> &mut ChatPaneState {
        &mut self.panes[pane.index()]
    }

    pub(crate) fn has_split_chat(&self) -> bool {
        self.config.layout.contains(tabs::PanelKind::SplitChat)
    }

    pub(super) fn active_panes(&self) -> &'static [tabs::ChatPane] {
        if self.has_split_chat() {
            &[tabs::ChatPane::Primary, tabs::ChatPane::Split]
        } else {
            &[tabs::ChatPane::Primary]
        }
    }

    pub(crate) fn chat_filter(&self, pane: tabs::ChatPane) -> bks_core::ChatFilter {
        self.config.chat_filter(pane)
    }

    pub(crate) fn set_chat_filter(
        &mut self,
        pane: tabs::ChatPane,
        filter: bks_core::ChatFilter,
        cx: &mut Context<Self>,
    ) {
        if self.config.chat_filter(pane) == filter {
            return;
        }
        *self.config.chat_filter_mut(pane) = filter;
        self.filter_generation = self.filter_generation.wrapping_add(1);
        if self.pane(pane).paused {
            self.pane_mut(pane).paused_needs_reset = true;
        } else if pane == tabs::ChatPane::Primary || self.has_split_chat() {
            self.resync_pane_to_model(pane, cx);
        }
        self.refresh_log_pane(pane, cx);
        cx.emit(LayoutChanged);
        cx.notify();
    }

    pub(crate) fn toggle_split_chat(&mut self, cx: &mut Context<Self>) {
        let next = !self.has_split_chat();
        self.config
            .layout
            .set_enabled(tabs::PanelKind::SplitChat, next);
        if !next {
            if self
                .filter_popup
                .as_ref()
                .is_some_and(|p| p.pane == tabs::ChatPane::Split)
            {
                self.filter_popup = None;
            }
            self.reset_inactive_split_pane();
        }
        self.layout_changed(cx);
    }

    pub(super) fn reset_inactive_split_pane(&mut self) {
        let split = &mut self.panes[tabs::ChatPane::Split.index()];
        split.paused = false;
        split.paused_needs_reset = false;
        split.hovered = false;
        split.hover_strip_row = None;
        split.unseen_messages.set(0);
        split.applied_rows_generation = 0;
        split.list_state.reset(0);
    }

    pub(super) fn author_extra_roles(msg: &Message) -> bks_core::AuthorRoles {
        if msg.platform == bks_core::Platform::YouTube
            && let Some(roles) = bks_youtube::author_roles(&msg.channel, &msg.author.user_id)
        {
            bks_core::AuthorRoles {
                broadcaster: roles.owner,
                moderator: roles.moderator,
                ..Default::default()
            }
        } else {
            bks_core::AuthorRoles::default()
        }
    }

    /// Handles a change to the shared channel model: reconcile each active
    /// pane's `list_state` with the model's `rows` (each structural edit
    /// mirrored so the virtualized log stays in lockstep), tail the aux panels,
    /// schedule pin expiry, and repaint. This replaces the old per-view drain
    /// loop — the model owns the connection now.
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
        // `view_rows_generation`). Skip them; advance the watermark otherwise.
        if let ChannelEvent::Appended { generation, .. }
        | ChannelEvent::Inserted { generation, .. }
        | ChannelEvent::RemovedFront { generation } = event
        {
            if *generation <= self.view_rows_generation {
                tracing::debug!(
                    "splice[{:?}]: replay-skip gen={generation} watermark={}",
                    cx.entity().entity_id(),
                    self.view_rows_generation
                );
                return;
            }
            self.view_rows_generation = *generation;
        }
        self.mentions_panel
            .apply(event, &self.mentions_list_state, |_, historical, msg| {
                !historical
                    && !msg.historical
                    && self.filters.is_mentioned(msg)
                    && !self.filters.is_hidden(msg)
            });
        match event {
            ChannelEvent::Appended {
                index,
                msg,
                historical,
                generation,
                ..
            } => {
                for &pane_kind in self.active_panes() {
                    if *generation <= self.pane(pane_kind).applied_rows_generation {
                        continue;
                    }
                    self.pane_mut(pane_kind).applied_rows_generation = *generation;
                    // Engage hover-pause lazily too (not just on hover-enter): the
                    // user may have scrolled back to the bottom while hovering.
                    self.maybe_pause_log(pane_kind, cx);
                    // While paused, appended rows are withheld from the list (the
                    // unpause splices the missing tail back in); the view keeps
                    // showing `rows[0..item_count]`, whose indices stay valid.
                    if !self.pane(pane_kind).paused {
                        let item_count = self.pane(pane_kind).list_state.item_count();
                        // Lockstep self-heal: an unpaused view mirrors
                        // `rows[0..len]`, so a genuine append always lands at the
                        // end — `index == item_count`. Any mismatch means the list
                        // drifted (phantom or missing items); resync wholesale
                        // instead of splicing relative to a wrong baseline.
                        if *index != item_count {
                            tracing::debug!(
                                "splice[{:?}:{pane_kind:?}]: resync — append idx={index} but count={item_count}",
                                cx.entity().entity_id(),
                            );
                            self.resync_pane_to_model(pane_kind, cx);
                        } else {
                            self.pane(pane_kind).list_state.splice(*index..*index, 1);
                            // If the previously-last row drew the trailing "new day
                            // started" band (a backlog older than the launch day),
                            // this append replaces it with a leading divider on the
                            // new row — re-measure the old last row so the band's
                            // height can't linger in the cache.
                            if *index > 0 {
                                let today = self.pane(pane_kind).log_view.read(cx).today;
                                let stale_band = self
                                    .channel
                                    .read(cx)
                                    .rows
                                    .iter()
                                    .take(*index)
                                    .rev()
                                    .find_map(log::row_date)
                                    .is_some_and(|d| d < today);
                                if stale_band {
                                    self.pane(pane_kind)
                                        .list_state
                                        .splice(*index - 1..*index, 1);
                                }
                            }
                        }
                    }
                    if let Some(m) = msg.as_deref()
                        && !*historical
                        && !self.pane(pane_kind).list_state.is_following_tail()
                        && !self.filters.is_hidden(m)
                        && self.config.chat_filter(pane_kind).matches_message(
                            m,
                            Self::author_extra_roles(m),
                            self.filters.is_mentioned(m),
                        )
                    {
                        let unseen = &self.pane(pane_kind).unseen_messages;
                        unseen.set(unseen.get() + 1);
                    }
                }
                // A new row may be a mention (for our terms) — flag the mentions
                // panel to tail + feed the all-tabs store.
                self.note_new_row(msg.as_ref(), *historical);
                if let Some(m) = msg.as_deref() {
                    self.arm_inline_preview(m, cx);
                }
                if msg.is_none()
                    && matches!(
                        self.channel.read(cx).rows.get(*index),
                        Some(Row::Live { .. })
                    )
                {
                    self.sync_viewer_anims(cx);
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
            ChannelEvent::Inserted {
                index,
                msg,
                generation,
                ..
            } => {
                // History backfill sorts into place. While paused, an insert
                // inside the frozen prefix must apply (it shifts the rows the
                // frozen indices map to); one landing past it belongs to the
                // withheld tail instead.
                for &pane_kind in self.active_panes() {
                    if *generation <= self.pane(pane_kind).applied_rows_generation {
                        continue;
                    }
                    self.pane_mut(pane_kind).applied_rows_generation = *generation;
                    let item_count = self.pane(pane_kind).list_state.item_count();
                    if !self.pane(pane_kind).paused || *index <= item_count {
                        let ix = (*index).min(item_count);
                        self.pane(pane_kind).list_state.splice(ix..ix, 1);
                        self.pane(pane_kind)
                            .selection
                            .on_insert_row(ix, crate::ORDINAL_STRIDE);
                        // The insert may hand a day-divider band over to (or
                        // introduce one under) the next *dated* row — which can sit
                        // past undated notice rows — so re-measure through it.
                        self.remeasure_through_next_dated_pane(pane_kind, ix + 1, cx);
                    }
                }
                self.note_new_row(msg.as_ref(), true);
                if let Some(m) = msg.as_deref() {
                    self.arm_inline_preview(m, cx);
                }
            }
            ChannelEvent::RemovedFront { generation } => {
                for &pane_kind in self.active_panes() {
                    if *generation <= self.pane(pane_kind).applied_rows_generation {
                        continue;
                    }
                    self.pane_mut(pane_kind).applied_rows_generation = *generation;
                    self.pane(pane_kind)
                        .selection
                        .on_remove_front(crate::ORDINAL_STRIDE);
                    let count = self.pane(pane_kind).list_state.item_count();
                    if self.pane(pane_kind).paused && count <= 1 {
                        // Every row that was visible when pause began has aged out
                        // of the ring buffer; re-snapshot at the current tail
                        // instead of letting the paused log drain to 0 blank rows.
                        self.pane_mut(pane_kind).paused_needs_reset = false;
                        self.resync_pane_to_model(pane_kind, cx);
                    } else if count > 0 {
                        // Applied even while paused: the frozen view tracks the shared
                        // buffer's front so `rows[ix]` lookups can't skew, and the
                        // trimmed rows are far above a bottom-anchored viewport.
                        self.pane(pane_kind).list_state.splice(0..1, 0);
                        // The trim may have removed the buffer's first dated row, so
                        // the *new* first dated row's divider status can flip —
                        // re-measure from the front through it (it can sit past
                        // undated notice rows).
                        self.remeasure_through_next_dated_pane(pane_kind, 0, cx);
                    }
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
                // A one-sub batch's recipient replaces its summary's text in the
                // panel (see `render_events_panel`), so re-measure that row.
                let (grouped_parent, single_gift_summary) = {
                    let channel = self.channel.read(cx);
                    let parent = channel.event_at(*seq).and_then(|ev| ev.group);
                    let single = parent.filter(|&g| {
                        channel
                            .event_at(g)
                            .is_some_and(|s| s.details.gift_count == Some(1))
                    });
                    (parent, single)
                };
                if let Some(parent_seq) = grouped_parent {
                    self.expanded_gift_names.borrow_mut().remove(&parent_seq);
                }
                if let Some(g) = single_gift_summary
                    && let Some(ix) = self.events_shown.iter().rposition(|&s| s == g)
                {
                    self.events_list_state.remeasure_items(ix..ix + 1);
                    cx.notify();
                }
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
                            let is_batch_child = ev.details.recipient.is_some()
                                && ev.details.gift_batch_id.is_some();
                            (
                                allow_test
                                    && self.config.event_sounds.enabled(ev.kind)
                                    && ev.group.is_none()
                                    && !is_batch_child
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
            ChannelEvent::EventsGrouped { seqs, .. } => {
                if !self.config.collapse_gift_subs || seqs.is_empty() {
                    return;
                }
                self.expanded_gift_names.borrow_mut().clear();
                // Remove retroactively-grouped child rows from `events_shown`
                // in reverse index order so earlier splice indices stay valid.
                let mut removed = false;
                for &seq in seqs.iter().rev() {
                    if let Some(ix) = self.events_shown.iter().rposition(|&s| s == seq) {
                        self.events_shown.remove(ix);
                        self.events_list_state.splice(ix..ix + 1, 0);
                        removed = true;
                    }
                }
                if removed {
                    cx.notify();
                }
            }
            ChannelEvent::EventsTrimmed => {
                let base = self.channel.read(cx).events_base;
                while self.events_shown.front().is_some_and(|&s| s < base) {
                    self.events_shown.pop_front();
                    self.events_list_state.splice(0..1, 0);
                }
                self.expanded_gifts.retain(|&seq| seq >= base);
                self.expanded_gift_names.borrow_mut().clear();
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
            // A viewer count or live-status moved: update animations + timer
            // here (never inside render) and repaint the status bar chrome
            // without touching the cached log.
            ChannelEvent::ViewersChanged | ChannelEvent::StatusChanged => {
                self.sync_viewer_anims(cx);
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
                self.sync_viewer_anims(cx);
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
            ChannelEvent::Struck { .. } => return,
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
                for &pane_kind in this.active_panes() {
                    let list_state = &this.pane(pane_kind).list_state;
                    let mut start = None;
                    let count = list_state.item_count().min(model.rows.len());
                    for (ix, row) in model.rows.iter().take(count).enumerate() {
                        if changes.iter().any(|change| change.matches(row)) {
                            start.get_or_insert(ix);
                        } else if let Some(first) = start.take() {
                            list_state.remeasure_items(first..ix);
                        }
                    }
                    if let Some(first) = start {
                        list_state.remeasure_items(first..count);
                    }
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
            || !self.filters.is_mentioned(msg)
            || self.filters.is_hidden(msg)
        {
            return;
        }
        let sound = self.filters.mention_sound(msg);
        self.pending_mentions
            .push((std::sync::Arc::clone(msg), sound));
    }

    /// The shared channel model backing this view.
    pub(crate) fn channel(&self) -> Entity<crate::channel_store::ChannelModel> {
        self.channel.clone()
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
        for pane in &mut self.panes {
            pane.paused = false;
            pane.paused_needs_reset = false;
        }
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
        self.expanded_gifts.clear();
        self.expanded_gift_names.borrow_mut().clear();
        self._channel_sub = cx.subscribe(&channel, Self::on_channel_event);
        self.channel_key = key;
        self.channel = channel;
        self.viewer_anims.clear();
        self.sync_viewer_anims(cx);
        self.init_activity_state(true, cx);
        if let Some(card) = self.usercard.view() {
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
            self.stream_tools.close(cx);
        } else if let Some(tools) = self.stream_tools.view() {
            let title = format!("Stream Tools - {}", self.config.twitch_channel);
            self.stream_tools.set_title(&title, cx);
            let channel_model = self.channel.clone();
            let controller = self.controller.clone();
            tools.update(cx, |view, cx| {
                view.reconnect(&self.config.twitch_channel, channel_model, controller, cx);
            });
        }
        if self.config.twitch_channel.is_empty() {
            self.viewer_list.close(cx);
        } else if let Some(viewers) = self.viewer_list.view() {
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
        std::sync::Arc::make_mut(&mut self.filters).mentions = mentions;
        self.filter_generation = self.filter_generation.wrapping_add(1);
        // The mentions panel's cached matches were computed with the old terms.
        self.mentions_panel.invalidate();
        self.mentions_list_state.reset(0);
        self.update_search_options(false, cx);
        for &pane_kind in self.active_panes() {
            if self.chat_filter(pane_kind).only_mentions {
                if self.pane(pane_kind).paused {
                    self.pane_mut(pane_kind).paused_needs_reset = true;
                } else {
                    self.resync_pane_to_model(pane_kind, cx);
                }
            }
            self.refresh_log_pane(pane_kind, cx);
        }
    }

    /// Updates the ignore list. The log filters every row against this at render
    /// (a match renders as a height-0 row), so a live change re-heights already-
    /// buffered rows (full ↔ 0) — the virtualized list must re-measure, or gpui
    /// reuses the stale cached heights and leaves phantom gaps where a row is now
    /// hidden. The caller still repaints the log afterward.
    pub(crate) fn set_ignore(&mut self, ignore: bks_core::IgnoreList, cx: &mut Context<Self>) {
        std::sync::Arc::make_mut(&mut self.filters).ignore = ignore;
        self.filter_generation = self.filter_generation.wrapping_add(1);
        // The search window's result membership is filtered by this list, but
        // An ignore edit changes membership independently of incoming rows.
        self.update_search_options(true, cx);
        // Reset unless paused: a paused view must not re-measure (that snaps the
        // frozen view to the live bottom) — unpause_log resets when it resumes.
        for &pane_kind in self.active_panes() {
            if self.pane(pane_kind).paused {
                self.pane_mut(pane_kind).paused_needs_reset = true;
            } else {
                self.resync_pane_to_model(pane_kind, cx);
            }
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
        std::sync::Arc::make_mut(&mut self.filters).suppress = suppress;
        self.filter_generation = self.filter_generation.wrapping_add(1);
        self.update_search_options(false, cx);
    }

    /// Atomically replaces all three per-tab filters (`mentions`, `ignore`,
    /// `suppress`) with one shared [`Arc<TabFilters>`], avoiding three separate
    /// updates + search refilters when refreshing popout mirrors.
    pub(crate) fn set_filters(
        &mut self,
        filters: std::sync::Arc<TabFilters>,
        cx: &mut Context<Self>,
    ) {
        self.filters = filters;
        self.filter_generation = self.filter_generation.wrapping_add(1);
        self.mentions_panel.invalidate();
        self.mentions_list_state.reset(0);
        self.update_search_options(true, cx);
        for &pane_kind in self.active_panes() {
            if self.pane(pane_kind).paused {
                self.pane_mut(pane_kind).paused_needs_reset = true;
            } else {
                self.resync_pane_to_model(pane_kind, cx);
            }
        }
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
    #[allow(dead_code)]
    pub(crate) fn live_status(&self, platform: bks_core::Platform, cx: &App) -> Option<LiveInfo> {
        self.channel.read(cx).live_status.get(&platform).cloned()
    }

    /// The latest concurrent viewer count for `platform` (status bar + tooltip),
    /// `None` until a count lands or while offline.
    #[allow(dead_code)]
    pub(crate) fn viewer_count(&self, platform: bks_core::Platform, cx: &App) -> Option<u64> {
        self.channel.read(cx).viewer_counts.get(&platform).copied()
    }

    /// Dirties the cached log child view so its rows re-render. Required after
    /// anything that changes what the log shows (new rows, fades, font size,
    /// palette, panel config) — a `.cached()` view reuses its old paint otherwise.
    pub(crate) fn refresh_log(&self, cx: &mut Context<Self>) {
        for &pane in self.active_panes() {
            self.refresh_log_pane(pane, cx);
        }
    }

    pub(super) fn refresh_log_pane(&self, pane: tabs::ChatPane, cx: &mut Context<Self>) {
        self.pane(pane).log_view.update(cx, |_, cx| cx.notify());
    }

    fn resync_pane_to_model(&mut self, pane: tabs::ChatPane, cx: &mut Context<Self>) {
        let model = self.channel.read(cx);
        let (len, generation) = (model.len(), model.rows_generation());
        self.pane(pane).list_state.reset(len);
        self.pane_mut(pane).applied_rows_generation = generation;
    }

    fn resync_log_to_model(&mut self, cx: &mut Context<Self>) {
        let generation = self.channel.read(cx).rows_generation();
        self.view_rows_generation = generation;
        for &pane in self.active_panes() {
            self.resync_pane_to_model(pane, cx);
        }
        if !self.has_split_chat() {
            self.reset_inactive_split_pane();
        }
    }

    fn remeasure_through_next_dated_pane(
        &mut self,
        pane: tabs::ChatPane,
        from: usize,
        cx: &mut Context<Self>,
    ) {
        let list_state = &self.pane(pane).list_state;
        let count = list_state.item_count();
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
        list_state.splice(from..end, end - from);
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

    pub(super) fn set_log_hovered(
        &mut self,
        pane: tabs::ChatPane,
        hovered: bool,
        cx: &mut Context<Self>,
    ) {
        if self.pane(pane).hovered == hovered {
            return;
        }
        self.pane_mut(pane).hovered = hovered;
        if hovered {
            self.maybe_pause_log(pane, cx);
        } else if self.pane(pane).paused {
            self.unpause_log(pane, cx);
        }
    }

    fn maybe_pause_log(&mut self, pane: tabs::ChatPane, cx: &mut Context<Self>) {
        let state = self.pane(pane);
        if !state.paused
            && state.hovered
            && crate::settings::pause_chat_on_hover()
            && state.list_state.is_following_tail()
        {
            self.pane_mut(pane).paused = true;
            self.refresh_log_pane(pane, cx);
            cx.notify();
        }
    }

    fn unpause_log(&mut self, pane: tabs::ChatPane, cx: &mut Context<Self>) {
        self.pane_mut(pane).paused = false;
        let len = self.channel.read(cx).len();
        if self.pane(pane).paused_needs_reset {
            self.pane_mut(pane).paused_needs_reset = false;
            self.resync_pane_to_model(pane, cx);
        } else {
            let shown = self.pane(pane).list_state.item_count();
            if len > shown {
                self.pane(pane).list_state.splice(shown..shown, len - shown);
                if shown > 0 {
                    self.pane(pane).list_state.splice(shown - 1..shown, 1);
                }
            } else if len < shown {
                self.resync_pane_to_model(pane, cx);
            }
        }
        self.refresh_log_pane(pane, cx);
        cx.emit(LayoutChanged);
        cx.notify();
    }

    /// Applies a new chat font size (called when the preference changes). Row
    /// heights change, so the list must re-measure (`reset` keeps the count).
    pub(crate) fn set_font_size(&mut self, font_size: f32, cx: &mut Context<Self>) {
        self.font_size = font_size;
        self.remeasure(cx);
    }

    pub(crate) fn refresh_panel_styles(&self, cx: &mut Context<Self>) {
        if let Some(viewers) = self.viewer_list.view() {
            viewers.update(cx, |view, cx| {
                view.list.remeasure();
                cx.notify();
            });
        }
        if let Some(card) = self.usercard.view() {
            card.update(cx, |card, cx| card.refresh(self.font_size, cx));
        }
        self.update_search_options(false, cx);
    }

    /// Lightweight re-measure for live divider drags: only re-measures active
    /// virtualized lists in place without resetting scroll/follow state,
    /// invalidating filtered caches, unpausing hover-paused panes, or touching
    /// child windows like Search/UserCard/ViewerList.
    pub(super) fn remeasure_panels_only(&self, cx: &mut Context<Self>) {
        for &pane in self.active_panes() {
            self.pane(pane).list_state.remeasure();
        }
        if self.config.layout.contains(tabs::PanelKind::Events) {
            self.events_list_state.remeasure();
        }
        if self.config.layout.contains(tabs::PanelKind::Mentions) {
            if self.config.mentions_all_tabs {
                self.mentions_feed.remeasure();
            } else {
                self.mentions_list_state.remeasure();
            }
        }
        self.refresh_log(cx);
        cx.notify();
    }

    /// Re-measures every row after a preference changes its layout.
    pub(crate) fn remeasure(&mut self, cx: &mut Context<Self>) {
        self.refresh_panel_styles(cx);
        // The reset below syncs any hover-pause-withheld tail in, so clear
        // hover-pause state to stay consistent with the now-unfrozen list.
        for pane in &mut self.panes {
            pane.paused = false;
            pane.paused_needs_reset = false;
        }
        self.resync_log_to_model(cx);
        self.events_list_state.reset(self.events_shown.len());
        self.mentions_panel.invalidate();
        self.mentions_list_state.reset(0);
        self.mentions_feed.remeasure();
        if let Some(card) = self.usercard.view() {
            card.update(cx, |_, cx| cx.notify());
        }
        self.refresh_log(cx);
        cx.notify();
    }

    /// Ends hover-pause immediately if the user turned off pause-on-hover in
    /// Settings while a view was paused.
    pub(crate) fn on_pause_setting_changed(&mut self, cx: &mut Context<Self>) {
        if crate::settings::pause_chat_on_hover() {
            return;
        }
        for &pane_kind in self.active_panes() {
            if self.pane(pane_kind).paused {
                self.unpause_log(pane_kind, cx);
            }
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
        self.expanded_gift_names.borrow_mut().clear();
        self.rebuild_events_shown(cx);
        // "Events only" adds/removes rows from the main log: re-measure.
        self.remeasure(cx);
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
        let found = self
            .channel
            .read(cx)
            .rows
            .iter()
            .enumerate()
            .find_map(|(ix, row)| match row {
                Row::Message { msg, .. } if msg.platform == platform && msg.id == msg_id => {
                    Some((ix, msg.clone()))
                }
                _ => None,
            });
        match found {
            Some((ix, msg)) => {
                let extra = Self::author_extra_roles(&msg);
                let mentioned = self.filters.is_mentioned(&msg);
                let target_pane = if !self.has_split_chat()
                    || self
                        .config
                        .chat_filter
                        .matches_message(&msg, extra, mentioned)
                {
                    tabs::ChatPane::Primary
                } else if self
                    .config
                    .split_chat_filter
                    .matches_message(&msg, extra, mentioned)
                {
                    tabs::ChatPane::Split
                } else {
                    tabs::ChatPane::Primary
                };
                if self.pane(target_pane).paused {
                    self.unpause_log(target_pane, cx);
                }
                let list_state = &self.pane(target_pane).list_state;
                if list_state.is_following_tail() {
                    list_state.scroll_by(px(-1.));
                }
                let lands_at_top = ix <= list_state.logical_scroll_top().item_ix;
                list_state.scroll_to_reveal_item(ix);
                let pin_headroom = if target_pane == tabs::ChatPane::Primary {
                    self.pin_overlay_height.get()
                } else {
                    px(0.)
                };
                if pin_headroom > px(0.) {
                    if lands_at_top {
                        list_state.scroll_by(-pin_headroom - px(4.));
                    } else if let Some(bounds) = list_state.bounds_for_item(ix) {
                        let covered = list_state.viewport_bounds().top() + pin_headroom + px(4.)
                            - bounds.top();
                        if covered > px(0.) {
                            list_state.scroll_by(-covered);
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
                self.refresh_log_pane(target_pane, cx);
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
        card::open_in_slot(self, card, cx);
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
        if placeholder.as_ref() != self.input_placeholder.as_ref() {
            let next: SharedString = match &placeholder {
                std::borrow::Cow::Borrowed(s) => SharedString::new_static(s),
                std::borrow::Cow::Owned(s) => SharedString::from(s.clone()),
            };
            self.input_placeholder = placeholder;
            self.input
                .update(cx, |state, cx| state.set_placeholder(next, window, cx));
        }

        let emote_popup_overlay = self.render_emote_popup(window, cx);
        let link_preview_overlay = self.render_link_preview(window, cx);
        let thread_panel_overlay = self.render_thread_panel(window, cx);
        let row_menu_overlay = self.render_row_menu(window, cx);
        let filter_popup_overlay = self.render_filter_popup(window, cx);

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
                if ks.key == "escape" && this.filter_popup.take().is_some() {
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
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
            .children(link_preview_overlay)
            .children(thread_panel_overlay)
            .children(row_menu_overlay)
            .children(filter_popup_overlay)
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

    #[test]
    fn tab_filters_checks_ignore_suppress_and_mentions() {
        let filters = TabFilters::new(
            bks_core::MentionMatcher::with_sound([("alice".into(), true), ("quiet".into(), false)]),
            bks_core::IgnoreList::new(["spam".into()]),
            bks_core::SuppressList::new(["whisper".into()]),
        );
        let mk = |text: &str| {
            let Row::Message { mut msg, .. } = msg_row(1, false) else {
                unreachable!();
            };
            std::sync::Arc::make_mut(&mut msg).raw_text = text.into();
            msg
        };
        assert!(filters.is_hidden(&mk("buy spam now")));
        assert!(!filters.is_hidden(&mk("hello alice")));
        assert!(filters.is_suppressed(&mk("soft whisper")));
        assert!(!filters.is_suppressed(&mk("normal line")));
        assert!(filters.is_mentioned(&mk("hey alice!")));
        assert!(filters.mention_sound(&mk("hey alice!")));
        assert!(filters.is_mentioned(&mk("stay quiet")));
        assert!(!filters.mention_sound(&mk("stay quiet")));
    }
}
