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
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
/// the render-path gates ([`twitch_scope_missing`]) read the lock-free
/// [`TWITCH_SCOPE_MASK`] bitmask instead of acquiring `TWITCH_SCOPES`, falling
/// back to this `RwLock` only for unknown scopes or full-list inspection.
/// Written only by the session (load/login/logout).
static TWITCH_SCOPES: RwLock<Option<Arc<Vec<String>>>> = RwLock::new(None);
/// Bit 63 indicates a logged-in Twitch token with a non-empty granted scope list
/// (i.e. scope gating is active); bits 0..63 mirror [`known_twitch_scope_bit`].
const SCOPE_MASK_ACTIVE: u64 = 1u64 << 63;
static TWITCH_SCOPE_MASK: AtomicU64 = AtomicU64::new(0);

/// Maps every known Twitch OAuth scope used by the app to a distinct bit in
/// `TWITCH_SCOPE_MASK` (`0..63`, never colliding with [`SCOPE_MASK_ACTIVE`]).
fn known_twitch_scope_bit(scope: &str) -> Option<u64> {
    let shift = match scope {
        // Chat core
        "chat:read" => 0,
        "chat:edit" => 1,
        "user:write:chat" => 2,
        "user:read:emotes" => 3,
        "user:read:chat" => 4,
        "user:manage:chat_color" => 5,
        "user:read:blocked_users" => 6,
        "user:manage:blocked_users" => 7,
        // Whispers
        "user:read:whispers" => 8,
        "user:manage:whispers" => 9,
        // Basic moderation
        "moderator:manage:banned_users" => 10,
        "moderator:manage:chat_messages" => 11,
        "moderator:read:chatters" => 12,
        // Full moderation
        "moderator:manage:automod" => 13,
        "moderator:manage:announcements" => 14,
        "moderator:manage:warnings" => 15,
        "moderator:manage:chat_settings" => 16,
        "moderator:manage:shoutouts" => 17,
        "moderator:read:blocked_terms" => 18,
        "moderator:read:unban_requests" => 19,
        "moderator:read:moderators" => 20,
        "moderator:read:vips" => 21,
        "moderator:read:suspicious_users" => 22,
        "moderator:manage:suspicious_users" => 23,
        // Broadcaster
        "channel:manage:raids" => 24,
        "channel:manage:moderators" => 25,
        "channel:manage:vips" => 26,
        "channel:manage:broadcast" => 27,
        "channel:edit:commercial" => 28,
        "channel:read:ads" => 29,
        "clips:edit" => 30,
        "channel:manage:redemptions" => 31,
        "channel:manage:polls" => 32,
        "channel:manage:predictions" => 33,
        "channel:read:hype_train" => 34,
        "channel:read:goals" => 35,
        "channel:read:charity" => 36,
        "bits:read" => 37,
        _ => return None,
    };
    Some(1u64 << shift)
}

fn scope_list_to_mask(scopes: Option<&[String]>) -> u64 {
    let Some(scopes) = scopes else {
        return 0;
    };
    if scopes.is_empty() {
        return 0;
    }
    let mut mask = SCOPE_MASK_ACTIVE;
    for scope in scopes {
        if let Some(bit) = known_twitch_scope_bit(scope) {
            mask |= bit;
        }
    }
    mask
}

#[derive(Clone, Default, PartialEq, Eq)]
struct TwitchBlockedUsers {
    ids: HashSet<String>,
    logins: HashSet<String>,
}

impl TwitchBlockedUsers {
    fn is_empty(&self) -> bool {
        self.ids.is_empty() && self.logins.is_empty()
    }

    fn contains(&self, user_id: &str, login: &str) -> bool {
        if !user_id.is_empty() && self.ids.contains(user_id) {
            return true;
        }
        if login.is_empty() {
            return false;
        }
        if login.bytes().any(|b| b.is_ascii_uppercase()) {
            self.logins.contains(&login.to_ascii_lowercase())
        } else {
            self.logins.contains(login)
        }
    }

