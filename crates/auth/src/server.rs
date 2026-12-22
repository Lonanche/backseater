//! A throwaway local HTTP server used as the OAuth redirect target. The
//! Twitch (implicit), Kick (authorization-code + PKCE), and YouTube
//! (authorization-code + PKCE) flows redirect the browser to
//! `http://localhost:<port>` or `http://127.0.0.1:<port>`; this captures the
//! single redirect request and returns its parameters, then serves a "you can
//! close this tab" page.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use anyhow::{Context, anyhow};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Wait at most this long for the user to approve in the browser.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

/// Loopback listener bound to `127.0.0.1` and (when available) `[::1]` on the
/// same port so `http://localhost:<port>` redirects succeed whether the browser
/// resolves `localhost` to IPv4 or IPv6.
pub struct LoopbackListener {
    v4: TcpListener,
    v6: Option<TcpListener>,
}

impl LoopbackListener {
    /// Returns the IPv4 loopback socket address.
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.v4.local_addr()
    }

    #[cfg(test)]
    fn local_addr_v6(&self) -> Option<SocketAddr> {
        self.v6.as_ref().and_then(|l| l.local_addr().ok())
    }

    async fn accept(&self) -> std::io::Result<(TcpStream, SocketAddr)> {
        match &self.v6 {
            Some(v6) => tokio::select! {
                res = self.v4.accept() => res,
                res = v6.accept() => res,
            },
            None => self.v4.accept().await,
        }
    }
}

/// Binds `127.0.0.1:port` and, when IPv6 loopback is available,
/// `[::1]:<bound_port>` for the OAuth redirect. Returned before opening the
/// browser so the server is ready for the redirect.
pub async fn bind(port: u16) -> anyhow::Result<LoopbackListener> {
    let v4 = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .with_context(|| format!("binding redirect server on port {port}"))?;
    let bound_port = v4
        .local_addr()
        .context("reading redirect server address")?
        .port();
    let v6 = match TcpListener::bind((Ipv6Addr::LOCALHOST, bound_port)).await {
        Ok(listener) => Some(listener),
        Err(err) => {
            tracing::debug!(
                "IPv6 loopback bind on [::1]:{bound_port} unavailable, falling back to IPv4 only: {err}"
            );
            None
        }
    };
    Ok(LoopbackListener { v4, v6 })
}

/// Waits (up to the login timeout) for the redirect and returns its parameters
/// as `(key, value)` pairs. If `forward_fragment` is true, the first request is
/// served a page that POSTs the URL `#fragment` back to us (needed for the
/// implicit flow, where the token is in the fragment and never reaches the
/// server — a POST body also keeps it out of browser history); otherwise the
/// query string is read directly.
///
/// Only completes once a request carries either a matching `expected_state` +
/// non-empty `expected_param` or a provider `error` (without a conflicting
/// `state`). Unrelated local probes receive `400`/`404` without aborting the
/// login.
pub async fn wait_for_redirect(
    listener: &LoopbackListener,
    forward_fragment: bool,
    expected_state: &str,
    expected_param: &str,
) -> anyhow::Result<Vec<(String, String)>> {
    tokio::time::timeout(
        LOGIN_TIMEOUT,
        accept(listener, forward_fragment, expected_state, expected_param),
    )
    .await
    .map_err(|_| anyhow!("login timed out after {}s", LOGIN_TIMEOUT.as_secs()))?
}

/// Per-connection I/O timeout so a stalled browser preconnect or idle socket
/// cannot linger forever or consume a connection slot indefinitely.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Upper bound on concurrently handled sockets on the local loopback listener
/// so speculative browser preconnects cannot stall the real OAuth redirect
/// while still bounding task count.
const MAX_CONCURRENT_CONNS: usize = 32;

async fn accept(
    listener: &LoopbackListener,
    forward_fragment: bool,
    expected_state: &str,
    expected_param: &str,
) -> anyhow::Result<Vec<(String, String)>> {
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept(), if tasks.len() < MAX_CONCURRENT_CONNS => {
                let (stream, _) = accepted.context("accepting redirect")?;
                tasks.spawn(handle_connection(
                    stream,
                    forward_fragment,
                    expected_state.to_string(),
                    expected_param.to_string(),
                ));
            }
            Some(joined) = tasks.join_next(), if !tasks.is_empty() => {
                match joined {
                    Ok(Some(params)) => {
                        tasks.abort_all();
                        return Ok(params);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        tracing::warn!("redirect handler task failed: {err}");
                    }
                }
            }
        }
    }
}

