use std::collections::HashMap;
use std::sync::Arc;

use bks_core::{Emote, MessageElement};

use crate::EmoteProvider;

/// A name → emote map. Emotes are [`Arc`]-interned so the same emote can be
/// shared across the global set, multiple channels, and every message it's
/// resolved into without copying its three `String`s.
pub type EmoteMap = HashMap<String, Arc<Emote>>;

/// Typed internal provider identity used to partition channel emote layers
/// without scanning hover-tooltip strings during mutations or replacements.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum EmoteProviderId {
    Ffz,
    Bttv,
    Seventv,
    Other(String),
}

impl EmoteProviderId {
    fn from_name(name: &str) -> Self {
        match name {
            "FFZ" => Self::Ffz,
            "BTTV" => Self::Bttv,
            "7TV" => Self::Seventv,
            other => Self::Other(other.to_string()),
        }
    }
}

/// Per-channel emotes stored as ordered provider layers (earlier layer = higher
/// priority) plus a rebuilt flat lookup table (`merged`) for O(1) resolution.
///
/// Storing each provider in its own layer means:
/// - Removing or replacing a higher-priority provider's emote immediately
///   resurfaces any shadowed emote of the same name from a lower-priority
///   provider.
/// - Replacing a higher-priority provider's set lets newly added emotes
///   override lower-priority providers instead of being blocked by them.
#[derive(Default, Clone)]
struct ChannelEmotes {
    layers: Vec<(EmoteProviderId, EmoteMap)>,
    merged: EmoteMap,
}

impl ChannelEmotes {
    fn layer_mut(&mut self, provider: EmoteProviderId) -> &mut EmoteMap {
        if let Some(pos) = self.layers.iter().position(|(p, _)| *p == provider) {
            &mut self.layers[pos].1
        } else {
            self.layers.push((provider, HashMap::new()));
            &mut self.layers.last_mut().expect("just pushed").1
        }
    }

    fn ensure_provider_order(&mut self, order: impl IntoIterator<Item = EmoteProviderId>) {
        let mut old = std::mem::take(&mut self.layers);
        for pid in order {
            if self.layers.iter().any(|(p, _)| *p == pid) {
                continue;
            }
            let map = old
                .iter()
                .position(|(p, _)| *p == pid)
                .map(|idx| old.remove(idx).1)
                .unwrap_or_default();
            self.layers.push((pid, map));
        }
        self.layers.extend(old);
    }

    fn rebuild_merged(&mut self) {
        self.merged.clear();
        // Iterate from lowest priority to highest priority so earlier layers win
        // name collisions while keeping shadowed entries preserved in their layer.
        for (_, layer) in self.layers.iter().rev() {
            for (name, emote) in layer {
                self.merged.insert(name.clone(), Arc::clone(emote));
            }
        }
    }

    /// Recomputes a single key in `merged` by checking provider layers in
    /// priority order (earlier layer = higher priority). O(providers) instead of
    /// O(total_emotes) [`rebuild_merged`](Self::rebuild_merged).
    fn refresh_merged_key(&mut self, name: &str) {
        if let Some(winner) = self.layers.iter().find_map(|(_, layer)| layer.get(name)) {
            if let Some(slot) = self.merged.get_mut(name) {
                *slot = Arc::clone(winner);
            } else {
                self.merged.insert(name.to_string(), Arc::clone(winner));
            }
        } else {
            self.merged.remove(name);
        }
    }
}

/// A registry of resolvable emotes for one connection (tab).
///
/// The **global** set (FFZ/BTTV/7TV globals) is identical for every tab, so it's
/// held behind a shared [`Arc`] — loaded once app-wide and pointed at by every
/// registry (see [`with_globals`](Self::with_globals)) rather than copied per
/// tab. Only the tab's **channel** emotes are owned here. `resolve` checks the
/// channel set first, then falls back to the shared globals (a channel emote
/// shadows a global of the same name).
#[derive(Default, Clone)]
pub struct EmoteRegistry {
    /// Shared, app-wide global emotes. Empty until set via [`with_globals`].
    global: Arc<EmoteMap>,
    per_channel: HashMap<String, ChannelEmotes>,
}