    fn clear(&mut self) -> bool {
        let changed = !self.ids.is_empty() || !self.logins.is_empty();
        self.ids.clear();
        self.logins.clear();
        changed
    }

    fn replace(&mut self, users: &[bks_twitch::Chatter]) -> bool {
        let mut next = Self::default();
        for user in users {
            next.mark(user.user_id.clone(), user.user_login.clone());
        }
        if *self == next {
            return false;
        }
        *self = next;
        true
    }

    fn mark(&mut self, user_id: String, login: String) -> bool {
        let mut changed = false;
        if !user_id.is_empty() {
            changed |= self.ids.insert(user_id);
        }
        if !login.is_empty() {
            let lower = if login.bytes().any(|b| b.is_ascii_uppercase()) {
                login.to_ascii_lowercase()
            } else {
                login
            };
            changed |= self.logins.insert(lower);
        }
        changed
    }

    fn unmark(&mut self, user_id: &str, login: &str) -> bool {
        let mut changed = false;
        if !user_id.is_empty() {
            changed |= self.ids.remove(user_id);
        }
        if !login.is_empty() {
            changed |= if login.bytes().any(|b| b.is_ascii_uppercase()) {
                self.logins.remove(&login.to_ascii_lowercase())
            } else {
                self.logins.remove(login)
            };
        }
        changed
    }
}

static TWITCH_BLOCKED: RwLock<Option<TwitchBlockedUsers>> = RwLock::new(None);
static TWITCH_BLOCKED_NON_EMPTY: AtomicBool = AtomicBool::new(false);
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

