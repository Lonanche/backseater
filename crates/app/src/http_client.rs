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

/// GPUI [`HttpClient`] backed by `reqwest` + `rustls` on `bridge::runtime()`.
pub struct AppHttpClient {
    follow: reqwest::Client,
    no_redirect: reqwest::Client,
    user_agent: Option<HeaderValue>,
}

impl AppHttpClient {
    pub fn user_agent(agent: &str) -> anyhow::Result<Self> {
        let user_agent = HeaderValue::from_str(agent)?;
        let build = |policy: redirect::Policy| {
            reqwest::Client::builder()
                .use_rustls_tls()
                .user_agent(agent)
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(30))
                .redirect(policy)
                .build()
        };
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
                let bytes = resp.bytes().await?;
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
                .body(AsyncBody::from_bytes(bytes))
                .map_err(anyhow::Error::from)
        }
        .boxed()
    }
}
