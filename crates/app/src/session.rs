//! App-wide login, the single source of truth for auth — and observable.
//!
//! There is one Twitch, one Kick and one YouTube login for the whole app. Login state is
//! owned *only* here and mutated *only* through these methods, callable from
//! anywhere (a tab command today, a settings screen or a token-refresh task
//! later). Tabs never own or assume auth; they **observe** it.
//!
//! A `watch` carrying a [`LoginState`] snapshot fans changes out to every tab,
//! regardless of what caused them (user logout, token expiry, failed refresh,
//! login from settings): tabs reconcile their connection + send target against it
//! (see `controller.rs`). Login/logout *status* is logged (not shown in chat);
//! only genuine errors for a login *attempt* go to the issuing tab's feed.
//!
//! Being logged out of a platform is a normal state, not an error: a tab simply
//! falls back to an anonymous read connection (chat still flows, sending is
//! disabled) until login returns.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use bks_auth::twitch::ScopeChoice;
use bks_kick::KickActions;
use bks_platform::ChatEvent;
use bks_twitch::{EventsubAuth, TwitchActions, TwitchAuth, TwitchSource};
use bks_youtube::YoutubeActions;
use tokio::runtime::Handle;
use tokio::sync::{Mutex, watch};

use crate::source_hub::EventSink as Sink;

/// The Twitch token's *granted* scopes, process-wide (`None` = not logged in) —
/// the render-path gates ([`twitch_scope_missing`]) read this instead of
/// threading the session through every call site, same pattern as the
/// `settings::*` flags. Written only by the session (load/login/logout).
static TWITCH_SCOPES: RwLock<Option<Arc<Vec<String>>>> = RwLock::new(None);

#[derive(Clone, Default, PartialEq, Eq)]
struct TwitchBlockedUsers {
    ids: HashSet<String>,
    logins: HashSet<String>,
}

impl TwitchBlockedUsers {
    fn contains(&self, user_id: &str, login: &str) -> bool {
        (!user_id.is_empty() && self.ids.contains(user_id))
            || (!login.is_empty() && self.logins.contains(&login.to_ascii_lowercase()))
    }

    fn clear(&mut self) {
        self.ids.clear();
        self.logins.clear();
    }

    fn replace(&mut self, users: &[bks_twitch::Chatter]) {
        self.clear();
        for user in users {
            self.mark(user.user_id.clone(), user.user_login.clone());
        }
    }

    fn mark(&mut self, user_id: String, login: String) {
        if !user_id.is_empty() {
            self.ids.insert(user_id);
        }
        if !login.is_empty() {
            self.logins.insert(login.to_ascii_lowercase());
        }
    }

    fn unmark(&mut self, user_id: &str, login: &str) {
        if !user_id.is_empty() {
            self.ids.remove(user_id);
        }
        if !login.is_empty() {
            self.logins.remove(&login.to_ascii_lowercase());
        }
    }
}

static TWITCH_BLOCKED: RwLock<Option<TwitchBlockedUsers>> = RwLock::new(None);
static TWITCH_BLOCK_GEN: AtomicU64 = AtomicU64::new(0);
static TWITCH_BLOCK_WATCH: OnceLock<tokio::sync::watch::Sender<u64>> = OnceLock::new();

fn block_watch_tx() -> &'static tokio::sync::watch::Sender<u64> {
    TWITCH_BLOCK_WATCH.get_or_init(|| tokio::sync::watch::channel(0).0)
}

/// Subscribes to Twitch block-list updates (bumped whenever blocked users are
/// synced, added, removed, or cleared).
pub fn subscribe_twitch_blocks() -> tokio::sync::watch::Receiver<u64> {
    block_watch_tx().subscribe()
}

fn with_blocked_users(f: impl FnOnce(&mut TwitchBlockedUsers)) {
    let mut guard = TWITCH_BLOCKED.write().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(TwitchBlockedUsers::default);
    let before = map.clone();
    f(map);
    if *map != before {
        let next = TWITCH_BLOCK_GEN.fetch_add(1, Ordering::Release) + 1;
        let _ = block_watch_tx().send(next);
    }
}

/// Monotonic generation bumped whenever the synced Twitch block list changes.
pub fn twitch_block_generation() -> u64 {
    TWITCH_BLOCK_GEN.load(Ordering::Acquire)
}

