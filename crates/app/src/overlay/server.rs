//! Local HTTP + WebSocket server for per-tab OBS overlays.

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, broadcast, watch};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;

use super::hub::OverlayHub;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const HEADER_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONCURRENT_CONNECTIONS: usize = 64;

const OVERLAY_HTML_TEMPLATE: &str = include_str!("assets/overlay.html");
const OVERLAY_CSS: &str = include_str!("assets/overlay.css");
const OVERLAY_JS: &str = include_str!("assets/overlay.js");

fn overlay_html() -> &'static str {
    static HTML: OnceLock<String> = OnceLock::new();
    HTML.get_or_init(|| {
        OVERLAY_HTML_TEMPLATE
            .replace("/*__OVERLAY_CSS__*/", OVERLAY_CSS)
            .replace("/*__OVERLAY_JS__*/", OVERLAY_JS)
    })
}

/// Desired overlay server configuration derived from global settings and active overlays.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerConfig {
    pub lan: bool,
    pub port: u16,
}

/// Live status reported back to the UI.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum ServerStatus {
    #[default]
    Stopped,
    Running {
        bind_addr: SocketAddr,
        lan_ip: Option<IpAddr>,
    },
    Error(String),
}

/// Manages a single serialized server controller task on `bridge::runtime()`.
pub struct OverlayServerManager {
    desired: Option<ServerConfig>,
    tx: Option<watch::Sender<Option<ServerConfig>>>,
    status: Arc<RwLock<ServerStatus>>,
}

impl OverlayServerManager {
    pub fn new() -> Self {
        Self {
            desired: None,
            tx: None,
            status: Arc::new(RwLock::new(ServerStatus::Stopped)),
        }
    }