enum RedirectMatch {
    /// Matches `expected_state` and contains a non-empty `expected_param`.
    Success,
    /// Provider returned an explicit `error` parameter (with matching or omitted `state`).
    ProviderError,
    /// Unrelated probe, mismatched/missing `state`, or missing `expected_param`.
    Ignore,
}

fn classify_redirect(
    params: &[(String, String)],
    expected_state: &str,
    expected_param: &str,
) -> RedirectMatch {
    let get = |key: &str| {
        params
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    };
    let state = get("state");
    if get("error").is_some_and(|e| !e.is_empty()) {
        if state.is_none() || state == Some(expected_state) {
            return RedirectMatch::ProviderError;
        }
        return RedirectMatch::Ignore;
    }
    if state == Some(expected_state) && get(expected_param).is_some_and(|v| !v.is_empty()) {
        return RedirectMatch::Success;
    }
    RedirectMatch::Ignore
}

async fn finish_redirect_params(
    stream: &mut TcpStream,
    params: Vec<(String, String)>,
    expected_state: &str,
    expected_param: &str,
) -> Option<Vec<(String, String)>> {
    match classify_redirect(&params, expected_state, expected_param) {
        RedirectMatch::Success => {
            let _ = tokio::time::timeout(READ_TIMEOUT, respond(stream, done_page())).await;
            Some(params)
        }
        RedirectMatch::ProviderError => {
            let _ =
                tokio::time::timeout(READ_TIMEOUT, respond_error_html(stream, error_page())).await;
            Some(params)
        }
        RedirectMatch::Ignore => {
            let _ = tokio::time::timeout(READ_TIMEOUT, respond_bad_request(stream)).await;
            None
        }
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    forward_fragment: bool,
    expected_state: String,
    expected_param: String,
) -> Option<Vec<(String, String)>> {
    let request = match tokio::time::timeout(READ_TIMEOUT, read_request(&mut stream)).await {
        Ok(Ok(req)) => req,
        // Speculative browser preconnects frequently open and close without
        // sending bytes; ignore them instead of aborting the login.
        Ok(Err(err)) => {
            tracing::debug!("ignoring malformed/closed redirect connection: {err:#}");
            return None;
        }
        Err(_) => {
            tracing::debug!("ignoring stalled redirect connection");
            return None;
        }
    };

    // Ignore browser favicon/asset probes so they never terminate auth-code
    // flows early with empty params.
    let path = request
        .target
        .split_once('?')
        .map_or(request.target.as_str(), |(p, _)| p);
    if path != "/" {
        let _ = tokio::time::timeout(READ_TIMEOUT, respond_not_found(&mut stream)).await;
        return None;
    }

    // Implicit flow: the bootstrap page POSTs the fragment's parameters as
    // the request body (a fetch, not a reload — so the token never becomes a
    // GET URL that lands in browser history).
    if request.method == "POST" {
        if !forward_fragment {
            let _ = tokio::time::timeout(READ_TIMEOUT, respond_bad_request(&mut stream)).await;
            return None;
        }
        let params = parse_pairs(&request.body);
        return finish_redirect_params(&mut stream, params, &expected_state, &expected_param).await;
    }

    if request.method != "GET" {
        let _ = tokio::time::timeout(READ_TIMEOUT, respond_bad_request(&mut stream)).await;
        return None;
    }

    let params = parse_query(&request.target);
    if !params.is_empty() {
        return finish_redirect_params(&mut stream, params, &expected_state, &expected_param).await;
    }

    if forward_fragment {
        // Implicit flow: nothing in the query yet — serve the page that
        // forwards the fragment back to us as a POST.
        let _ = tokio::time::timeout(READ_TIMEOUT, respond(&mut stream, bootstrap_page())).await;
    } else {
        // Auth-code flow received a bare `GET /` without query params —
        // ignore it and keep waiting for the real OAuth redirect.
        let _ = tokio::time::timeout(READ_TIMEOUT, respond_not_found(&mut stream)).await;
    }
    None
}

/// A minimally-parsed HTTP request: method + target from the request line, plus
/// the body (for the fragment-forwarding POST).
struct Request {
    method: String,
    target: String,
    body: String,
}

/// Reads one HTTP request off `stream`: until the blank line ending the headers
/// (a request can arrive split across TCP segments — a single `read` is not
/// enough), then `Content-Length` more bytes of body. Sizes are capped; this
/// only ever serves the one OAuth redirect.
async fn read_request(stream: &mut TcpStream) -> anyhow::Result<Request> {
    const MAX: usize = 64 * 1024;
    let mut buf: Vec<u8> = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        anyhow::ensure!(buf.len() < MAX, "request headers too large");
        let n = stream.read(&mut tmp).await.context("reading request")?;
        anyhow::ensure!(n > 0, "connection closed mid-request");
        buf.extend_from_slice(&tmp[..n]);
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next().unwrap_or("").split_whitespace();
    let method = request_line.next().unwrap_or("").to_string();
    let target = request_line.next().unwrap_or("/").to_string();
    let content_length = match lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
    {
        Some((_, v)) => v
            .trim()
            .parse::<usize>()
            .context("invalid Content-Length header")?,
        None => 0,
    };
    anyhow::ensure!(content_length <= MAX, "request body too large");

    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = stream
            .read(&mut tmp)
            .await
            .context("reading request body")?;
        anyhow::ensure!(
            n > 0,
            "connection closed before full request body ({} of {} bytes received)",
            body.len(),
            content_length
        );
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);
    Ok(Request {
        method,
        target,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

fn parse_query(target: &str) -> Vec<(String, String)> {
    match target.split_once('?') {
        Some((_, query)) => parse_pairs(query),
        None => Vec::new(),
    }
}

/// Parses `k=v&k2=v2` pairs (a query string or a forwarded fragment body),
/// percent-decoding keys and values once.
fn parse_pairs(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            Some((percent_decode(k), percent_decode(v)))
        })
        .collect()
}

/// Decodes `%XX` escapes and `+` in a query/form parameter value.
pub(crate) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 3;
                        continue;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b'+' => out.push(b' '),
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn respond(stream: &mut TcpStream, body: &str) -> anyhow::Result<()> {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

async fn respond_not_found(stream: &mut TcpStream) -> anyhow::Result<()> {
    stream
        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .await?;
    stream.flush().await?;
    Ok(())
}

async fn respond_bad_request(stream: &mut TcpStream) -> anyhow::Result<()> {
    stream
        .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .await?;
    stream.flush().await?;
    Ok(())
}

async fn respond_error_html(stream: &mut TcpStream, body: &str) -> anyhow::Result<()> {
    let response = format!(
        "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

fn bootstrap_page() -> &'static str {
    // The token arrives in the URL fragment. Forward it as a POST body and
    // scrub the fragment from the tab's URL/history via `history.replaceState`.
    "<!doctype html><meta charset=utf-8><title>Backseater login</title>\
     <body style=\"background:#111;color:#eee;font-family:sans-serif\">\
     <p>Finishing login…</p>\
     <script>\
     if (location.hash) {\
       var frag = location.hash.slice(1);\
       try { history.replaceState(null, '', '/'); } catch (e) {}\
       fetch('/', {method:'POST', body: frag})\
         .then(function(r){\
           document.body.textContent = r.ok\
             ? 'Logged in. You can close this tab and return to Backseater.'\
             : 'Login failed or was cancelled. You can close this tab and return to Backseater.';\
         })\
         .catch(function(){ document.body.textContent = 'Login failed. Return to Backseater and try again.'; });\
     } else {\
       document.body.textContent = 'Nothing to finish. You can close this tab.';\
     }\
     </script></body>"
}

fn done_page() -> &'static str {
    "<!doctype html><meta charset=utf-8><title>Backseater login</title>\
     <body style=\"background:#111;color:#eee;font-family:sans-serif\">\
     <p>Logged in. You can close this tab and return to Backseater.</p></body>"
}

fn error_page() -> &'static str {
    "<!doctype html><meta charset=utf-8><title>Backseater login failed</title>\
     <body style=\"background:#111;color:#eee;font-family:sans-serif\">\
     <p>Login failed or was cancelled. You can close this tab and return to Backseater.</p></body>"
}

/// A random URL-safe token of `len` chars, for PKCE verifiers and OAuth `state`
/// values (both flows). `thread_rng` is a CSPRNG.
pub(crate) fn random_token(len: usize) -> String {
    use rand::Rng;
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";
    let mut rng = rand::thread_rng();
    (0..len)
        .map(|_| CHARS[rng.gen_range(0..CHARS.len())] as char)
        .collect()
}

/// A PKCE verifier + S256 challenge pair (RFC 7636).
pub(crate) struct PkcePair {
    pub verifier: String,
    pub challenge: String,
}

impl PkcePair {
    /// Generates a fresh 64-character CSPRNG verifier and its S256 challenge.
    pub(crate) fn generate() -> Self {
        Self::from_verifier(random_token(64))
    }

    /// Derives the S256 challenge (`base64url(SHA-256(verifier))`, no padding)
    /// from an explicit verifier.
    pub(crate) fn from_verifier(verifier: impl Into<String>) -> Self {
        use base64::Engine;
        use sha2::{Digest, Sha256};

        let verifier = verifier.into();
        let digest = Sha256::digest(verifier.as_bytes());
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
        Self {
            verifier,
            challenge,
        }
    }
}

/// The validated result of a loopback OAuth redirect.
pub(crate) struct RedirectOutcome {
    /// Value of the requested redirect parameter (`code` or `access_token`).
    pub value: String,
    /// Actual TCP port bound by the loopback server (useful when binding port `0`).
    pub port: u16,
}

/// Runs the browser loopback redirect portion of an OAuth login: binds
/// `127.0.0.1:port` (pass `0` for an OS-assigned ephemeral port), generates a
/// CSRF `state`, builds the authorize URL via `build_auth_url(bound_port, &state)`,
/// opens the browser, waits for the redirect, validates provider errors and
/// `state`, and extracts `expected_param`.
pub(crate) async fn run_redirect_flow(
    provider: &str,
    port: u16,
    forward_fragment: bool,
    expected_param: &str,
    build_auth_url: impl FnOnce(u16, &str) -> String,
) -> anyhow::Result<RedirectOutcome> {
    let listener = bind(port).await?;
    let bound_port = listener
        .local_addr()
        .context("reading redirect server address")?
        .port();
    let state = random_token(24);
    let auth_url = build_auth_url(bound_port, &state);

    open::that(&auth_url).with_context(|| format!("opening browser for {provider} login"))?;
    tracing::info!("opened browser for {provider} login; waiting for approval");

    let params = wait_for_redirect(&listener, forward_fragment, &state, expected_param).await?;
    let value = validate_redirect_params(provider, &params, &state, expected_param)?;
    Ok(RedirectOutcome {
        value,
        port: bound_port,
    })
}

fn validate_redirect_params(
    provider: &str,
    params: &[(String, String)],
    expected_state: &str,
    expected_param: &str,
) -> anyhow::Result<String> {
    let get = |key: &str| {
        params
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    };

    if let Some(err) = get("error") {
        let desc = get("error_description").unwrap_or_default();
        return Err(if desc.is_empty() {
            anyhow!("{provider} refused the login: {err}")
        } else {
            anyhow!("{provider} refused the login: {err} ({desc})")
        });
    }
    if get("state").as_deref() != Some(expected_state) {
        return Err(anyhow!("{provider} login state mismatch (possible CSRF)"));
    }
    get(expected_param).with_context(|| format!("no {expected_param} in {provider} redirect"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_pair_matches_rfc_7636_test_vector() {
        // RFC 7636 Appendix B.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let pair = PkcePair::from_verifier(verifier);
        assert_eq!(pair.verifier, verifier);
        assert_eq!(
            pair.challenge,
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn pkce_pair_generate_produces_valid_unique_pairs() {
        let a = PkcePair::generate();
        let b = PkcePair::generate();
        assert_eq!(a.verifier.len(), 64);
        assert!(
            a.verifier
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b'_' | b'~'))
        );
        assert_eq!(a.challenge.len(), 43);
        assert!(
            a.challenge
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        );
        assert_eq!(
            PkcePair::from_verifier(a.verifier.clone()).challenge,
            a.challenge
        );
        assert_ne!(a.verifier, b.verifier);
    }

    #[test]
    fn validate_redirect_params_checks_errors_state_and_param() {
        let ok = validate_redirect_params(
            "Kick",
            &[
                ("code".into(), "auth-code".into()),
                ("state".into(), "s1".into()),
            ],
            "s1",
            "code",
        )
        .unwrap();
        assert_eq!(ok, "auth-code");

        let denied = validate_redirect_params(
            "Twitch",
            &[
                ("error".into(), "access_denied".into()),
                ("error_description".into(), "user cancelled".into()),
            ],
            "s1",
            "access_token",
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            denied,
            "Twitch refused the login: access_denied (user cancelled)"
        );

        let denied_no_desc = validate_redirect_params(
            "YouTube",
            &[("error".into(), "access_denied".into())],
            "s1",
            "code",
        )
        .unwrap_err()
        .to_string();
        assert_eq!(denied_no_desc, "YouTube refused the login: access_denied");

        let csrf = validate_redirect_params(
            "Kick",
            &[
                ("code".into(), "auth-code".into()),
                ("state".into(), "wrong".into()),
            ],
            "s1",
            "code",
        )
        .unwrap_err()
        .to_string();
        assert!(csrf.contains("state mismatch"), "got: {csrf}");

        let missing =
            validate_redirect_params("YouTube", &[("state".into(), "s1".into())], "s1", "code")
                .unwrap_err()
                .to_string();
        assert_eq!(missing, "no code in YouTube redirect");
    }

    #[test]
    fn parse_pairs_decodes_percent_escapes() {
        let pairs = parse_pairs("code=4%2F0AbC&state=ok~1&error_description=user+denied");
        assert_eq!(
            pairs,
            vec![
                ("code".into(), "4/0AbC".into()),
                ("state".into(), "ok~1".into()),
                ("error_description".into(), "user denied".into()),
            ]
        );
    }

    #[tokio::test]
    async fn accept_handles_real_redirect_while_preconnect_sockets_stall() {
        let listener = bind(0).await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Open speculative browser preconnect sockets that send nothing and
        // stay open beyond the test timeout — sequential accept() would stall
        // 5s per socket before reading the real redirect.
        let _stalled_1 = TcpStream::connect(addr).await.unwrap();
        let _stalled_2 = TcpStream::connect(addr).await.unwrap();

        let server_task =
            tokio::spawn(async move { accept(&listener, false, "xyz", "code").await });

        // Give the accept loop a moment to accept the stalled sockets first.
        tokio::time::sleep(Duration::from_millis(50)).await;

        let mut real = TcpStream::connect(addr).await.unwrap();
        real.write_all(b"GET /?code=abc123&state=xyz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();

        let params = tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("real redirect must not be stalled by preconnect sockets")
            .unwrap()
            .unwrap();
        assert_eq!(
            params,
            vec![
                ("code".into(), "abc123".into()),
                ("state".into(), "xyz".into()),
            ]
        );

        let mut response = String::new();
        real.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"), "got: {response}");
        assert!(response.contains("Logged in."), "got: {response}");
    }

    #[tokio::test]
    async fn accept_implicit_flow_handles_bootstrap_and_post_with_stalled_socket() {
        let listener = bind(0).await.unwrap();
        let addr = listener.local_addr().unwrap();

        let _stalled = TcpStream::connect(addr).await.unwrap();
        let server_task =
            tokio::spawn(async move { accept(&listener, true, "st456", "access_token").await });
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Favicon probe should get 404 and not abort the flow.
        let mut fav = TcpStream::connect(addr).await.unwrap();
        fav.write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut fav_resp = String::new();
        fav.read_to_string(&mut fav_resp).await.unwrap();
        assert!(fav_resp.starts_with("HTTP/1.1 404 Not Found"));

        // Initial GET / serves the fragment-forwarding bootstrap page.
        let mut init = TcpStream::connect(addr).await.unwrap();
        init.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut init_resp = String::new();
        init.read_to_string(&mut init_resp).await.unwrap();
        assert!(init_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(init_resp.contains("location.hash"));

        // Bootstrap script POSTs the fragment body back.
        let body = "access_token=tok123&state=st456";
        let req = format!(
            "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut post = TcpStream::connect(addr).await.unwrap();
        post.write_all(req.as_bytes()).await.unwrap();

        let params = tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("implicit POST must complete without waiting on stalled socket")
            .unwrap()
            .unwrap();
        assert_eq!(
            params,
            vec![
                ("access_token".into(), "tok123".into()),
                ("state".into(), "st456".into()),
            ]
        );
    }

    #[tokio::test]
    async fn accept_ignores_unrelated_probes_and_wrong_state_until_real_redirect() {
        let listener = bind(0).await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server_task =
            tokio::spawn(async move { accept(&listener, false, "expected-state", "code").await });

        // 1) Unrelated query probe gets 400 and does NOT terminate accept().
        let mut probe = TcpStream::connect(addr).await.unwrap();
        probe
            .write_all(b"GET /?foo=bar HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut resp = String::new();
        probe.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request"), "got: {resp}");
        assert!(!resp.contains("Logged in."), "got: {resp}");

        // 2) Wrong state probe gets 400 and does NOT terminate accept().
        let mut wrong_state = TcpStream::connect(addr).await.unwrap();
        wrong_state
            .write_all(b"GET /?code=evil&state=wrong HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        resp.clear();
        wrong_state.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request"), "got: {resp}");

        // 3) Spoofed error with wrong state gets 400 and does NOT terminate accept().
        let mut spoof_err = TcpStream::connect(addr).await.unwrap();
        spoof_err
            .write_all(b"GET /?error=access_denied&state=wrong HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        resp.clear();
        spoof_err.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request"), "got: {resp}");

        // 4) Real redirect succeeds with 200 OK + Logged in.
        let mut real = TcpStream::connect(addr).await.unwrap();
        real.write_all(
            b"GET /?code=good123&state=expected-state HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await
        .unwrap();
        let params = tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("real redirect must complete")
            .unwrap()
            .unwrap();
        assert_eq!(
            params,
            vec![
                ("code".into(), "good123".into()),
                ("state".into(), "expected-state".into()),
            ]
        );
        resp.clear();
        real.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "got: {resp}");
        assert!(resp.contains("Logged in."), "got: {resp}");
    }

    #[tokio::test]
    async fn accept_serves_error_html_instead_of_logged_in_on_provider_error() {
        let listener = bind(0).await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server_task =
            tokio::spawn(async move { accept(&listener, false, "st1", "code").await });

        let mut req = TcpStream::connect(addr).await.unwrap();
        req.write_all(
            b"GET /?error=access_denied&error_description=denied&state=st1 HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await
        .unwrap();

        let params = tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("provider error must finish redirect wait")
            .unwrap()
            .unwrap();
        let err = validate_redirect_params("Kick", &params, "st1", "code")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "Kick refused the login: access_denied (denied)");

        let mut resp = String::new();
        req.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request"), "got: {resp}");
        assert!(
            !resp.contains("Logged in."),
            "provider error must not display 'Logged in.': {resp}"
        );
        assert!(
            resp.contains("Login failed or was cancelled"),
            "got: {resp}"
        );
    }

    #[tokio::test]
    async fn read_request_errors_on_truncated_post_body() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();

        let writer = tokio::spawn(async move {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            stream
                .write_all(
                    b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 40\r\n\r\naccess_token=partial",
                )
                .await
                .unwrap();
            let _ = stream.shutdown().await;
        });

        let (mut server_stream, _) = listener.accept().await.unwrap();
        let err = match read_request(&mut server_stream).await {
            Ok(_) => panic!("truncated POST body must return an error"),
            Err(err) => err,
        };
        assert!(
            err.to_string()
                .contains("connection closed before full request body"),
            "unexpected error: {err:#}"
        );
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn bind_accepts_ipv6_loopback_when_available_and_falls_back_to_ipv4() {
        let listener = bind(0).await.unwrap();
        if let Some(addr_v6) = listener.local_addr_v6() {
            let server_task =
                tokio::spawn(async move { accept(&listener, false, "v6st", "code").await });

            let mut client = TcpStream::connect(addr_v6).await.unwrap();
            client
                .write_all(b"GET /?code=v6code&state=v6st HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .unwrap();

            let params = tokio::time::timeout(Duration::from_secs(2), server_task)
                .await
                .expect("IPv6 loopback redirect must be accepted")
                .unwrap()
                .unwrap();
            assert_eq!(
                params,
                vec![
                    ("code".into(), "v6code".into()),
                    ("state".into(), "v6st".into()),
                ]
            );

            // Also verify graceful IPv4-only fallback when [::1]:port is already taken.
            let occupant = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await.unwrap();
            let port = occupant.local_addr().unwrap().port();
            if let Ok(fallback) = bind(port).await {
                assert!(fallback.local_addr_v6().is_none());
                assert_eq!(fallback.local_addr().unwrap().port(), port);
            }
        }
    }
}
