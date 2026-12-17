//! Process-wide pooled HTTP client for standard rustls REST APIs.

use std::sync::OnceLock;
use std::time::Duration;

/// Returns a `reqwest::ClientBuilder` preconfigured with rustls and standard
/// connect/request timeouts.
pub fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .use_rustls_tls()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
}

/// Returns the shared [`reqwest::Client`] configured with rustls and sane
/// connect/request timeouts, pooling HTTP connections across crates.
pub fn shared_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        client_builder()
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 10 {
                    return attempt.error("too many redirects");
                }
                if attempt.previous().iter().any(|u| u.scheme() == "https")
                    && attempt.url().scheme() != "https"
                {
                    return attempt.error("refusing HTTPS to non-HTTPS redirect");
                }
                attempt.follow()
            }))
            .build()
            .expect("building shared http client")
    })
}

/// Returns a shared [`reqwest::Client`] with the same TLS and timeout settings
/// as [`shared_client`], but with redirects disabled
/// ([`reqwest::redirect::Policy::none`]).
///
/// Use this for OAuth token refreshes and other credential-bearing requests so
/// refresh tokens or client secrets are never replayed across redirects.
pub fn no_redirect_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("building no-redirect http client")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_and_no_redirect_clients_initialize_distinct_singletons() {
        let shared = shared_client();
        let no_redirect = no_redirect_client();
        assert!(!std::ptr::eq(shared, no_redirect));
        assert!(std::ptr::eq(shared, shared_client()));
        assert!(std::ptr::eq(no_redirect, no_redirect_client()));
    }
}
