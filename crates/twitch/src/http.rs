//! Shared `reqwest::Client` for Twitch-side REST calls (Helix, IVR, badges, history).

pub(crate) fn client() -> reqwest::Client {
    bks_core::http::shared_client().clone()
}