impl EmoteRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// A registry that resolves against the given shared global set (loaded once
    /// app-wide). Channel emotes are still loaded per registry.
    pub fn with_globals(global: Arc<EmoteMap>) -> Self {
        Self {
            global,
            per_channel: HashMap::new(),
        }
    }

    /// Inserts a global emote into a standalone (non-shared) global map, keeping
    /// the existing one on a name collision so the first provider loaded wins
    /// (see [`load_providers`](Self::load_providers)). Only valid before the
    /// global set is shared; used when building the app-wide global registry.
    pub fn insert_global(&mut self, emote: Emote) {
        self.insert_global_shared(Arc::new(emote));
    }

    fn insert_global_shared(&mut self, emote: Arc<Emote>) {
        Arc::make_mut(&mut self.global)
            .entry(emote.name.clone())
            .or_insert(emote);
    }

    /// Inserts a channel emote into its provider layer, keeping the existing
    /// emote on a name collision within that layer (and respecting earlier-layer
    /// priority across providers).
    pub fn insert_channel(&mut self, channel: &str, emote: Emote) {
        let name = emote.name.clone();
        let pid = EmoteProviderId::from_name(&emote.tooltip.provider);
        let entry = self.per_channel.entry(channel.to_string()).or_default();
        entry
            .layer_mut(pid)
            .entry(name.clone())
            .or_insert_with(|| Arc::new(emote));
        entry.refresh_merged_key(&name);
    }

    /// Inserts or replaces a channel emote in its provider layer (used by live
    /// EventAPI updates).
    pub fn upsert_channel_emote(&mut self, channel: &str, emote: Emote) {
        let name = emote.name.clone();
        let pid = EmoteProviderId::from_name(&emote.tooltip.provider);
        let entry = self.per_channel.entry(channel.to_string()).or_default();
        entry.layer_mut(pid).insert(name.clone(), Arc::new(emote));
        entry.refresh_merged_key(&name);
    }

    /// Removes a channel emote matching `provider` and `id`, returning its
    /// removed name (if any) and resurfacing any shadowed lower-priority emote.
    pub fn remove_channel_emote_by_id(
        &mut self,
        channel: &str,
        provider: &str,
        id: &str,
    ) -> Option<String> {
        let entry = self.per_channel.get_mut(channel)?;
        let pid = EmoteProviderId::from_name(provider);
        let (_, layer) = entry.layers.iter_mut().find(|(p, _)| *p == pid)?;
        let keys: Vec<String> = layer
            .iter()
            .filter(|(_, e)| e.id == id)
            .map(|(k, _)| k.clone())
            .collect();
        let removed_name = keys.first().cloned()?;
        for key in &keys {
            layer.remove(key);
        }
        for key in &keys {
            entry.refresh_merged_key(key);
        }
        Some(removed_name)
    }

    /// Renames a channel emote matching `provider` and `id`, returning its old
    /// name when found.
    pub fn rename_channel_emote_by_id(
        &mut self,
        channel: &str,
        provider: &str,
        id: &str,
        new_name: &str,
    ) -> Option<String> {
        let entry = self.per_channel.get_mut(channel)?;
        let pid = EmoteProviderId::from_name(provider);
        let (_, layer) = entry.layers.iter_mut().find(|(p, _)| *p == pid)?;
        let old_key = layer
            .iter()
            .find(|(_, e)| e.id == id)
            .map(|(k, _)| k.clone())?;
        if old_key == new_name {
            return None;
        }
        if let Some(old_arc) = layer.remove(&old_key) {
            let mut updated = (*old_arc).clone();
            updated.name = new_name.to_string();
            layer.insert(new_name.to_string(), Arc::new(updated));
            entry.refresh_merged_key(&old_key);
            entry.refresh_merged_key(new_name);
            return Some(old_key);
        }
        None
    }

    /// Replaces every channel emote belonging to `provider` while preserving
    /// emotes from other providers in their declared priority order:
    /// higher-priority layers override lower-priority layers, and removing
    /// emotes from a higher-priority layer resurfaces shadowed lower-priority
    /// emotes.
    pub fn replace_provider_channel_emotes(
        &mut self,
        channel: &str,
        provider: &str,
        emotes: Vec<Emote>,
    ) {
        let pid = EmoteProviderId::from_name(provider);
        let entry = self.per_channel.entry(channel.to_string()).or_default();
        let layer = entry.layer_mut(pid);
        layer.clear();
        for emote in emotes {
            layer
                .entry(emote.name.clone())
                .or_insert_with(|| Arc::new(emote));
        }
        entry.rebuild_merged();
    }

    /// The shared global set, e.g. to seed another registry via
    /// [`with_globals`](Self::with_globals).
    pub fn globals(&self) -> Arc<EmoteMap> {
        Arc::clone(&self.global)
    }

    pub fn resolve(&self, channel: &str, word: &str) -> Option<&Arc<Emote>> {
        self.per_channel
            .get(channel)
            .and_then(|c| c.merged.get(word))
            .or_else(|| self.global.get(word))
    }

    /// True if any emotes are loaded yet. The bridge skips resolution until then.
    pub fn is_empty(&self) -> bool {
        self.global.is_empty() && self.per_channel.values().all(|c| c.merged.is_empty())
    }

    /// Every emote usable in `channel` (its channel set plus the globals),
    /// sorted by name, for the UI's emote picker. A channel emote shadows a
    /// global of the same name (matching [`resolve`](Self::resolve)).
    pub fn emotes(&self, channel: &str) -> Vec<Arc<Emote>> {
        let mut by_name: HashMap<&str, &Arc<Emote>> = HashMap::new();
        for emote in self.global.values() {
            by_name.insert(&emote.name, emote);
        }
        if let Some(channel_emotes) = self.per_channel.get(channel) {
            for emote in channel_emotes.merged.values() {
                by_name.insert(&emote.name, emote);
            }
        }
        let mut emotes: Vec<Arc<Emote>> = by_name.into_values().map(Arc::clone).collect();
        // `sort_by_cached_key` lowercases each name exactly once (vs. O(n log n)
        // allocations from `sort_by_key` recomputing the key per comparison).
        emotes.sort_by_cached_key(|e| e.name.to_lowercase());
        emotes
    }

    /// Rewrites a message's element stream, splitting each [`Text`] run on
    /// whitespace and replacing any word that matches a known emote with an
    /// [`Emote`] element. Native Twitch emotes (already [`Emote`]s) pass through
    /// untouched, so this only fills in 3rd-party (7TV/BTTV/FFZ) emotes.
    ///
    /// [`Text`]: MessageElement::Text
    /// [`Emote`]: MessageElement::Emote
    pub fn resolve_elements(
        &self,
        channel: &str,
        elements: Vec<MessageElement>,
    ) -> Vec<MessageElement> {
        let channel_map = self.per_channel.get(channel).map(|c| &c.merged);
        let mut out = Vec::with_capacity(elements.len());
        for element in elements {
            let MessageElement::Text { text, color } = element else {
                out.push(element);
                continue;
            };
            // Re-emit alternating non-emote text and emote tokens, preserving the
            // original spacing between words so runs read naturally. When no word
            // matches (`cursor == 0`), move the original `String` through untouched.
            let mut cursor = 0;
            for (offset, word) in split_word_indices(&text) {
                let emote = channel_map
                    .and_then(|m| m.get(word))
                    .or_else(|| self.global.get(word));
                if let Some(emote) = emote {
                    if offset > cursor {
                        out.push(MessageElement::Text {
                            text: text[cursor..offset].to_string(),
                            color,
                        });
                    }
                    out.push(MessageElement::Emote(Arc::clone(emote)));
                    cursor = offset + word.len();
                }
            }
            if cursor == 0 {
                if !text.is_empty() {
                    out.push(MessageElement::Text { text, color });
                }
            } else if cursor < text.len() {
                out.push(MessageElement::Text {
                    text: text[cursor..].to_string(),
                    color,
                });
            }
        }
        out
    }

    /// Loads every provider's *global* set into this registry, building the
    /// shared app-wide global map (call once at startup, then hand
    /// [`globals`](Self::globals) to per-tab registries). Earlier providers win
    /// name collisions. Logs each set's size — fired once, not per tab.
    ///
    /// The fetches run concurrently (they don't touch `self`); results are then
    /// inserted in provider order so the earlier-wins collision rule holds.
    pub async fn load_globals(&mut self, providers: &[Box<dyn EmoteProvider>]) {
        let fetched =
            futures_util::future::join_all(providers.iter().map(|p| p.load_global_shared())).await;
        for (provider, result) in providers.iter().zip(fetched) {
            match result {
                Ok(global) => {
                    let count = global.len();
                    for emote in global.iter() {
                        self.insert_global_shared(Arc::clone(emote));
                    }
                    tracing::info!("loaded {count} global {} emotes", provider.name());
                }
                Err(err) => {
                    tracing::warn!("failed to load global {} emotes: {err:#}", provider.name())
                }
            }
        }
    }

    /// Loads every provider's *channel* emotes for the channel, accumulating into
    /// this registry (globals already come shared). Earlier providers win name
    /// collisions. One provider failing is logged and does not abort the rest.
    ///
    /// The per-provider fetches run concurrently; results are inserted in provider
    /// order so the earlier-wins rule holds.
    ///
    /// Returns the number of providers that loaded without error.
    pub async fn load_providers(
        &mut self,
        providers: &[Box<dyn EmoteProvider>],
        channel: &str,
        fetch_id: &str,
    ) -> usize {
        let fetched = futures_util::future::join_all(
            providers.iter().map(|p| p.load_channel_shared(fetch_id)),
        )
        .await;
        let entry = self.per_channel.entry(channel.to_string()).or_default();
        entry.ensure_provider_order(
            providers
                .iter()
                .map(|p| EmoteProviderId::from_name(p.name())),
        );
        let mut loaded = 0;
        for (provider, result) in providers.iter().zip(fetched) {
            match result {
                Ok(channel_emotes) => {
                    let count = channel_emotes.len();
                    let layer = entry.layer_mut(EmoteProviderId::from_name(provider.name()));
                    layer.clear();
                    for emote in channel_emotes.iter() {
                        layer
                            .entry(emote.name.clone())
                            .or_insert_with(|| Arc::clone(emote));
                    }
                    tracing::debug!(
                        "loaded {count} channel {} emotes for {channel}",
                        provider.name()
                    );
                    loaded += 1;
                }
                Err(err) => {
                    tracing::warn!("failed to load {} emotes: {err:#}", provider.name())
                }
            }
        }
        entry.rebuild_merged();
        loaded
    }
}

