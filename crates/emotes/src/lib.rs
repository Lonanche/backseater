mod bttv;
mod event_api;
mod ffz;
mod http;
mod paints;
mod registry;
mod seventv;
mod seventv_api;

pub use bttv::BttvProvider;
pub use event_api::{EmoteSetDelta, SeventvRegistration, register_channel, register_emote_set};
pub use ffz::FfzProvider;
pub use http::invalidate_url;
pub use paints::{
    COSMETICS_TTL, Cosmetics, enabled as paints_enabled, resolve as resolve_cosmetics,
    set_enabled as set_paints_enabled,
};
pub use registry::{EmoteMap, EmoteRegistry};
pub use seventv::{SeventvChannelMeta, SeventvProvider};
pub use seventv_api::fetch_emote;

use std::sync::Arc;

use async_trait::async_trait;
use bks_core::Emote;

/// A source of chat emotes (7TV, BTTV, FFZ, ...). Implementors fetch a global
/// set and a per-channel set; [`EmoteRegistry`] merges several providers and
/// resolves words against the result. Adding a provider is implementing this
/// trait and pushing it into the bridge's provider list — nothing else changes.
// async-trait emits redundant #[must_use] attributes flagged by Clippy 1.99.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait EmoteProvider: Send + Sync {
    /// Short provider name for logs/UI, e.g. `"7TV"`.
    fn name(&self) -> &'static str;

    /// Emotes available in every channel.
    async fn load_global(&self) -> anyhow::Result<Vec<Emote>>;

    /// Emotes specific to one channel, addressed by the platform's channel id.
    async fn load_channel(&self, channel_id: &str) -> anyhow::Result<Vec<Emote>>;

    /// Shared `Arc`-backed global emote listing used by [`EmoteRegistry`] so
    /// cached hits and coalesced waiters avoid deep-cloning every `Emote`.
    async fn load_global_shared(&self) -> anyhow::Result<Arc<[Arc<Emote>]>> {
        Ok(self
            .load_global()
            .await?
            .into_iter()
            .map(Arc::new)
            .collect())
    }

    /// Shared `Arc`-backed channel emote listing used by [`EmoteRegistry`].
    async fn load_channel_shared(&self, channel_id: &str) -> anyhow::Result<Arc<[Arc<Emote>]>> {
        Ok(self
            .load_channel(channel_id)
            .await?
            .into_iter()
            .map(Arc::new)
            .collect())
    }
}