/// Whether `user_id` or `login` is currently on the logged-in Twitch user's
/// synced block list (kept separate from local `IgnoreList` rules).
pub fn is_twitch_blocked(user_id: &str, login: &str) -> bool {
    let guard = TWITCH_BLOCKED.read().unwrap_or_else(|e| e.into_inner());
    guard
        .as_ref()
        .is_some_and(|blocked| blocked.contains(user_id, login))
}

fn set_twitch_blocked_if_gen(
    users: &[bks_twitch::Chatter],
    twitch_gen: &AtomicU64,
    expected_gen: u64,
) {
    let mut guard = TWITCH_BLOCKED.write().unwrap_or_else(|e| e.into_inner());
    if twitch_gen.load(Ordering::Acquire) != expected_gen {
        return;
    }
    let map = guard.get_or_insert_with(TwitchBlockedUsers::default);
    let before = map.clone();
    map.replace(users);
    if *map != before {
        let next = TWITCH_BLOCK_GEN.fetch_add(1, Ordering::Release) + 1;
        let _ = block_watch_tx().send(next);
    }
}

pub fn mark_twitch_blocked(user_id: String, login: String) {
    with_blocked_users(|blocked| blocked.mark(user_id, login));
}

pub fn unmark_twitch_blocked(user_id: &str, login: &str) {
    with_blocked_users(|blocked| blocked.unmark(user_id, login));
}

pub fn clear_twitch_blocked() {
    with_blocked_users(TwitchBlockedUsers::clear);
}

fn spawn_block_list_sync(
    rt: &Handle,
    actions: Arc<TwitchActions>,
    scopes: &[String],
    twitch_gen: Arc<AtomicU64>,
    expected_gen: u64,
) {
    let can_read = scopes.is_empty()
        || scopes
            .iter()
            .any(|s| s == "user:read:blocked_users" || s == "user:manage:blocked_users");
    if !can_read {
        return;
    }
    rt.spawn(async move {
        match actions.blocked_users().await {
            Ok(users) => {
                tracing::debug!("synced {} Twitch blocked users", users.len());
                set_twitch_blocked_if_gen(&users, &twitch_gen, expected_gen);
            }
            Err(err) => {
                tracing::debug!("twitch block-list sync skipped: {err:#}");
            }
        }
    });
}

fn set_twitch_scopes(scopes: Option<&[String]>) {
    *TWITCH_SCOPES.write().unwrap() = scopes.map(|s| Arc::new(s.to_vec()));
}

/// The granted Twitch scopes, if logged in (the account row's summary).
pub fn twitch_granted_scopes() -> Option<Arc<Vec<String>>> {
    TWITCH_SCOPES.read().unwrap().clone()
}

/// Whether the logged-in Twitch token lacks any of `required` — the UI gate for
/// features the user opted out of at login (hide the affordance rather than let
/// it 401). `false` while logged out: anonymous states are gated by mod status
/// already, and login-time gates shouldn't hide a logged-out UI. `false` too
/// for a legacy token with no stored scopes (saved before `Credentials.scopes`
/// existed): that's *unknown*, not "nothing granted" — gating on it would hide
/// moderation UI that worked before the tiers existed; a truly missing scope
/// still surfaces as the API's 401 hint, the pre-tier behavior.
pub fn twitch_scope_missing(required: &[&str]) -> bool {
    if required.is_empty() {
        // Unscoped commands/templates — the common case on the per-row render
        // path, kept lock-free.
        return false;
    }
    match &*TWITCH_SCOPES.read().unwrap() {
        Some(granted) if granted.is_empty() => false,
        Some(granted) => required.iter().any(|r| !granted.iter().any(|g| g == r)),
        None => false,
    }
}

/// A snapshot of what's logged in, broadcast to every tab on each change. Carries
/// only what subscribers need to reconcile + display (the account names, not the
/// secrets behind the actions). `Some(name)` means logged in as that account.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct LoginState {
    pub twitch: Option<String>,
    pub kick: Option<String>,
    /// The YouTube channel title, when logged in.
    pub youtube: Option<String>,
    /// The logged-in YouTube account's own channel id (`UC…`) — matched against
    /// chat authors to learn whether the account moderates a chat.
    pub youtube_channel_id: Option<String>,
    pub twitch_generation: u64,
    pub kick_generation: u64,
    pub youtube_generation: u64,
}

impl LoginState {
    /// Whether Twitch is logged in (for subscribers that only need the flag).
    pub fn twitch(&self) -> bool {
        self.twitch.is_some()
    }

