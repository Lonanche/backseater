//! Twitch connector: live read via anonymous IRC (`tmi`), authenticated send via
//! IRC, and moderation via Helix REST ([`TwitchActions`]).

mod actions;
mod badges;
mod builder;
mod cheers;
mod connector;
mod eventsub;
mod eventsub_manager;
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
pub use badges::{fetch_badges, BadgeMap};
pub use cheers::{load_cheermotes, resolve_cheermotes};
pub use connector::{TwitchAuth, TwitchSource};
pub use eventsub::EventsubAuth;
pub use eventsub_manager::{register as register_eventsub, Registration as EventsubRegistration};
pub use helix::{fetch_pinned_message, Chatter, Chatters, UserInfo};
pub use history::{fetch_gap, fetch_recent};
pub use ivr::{fetch_live_status, LiveStatus, SubAge};
pub use preview::TwitchClipPreviewProvider;
pub use pubsub::{register as register_pubsub, PubsubRegistration};
pub use shared_chat::{load_shared_source, shared_source, SharedSource};
pub use videos::fetch_last_stream;
pub use viewers::fetch_viewer_count;

// Re-exported for unit testing the parser in isolation.
pub use builder::build_privmsg_elements;