fn with_blocked_users(f: impl FnOnce(&mut TwitchBlockedUsers) -> bool) {
    let mut guard = TWITCH_BLOCKED.write().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(TwitchBlockedUsers::default);
    if f(map) {
        TWITCH_BLOCKED_NON_EMPTY.store(!map.is_empty(), Ordering::Release);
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
    if !TWITCH_BLOCKED_NON_EMPTY.load(Ordering::Acquire) {
        return false;
    }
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
    if map.replace(users) {
        TWITCH_BLOCKED_NON_EMPTY.store(!map.is_empty(), Ordering::Release);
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
    let mut guard = TWITCH_SCOPES.write().unwrap_or_else(|e| e.into_inner());
    *guard = scopes.map(|s| Arc::new(s.to_vec()));
    TWITCH_SCOPE_MASK.store(scope_list_to_mask(scopes), Ordering::Release);
}

/// The granted Twitch scopes, if logged in (the account row's summary).
pub fn twitch_granted_scopes() -> Option<Arc<Vec<String>>> {
    TWITCH_SCOPES
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Whether the logged-in Twitch token has *at least one* of `scopes` explicitly
/// granted (false when logged out or on a legacy token with an empty scope list).
/// Lock-free for all known Twitch scopes.
pub fn twitch_has_any_scope(scopes: &[&str]) -> bool {
    if scopes.is_empty() {
        return false;
    }
    let mask = TWITCH_SCOPE_MASK.load(Ordering::Acquire);
    if mask & SCOPE_MASK_ACTIVE == 0 {
        return false;
    }
    let mut any_mask = 0u64;
    for &scope in scopes {
        if let Some(bit) = known_twitch_scope_bit(scope) {
            any_mask |= bit;
        } else {
            return match &*TWITCH_SCOPES.read().unwrap_or_else(|e| e.into_inner()) {
                Some(granted) => scopes.iter().any(|r| granted.iter().any(|g| g == r)),
                None => false,
            };
        }
    }
    (mask & any_mask) != 0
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
    let mask = TWITCH_SCOPE_MASK.load(Ordering::Acquire);
    if mask & SCOPE_MASK_ACTIVE == 0 {
        return false;
    }
    let mut req_mask = 0u64;
    for &scope in required {
        if let Some(bit) = known_twitch_scope_bit(scope) {
            req_mask |= bit;
        } else {
            return match &*TWITCH_SCOPES.read().unwrap_or_else(|e| e.into_inner()) {
                Some(granted) if granted.is_empty() => false,
                Some(granted) => required.iter().any(|r| !granted.iter().any(|g| g == r)),
                None => false,
            };
        }
    }
    (mask & req_mask) != req_mask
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

/// Lightweight handle cloned out of a [`PlatformAuthSlot`] so background disk
/// saves/clears/refreshes can serialize against each other and check the
/// slot's generation without holding the async `State` mutex.
#[derive(Clone)]
struct SlotGuard {
    generation: Arc<AtomicU64>,
    persist_lock: Arc<std::sync::Mutex<()>>,
}

struct RefreshPersistence<C> {
    platform: &'static str,
    expected_gen: u64,
    expected_id: String,
    load: fn() -> anyhow::Result<Option<C>>,
    id_of: fn(&C) -> &str,
    save: fn(&C) -> anyhow::Result<()>,
}

impl SlotGuard {
    async fn run_if_gen<R: Send + 'static>(
        self,
        expected_gen: u64,
        op: impl FnOnce() -> anyhow::Result<R> + Send + 'static,
    ) -> anyhow::Result<Option<R>> {
        tokio::task::spawn_blocking(move || {
            let _lock = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
            if self.generation.load(Ordering::Acquire) != expected_gen {
                return Ok(None);
            }
            op().map(Some)
        })
        .await
        .unwrap_or_else(|e| Err(anyhow::anyhow!("{e}")))
    }

    /// Persists a background token refresh off the Tokio async worker thread,
    /// verifying both session generation and account id under `persist_lock` so
    /// a refresh racing a logout/account-switch cannot overwrite cleared or
    /// different credentials.
    fn persist_refresh<C: Send + 'static>(
        &self,
        rt: &Handle,
        spec: RefreshPersistence<C>,
        update: impl FnOnce(&mut C) + Send + 'static,
    ) {
        let guard = self.clone();
        rt.spawn_blocking(move || {
            let _lock = guard.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
            if guard.generation.load(Ordering::Acquire) != spec.expected_gen {
                tracing::debug!(
                    "skipping {} refresh persist: session generation changed",
                    spec.platform
                );
                return;
            }
            match (spec.load)() {
                Ok(Some(mut creds))
                    if refresh_still_valid(
                        &guard.generation,
                        spec.expected_gen,
                        (spec.id_of)(&creds),
                        &spec.expected_id,
                    ) =>
                {
                    update(&mut creds);
                    if let Err(err) = (spec.save)(&creds) {
                        tracing::warn!(
                            "could not persist refreshed {} token: {err:#}",
                            spec.platform
                        );
                    }
                }
                Ok(Some(_)) => {
                    tracing::debug!(
                        "skipping {} refresh persist: active account changed",
                        spec.platform
                    );
                }
                _ => tracing::warn!(
                    "refreshed {} token but no stored credentials to update",
                    spec.platform
                ),
            }
        });
    }
}

/// Per-platform auth slot owning the active credentials/actions, the single
/// monotonic generation counter, and the disk persistence lock.
struct PlatformAuthSlot<T> {
    active: Option<T>,
    generation: Arc<AtomicU64>,
    persist_lock: Arc<std::sync::Mutex<()>>,
}

impl<T> Default for PlatformAuthSlot<T> {
    fn default() -> Self {
        Self {
            active: None,
            generation: Arc::new(AtomicU64::new(0)),
            persist_lock: Arc::new(std::sync::Mutex::new(())),
        }
    }
}

impl<T> PlatformAuthSlot<T> {
    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn guard(&self) -> SlotGuard {
        SlotGuard {
            generation: Arc::clone(&self.generation),
            persist_lock: Arc::clone(&self.persist_lock),
        }
    }

    fn bump(&mut self) -> (u64, SlotGuard) {
        let next = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        (next, self.guard())
    }

    fn set_with(&mut self, build: impl FnOnce(u64, SlotGuard) -> T) -> (u64, SlotGuard) {
        let (generation, guard) = self.bump();
        self.active = Some(build(generation, guard.clone()));
        (generation, guard)
    }

    fn clear(&mut self) -> (u64, SlotGuard) {
        self.active = None;
        self.bump()
    }
}

struct TwitchSlotData {
    actions: Arc<TwitchActions>,
    auth: TwitchAuth,
    /// Credentials for the EventSub moderator feed (token + granted scopes) —
    /// what a tab passes to `run_twitch` so it can subscribe as this user.
    eventsub: EventsubAuth,
}

struct KickSlotData {
    actions: Arc<KickActions>,
    login: String,
}

struct YoutubeSlotData {
    actions: Arc<YoutubeActions>,
    /// (channel title, channel id) of the YouTube login.
    account: (String, String),
}

/// The mutable login state behind the session mutex. The `Arc` action handles and
/// auth are what tabs pull at send/connect time; the account names and
/// generations mirror into the broadcast snapshot.
#[derive(Default)]
struct State {
    twitch: PlatformAuthSlot<TwitchSlotData>,
    kick: PlatformAuthSlot<KickSlotData>,
    youtube: PlatformAuthSlot<YoutubeSlotData>,
}

impl State {
    fn snapshot(&self) -> LoginState {
        LoginState {
            twitch: self.twitch.active.as_ref().map(|d| d.auth.login.clone()),
            kick: self.kick.active.as_ref().map(|d| d.login.clone()),
            youtube: self.youtube.active.as_ref().map(|d| d.account.0.clone()),
            youtube_channel_id: self.youtube.active.as_ref().map(|d| d.account.1.clone()),
            twitch_generation: self.twitch.generation(),
            kick_generation: self.kick.generation(),
            youtube_generation: self.youtube.generation(),
        }
    }
}

/// The shared, app-wide login. Clone is cheap (`Arc`/`Handle`/`watch`).
#[derive(Clone)]
pub struct Session {
    state: Arc<Mutex<State>>,
    rt: Handle,
    /// Broadcasts a [`LoginState`] snapshot on every auth change.
    changes: watch::Sender<LoginState>,
    /// Built-in/overridable Twitch app id (Twitch needs no secret).
    twitch_client_id: String,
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
            persist: false,
        }
    }

    #[cfg(test)]
    pub(crate) async fn set_kick_actions_for_test(&self, login: &str, actions: KickActions) {
        let mut s = self.state.lock().await;
        s.kick.set_with(|_, _| KickSlotData {
            actions: Arc::new(actions),
            login: login.to_string(),
        });
        self.publish_locked(&s, &format!("logged in to Kick as {login} (test)"));
    }

    /// Builds the session, synchronously loading any saved logins so tabs connect
    /// authenticated from their very first join (no anonymous→authed reconnect
    /// race at startup).
    pub fn new(rt: Handle, twitch_client_id: String) -> Self {
        let mut state = State::default();
        if let Ok(Some(creds)) = bks_auth::twitch::load() {
            let scopes = creds.scopes.clone();
            let (generation, guard) = state
                .twitch
                .set_with(|_, _| build_twitch_slot(&twitch_client_id, creds));
            set_twitch_scopes(Some(&scopes));
            if let Some(ref data) = state.twitch.active {
                spawn_block_list_sync(
                    &rt,
                    Arc::clone(&data.actions),
                    &scopes,
                    guard.generation,
                    generation,
                );
            }
        }
        if let Ok(Some(creds)) = bks_auth::kick::load() {
            let username = creds.username.clone();
            state.kick.set_with(|generation, guard| KickSlotData {
                actions: Arc::new(kick_actions(&creds, rt.clone(), guard, generation)),
                login: username,
            });
        }
        if let Ok(Some(creds)) = bks_auth::youtube::load() {
            let account = (creds.channel_title.clone(), creds.channel_id.clone());
            state.youtube.set_with(|generation, guard| YoutubeSlotData {
                actions: Arc::new(youtube_actions(&creds, rt.clone(), guard, generation)),
                account,
            });
        }

        let (changes, _) = watch::channel(state.snapshot());
        Self {
            state: Arc::new(Mutex::new(state)),
            rt,
            changes,
            twitch_client_id,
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
        self.state
            .lock()
            .await
            .twitch
            .active
            .as_ref()
            .map(|d| d.auth.clone())
    }

    /// Snapshots IRC and EventSub auth atomically under one lock so a reconnect
    /// can never start IRC and EventSub with mismatched credentials across a
    /// concurrent login/logout.
    pub async fn twitch_connect_auth(&self) -> (Option<TwitchAuth>, Option<EventsubAuth>) {
        let s = self.state.lock().await;
        match &s.twitch.active {
            Some(d) => (Some(d.auth.clone()), Some(d.eventsub.clone())),
            None => (None, None),
        }
    }

    pub async fn twitch_actions(&self) -> Option<Arc<TwitchActions>> {
        self.state
            .lock()
            .await
            .twitch
            .active
            .as_ref()
            .map(|d| Arc::clone(&d.actions))
    }

    pub async fn kick_actions(&self) -> Option<Arc<KickActions>> {
        self.state
            .lock()
            .await
            .kick
            .active
            .as_ref()
            .map(|d| Arc::clone(&d.actions))
    }

    pub fn kick_logged_in(&self) -> bool {
        self.changes.borrow().kick()
    }

    pub async fn youtube_actions(&self) -> Option<Arc<YoutubeActions>> {
        self.state
            .lock()
            .await
            .youtube
            .active
            .as_ref()
            .map(|d| Arc::clone(&d.actions))
    }

    pub fn youtube_logged_in(&self) -> bool {
        self.changes.borrow().youtube()
    }

    /// The current login snapshot, read synchronously (no await) so the GPUI side
    /// can render account status. Reflects the latest broadcast state.
    pub fn login_state(&self) -> LoginState {
        self.changes.borrow().clone()
    }

    /// Runs a browser OAuth flow, applies the credentials to in-memory state
    /// (bumping the slot's generation first so racing refreshes/logouts observe
    /// it under the persist lock), and saves them to disk.
    fn login_and_persist<C, LoginFut, ApplyFut>(
        &self,
        platform: &'static str,
        events: Sink,
        login_fut: LoginFut,
        apply: impl FnOnce(Session, C) -> ApplyFut + Send + 'static,
        save: fn(&C) -> anyhow::Result<()>,
    ) where
        C: Clone + Send + 'static,
        LoginFut: Future<Output = anyhow::Result<C>> + Send + 'static,
        ApplyFut: Future<Output = (u64, SlotGuard)> + Send + 'static,
    {
        let this = self.clone();
        tracing::info!("opening browser for {platform} login");
        self.rt.spawn(async move {
            let creds = match login_fut.await {
                Ok(c) => c,
                Err(err) => {
                    let _ = events
                        .send(ChatEvent::Error(format!(
                            "{} login failed: {err:#}",
                            platform.to_ascii_lowercase()
                        )))
                        .await;
                    return;
                }
            };
            let (expected_gen, guard) = apply(this, creds.clone()).await;
            if let Err(err) = guard.run_if_gen(expected_gen, move || save(&creds)).await {
                let _ = events
                    .send(ChatEvent::Error(format!(
                        "could not save {platform} login: {err:#}"
                    )))
                    .await;
            }
        });
    }

    /// Clears in-memory state and advances generation BEFORE clearing disk
    /// storage so any racing refresh/login observes the generation change under
    /// the slot's persist lock.
    fn logout_and_clear<R, PostFut>(
        &self,
        clear_state: impl FnOnce(&mut State) -> (u64, SlotGuard, &'static str) + Send + 'static,
        clear_disk: impl FnOnce() -> anyhow::Result<R> + Send + 'static,
        post_clear: impl FnOnce(R) -> PostFut + Send + 'static,
    ) where
        R: Send + 'static,
        PostFut: Future<Output = ()> + Send + 'static,
    {
        let this = self.clone();
        self.rt.spawn(async move {
            let (expected_gen, guard) = {
                let mut s = this.state.lock().await;
                let (expected_gen, guard, notice) = clear_state(&mut s);
                this.publish_locked(&s, notice);
                (expected_gen, guard)
            };
            #[cfg(test)]
            if !this.persist {
                return;
            }
            if let Ok(Some(result)) = guard.run_if_gen(expected_gen, clear_disk).await {
                post_clear(result).await;
            }
        });
    }

    /// Runs the Google login in the browser with the app's Google client (see
    /// `bks_auth::youtube::active_client`), saves, and applies it.
    pub fn youtube_login(&self, events: Sink) {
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
        self.login_and_persist(
            "YouTube",
            events,
            bks_auth::youtube::login(client),
            |this, creds| async move { this.apply_youtube(creds).await },
            bks_auth::youtube::save,
        );
    }

    pub fn youtube_logout(&self) {
        self.logout_and_clear(
            |s| {
                let (generation, guard) = s.youtube.clear();
                (generation, guard, "logged out of YouTube")
            },
            || {
                let stored = bks_auth::youtube::load().ok().flatten();
                let _ = bks_auth::youtube::clear();
                Ok(stored)
            },
            |stored| async move {
                if let Some(creds) = stored {
                    bks_auth::youtube::revoke(&creds).await;
                }
            },
        );
    }

    /// Runs Twitch OAuth in the browser with the scopes `choice` selects, saves,
    /// and applies the login. `events` is where progress/error notices for
    /// *this attempt* go (the issuing feed); the resulting state change is
    /// broadcast to all tabs.
    pub fn twitch_login(&self, events: Sink, choice: ScopeChoice) {
        let client_id = self.twitch_client_id.clone();
        self.login_and_persist(
            "Twitch",
            events,
            async move { bks_auth::twitch::login(&client_id, choice).await },
            |this, creds| async move { this.apply_twitch(creds).await },
            bks_auth::twitch::save,
        );
    }

    pub fn twitch_logout(&self) {
        self.logout_and_clear(
            |s| {
                let (generation, guard) = s.twitch.clear();
                // Updated under the state lock so concurrent login/logout
                // cannot interleave `TWITCH_SCOPES` out of sync with `state`.
                set_twitch_scopes(None);
                clear_twitch_blocked();
                (generation, guard, "logged out of Twitch")
            },
            bks_auth::twitch::clear,
            |()| async {},
        );
    }

    pub fn kick_login(&self, events: Sink) {
        let broker = bks_auth::kick::broker_url();
        self.login_and_persist(
            "Kick",
            events,
            async move { bks_auth::kick::login(&broker).await },
            |this, creds| async move { this.apply_kick(creds).await },
            bks_auth::kick::save,
        );
    }

    pub fn kick_logout(&self) {
        self.logout_and_clear(
            |s| {
                let (generation, guard) = s.kick.clear();
                (generation, guard, "logged out of Kick")
            },
            bks_auth::kick::clear,
            |()| async {},
        );
    }

    async fn apply_twitch(&self, creds: bks_auth::twitch::Credentials) -> (u64, SlotGuard) {
        let login = creds.login.clone();
        let scopes = creds.scopes.clone();
        let slot_data = build_twitch_slot(&self.twitch_client_id, creds);
        let actions = Arc::clone(&slot_data.actions);
        let mut s = self.state.lock().await;
        let (expected_gen, guard) = s.twitch.set_with(|_, _| slot_data);
        set_twitch_scopes(Some(&scopes));
        clear_twitch_blocked();
        spawn_block_list_sync(
            &self.rt,
            actions,
            &scopes,
            Arc::clone(&guard.generation),
            expected_gen,
        );
        self.publish_locked(&s, &format!("logged in to Twitch as {login}"));
        (expected_gen, guard)
    }

    async fn apply_kick(&self, creds: bks_auth::kick::Credentials) -> (u64, SlotGuard) {
        let username = creds.username.clone();
        let mut s = self.state.lock().await;
        let (generation, guard) = s.kick.set_with(|generation, guard| KickSlotData {
            actions: Arc::new(kick_actions(&creds, self.rt.clone(), guard, generation)),
            login: creds.username.clone(),
        });
        self.publish_locked(&s, &format!("logged in to Kick as {username}"));
        (generation, guard)
    }

    async fn apply_youtube(&self, creds: bks_auth::youtube::Credentials) -> (u64, SlotGuard) {
        let title = creds.channel_title.clone();
        let mut s = self.state.lock().await;
        let (generation, guard) = s.youtube.set_with(|generation, guard| YoutubeSlotData {
            actions: Arc::new(youtube_actions(&creds, self.rt.clone(), guard, generation)),
            account: (creds.channel_title.clone(), creds.channel_id.clone()),
        });
        self.publish_locked(&s, &format!("logged in to YouTube as {title}"));
        (generation, guard)
    }

    /// Pushes the new login snapshot to subscribers while the caller holds
    /// `self.state`'s mutex so concurrent mutations cannot publish out of order.
    fn publish_locked(&self, state: &State, notice: &str) {
        tracing::info!("{notice}");
        self.changes.send_replace(state.snapshot());
    }
}

fn build_twitch_slot(client_id: &str, creds: bks_auth::twitch::Credentials) -> TwitchSlotData {
    let auth = TwitchAuth {
        login: creds.login.clone(),
        oauth_pass: creds.irc_pass(),
    };
    let eventsub = EventsubAuth {
        client_id: client_id.to_string(),
        token: creds.access_token.clone(),
        user_id: creds.user_id.clone(),
        scopes: creds.scopes,
    };
    let actions = Arc::new(TwitchActions::new(
        client_id.to_string(),
        creds.access_token,
        creds.user_id,
    ));
    TwitchSlotData {
        actions,
        auth,
        eventsub,
    }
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

/// Builds a refresh-aware [`KickActions`] from saved credentials (carrying the
/// refresh token + broker so it can renew an expired access token on a 401).
fn kick_actions(
    creds: &bks_auth::kick::Credentials,
    rt: Handle,
    guard: SlotGuard,
    expected_gen: u64,
) -> KickActions {
    let expected_user_id = creds.user_id.clone();
    KickActions::new(
        creds.access_token.clone(),
        creds.refresh_token.clone(),
        creds.broker_url.clone(),
    )
    .with_on_refreshed(Arc::new(
        move |access_token: String, refresh_token: String| {
            guard.persist_refresh(
                &rt,
                RefreshPersistence {
                    platform: "Kick",
                    expected_gen,
                    expected_id: expected_user_id.clone(),
                    load: bks_auth::kick::load,
                    id_of: |c| &c.user_id,
                    save: bks_auth::kick::save,
                },
                move |creds| {
                    creds.access_token = access_token;
                    creds.refresh_token = refresh_token;
                },
            );
        },
    ))
}

/// Builds [`YoutubeActions`] from saved credentials; a refreshed access token
/// is merged back into the stored login off the Tokio async worker thread.
fn youtube_actions(
    creds: &bks_auth::youtube::Credentials,
    rt: Handle,
    guard: SlotGuard,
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
        guard.persist_refresh(
            &rt,
            RefreshPersistence {
                platform: "YouTube",
                expected_gen,
                expected_id: expected_channel_id.clone(),
                load: bks_auth::youtube::load,
                id_of: |c| &c.channel_id,
                save: bks_auth::youtube::save,
            },
            move |creds| {
                creds.access_token = access;
                creds.refresh_token = refresh;
                creds.expires_at = expires_at;
            },
        );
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
        let (_, k_guard) = session.apply_kick(kick_creds).await;
        let k_second = session.login_state();
        assert!(k_second.kick_generation > k_first.kick_generation);
        assert!(!refresh_still_valid(
            &k_guard.generation,
            k_first.kick_generation,
            "42",
            "42"
        ));
        assert!(refresh_still_valid(
            &k_guard.generation,
            k_second.kick_generation,
            "42",
            "42"
        ));
        assert!(!refresh_still_valid(
            &k_guard.generation,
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
        let (_, y_guard) = session.apply_youtube(yt_creds).await;
        let y_second = session.login_state();
        assert!(y_second.youtube_generation > y_first.youtube_generation);
        assert!(!refresh_still_valid(
            &y_guard.generation,
            y_first.youtube_generation,
            "UC123",
            "UC123"
        ));
        assert!(refresh_still_valid(
            &y_guard.generation,
            y_second.youtube_generation,
            "UC123",
            "UC123"
        ));
    }

    #[test]
    fn twitch_blocked_cache_tracks_updates() {
        let mut blocked = TwitchBlockedUsers::default();
        let chatters = [bks_twitch::Chatter {
            user_id: "100".into(),
            user_login: "BadUser".into(),
            user_name: "BadUser".into(),
        }];
        assert!(blocked.replace(&chatters));
        assert!(!blocked.replace(&chatters), "identical replace is a no-op");
        assert!(blocked.contains("100", ""));
        assert!(blocked.contains("", "baduser"));
        assert!(!blocked.contains("200", "other"));

        assert!(blocked.mark("200".into(), "Troll".into()));
        assert!(!blocked.mark("200".into(), "TROLL".into()));
        assert!(blocked.contains("200", "troll"));
        assert!(blocked.unmark("200", "troll"));
        assert!(!blocked.unmark("200", "troll"));
        assert!(!blocked.contains("200", "troll"));

        assert!(blocked.clear());
        assert!(!blocked.clear());
        assert!(!blocked.contains("100", "baduser"));
    }

    #[test]
    fn scope_bitmask_covers_all_auth_and_command_scopes() {
        let all_auth = bks_auth::twitch::ScopeChoice {
            preset: bks_auth::twitch::ScopePreset::FullModerator,
            broadcaster: true,
            whispers: true,
        }
        .scopes();
        let mut seen = 0u64;
        for scope in &all_auth {
            let bit = known_twitch_scope_bit(scope)
                .unwrap_or_else(|| panic!("missing bit for auth scope {scope}"));
            assert_eq!(bit & SCOPE_MASK_ACTIVE, 0);
            assert_eq!(seen & bit, 0, "duplicate bit for {scope}");
            seen |= bit;
        }
        for cmd in crate::commands::COMMANDS {
            for scope in cmd.twitch_scopes {
                let bit = known_twitch_scope_bit(scope).unwrap_or_else(|| {
                    panic!("missing bit for command /{} scope {scope}", cmd.name)
                });
                assert_ne!(seen & bit, 0, "command scope {scope} not in auth scopes");
            }
        }
        // Empty / None yield 0 (inactive); non-empty sets SCOPE_MASK_ACTIVE + bits.
        assert_eq!(scope_list_to_mask(None), 0);
        assert_eq!(scope_list_to_mask(Some(&[])), 0);
        let mask = scope_list_to_mask(Some(&[
            "moderator:manage:banned_users".into(),
            "user:read:whispers".into(),
        ]));
        assert_ne!(mask & SCOPE_MASK_ACTIVE, 0);
        assert_ne!(
            mask & known_twitch_scope_bit("moderator:manage:banned_users").unwrap(),
            0
        );
        assert_eq!(
            mask & known_twitch_scope_bit("moderator:manage:chat_messages").unwrap(),
            0
        );
    }
}
