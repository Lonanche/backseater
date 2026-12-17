//! Process-wide memory of what the anonymous InnerTube reader has seen, for the
//! Data API actions ([`crate::YoutubeActions`]):
//!
//! - the live video each source is currently on (so sending skips re-resolving);
//! - recent messages' author + timestamp, because the Data API's message ids
//!   differ from InnerTube's — a delete re-finds the message in
//!   `liveChatMessages.list` by author + time;
//! - chatter login → channel id (bans key on the `UC…` id), and each author's
//!   moderator/owner role (the app's YouTube mod-status signal);
//! - which sources currently read chat from the official API (the InnerTube
//!   reader then keeps polling for live status and viewers but shows no chat),
//!   and the newest chat line InnerTube showed (where the official feed picks up).
//!
//! Bounded: the oldest messages fall out past [`MAX_MESSAGES`].

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard};

use bks_core::BoundedMap;
use chrono::{DateTime, Utc};

const MAX_MESSAGES: usize = 20_000;
const MAX_CHANNELS: usize = 512;

/// What a delete needs to re-find a message through the Data API.
#[derive(Clone, Debug)]
pub struct SeenMessage {
    pub author_channel_id: String,
    pub timestamp: DateTime<Utc>,
    pub text: String,
    /// Came from the official API, so its id is the Data API's own.
    pub official: bool,
}

/// A chat author's standing in one channel's chat.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AuthorRoles {
    pub moderator: bool,
    pub owner: bool,
}

struct Seen {
    live_videos: BoundedMap<String, String>,
    messages: BoundedMap<String, SeenMessage>,
    logins: HashMap<String, String>,
    /// The reverse of `logins` (channel id → login), for ban actions the
    /// reader sees, which name only the channel id.
    names: BoundedMap<String, String>,
    /// Keyed by (source, author channel id): a mod in one chat isn't in another.
    roles: BoundedMap<(String, String), AuthorRoles>,
    official_chat: BoundedMap<String, ()>,
    last_chat: BoundedMap<String, DateTime<Utc>>,
}

impl Default for Seen {
    fn default() -> Self {
        Self::with_capacities(MAX_MESSAGES, MAX_CHANNELS)
    }
}

impl Seen {
    fn with_capacities(max_messages: usize, max_channels: usize) -> Self {
        Self {
            live_videos: BoundedMap::new(max_channels),
            messages: BoundedMap::new(max_messages),
            logins: HashMap::new(),
            names: BoundedMap::new(max_messages),
            roles: BoundedMap::new(max_messages),
            official_chat: BoundedMap::new(max_channels),
            last_chat: BoundedMap::new(max_channels),
        }
    }

    fn set_live_video(&mut self, source: &str, video_id: Option<&str>) {
        match video_id {
            Some(id) => {
                let (_, evicted) = self
                    .live_videos
                    .insert_returning_evicted(source.to_string(), id.to_string());
                if let Some((old_source, _)) = evicted {
                    self.official_chat.remove(&old_source);
                    self.last_chat.remove(&old_source);
                }
            }
            None => {
                self.live_videos.remove(source);
                self.official_chat.remove(source);
                self.last_chat.remove(source);
            }
        }
    }

    fn set_official_chat(&mut self, source: &str, on: bool) {
        if on {
            self.official_chat.insert(source.to_string(), ());
        } else {
            self.official_chat.remove(source);
        }
    }

    fn note_shown(&mut self, source: &str, at: DateTime<Utc>) {
        if let Some(existing) = self.last_chat.get_mut(source) {
            if at > *existing {
                *existing = at;
            }
        } else {
            self.last_chat.insert(source.to_string(), at);
        }
    }

    fn insert(&mut self, msg: &bks_core::Message, roles: AuthorRoles, official: bool) {
        if msg.id.is_empty() || msg.author.user_id.is_empty() {
            return;
        }
        if !msg.author.login.is_empty() {
            let login = msg.author.login.to_lowercase();
            let (prev_login, evicted) = self
                .names
                .insert_returning_evicted(msg.author.user_id.clone(), login.clone());
            if let Some(old_login) = prev_login
                && old_login != login
                && self.logins.get(&old_login).map(String::as_str)
                    == Some(msg.author.user_id.as_str())
            {
                self.logins.remove(&old_login);
            }
            if let Some((evicted_uid, evicted_login)) = evicted
                && self.logins.get(&evicted_login).map(String::as_str) == Some(evicted_uid.as_str())
            {
                self.logins.remove(&evicted_login);
            }
            self.logins.insert(login, msg.author.user_id.clone());
        }
        let role_key = (msg.channel.clone(), msg.author.user_id.clone());
        self.roles.insert(role_key, roles);
        let entry = SeenMessage {
            author_channel_id: msg.author.user_id.clone(),
            timestamp: msg.timestamp,
            text: msg.raw_text.clone(),
            official,
        };
        self.messages.insert(msg.id.clone(), entry);
    }
}

static SEEN: LazyLock<Mutex<Seen>> = LazyLock::new(Mutex::default);

fn lock_seen() -> MutexGuard<'static, Seen> {
    SEEN.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn set_live_video(source: &str, video_id: Option<&str>) {
    lock_seen().set_live_video(source, video_id);
}

/// The live video the reader is currently following for `source`, if any.
pub fn live_video(source: &str) -> Option<String> {
    lock_seen().live_videos.get(source).cloned()
}

/// Turns official-API chat on or off for `source`; while on, the InnerTube
/// reader stops emitting chat items.
pub fn set_official_chat(source: &str, on: bool) {
    lock_seen().set_official_chat(source, on);
}

pub(crate) fn official_chat(source: &str) -> bool {
    lock_seen().official_chat.contains_key(source)
}

