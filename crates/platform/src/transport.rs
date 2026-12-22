//! Shared async transport primitives for platform connectors and API clients.
//!
//! These helpers consolidate patterns duplicated across Twitch, Kick, YouTube,
//! TikTok, and 7TV:
//! - [`until_closed`] / [`sleep_or_closed`]: stop background tasks immediately
//!   when the UI drops a [`ChatSink`]'s receiver.
//! - [`ReconnectPolicy`] / [`OutageTracker`]: uniform exponential backoff via
//!   [`bks_core::reconnect_delay`], healthy-session reset, and first-failure-only
//!   user error reporting.
//! - [`WsKeepalive`]: cancel-safe idle-ping + pong-grace and passive
//!   silence-deadline state machine (never writes to a socket inside `select!`).
//! - [`OAuthTokenManager`]: single-flight OAuth token store and refresher with
//!   typed [`RefreshError`] that always drops its token lock before invoking
//!   persistence callbacks.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::ChatSink;

/// Default minimum session uptime that counts as healthy (resetting reconnect
/// backoff and outage-reporting state).
pub const DEFAULT_HEALTHY_THRESHOLD: Duration = Duration::from_secs(60);

/// Default skew window before access-token expiry during which
/// [`OAuthTokenManager::fresh_token`] proactively refreshes.
pub const DEFAULT_EXPIRY_SKEW_SECS: i64 = 60;

// ---- Sink cancellation -----------------------------------------------------

/// Runs `fut` until it completes or `tx`'s receiver side is closed.
///
/// Returns `Some(output)` if `fut` completed first, or `None` if `tx` closed
/// first (including when `tx` is already closed on entry).
pub async fn until_closed<F, T>(tx: &ChatSink, fut: F) -> Option<T>
where
    F: Future<Output = T>,
{
    tokio::select! {
        biased;
        _ = tx.closed() => None,
        out = fut => Some(out),
    }
}

/// Sleeps for `duration`, returning `true` if `tx` closed before the timer
/// elapsed (caller should exit) or `false` if the full sleep completed.
pub async fn sleep_or_closed(tx: &ChatSink, duration: Duration) -> bool {
    until_closed(tx, tokio::time::sleep(duration))
        .await
        .is_none()
}

// ---- Reconnect backoff & outage tracking -----------------------------------

/// Whether a disconnected attempt should surface an error row in chat or stay
/// in the logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorReport {
    /// Post a user-visible error row in chat (at most once per outage).
    ShowUser,
    /// Log only — avoid flooding chat during flapping networks or routine drops.
    LogOnly,
}

/// Configuration for [`OutageTracker`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReconnectPolicy {
    /// Minimum uptime for a session to count as healthy and reset backoff and
    /// outage-reporting state.
    pub healthy_threshold: Duration,
    /// When `true`, an error right after a healthy session is logged silently
    /// (the first *unhealthy* failure shows to the user) — suitable for
    /// platforms that routinely recycle healthy sockets and gap-fill on
    /// reconnect (e.g. Kick). When `false`, the first error after a healthy
    /// session is shown once to the user (e.g. Twitch IRC).
    pub silent_after_healthy: bool,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            healthy_threshold: DEFAULT_HEALTHY_THRESHOLD,
            silent_after_healthy: false,
        }
    }
}

impl ReconnectPolicy {
    /// Creates a policy with a custom healthy-connection reset threshold.
    pub const fn new(healthy_threshold: Duration) -> Self {
        Self {
            healthy_threshold,
            silent_after_healthy: false,
        }
    }

    /// Configures whether a drop immediately following a healthy session is
    /// logged silently instead of posting a user-facing error row.
    pub const fn with_silent_after_healthy(mut self, silent: bool) -> Self {
        self.silent_after_healthy = silent;
        self
    }

    /// Computes the backoff delay for 0-based `attempt` using
    /// [`bks_core::reconnect_delay`].
    pub fn delay(&self, attempt: u32) -> Duration {
        bks_core::reconnect_delay(attempt)
    }
}

/// Outcome computed by [`OutageTracker::on_disconnect`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReconnectDecision {
    /// How long to wait before attempting the next connection.
    pub delay: Duration,
    /// The 0-based attempt number for this retry (0 = first retry of outage).
    pub attempt: u32,
    /// Whether to show a user-facing error row or log only.
    pub report: ErrorReport,
}

