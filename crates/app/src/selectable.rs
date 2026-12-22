//! Drag-to-select text for the chat log (Route B: a custom element over gpui's
//! text layout).
//!
//! Chat rows are a flex-wrap of word/emote tokens, so no single gpui text layout
//! spans a message. Instead each contiguous *text* run is one [`SelectableText`]
//! element backed by a [`StyledText`]; emote/badge images stay as their own
//! `img()` elements (preserving sizing + animation ids). A shared [`Selection`]
//! coordinates them: every token gets a document-order `ordinal`, registers its
//! laid-out [`TextLayout`] into the selection each frame, and—when the active
//! selection covers part of its text—paints a highlight behind that sub-range.
//!
//! The owning view drives selection with three mouse gestures (down/move/up)
//! that hit-test against the registry, and a copy action that walks the
//! registered tokens in `ordinal` order. The registry is rebuilt every paint, so
//! it always reflects what is currently on screen (rows scrolled out of the ring
//! buffer simply drop out, truncating the selection harmlessly).

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    App, BorderStyle, Bounds, ElementId, GlobalElementId, Hsla, InspectorElementId, LayoutId,
    Pixels, Point, SharedString, StyledText, TextLayout, Window, fill, px, quad,
};

#[cfg(test)]
#[derive(Default)]
pub(crate) struct TextStyleSamples(pub RefCell<Vec<(SharedString, Pixels)>>);

#[cfg(test)]
impl gpui::Global for TextStyleSamples {}

/// Highlight color painted behind selected text (a translucent blue).
fn selection_color() -> Hsla {
    Hsla {
        h: 0.6,
        s: 0.8,
        l: 0.5,
        a: 0.35,
    }
}

/// Solid border drawn around a selected emote. An opaque emote covers the tint
/// fill, so a bright frame is what actually reads as "selected".
fn selection_border() -> Hsla {
    Hsla {
        h: 0.6,
        s: 0.9,
        l: 0.65,
        a: 0.95,
    }
}

/// One laid-out text token, recorded during paint so the owning view can
/// hit-test mouse positions and read back selected text.
struct TokenInfo {
    kind: TokenKind,
    /// Cached on-screen bounds captured at registration time so `hit()` can
    /// Y-band-filter sequentially over plain floats without touching `TextLayout`.
    bounds: Bounds<Pixels>,
    /// Copy text: the run's text for a text token, the emote name for an image.
    text: SharedString,
    /// True for the first token of a message, so copied text gets a newline
    /// between messages (the name token starts each row).
    starts_row: bool,
}

/// How a token is laid out — drives hit-testing and highlight painting. Text
/// tokens hit-test per byte via their layout; image tokens (emotes) are
/// all-or-nothing over their bounds.
enum TokenKind {
    Text(TextLayout),
    /// An emote image: its on-screen bounds. Selecting it copies its name whole.
    Image(Bounds<Pixels>),
}

impl TokenInfo {
    /// The byte offset within this token nearest to `point`. Text tokens defer to
    /// their layout; image tokens snap to 0 (left of center) or full length.
    fn index_for_position(&self, point: Point<Pixels>) -> usize {
        match &self.kind {
            TokenKind::Text(layout) => match layout.index_for_position(point) {
                Ok(i) | Err(i) => i,
            },
            TokenKind::Image(bounds) => {
                if point.x < bounds.center().x {
                    0
                } else {
                    self.text.len()
                }
            }
        }
    }
}

/// A selection endpoint: a token's document-order `ordinal` plus a byte offset
/// into that token's text. Ordered first by ordinal, then by byte, so comparing
/// two endpoints gives their document order directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Endpoint {
    ordinal: usize,
    byte: usize,
}

/// Shared selection state for one chat log. Cloned into every [`SelectableText`]
/// token (cheap `Rc`) and held by the view.
#[derive(Clone, Default)]
pub struct Selection(Rc<RefCell<SelectionInner>>);

