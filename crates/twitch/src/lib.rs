//! Twitch connector: live read via anonymous IRC (`tmi`), authenticated send via
//! IRC, and moderation via Helix REST ([`TwitchActions`]).

mod actions;
mod activities;
mod badges;
mod builder;
mod cheers;
mod connector;
mod eventsub;
mod eventsub_manager;
mod fragments;
mod helix;
mod history;
mod http;
mod irc_client;
mod irc_manager;
mod ivr;
mod preview;
mod pubsub;
mod shared_chat;
mod videos;
mod viewers;

pub use actions::{TwitchActions, TwitchUserCard};
pub use badges::{BadgeMap, fetch_badges};
pub use cheers::{load_cheermotes, resolve_cheermotes};
pub use connector::{TwitchAuth, TwitchSource};
pub use eventsub::{EventsubAuth, WhisperEvent};
pub use eventsub_manager::{
    Registration as EventsubRegistration, WhisperRegistration, register as register_eventsub,
    register_whispers,
};
pub use helix::{
    Chatter, Chatters, CustomRewardRedemption, TWITCH_CHAT_COLORS, UserInfo, fetch_active_poll,
    fetch_active_prediction, fetch_charity_campaign, fetch_creator_goal, fetch_pinned_message,
    fetch_shared_chat_session, normalize_chat_color, validate_commercial_length,
};
pub use history::{fetch_gap, fetch_recent};
pub use ivr::{LiveStatus, SubAge, fetch_live_status};
pub use preview::TwitchClipPreviewProvider;
pub use pubsub::{PubsubRegistration, register as register_pubsub};
pub use shared_chat::{SharedSource, load_shared_source, shared_source};
pub use videos::fetch_last_stream;
pub use viewers::fetch_viewer_count;

// Re-exported for unit testing the parser in isolation.
pub use builder::build_privmsg_elements;