/// Tracks exponential reconnect backoff and first-failure-only user error
/// reporting across an outage.
#[derive(Clone, Debug)]
pub struct OutageTracker {
    policy: ReconnectPolicy,
    attempt: u32,
    error_reported: bool,
}

impl Default for OutageTracker {
    fn default() -> Self {
        Self::new(ReconnectPolicy::default())
    }
}

impl OutageTracker {
    /// Creates a tracker governed by `policy`.
    pub const fn new(policy: ReconnectPolicy) -> Self {
        Self {
            policy,
            attempt: 0,
            error_reported: false,
        }
    }

    /// Resets attempt backoff and outage reporting state (e.g. when a stream
    /// goes offline cleanly or a multiplexed manager becomes idle).
    pub fn reset(&mut self) {
        self.attempt = 0;
        self.error_reported = false;
    }

    /// Current 0-based attempt counter for the next disconnect.
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    /// Records a session that stayed up for `held` and ended with error status
    /// `failed`, returning the backoff delay and whether to report the error
    /// to the user.
    pub fn on_disconnect(&mut self, held: Duration, failed: bool) -> ReconnectDecision {
        let healthy = held >= self.policy.healthy_threshold;
        if healthy {
            self.reset();
        }
        let attempt = self.attempt;
        let delay = self.policy.delay(attempt);
        self.attempt = self.attempt.saturating_add(1);
        let suppress_healthy = healthy && self.policy.silent_after_healthy;
        let report = if failed && !suppress_healthy && !self.error_reported {
            self.error_reported = true;
            ErrorReport::ShowUser
        } else {
            ErrorReport::LogOnly
        };
        ReconnectDecision {
            delay,
            attempt,
            report,
        }
    }
}

// ---- Cancel-safe WebSocket keepalive ---------------------------------------

/// Action returned by [`WsKeepalive::on_timeout`] when the keepalive deadline
/// elapses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeepaliveAction {
    /// Idle interval elapsed; caller should send a ping frame **outside**
    /// `tokio::select!`. The tracker has already armed the pong-grace deadline.
    SendPing,
    /// No activity arrived before the pong-grace or silence deadline; treat the
    /// socket as dead and reconnect.
    TimedOut,
}

/// Cancel-safe WebSocket keepalive state machine supporting both active
/// idle-ping + pong-grace and passive server-keepalive silence deadlines.
///
/// Typical usage inside a socket loop:
/// - `tokio::select!` on `socket.next()` and `keepalive.wait()` (pure timer;
///   100% cancel-safe, no socket writes inside `select!`).
/// - On any received frame, call [`WsKeepalive::on_activity`].
/// - When [`WsKeepalive::wait`] fires, exit `select!` and call
///   [`WsKeepalive::on_timeout`]: send the ping on [`KeepaliveAction::SendPing`]
///   or tear down the connection on [`KeepaliveAction::TimedOut`].
#[derive(Clone, Debug)]
pub struct WsKeepalive {
    idle: Duration,
    pong_grace: Option<Duration>,
    ping_sent: bool,
    deadline: Instant,
}

impl WsKeepalive {
    /// Active keepalive: after `idle_ping` with no incoming frames, emit
    /// [`KeepaliveAction::SendPing`]; if still silent for `pong_grace`, emit
    /// [`KeepaliveAction::TimedOut`].
    pub fn new(idle_ping: Duration, pong_grace: Duration) -> Self {
        Self::new_at(idle_ping, pong_grace, Instant::now())
    }

    /// Deterministic constructor using caller-supplied `now`.
    pub fn new_at(idle_ping: Duration, pong_grace: Duration, now: Instant) -> Self {
        Self {
            idle: idle_ping,
            pong_grace: Some(pong_grace),
            ping_sent: false,
            deadline: now + idle_ping,
        }
    }

    /// Passive silence watchdog: emits [`KeepaliveAction::TimedOut`] if no
    /// frame arrives within `silence` (for protocols where the server sends
    /// keepalives, such as Twitch EventSub or Kick Centrifugo).
    pub fn silence_only(silence: Duration) -> Self {
        Self::silence_only_at(silence, Instant::now())
    }

