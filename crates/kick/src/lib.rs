//! Kick connector: anonymous realtime (Centrifugo/Pusher) chat ([`KickSource`]) for reading,
//! plus authenticated REST actions ([`KickActions`]) for sending + moderation.

mod actions;
mod api;
mod builder;
mod centrifugo;
mod connector;
mod events;
mod feed_manager;
mod history;
mod preview;
mod pusher;

pub use actions::{AuthExpired, KickActions, OnRefreshed};
pub use api::{
    ChannelInfo, KickUserInfo, LastStream, LivestreamSnapshot, SubscriberBadge,
    fetch_channel_emotes, fetch_channel_info, fetch_livestream, fetch_user_info,
    fetch_viewer_count, slugify,
};
pub use connector::KickSource;
pub use history::fetch_recent;
pub use preview::KickClipPreviewProvider;

// Re-exported for unit testing the inline-emote parser in isolation.
pub use builder::parse_content;
