//! The emote picker: a searchable, virtualized grid of the tab's emotes with
//! per-platform tabs, plus the input-bar button that toggles it. A child module
//! of [`chatview`](super) (it works directly on [`ChatView`]'s picker fields);
//! everything here is picker-only — the chat log never calls in except to
//! render the panel/button and to re-filter when the emote sets change.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    App, Context, Entity, FontWeight, MouseButton, SharedString, WeakEntity, Window, div,
    image_cache, list, px,
};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{ActiveTheme, h_flex, v_flex};

use super::ChatView;
use crate::{PICKER_COLUMNS, PICKER_GRID_HEIGHT};

/// Grouped emote-picker state owned by [`ChatView`].
/// (`picker_open` remains directly on `ChatView` for sibling-module access.)
pub(super) struct PickerState {
    #[cfg(test)]
    pub(super) refresh_count: usize,
    /// Which platform's emotes the picker is currently showing (its tab).
    pub(super) tab: bks_core::Platform,
    /// Search box filtering the emote picker by name (substring, ci).
    pub(super) search: Entity<InputState>,
    /// Virtualizes the picker grid: one list item per row (a section header or
    /// a row of emotes), kept in lockstep with `rows`.
    pub(super) list_state: gpui::ListState,
    /// Display rows for the active tab: provider headers interleaved with rows
    /// of emotes after applying the search filter.
    pub(super) rows: Vec<PickerRow>,
    /// Bounded LRU cache of lazily-created [`EmoteCell`] views keyed by `(url, name)`.
    pub(super) cells: PickerCellCache,
    _search_sub: gpui::Subscription,
}

impl PickerState {
    pub(super) fn new(
        config: &crate::tabs::TabConfig,
        window: &mut Window,
        cx: &mut Context<ChatView>,
    ) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search emotes…"));
        let _search_sub = cx.subscribe_in(&search, window, ChatView::on_picker_search_event);
        // Small overdraw on purpose: overdrawn rows are laid out + painted (just
        // clipped), so their emotes animate invisibly — a big overdraw nearly
        // doubles how many cells tick while the picker is open.
        let list_state = gpui::ListState::new(0, gpui::ListAlignment::Top, px(40.));
        // Default the picker to the platform this tab actually has.
        let tab = if !config.twitch_channel.is_empty() {
            bks_core::Platform::Twitch
        } else if !config.kick_channel.is_empty() {
            bks_core::Platform::Kick
        } else if !config.youtube_channel.is_empty() {
            bks_core::Platform::YouTube
        } else {
            bks_core::Platform::TikTok
        };
        Self {
            #[cfg(test)]
            refresh_count: 0,
            tab,
            search,
            list_state,
            rows: Vec::new(),
            cells: PickerCellCache::default(),
            _search_sub,
        }
    }
}

/// One row in the (virtualized) emote-picker grid: a section header labelling a
/// group of emotes (by provider) or a row of up to
/// [`PICKER_COLUMNS`] emotes belonging to the group above it.
#[derive(PartialEq)]
pub(super) enum PickerRow {
    Header(SharedString),
    Emotes(Vec<std::sync::Arc<bks_core::Emote>>),
}

/// Maximum number of cached [`EmoteCell`] entities per picker. Safely larger
/// than the max visible + overdrawn cells (~64) so active same-frame cells are
/// never evicted mid-render, while preventing 1,000+ eager allocations on
/// large 7TV sets.
const PICKER_CELL_CACHE_CAP: usize = 256;

/// Bounded LRU cache of persistent [`EmoteCell`] views, keyed by `(url, name)`
/// so live renames or aliases sharing a CDN URL rebuild their cell name and
/// click text while off-screen emotes don't eagerly allocate entities on every
/// search keystroke.
pub(super) struct PickerCellCache {
    cells: HashMap<(SharedString, SharedString), (u64, Entity<EmoteCell>)>,
    tick: u64,
    cap: usize,
}

impl Default for PickerCellCache {
    fn default() -> Self {
        Self::with_cap(PICKER_CELL_CACHE_CAP)
    }
}

impl PickerCellCache {
    fn with_cap(cap: usize) -> Self {
        Self {
            cells: HashMap::new(),
            tick: 0,
            cap: cap.max(1),
        }
    }

    #[cfg(test)]
    pub(super) fn contains_key(&self, key: &(SharedString, SharedString)) -> bool {
        self.cells.contains_key(key)
    }

    #[cfg(test)]
    pub(super) fn get(&self, key: &(SharedString, SharedString)) -> Option<&Entity<EmoteCell>> {
        self.cells.get(key).map(|(_, cell)| cell)
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.cells.len()
    }

