//! Disk cache of the native Twitch emote sets (the personal cross-channel set
//! and the viewed channel's own set), so autocomplete and the picker are
//! populated instantly at launch from the previous session while the fresh
//! Helix fetch runs — the fetch result then replaces the sets on screen and
//! re-persists them. One JSON file (`<config>/backseater/emote_cache.json`)
//! holds the sets per viewed channel, tied to the account that fetched them:
//! an account switch invalidates the whole file (the personal set is
//! per-account entitlements, never show one account's under another).
//!
//! `personal` emotes are stored once at the top level of [`CacheFile`] instead
//! of duplicated per channel, and an in-memory copy behind [`STATE`] avoids
//! re-reading/re-parsing JSON on every tab at startup and skips redundant disk
//! writes when nothing changed.

use std::collections::HashMap;
use std::sync::Mutex;

use bks_core::Emote;
use serde::{Deserialize, Serialize};

use crate::controller::TwitchEmotes;

const STORE: &str = "emote_cache";

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct ChannelEntry {
    /// Legacy per-channel copy of personal emotes from older cache files.
    /// Deserialized for backwards compatibility and migrated to top-level
    /// [`CacheFile::personal`], never serialized on write.
    #[serde(default, skip_serializing)]
    personal: Vec<Emote>,
    #[serde(default)]
    channel: Vec<Emote>,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct CacheFile {
    /// The Twitch account the sets were fetched as.
    user_id: String,
    /// Personal cross-channel emotes, deduplicated once per account.
    #[serde(default)]
    personal: Vec<Emote>,
    /// Channel-locked emotes keyed by viewed channel login ("" for a tab with no Twitch channel).
    #[serde(default)]
    channels: HashMap<String, ChannelEntry>,
}

impl CacheFile {
    /// Migrates any legacy per-channel `personal` lists into top-level
    /// [`Self::personal`] and clears them from every channel entry.
    /// Returns `true` if a legacy layout was migrated so the next save can
    /// rewrite the compacted file to disk.
    fn normalize(&mut self) -> bool {
        let mut migrated = false;
        for entry in self.channels.values_mut() {
            if !entry.personal.is_empty() {
                migrated = true;
                if self.personal.is_empty() {
                    self.personal = std::mem::take(&mut entry.personal);
                } else {
                    entry.personal.clear();
                }
            }
        }
        migrated
    }
}

struct CacheState {
    loaded: bool,
    file: Option<CacheFile>,
    /// True when the loaded file came from the legacy duplicated-per-channel
    /// format and should be compacted on disk at the next `save`.
    needs_compaction: bool,
}

impl CacheState {
    const fn new() -> Self {
        Self {
            loaded: false,
            file: None,
            needs_compaction: false,
        }
    }

    fn ensure_loaded(&mut self) {
        if self.loaded {
            return;
        }
        let mut file: Option<CacheFile> = crate::storage::load(STORE).ok().flatten();
        if let Some(ref mut f) = file {
            self.needs_compaction = f.normalize();
        }
        self.file = file;
        self.loaded = true;
    }

    fn load_entry(&self, user_id: &str, channel: &str) -> Option<TwitchEmotes> {
        let file = self.file.as_ref()?;
        if file.user_id != user_id {
            return None;
        }
        let entry = file.channels.get(channel)?;
        Some(TwitchEmotes {
            personal: file.personal.clone(),
            channel: entry.channel.clone(),
        })
    }

    /// Applies `emotes` for `(user_id, channel)` to the in-memory cache.
    /// Returns `true` if the on-disk file needs to be written.
    fn update(&mut self, user_id: &str, channel: &str, emotes: &TwitchEmotes) -> bool {
        let file = match self.file.as_mut() {
            Some(file) if file.user_id == user_id => {
                let personal_same = file.personal == emotes.personal;
                let channel_same = file
                    .channels
                    .get(channel)
                    .is_some_and(|e| e.channel == emotes.channel);
                if personal_same && channel_same && !self.needs_compaction {
                    return false;
                }
                if !personal_same {
                    file.personal = emotes.personal.clone();
                }
                if !channel_same {
                    file.channels.insert(
                        channel.to_string(),
                        ChannelEntry {
                            personal: Vec::new(),
                            channel: emotes.channel.clone(),
                        },
                    );
                }
                file
            }
            _ => {
                let mut channels = HashMap::new();
                channels.insert(
                    channel.to_string(),
                    ChannelEntry {
                        personal: Vec::new(),
                        channel: emotes.channel.clone(),
                    },
                );
                self.file.insert(CacheFile {
                    user_id: user_id.to_string(),
                    personal: emotes.personal.clone(),
                    channels,
                })
            }
        };
        let _ = file;
        true
    }
}

/// Serializes the shared cache's in-memory state and disk writes across
/// concurrent tab fetches (each tab saves its own channel's entry as its fetch
/// lands).
static STATE: Mutex<CacheState> = Mutex::new(CacheState::new());

/// The cached sets for `channel` as previously fetched by `user_id`, if any.
pub fn load(user_id: &str, channel: &str) -> Option<TwitchEmotes> {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    state.ensure_loaded();
    state.load_entry(user_id, channel)
}

/// Persists `channel`'s freshly fetched sets, discarding the file first if it
/// belongs to a different account. Skips disk I/O when nothing changed.
/// Failure only costs the next warm start.
pub fn save(user_id: &str, channel: &str, emotes: &TwitchEmotes) {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    state.ensure_loaded();
    if !state.update(user_id, channel, emotes) {
        return;
    }
    if let Some(ref file) = state.file {
        match crate::storage::save_sync(STORE, file) {
            Ok(()) => state.needs_compaction = false,
            Err(e) => tracing::debug!("saving the emote cache failed: {e:#}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bks_core::EmoteTooltip;

    fn emote(id: &str, name: &str) -> Emote {
        Emote {
            id: id.into(),
            name: name.into(),
            url: format!("https://static-cdn.jtvnw.net/emoticons/v2/{id}/default/dark/2.0"),
            animated: false,
            tooltip: EmoteTooltip::provider("Twitch"),
        }
    }

    #[test]
    fn deserializes_legacy_per_channel_format_and_deduplicates_on_serialize() {
        let legacy_json = r#"{
            "user_id": "42",
            "channels": {
                "alpha": {
                    "personal": [
                        {"id": "1", "name": "Kappa", "url": "https://example/1", "animated": false}
                    ],
                    "channel": [
                        {"id": "10", "name": "alphaHi", "url": "https://example/10", "animated": false}
                    ]
                },
                "beta": {
                    "personal": [
                        {"id": "1", "name": "Kappa", "url": "https://example/1", "animated": false}
                    ],
                    "channel": [
                        {"id": "20", "name": "betaHi", "url": "https://example/20", "animated": true}
                    ]
                }
            }
        }"#;

        let mut file: CacheFile = serde_json::from_str(legacy_json).expect("legacy json parses");
        assert!(file.normalize(), "legacy file should flag compaction");
        assert_eq!(file.personal.len(), 1);
        assert_eq!(file.personal[0].name, "Kappa");

        let mut state = CacheState {
            loaded: true,
            file: Some(file),
            needs_compaction: true,
        };

        let alpha = state.load_entry("42", "alpha").expect("alpha entry");
        assert_eq!(alpha.personal.len(), 1);
        assert_eq!(alpha.personal[0].name, "Kappa");
        assert_eq!(alpha.channel.len(), 1);
        assert_eq!(alpha.channel[0].name, "alphaHi");

        let beta = state.load_entry("42", "beta").expect("beta entry");
        assert_eq!(beta.personal.len(), 1);
        assert_eq!(beta.channel[0].name, "betaHi");
        assert!(state.load_entry("99", "alpha").is_none());

        // Serialized output stores `personal` once at the top level and omits it per channel.
        let serialized = serde_json::to_value(state.file.as_ref().unwrap()).unwrap();
        assert_eq!(serialized["personal"].as_array().unwrap().len(), 1);
        assert!(serialized["channels"]["alpha"].get("personal").is_none());
        assert!(serialized["channels"]["beta"].get("personal").is_none());

        // First save after legacy migration triggers compaction write even if unchanged.
        assert!(state.update("42", "alpha", &alpha));
        state.needs_compaction = false;
        // Subsequent identical saves skip writing.
        assert!(!state.update("42", "alpha", &alpha));
    }

    #[test]
    fn skips_redundant_writes_and_invalidates_on_account_switch() {
        let mut state = CacheState {
            loaded: true,
            file: None,
            needs_compaction: false,
        };

        let personal = vec![emote("1", "Kappa")];
        let alpha_emotes = TwitchEmotes {
            personal: personal.clone(),
            channel: vec![emote("10", "alphaOne")],
        };
        assert!(state.update("u1", "alpha", &alpha_emotes));
        assert!(!state.update("u1", "alpha", &alpha_emotes));

        let beta_emotes = TwitchEmotes {
            personal: personal.clone(),
            channel: vec![emote("20", "betaOne")],
        };
        assert!(state.update("u1", "beta", &beta_emotes));
        assert!(!state.update("u1", "beta", &beta_emotes));

        // Updating personal set marks dirty once.
        let updated_personal = TwitchEmotes {
            personal: vec![emote("1", "Kappa"), emote("2", "LUL")],
            channel: vec![emote("10", "alphaOne")],
        };
        assert!(state.update("u1", "alpha", &updated_personal));
        assert!(!state.update("u1", "alpha", &updated_personal));
        // Beta now sees the deduplicated updated personal set as well.
        assert_eq!(state.load_entry("u1", "beta").unwrap().personal.len(), 2);

        // Account switch discards prior account's channels.
        let other_account = TwitchEmotes {
            personal: vec![emote("3", "PogChamp")],
            channel: vec![],
        };
        assert!(state.update("u2", "gamma", &other_account));
        assert!(state.load_entry("u1", "alpha").is_none());
        assert!(state.load_entry("u2", "alpha").is_none());
        assert_eq!(state.load_entry("u2", "gamma").unwrap().personal.len(), 1);
    }
}
