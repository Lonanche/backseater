//! Local per-tab OBS chat overlay server, hub, and channel-model sinks.
//!
//! Each enabled tab attaches an [`OverlaySink`] to its shared
//! [`ChannelModel`](crate::channel_store::ChannelModel), applies the overlay's
//! own independent filters (`filter.rs`), encodes compact JSON frames once per
//! overlay (`wire.rs`), and publishes batched frames through [`OverlayHub`]
//! (`hub.rs`) to an embedded HTTP + WebSocket server (`server.rs`) on
//! `bridge::runtime()`.

pub mod filter;
pub mod hub;
pub mod server;
pub mod sink;
pub mod wire;

pub use hub::OverlayHub;
pub use server::{OverlayServerManager, ServerConfig, ServerStatus, detect_lan_ip};
pub use sink::OverlaySink;