    /// Whether Kick is logged in.
    pub fn kick(&self) -> bool {
        self.kick.is_some()
    }

    /// Whether YouTube is logged in.
    pub fn youtube(&self) -> bool {
        self.youtube.is_some()
    }
}

/// The mutable login state behind the session mutex. The `Arc` action handles and
/// auth are what tabs pull at send/connect time; the booleans mirror into the
/// broadcast snapshot.
#[derive(Default)]
struct State {
    twitch_generation: u64,
    twitch_actions: Option<Arc<TwitchActions>>,
    twitch_auth: Option<TwitchAuth>,
    /// Credentials for the EventSub moderator feed (token + granted scopes) —
    /// what a tab passes to `run_twitch` so it can subscribe as this user.
    twitch_eventsub: Option<EventsubAuth>,
    kick_generation: u64,
    kick_actions: Option<Arc<KickActions>>,
    kick_login: Option<String>,
    youtube_generation: u64,
    youtube_actions: Option<Arc<YoutubeActions>>,
    /// (channel title, channel id) of the YouTube login.
    youtube_account: Option<(String, String)>,
}

impl State {
    fn snapshot(&self) -> LoginState {
        LoginState {
            twitch: self.twitch_auth.as_ref().map(|a| a.login.clone()),
            kick: self.kick_login.clone(),
            youtube: self.youtube_account.as_ref().map(|(name, _)| name.clone()),
            youtube_channel_id: self.youtube_account.as_ref().map(|(_, id)| id.clone()),
            twitch_generation: self.twitch_generation,
            kick_generation: self.kick_generation,
            youtube_generation: self.youtube_generation,
        }
    }
}

/// Serializes disk read-modify-write for Twitch login/logout.
static TWITCH_PERSIST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// Serializes disk read-modify-write for Kick token refreshes vs. login/logout.
static KICK_PERSIST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// Serializes disk read-modify-write for YouTube token refreshes vs. login/logout.
static YOUTUBE_PERSIST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The shared, app-wide login. Clone is cheap (`Arc`/`Handle`/`watch`).
#[derive(Clone)]
pub struct Session {
    state: Arc<Mutex<State>>,
    rt: Handle,
    /// Broadcasts a [`LoginState`] snapshot on every auth change.
    changes: watch::Sender<LoginState>,
    /// Built-in/overridable Twitch app id (Twitch needs no secret).
    twitch_client_id: String,
    twitch_gen: Arc<AtomicU64>,
    kick_gen: Arc<AtomicU64>,
    youtube_gen: Arc<AtomicU64>,
    #[cfg(test)]
    persist: bool,
}