struct SelectionInner {
    /// Where the drag started, and where it currently is. `None` until a drag.
    anchor: Option<Endpoint>,
    cursor: Option<Endpoint>,
    /// True between mouse-down and mouse-up.
    selecting: bool,
    /// Tokens laid out this frame, stored in a capacity-reusing `Vec` cleared on
    /// [`Selection::begin_frame`] without freeing heap memory. Both
    /// [`SelectableText`] and [`SelectableImage`] register during `paint`, so
    /// insertions arrive in monotonic ascending ordinal order (`sorted == true`)
    /// on every normal frame; [`Self::ensure_sorted`] remains as a defensive
    /// fallback if out-of-order registrations ever occur.
    tokens: Vec<(usize, TokenInfo)>,
    /// True when `tokens` is strictly sorted by ascending ordinal with no duplicates.
    sorted: bool,
    /// The link currently under the cursor (its shared id), so every piece of a
    /// wrapped link underlines together. `None` when no link is hovered.
    hovered_link: Option<u64>,
}

impl Default for SelectionInner {
    fn default() -> Self {
        Self {
            anchor: None,
            cursor: None,
            selecting: false,
            tokens: Vec::new(),
            sorted: true,
            hovered_link: None,
        }
    }
}

impl SelectionInner {
    /// Sorts `tokens` by ascending ordinal (deduplicating repeated ordinals by
    /// keeping the latest registration) when out-of-order registrations arrived.
    fn ensure_sorted(&mut self) {
        if self.sorted {
            return;
        }
        // Stable sort preserves registration order among duplicate ordinals so
        // the latest registration for any ordinal sits last.
        self.tokens.sort_by_key(|(ord, _)| *ord);
        let len = self.tokens.len();
        if len > 1 {
            let mut write = 0;
            for read in 0..len {
                if read + 1 < len && self.tokens[read].0 == self.tokens[read + 1].0 {
                    continue;
                }
                if write != read {
                    self.tokens.swap(write, read);
                }
                write += 1;
            }
            self.tokens.truncate(write);
        }
        self.sorted = true;
    }

    #[cfg(test)]
    fn token_by_ordinal(&mut self, ordinal: usize) -> Option<&TokenInfo> {
        self.ensure_sorted();
        let idx = self
            .tokens
            .binary_search_by_key(&ordinal, |(ord, _)| *ord)
            .ok()?;
        Some(&self.tokens[idx].1)
    }

    /// Hit-tests `point` against registered tokens using Y-band filtering:
    /// tokens whose vertical span covers `point.y` are considered first by
    /// horizontal distance (returning immediately on an exact interior hit and
    /// skipping tokens on other rows). Falls back to closest Manhattan distance
    /// only when `point.y` lies in a vertical gap outside every token's Y-band.
    fn hit(&mut self, point: Point<Pixels>) -> Option<Endpoint> {
        self.ensure_sorted();
        let mut best_in_band: Option<(usize, f32)> = None;
        let mut best_fallback: Option<(usize, f32)> = None;

        for (idx, (_, info)) in self.tokens.iter().enumerate() {
            let bounds = info.bounds;
            if point.y >= bounds.top() && point.y <= bounds.bottom() {
                let dx = f32::from(
                    (bounds.left() - point.x)
                        .max(point.x - bounds.right())
                        .max(px(0.)),
                );
                if dx == 0.0 {
                    best_in_band = Some((idx, 0.0));
                    break;
                }
                if best_in_band.is_none_or(|(_, best_dx)| dx < best_dx) {
                    best_in_band = Some((idx, dx));
                }
            } else if best_in_band.is_none() {
                let dist = distance_to_bounds(bounds, point);
                if best_fallback.is_none_or(|(_, best_d)| dist < best_d) {
                    best_fallback = Some((idx, dist));
                }
            }
        }

        let (winner_idx, _) = best_in_band.or(best_fallback)?;
        let (ordinal, ref info) = self.tokens[winner_idx];
        Some(Endpoint {
            ordinal,
            byte: info.index_for_position(point),
        })
    }
}

impl Selection {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears the per-frame token registry while retaining its allocated buffer
    /// capacity. The view calls this at the start of each render so stale
    /// (scrolled-away) tokens don't linger.
    pub fn begin_frame(&self) {
        let mut inner = self.0.borrow_mut();
        inner.tokens.clear();
        inner.sorted = true;
    }

    /// Records a text token's laid-out layout for this frame.
    fn register_text(
        &self,
        ordinal: usize,
        layout: TextLayout,
        text: SharedString,
        starts_row: bool,
    ) {
        let bounds = layout.bounds();
        self.register(ordinal, TokenKind::Text(layout), bounds, text, starts_row);
    }