    /// Drops cached cells whose `(url, name)` no longer appear in `rows`.
    pub(super) fn retain_shown(&mut self, rows: &[PickerRow]) {
        if self.cells.is_empty() {
            return;
        }
        let shown: HashSet<(&str, &str)> = rows
            .iter()
            .filter_map(|row| match row {
                PickerRow::Emotes(emotes) => Some(emotes),
                _ => None,
            })
            .flatten()
            .map(|e| (e.url.as_str(), e.name.as_str()))
            .collect();
        self.cells
            .retain(|(url, name), _| shown.contains(&(url.as_ref(), name.as_ref())));
    }

    /// Returns the cached `Entity<EmoteCell>` for `emote`, lazily creating one
    /// on miss and evicting the least-recently-used entry when over capacity.
    pub(super) fn get_or_create(
        &mut self,
        emote: &bks_core::Emote,
        host: &WeakEntity<ChatView>,
        cx: &mut App,
    ) -> Entity<EmoteCell> {
        let key = (
            SharedString::from(emote.url.clone()),
            SharedString::from(emote.name.clone()),
        );
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some((last_used, cell)) = self.cells.get_mut(&key) {
            *last_used = tick;
            return cell.clone();
        }
        if self.cells.len() >= self.cap
            && let Some(evict_key) = self
                .cells
                .iter()
                .min_by_key(|(_, (used, _))| *used)
                .map(|(k, _)| k.clone())
        {
            self.cells.remove(&evict_key);
        }
        let (url, name) = key.clone();
        let animated = emote.animated;
        let host = host.clone();
        let cell = cx.new(|_| EmoteCell {
            name,
            animated,
            url,
            host,
        });
        self.cells.insert(key, (tick, cell.clone()));
        cell
    }
}

/// Identifies the active Twitch login & token generation so logout or account
/// switch invalidates [`SharedPersonalEmotes`] cleanly.
#[derive(Clone, Default, PartialEq, Eq)]
struct PersonalEmoteKey {
    twitch_user: Option<String>,
    twitch_generation: u64,
}

impl PersonalEmoteKey {
    fn from_session(session: &crate::session::Session) -> Self {
        let state = session.login_state();
        Self {
            twitch_user: state.twitch,
            twitch_generation: state.twitch_generation,
        }
    }
}

/// Session-scoped shared cache of the logged-in user's personal Twitch emotes
/// and per-channel locked native emotes. Shared across all `ChatView` tabs and
/// popouts via `Arc`, avoiding per-view duplication and redundant fetches.
struct SharedPersonalEmotes {
    key: PersonalEmoteKey,
    personal: Arc<[Arc<bks_core::Emote>]>,
    channels: HashMap<String, Arc<[Arc<bks_core::Emote>]>>,
    fetched_channels: HashSet<String>,
    in_flight: HashMap<String, Vec<WeakEntity<ChatView>>>,
}

impl gpui::Global for SharedPersonalEmotes {}

impl SharedPersonalEmotes {
    fn for_key(key: PersonalEmoteKey) -> Self {
        Self {
            key,
            personal: Arc::from([]),
            channels: HashMap::new(),
            fetched_channels: HashSet::new(),
            in_flight: HashMap::new(),
        }
    }

    fn ensure_key<'a>(cx: &'a mut App, key: &PersonalEmoteKey) -> &'a mut Self {
        if cx
            .try_global::<Self>()
            .is_none_or(|cache| cache.key != *key)
        {
            cx.set_global(Self::for_key(key.clone()));
        }
        cx.global_mut::<Self>()
    }

    fn personal_for<'a>(key: &PersonalEmoteKey, cx: &'a App) -> &'a [Arc<bks_core::Emote>] {
        if key.twitch_user.is_none() {
            return &[];
        }
        cx.try_global::<Self>()
            .filter(|cache| cache.key == *key)
            .map_or(&[], |cache| &cache.personal)
    }

    fn channel_native_for<'a>(
        key: &PersonalEmoteKey,
        channel: &str,
        cx: &'a App,
    ) -> &'a [Arc<bks_core::Emote>] {
        if key.twitch_user.is_none() {
            return &[];
        }
        cx.try_global::<Self>()
            .filter(|cache| cache.key == *key)
            .and_then(|cache| cache.channels.get(channel))
            .map_or(&[], |emotes| emotes.as_ref())
    }
}