    /// Deterministic silence-only constructor using caller-supplied `now`.
    pub fn silence_only_at(silence: Duration, now: Instant) -> Self {
        Self {
            idle: silence,
            pong_grace: None,
            ping_sent: false,
            deadline: now + silence,
        }
    }

    /// The next deadline at which the caller should wake and call
    /// [`Self::on_timeout`].
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Whether a ping is currently in flight awaiting peer activity.
    pub fn is_awaiting_pong(&self) -> bool {
        self.ping_sent
    }

    /// Cancel-safe sleep until [`Self::deadline`].
    pub async fn wait(&self) {
        tokio::time::sleep_until(self.deadline).await;
    }

    /// Creates a reusable [`tokio::time::Sleep`] armed to [`Self::deadline`]
    /// for use with [`Self::wait_pinned`].
    pub fn sleep(&self) -> tokio::time::Sleep {
        tokio::time::sleep_until(self.deadline)
    }

    /// Re-arms a caller-pinned [`tokio::time::Sleep`] to [`Self::deadline`]
    /// when its current deadline differs.
    pub fn reset_sleep(&self, sleep: std::pin::Pin<&mut tokio::time::Sleep>) {
        if sleep.deadline() != self.deadline {
            sleep.reset(self.deadline);
        }
    }

    /// Cancel-safe wait reusing a caller-pinned [`tokio::time::Sleep`].
    ///
    /// During bursts of incoming traffic where [`Self::on_activity`] keeps
    /// pushing [`Self::deadline`] forward, the pinned sleep stays untouched in
    /// Tokio's timer wheel (zero per-message timer churn) and only re-arms when
    /// the prior deadline fires or [`Self::deadline`] moves earlier.
    pub async fn wait_pinned(&self, mut sleep: std::pin::Pin<&mut tokio::time::Sleep>) {
        loop {
            if sleep.deadline() > self.deadline {
                sleep.as_mut().reset(self.deadline);
            }
            sleep.as_mut().await;
            if Instant::now() >= self.deadline {
                return;
            }
            sleep.as_mut().reset(self.deadline);
        }
    }

    /// Records incoming peer activity, clearing any pending ping state and
    /// re-arming the idle/silence deadline from `Instant::now()`.
    pub fn on_activity(&mut self) {
        self.on_activity_at(Instant::now());
    }

    /// Deterministic variant of [`Self::on_activity`].
    pub fn on_activity_at(&mut self, now: Instant) {
        self.ping_sent = false;
        self.deadline = now + self.idle;
    }

    /// Updates the idle/silence duration (e.g. after a Twitch EventSub
    /// `session_welcome` advertises a new keepalive cadence) and resets the
    /// deadline from `Instant::now()`.
    pub fn set_idle(&mut self, idle: Duration) {
        self.set_idle_at(idle, Instant::now());
    }

    /// Deterministic variant of [`Self::set_idle`].
    pub fn set_idle_at(&mut self, idle: Duration, now: Instant) {
        self.idle = idle;
        self.ping_sent = false;
        self.deadline = now + idle;
    }

    /// Advances the keepalive state when [`Self::deadline`] fires.
    pub fn on_timeout(&mut self) -> KeepaliveAction {
        self.on_timeout_at(Instant::now())
    }

    /// Deterministic variant of [`Self::on_timeout`].
    pub fn on_timeout_at(&mut self, now: Instant) -> KeepaliveAction {
        match self.pong_grace {
            Some(grace) if !self.ping_sent => {
                self.ping_sent = true;
                self.deadline = now + grace;
                KeepaliveAction::SendPing
            }
            _ => KeepaliveAction::TimedOut,
        }
    }
}

// ---- Single-flight OAuth token manager -------------------------------------

/// Current OAuth credentials held by [`OAuthTokenManager`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthTokens {
    pub access_token: String,
    pub refresh_token: String,
    /// Optional access-token expiry as Unix epoch seconds.
    pub expires_at: Option<i64>,
}

/// Output returned by a provider's refresh exchange closure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefreshedTokens {
    pub access_token: String,
    /// Rotated refresh token, if the provider issued a new one. `None` retains
    /// the existing refresh token.
    pub refresh_token: Option<String>,
    /// Updated access-token expiry (Unix epoch seconds), if reported.
    pub expires_at: Option<i64>,
}