    pub fn status(&self) -> ServerStatus {
        self.status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Updates the desired server state; spawns the controller task lazily on first start.
    pub fn sync(
        &mut self,
        desired: Option<ServerConfig>,
        hub: Arc<OverlayHub>,
        on_status: impl Fn() + Send + Sync + 'static,
    ) {
        if self.desired == desired {
            return;
        }
        self.desired = desired.clone();
        if let Some(tx) = &self.tx {
            let _ = tx.send(desired);
            return;
        }
        if desired.is_none() {
            return;
        }
        let (tx, rx) = watch::channel(desired);
        self.tx = Some(tx);
        let status = Arc::clone(&self.status);
        let on_status: Arc<dyn Fn() + Send + Sync> = Arc::new(on_status);
        crate::bridge::runtime().spawn(controller_loop(rx, hub, status, on_status));
    }
}

impl Default for OverlayServerManager {
    fn default() -> Self {
        Self::new()
    }
}

async fn controller_loop(
    mut rx: watch::Receiver<Option<ServerConfig>>,
    hub: Arc<OverlayHub>,
    status: Arc<RwLock<ServerStatus>>,
    on_status: Arc<dyn Fn() + Send + Sync>,
) {
    let set_status = |next: ServerStatus| {
        let changed = {
            let mut guard = status.write().unwrap_or_else(|e| e.into_inner());
            if *guard != next {
                *guard = next;
                true
            } else {
                false
            }
        };
        if changed {
            on_status();
        }
    };

    loop {
        let current = rx.borrow_and_update().clone();
        match current {
            None => {
                set_status(ServerStatus::Stopped);
                if rx.changed().await.is_err() {
                    break;
                }
            }
            Some(cfg) => {
                let bind_ip = if cfg.lan { "0.0.0.0" } else { "127.0.0.1" };
                match TcpListener::bind((bind_ip, cfg.port)).await {
                    Ok(listener) => {
                        let bind_addr = listener
                            .local_addr()
                            .unwrap_or_else(|_| ([127, 0, 0, 1], cfg.port).into());
                        let lan_ip = if cfg.lan { detect_lan_ip() } else { None };
                        set_status(ServerStatus::Running { bind_addr, lan_ip });
                        let (shutdown_tx, shutdown_rx) = watch::channel(false);
                        let conn_limit = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
                        let mut accept_backoff = Duration::from_millis(10);
                        loop {
                            tokio::select! {
                                changed = rx.changed() => {
                                    let _ = shutdown_tx.send(true);
                                    drop(listener);
                                    if changed.is_err() {
                                        return;
                                    }
                                    break;
                                }
                                accepted = listener.accept() => {
                                    match accepted {
                                        Ok((stream, _peer)) => {
                                            accept_backoff = Duration::from_millis(10);
                                            if let Ok(permit) = Arc::clone(&conn_limit).try_acquire_owned() {
                                                let hub = Arc::clone(&hub);
                                                let cfg = cfg.clone();
                                                let shutdown = shutdown_rx.clone();
                                                tokio::spawn(async move {
                                                    let _permit = permit;
                                                    handle_connection(stream, cfg, hub, shutdown).await;
                                                });
                                            }
                                        }
                                        Err(err) => {
                                            tracing::warn!("overlay server accept failed: {err}");
                                            let wait = accept_backoff;
                                            accept_backoff = (accept_backoff * 2).min(Duration::from_millis(250));
                                            tokio::select! {
                                                changed = rx.changed() => {
                                                    let _ = shutdown_tx.send(true);
                                                    drop(listener);
                                                    if changed.is_err() {
                                                        return;
                                                    }
                                                    break;
                                                }
                                                () = tokio::time::sleep(wait) => {}
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Err(err) => {
                        set_status(ServerStatus::Error(format!(
                            "Could not bind {bind_ip}:{}: {err}",
                            cfg.port
                        )));
                        if rx.changed().await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }
}

const LAN_IP_CACHE_TTL: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
struct CachedLanIp {
    at: std::time::Instant,
    ip: Option<IpAddr>,
}

/// Detects the machine's primary LAN IPv4/IPv6 address without sending network traffic.
/// Results are cached briefly so UI render paths avoid repeated UDP socket syscalls.
pub fn detect_lan_ip() -> Option<IpAddr> {
    static CACHE: OnceLock<std::sync::Mutex<Option<CachedLanIp>>> = OnceLock::new();
    let lock = CACHE.get_or_init(|| std::sync::Mutex::new(None));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    if let Some(cached) = *guard
        && now.saturating_duration_since(cached.at) < LAN_IP_CACHE_TTL
    {
        return cached.ip;
    }
    let ip = probe_lan_ip();
    *guard = Some(CachedLanIp { at: now, ip });
    ip
}

fn probe_lan_ip() -> Option<IpAddr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("1.1.1.1:80").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    if ip.is_loopback() || ip.is_unspecified() {
        None
    } else {
        Some(ip)
    }
}

/// Replays already-read HTTP upgrade bytes to `tokio_tungstenite` before
/// delegating all subsequent I/O directly to the underlying `TcpStream`,
/// eliminating both the 16 KiB `peek` buffer and its 5ms sleep-poll loop.
struct PrefixedStream {
    prefix: Vec<u8>,
    pos: usize,
    inner: TcpStream,
}

impl PrefixedStream {
    fn new(prefix: Vec<u8>, inner: TcpStream) -> Self {
        Self {
            prefix,
            pos: 0,
            inner,
        }
    }
}

impl tokio::io::AsyncRead for PrefixedStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.pos < self.prefix.len() {
            let remaining = &self.prefix[self.pos..];
            let to_copy = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..to_copy]);
            self.pos += to_copy;
            if self.pos == self.prefix.len() {
                self.prefix = Vec::new();
                self.pos = 0;
            }
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for PrefixedStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    cfg: ServerConfig,
    hub: Arc<OverlayHub>,
    shutdown: watch::Receiver<bool>,
) {
    let Some((buf, header_end)) = read_http_head(&mut stream).await else {
        return;
    };
    if is_websocket_upgrade(&buf[..header_end]) {
        handle_websocket(PrefixedStream::new(buf, stream), cfg, hub, shutdown).await;
    } else {
        let raw = String::from_utf8_lossy(&buf[..header_end]);
        handle_http(stream, &raw, cfg, hub).await;
    }
}

fn is_websocket_upgrade(header_bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(header_bytes);
    text.lines().any(|line| {
        line.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("upgrade") && v.trim().eq_ignore_ascii_case("websocket")
        })
    })
}

/// Event-driven single-pass HTTP header reader (small 1 KiB stack scratch,
/// growing only as needed up to [`MAX_HEADER_BYTES`], no sleep-polling).
/// Returns `(all_bytes_read, header_end_index)` once `\r\n\r\n` arrives.
async fn read_http_head(stream: &mut TcpStream) -> Option<(Vec<u8>, usize)> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    let deadline = tokio::time::Instant::now() + HEADER_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() || buf.len() >= MAX_HEADER_BYTES {
            return None;
        }
        let n = tokio::time::timeout(remaining, stream.read(&mut tmp))
            .await
            .ok()?
            .ok()?;
        if n == 0 {
            return None;
        }
        let scan_start = buf.len().saturating_sub(3);
        let take = n.min(MAX_HEADER_BYTES - buf.len());
        buf.extend_from_slice(&tmp[..take]);
        if let Some(rel) = buf[scan_start..].windows(4).position(|w| w == b"\r\n\r\n") {
            let header_end = scan_start + rel + 4;
            return Some((buf, header_end));
        }
    }
}

#[allow(clippy::result_large_err)]
async fn handle_websocket(
    stream: PrefixedStream,
    cfg: ServerConfig,
    hub: Arc<OverlayHub>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut chosen_slug: Option<String> = None;
    let hub_check = Arc::clone(&hub);
    let cfg_check = cfg.clone();

    let ws_res = tokio::time::timeout(
        HEADER_TIMEOUT,
        tokio_tungstenite::accept_hdr_async(stream, |req: &Request, resp: Response| {
            let host = req.headers().get("host").and_then(|v| v.to_str().ok());
            if !validate_host(host, cfg_check.lan, cfg_check.port) {
                return Err(ws_error(StatusCode::FORBIDDEN, "Forbidden host"));
            }
            let origin = req.headers().get("origin").and_then(|v| v.to_str().ok());
            if !validate_origin(origin, host) {
                return Err(ws_error(StatusCode::FORBIDDEN, "Forbidden origin"));
            }

            let path = req.uri().path();
            let Some(slug) = parse_ws_slug(path) else {
                return Err(ws_error(StatusCode::NOT_FOUND, "Not found"));
            };
            if !hub_check.has_slug(slug) {
                return Err(ws_error(StatusCode::NOT_FOUND, "Unknown overlay"));
            }
            chosen_slug = Some(slug.to_string());
            Ok(resp)
        }),
    )
    .await;

    let (Ok(Ok(mut ws)), Some(slug)) = (ws_res, chosen_slug) else {
        return;
    };

    let Some((initial_payload, mut rx)) = hub.subscribe(&slug) else {
        let _ = ws.close(None).await;
        return;
    };

    if ws
        .send(WsMessage::Text(initial_payload.as_ref().into()))
        .await
        .is_err()
    {
        return;
    }

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    let _ = ws.close(None).await;
                    break;
                }
            }
            msg = rx.recv() => {
                match msg {
                    Ok(payload) => {
                        if ws.send(WsMessage::Text(payload.as_ref().into())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::debug!(
                            slug = %slug,
                            skipped,
                            "overlay websocket lagged; sending full resync snapshot"
                        );
                        let Some((resync_payload, next_rx)) = hub.subscribe_resync(&slug) else {
                            let _ = ws.close(None).await;
                            break;
                        };
                        rx = next_rx;
                        if ws
                            .send(WsMessage::Text(resync_payload.as_ref().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        let _ = ws.close(None).await;
                        break;
                    }
                }
            }
            incoming = ws.next() => {
                match incoming {
                    Some(Ok(WsMessage::Ping(data))) => {
                        if ws.send(WsMessage::Pong(data)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(WsMessage::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

fn ws_error(status: StatusCode, body: &str) -> ErrorResponse {
    tokio_tungstenite::tungstenite::http::Response::builder()
        .status(status)
        .body(Some(body.to_string()))
        .expect("valid error response")
}

async fn handle_http(mut stream: TcpStream, raw: &str, cfg: ServerConfig, hub: Arc<OverlayHub>) {
    let mut lines = raw.lines();
    let Some(request_line) = lines.next() else {
        return;
    };
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        let _ = write_response(
            &mut stream,
            400,
            "text/plain; charset=utf-8",
            b"Bad request",
            false,
        )
        .await;
        return;
    };

    let mut host_header: Option<&str> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("host")
        {
            host_header = Some(v.trim());
            break;
        }
    }

    if !validate_host(host_header, cfg.lan, cfg.port) {
        let _ = write_response(
            &mut stream,
            403,
            "text/plain; charset=utf-8",
            b"Forbidden host",
            false,
        )
        .await;
        return;
    }

    if method != "GET" {
        let _ = write_response(
            &mut stream,
            405,
            "text/plain; charset=utf-8",
            b"Method not allowed",
            false,
        )
        .await;
        return;
    }

    let (path, _query) = target.split_once('?').unwrap_or((target, ""));
    if let Some(asset_path) = path.strip_prefix("/assets/") {
        if let Some((bytes, content_type)) = crate::assets::bundled_image(asset_path) {
            let _ = write_response(&mut stream, 200, content_type, bytes, true).await;
        } else {
            let _ = write_response(
                &mut stream,
                404,
                "text/plain; charset=utf-8",
                b"Not found",
                false,
            )
            .await;
        }
        return;
    }

    if let Some(slug) = parse_page_slug(path) {
        if !hub.has_slug(slug) {
            let _ = write_response(
                &mut stream,
                404,
                "text/plain; charset=utf-8",
                b"Not found",
                false,
            )
            .await;
            return;
        }
        let _ = write_response(
            &mut stream,
            200,
            "text/html; charset=utf-8",
            overlay_html().as_bytes(),
            false,
        )
        .await;
        return;
    }

    let _ = write_response(
        &mut stream,
        404,
        "text/plain; charset=utf-8",
        b"Not found",
        false,
    )
    .await;
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    cache_public: bool,
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let cache = if cache_public {
        "public, max-age=86400"
    } else {
        "no-store"
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: {cache}\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.shutdown().await
}

fn parse_page_slug(path: &str) -> Option<&str> {
    let slug = path.strip_prefix("/o/")?;
    let slug = slug.strip_suffix('/').unwrap_or(slug);
    if is_valid_slug(slug) {
        Some(slug)
    } else {
        None
    }
}

fn parse_ws_slug(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/o/")?;
    let slug = rest.strip_suffix("/ws")?;
    if is_valid_slug(slug) {
        Some(slug)
    } else {
        None
    }
}

fn is_valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 64
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn split_host_port(raw: &str) -> Option<(&str, Option<u16>)> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with('[') {
        let end = raw.find(']')?;
        let host = &raw[..=end];
        let rest = &raw[end + 1..];
        if rest.is_empty() {
            Some((host, None))
        } else if let Some(p) = rest.strip_prefix(':') {
            let port = p.parse::<u16>().ok()?;
            Some((host, Some(port)))
        } else {
            None
        }
    } else if let Some((host, p)) = raw.rsplit_once(':') {
        let port = p.parse::<u16>().ok()?;
        Some((host, Some(port)))
    } else {
        Some((raw, None))
    }
}

fn validate_host(host_header: Option<&str>, lan: bool, expected_port: u16) -> bool {
    let Some(raw) = host_header else {
        return false;
    };
    let Some((host, port)) = split_host_port(raw) else {
        return false;
    };
    if let Some(p) = port
        && p != expected_port
    {
        return false;
    }
    let lower = host.to_ascii_lowercase();
    if matches!(lower.as_str(), "127.0.0.1" | "localhost" | "[::1]") {
        return true;
    }
    if !lan {
        return false;
    }
    // In LAN mode, permit IP literals, single-label machine names, or `.local` mDNS names.
    // Reject arbitrary dotted public domains to block DNS rebinding.
    let unbracketed = lower
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&lower);
    if unbracketed.parse::<IpAddr>().is_ok() {
        return true;
    }
    !lower.contains('/')
        && !lower.contains('@')
        && !lower.chars().any(char::is_whitespace)
        && (!lower.contains('.') || lower.ends_with(".local"))
}

fn validate_origin(origin_header: Option<&str>, host_header: Option<&str>) -> bool {
    let Some(origin) = origin_header else {
        return true;
    };
    let Some(host) = host_header else {
        return false;
    };
    let authority = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"));
    let Some(authority) = authority else {
        return false;
    };
    let authority = authority.split('/').next().unwrap_or(authority);
    authority.eq_ignore_ascii_case(host.trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::wire::{WireFrame, WireStyle};
    use crate::tabs::OverlayConfig;

    async fn spawn_test_server(
        lan: bool,
        hub: Arc<OverlayHub>,
    ) -> (SocketAddr, watch::Sender<bool>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cfg = ServerConfig {
            lan,
            port: addr.port(),
        };
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let shutdown_for_conns = shutdown_rx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    accepted = listener.accept() => {
                        if let Ok((stream, _)) = accepted {
                            tokio::spawn(handle_connection(
                                stream,
                                cfg.clone(),
                                Arc::clone(&hub),
                                shutdown_for_conns.clone(),
                            ));
                        }
                    }
                }
            }
        });
        (addr, shutdown_tx)
    }

    async fn raw_http_get(addr: SocketAddr, host: &str, target: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let req = format!("GET {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp).into_owned();
        let status = text
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .unwrap_or(0);
        (status, text)
    }

    #[tokio::test]
    async fn http_routes_enforce_host_slug_and_safe_assets() {
        let hub = Arc::new(OverlayHub::new());
        hub.upsert(
            "tab1",
            &WireStyle::from(&OverlayConfig::default()),
            20,
            false,
        );
        let (addr, shutdown) = spawn_test_server(false, hub).await;
        let host = format!("127.0.0.1:{}", addr.port());

        let (s, body) = raw_http_get(addr, &host, "/o/tab1").await;
        assert_eq!(s, 200);
        assert!(body.contains("Backseater Chat Overlay"));

        let (s, _) = raw_http_get(addr, &host, "/o/missing").await;
        assert_eq!(s, 404);

        let (s, _) = raw_http_get(addr, &format!("evil.example:{}", addr.port()), "/o/tab1").await;
        assert_eq!(s, 403);

        let (s, asset_resp) = raw_http_get(addr, &host, "/assets/kick/badges/moderator.webp").await;
        assert_eq!(s, 200);
        assert!(asset_resp.contains("image/webp"));

        let (s, _) = raw_http_get(addr, &host, "/assets/../Cargo.toml").await;
        assert_eq!(s, 404);

        let _ = shutdown.send(true);
    }

    #[tokio::test]
    async fn websocket_enforces_origin_slug_and_streams_batches() {
        let hub = Arc::new(OverlayHub::new());
        hub.upsert(
            "tab1",
            &WireStyle::from(&OverlayConfig::default()),
            20,
            false,
        );
        let (addr, shutdown) = spawn_test_server(false, Arc::clone(&hub)).await;

        // Unknown slug -> 404
        let missing_url = format!("ws://127.0.0.1:{}/o/missing/ws", addr.port());
        let err = tokio_tungstenite::connect_async(&missing_url)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            tokio_tungstenite::tungstenite::Error::Http(resp) if resp.status() == StatusCode::NOT_FOUND
        ));

        // Evil Origin -> 403
        let evil_req = tokio_tungstenite::tungstenite::http::Request::builder()
            .uri(format!("ws://127.0.0.1:{}/o/tab1/ws", addr.port()))
            .header("Host", format!("127.0.0.1:{}", addr.port()))
            .header("Origin", "https://evil.example")
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
            .body(())
            .unwrap();
        let err = tokio_tungstenite::connect_async(evil_req)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            tokio_tungstenite::tungstenite::Error::Http(resp) if resp.status() == StatusCode::FORBIDDEN
        ));

        // Matching Origin -> receives initial style and published del frame
        let good_req = tokio_tungstenite::tungstenite::http::Request::builder()
            .uri(format!("ws://127.0.0.1:{}/o/tab1/ws", addr.port()))
            .header("Host", format!("127.0.0.1:{}", addr.port()))
            .header("Origin", format!("http://127.0.0.1:{}", addr.port()))
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
            .body(())
            .unwrap();
        let (mut ws, _) = tokio_tungstenite::connect_async(good_req).await.unwrap();
        let first = ws.next().await.unwrap().unwrap();
        let first_text = first.into_text().unwrap();
        assert!(first_text.contains("\"t\":\"style\""));

        hub.publish_batch(
            "tab1",
            vec![WireFrame::Del {
                p: "twitch",
                id: "m99".into(),
            }],
        );
        let second = ws.next().await.unwrap().unwrap();
        let second_text = second.into_text().unwrap();
        assert!(second_text.contains("\"t\":\"del\""));
        assert!(second_text.contains("\"id\":\"m99\""));

        let _ = ws.close(None).await;
        let _ = shutdown.send(true);
    }

    #[tokio::test]
    async fn websocket_lagged_receiver_resyncs_with_reset_style_and_current_history() {
        use crate::overlay::wire::{WireMsg, WirePart, WireUser};

        let make_msg = |id: &str, text: &str| {
            WireFrame::Msg(WireMsg {
                id: id.into(),
                p: "twitch",
                p_icon: None,
                ts: 1000,
                user: WireUser {
                    n: "Alice".into(),
                    login: "alice".into(),
                    c: "#ffffff".into(),
                    paint_grad: None,
                },
                badges: Vec::new(),
                parts: vec![WirePart::T {
                    v: text.into(),
                    c: None,
                }],
                kind: None,
                reply: None,
            })
        };

        let hub = Arc::new(OverlayHub::new());
        hub.upsert(
            "tab1",
            &WireStyle::from(&OverlayConfig::default()),
            20,
            false,
        );
        let (addr, shutdown) = spawn_test_server(false, Arc::clone(&hub)).await;

        let req = tokio_tungstenite::tungstenite::http::Request::builder()
            .uri(format!("ws://127.0.0.1:{}/o/tab1/ws", addr.port()))
            .header("Host", format!("127.0.0.1:{}", addr.port()))
            .header("Origin", format!("http://127.0.0.1:{}", addr.port()))
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
            .body(())
            .unwrap();
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();

        // Consume initial style snapshot.
        let init = ws.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(init.contains("\"t\":\"style\""));

        // Receive one live message before lagging.
        hub.publish_batch("tab1", vec![make_msg("m-deleted", "should disappear")]);
        let msg_frame = ws.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(msg_frame.contains("\"m-deleted\""));

        // Overflow the 256-slot broadcast buffer synchronously before the server task
        // can drain it, deleting `m-deleted` and inserting `m-surviving`.
        hub.publish_batch(
            "tab1",
            vec![
                WireFrame::Del {
                    p: "twitch",
                    id: "m-deleted".into(),
                },
                make_msg("m-surviving", "still here"),
            ],
        );
        for i in 0..300usize {
            hub.publish_batch(
                "tab1",
                vec![WireFrame::Del {
                    p: "twitch",
                    id: format!("noop-{i}"),
                }],
            );
        }

        // Next WebSocket payload must be a full `[reset, style, ...history]` resync
        // containing `m-surviving` and NOT `m-deleted`.
        let resync_text = ws.next().await.unwrap().unwrap().into_text().unwrap();
        let frames: Vec<serde_json::Value> = serde_json::from_str(&resync_text).unwrap();
        assert!(
            frames.len() >= 3,
            "expected reset, style, and surviving msg: {resync_text}"
        );
        assert_eq!(frames[0]["t"], "reset");
        assert_eq!(frames[1]["t"], "style");
        assert!(resync_text.contains("\"m-surviving\""));
        assert!(!resync_text.contains("\"m-deleted\""));

        // Live streaming continues cleanly on the re-subscribed receiver.
        hub.publish_batch("tab1", vec![make_msg("m-after", "live again")]);
        let after_text = ws.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(after_text.contains("\"m-after\""));

        let _ = ws.close(None).await;
        let _ = shutdown.send(true);
    }
}