/// The publish time of the newest chat line the InnerTube reader showed for
/// `source` (the official feed drops anything at or before it).
pub fn last_chat_time(source: &str) -> Option<DateTime<Utc>> {
    lock_seen().last_chat.get(source).copied()
}

pub(crate) fn note_shown(source: &str, at: DateTime<Utc>) {
    lock_seen().note_shown(source, at);
}

pub(crate) fn record(msg: &bks_core::Message, roles: AuthorRoles) {
    lock_seen().insert(msg, roles, false);
}

pub(crate) fn record_official(msg: &bks_core::Message, roles: AuthorRoles) {
    lock_seen().insert(msg, roles, true);
}

pub fn message(id: &str) -> Option<SeenMessage> {
    lock_seen().messages.get(id).cloned()
}

/// The channel id of a chatter we've seen, by login (case-insensitive). A raw
/// `UC…` channel id is accepted as-is.
pub fn channel_id_for(user: &str) -> Option<String> {
    let user = user.trim().trim_start_matches('@');
    if is_channel_id(user) {
        return Some(user.to_string());
    }
    lock_seen().logins.get(&user.to_lowercase()).cloned()
}

/// The login of a chatter we've seen, by channel id.
pub fn login_for(channel_id: &str) -> Option<String> {
    lock_seen().names.get(channel_id).cloned()
}

/// The last-seen roles of the author with this channel id in `source`'s chat.
pub fn author_roles(source: &str, channel_id: &str) -> Option<AuthorRoles> {
    lock_seen()
        .roles
        .get(&(source.to_string(), channel_id.to_string()))
        .copied()
}

fn is_channel_id(s: &str) -> bool {
    s.len() == 24
        && s.starts_with("UC")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use bks_core::{Author, Message, Platform};

    fn make_msg(id: &str, channel: &str, uid: &str, login: &str) -> Message {
        Message {
            id: id.into(),
            platform: Platform::YouTube,
            channel: channel.into(),
            timestamp: Utc::now(),
            author: Author {
                login: login.into(),
                display_name: login.into(),
                color: None,
                badges: Vec::new(),
                user_id: uid.into(),
            },
            elements: Vec::new(),
            raw_text: "hi".into(),
            reply: None,
            first_message: false,
            highlighted: false,
            historical: false,
            is_action: false,
            returning_chatter: false,
            effect: None,
            reward_id: None,
            source: None,
        }
    }

    #[test]
    fn accepts_raw_channel_ids() {
        let id = "UCabcdefghijklmnopqrstuv";
        assert_eq!(channel_id_for(id).as_deref(), Some(id));
        assert_eq!(channel_id_for("nobody-seen-yet"), None);
    }

    #[test]
    fn bounded_eviction_keeps_reverse_login_index_and_channel_maps_in_sync() {
        let mut seen = Seen::with_capacities(2, 2);

        seen.insert(
            &make_msg("m1", "c1", "UC1", "Alice"),
            AuthorRoles {
                moderator: true,
                owner: false,
            },
            false,
        );
        seen.insert(
            &make_msg("m2", "c1", "UC2", "Bob"),
            AuthorRoles::default(),
            false,
        );
        // Rename Alice -> AliceNew before eviction; old login must be removed.
        seen.insert(
            &make_msg("m2b", "c1", "UC1", "AliceNew"),
            AuthorRoles::default(),
            false,
        );
        assert_eq!(seen.logins.get("alice"), None);
        assert_eq!(seen.logins.get("alicenew").map(String::as_str), Some("UC1"));

        // Inserting UC3 evicts UC1 (FIFO) and removes its reverse login entry.
        seen.insert(
            &make_msg("m3", "c1", "UC3", "Carol"),
            AuthorRoles::default(),
            false,
        );
        assert_eq!(seen.names.len(), 2);
        assert_eq!(seen.names.get("UC1"), None);
        assert_eq!(seen.logins.get("alicenew"), None);
        assert_eq!(seen.logins.get("bob").map(String::as_str), Some("UC2"));
        assert_eq!(seen.logins.get("carol").map(String::as_str), Some("UC3"));
        assert_eq!(seen.messages.len(), 2);
        assert!(seen.messages.get("m1").is_none());
        assert_eq!(seen.roles.len(), 2);

        // Channel maps are capped at max_channels=2.
        let t1 = Utc::now();
        seen.set_official_chat("ch1", true);
        seen.set_official_chat("ch2", true);
        seen.set_official_chat("ch3", true);
        assert_eq!(seen.official_chat.len(), 2);
        assert!(!seen.official_chat.contains_key("ch1"));

        seen.note_shown("ch1", t1);
        seen.note_shown("ch2", t1);
        seen.note_shown("ch3", t1);
        assert_eq!(seen.last_chat.len(), 2);
        assert!(seen.last_chat.get("ch1").is_none());
    }

    #[test]
    fn clearing_live_video_cleans_up_channel_state() {
        let mut seen = Seen::with_capacities(16, 16);
        let now = Utc::now();
        seen.set_live_video("@chan", Some("dQw4w9WgXcQ"));
        seen.set_official_chat("@chan", true);
        seen.note_shown("@chan", now);

        assert_eq!(
            seen.live_videos.get("@chan").map(String::as_str),
            Some("dQw4w9WgXcQ")
        );
        assert!(seen.official_chat.contains_key("@chan"));
        assert_eq!(seen.last_chat.get("@chan"), Some(&now));

        seen.set_live_video("@chan", None);
        assert!(seen.live_videos.get("@chan").is_none());
        assert!(!seen.official_chat.contains_key("@chan"));
        assert!(seen.last_chat.get("@chan").is_none());
    }
}