impl Session {
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        let (changes, _) = watch::channel(LoginState::default());
        Self {
            state: Arc::new(Mutex::new(State::default())),
            rt: Handle::current(),
            changes,
            twitch_client_id: "test-client".into(),
            twitch_gen: Arc::new(AtomicU64::new(0)),
            kick_gen: Arc::new(AtomicU64::new(0)),
            youtube_gen: Arc::new(AtomicU64::new(0)),
            persist: false,
        }
    }

    #[cfg(test)]
    pub(crate) async fn set_kick_actions_for_test(&self, login: &str, actions: KickActions) {
        let mut s = self.state.lock().await;
        s.kick_generation += 1;
        let generation = s.kick_generation;
        self.kick_gen.store(generation, Ordering::Release);
        s.kick_actions = Some(Arc::new(actions));
        s.kick_login = Some(login.to_string());
        self.publish_locked(&s, &format!("logged in to Kick as {login} (test)"));
    }
    /// Builds the session, synchronously loading any saved logins so tabs connect
    /// authenticated from their very first join (no anonymous→authed reconnect
    /// race at startup).
    pub fn new(rt: Handle, twitch_client_id: String) -> Self {
        let mut state = State::default();
        let twitch_gen = Arc::new(AtomicU64::new(0));
        let kick_gen = Arc::new(AtomicU64::new(0));
        let youtube_gen = Arc::new(AtomicU64::new(0));
        if let Ok(Some(creds)) = bks_auth::twitch::load() {
            state.twitch_generation = 1;
            twitch_gen.store(1, Ordering::Release);
            set_twitch_scopes(Some(&creds.scopes));
            state.twitch_auth = Some(TwitchAuth {
                login: creds.login.clone(),
                oauth_pass: creds.irc_pass(),
            });
            state.twitch_eventsub = Some(EventsubAuth {
                client_id: twitch_client_id.clone(),
                token: creds.access_token.clone(),
                user_id: creds.user_id.clone(),
                scopes: creds.scopes.clone(),
            });
            let actions = Arc::new(TwitchActions::new(
                twitch_client_id.clone(),
                creds.access_token,
                creds.user_id,
            ));
            spawn_block_list_sync(
                &rt,
                Arc::clone(&actions),
                &creds.scopes,
                Arc::clone(&twitch_gen),
                1,
            );
            state.twitch_actions = Some(actions);
        }
        if let Ok(Some(creds)) = bks_auth::kick::load() {
            state.kick_generation = 1;
            kick_gen.store(1, Ordering::Release);
            state.kick_actions = Some(Arc::new(kick_actions(
                &creds,
                rt.clone(),
                Arc::clone(&kick_gen),
                state.kick_generation,
            )));
            state.kick_login = Some(creds.username);
        }
        if let Ok(Some(creds)) = bks_auth::youtube::load() {
            state.youtube_generation = 1;
            youtube_gen.store(1, Ordering::Release);
            state.youtube_actions = Some(Arc::new(youtube_actions(
                &creds,
                rt.clone(),
                Arc::clone(&youtube_gen),
                state.youtube_generation,
            )));
            state.youtube_account = Some((creds.channel_title, creds.channel_id));
        }

        let (changes, _) = watch::channel(state.snapshot());
        Self {
            state: Arc::new(Mutex::new(state)),
            rt,
            changes,
            twitch_client_id,
            twitch_gen,
            kick_gen,
            youtube_gen,
            #[cfg(test)]
            persist: true,
        }
    }

    /// A receiver tabs use to observe login changes. The current value is the
    /// latest snapshot, so a tab reconciles correctly even if it subscribes after
    /// a change.
    pub fn subscribe(&self) -> watch::Receiver<LoginState> {
        self.changes.subscribe()
    }

    /// The current Twitch auth, if logged in (used in tests).
    #[cfg(test)]
    pub async fn twitch_auth(&self) -> Option<TwitchAuth> {
        self.state.lock().await.twitch_auth.clone()
    }

    /// Snapshots IRC and EventSub auth atomically under one lock so a reconnect
    /// can never start IRC and EventSub with mismatched credentials across a
    /// concurrent login/logout.
    pub async fn twitch_connect_auth(&self) -> (Option<TwitchAuth>, Option<EventsubAuth>) {
        let s = self.state.lock().await;
        (s.twitch_auth.clone(), s.twitch_eventsub.clone())
    }

    pub async fn twitch_actions(&self) -> Option<Arc<TwitchActions>> {
        self.state.lock().await.twitch_actions.clone()
    }

    pub async fn kick_actions(&self) -> Option<Arc<KickActions>> {
        self.state.lock().await.kick_actions.clone()
    }

    pub fn kick_logged_in(&self) -> bool {
        self.changes.borrow().kick()
    }

    pub async fn youtube_actions(&self) -> Option<Arc<YoutubeActions>> {
        self.state.lock().await.youtube_actions.clone()
    }

    pub fn youtube_logged_in(&self) -> bool {
        self.changes.borrow().youtube()
    }

    /// Runs the Google login in the browser with the app's Google client (see
    /// `bks_auth::youtube::active_client`), saves, and applies it.
    pub fn youtube_login(&self, events: Sink) {
        let this = self.clone();
        let Some(client) = bks_auth::youtube::active_client() else {
            if let Err(smol::channel::TrySendError::Full(delivered)) = events.try_send(
                ChatEvent::Error("YouTube login isn't available in this build".into()),
            ) {
                self.rt.spawn(async move {
                    let _ = events.send_delivered(delivered).await;
                });
            }
            return;
        };
        tracing::info!("opening browser for YouTube login");
        self.rt.spawn(async move {
            let creds = match bks_auth::youtube::login(client).await {
                Ok(c) => c,
                Err(err) => {
                    let _ = events
                        .send(ChatEvent::Error(format!("youtube login failed: {err:#}")))
                        .await;
                    return;
                }
            };
            // Apply + bump generation BEFORE saving so any concurrent refresh/logout
            // sees the new generation under `YOUTUBE_PERSIST_LOCK`.
            let expected_gen = this.apply_youtube(creds.clone()).await;
            let youtube_gen = Arc::clone(&this.youtube_gen);
            if let Err(err) = tokio::task::spawn_blocking(move || {
                let _guard = YOUTUBE_PERSIST_LOCK
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if youtube_gen.load(Ordering::Acquire) != expected_gen {
                    return Ok(());
                }
                bks_auth::youtube::save(&creds)
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("{e}")))
            {
                let _ = events
                    .send(ChatEvent::Error(format!(
                        "could not save YouTube login: {err:#}"
                    )))
                    .await;
            }
        });
    }

    pub fn youtube_logout(&self) {
        let this = self.clone();
        self.rt.spawn(async move {
            // Bump generation and clear active state BEFORE clearing disk storage so
            // any in-flight token refresh either finishes before `load()+clear()` (and
            // gets revoked) or observes the generation change under `YOUTUBE_PERSIST_LOCK`.
            let expected_gen = {
                let mut s = this.state.lock().await;
                s.youtube_actions = None;
                s.youtube_account = None;
                s.youtube_generation += 1;
                this.youtube_gen
                    .store(s.youtube_generation, Ordering::Release);
                this.publish_locked(&s, "logged out of YouTube");
                s.youtube_generation
            };
            let youtube_gen = Arc::clone(&this.youtube_gen);
            let stored = tokio::task::spawn_blocking(move || {
                let _guard = YOUTUBE_PERSIST_LOCK
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if youtube_gen.load(Ordering::Acquire) != expected_gen {
                    return None;
                }
                let stored = bks_auth::youtube::load().ok().flatten();
                let _ = bks_auth::youtube::clear();
                stored
            })
            .await
            .ok()
            .flatten();
            if let Some(creds) = stored {
                bks_auth::youtube::revoke(&creds).await;
            }
        });
    }

    /// The current login snapshot, read synchronously (no await) so the GPUI side
    /// can render account status. Reflects the latest broadcast state.
    pub fn login_state(&self) -> LoginState {
        self.changes.borrow().clone()
    }

    /// Runs Twitch OAuth in the browser with the scopes `choice` selects, saves,
    /// and applies the login. `events` is where progress/error notices for
    /// *this attempt* go (the issuing feed); the resulting state change is
    /// broadcast to all tabs.
    pub fn twitch_login(&self, events: Sink, choice: ScopeChoice) {
        let this = self.clone();
        tracing::info!("opening browser for Twitch login");
        self.rt.spawn(async move {
            let creds = match bks_auth::twitch::login(&this.twitch_client_id, choice).await {
                Ok(c) => c,
                Err(err) => {
                    let _ = events
                        .send(ChatEvent::Error(format!("twitch login failed: {err:#}")))
                        .await;
                    return;
                }
            };
            let expected_gen = this.apply_twitch(creds.clone()).await;
            let twitch_gen = Arc::clone(&this.twitch_gen);
            if let Err(err) = tokio::task::spawn_blocking(move || {
                let _guard = TWITCH_PERSIST_LOCK
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if twitch_gen.load(Ordering::Acquire) != expected_gen {
                    return Ok(());
                }
                bks_auth::twitch::save(&creds)
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("{e}")))
            {
                let _ = events
                    .send(ChatEvent::Error(format!(
                        "could not save Twitch login: {err:#}"
                    )))
                    .await;
            }
        });
    }

    pub fn twitch_logout(&self) {
        let this = self.clone();
        self.rt.spawn(async move {
            let expected_gen = {
                let mut s = this.state.lock().await;
                s.twitch_actions = None;
                s.twitch_auth = None;
                s.twitch_eventsub = None;
                s.twitch_generation += 1;
                this.twitch_gen
                    .store(s.twitch_generation, Ordering::Release);
                // Updated under the state lock so concurrent login/logout
                // cannot interleave `TWITCH_SCOPES` out of sync with `state`.
                set_twitch_scopes(None);
                clear_twitch_blocked();
                this.publish_locked(&s, "logged out of Twitch");
                s.twitch_generation
            };
            let twitch_gen = Arc::clone(&this.twitch_gen);
            let _ = tokio::task::spawn_blocking(move || {
                let _guard = TWITCH_PERSIST_LOCK
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if twitch_gen.load(Ordering::Acquire) != expected_gen {
                    return Ok(());
                }
                bks_auth::twitch::clear()
            })
            .await;
        });
    }

    pub fn kick_login(&self, events: Sink) {
        let broker = bks_auth::kick::broker_url();
        let this = self.clone();
        tracing::info!("opening browser for Kick login");
        self.rt.spawn(async move {
            let creds = match bks_auth::kick::login(&broker).await {
                Ok(c) => c,
                Err(err) => {
                    let _ = events
                        .send(ChatEvent::Error(format!("kick login failed: {err:#}")))
                        .await;
                    return;
                }
            };
            // Apply + bump generation BEFORE saving so any concurrent refresh/logout
            // sees the new generation under `KICK_PERSIST_LOCK`.
            let expected_gen = this.apply_kick(creds.clone()).await;
            let kick_gen = Arc::clone(&this.kick_gen);
            if let Err(err) = tokio::task::spawn_blocking(move || {
                let _guard = KICK_PERSIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                if kick_gen.load(Ordering::Acquire) != expected_gen {
                    return Ok(());
                }
                bks_auth::kick::save(&creds)
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("{e}")))
            {
                let _ = events
                    .send(ChatEvent::Error(format!(
                        "could not save Kick login: {err:#}"
                    )))
                    .await;
            }
        });
    }

    pub fn kick_logout(&self) {
        let this = self.clone();
        self.rt.spawn(async move {
            // Invalidate the generation before clearing stored tokens so a racing
            // background refresh or login cannot interleave out of order.
            let expected_gen = {
                let mut s = this.state.lock().await;
                s.kick_actions = None;
                s.kick_login = None;
                s.kick_generation += 1;
                this.kick_gen.store(s.kick_generation, Ordering::Release);
                this.publish_locked(&s, "logged out of Kick");
                s.kick_generation
            };
            #[cfg(test)]
            if !this.persist {
                return;
            }
            let kick_gen = Arc::clone(&this.kick_gen);
            let _ = tokio::task::spawn_blocking(move || {
                let _guard = KICK_PERSIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                if kick_gen.load(Ordering::Acquire) != expected_gen {
                    return Ok(());
                }
                bks_auth::kick::clear()
            })
            .await;
        });
    }

    async fn apply_twitch(&self, creds: bks_auth::twitch::Credentials) -> u64 {
        let scopes = creds.scopes.clone();
        let auth = TwitchAuth {
            login: creds.login.clone(),
            oauth_pass: creds.irc_pass(),
        };
        let eventsub = EventsubAuth {
            client_id: self.twitch_client_id.clone(),
            token: creds.access_token.clone(),
            user_id: creds.user_id.clone(),
            scopes: creds.scopes,
        };
        let actions = Arc::new(TwitchActions::new(
            self.twitch_client_id.clone(),
            creds.access_token,
            creds.user_id,
        ));
        let mut s = self.state.lock().await;
        s.twitch_auth = Some(auth);
        s.twitch_eventsub = Some(eventsub);
        s.twitch_actions = Some(Arc::clone(&actions));
        s.twitch_generation += 1;
        let expected_gen = s.twitch_generation;
        self.twitch_gen.store(expected_gen, Ordering::Release);
        set_twitch_scopes(Some(&scopes));
        clear_twitch_blocked();
        spawn_block_list_sync(
            &self.rt,
            actions,
            &scopes,
            Arc::clone(&self.twitch_gen),
            expected_gen,
        );
        this_publish_locked(
            &self.changes,
            &s,
            &format!("logged in to Twitch as {}", creds.login),
        );
        expected_gen
    }

    async fn apply_kick(&self, creds: bks_auth::kick::Credentials) -> u64 {
        let mut s = self.state.lock().await;
        s.kick_generation += 1;
        let generation = s.kick_generation;
        self.kick_gen.store(generation, Ordering::Release);
        let actions = Arc::new(kick_actions(
            &creds,
            self.rt.clone(),
            Arc::clone(&self.kick_gen),
            generation,
        ));
        s.kick_actions = Some(actions);
        s.kick_login = Some(creds.username.clone());
        self.publish_locked(&s, &format!("logged in to Kick as {}", creds.username));
        generation
    }

    async fn apply_youtube(&self, creds: bks_auth::youtube::Credentials) -> u64 {
        let mut s = self.state.lock().await;
        s.youtube_generation += 1;
        let generation = s.youtube_generation;
        self.youtube_gen.store(generation, Ordering::Release);
        let actions = Arc::new(youtube_actions(
            &creds,
            self.rt.clone(),
            Arc::clone(&self.youtube_gen),
            generation,
        ));
        let title = creds.channel_title.clone();
        s.youtube_actions = Some(actions);
        s.youtube_account = Some((creds.channel_title, creds.channel_id));
        self.publish_locked(&s, &format!("logged in to YouTube as {title}"));
        generation
    }

    /// Pushes the new login snapshot to subscribers while the caller holds
    /// `self.state`'s mutex so concurrent mutations cannot publish out of order.
    fn publish_locked(&self, state: &State, notice: &str) {
        this_publish_locked(&self.changes, state, notice);
    }
}