/// Yields `(byte_offset, word)` for each whitespace-delimited word in `text`,
/// where `word` is a borrowed slice so its byte length maps back into `text`.
fn split_word_indices(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.split_whitespace()
        .map(move |word| (word.as_ptr() as usize - text.as_ptr() as usize, word))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bks_core::{Color, Emote};

    fn emote(name: &str) -> Emote {
        Emote {
            id: name.to_string(),
            name: name.to_string(),
            url: format!("https://cdn/{name}.webp"),
            animated: false,
            tooltip: Default::default(),
        }
    }

    fn kinds(elements: &[MessageElement]) -> Vec<String> {
        elements
            .iter()
            .map(|e| match e {
                MessageElement::Text { text, .. } => format!("T:{text}"),
                MessageElement::Emote(em) => format!("E:{}", em.name),
                _ => "?".into(),
            })
            .collect()
    }

    #[test]
    fn resolves_global_emote_in_text_run() {
        let mut reg = EmoteRegistry::new();
        reg.insert_global(emote("trsLove"));
        let els = reg.resolve_elements(
            "posty",
            vec![MessageElement::Text {
                text: "hello trsLove world".into(),
                color: None,
            }],
        );
        assert_eq!(kinds(&els), vec!["T:hello ", "E:trsLove", "T: world"]);
    }

    #[test]
    fn channel_emote_shadows_and_non_text_passes_through() {
        let mut reg = EmoteRegistry::new();
        reg.insert_channel("posty", emote("postySmash"));
        let els = reg.resolve_elements(
            "posty",
            vec![
                MessageElement::Emote(std::sync::Arc::new(emote("Kappa"))),
                MessageElement::Text {
                    text: "postySmash".into(),
                    color: Some(Color::rgb(1, 2, 3)),
                },
            ],
        );
        assert_eq!(kinds(&els), vec!["E:Kappa", "E:postySmash"]);
    }

    #[test]
    fn emotes_lists_channel_then_global_sorted_and_deduped() {
        let mut reg = EmoteRegistry::new();
        reg.insert_global(emote("Kappa"));
        reg.insert_global(emote("zzz"));
        reg.insert_channel("posty", emote("postySmash"));
        // A channel emote shadows the global of the same name.
        reg.insert_global(emote("postySmash"));

        let names: Vec<String> = reg.emotes("posty").iter().map(|e| e.name.clone()).collect();
        assert_eq!(names, vec!["Kappa", "postySmash", "zzz"]);
        // Another channel doesn't see posty's channel emotes.
        let other: Vec<String> = reg.emotes("other").iter().map(|e| e.name.clone()).collect();
        assert_eq!(other, vec!["Kappa", "postySmash", "zzz"]);
    }

    #[test]
    fn text_without_known_emotes_is_unchanged() {
        let mut reg = EmoteRegistry::new();
        reg.insert_global(emote("trsLove"));
        let els = reg.resolve_elements(
            "posty",
            vec![MessageElement::Text {
                text: "just plain words".into(),
                color: None,
            }],
        );
        assert_eq!(kinds(&els), vec!["T:just plain words"]);
    }

    #[test]
    fn live_mutations_upsert_rename_and_remove_without_clobbering_other_providers() {
        let mut bttv = emote("KEKW");
        bttv.id = "123".into();
        bttv.tooltip.provider = "BTTV".into();
        let mut seventv = emote("catJam");
        seventv.id = "123".into();
        seventv.tooltip.provider = "7TV".into();

        let mut reg = EmoteRegistry::new();
        reg.insert_channel("chan", bttv);
        reg.upsert_channel_emote("chan", seventv);

        assert_eq!(
            reg.rename_channel_emote_by_id("chan", "7TV", "123", "catJAM")
                .as_deref(),
            Some("catJam")
        );
        assert!(reg.resolve("chan", "catJam").is_none());
        assert_eq!(
            reg.resolve("chan", "catJAM").unwrap().tooltip.provider,
            "7TV"
        );
        // BTTV emote sharing the same raw id must stay untouched.
        assert_eq!(
            reg.resolve("chan", "KEKW").unwrap().tooltip.provider,
            "BTTV"
        );

        assert_eq!(
            reg.remove_channel_emote_by_id("chan", "7TV", "123")
                .as_deref(),
            Some("catJAM")
        );
        assert!(reg.resolve("chan", "catJAM").is_none());
        assert!(reg.resolve("chan", "KEKW").is_some());
    }

    #[test]
    fn replace_provider_channel_emotes_swaps_only_target_provider() {
        let mut ffz = emote("KEKW");
        ffz.tooltip.provider = "FFZ".into();
        let mut old_stv = emote("Old7TV");
        old_stv.tooltip.provider = "7TV".into();
        let mut reg = EmoteRegistry::new();
        reg.insert_channel("chan", ffz);
        reg.insert_channel("chan", old_stv);

        let mut new_stv = emote("New7TV");
        new_stv.tooltip.provider = "7TV".into();
        let mut colliding = emote("KEKW");
        colliding.id = "stv_kekw".into();
        colliding.tooltip.provider = "7TV".into();
        reg.replace_provider_channel_emotes("chan", "7TV", vec![new_stv, colliding]);

        assert!(reg.resolve("chan", "Old7TV").is_none());
        assert!(reg.resolve("chan", "New7TV").is_some());
        assert_eq!(reg.resolve("chan", "KEKW").unwrap().tooltip.provider, "FFZ");
    }

    fn provider_emote(provider: &str, id: &str, name: &str) -> Emote {
        Emote {
            id: id.into(),
            name: name.into(),
            url: format!("https://cdn/{provider}/{id}.webp"),
            animated: false,
            tooltip: bks_core::EmoteTooltip {
                provider: provider.into(),
                author: None,
            },
        }
    }

    #[test]
    fn removing_higher_priority_emote_resurfaces_shadowed_lower_priority_emote() {
        let mut reg = EmoteRegistry::new();
        // Establish 7TV as higher priority than BTTV and FFZ.
        reg.insert_channel("chan", provider_emote("7TV", "stv_1", "KEKW"));
        reg.insert_channel("chan", provider_emote("BTTV", "bttv_1", "KEKW"));
        reg.insert_channel("chan", provider_emote("FFZ", "ffz_1", "KEKW"));

        assert_eq!(reg.resolve("chan", "KEKW").unwrap().id, "stv_1");

        // Removing 7TV's KEKW resurfaces BTTV's shadowed KEKW.
        assert_eq!(
            reg.remove_channel_emote_by_id("chan", "7TV", "stv_1")
                .as_deref(),
            Some("KEKW")
        );
        assert_eq!(reg.resolve("chan", "KEKW").unwrap().id, "bttv_1");

        // Removing BTTV's KEKW resurfaces FFZ's shadowed KEKW.
        assert_eq!(
            reg.remove_channel_emote_by_id("chan", "BTTV", "bttv_1")
                .as_deref(),
            Some("KEKW")
        );
        assert_eq!(reg.resolve("chan", "KEKW").unwrap().id, "ffz_1");
    }

    #[test]
    fn replacing_higher_priority_provider_overrides_and_resurfaces_lower_priority_emotes() {
        let mut reg = EmoteRegistry::new();
        // 7TV is higher priority than BTTV.
        reg.replace_provider_channel_emotes(
            "chan",
            "7TV",
            vec![provider_emote("7TV", "stv_old", "Only7TV")],
        );
        reg.replace_provider_channel_emotes(
            "chan",
            "BTTV",
            vec![provider_emote("BTTV", "bttv_kekw", "KEKW")],
        );
        assert_eq!(reg.resolve("chan", "KEKW").unwrap().id, "bttv_kekw");

        // Higher-priority 7TV adds a colliding KEKW -> must override BTTV's KEKW.
        reg.replace_provider_channel_emotes(
            "chan",
            "7TV",
            vec![provider_emote("7TV", "stv_kekw", "KEKW")],
        );
        assert_eq!(reg.resolve("chan", "KEKW").unwrap().id, "stv_kekw");

        // Replacing 7TV with a set that no longer contains KEKW resurfaces BTTV's KEKW.
        reg.replace_provider_channel_emotes(
            "chan",
            "7TV",
            vec![provider_emote("7TV", "stv_new", "BrandNew")],
        );
        assert_eq!(reg.resolve("chan", "KEKW").unwrap().id, "bttv_kekw");
        assert_eq!(reg.resolve("chan", "BrandNew").unwrap().id, "stv_new");
    }

    #[test]
    fn renaming_higher_priority_emote_resurfaces_old_name_and_shadows_new_name() {
        let mut reg = EmoteRegistry::new();
        reg.insert_channel("chan", provider_emote("7TV", "stv_1", "Alpha"));
        reg.insert_channel("chan", provider_emote("BTTV", "bttv_a", "Alpha"));
        reg.insert_channel("chan", provider_emote("BTTV", "bttv_b", "Beta"));

        assert_eq!(reg.resolve("chan", "Alpha").unwrap().id, "stv_1");
        assert_eq!(reg.resolve("chan", "Beta").unwrap().id, "bttv_b");

        assert_eq!(
            reg.rename_channel_emote_by_id("chan", "7TV", "stv_1", "Beta")
                .as_deref(),
            Some("Alpha")
        );
        // Old name resurfaces BTTV's Alpha; new name is now shadowed by higher-priority 7TV.
        assert_eq!(reg.resolve("chan", "Alpha").unwrap().id, "bttv_a");
        assert_eq!(reg.resolve("chan", "Beta").unwrap().id, "stv_1");
    }

    #[test]
    fn provider_layer_ownership_does_not_depend_on_tooltip_string() {
        let mut reg = EmoteRegistry::new();
        let mut stv = provider_emote("Custom Tooltip Label", "e1", "Wave");
        stv.tooltip.provider = "Localized 7TV Label".into();
        reg.replace_provider_channel_emotes("chan", "7TV", vec![stv]);
        assert_eq!(reg.resolve("chan", "Wave").unwrap().id, "e1");

        // Removal by provider id ("7TV") works regardless of hover tooltip text.
        assert_eq!(
            reg.remove_channel_emote_by_id("chan", "7TV", "e1")
                .as_deref(),
            Some("Wave")
        );
        assert!(reg.resolve("chan", "Wave").is_none());
        assert!(reg.is_empty());
    }
}
