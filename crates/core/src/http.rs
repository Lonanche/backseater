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