/// Fixed render size of one emote in the picker grid (the `img` height). Held as a
/// const so the cached cell's outer size is stable frame-to-frame (the view cache
/// key includes bounds — a changing size would defeat caching).
const PICKER_EMOTE_PX: f32 = 28.0;

/// One emote in the picker grid, as its **own cached GPUI view**: a cheap
/// **poster** (first-frame) thumbnail with the full **animated** img overlaid.
///
/// The cost model: an animated `img` (one with an element `.id()`) schedules a
/// repaint tick at its GIF's cadence, and gpui dirties a notified view's
/// *ancestors* too — so a grid of animated emotes redraws the window at up to
/// ~50fps while open. That's bounded by keeping the grid short + the overdraw
/// tiny (see `PICKER_GRID_HEIGHT` / the picker `ListState`), by the cached
/// chat-log child view (the heavy subtree reuses its paint), and by pinning
/// full-animation decodes to one background thread while the poster underneath
/// fills the grid instantly. An id-less img (the poster) never ticks at all.
///
/// The caching still matters for everything else: gpui reuses a `.cached()`
/// view's prepaint/paint on any frame where its entity is not dirty, so
/// a scroll/search/one cell's animation tick never rebuilds its siblings. Cells
/// are **persistent** (created once, kept in [`ChatView::picker_cells`] keyed by
/// emote url) and reused across renders — a fresh `cx.new` each frame would
/// always cache-miss.
pub(super) struct EmoteCell {
    pub(super) name: SharedString,
    url: SharedString,
    animated: bool,
    /// The owning view, to insert the emote name into its input on click.
    host: WeakEntity<ChatView>,
}

/// Fixed picker-cell box. Width/height are constant so the cached cell's bounds are
/// identical every frame (the view cache key includes bounds; a changing size would
/// force a re-render and defeat the caching). The img scales by height inside, so
/// wide and narrow emotes both fit this uniform grid cell (Discord-style).
const PICKER_CELL_W: f32 = 48.0;
const PICKER_CELL_H: f32 = 38.0;

/// The cached-cell root style: a fixed-size box (see [`PICKER_CELL_W`]/[`PICKER_CELL_H`]).
fn picker_cell_style() -> gpui::StyleRefinement {
    let mut s = gpui::StyleRefinement::default();
    s.size.width = Some(px(PICKER_CELL_W).into());
    s.size.height = Some(px(PICKER_CELL_H).into());
    s
}

impl Render for EmoteCell {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let host = self.host.clone();
        let name = self.name.clone();
        // Animated cells show the cheap first-frame `poster://` ONLY while the
        // full animated decode is in flight, then swap cleanly to the animated
        // image (no permanent poster layer underneath → no alpha ghosting or
        // double-pinning/overdraw).
        let mut image =
            crate::animated_img::animated_img("img", self.url.clone(), px(PICKER_EMOTE_PX))
                .max_w(px(PICKER_CELL_W));
        if self.animated {
            image = image.poster(SharedString::from(format!(
                "{}{}",
                crate::image_cache::POSTER_PREFIX,
                self.url
            )));
        }
        let image = image.into_any_element();
        // Fill the fixed cell box (matches `picker_cell_style`) and center the emote.
        div()
            .id("picker-emote")
            .debug_selector(|| format!("picker-emote-{}", self.name))
            .w(px(PICKER_CELL_W))
            .h(px(PICKER_CELL_H))
            .flex()
            .items_center()
            .justify_center()
            .rounded_md()
            .cursor_pointer()
            .hover(|s| s.bg(cx.theme().secondary))
            .child(image)
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                let name = name.clone();
                let _ = host.update(cx, |this, cx| {
                    this.insert_emote(name.as_ref(), window, cx);
                });
            })
    }
}

/// Case-insensitive substring check without allocating a lowercased copy of
/// `haystack` (`needle_lc` is already lowercased). Uses an ASCII byte fast path
/// for the common emote-name case and falls back to `starts_with_ci` at each
/// UTF-8 character boundary for non-ASCII strings.
fn contains_ci(haystack: &str, needle_lc: &str) -> bool {
    if needle_lc.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lc.is_ascii() {
        let h = haystack.as_bytes();
        let n = needle_lc.as_bytes();
        if n.len() > h.len() {
            return false;
        }
        let first = n[0];
        for i in 0..=(h.len() - n.len()) {
            if h[i].to_ascii_lowercase() == first
                && h[i + 1..i + n.len()]
                    .iter()
                    .zip(&n[1..])
                    .all(|(hb, nb)| hb.to_ascii_lowercase() == *nb)
            {
                return true;
            }
        }
        return false;
    }
    haystack
        .char_indices()
        .any(|(idx, _)| super::types::starts_with_ci(&haystack[idx..], needle_lc))
}

