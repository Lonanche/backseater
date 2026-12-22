//! Platform-agnostic domain model shared by every connector and the UI.
//!
//! Nothing in this crate depends on a GUI framework or on networking. Adding a
//! new platform means producing [`Message`] values; the UI only ever reads them.

mod bounded;
mod chat_filter;
mod emote;
#[cfg(feature = "http")]
pub mod http;
mod ignore;
mod links;
mod mention;
mod message;
mod scale;
mod suppress;
mod term_rules;
mod text;
mod time;

pub use bounded::{BoundedMap, BoundedSet};
pub use chat_filter::{AuthorRoles, ChatFilter, is_bot_message, is_emote_only};
pub use emote::{Emote, EmoteTooltip};
pub use ignore::IgnoreList;
pub use links::{linkify, mentionize};
pub use mention::{MentionMatcher, normalize_term};
pub use message::{
    Author, Badge, ChannelId, Color, GifData, LinkData, Message, MessageAnimation, MessageEffect,
    MessageElement, MessageSource, NamePaint, PaintKind, PaintStop, Platform, PlatformCapabilities,
    ReplyParent, elements_to_plain_text, normalize_username,
};
pub use scale::{preferred_scale, set_preferred_scale};
pub use suppress::SuppressList;
pub use term_rules::{absorb_scoped_user_entries, parse_user_entry, user_entry};
pub use text::{
    channel_login, contains_ci, encode_url_component, format_count, format_count_compact,
    normalize_tiktok_channel, plural, strip_channel,
};
pub use time::{
    format_duration, format_duration_compact, parse_duration, parse_rfc3339, reconnect_delay,
};