fn this_publish_locked(changes: &watch::Sender<LoginState>, state: &State, notice: &str) {
    tracing::info!("{notice}");
    changes.send_replace(state.snapshot());
}

/// Builds a refresh-aware [`KickActions`] from saved credentials (carrying the
/// refresh token + broker so it can renew an expired access token on a 401).
fn kick_actions(
    creds: &bks_auth::kick::Credentials,
    rt: Handle,
    kick_gen: Arc<AtomicU64>,
    expected_gen: u64,
) -> KickActions {
    KickActions::new(
        creds.access_token.clone(),
        creds.refresh_token.clone(),
        creds.broker_url.clone(),
    )
    .with_on_refreshed(persist_refreshed_kick(
        creds.user_id.clone(),
        rt,
        kick_gen,
        expected_gen,
    ))
}

/// Returns true only when the stored account matches and no logout/re-login has
/// invalidated `expected_gen`.
fn refresh_still_valid(
    gen_counter: &AtomicU64,
    expected_gen: u64,
    stored_id: &str,
    expected_id: &str,
) -> bool {
    gen_counter.load(Ordering::Acquire) == expected_gen && stored_id == expected_id
}

/// The callback the actions invoke after refreshing their token: merge the rotated
/// `(access, refresh)` tokens into the stored Kick credentials and re-save them
/// off the Tokio async worker thread, verifying both session generation and
/// `user_id` under [`KICK_PERSIST_LOCK`] so a refresh racing a logout/account-switch
/// cannot overwrite cleared or different credentials.
fn persist_refreshed_kick(
    expected_user_id: String,
    rt: Handle,
    kick_gen: Arc<AtomicU64>,
    expected_gen: u64,
) -> bks_kick::OnRefreshed {
    Arc::new(move |access_token: String, refresh_token: String| {
        let expected_user_id = expected_user_id.clone();
        let kick_gen = Arc::clone(&kick_gen);
        rt.spawn_blocking(move || {
            let _guard = KICK_PERSIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if kick_gen.load(Ordering::Acquire) != expected_gen {
                tracing::debug!("skipping Kick refresh persist: session generation changed");
                return;
            }
            match bks_auth::kick::load() {
                Ok(Some(mut creds))
                    if refresh_still_valid(
                        &kick_gen,
                        expected_gen,
                        &creds.user_id,
                        &expected_user_id,
                    ) =>
                {
                    creds.access_token = access_token;
                    creds.refresh_token = refresh_token;
                    if let Err(err) = bks_auth::kick::save(&creds) {
                        tracing::warn!("could not persist refreshed Kick token: {err:#}");
                    }
                }
                Ok(Some(_)) => {
                    tracing::debug!("skipping Kick refresh persist: active account changed");
                }
                _ => tracing::warn!("refreshed Kick token but no stored credentials to update"),
            }
        });
    })
}