    /// Records an image token (emote) and its bounds for this frame; selecting it
    /// contributes `text` (the emote name) to a copy.
    fn register_image(&self, ordinal: usize, bounds: Bounds<Pixels>, text: SharedString) {
        self.register(ordinal, TokenKind::Image(bounds), bounds, text, false);
    }

    fn register(
        &self,
        ordinal: usize,
        kind: TokenKind,
        bounds: Bounds<Pixels>,
        text: SharedString,
        starts_row: bool,
    ) {
        let mut inner = self.0.borrow_mut();
        let info = TokenInfo {
            kind,
            bounds,
            text,
            starts_row,
        };
        if let Some((last_ord, last_info)) = inner.tokens.last_mut() {
            if ordinal < *last_ord {
                inner.sorted = false;
            } else if ordinal == *last_ord {
                *last_info = info;
                return;
            }
        }
        inner.tokens.push((ordinal, info));
    }

    /// Whether there is a non-empty selection.
    pub fn has_selection(&self) -> bool {
        let inner = self.0.borrow();
        matches!((inner.anchor, inner.cursor), (Some(a), Some(c)) if a != c)
    }

    /// Sets (or clears) the hovered link id, returning whether it changed (so the
    /// view only repaints on a real change). All pieces of one wrapped link share
    /// an id, so hovering any piece highlights the whole link.
    pub fn set_hovered_link(&self, link: Option<u64>) -> bool {
        let mut inner = self.0.borrow_mut();
        if inner.hovered_link == link {
            false
        } else {
            inner.hovered_link = link;
            true
        }
    }

    /// Whether the link `id` is the one currently hovered.
    pub fn is_link_hovered(&self, id: u64) -> bool {
        self.0.borrow().hovered_link == Some(id)
    }

    /// The selection's `(start, end)` endpoints in document order, or `None` if
    /// there is no (non-empty) selection.
    fn ordered(inner: &SelectionInner) -> Option<(Endpoint, Endpoint)> {
        let (a, c) = (inner.anchor?, inner.cursor?);
        if a == c {
            return None;
        }
        Some(if a < c { (a, c) } else { (c, a) })
    }

    /// The selected byte range within the token at `ordinal` given its `text`,
    /// computed in O(1) without sorting or searching the token registry during
    /// paint.
    fn range_for_text(&self, ordinal: usize, text: &str) -> Option<Range<usize>> {
        let inner = self.0.borrow();
        let (start, end) = Self::ordered(&inner)?;
        let (from, to) = token_span(ordinal, start, end, text)?;
        (from < to).then_some(from..to)
    }

    /// Whether an image token at `ordinal` with copy text `text` is selected,
    /// computed in O(1) without sorting or searching the registry during paint.
    fn is_selected_text(&self, ordinal: usize, text: &str) -> bool {
        let inner = self.0.borrow();
        let Some((start, end)) = Self::ordered(&inner) else {
            return false;
        };
        token_span(ordinal, start, end, text).is_some_and(|(from, to)| from < to)
    }

    /// The selected byte range within the registered token at `ordinal`.
    #[cfg(test)]
    fn range_for(&self, ordinal: usize) -> Option<Range<usize>> {
        let mut inner = self.0.borrow_mut();
        let (start, end) = Self::ordered(&inner)?;
        let text = inner.token_by_ordinal(ordinal)?.text.as_ref();
        let (from, to) = token_span(ordinal, start, end, text)?;
        (from < to).then_some(from..to)
    }

    /// Whether the registered token at `ordinal` is selected.
    #[cfg(test)]
    fn is_selected(&self, ordinal: usize) -> bool {
        let mut inner = self.0.borrow_mut();
        let Some((start, end)) = Self::ordered(&inner) else {
            return false;
        };
        let Some(text) = inner.token_by_ordinal(ordinal).map(|t| t.text.as_ref()) else {
            return false;
        };
        token_span(ordinal, start, end, text).is_some_and(|(from, to)| from < to)
    }

