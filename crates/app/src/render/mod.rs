//! Maps platform-agnostic [`bks_core::Message`]s, channel events, and notices
//! to GPUI elements.
//!
//! Split into focused submodules while re-exporting the full `crate::render::*`
//! surface:
//! - [`palette`]: theme palettes, contrast adjustment, gradients, [`RenderSnapshot`]
//! - [`tokens`]: row scale/geometry, badges, emotes, links, optional-selection tokens
//! - [`message`]: `render_message`, `render_message_plain`, highlight precedence, mod strip
//! - [`events`]: public event rows and attached sub/redemption message lines
//! - [`notices`]: system notices, day dividers, errors, AutoMod, live/offline

mod events;
mod message;
mod notices;
mod palette;
mod tokens;

// Re-export the full `crate::render::*` surface across submodules so callers
// and follow-up passes can import from `crate::render::*` uniformly.
#[allow(unused_imports)]
pub use events::{PanelEvent, render_event, render_event_compact};
#[allow(unused_imports)]
pub(crate) use events::{event_accent, render_event_with_palette};

#[allow(unused_imports)]
pub use message::{
    DelegatedModStrip, DelegatedRow, INLINE_PREVIEW_H, InlinePreview, ModStrip, RowFlags,
    RowHandlers, SuspiciousTag, render_message, render_message_plain, render_reply_preview,
    render_thread_line,
};
#[allow(unused_imports)]
pub(crate) use message::{
    MessageHighlight, inline_preview_card_with_palette, resolve_message_highlight,
};

#[allow(unused_imports)]
pub use notices::{render_automod, render_day_divider, render_error, render_live, render_system};
#[allow(unused_imports)]
pub(crate) use notices::{
    render_automod_with_palette, render_day_divider_with_palette, render_error_with_palette,
    render_live_with_palette, render_system_with_palette,
};

#[allow(unused_imports)]
pub use palette::{
    CustomColors, accent, chat_bg, chrome_hover, link_color, live_text, offline_text, panel_bg,
    primary_colors, set_theme, tab_bar_bg, tab_inactive_bg,
};
#[allow(unused_imports)]
pub(crate) use palette::{
    Palette, RenderSnapshot, author_name_color, chat_bg_is_dark_for, highlight_error,
    highlight_live, palette, panel_border, panel_hover, row_hover,
};

#[allow(unused_imports)]
pub use tokens::{
    AutoModClick, EmoteClick, LinkHover, LinkPreviewHover, MentionClick, ModClick, NameClick,
    NameRightClick, PinClick, ReplyClick, RowDelegate, SeventvLinkClick, ThreadClick,
    set_font_metrics,
};
#[allow(unused_imports)]
pub(crate) use tokens::{
    HISTORY_OPACITY, format_local_hhmm, local_date_and_hhmm, resolved_author_badges,
};
