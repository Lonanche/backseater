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
pub use badges::{BadgeMap, fetch_badges};
pub use cheers::{load_cheermotes, resolve_cheermotes};
pub use connector::{TwitchAuth, TwitchSource};
pub use eventsub::EventsubAuth;
pub use eventsub_manager::{Registration as EventsubRegistration, register as register_eventsub};
pub use helix::{Chatter, Chatters, UserInfo, fetch_pinned_message};
pub use history::{fetch_gap, fetch_recent};
pub use ivr::{LiveStatus, SubAge, fetch_live_status};
pub use preview::TwitchClipPreviewProvider;
pub use pubsub::{PubsubRegistration, register as register_pubsub};
pub use shared_chat::{SharedSource, load_shared_source, shared_source};
pub use videos::fetch_last_stream;
pub use viewers::fetch_viewer_count;

// Re-exported for unit testing the parser in isolation.
pub use builder::build_privmsg_elements;
