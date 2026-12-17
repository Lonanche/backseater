//! Thin [`gpui::http_client::HttpClient`] adapter over our own `reqwest::Client`
//! (rustls-tls), driven on [`crate::bridge::runtime`].
//!
//! Replacing Zed's `reqwest_client` crate drops `zed-reqwest`, `http_client_tls`,
//! and `aws-lc-rs`/`aws-lc-sys` from the build — leaving a single `rustls + ring`
//! stack for all non-impersonated HTTP/WebSocket traffic — and avoids its
//! single-threaded tokio runtime bottleneck.

use std::mem;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::{AsyncReadExt as _, FutureExt as _};
use gpui::http_client::{self, AsyncBody, HttpClient, RedirectPolicy, Url};
use reqwest::header::HeaderValue;
use reqwest::redirect;

/// Maximum HTTP response body buffered in memory (32 MiB) so a misbehaving or
/// malicious endpoint cannot trigger unbounded OOM.
const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Builds a `reqwest::ClientBuilder` with the app's shared rustls TLS stack,
/// user-agent, and connect/request timeouts. Callers layer on their redirect
/// policy (e.g. standard follow, no-follow, or SSRF-checked image redirects).
pub(crate) fn base_client_builder(agent: &str) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .use_rustls_tls()
        .user_agent(agent)
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
}

/// Reads `resp`'s body while enforcing a hard `limit` in bytes (checking both
/// `Content-Length` upfront and streaming chunks as they arrive).
pub(crate) async fn read_response_bytes_capped(
    mut resp: reqwest::Response,
    limit: usize,
) -> anyhow::Result<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        anyhow::ensure!(
            len <= limit as u64,
            "http response body too large ({len} bytes, limit {limit})"
        );
    }
    let initial_cap = resp
        .content_length()
        .and_then(|n| usize::try_from(n).ok())
        .map(|n| n.min(limit).min(256 * 1024))
        .unwrap_or(0);
    let mut bytes = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp.chunk().await? {
        anyhow::ensure!(
            bytes.len().saturating_add(chunk.len()) <= limit,
            "http response body exceeds {limit} bytes"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// GPUI [`HttpClient`] backed by `reqwest` + `rustls` on `bridge::runtime()`.
pub struct AppHttpClient {
    follow: reqwest::Client,
    no_redirect: reqwest::Client,
    user_agent: Option<HeaderValue>,
}

impl AppHttpClient {
    pub fn user_agent(agent: &str) -> anyhow::Result<Self> {
        let user_agent = HeaderValue::from_str(agent)?;
        let build = |policy: redirect::Policy| base_client_builder(agent).redirect(policy).build();
        Ok(Self {
            follow: build(redirect::Policy::limited(10))?,
            no_redirect: build(redirect::Policy::none())?,
            user_agent: Some(user_agent),
        })
    }
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl HttpClient for AppHttpClient {
    fn user_agent(&self) -> Option<&HeaderValue> {
        self.user_agent.as_ref()
    }

    fn proxy(&self) -> Option<&Url> {
        None
    }

    fn send(
        &self,
        req: http_client::http::Request<AsyncBody>,
    ) -> BoxFuture<'static, anyhow::Result<http_client::Response<AsyncBody>>> {
        let (parts, body) = req.into_parts();
        let client = match parts.extensions.get::<RedirectPolicy>() {
            Some(RedirectPolicy::NoFollow) => self.no_redirect.clone(),
            _ => self.follow.clone(),
        };

        async move {
            let body_bytes: Vec<u8> = match body.0 {
                http_client::Inner::Empty => Vec::new(),
                http_client::Inner::Bytes(cursor) => cursor.into_inner().to_vec(),
                http_client::Inner::AsyncReader(mut reader) => {
                    let mut buf = Vec::new();
                    reader.read_to_end(&mut buf).await?;
                    buf
                }
            };

            let mut request = client
                .request(parts.method, parts.uri.to_string())
                .headers(parts.headers);
            if !body_bytes.is_empty() {
                request = request.body(body_bytes);
            }

            let join = crate::bridge::runtime().spawn(async move {
                let mut resp = request.send().await?;
                let status = resp.status().as_u16();
                let version = resp.version();
                let headers = mem::take(resp.headers_mut());
                let bytes = read_response_bytes_capped(resp, MAX_RESPONSE_BYTES).await?;
                anyhow::Ok((status, version, headers, bytes))
            });
            let _abort = AbortOnDrop(join.abort_handle());
            let (status, version, headers, bytes) = join.await??;

            let mut builder = http_client::http::Response::builder()
                .status(status)
                .version(version);
            if let Some(dst) = builder.headers_mut() {
                *dst = headers;
            }
            builder
                .body(AsyncBody::from(bytes))
                .map_err(anyhow::Error::from)
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn mock_response(header: &str, body: Vec<u8>) -> reqwest::Response {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let header = header.to_string();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 512];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = socket.read(&mut buf).await.unwrap();
                if n == 0 {
                    return;
                }
                req.extend_from_slice(&buf[..n]);
            }
            if socket.write_all(header.as_bytes()).await.is_ok() {
                let _ = socket.write_all(&body).await;
            }
        });
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
            .get(format!("http://{addr}"))
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn read_response_bytes_capped_enforces_limit_with_and_without_content_length() {
        let resp = mock_response("HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n", vec![]).await;
        assert!(read_response_bytes_capped(resp, 64).await.is_err());

        let chunked = b"41\r\n"
            .iter()
            .copied()
            .chain([b'a'; 65])
            .chain(*b"\r\n0\r\n\r\n")
            .collect();
        let resp = mock_response(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
            chunked,
        )
        .await;
        assert!(read_response_bytes_capped(resp, 64).await.is_err());

        let resp = mock_response(
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n",
            b"hello".to_vec(),
        )
        .await;
        assert_eq!(
            read_response_bytes_capped(resp, 64).await.unwrap(),
            b"hello"
        );
    }
}