/// Builds [`YoutubeActions`] from saved credentials; a refreshed access token
/// is merged back into the stored login off the Tokio async worker thread.
fn youtube_actions(
    creds: &bks_auth::youtube::Credentials,
    rt: Handle,
    youtube_gen: Arc<AtomicU64>,
    expected_gen: u64,
) -> YoutubeActions {
    let expected_channel_id = creds.channel_id.clone();
    let actions = YoutubeActions::new(
        creds.access_token.clone(),
        creds.refresh_token.clone(),
        creds.expires_at,
        creds.client.id.clone(),
        creds.client.secret.clone(),
    );
    actions.set_on_refreshed(Arc::new(move |access, refresh, expires_at| {
        let expected_channel_id = expected_channel_id.clone();
        let youtube_gen = Arc::clone(&youtube_gen);
        rt.spawn_blocking(move || {
            let _guard = YOUTUBE_PERSIST_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if youtube_gen.load(Ordering::Acquire) != expected_gen {
                tracing::debug!("skipping YouTube refresh persist: session generation changed");
                return;
            }
            match bks_auth::youtube::load() {
                Ok(Some(mut creds))
                    if refresh_still_valid(
                        &youtube_gen,
                        expected_gen,
                        &creds.channel_id,
                        &expected_channel_id,
                    ) =>
                {
                    creds.access_token = access;
                    creds.refresh_token = refresh;
                    creds.expires_at = expires_at;
                    if let Err(err) = bks_auth::youtube::save(&creds) {
                        tracing::warn!("could not persist refreshed YouTube token: {err:#}");
                    }
                }
                Ok(Some(_)) => {
                    tracing::debug!("skipping YouTube refresh persist: active account changed");
                }
                _ => tracing::warn!("refreshed YouTube token but no stored credentials to update"),
            }
        });
    }));
    actions
}