    /// Keeps selection endpoints aligned with their rows when rows are trimmed
    /// from the front (`RemovedFront`). Clears the selection if either endpoint
    /// was on the trimmed row.
    pub fn on_remove_front(&self, stride: usize) {
        let mut inner = self.0.borrow_mut();
        let Some(anchor) = inner.anchor else { return };
        let Some(cursor) = inner.cursor else { return };
        if anchor.ordinal < stride || cursor.ordinal < stride {
            inner.anchor = None;
            inner.cursor = None;
            inner.selecting = false;
        } else {
            inner.anchor = Some(Endpoint {
                ordinal: anchor.ordinal - stride,
                byte: anchor.byte,
            });
            inner.cursor = Some(Endpoint {
                ordinal: cursor.ordinal - stride,
                byte: cursor.byte,
            });
        }
    }

    /// Keeps selection endpoints aligned when a historical row is inserted at
    /// `row_index` (`Inserted`). Endpoints at or after `row_index` shift down.
    pub fn on_insert_row(&self, row_index: usize, stride: usize) {
        let threshold = row_index.saturating_mul(stride);
        let mut inner = self.0.borrow_mut();
        if let Some(ep) = inner.anchor.as_mut()
            && ep.ordinal >= threshold
        {
            ep.ordinal = ep.ordinal.saturating_add(stride);
        }
        if let Some(ep) = inner.cursor.as_mut()
            && ep.ordinal >= threshold
        {
            ep.ordinal = ep.ordinal.saturating_add(stride);
        }
    }

    /// Hit-tests a window point to the nearest endpoint.
    #[cfg(test)]
    fn hit(&self, point: Point<Pixels>) -> Option<Endpoint> {
        self.0.borrow_mut().hit(point)
    }

    /// Begins a selection at `point` (mouse down). Clears any prior selection.
    pub fn start(&self, point: Point<Pixels>) {
        let mut inner = self.0.borrow_mut();
        let endpoint = inner.hit(point);
        inner.anchor = endpoint;
        inner.cursor = endpoint;
        inner.selecting = true;
    }

    /// Extends the selection to `point` (mouse move while dragging). Returns
    /// whether the cursor moved (so the view can avoid redundant repaints).
    pub fn extend(&self, point: Point<Pixels>) -> bool {
        let mut inner = self.0.borrow_mut();
        if !inner.selecting {
            return false;
        }
        let endpoint = inner.hit(point);
        if inner.cursor != endpoint {
            inner.cursor = endpoint;
            true
        } else {
            false
        }
    }

    /// Ends the drag (mouse up). Keeps the selection so it can be copied.
    pub fn finish(&self) {
        self.0.borrow_mut().selecting = false;
    }

    pub fn is_selecting(&self) -> bool {
        self.0.borrow().selecting
    }

    /// Assembles the selected text in document order: the first and last tokens
    /// are sliced to their selected byte ranges, middle tokens taken whole, with
    /// a newline inserted between messages (at each row-starting token).
    pub fn selected_text(&self) -> String {
        let mut inner = self.0.borrow_mut();
        let Some((start, end)) = Self::ordered(&inner) else {
            return String::new();
        };
        inner.ensure_sorted();
        let start_idx = inner
            .tokens
            .partition_point(|(ord, _)| *ord < start.ordinal);
        let tokens = inner.tokens[start_idx..]
            .iter()
            .take_while(|(ord, _)| *ord <= end.ordinal)
            .map(|(ord, info)| (*ord, info.text.as_ref(), info.starts_row));
        assemble_selection(tokens, start, end)
    }
}