impl ChatView {
    /// Toggles the emote picker. The native Twitch sets are already fetched
    /// eagerly (view construction / login / channel changes), so opening just
    /// refreshes the grid to the current sets.
    fn toggle_picker(&mut self, cx: &mut Context<Self>) {
        self.picker_open = !self.picker_open;
        if self.picker_open {
            // Show the current set right away (it may have changed since last open).
            self.refresh_picker_filter(cx);
        }
        cx.notify();
    }

    /// The logged-in user's personal Twitch emotes from the shared session cache.
    pub(super) fn personal_emotes<'a>(&self, cx: &'a App) -> &'a [Arc<bks_core::Emote>] {
        let key = PersonalEmoteKey::from_session(&self.session);
        SharedPersonalEmotes::personal_for(&key, cx)
    }

    /// The viewed Twitch channel's locked native emotes from the shared session cache.
    fn channel_native_emotes<'a>(&self, cx: &'a App) -> &'a [Arc<bks_core::Emote>] {
        let key = PersonalEmoteKey::from_session(&self.session);
        let channel = self.config.twitch_channel.trim().to_ascii_lowercase();
        SharedPersonalEmotes::channel_native_for(&key, &channel, cx)
    }

    /// Fetches the logged-in user's personal Twitch emotes plus the viewed
    /// channel's native set (sub/follower/bits) into the shared session cache
    /// ([`SharedPersonalEmotes`]). Coalesces duplicate fetches across tabs and
    /// popouts viewing the same channel, and invalidates cleanly whenever the
    /// Twitch account or token generation changes.
    pub(super) fn ensure_personal_emotes(&mut self, cx: &mut Context<Self>) {
        let key = PersonalEmoteKey::from_session(&self.session);
        if key.twitch_user.is_none() {
            SharedPersonalEmotes::ensure_key(cx, &key);
            return;
        }
        let channel = self.config.twitch_channel.trim().to_ascii_lowercase();
        let weak_self = cx.entity().downgrade();
        {
            let cache = SharedPersonalEmotes::ensure_key(cx, &key);
            if cache.fetched_channels.contains(&channel) {
                return;
            }
            if let Some(waiters) = cache.in_flight.get_mut(&channel) {
                if !waiters
                    .iter()
                    .any(|w| w.entity_id() == weak_self.entity_id())
                {
                    waiters.push(weak_self);
                }
                return;
            }
            cache.in_flight.insert(channel.clone(), vec![weak_self]);
        }
        let (tx, rx) = smol::channel::bounded(1);
        self.controller.fetch_twitch_emotes(tx);
        cx.spawn(async move |_weak, cx| {
            // Up to two results arrive: the disk-cached warm start, then the
            // fresh fetch replacing it (see `fetch_twitch_emotes`).
            while let Ok(emotes) = rx.recv().await {
                let personal: Arc<[Arc<bks_core::Emote>]> =
                    emotes.personal.into_iter().map(Arc::new).collect();
                let channel_native: Arc<[Arc<bks_core::Emote>]> =
                    emotes.channel.into_iter().map(Arc::new).collect();
                let (still_valid, waiters) = cx.update(|cx| {
                    if !cx.has_global::<SharedPersonalEmotes>() {
                        return (false, Vec::new());
                    }
                    let cache = cx.global_mut::<SharedPersonalEmotes>();
                    if cache.key != key {
                        return (false, Vec::new());
                    }
                    cache.personal = personal;
                    cache.channels.insert(channel.clone(), channel_native);
                    let waiters = cache.in_flight.get(&channel).cloned().unwrap_or_default();
                    (true, waiters)
                });
                if !still_valid {
                    return;
                }
                for waiter in waiters {
                    let _ = waiter.update(cx, |this, cx| {
                        if this.picker_open {
                            this.refresh_picker_filter(cx);
                        }
                        // If a `:`-emote popup is open, recompute it so the sets
                        // that just landed show without another keystroke.
                        this.refresh_emote_popup(cx);
                        cx.notify();
                    });
                }
            }
            cx.update(|cx| {
                if cx.has_global::<SharedPersonalEmotes>() {
                    let cache = cx.global_mut::<SharedPersonalEmotes>();
                    if cache.key == key {
                        cache.in_flight.remove(&channel);
                        cache.fetched_channels.insert(channel);
                    }
                }
            });
        })
        .detach();
    }

    /// Invalidates (if the Twitch session changed) and refetches the personal +
    /// channel-native Twitch emote sets into the shared cache. Called on login
    /// changes and channel reconnects.
    pub fn refresh_personal_emotes(&mut self, cx: &mut Context<Self>) {
        let key = PersonalEmoteKey::from_session(&self.session);
        SharedPersonalEmotes::ensure_key(cx, &key);
        if key.twitch_user.is_none() {
            if self.picker_open {
                self.refresh_picker_filter(cx);
            }
            self.refresh_emote_popup(cx);
            cx.notify();
            return;
        }
        self.ensure_personal_emotes(cx);
    }

    /// The current emote-picker search text (lowercased), or empty for "show all".
    fn picker_query(&self, cx: &App) -> String {
        self.picker.search.read(cx).value().trim().to_lowercase()
    }

    /// The emotes for the picker's currently selected platform tab: the channel
    /// emotes (from the shared model) followed (on the Twitch tab) by the user's
    /// personal Twitch emotes and the viewed channel's locked natives. Cloned
    /// out so no model borrow is held.
    pub(super) fn picker_tab_emotes(&self, cx: &App) -> Vec<std::sync::Arc<bks_core::Emote>> {
        let model = self.channel.read(cx);
        match self.picker.tab {
            bks_core::Platform::Twitch => model
                .emotes(bks_core::Platform::Twitch)
                .iter()
                .chain(self.personal_emotes(cx).iter())
                .chain(self.channel_native_emotes(cx).iter())
                .cloned()
                .collect(),
            p => model.emotes(p).to_vec(),
        }
    }

    /// Which platform tabs the picker shows: only the platforms this tab has a
    /// channel for (so a Twitch-only tab shows no Kick tab, and vice versa).
    pub(super) fn picker_platforms(&self) -> Vec<bks_core::Platform> {
        let mut out = Vec::new();
        if !self.config.twitch_channel.is_empty() {
            out.push(bks_core::Platform::Twitch);
        }
        if !self.config.kick_channel.is_empty() {
            out.push(bks_core::Platform::Kick);
        }
        if !self.config.youtube_channel.is_empty() {
            out.push(bks_core::Platform::YouTube);
        }
        if !self.config.tiktok_channel.is_empty() {
            out.push(bks_core::Platform::TikTok);
        }
        out
    }

    /// Switches the picker to `platform`'s emotes, resetting the search and grid.
    fn set_picker_tab(&mut self, platform: bks_core::Platform, cx: &mut Context<Self>) {
        if self.picker.tab == platform {
            return;
        }
        self.picker.tab = platform;
        self.refresh_picker_filter(cx);
    }

    /// Recomputes the picker's display rows for the active platform tab: the tab's
    /// emotes filtered by the search box, grouped by provider into labelled
    /// sections, each section a header row followed by rows of
    /// [`PICKER_COLUMNS`] emotes. Groups keep the order their providers first appear
    /// (channel emotes lead). Re-measures the virtualized list to match.
    pub(super) fn refresh_picker_filter(&mut self, cx: &mut Context<Self>) {
        #[cfg(test)]
        {
            self.picker.refresh_count += 1;
        }
        let query = self.picker_query(cx);
        // Filter, preserving order; group by provider with first-seen ordering.
        let mut order: Vec<String> = Vec::new();
        let mut groups: HashMap<String, Vec<std::sync::Arc<bks_core::Emote>>> = HashMap::new();
        for emote in self.picker_tab_emotes(cx) {
            if !query.is_empty() && !contains_ci(&emote.name, &query) {
                continue;
            }
            let provider = if emote.tooltip.provider.is_empty() {
                "Emotes"
            } else {
                emote.tooltip.provider.as_str()
            };
            if let Some(bucket) = groups.get_mut(provider) {
                bucket.push(emote);
            } else {
                let key = provider.to_string();
                order.push(key.clone());
                groups.insert(key, vec![emote]);
            }
        }

        let mut rows: Vec<PickerRow> = Vec::new();
        for provider in order {
            let emotes = groups.remove(&provider).unwrap_or_default();
            if emotes.is_empty() {
                continue;
            }
            rows.push(PickerRow::Header(SharedString::from(provider)));
            for chunk in emotes.chunks(PICKER_COLUMNS) {
                rows.push(PickerRow::Emotes(chunk.to_vec()));
            }
        }

        // Preserve scroll if a source refresh produced the same grid.
        if rows == self.picker.rows {
            return;
        }

        // Drop stale cached cells no longer present in the filtered rows,
        // without eagerly allocating `Entity<EmoteCell>` for off-screen rows.
        // Cells are created lazily inside the virtualized `gpui::list` row
        // builder via `PickerCellCache::get_or_create`.
        self.picker.cells.retain_shown(&rows);

        self.picker.rows = rows;
        self.picker.list_state.reset(self.picker.rows.len());
        cx.notify();
    }

    /// Re-filters the grid when the search box changes.
    pub(super) fn on_picker_search_event(
        &mut self,
        _state: &Entity<InputState>,
        event: &InputEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let InputEvent::Change = event {
            self.refresh_picker_filter(cx);
        }
    }

    /// Inserts an emote's name into the input (with a trailing space) at the end
    /// of the current text, so a click appends it to the message being typed.
    fn insert_emote(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.input.read(cx).value().to_string();
        // Separate from preceding text with a space unless the box is empty or
        // already ends in whitespace.
        let sep = if current.is_empty() || current.ends_with(char::is_whitespace) {
            ""
        } else {
            " "
        };
        let next = format!("{current}{sep}{name} ");
        self.input.update(cx, |state, cx| {
            state.set_value(&next, window, cx);
        });
        self.completion = None;
    }

    /// One platform tab chip in the emote picker. Highlighted when it's the active
    /// tab; clicking it switches the grid to that platform's emotes.
    fn picker_tab_chip(
        &self,
        platform: bks_core::Platform,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let selected = self.picker.tab == platform;
        let color = platform.color().to_u32();
        div()
            .id(SharedString::from(format!(
                "picker-tab-{}",
                platform.label()
            )))
            .px_3()
            .py_1()
            .rounded_md()
            .cursor_pointer()
            .font_weight(FontWeight::MEDIUM)
            .when(selected, |s| {
                s.bg(cx.theme().secondary).text_color(gpui::rgb(color))
            })
            .when(!selected, |s| s.text_color(cx.theme().muted_foreground))
            .hover(|s| s.bg(cx.theme().secondary))
            .child(SharedString::from(platform.label()))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| this.set_picker_tab(platform, cx)),
            )
            .into_any_element()
    }

    /// The emote-picker panel shown above the input bar when open: platform tabs
    /// (Twitch/Kick — only those the tab has a channel for) over a search box and a
    /// *virtualized* grid of emote images (only on-screen rows are built, so a
    /// large 7TV set stays light), each a click target that inserts its name. The
    /// search box filters the active tab's emotes by name. Rows are fixed-width
    /// chunks of [`PICKER_COLUMNS`] emotes so the grid can be windowed with
    /// `gpui::list`.
    pub(super) fn render_emote_picker(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let platforms = self.picker_platforms();
        // Only show the tab strip when the tab has more than one platform (a
        // single-platform tab needs no switcher).
        let tabs = (platforms.len() > 1).then(|| {
            h_flex()
                .w_full()
                .gap_1()
                .px_1()
                .children(platforms.iter().map(|p| self.picker_tab_chip(*p, cx)))
        });

        let search = h_flex().w_full().px_1().child(
            div()
                .debug_selector(|| "picker-search".into())
                .flex_1()
                .child(Input::new(&self.picker.search)),
        );

        let body = if self.picker.rows.is_empty() {
            let msg = if !self.picker_query(cx).is_empty() {
                "No emotes match your search.".to_string()
            } else if self.picker.tab == bks_core::Platform::Kick {
                "No Kick emotes yet (loads on connect).".to_string()
            } else {
                "No emotes yet (channel emotes load on connect; log into Twitch for your own)."
                    .to_string()
            };
            div()
                .p_2()
                .text_color(cx.theme().muted_foreground)
                .child(SharedString::from(msg))
                .into_any_element()
        } else {
            // The grid is windowed: one list item per row (a section header or a
            // row of emotes), so only on-screen rows are built. The row closure
            // runs with a bare `&mut App`, so a cell's click goes through the view
            // entity (like the chat log's name clicks) rather than `cx.listener`.
            let entity = cx.entity();
            div()
                .w_full()
                .h(px(PICKER_GRID_HEIGHT))
                // Route the picker's emote images through the same app-wide cache as
                // the chat log, so emotes already seen in chat appear instantly (and
                // benefit from the disk cache) instead of re-fetching via gpui's
                // separate global cache.
                .child(
                    image_cache(self.image_cache.clone()).size_full().child(
                        list(
                            self.picker.list_state.clone(),
                            move |row_ix, _window, cx| {
                                let host = entity.downgrade();
                                entity.update(cx, |this, cx| match this.picker.rows.get(row_ix) {
                                    Some(PickerRow::Header(label)) => div()
                                        .w_full()
                                        .px_1()
                                        .pt_2()
                                        .pb_1()
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(cx.theme().muted_foreground)
                                        .child(label.clone())
                                        .into_any_element(),
                                    Some(PickerRow::Emotes(emotes)) => {
                                        // Lazily create/reuse persistent cached cell views ONLY
                                        // for visible rows inside this virtualized list, bounded
                                        // by `PickerCellCache`. The `.cached(..)` style fixes the
                                        // cell's box size so the view cache key's bounds stay
                                        // stable frame-to-frame.
                                        let cells: Vec<gpui::AnyElement> = emotes
                                            .iter()
                                            .map(|emote| {
                                                let cell = this
                                                    .picker
                                                    .cells
                                                    .get_or_create(emote, &host, cx);
                                                gpui::AnyView::from(cell)
                                                    .cached(picker_cell_style())
                                                    .into_any_element()
                                            })
                                            .collect();
                                        h_flex().gap_1().children(cells).into_any_element()
                                    }
                                    None => div().into_any_element(),
                                })
                            },
                        )
                        .with_sizing_behavior(gpui::ListSizingBehavior::Auto)
                        .size_full(),
                    ),
                )
                .into_any_element()
        };

        v_flex()
            .id("emote-picker")
            .debug_selector(|| "emote-picker".into())
            .w_full()
            .p_2()
            .gap_1()
            .bg(cx.theme().background)
            .border_t_1()
            .border_color(cx.theme().border)
            .children(tabs)
            .child(search)
            .child(body)
            .into_any_element()
    }

    /// The input-bar button that opens/closes the emote picker.
    pub(super) fn picker_button(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        // Compact — it sits *inside* the input box as its suffix. The negative
        // margin pulls it toward the box's right edge: the kit re-asserts its
        // 12px padding when a suffix is set, which read as a stray gap.
        div()
            .id("emote-picker-toggle")
            .debug_selector(|| "emote-picker-toggle".into())
            .px_1p5()
            .mr(px(-6.))
            .rounded_sm()
            .cursor_pointer()
            .text_color(cx.theme().muted_foreground)
            .hover(|s| {
                s.bg(crate::render::chrome_hover())
                    .text_color(cx.theme().foreground)
            })
            .child(SharedString::from("☺"))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.toggle_picker(cx)),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bks_core::{Emote, EmoteTooltip, Platform};
    use bks_platform::ChatEvent;
    use gpui::{TestAppContext, VisualTestContext};
    use gpui_component::Root;

    fn test_emote(name: &str) -> Emote {
        Emote {
            id: name.into(),
            name: name.into(),
            url: format!("test-emotes/{name}.png"),
            animated: false,
            tooltip: EmoteTooltip::provider("7TV"),
        }
    }

    #[gpui::test]
    fn picker_cell_cache_evicts_lru_and_reuses_hot_cells(cx: &mut TestAppContext) {
        let host = WeakEntity::new_invalid();
        cx.update(|cx| {
            let mut cache = PickerCellCache::with_cap(3);
            let e1 = test_emote("one");
            let e2 = test_emote("two");
            let e3 = test_emote("three");
            let e4 = test_emote("four");

            let c1 = cache.get_or_create(&e1, &host, cx);
            let _c2 = cache.get_or_create(&e2, &host, cx);
            let _c3 = cache.get_or_create(&e3, &host, cx);
            assert_eq!(cache.len(), 3);

            // Touch e1 so e2 becomes least recently used; reusing returns the exact same Entity.
            let c1_again = cache.get_or_create(&e1, &host, cx);
            assert_eq!(c1.entity_id(), c1_again.entity_id());

            // Inserting e4 evicts e2 (LRU), keeping e1, e3, e4.
            let _c4 = cache.get_or_create(&e4, &host, cx);
            assert_eq!(cache.len(), 3);
            assert!(cache.contains_key(&(e1.url.into(), e1.name.into())));
            assert!(!cache.contains_key(&(e2.url.into(), e2.name.into())));
            assert!(cache.contains_key(&(e3.url.into(), e3.name.into())));
            assert!(cache.contains_key(&(e4.url.into(), e4.name.into())));
        });
    }

    #[gpui::test]
    fn picker_lazily_creates_only_visible_emote_cells_for_large_sets(cx: &mut TestAppContext) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();
        cx.update(|cx| {
            gpui_component::init(cx);
            crate::image_cache::LruImageCache::install_for_test(cx);
        });
        let mut chat = None;
        let window = cx.add_window(|window, cx| {
            let session = crate::session::Session::for_test();
            let channel = crate::channel_store::register_for_test(session.clone(), "fixture", cx);
            let mention_store = cx.new(|_| crate::mentions::MentionStore::default());
            let mut config = crate::tabs::TabConfig::empty();
            config.twitch_channel = "fixture".into();
            let view = cx.new(|cx| {
                ChatView::new(
                    session,
                    config,
                    14.,
                    Default::default(),
                    Default::default(),
                    Default::default(),
                    1,
                    mention_store,
                    window,
                    cx,
                )
            });
            let emotes: Arc<[Arc<Emote>]> = (0..1200)
                .map(|ix| Arc::new(test_emote(&format!("Emote{ix:04}"))))
                .collect();
            channel.update(cx, |channel, cx| {
                channel.push(
                    crate::source_hub::DeliveredEvent::live(ChatEvent::Emotes {
                        platform: Platform::Twitch,
                        emotes,
                    }),
                    cx,
                );
            });
            chat = Some(view.clone());
            Root::new(view, window, cx)
        });
        let chat = chat.unwrap();
        let mut visual = VisualTestContext::from_window(window.into(), cx);

        // Opening and refreshing the picker filter must NOT eagerly allocate 1,200 EmoteCells.
        visual.update(|_, cx| {
            chat.update(cx, |view, cx| {
                view.picker_open = true;
                view.refresh_picker_filter(cx);
                assert_eq!(
                    view.picker.cells.len(),
                    0,
                    "refresh_picker_filter must not eagerly allocate EmoteCell entities"
                );
            });
        });

        // Drawing creates cells lazily only for the visible/overdrawn rows.
        visual.run_until_parked();
        visual.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
        visual.update(|_, cx| {
            let cached = chat.read(cx).picker.cells.len();
            assert!(cached > 0, "visible picker rows must lazily create cells");
            assert!(
                cached < 120,
                "lazy picker must not allocate all 1,200 cells (got {cached})"
            );
        });
    }

    #[gpui::test]
    fn shared_personal_emotes_invalidates_on_account_or_generation_change(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let key_a1 = PersonalEmoteKey {
                twitch_user: Some("alice".into()),
                twitch_generation: 1,
            };
            let key_a2 = PersonalEmoteKey {
                twitch_user: Some("alice".into()),
                twitch_generation: 2,
            };
            let key_out = PersonalEmoteKey {
                twitch_user: None,
                twitch_generation: 3,
            };
            let emote_arc = Arc::new(test_emote("SubEmote"));
            {
                let cache = SharedPersonalEmotes::ensure_key(cx, &key_a1);
                cache.personal = Arc::from([Arc::clone(&emote_arc)]);
                cache
                    .channels
                    .insert("chan".into(), Arc::from([Arc::clone(&emote_arc)]));
            }
            assert_eq!(SharedPersonalEmotes::personal_for(&key_a1, cx).len(), 1);
            assert!(Arc::ptr_eq(
                &SharedPersonalEmotes::personal_for(&key_a1, cx)[0],
                &emote_arc
            ));
            assert_eq!(
                SharedPersonalEmotes::channel_native_for(&key_a1, "chan", cx).len(),
                1
            );
            // A bumped generation or logout must not see the stale account's emotes.
            assert!(SharedPersonalEmotes::personal_for(&key_a2, cx).is_empty());
            assert!(SharedPersonalEmotes::personal_for(&key_out, cx).is_empty());
            assert!(SharedPersonalEmotes::channel_native_for(&key_a2, "chan", cx).is_empty());

            // Switching the cache key clears previous data.
            SharedPersonalEmotes::ensure_key(cx, &key_out);
            assert!(SharedPersonalEmotes::personal_for(&key_a1, cx).is_empty());
        });
    }

    #[test]
    fn contains_ci_matches_ascii_and_unicode_without_allocating() {
        assert!(contains_ci("KappaPride", ""));
        assert!(contains_ci("KappaPride", "pride"));
        assert!(contains_ci("KappaPride", "kappa"));
        assert!(contains_ci("KappaPride", "aprid"));
        assert!(!contains_ci("Kappa", "kappapride"));
        assert!(!contains_ci("PogChamp", "kappa"));
        assert!(contains_ci("SuperÖrdögEmote", "ördög"));
        assert!(contains_ci("HiΝΙΚΟΣ!", "νικος"));
    }
}
