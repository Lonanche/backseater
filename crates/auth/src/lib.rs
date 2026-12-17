//! OAuth login for authenticated chat + moderation, per platform.
//!
//! - [`twitch`]: implicit flow, no client secret — a built-in Client ID works
//!   out of the box.
//! - [`kick`]: authorization-code flow with PKCE; the token exchange needs a
//!   client secret, which a small Cloudflare Worker broker holds (see `worker/`)
//!   so it never ships in the binary.
//! - [`youtube`]: Google's desktop authorization-code + PKCE flow (a public
//!   client — no broker).
//!
//! All three run a throwaway local HTTP server ([`server`]) as the redirect
//! target and persist credentials via [`store`] (the OS keyring on Windows).

pub mod kick;
mod server;
/// Persistence: JSON files in the OS config dir (`<config>/backseater/`) for app
/// data like the tab list; the OS keyring for credentials (`*_secret` fns).
pub mod store;
pub mod twitch;
pub mod youtube;

/// Generates a URL-safe random token of `len` characters using the CSPRNG.
pub fn random_token(len: usize) -> String {
    server::random_token(len)
}

/// The `reqwest::Client` for all auth-side requests (token validation, broker
/// exchange, user lookup), with timeouts and redirects disabled so OAuth
/// tokens/codes/verifiers are never replayed across redirects.
pub(crate) fn http_client() -> reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            bks_core::http::client_builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("building auth http client")
        })
        .clone()
}