/// A Twitch source for a tab: authenticated if logged in, else anonymous.
pub fn twitch_source(auth: Option<TwitchAuth>) -> Arc<TwitchSource> {
    match auth {
        Some(auth) => Arc::new(TwitchSource::authenticated(auth)),
        None => Arc::new(TwitchSource::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn same_account_relogin_publishes_a_new_generation_without_subscribers() {
        let session = Session::for_test();
        let mut creds = bks_auth::twitch::Credentials {
            access_token: "old-token".into(),
            login: "test-user".into(),
            user_id: "1".into(),
            scopes: vec![],
        };
        session.apply_twitch(creds.clone()).await;
        let first = session.login_state();
        let mut changes = session.subscribe();
        creds.access_token = "new-token".into();
        creds.scopes.push("chat:read".into());
        session.apply_twitch(creds).await;
        changes.changed().await.unwrap();
        let second = changes.borrow_and_update().clone();
        assert_eq!(first.twitch, second.twitch);
        assert!(second.twitch_generation > first.twitch_generation);
        assert_eq!(
            session.twitch_auth().await.unwrap().oauth_pass,
            "oauth:new-token"
        );
    }

    #[tokio::test]
    async fn kick_and_youtube_generations_bump_and_gate_refreshes() {
        let session = Session::for_test();
        let kick_creds = bks_auth::kick::Credentials {
            access_token: "k1".into(),
            refresh_token: "kr1".into(),
            username: "kickuser".into(),
            user_id: "42".into(),
            broker_url: "https://example.invalid".into(),
        };
        session.apply_kick(kick_creds.clone()).await;
        let k_first = session.login_state();
        session.apply_kick(kick_creds).await;
        let k_second = session.login_state();
        assert!(k_second.kick_generation > k_first.kick_generation);
        assert!(!refresh_still_valid(
            &session.kick_gen,
            k_first.kick_generation,
            "42",
            "42"
        ));
        assert!(refresh_still_valid(
            &session.kick_gen,
            k_second.kick_generation,
            "42",
            "42"
        ));
        assert!(!refresh_still_valid(
            &session.kick_gen,
            k_second.kick_generation,
            "99",
            "42"
        ));

        let yt_creds = bks_auth::youtube::Credentials {
            access_token: "y1".into(),
            refresh_token: "yr1".into(),
            expires_at: 1000,
            channel_title: "ytuser".into(),
            channel_id: "UC123".into(),
            client: bks_auth::youtube::GoogleClient {
                id: "cid".into(),
                secret: "sec".into(),
            },
        };
        session.apply_youtube(yt_creds.clone()).await;
        let y_first = session.login_state();
        session.apply_youtube(yt_creds).await;
        let y_second = session.login_state();
        assert!(y_second.youtube_generation > y_first.youtube_generation);
        assert!(!refresh_still_valid(
            &session.youtube_gen,
            y_first.youtube_generation,
            "UC123",
            "UC123"
        ));
        assert!(refresh_still_valid(
            &session.youtube_gen,
            y_second.youtube_generation,
            "UC123",
            "UC123"
        ));
    }

    #[test]
    fn twitch_blocked_cache_tracks_updates() {
        let mut blocked = TwitchBlockedUsers::default();
        blocked.replace(&[bks_twitch::Chatter {
            user_id: "100".into(),
            user_login: "BadUser".into(),
            user_name: "BadUser".into(),
        }]);
        assert!(blocked.contains("100", ""));
        assert!(blocked.contains("", "baduser"));
        assert!(!blocked.contains("200", "other"));

        blocked.mark("200".into(), "Troll".into());
        assert!(blocked.contains("200", "troll"));
        blocked.unmark("200", "troll");
        assert!(!blocked.contains("200", "troll"));

        blocked.clear();
        assert!(!blocked.contains("100", "baduser"));
    }
}
