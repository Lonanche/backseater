//! Process-wide pooled HTTP client for standard rustls REST APIs.

use std::sync::OnceLock;
use std::time::Duration;

/// Returns the shared [`reqwest::Client`] configured with rustls and sane
/// connect/request timeouts, pooling HTTP connections across crates.
pub fn shared_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .use_rustls_tls()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .build()
            .expect("building shared http client")
    })
}
