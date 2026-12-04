//! A throwaway local HTTP server used as the OAuth redirect target. Both the
//! Twitch (implicit) and Kick (authorization-code) flows redirect the browser
//! to `http://localhost:<port>`; this captures the single redirect request and
//! returns its query string, then serves a "you can close this tab" page.

use std::time::Duration;

use anyhow::{anyhow, Context};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Wait at most this long for the user to approve in the browser.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

/// Binds `127.0.0.1:port` for the OAuth redirect. Returned before opening the
/// browser so the server is ready for the redirect.
pub async fn bind(port: u16) -> anyhow::Result<TcpListener> {
    TcpListener::bind(("127.0.0.1", port))
        .await
        .with_context(|| format!("binding redirect server on port {port}"))
}

/// Waits (up to the login timeout) for the redirect and returns its parameters
/// as `(key, value)` pairs. If `forward_fragment` is true, the first request is
/// served a page that POSTs the URL `#fragment` back to us (needed for the
/// implicit flow, where the token is in the fragment and never reaches the
/// server — a POST body also keeps it out of browser history); otherwise the
/// query string is read directly.
pub async fn wait_for_redirect(
    listener: &TcpListener,
    forward_fragment: bool,
) -> anyhow::Result<Vec<(String, String)>> {
    tokio::time::timeout(LOGIN_TIMEOUT, accept(listener, forward_fragment))
        .await
        .map_err(|_| anyhow!("login timed out after {}s", LOGIN_TIMEOUT.as_secs()))?
}

/// Per-connection read timeout so a stalled browser preconnect or idle socket
/// cannot starve the real OAuth redirect until the full 300s login timeout.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

async fn accept(
    listener: &TcpListener,
    forward_fragment: bool,
) -> anyhow::Result<Vec<(String, String)>> {
    loop {
        let (mut stream, _) = listener.accept().await.context("accepting redirect")?;
        let request = match tokio::time::timeout(READ_TIMEOUT, read_request(&mut stream)).await {
            Ok(Ok(req)) => req,
            // Speculative browser preconnects frequently open and close without
            // sending bytes; ignore them instead of aborting the login.
            Ok(Err(err)) => {
                tracing::debug!("ignoring malformed/closed redirect connection: {err:#}");
                continue;
            }
            Err(_) => {
                tracing::debug!("ignoring stalled redirect connection");
                continue;
            }
        };

        // Ignore browser favicon/asset probes so they never terminate auth-code
        // flows early with empty params.
        let path = request
            .target
            .split_once('?')
            .map_or(request.target.as_str(), |(p, _)| p);
        if path != "/" {
            let _ = respond_not_found(&mut stream).await;
            continue;
        }

        // Implicit flow: the bootstrap page POSTs the fragment's parameters as
        // the request body (a fetch, not a reload — so the token never becomes a
        // GET URL that lands in browser history).
        if request.method == "POST" {
            let params = parse_pairs(&request.body);
            let _ = respond(&mut stream, done_page()).await;
            if !params.is_empty() {
                return Ok(params);
            }
            continue;
        }

        let params = parse_query(&request.target);
        if !params.is_empty() {
            let _ = respond(&mut stream, done_page()).await;
            return Ok(params);
        }

        if forward_fragment {
            // Implicit flow: nothing in the query yet — serve the page that
            // forwards the fragment back to us as a POST.
            let _ = respond(&mut stream, bootstrap_page()).await;
        } else {
            // Auth-code flow received a bare `GET /` without query params —
            // ignore it and keep waiting for the real OAuth redirect.
            let _ = respond_not_found(&mut stream).await;
        }
    }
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
    let content_length = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    anyhow::ensure!(content_length <= MAX, "request body too large");

    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = stream
            .read(&mut tmp)
            .await
            .context("reading request body")?;
        if n == 0 {
            break;
        }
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
         .then(function(){ document.body.textContent = 'Logged in. You can close this tab and return to Backseater.'; })\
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

/// RFC 3986 percent-encoding for OAuth query parameter values.
pub fn urlencode(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urlencode_encodes_reserved_characters() {
        assert_eq!(
            urlencode("http://localhost:38276/?a=1&b=2+3%4"),
            "http%3A%2F%2Flocalhost%3A38276%2F%3Fa%3D1%26b%3D2%2B3%254"
        );
        assert_eq!(
            urlencode("chat:read chat:edit"),
            "chat%3Aread%20chat%3Aedit"
        );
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
}