/// Typed outcome of an OAuth refresh exchange.
#[derive(Debug)]
pub enum RefreshError {
    /// The refresh grant was rejected as expired or revoked (e.g.
    /// `invalid_grant`). Callers should clear saved credentials and ask the
    /// user to sign in again.
    Expired,
    /// A transient network, server, or parse error. Existing credentials stay
    /// intact for a later retry.
    Transient(anyhow::Error),
}

impl std::fmt::Display for RefreshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Expired => f.write_str("OAuth login expired — please log in again"),
            Self::Transient(err) => write!(f, "OAuth token refresh temporarily failed: {err:#}"),
        }
    }
}

impl std::error::Error for RefreshError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Expired => None,
            Self::Transient(err) => Some(err.as_ref()),
        }
    }
}

/// Callback invoked with the updated [`OAuthTokens`] after a successful
/// refresh, always called **after** releasing [`OAuthTokenManager`]'s internal
/// token lock.
pub type OnTokenRefreshed = Arc<dyn Fn(OAuthTokens) + Send + Sync>;

/// Single-flight OAuth token store and refresher.
///
/// Serializes concurrent refresh attempts so only one exchange runs for a given
/// stale token, shares rotated tokens across concurrent waiters, and guarantees
/// the internal token lock is dropped before invoking persistence callbacks.
///
/// Callers implementing the refresh closure should send token-exchange HTTP
/// requests with `bks_core::http::no_redirect_client()` so refresh tokens are
/// never replayed across redirects.
pub struct OAuthTokenManager {
    tokens: std::sync::RwLock<OAuthTokens>,
    refresh_lock: Mutex<()>,
    on_refreshed: std::sync::Mutex<Option<OnTokenRefreshed>>,
    expiry_skew_secs: i64,
}

impl OAuthTokenManager {
    /// Creates a manager initialized with `tokens` and
    /// [`DEFAULT_EXPIRY_SKEW_SECS`] proactive refresh skew.
    pub fn new(tokens: OAuthTokens) -> Self {
        Self {
            tokens: std::sync::RwLock::new(tokens),
            refresh_lock: Mutex::new(()),
            on_refreshed: std::sync::Mutex::new(None),
            expiry_skew_secs: DEFAULT_EXPIRY_SKEW_SECS,
        }
    }

    /// Overrides the proactive expiry skew (seconds before `expires_at` when
    /// [`Self::fresh_token`] triggers a refresh).
    pub fn with_expiry_skew_secs(mut self, skew_secs: i64) -> Self {
        self.expiry_skew_secs = skew_secs.max(0);
        self
    }

    /// Attaches the persistence callback at construction time so an early
    /// refresh cannot race callback registration.
    pub fn with_on_refreshed(self, cb: OnTokenRefreshed) -> Self {
        self.set_on_refreshed(cb);
        self
    }

    /// Replaces the persistence callback invoked after successful refreshes.
    pub fn set_on_refreshed(&self, cb: OnTokenRefreshed) {
        *self.on_refreshed.lock().unwrap_or_else(|e| e.into_inner()) = Some(cb);
    }

    /// Returns a snapshot of the current access token.
    pub async fn access_token(&self) -> String {
        self.tokens
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .access_token
            .clone()
    }