/// Clamps a byte index to `text.len()` and backs up to a valid UTF-8 char
/// boundary so slicing `&text[from..to]` can never panic even if endpoints
/// drift onto a different token.
fn clamp_char_boundary(text: &str, byte: usize) -> usize {
    let mut i = byte.min(text.len());
    while i > 0 && !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// The selected byte sub-range `[from, to)` within token `ordinal`, clamped to
/// valid UTF-8 char boundaries in `text`, given the selection's ordered
/// endpoints — or `None` if the token lies outside the selection. The single
/// source of truth for which bytes of a token are selected (highlighting, copy,
/// and image hit-testing all use it).
fn token_span(
    ordinal: usize,
    start: Endpoint,
    end: Endpoint,
    text: &str,
) -> Option<(usize, usize)> {
    if ordinal < start.ordinal || ordinal > end.ordinal {
        return None;
    }
    let len = text.len();
    let from = if ordinal == start.ordinal {
        clamp_char_boundary(text, start.byte)
    } else {
        0
    };
    let to = if ordinal == end.ordinal {
        clamp_char_boundary(text, end.byte)
    } else {
        len
    };
    Some((from.min(to), to))
}

/// Pure copy-assembly: given selected tokens in ordinal order (with each token's
/// text and whether it starts a new message), slice each to its selected bytes
/// and join messages with newlines. Separated out so it can be unit-tested
/// without a GPU layout.
fn assemble_selection<'a>(
    tokens: impl Iterator<Item = (usize, &'a str, bool)>,
    start: Endpoint,
    end: Endpoint,
) -> String {
    let mut out = String::new();
    let mut first = true;
    for (ordinal, text, starts_row) in tokens {
        if starts_row && !first {
            out.push('\n');
        }
        first = false;
        if let Some((from, to)) = token_span(ordinal, start, end, text) {
            out.push_str(&text[from..to]);
        }
    }
    out
}

/// Manhattan-ish distance from a point to the nearest edge of `bounds` (0 inside).
fn distance_to_bounds(bounds: Bounds<Pixels>, point: Point<Pixels>) -> f32 {
    let dx = (bounds.left() - point.x)
        .max(point.x - bounds.right())
        .max(px(0.));
    let dy = (bounds.top() - point.y)
        .max(point.y - bounds.bottom())
        .max(px(0.));
    f32::from(dx) + f32::from(dy)
}

/// A selectable run of text. Wraps a [`StyledText`]; on paint it registers its
/// layout into the shared [`Selection`] and draws a highlight behind any
/// selected sub-range before painting the text.
pub struct SelectableText {
    id: ElementId,
    ordinal: usize,
    text: SharedString,
    /// True for a message's first token, so copy inserts a newline before it.
    starts_row: bool,
    styled: StyledText,
    selection: Selection,
}

impl SelectableText {
    pub fn new(
        id: impl Into<ElementId>,
        ordinal: usize,
        text: impl Into<SharedString>,
        selection: Selection,
    ) -> Self {
        let text = text.into();
        Self {
            id: id.into(),
            ordinal,
            text: text.clone(),
            starts_row: false,
            styled: StyledText::new(text),
            selection,
        }
    }

    /// Marks this token as the start of a message (the author-name token), so
    /// copied multi-message selections are newline-separated.
    pub fn starts_row(mut self, starts_row: bool) -> Self {
        self.starts_row = starts_row;
        self
    }

    /// Applies per-byte-range highlight styles (e.g. 7TV gradient username colors)
    /// inside this single shaped `StyledText` without splitting into per-char divs.
    pub fn with_highlights(
        mut self,
        highlights: impl IntoIterator<Item = (Range<usize>, gpui::HighlightStyle)>,
    ) -> Self {
        self.styled = self.styled.with_highlights(highlights);
        self
    }
}

impl Element for SelectableText {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let (layout_id, ()) = self.styled.request_layout(None, inspector_id, window, cx);
        #[cfg(test)]
        if let Some(samples) = cx.try_global::<TextStyleSamples>() {
            samples.0.borrow_mut().push((
                self.text.clone(),
                window.text_style().font_size.to_pixels(window.rem_size()),
            ));
        }
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.styled
            .prepaint(None, inspector_id, bounds, state, window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        _prepaint: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let layout = self.styled.layout().clone();
        // Register this token for hit-testing + copy before painting.
        self.selection.register_text(
            self.ordinal,
            layout.clone(),
            self.text.clone(),
            self.starts_row,
        );

        // Paint the highlight behind the selected sub-range, if any.
        if let Some(range) = self.selection.range_for_text(self.ordinal, &self.text) {
            paint_highlight(&layout, &self.text, range, window);
        }

        self.styled
            .paint(None, inspector_id, bounds, state, &mut (), window, cx);
    }
}

/// An emote image that participates in text selection: it registers its bounds
/// (under its document-order `ordinal`) so a drag crossing it includes the emote
/// and a copy emits its name. Highlights as a whole when selected. Wraps the
/// already-configured `img()` element so sizing/animation ids are unchanged.
pub struct SelectableImage {
    id: ElementId,
    ordinal: usize,
    name: SharedString,
    selection: Selection,
    child: gpui::AnyElement,
}

impl SelectableImage {
    pub fn new(
        id: impl Into<ElementId>,
        ordinal: usize,
        name: impl Into<SharedString>,
        selection: Selection,
        child: impl IntoElement,
    ) -> Self {
        Self {
            id: id.into(),
            ordinal,
            name: name.into(),
            selection,
            child: child.into_any_element(),
        }
    }
}

impl Element for SelectableImage {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _state: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _state: &mut (),
        _prepaint: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        // Register in paint (alongside SelectableText) so document-order
        // registrations stay strictly monotonic (`sorted == true`) without
        // triggering O(N log N) sorting on frames containing emotes.
        self.selection
            .register_image(self.ordinal, bounds, self.name.clone());

        let selected = self.selection.is_selected_text(self.ordinal, &self.name);
        let framed = if selected {
            // Inflate the bounds a touch so a blue frame + margin shows around
            // the emote (drawn behind it, then a wash drawn over it below).
            let pad = px(2.);
            let framed = Bounds {
                origin: gpui::point(bounds.origin.x - pad, bounds.origin.y - pad),
                size: gpui::size(bounds.size.width + pad * 2., bounds.size.height + pad * 2.),
            };
            window.paint_quad(quad(
                framed,
                px(3.),
                selection_color(),
                px(1.5),
                selection_border(),
                BorderStyle::Solid,
            ));
            Some(framed)
        } else {
            None
        };

        self.child.paint(window, cx);

        // Paint the tint a second time *over* the (opaque) emote so the whole
        // emote body reads as selected, not just the frame around it.
        if let Some(framed) = framed {
            window.paint_quad(fill(framed, selection_color()).corner_radii(px(3.)));
        }
    }
}

