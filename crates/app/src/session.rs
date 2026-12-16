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

use std::sync::{Arc, RwLock};

use bks_auth::twitch::ScopeChoice;
use bks_kick::KickActions;
use bks_platform::ChatEvent;
use bks_twitch::{EventsubAuth, TwitchActions, TwitchAuth, TwitchSource};
use bks_youtube::YoutubeActions;
use tokio::runtime::Handle;
use tokio::sync::{watch, Mutex};

use crate::source_hub::EventSink as Sink;

/// The Twitch token's *granted* scopes, process-wide (`None` = not logged in) —
/// the render-path gates ([`twitch_scope_missing`]) read this instead of
/// threading the session through every call site, same pattern as the
/// `settings::*` flags. Written only by the session (load/login/logout).
static TWITCH_SCOPES: RwLock<Option<Arc<Vec<String>>>> = RwLock::new(None);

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
    kick_actions: Option<Arc<KickActions>>,
    kick_login: Option<String>,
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
        }
    }
    /// Builds the session, synchronously loading any saved logins so tabs connect
    /// authenticated from their very first join (no anonymous→authed reconnect
    /// race at startup).
    pub fn new(rt: Handle, twitch_client_id: String) -> Self {
        let mut state = State::default();
        if let Ok(Some(creds)) = bks_auth::twitch::load() {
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
            state.twitch_actions = Some(Arc::new(TwitchActions::new(
                twitch_client_id.clone(),
                creds.access_token,
                creds.user_id,
            )));
        }
        if let Ok(Some(creds)) = bks_auth::kick::load() {
            state.kick_actions = Some(Arc::new(kick_actions(&creds, rt.clone())));
            state.kick_login = Some(creds.username);
        }
        if let Ok(Some(creds)) = bks_auth::youtube::load() {
            state.youtube_actions = Some(Arc::new(youtube_actions(&creds, rt.clone())));
            state.youtube_account = Some((creds.channel_title, creds.channel_id));
        }

        let (changes, _) = watch::channel(state.snapshot());
        Self {
            state: Arc::new(Mutex::new(state)),
            rt,
            changes,
            twitch_client_id,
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
            let save_creds = creds.clone();
            if let Err(err) =
                tokio::task::spawn_blocking(move || bks_auth::youtube::save(&save_creds))
                    .await
                    .unwrap_or_else(|e| Err(anyhow::anyhow!("{e}")))
            {
                let _ = events
                    .send(ChatEvent::Error(format!(
                        "could not save YouTube login: {err:#}"
                    )))
                    .await;
            }
            let actions = Arc::new(youtube_actions(&creds, this.rt.clone()));
            let title = creds.channel_title.clone();
            {
                let mut s = this.state.lock().await;
                s.youtube_actions = Some(actions);
                s.youtube_account = Some((creds.channel_title, creds.channel_id));
                this.publish_locked(&s, &format!("logged in to YouTube as {title}"));
            }
        });
    }

    pub fn youtube_logout(&self) {
        let this = self.clone();
        self.rt.spawn(async move {
            let stored = tokio::task::spawn_blocking(|| {
                let stored = bks_auth::youtube::load().ok().flatten();
                let _ = bks_auth::youtube::clear();
                stored
            })
            .await
            .ok()
            .flatten();
            {
                let mut s = this.state.lock().await;
                s.youtube_actions = None;
                s.youtube_account = None;
                this.publish_locked(&s, "logged out of YouTube");
            }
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
            let save_creds = creds.clone();
            if let Err(err) =
                tokio::task::spawn_blocking(move || bks_auth::twitch::save(&save_creds))
                    .await
                    .unwrap_or_else(|e| Err(anyhow::anyhow!("{e}")))
            {
                let _ = events
                    .send(ChatEvent::Error(format!(
                        "could not save Twitch login: {err:#}"
                    )))
                    .await;
            }
            this.apply_twitch(creds).await;
        });
    }

    pub fn twitch_logout(&self) {
        let this = self.clone();
        self.rt.spawn(async move {
            let _ = tokio::task::spawn_blocking(bks_auth::twitch::clear).await;
            {
                let mut s = this.state.lock().await;
                s.twitch_actions = None;
                s.twitch_auth = None;
                s.twitch_eventsub = None;
                s.twitch_generation += 1;
                // Updated under the state lock so concurrent login/logout
                // cannot interleave `TWITCH_SCOPES` out of sync with `state`.
                set_twitch_scopes(None);
                this.publish_locked(&s, "logged out of Twitch");
            }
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
            let save_creds = creds.clone();
            if let Err(err) = tokio::task::spawn_blocking(move || bks_auth::kick::save(&save_creds))
                .await
                .unwrap_or_else(|e| Err(anyhow::anyhow!("{e}")))
            {
                let _ = events
                    .send(ChatEvent::Error(format!(
                        "could not save Kick login: {err:#}"
                    )))
                    .await;
            }
            this.apply_kick(creds).await;
        });
    }

    pub fn kick_logout(&self) {
        let this = self.clone();
        self.rt.spawn(async move {
            let _ = tokio::task::spawn_blocking(bks_auth::kick::clear).await;
            {
                let mut s = this.state.lock().await;
                s.kick_actions = None;
                s.kick_login = None;
                this.publish_locked(&s, "logged out of Kick");
            }
        });
    }

    async fn apply_twitch(&self, creds: bks_auth::twitch::Credentials) {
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
        {
            let mut s = self.state.lock().await;
            s.twitch_auth = Some(auth);
            s.twitch_eventsub = Some(eventsub);
            s.twitch_actions = Some(actions);
            s.twitch_generation += 1;
            set_twitch_scopes(Some(&scopes));
            this_publish_locked(
                &self.changes,
                &s,
                &format!("logged in to Twitch as {}", creds.login),
            );
        }
    }

    async fn apply_kick(&self, creds: bks_auth::kick::Credentials) {
        let actions = Arc::new(kick_actions(&creds, self.rt.clone()));
        {
            let mut s = self.state.lock().await;
            s.kick_actions = Some(actions);
            s.kick_login = Some(creds.username.clone());
            self.publish_locked(&s, &format!("logged in to Kick as {}", creds.username));
        }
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
fn kick_actions(creds: &bks_auth::kick::Credentials, rt: Handle) -> KickActions {
    KickActions::new(
        creds.access_token.clone(),
        creds.refresh_token.clone(),
        creds.broker_url.clone(),
    )
    .with_on_refreshed(persist_refreshed_kick(creds.user_id.clone(), rt))
}

/// The callback the actions invoke after refreshing their token: merge the rotated
/// `(access, refresh)` tokens into the stored Kick credentials and re-save them
/// off the Tokio async worker thread, verifying `user_id` so a refresh racing a
/// logout/account-switch cannot overwrite a different user's credentials.
fn persist_refreshed_kick(expected_user_id: String, rt: Handle) -> bks_kick::OnRefreshed {
    Arc::new(move |access_token: String, refresh_token: String| {
        let expected_user_id = expected_user_id.clone();
        rt.spawn_blocking(move || match bks_auth::kick::load() {
            Ok(Some(mut creds)) if creds.user_id == expected_user_id => {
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
        });
    })
}

/// Builds [`YoutubeActions`] from saved credentials; a refreshed access token
/// is merged back into the stored login off the Tokio async worker thread.
fn youtube_actions(creds: &bks_auth::youtube::Credentials, rt: Handle) -> YoutubeActions {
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
        rt.spawn_blocking(move || match bks_auth::youtube::load() {
            Ok(Some(mut creds)) if creds.channel_id == expected_channel_id => {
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
}