    /// Returns a full snapshot of the current credentials.
    pub async fn snapshot(&self) -> OAuthTokens {
        self.tokens
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Returns a valid access token, proactively running `refresh` if
    /// `expires_at` is within `expiry_skew_secs` of `now` (or already past).
    ///
    /// If `expires_at` is `None`, returns the current access token immediately.
    pub async fn fresh_token<F, Fut>(&self, refresh: F) -> Result<String, RefreshError>
    where
        F: FnOnce(String) -> Fut,
        Fut: Future<Output = Result<RefreshedTokens, RefreshError>>,
    {
        let now = now_secs();
        {
            let tokens = self.tokens.read().unwrap_or_else(|e| e.into_inner());
            if self.is_fresh(&tokens, now) {
                return Ok(tokens.access_token.clone());
            }
        }
        self.refresh_inner(None, refresh).await
    }

    /// Refreshes after a `401 Unauthorized` response for `rejected_token`,
    /// unless another caller already rotated past `rejected_token`.
    pub async fn refresh_if_stale<F, Fut>(
        &self,
        rejected_token: &str,
        refresh: F,
    ) -> Result<String, RefreshError>
    where
        F: FnOnce(String) -> Fut,
        Fut: Future<Output = Result<RefreshedTokens, RefreshError>>,
    {
        self.refresh_inner(Some(rejected_token), refresh).await
    }

    fn is_fresh(&self, tokens: &OAuthTokens, now: i64) -> bool {
        tokens
            .expires_at
            .is_none_or(|exp| exp.saturating_sub(self.expiry_skew_secs) > now)
    }

    async fn refresh_inner<F, Fut>(
        &self,
        rejected_token: Option<&str>,
        refresh: F,
    ) -> Result<String, RefreshError>
    where
        F: FnOnce(String) -> Fut,
        Fut: Future<Output = Result<RefreshedTokens, RefreshError>>,
    {
        let updated = {
            // Single-flight network serialization without blocking token readers
            // (`access_token`, `snapshot`, or fresh `fresh_token` fast paths).
            let _refresh_guard = self.refresh_lock.lock().await;

            let refresh_token = {
                let tokens = self.tokens.read().unwrap_or_else(|e| e.into_inner());
                match rejected_token {
                    Some(rejected) if tokens.access_token != rejected => {
                        return Ok(tokens.access_token.clone());
                    }
                    None if self.is_fresh(&tokens, now_secs()) => {
                        return Ok(tokens.access_token.clone());
                    }
                    _ => {}
                }
                tokens.refresh_token.clone()
            };

            // Network exchange runs with NO `tokens` lock held across `.await`.
            let refreshed = refresh(refresh_token).await?;

            let mut tokens = self.tokens.write().unwrap_or_else(|e| e.into_inner());
            tokens.access_token = refreshed.access_token;
            if let Some(rotated) = refreshed.refresh_token {
                tokens.refresh_token = rotated;
            }
            // Always overwrite `expires_at` so omitting it clears a stale
            // expired timestamp instead of causing infinite proactive refreshes.
            tokens.expires_at = refreshed.expires_at;
            tokens.clone()
        }; // Both `tokens` and `refresh_lock` are dropped before invoking `on_refreshed`.

        let cb = self
            .on_refreshed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = cb {
            cb(updated.clone());
        }
        Ok(updated.access_token)
    }
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;
    use crate::chat_channel;

    #[tokio::test]
    async fn until_closed_returns_some_when_future_completes() {
        let (tx, _rx) = chat_channel();
        let res = until_closed(&tx, async { 42 }).await;
        assert_eq!(res, Some(42));
    }

    #[tokio::test]
    async fn until_closed_cancels_when_receiver_drops() {
        let (tx, rx) = chat_channel();
        drop(rx);
        let res = until_closed(&tx, std::future::pending::<u32>()).await;
        assert_eq!(res, None);
    }

    #[tokio::test]
    async fn sleep_or_closed_wakes_immediately_when_closed() {
        let (tx, rx) = chat_channel();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            drop(rx);
        });
        assert!(sleep_or_closed(&tx, Duration::from_secs(60)).await);
    }

    fn assert_jittered_secs(actual: Duration, base_secs: u64) {
        let base_ms = u128::from(base_secs) * 1000;
        let min_ms = base_ms * 3 / 4;
        let max_ms = base_ms * 5 / 4;
        let ms = actual.as_millis();
        assert!(
            (min_ms..=max_ms).contains(&ms),
            "delay {actual:?} outside ±25% of {base_secs}s"
        );
    }

    #[test]
    fn outage_tracker_default_policy_reports_first_failure_and_resets_after_healthy() {
        let mut tracker = OutageTracker::default();

        // First failure: delay ~2s (±25%), shown to user.
        let d0 = tracker.on_disconnect(Duration::from_secs(5), true);
        assert_eq!(d0.attempt, 0);
        assert_jittered_secs(d0.delay, 2);
        assert_eq!(d0.report, ErrorReport::ShowUser);

        // Second failure in same outage: delay ~4s (±25%), log only.
        let d1 = tracker.on_disconnect(Duration::from_secs(1), true);
        assert_eq!(d1.attempt, 1);
        assert_jittered_secs(d1.delay, 4);
        assert_eq!(d1.report, ErrorReport::LogOnly);

        // Healthy session resets backoff and user-reporting for next outage.
        let d_healthy = tracker.on_disconnect(DEFAULT_HEALTHY_THRESHOLD, true);
        assert_eq!(d_healthy.attempt, 0);
        assert_jittered_secs(d_healthy.delay, 2);
        assert_eq!(d_healthy.report, ErrorReport::ShowUser);
    }

    #[test]
    fn outage_tracker_silent_after_healthy_matches_kick_behavior() {
        let policy = ReconnectPolicy::new(Duration::from_secs(60)).with_silent_after_healthy(true);
        let mut tracker = OutageTracker::new(policy);

        // Drop right after a healthy connection: resets backoff, logged silently.
        let d0 = tracker.on_disconnect(Duration::from_secs(120), true);
        assert_eq!(d0.attempt, 0);
        assert_jittered_secs(d0.delay, 2);
        assert_eq!(d0.report, ErrorReport::LogOnly);

        // Reconnect immediately fails (< 60s): first unhealthy failure shows user.
        let d1 = tracker.on_disconnect(Duration::from_secs(2), true);
        assert_eq!(d1.attempt, 1);
        assert_jittered_secs(d1.delay, 4);
        assert_eq!(d1.report, ErrorReport::ShowUser);

        // Subsequent failure in same outage logs only.
        let d2 = tracker.on_disconnect(Duration::from_secs(2), true);
        assert_eq!(d2.attempt, 2);
        assert_jittered_secs(d2.delay, 8);
        assert_eq!(d2.report, ErrorReport::LogOnly);

        // Clean disconnect never reports user error.
        tracker.reset();
        let clean = tracker.on_disconnect(Duration::from_secs(1), false);
        assert_eq!(clean.report, ErrorReport::LogOnly);
    }

    #[tokio::test]
    async fn ws_keepalive_wait_pinned_rearms_after_activity_and_shorter_idle() {
        let mut ka = WsKeepalive::new(Duration::from_millis(40), Duration::from_millis(20));
        let sleep = ka.sleep();
        tokio::pin!(sleep);

        // Activity pushes deadline forward without resetting the pinned sleep early.
        tokio::time::sleep(Duration::from_millis(20)).await;
        ka.on_activity();
        let start = Instant::now();
        ka.wait_pinned(sleep.as_mut()).await;
        assert!(start.elapsed() >= Duration::from_millis(30));

        // Transition to pong-grace (shorter deadline) fires cleanly.
        assert_eq!(ka.on_timeout(), KeepaliveAction::SendPing);
        ka.wait_pinned(sleep.as_mut()).await;
        assert_eq!(ka.on_timeout(), KeepaliveAction::TimedOut);
    }

    #[test]
    fn ws_keepalive_active_ping_pong_lifecycle() {
        let t0 = Instant::now();
        let mut ka = WsKeepalive::new_at(Duration::from_secs(60), Duration::from_secs(30), t0);
        assert_eq!(ka.deadline(), t0 + Duration::from_secs(60));
        assert!(!ka.is_awaiting_pong());

        // Idle timeout -> send ping, arm pong grace.
        let t1 = t0 + Duration::from_secs(60);
        assert_eq!(ka.on_timeout_at(t1), KeepaliveAction::SendPing);
        assert!(ka.is_awaiting_pong());
        assert_eq!(ka.deadline(), t1 + Duration::from_secs(30));

        // Incoming frame clears ping state and re-arms idle timer.
        let t2 = t1 + Duration::from_secs(5);
        ka.on_activity_at(t2);
        assert!(!ka.is_awaiting_pong());
        assert_eq!(ka.deadline(), t2 + Duration::from_secs(60));

        // Second idle timeout followed by no pong -> TimedOut.
        let t3 = t2 + Duration::from_secs(60);
        assert_eq!(ka.on_timeout_at(t3), KeepaliveAction::SendPing);
        let t4 = t3 + Duration::from_secs(30);
        assert_eq!(ka.on_timeout_at(t4), KeepaliveAction::TimedOut);
    }

    #[test]
    fn ws_keepalive_silence_only_and_dynamic_idle() {
        let t0 = Instant::now();
        let mut ka = WsKeepalive::silence_only_at(Duration::from_secs(25), t0);
        assert_eq!(ka.deadline(), t0 + Duration::from_secs(25));
        assert_eq!(
            ka.on_timeout_at(t0 + Duration::from_secs(25)),
            KeepaliveAction::TimedOut
        );

        let t1 = t0 + Duration::from_secs(30);
        ka.set_idle_at(Duration::from_secs(45), t1);
        assert_eq!(ka.deadline(), t1 + Duration::from_secs(45));
    }

    #[tokio::test]
    async fn oauth_manager_drops_token_lock_before_invoking_on_refreshed() {
        let manager = Arc::new(OAuthTokenManager::new(OAuthTokens {
            access_token: "old-access".into(),
            refresh_token: "old-refresh".into(),
            expires_at: None,
        }));

        let callback_saw_unlocked = Arc::new(AtomicBool::new(false));
        {
            let m = Arc::clone(&manager);
            let unlocked = Arc::clone(&callback_saw_unlocked);
            manager.set_on_refreshed(Arc::new(move |tokens| {
                // With no other waiters, both try_write() and refresh_lock.try_lock()
                // succeed iff the manager released both locks before calling `on_refreshed`.
                assert!(
                    m.tokens.try_write().is_ok(),
                    "token lock must be dropped before invoking on_refreshed"
                );
                assert!(
                    m.refresh_lock.try_lock().is_ok(),
                    "refresh lock must be dropped before invoking on_refreshed"
                );
                assert_eq!(tokens.access_token, "new-access");
                assert_eq!(tokens.refresh_token, "new-refresh");
                unlocked.store(true, Ordering::SeqCst);
            }));
        }

        let token = manager
            .refresh_if_stale("old-access", |rt| async move {
                assert_eq!(rt, "old-refresh");
                Ok(RefreshedTokens {
                    access_token: "new-access".into(),
                    refresh_token: Some("new-refresh".into()),
                    expires_at: None,
                })
            })
            .await
            .unwrap();
        assert_eq!(token, "new-access");
        assert!(callback_saw_unlocked.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn oauth_manager_single_flight_deduplicates_concurrent_refreshes() {
        let manager = Arc::new(OAuthTokenManager::new(OAuthTokens {
            access_token: "old-access".into(),
            refresh_token: "old-refresh".into(),
            expires_at: None,
        }));

        let callback_count = Arc::new(AtomicUsize::new(0));
        {
            let count = Arc::clone(&callback_count);
            manager.set_on_refreshed(Arc::new(move |tokens| {
                assert_eq!(tokens.access_token, "new-access");
                assert_eq!(tokens.refresh_token, "new-refresh");
                count.fetch_add(1, Ordering::SeqCst);
            }));
        }

        let refresh_calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());

        let m1 = Arc::clone(&manager);
        let calls1 = Arc::clone(&refresh_calls);
        let entered1 = Arc::clone(&entered);
        let release1 = Arc::clone(&release);
        let task1 = tokio::spawn(async move {
            m1.refresh_if_stale("old-access", |rt| async move {
                assert_eq!(rt, "old-refresh");
                calls1.fetch_add(1, Ordering::SeqCst);
                entered1.notify_one();
                release1.notified().await;
                Ok(RefreshedTokens {
                    access_token: "new-access".into(),
                    refresh_token: Some("new-refresh".into()),
                    expires_at: None,
                })
            })
            .await
        });

        // Wait until task1 holds the single-flight lock before starting task2.
        entered.notified().await;

        let m2 = Arc::clone(&manager);
        let calls2 = Arc::clone(&refresh_calls);
        let task2 = tokio::spawn(async move {
            m2.refresh_if_stale("old-access", |_| async move {
                calls2.fetch_add(1, Ordering::SeqCst);
                Ok(RefreshedTokens {
                    access_token: "should-not-run".into(),
                    refresh_token: None,
                    expires_at: None,
                })
            })
            .await
        });

        tokio::task::yield_now().await;
        release.notify_one();

        let t1 = task1.await.unwrap().unwrap();
        let t2 = task2.await.unwrap().unwrap();
        assert_eq!(t1, "new-access");
        assert_eq!(t2, "new-access");
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
        assert_eq!(callback_count.load(Ordering::SeqCst), 1);
        assert_eq!(manager.access_token().await, "new-access");
    }

    #[tokio::test]
    async fn oauth_manager_proactive_refresh_and_error_variants() {
        let now = now_secs();
        let manager = OAuthTokenManager::new(OAuthTokens {
            access_token: "expiring".into(),
            refresh_token: "keep-me".into(),
            expires_at: Some(now + 10), // within 60s default skew
        });

        // Transient error preserves existing tokens.
        let err = manager
            .fresh_token(|_| async { Err(RefreshError::Transient(anyhow::anyhow!("503"))) })
            .await
            .unwrap_err();
        assert!(matches!(err, RefreshError::Transient(_)));
        assert_eq!(manager.access_token().await, "expiring");

        // Expired grant surfaces RefreshError::Expired.
        let err = manager
            .fresh_token(|_| async { Err(RefreshError::Expired) })
            .await
            .unwrap_err();
        assert!(matches!(err, RefreshError::Expired));

        // Successful refresh without rotated refresh_token keeps the old one.
        let token = manager
            .fresh_token(|rt| async move {
                assert_eq!(rt, "keep-me");
                Ok(RefreshedTokens {
                    access_token: "fresh".into(),
                    refresh_token: None,
                    expires_at: Some(now + 3600),
                })
            })
            .await
            .unwrap();
        assert_eq!(token, "fresh");
        let snap = manager.snapshot().await;
        assert_eq!(snap.refresh_token, "keep-me");
        assert_eq!(snap.expires_at, Some(now + 3600));

        // Subsequent fresh_token skips refresh while outside expiry skew.
        let token2 = manager
            .fresh_token(|_| async { panic!("must not refresh fresh token") })
            .await
            .unwrap();
        assert_eq!(token2, "fresh");
    }

    #[tokio::test]
    async fn oauth_manager_readers_do_not_block_during_inflight_refresh() {
        let manager = Arc::new(OAuthTokenManager::new(OAuthTokens {
            access_token: "current-access".into(),
            refresh_token: "rt".into(),
            expires_at: None,
        }));

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());

        let m = Arc::clone(&manager);
        let entered_c = Arc::clone(&entered);
        let release_c = Arc::clone(&release);
        let task = tokio::spawn(async move {
            m.refresh_if_stale("current-access", |_| async move {
                entered_c.notify_one();
                release_c.notified().await;
                Ok(RefreshedTokens {
                    access_token: "rotated-access".into(),
                    refresh_token: None,
                    expires_at: None,
                })
            })
            .await
        });

        entered.notified().await;

        // While the network refresh is blocked mid-await, reads must return
        // immediately without blocking on `refresh_lock`.
        let tok = tokio::time::timeout(Duration::from_millis(100), manager.access_token())
            .await
            .expect("access_token must not block during in-flight refresh");
        assert_eq!(tok, "current-access");
        let snap = tokio::time::timeout(Duration::from_millis(100), manager.snapshot())
            .await
            .expect("snapshot must not block during in-flight refresh");
        assert_eq!(snap.access_token, "current-access");

        release.notify_one();
        assert_eq!(task.await.unwrap().unwrap(), "rotated-access");
        assert_eq!(manager.access_token().await, "rotated-access");
    }

    #[tokio::test]
    async fn oauth_manager_clears_expired_timestamp_when_refresh_omits_expires_at() {
        let now = now_secs();
        let manager = OAuthTokenManager::new(OAuthTokens {
            access_token: "expired-access".into(),
            refresh_token: "rt".into(),
            expires_at: Some(now - 300),
        });

        let refresh_calls = Arc::new(AtomicUsize::new(0));
        let calls1 = Arc::clone(&refresh_calls);
        let token = manager
            .fresh_token(|_| async move {
                calls1.fetch_add(1, Ordering::SeqCst);
                Ok(RefreshedTokens {
                    access_token: "fresh-no-expiry".into(),
                    refresh_token: None,
                    expires_at: None,
                })
            })
            .await
            .unwrap();
        assert_eq!(token, "fresh-no-expiry");
        assert_eq!(manager.snapshot().await.expires_at, None);

        // Next `fresh_token` must NOT loop-refresh because `expires_at` was
        // overwritten with `None` instead of keeping the old expired timestamp.
        let calls2 = Arc::clone(&refresh_calls);
        let token2 = manager
            .fresh_token(|_| async move {
                calls2.fetch_add(1, Ordering::SeqCst);
                Ok(RefreshedTokens {
                    access_token: "should-not-happen".into(),
                    refresh_token: None,
                    expires_at: None,
                })
            })
            .await
            .unwrap();
        assert_eq!(token2, "fresh-no-expiry");
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
    }
}