/// Paints selection highlight quads over the byte `range` of a laid-out token,
/// one quad per line the range spans (a wrapped token can cover several lines).
fn paint_highlight(layout: &TextLayout, text: &str, range: Range<usize>, window: &mut Window) {
    let line_height = layout.line_height();
    let bounds_right = layout.bounds().right();
    let color = selection_color();

    // O(1) single-line fast path: when both range endpoints share the same
    // visual line (the common case for chat word tokens), paint one quad
    // directly without walking every UTF-8 character with `position_for_index`.
    if let (Some(start_pos), Some(end_pos)) = (
        layout.position_for_index(range.start),
        layout.position_for_index(range.end),
    ) && start_pos.y == end_pos.y
    {
        let (left_x, right_x) = if end_pos.x >= start_pos.x {
            (start_pos.x, end_pos.x)
        } else {
            (end_pos.x, start_pos.x)
        };
        let quad_bounds = Bounds {
            origin: gpui::point(left_x, start_pos.y),
            size: gpui::size(right_x - left_x, line_height),
        };
        if quad_bounds.size.width > px(0.) {
            window.paint_quad(fill(quad_bounds, color));
        }
        return;
    }

    // Walk the range char-boundary by char-boundary, grouping consecutive
    // positions that share a line into one quad. position_for_index gives the
    // top-left of each index; when the next boundary wraps to a new line, the
    // current character is the last one on this line so we extend the quad to
    // the layout's right edge (covering both the final char and single-char
    // wrapped lines).
    let mut idx = range.start;
    while idx < range.end {
        let Some(start_pos) = layout.position_for_index(idx) else {
            break;
        };
        let mut end = idx;
        let mut end_pos = start_pos;
        let mut wrapped = false;
        while end < range.end {
            let next = next_boundary(text, end);
            let Some(p) = layout.position_for_index(next) else {
                end = next;
                wrapped = true;
                break;
            };
            if p.y != start_pos.y {
                // `next` starts on the following line, so `end..next` was the
                // final character on `start_pos.y`. Advance past it and extend
                // this line's highlight to the line's right edge.
                end = next;
                wrapped = true;
                break;
            }
            end = next;
            end_pos = p;
        }
        let raw_end_x = if wrapped {
            bounds_right.max(end_pos.x)
        } else {
            end_pos.x
        };
        let (left_x, right_x) = if raw_end_x >= start_pos.x {
            (start_pos.x, raw_end_x)
        } else {
            (raw_end_x, start_pos.x)
        };
        let quad_bounds = Bounds {
            origin: gpui::point(left_x, start_pos.y),
            size: gpui::size(right_x - left_x, line_height),
        };
        if quad_bounds.size.width > px(0.) {
            window.paint_quad(fill(quad_bounds, color));
        }
        idx = end.max(next_boundary(text, idx));
    }
}

/// Next UTF-8 char boundary after `idx` in `text` (clamped to len).
fn next_boundary(text: &str, idx: usize) -> usize {
    let mut next = idx + 1;
    while next < text.len() && !text.is_char_boundary(next) {
        next += 1;
    }
    next.min(text.len())
}

#[cfg(test)]
mod tests {
    use super::{Endpoint, Selection, TokenKind, assemble_selection};
    use gpui::{Bounds, SharedString, point, px, size};

    fn at(ordinal: usize, byte: usize) -> Endpoint {
        Endpoint { ordinal, byte }
    }

    fn rect(x: f32, y: f32, w: f32, h: f32) -> Bounds<gpui::Pixels> {
        Bounds {
            origin: point(px(x), px(y)),
            size: size(px(w), px(h)),
        }
    }

    /// Assembles a selection over `(ordinal, text, starts_row)` tokens.
    fn select(tokens: &[(usize, &'static str, bool)], start: Endpoint, end: Endpoint) -> String {
        assemble_selection(tokens.iter().copied(), start, end)
    }

    #[test]
    fn empty_when_endpoints_equal() {
        assert_eq!(select(&[(0, "hello", true)], at(0, 2), at(0, 2)), "");
    }

    #[test]
    fn single_token_partial() {
        assert_eq!(select(&[(0, "hello", true)], at(0, 1), at(0, 4)), "ell");
    }

    #[test]
    fn across_tokens_slices_ends_takes_middle_whole() {
        let t = [
            (0, "name:", true),
            (1, " hello ", false),
            (2, "world", false),
        ];
        assert_eq!(select(&t, at(0, 2), at(2, 3)), "me: hello wor");
    }

    #[test]
    fn newline_between_messages() {
        let t = [
            (0, "alice:", true),
            (1, " hi", false),
            (2, "bob:", true),
            (3, " yo", false),
        ];
        assert_eq!(select(&t, at(0, 0), at(3, 3)), "alice: hi\nbob: yo");
    }

    #[test]
    fn no_leading_newline_when_first_token_starts_row() {
        let t = [(0, "alice:", true), (1, " hi", false)];
        assert_eq!(select(&t, at(0, 0), at(1, 3)), "alice: hi");
    }

    #[test]
    fn byte_endpoints_clamped_to_token_len() {
        assert_eq!(select(&[(0, "hi", true)], at(0, 0), at(0, 99)), "hi");
    }

    #[test]
    fn emote_in_middle_copies_its_name() {
        // Text "say " | emote "Kappa" (offsets 0/len) | text " end".
        let t = [(0, "say ", true), (1, "Kappa", false), (2, " end", false)];
        assert_eq!(select(&t, at(0, 0), at(2, 4)), "say Kappa end");
    }

    #[test]
    fn emote_excluded_when_selection_ends_at_its_left_edge() {
        let t = [(0, "say ", true), (1, "Kappa", false)];
        assert_eq!(select(&t, at(0, 0), at(1, 0)), "say ");
    }

    #[test]
    fn multibyte_utf8_mid_char_endpoints_clamp_without_panicking() {
        // "😀" is 4 bytes, "日本語" is 9 bytes. Stale byte indices 1..5 or 2..2
        // must snap to valid UTF-8 boundaries instead of panicking.
        let t = [(0, "😀日本語", true)];
        assert_eq!(select(&t, at(0, 1), at(0, 5)), "😀");
        assert_eq!(select(&t, at(0, 2), at(0, 6)), "😀");
        assert_eq!(select(&t, at(0, 5), at(0, 8)), "日");
    }

    #[test]
    fn non_monotonic_registration_sorts_deduplicates_and_reuses_capacity() {
        let sel = Selection::new();
        sel.begin_frame();
        // Simulate SelectableImage registering during prepaint BEFORE lower-ordinal
        // text tokens register during paint.
        let b_emote0 = rect(60., 0., 24., 20.);
        let b_emote1 = rect(50., 24., 24., 20.);
        sel.register_image(2, b_emote0, SharedString::from("Kappa"));
        sel.register_image(1001, b_emote1, SharedString::from("LUL"));

        // Now paint-phase tokens arrive with lower and interleaved ordinals.
        let b0 = rect(0., 0., 40., 20.);
        let b1 = rect(40., 0., 20., 20.);
        let b3 = rect(84., 0., 30., 20.);
        let b1000 = rect(0., 24., 50., 20.);
        sel.register(
            0,
            TokenKind::Image(b0),
            b0,
            SharedString::from("alice:"),
            true,
        );
        sel.register(
            1,
            TokenKind::Image(b1),
            b1,
            SharedString::from(" hi "),
            false,
        );
        sel.register(
            3,
            TokenKind::Image(b3),
            b3,
            SharedString::from(" old"),
            false,
        );
        // Re-register ordinal 3 out of order to verify latest registration wins.
        sel.register(
            3,
            TokenKind::Image(b3),
            b3,
            SharedString::from(" yo"),
            false,
        );
        sel.register(
            1000,
            TokenKind::Image(b1000),
            b1000,
            SharedString::from("bob: "),
            true,
        );

        // Drag from left of row 0 ordinal 0 to right of row 1 ordinal 1001.
        sel.start(point(px(2.), px(10.)));
        assert!(sel.extend(point(px(70.), px(34.))));
        sel.finish();

        assert!(sel.is_selected(2));
        assert_eq!(sel.range_for(0), Some(0..6));
        assert_eq!(sel.selected_text(), "alice: hi Kappa yo\nbob: LUL");

        // begin_frame clears tokens while retaining heap capacity.
        let cap_before = sel.0.borrow().tokens.capacity();
        assert!(cap_before >= 6);
        sel.begin_frame();
        assert!(sel.0.borrow().tokens.is_empty());
        assert_eq!(sel.0.borrow().tokens.capacity(), cap_before);
    }

    #[test]
    fn hit_uses_y_band_filtering_and_gap_fallback() {
        let sel = Selection::new();
        sel.begin_frame();
        assert_eq!(sel.hit(point(px(10.), px(10.))), None);

        // Row 0 (y=0..20): short message ending at x=40.
        let row0_tok = rect(0., 0., 40., 20.);
        // Row 1 (y=24..44): long message extending to x=300.
        let row1_tok0 = rect(0., 24., 100., 20.);
        let row1_tok1 = rect(100., 24., 200., 20.);

        sel.register(
            0,
            TokenKind::Image(row0_tok),
            row0_tok,
            SharedString::from("hi"),
            true,
        );
        sel.register(
            1000,
            TokenKind::Image(row1_tok0),
            row1_tok0,
            SharedString::from("longer"),
            true,
        );
        sel.register(
            1001,
            TokenKind::Image(row1_tok1),
            row1_tok1,
            SharedString::from("second"),
            false,
        );

        // Exact interior hit on row 1's second token (left half -> byte 0, right half -> len).
        assert_eq!(sel.hit(point(px(120.), px(30.))), Some(at(1001, 0)));
        assert_eq!(sel.hit(point(px(260.), px(30.))), Some(at(1001, 6)));

        // Cursor to the right of short row 0 (x=250, y=10) is inside row 0's Y-band:
        // Y-band filtering must pick row 0's token (end of line 0) rather than jumping
        // down to row 1's wider token below it.
        assert_eq!(sel.hit(point(px(250.), px(10.))), Some(at(0, 2)));

        // Cursor in the 4px vertical gap between row 0 and row 1 (y=22): falls back
        // to closest token by Manhattan distance (row 1's tok1 directly below x=150).
        assert_eq!(sel.hit(point(px(150.), px(22.))), Some(at(1001, 0)));
    }

    #[test]
    fn monotonic_text_and_image_registrations_stay_sorted() {
        let sel = Selection::new();
        sel.begin_frame();
        let b0 = rect(0., 0., 40., 20.);
        let b1 = rect(40., 0., 24., 20.);
        let b2 = rect(64., 0., 30., 20.);
        sel.register(
            0,
            TokenKind::Image(b0),
            b0,
            SharedString::from("alice:"),
            true,
        );
        sel.register_image(1, b1, SharedString::from("Kappa"));
        sel.register(
            2,
            TokenKind::Image(b2),
            b2,
            SharedString::from(" hi"),
            false,
        );
        assert!(sel.0.borrow().sorted);
    }
}
