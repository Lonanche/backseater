//! A tab's handle for acting on its chat: sending, moderation, and connecting.
//!
//! There is one Controller per tab. Login is app-wide (see [`Session`]); a
//! Controller borrows the shared session and channel sources for credentials/
//! actions, while owning this tab's channels and send target. The GPUI side
//! calls these methods; each spawns onto the shared tokio runtime and reports
//! outcomes back as `System` events in this tab's feed.
//!
//! Sending is routed by a per-tab [`SendTarget`] (Twitch / Kick / Both). `/login`
//! etc. delegate to the shared session; channel-targeting actions use this tab's
//! channels.

mod commands;
mod moderation;
mod stream_tools;

use std::collections::HashMap;
use std::sync::Arc;

use bks_kick::{KickActions, KickUserInfo};
use bks_platform::{ChatEvent, ChatSource};
use bks_twitch::{TwitchActions, TwitchSource, TwitchUserCard};
use bks_youtube::YoutubeActions;
use tokio::runtime::Handle;
use tokio::sync::Mutex;

use crate::emote_cache;
use crate::session::{self, Session};
use crate::source_hub::EventSink as Sink;

const MAX_KICK_USER_IDS: usize = 10_000;

#[derive(Default)]
struct KickUserIds {
    ids: HashMap<String, u64>,
    order: std::collections::VecDeque<String>,
}

impl KickUserIds {
    fn note(&mut self, login: &str, user_id: u64) {
        let mut owned = None;
        let key: &str = if login.is_ascii() && !login.bytes().any(|b| b.is_ascii_uppercase()) {
            login
        } else {
            owned.insert(login.to_lowercase()).as_str()
        };
        if let Some(existing) = self.ids.get_mut(key) {
            *existing = user_id;
            return;
        }
        while self.ids.len() >= MAX_KICK_USER_IDS {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.ids.remove(&oldest);
        }
        let owned = owned.unwrap_or_else(|| login.to_string());
        self.order.push_back(owned.clone());
        self.ids.insert(owned, user_id);
    }

    fn get(&self, login: &str) -> Option<u64> {
        if login.is_ascii() && !login.bytes().any(|b| b.is_ascii_uppercase()) {
            self.ids.get(login).copied()
        } else {
            self.ids.get(&login.to_lowercase()).copied()
        }
    }
}

/// The message a pending reply points at: which platform + the parent's id, plus
/// the parent author/body so a reply's local echo (Twitch) can show the same
/// "replying to" line. Built by the UI when the user clicks a row's reply button.
#[derive(Clone)]
pub struct ReplyTo {
    pub platform: bks_core::Platform,
    pub message_id: String,
    pub parent: bks_core::ReplyParent,
    /// The parent's renderable tokens (text + emotes), so the "replying to" bar can
    /// show its emotes inline. Not sent — only the id + author/text reach the wire.
    pub parent_elements: Vec<bks_core::MessageElement>,
}

/// Which platform(s) typed messages + commands go to. Cycled by the UI toggle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SendTarget {
    #[default]
    Twitch,
    Kick,
    /// YouTube is never part of `Both` (which stays Twitch + Kick).
    YouTube,
    Both,
}

impl SendTarget {
    /// The human label used in the "send target: X" status line.
    fn label(self) -> &'static str {
        match self {
            SendTarget::Twitch => "Twitch",
            SendTarget::Kick => "Kick",
            SendTarget::YouTube => "YouTube",
            SendTarget::Both => "Twitch + Kick",
        }
    }
}

/// A Twitch role change (grant/revoke moderator or VIP), driven by the usercard's
/// buttons. Separate from moderation actions because these are owner-only Helix
/// calls (not part of the ban family) and Twitch-only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Moderator,
    Vip,
}

/// The two native Twitch emote sets [`Controller::fetch_twitch_emotes`]
/// returns: `personal` is everything the logged-in user can use (autocomplete
/// draws only from these), `channel` is the viewed channel's remaining
/// (locked) emotes, shown in the picker only. Serde so the last fetch can be
/// disk-cached for a warm start (see [`crate::emote_cache`]).
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct TwitchEmotes {
    #[serde(default)]
    pub personal: Vec<bks_core::Emote>,
    #[serde(default)]
    pub channel: Vec<bks_core::Emote>,
}

/// A Twitch channel's mutable connection state, shared by its producer and all
/// feed controllers that send to it.
#[derive(Default)]
struct State {
    /// Active Twitch source for this channel — anonymous or authed. Cancelled when
    /// swapped (reconnect / channel change) so we never run two at once.
    twitch: Option<Arc<TwitchSource>>,
    twitch_task: Option<tokio::task::JoinHandle<()>>,
}

/// A tab's send/moderate/connect handle. Clone is cheap.
#[derive(Clone)]
pub struct Controller {
    state: Arc<Mutex<State>>,
    /// Shared by all feeds displaying the same Kick channel, independently of
    /// which Twitch channel (if any) accompanies it.
    kick_user_ids: Arc<std::sync::Mutex<KickUserIds>>,
    /// Only the platform producer reconnects/refreshes source state on login.
    /// Feed controllers observe login solely to maintain their own send target.
    owns_sources: bool,
    /// Where typed messages go (per tab). A sync mutex (never held across an
    /// await) so the UI's render-path read can't silently miss under contention
    /// — the old `try_lock().unwrap_or_default()` briefly showed the wrong
    /// target when a tokio task held the state lock.
    target: Arc<std::sync::Mutex<SendTarget>>,
    /// App-wide login (shared across tabs).
    session: Session,
    /// Posts results back into this tab's feed as system notices.
    events: Sink,
    rt: Handle,
    /// This tab's Twitch channel (login, no `#`), empty if none.
    twitch_channel: String,
    /// This tab's Kick channel (slug), empty if none.
    kick_channel: String,
    /// This tab's YouTube source (the canonical channel/video string the reader
    /// joined with), empty if none.
    youtube_channel: String,
}

impl Controller {
    pub(crate) fn new(
        session: Session,
        events: impl Into<Sink>,
        rt: Handle,
        twitch_channel: String,
        kick_channel: String,
    ) -> Self {
        let events = events.into();
        // A Kick-only tab has nowhere else to send, so it starts (and stays)
        // targeted at Kick; anything else defaults to Twitch.
        let target = if twitch_channel.is_empty() && !kick_channel.is_empty() {
            SendTarget::Kick
        } else {
            SendTarget::default()
        };
        Self {
            state: Arc::new(Mutex::new(State::default())),
            kick_user_ids: Arc::new(std::sync::Mutex::new(KickUserIds::default())),
            owns_sources: true,
            target: Arc::new(std::sync::Mutex::new(target)),
            session,
            events,
            rt,
            twitch_channel,
            kick_channel,
            youtube_channel: String::new(),
        }
    }

    /// Sets this tab's YouTube source; a tab with nothing else to send to
    /// targets YouTube from the start.
    pub(crate) fn with_youtube_channel(mut self, channel: String) -> Self {
        if self.twitch_channel.is_empty() && self.kick_channel.is_empty() && !channel.is_empty() {
            self.target = Arc::new(std::sync::Mutex::new(SendTarget::YouTube));
        }
        self.youtube_channel = channel;
        self
    }

    /// Shares channel actions without sharing the feed's send target or the
    /// destination of command/login error notices.
    pub(crate) fn with_sources(mut self, twitch: Option<&Self>, kick: Option<&Self>) -> Self {
        if let Some(twitch) = twitch {
            self.state = twitch.state.clone();
        }
        if let Some(kick) = kick {
            self.kick_user_ids = kick.kick_user_ids.clone();
        }
        self.owns_sources = false;
        self
    }

    /// Watches app-wide login changes. A producer also connects its source;
    /// a feed controller only keeps its own send target consistent. Call once
    /// when the producer/feed is created.
    pub fn start(&self) {
        // Do the initial connect and then react to every login change through the
        // same path — one cause-agnostic loop, so a change racing with startup
        // can't be missed and later-opened tabs stay consistent too.
        self.watch_login_changes();
    }

    /// The tokio runtime handle, for spawning app-global background work that
    /// isn't tied to this tab's channel/session (currently the link-preview
    /// fetch, whose cache is process-wide).
    pub fn runtime(&self) -> Handle {
        self.rt.clone()
    }

    /// Re-joins this tab's Twitch channel with the session's current auth.
    async fn reconnect_twitch(&self) {
        if self.twitch_channel.is_empty() {
            return;
        }
        let (auth, eventsub) = self.session.twitch_connect_auth().await;
        self.connect_twitch(session::twitch_source(auth), eventsub)
            .await;
    }

    /// Source owners reconcile their connection and moderation status once per
    /// login change; feed controllers only reset their own target on Kick logout.
    fn watch_login_changes(&self) {
        let this = self.clone();
        let mut rx = self.session.subscribe();
        self.rt.spawn(async move {
            let reconcile = async {
                let mut prev = rx.borrow_and_update().clone();
                this.normalize_target();
                // Initial connect with whatever's logged in right now.
                if this.owns_sources {
                    this.reconnect_twitch().await;
                    this.refresh_kick_mod_status(false).await;
                }
                while rx.changed().await.is_ok() {
                    let now = rx.borrow_and_update().clone();
                    if this.owns_sources && now.twitch_generation != prev.twitch_generation {
                        this.reconnect_twitch().await;
                    }
                    if prev.kick() && !now.kick() {
                        this.reset_target_off_kick();
                    }
                    if prev.youtube() && !now.youtube() {
                        this.reset_target_off_youtube();
                    }
                    this.normalize_target();
                    // Compare generation, not just account name, so a logout/re-login
                    // or token change re-resolves Kick mod status reliably.
                    if this.owns_sources && now.kick_generation != prev.kick_generation {
                        this.refresh_kick_mod_status(prev.kick.is_some()).await;
                    }
                    prev = now;
                }
            };
            // The session outlives tabs: cancel even without another login event.
            tokio::select! {
                _ = this.events.closed() => {},
                _ = reconcile => {},
            }
            if this.owns_sources {
                this.stop_twitch().await;
            }
        });
    }

    /// Resolves whether the logged-in Kick account moderates this tab's Kick
    /// channel and reports it as a `ModStatus` event (Kick's equivalent of the
    /// Twitch USERSTATE flag — it gates the usercard mod panel + mod-button
    /// strip via `ChannelModel::can_moderate`). Logged out = not a mod; the
    /// broadcaster is a mod by definition (their own usercard doesn't carry the
    /// flag); anyone else is answered by the anonymous per-channel usercard
    /// lookup. A failed lookup keeps the previous state — a transient
    /// Cloudflare hiccup shouldn't strip a real mod's buttons — and mid-session
    /// grants/removals are corrected from our own messages' badges
    /// (`sync_kick_mod_from_message`).
    async fn refresh_kick_mod_status(&self, switched_account: bool) {
        if self.kick_channel.is_empty() {
            return;
        }
        let (is_mod, is_broadcaster) = match self.session.login_state().kick {
            None => (false, false),
            Some(_) if self.kick_is_broadcaster() => (true, true),
            Some(login) => {
                // If switching directly from another Kick account, clear the
                // old account's mod status first so a failed lookup cannot
                // leave stale mod controls active for the new account.
                if switched_account {
                    let _ = self
                        .events
                        .send(ChatEvent::ModStatus {
                            platform: bks_core::Platform::Kick,
                            is_mod: false,
                            is_broadcaster: false,
                        })
                        .await;
                }
                match bks_kick::fetch_user_info(&self.kick_channel, &login).await {
                    Ok(info) => (info.is_moderator, false),
                    Err(err) => {
                        tracing::warn!(
                            "kick mod-status lookup for {} in {} failed: {err:#}",
                            login,
                            self.kick_channel
                        );
                        return;
                    }
                }
            }
        };
        let _ = self
            .events
            .send(ChatEvent::ModStatus {
                platform: bks_core::Platform::Kick,
                is_mod,
                is_broadcaster,
            })
            .await;
    }

    /// Keeps Kick mod status live between logins: every Kick message carries its
    /// author's badges, so the logged-in account's own lines (Kick echoes our
    /// sends back over Pusher) answer "do I mod here?" more freshly than the
    /// login-time lookup — being modded or demodded mid-session corrects itself
    /// the moment the user chats. Historical (backlog) messages are skipped:
    /// their badges are as old as the message. The store dedupes, so re-asserts
    /// with the same value never re-measure the log.
    pub async fn sync_kick_mod_from_message(&self, msg: &bks_core::Message) {
        if msg.historical {
            return;
        }
        let Some(login) = self.session.login_state().kick else {
            return;
        };
        if bks_kick::slugify(&login) != bks_kick::slugify(&msg.author.login) {
            return;
        }
        let is_broadcaster = msg.author.badges.iter().any(|b| b.id == "broadcaster");
        let is_mod = is_broadcaster || msg.author.badges.iter().any(|b| b.id == "moderator");
        let _ = self
            .events
            .send(ChatEvent::ModStatus {
                platform: bks_core::Platform::Kick,
                is_mod,
                is_broadcaster,
            })
            .await;
    }

    /// On Kick logout, a tab targeting Kick/Both can no longer send there, so
    /// fall back to Twitch — unless the tab has no Twitch channel, where Kick
    /// stays the target so a send gets the "log into Kick first" hint.
    fn reset_target_off_kick(&self) {
        if !self.has_twitch() {
            return;
        }
        let mut target = self.target.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(*target, SendTarget::Kick | SendTarget::Both) {
            *target = SendTarget::Twitch;
        }
    }

    /// Moves a target the tab can't send to (e.g. Kick on a Kick + YouTube tab
    /// logged into YouTube only) onto its first sendable one. With nothing
    /// sendable the target stays put, so a send gets that platform's login hint.
    fn normalize_target(&self) {
        let targets = self.send_targets();
        let mut target = self.target.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(first) = targets.first()
            && !targets.contains(&target)
        {
            *target = *first;
        }
    }

    /// On YouTube logout, a YouTube-targeted tab falls back to Twitch, else
    /// Kick (if logged in); a YouTube-only tab keeps it for the login hint.
    fn reset_target_off_youtube(&self) {
        let fallback = if self.has_twitch() {
            SendTarget::Twitch
        } else if self.has_kick() && self.kick_logged_in() {
            SendTarget::Kick
        } else {
            return;
        };
        let mut target = self.target.lock().unwrap_or_else(|e| e.into_inner());
        if *target == SendTarget::YouTube {
            *target = fallback;
        }
    }

    /// Records a Kick chatter's id once at the producer so `/ban`/`/timeout`/
    /// `/unban` from any subscribed feed can resolve seen chatters without an
    /// API lookup. Bounded with FIFO eviction so a 24x7 channel can't grow
    /// unboundedly or drop recent chatters all at once.
    pub fn note_kick_user(&self, login: &str, user_id: u64) {
        self.kick_user_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .note(login, user_id);
    }

    /// Account actions for the settings UI. Each only mutates the shared
    /// [`Session`]; every tab reacts via the login-change subscription. Progress
    /// and error notices for an attempt go to this tab's feed.
    pub fn twitch_login(&self, choice: bks_auth::twitch::ScopeChoice) {
        self.session.twitch_login(self.events.clone(), choice);
    }

    pub fn twitch_logout(&self) {
        self.session.twitch_logout();
    }

    pub fn kick_login(&self) {
        self.session.kick_login(self.events.clone());
    }

    pub fn kick_logout(&self) {
        self.session.kick_logout();
    }

    pub fn youtube_login(&self) {
        self.session.youtube_login(self.events.clone());
    }

    pub fn youtube_logout(&self) {
        self.session.youtube_logout();
    }

    /// Whether the user is logged into YouTube.
    pub fn youtube_logged_in(&self) -> bool {
        self.session.youtube_logged_in()
    }

    /// Whether this tab has a YouTube source set.
    pub fn has_youtube(&self) -> bool {
        !self.youtube_channel.is_empty()
    }

    /// The send targets this tab can cycle through, in toggle order: each
    /// platform it has (Kick/YouTube only while logged in), plus Both when
    /// Twitch and Kick both qualify.
    pub fn send_targets(&self) -> Vec<SendTarget> {
        let mut out = Vec::new();
        let kick = self.has_kick() && self.kick_logged_in();
        if self.has_twitch() {
            out.push(SendTarget::Twitch);
        }
        if kick {
            out.push(SendTarget::Kick);
        }
        if self.has_youtube() && self.youtube_logged_in() {
            out.push(SendTarget::YouTube);
        }
        if self.has_twitch() && kick {
            out.push(SendTarget::Both);
        }
        out
    }

    /// The send target, for the UI toggle to render.
    pub fn send_target(&self) -> SendTarget {
        *self.target.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the user is logged into Kick (controls whether the toggle shows).
    pub fn kick_logged_in(&self) -> bool {
        self.session.kick_logged_in()
    }

    /// Whether the user is logged into Twitch (the composer's placeholder).
    pub fn twitch_logged_in(&self) -> bool {
        self.session.login_state().twitch()
    }

    pub fn twitch_logged_in_as(&self) -> Option<String> {
        self.session.login_state().twitch
    }

    /// Whether the logged-in Kick account owns this tab's Kick channel
    /// (compared as slugs — the login is a display-style username). Twitch's
    /// equivalent is `ChannelModel.twitch_broadcaster` (USERSTATE badge).
    pub fn kick_is_broadcaster(&self) -> bool {
        !self.kick_channel.is_empty()
            && self.session.login_state().kick.is_some_and(|login| {
                bks_kick::slugify(&login) == bks_kick::slugify(&self.kick_channel)
            })
    }

    /// Whether this tab has a Kick channel set (the toggle is only useful then).
    pub fn has_kick(&self) -> bool {
        !self.kick_channel.is_empty()
    }

    /// Whether this tab has a Twitch channel set.
    pub fn has_twitch(&self) -> bool {
        !self.twitch_channel.is_empty()
    }

    /// The tab's Twitch channel login (empty if none is set).
    pub fn twitch_channel(&self) -> &str {
        &self.twitch_channel
    }

    /// Cycles to the next of [`send_targets`](Self::send_targets) (a no-op
    /// with fewer than two — a single-platform tab has nothing to switch to).
    pub fn cycle_send_target(&self) {
        let targets = self.send_targets();
        if targets.len() < 2 {
            return;
        }
        let mut target = self.target.lock().unwrap_or_else(|e| e.into_inner());
        let next = targets
            .iter()
            .position(|t| t == &*target)
            .map_or(0, |i| (i + 1) % targets.len());
        *target = targets[next];
        tracing::info!("send target: {}", target.label());
    }

    /// Switches the send target to a specific platform (used by right-click-to-tag:
    /// right-clicking a chatter targets their platform so the tag lands in the right
    /// chat). A no-op when the tab lacks that platform, or when it's Kick and the
    /// user isn't logged into Kick (there's nothing to send to). Logs the
    /// "send target: X" line only on a real change; returns whether it changed.
    pub fn set_send_target(&self, platform: bks_core::Platform) -> bool {
        let want = match platform {
            bks_core::Platform::Twitch if self.has_twitch() => SendTarget::Twitch,
            bks_core::Platform::Kick if self.has_kick() && self.kick_logged_in() => {
                SendTarget::Kick
            }
            bks_core::Platform::YouTube if self.has_youtube() && self.youtube_logged_in() => {
                SendTarget::YouTube
            }
            _ => return false,
        };
        let mut target = self.target.lock().unwrap_or_else(|e| e.into_inner());
        if *target == want {
            return false;
        }
        *target = want;
        tracing::info!("send target: {}", want.label());
        true
    }

    /// Reports a user-facing error in this tab's feed (a copyable error row).
    pub(crate) fn notice(&self, msg: impl Into<String>) {
        if let Err(smol::channel::TrySendError::Full(delivered)) =
            self.events.try_send(ChatEvent::Error(msg.into()))
        {
            let sink = self.events.clone();
            self.rt.spawn(async move {
                let _ = sink.send_delivered(delivered).await;
            });
        }
    }

    /// Posts a muted confirmation row tagged with `platform`'s icon.
    pub(super) fn confirm_platform(&self, platform: bks_core::Platform, msg: impl Into<String>) {
        if let Err(smol::channel::TrySendError::Full(delivered)) =
            self.events.try_send(ChatEvent::PlatformNotice {
                platform,
                text: msg.into(),
            })
        {
            let sink = self.events.clone();
            self.rt.spawn(async move {
                let _ = sink.send_delivered(delivered).await;
            });
        }
    }

    /// Posts a muted confirmation row (a successful command with no other
    /// visible effect — warn/shoutout/raid). Errors go through [`Self::notice`].
    pub(super) fn confirm(&self, msg: impl Into<String>) {
        if let Err(smol::channel::TrySendError::Full(delivered)) =
            self.events.try_send(ChatEvent::Notice(msg.into()))
        {
            let sink = self.events.clone();
            self.rt.spawn(async move {
                let _ = sink.send_delivered(delivered).await;
            });
        }
    }

    /// The Twitch actions client, posting the "log in first" hint when logged
    /// out — the shared guard of every authed Twitch method here.
    pub(super) async fn twitch_actions_or_hint(&self) -> Option<Arc<TwitchActions>> {
        let actions = self.session.twitch_actions().await;
        if actions.is_none() {
            self.notice("log into Twitch first (Settings → Account)");
        }
        actions
    }

    /// The Kick actions client, posting the "log in first" hint when logged out.
    pub(super) async fn kick_actions_or_hint(&self) -> Option<Arc<KickActions>> {
        let actions = self.session.kick_actions().await;
        if actions.is_none() {
            self.notice("log into Kick first (Settings → Account)");
        }
        actions
    }

    /// The YouTube actions client, posting the "log in first" hint when logged out.
    pub(super) async fn youtube_actions_or_hint(&self) -> Option<Arc<YoutubeActions>> {
        let actions = self.session.youtube_actions().await;
        if actions.is_none() {
            self.notice("log into YouTube first (Settings → Account)");
        }
        actions
    }

    /// Whether this tab has a Twitch channel, posting the explanatory notice
    /// when it doesn't.
    pub(super) fn require_twitch_channel(&self) -> bool {
        if self.twitch_channel.is_empty() {
            self.notice("this tab has no Twitch channel");
            return false;
        }
        true
    }

    pub(super) fn is_own_twitch_channel(&self) -> bool {
        !self.twitch_channel.is_empty()
            && self
                .session
                .login_state()
                .twitch
                .as_deref()
                .is_some_and(|login| login.eq_ignore_ascii_case(&self.twitch_channel))
    }

    pub(super) fn require_own_twitch_channel(&self, action: &str) -> bool {
        if !self.require_twitch_channel() {
            return false;
        }
        if !self.is_own_twitch_channel() {
            self.notice(format!(
                "{action} can only be used in your own Twitch channel"
            ));
            return false;
        }
        true
    }

    /// Whether this tab has a Kick channel, posting the explanatory notice
    /// when it doesn't.
    pub(super) fn require_kick_channel(&self) -> bool {
        if self.kick_channel.is_empty() {
            self.notice("this tab has no Kick channel");
            return false;
        }
        true
    }

    /// Fetches the Twitch usercard for `login` (account info + follow age for this
    /// tab's channel) and delivers the result over `reply`. Requires Twitch login;
    /// sends `Err` describing why if not authed or the lookup fails.
    pub fn fetch_twitch_usercard(
        &self,
        login: String,
        reply: smol::channel::Sender<anyhow::Result<TwitchUserCard>>,
    ) {
        let this = self.clone();
        self.rt.spawn(async move {
            let result = match this.session.twitch_actions().await {
                Some(actions) => actions.usercard(&login, &this.twitch_channel).await,
                None => Err(anyhow::anyhow!("log into Twitch to see account details")),
            };
            let _ = reply.send(result).await;
        });
    }

    /// Fetches this tab's Twitch viewer list (Helix chatters — broadcaster/mod
    /// only) and delivers the result over `reply`. Sends `Err` describing why
    /// when not logged in or when Twitch refuses (not a mod, old token).
    pub fn fetch_twitch_chatters(
        &self,
        reply: smol::channel::Sender<anyhow::Result<bks_twitch::Chatters>>,
    ) {
        let this = self.clone();
        self.rt.spawn(async move {
            let result = match this.session.twitch_actions().await {
                Some(actions) => actions.chatters(&this.twitch_channel).await,
                None => Err(anyhow::anyhow!(
                    "log into Twitch (Settings → Account) to fetch the viewer list — \
                     Twitch only shows it to the broadcaster and moderators"
                )),
            };
            let _ = reply.send(result).await;
        });
    }

    /// Fetches the Kick usercard for `login` (this chatter's standing in this
    /// tab's channel — follow date, sub months, mod flag) and delivers the result
    /// over `reply`. Unauthenticated: the lookup hits Kick's Cloudflare-fronted
    /// endpoint directly via the emulated client, so it works whether or not we're
    /// logged into Kick.
    pub fn fetch_kick_usercard(
        &self,
        login: String,
        reply: smol::channel::Sender<anyhow::Result<KickUserInfo>>,
    ) {
        let channel = self.kick_channel.clone();
        self.rt.spawn(async move {
            let result = bks_kick::fetch_user_info(&channel, &login).await;
            let _ = reply.send(result).await;
        });
    }

    /// Fetches the logged-in user's native Twitch emotes for the picker +
    /// autocomplete, delivering both sets over `reply`: the emotes the user can
    /// actually use (sub/follower/global — autocomplete draws only from these)
    /// and the viewed channel's own set with the usable ones removed (picker
    /// display only — a locked sub emote shows there like Twitch web, but must
    /// never autocomplete into a message that would send as plain text).
    /// Sends empty sets when not logged into Twitch.
    ///
    /// May send **twice**: last session's disk-cached sets first (instant warm
    /// start at launch), then the fresh fetch, which also re-persists the
    /// cache. The receiver just applies whatever arrives, in order.
    pub fn fetch_twitch_emotes(&self, reply: smol::channel::Sender<TwitchEmotes>) {
        let this = self.clone();
        self.rt.spawn(async move {
            let Some(actions) = this.session.twitch_actions().await else {
                let _ = reply.send(TwitchEmotes::default()).await;
                return;
            };
            let channel = this.twitch_channel.clone();
            let own_id = actions.own_user_id().to_string();
            let cache_channel = channel.clone();
            let cached =
                tokio::task::spawn_blocking(move || emote_cache::load(&own_id, &cache_channel))
                    .await
                    .ok()
                    .flatten();
            let had_cache = match cached {
                Some(cached) => reply.send(cached).await.is_ok(),
                None => false,
            };
            // Fetched concurrently; a failure of either just yields fewer
            // emotes. The channel makes its follower emotes part of the
            // usable set too.
            let channel = (!channel.is_empty()).then_some(channel);
            let (personal, channel_emotes) = actions.native_emotes(channel.as_deref()).await;
            let personal = match personal {
                Ok(p) => p,
                Err(e) => {
                    let rate_limited = e
                        .downcast_ref::<reqwest::Error>()
                        .and_then(|re| re.status())
                        == Some(reqwest::StatusCode::TOO_MANY_REQUESTS);
                    if rate_limited {
                        tracing::warn!(
                            "fetching personal Twitch emotes was rate-limited by \
                             Twitch (429); reopen the picker to retry"
                        );
                    } else {
                        tracing::warn!(
                            "fetching personal Twitch emotes failed ({e:#}); \
                             log out and back in if your token predates the \
                             user:read:emotes scope"
                        );
                    }
                    if had_cache {
                        return;
                    }
                    Vec::new()
                }
            };
            let usable: std::collections::HashSet<&str> =
                personal.iter().map(|e| e.name.as_str()).collect();
            let channel_ok = channel_emotes.is_ok();
            let channel_set: Vec<bks_core::Emote> = channel_emotes
                .unwrap_or_default()
                .into_iter()
                .filter(|e| !usable.contains(e.name.as_str()))
                .collect();
            let emotes = TwitchEmotes {
                personal,
                channel: channel_set,
            };
            if channel_ok {
                let own_id = actions.own_user_id().to_string();
                let cache_channel = this.twitch_channel.clone();
                let emotes_copy = emotes.clone();
                tokio::task::spawn_blocking(move || {
                    emote_cache::save(&own_id, &cache_channel, &emotes_copy)
                });
            }
            let _ = reply.send(emotes).await;
        });
    }

    /// Sends `/me text` as an action message on Twitch (the one slash command
    /// Twitch IRC still interprets inside a PRIVMSG). Kick has no equivalent.
    pub(super) fn send_me(&self, text: String, target: SendTarget) {
        if target != SendTarget::Twitch {
            return self.notice("/me is Twitch-only — switch the send target to Twitch");
        }
        let this = self.clone();
        self.rt.spawn(async move {
            if !this.require_twitch_channel() {
                return;
            }
            let src = this.state.lock().await.twitch.clone();
            match src {
                Some(src) => {
                    if let Err(err) = src
                        .send(&this.twitch_channel, &format!("/me {text}"), None)
                        .await
                    {
                        this.notice(format!("twitch: {err:#}"));
                    }
                }
                None => this.notice("log into Twitch first (Settings → Account)"),
            }
        });
    }

    pub(super) fn send(&self, text: String, target: SendTarget) {
        let this = self.clone();
        self.rt.spawn(async move {
            let twitch = this.state.lock().await.twitch.clone();
            if matches!(target, SendTarget::Twitch | SendTarget::Both)
                && !this.twitch_channel.is_empty()
            {
                match twitch {
                    Some(src) => {
                        if let Err(err) = src.send(&this.twitch_channel, &text, None).await {
                            this.notice(format!("twitch: {err:#}"));
                        }
                    }
                    None => this.notice("Twitch is connecting — try again in a moment"),
                }
            }
            if matches!(target, SendTarget::Kick | SendTarget::Both)
                && !this.kick_channel.is_empty()
            {
                match this.session.kick_actions().await {
                    Some(actions) => this.send_kick(&actions, &text, None).await,
                    None => this.notice("not logged into Kick (Settings → Account)"),
                }
            }
            if target == SendTarget::YouTube {
                this.send_youtube(&text).await;
            }
        });
    }

    /// YouTube send through the Data API (20 quota units per message). The
    /// message shows up in chat through the InnerTube reader, so no local echo.
    async fn send_youtube(&self, text: &str) {
        if self.youtube_channel.is_empty() {
            return self.notice("this tab has no YouTube channel");
        }
        if let Some(actions) = self.youtube_actions_or_hint().await
            && let Err(err) = actions.send(&self.youtube_channel, text).await
        {
            self.report_youtube_error(&err);
        }
    }

    /// Reports a YouTube action error; an expired login logs out everywhere.
    pub(super) fn report_youtube_error(&self, err: &anyhow::Error) {
        self.notice(format!("{err:#}"));
        if err.downcast_ref::<bks_youtube::AuthExpired>().is_some() {
            self.session.youtube_logout();
        }
    }

    /// Sends `text` as a threaded reply to `reply.message_id` on the parent's
    /// platform (ignoring the send-target toggle — you reply where the message is).
    pub(super) fn send_reply(&self, text: String, reply: ReplyTo) {
        let this = self.clone();
        self.rt.spawn(async move {
            match reply.platform {
                bks_core::Platform::Twitch => {
                    if this.twitch_channel.is_empty() {
                        return this.notice("this tab has no Twitch channel");
                    }
                    let src = this.state.lock().await.twitch.clone();
                    match src {
                        Some(src) => {
                            if let Err(err) = src
                                .send_reply(
                                    &this.twitch_channel,
                                    &text,
                                    &reply.message_id,
                                    reply.parent,
                                )
                                .await
                            {
                                this.notice(format!("twitch: {err:#}"));
                            }
                        }
                        None => this.notice("log into Twitch to reply (Settings → Account)"),
                    }
                }
                bks_core::Platform::Kick => {
                    if this.kick_channel.is_empty() {
                        return this.notice("this tab has no Kick channel");
                    }
                    match this.session.kick_actions().await {
                        Some(actions) => {
                            this.send_kick(&actions, &text, Some(&reply.message_id))
                                .await
                        }
                        None => this.notice("log into Kick to reply (Settings → Account)"),
                    }
                }
                // YouTube chat has no threads — mention the author instead.
                bks_core::Platform::YouTube => {
                    let name = reply.parent.author.trim_start_matches('@');
                    this.send_youtube(&format!("@{name} {text}")).await;
                }
                _ => this.notice("replies aren't supported on this platform"),
            }
        });
    }

    /// Kick send: resolve the broadcaster id then POST the message (optionally as a
    /// reply to `reply_to`).
    async fn send_kick(&self, actions: &KickActions, text: &str, reply_to: Option<&str>) {
        match actions.broadcaster_id(&self.kick_channel).await {
            Ok(id) => {
                if let Err(err) = actions.send(id, text, reply_to).await {
                    self.report_kick_error(&err);
                }
            }
            Err(err) => self.report_kick_error(&err),
        }
    }

    /// Reports a Kick action error as a notice, and — when the token has truly
    /// expired (refresh failed) — logs out of Kick so the UI stops claiming we're
    /// logged in and every tab falls back to anonymous (via the login broadcast).
    pub(super) fn report_kick_error(&self, err: &anyhow::Error) {
        self.notice(format!("kick: {err:#}"));
        if err.downcast_ref::<bks_kick::AuthExpired>().is_some() {
            self.session.kick_logout();
        }
    }

    /// Replaces this tab's Twitch connection: cancels the old source (closing its
    /// socket + read task) and starts a fresh `run_twitch` for the new one. The
    /// session's EventSub credentials (if logged in) ride along so the moderator
    /// feed connects as this user; a login flip lands back here with the new ones.
    async fn connect_twitch(
        &self,
        source: Arc<TwitchSource>,
        eventsub: Option<bks_twitch::EventsubAuth>,
    ) {
        self.stop_twitch().await;
        let events = self.events.clone();
        let mut state = self.state.lock().await;
        state.twitch = Some(source.clone());
        let connection = crate::bridge::run_twitch(
            source,
            format!("#{}", self.twitch_channel),
            self.events.clone(),
            eventsub,
        );
        state.twitch_task = Some(self.rt.spawn(async move {
            tokio::select! {
                _ = events.closed() => {},
                _ = connection => {},
            }
        }));
    }

    async fn stop_twitch(&self) {
        let task = {
            let mut state = self.state.lock().await;
            if let Some(source) = state.twitch.take() {
                source.cancel();
            }
            state.twitch_task.take()
        };
        // Joining cancellation drops side-feed guards before the replacement
        // starts, and prevents a delayed startup from registering the old login.
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shared_actions_keep_send_targets_and_command_notices_local() {
        let session = Session::for_test();
        let (source_tx, source_rx) = smol::channel::bounded(10);
        let producer = Controller::new(
            session.clone(),
            source_tx,
            Handle::current(),
            "twitch".into(),
            "kick".into(),
        );
        let (first_tx, first_rx) = smol::channel::bounded(10);
        let first = Controller::new(
            session.clone(),
            first_tx,
            Handle::current(),
            "twitch".into(),
            "kick".into(),
        )
        .with_sources(Some(&producer), Some(&producer));
        let (second_tx, second_rx) = smol::channel::bounded(10);
        let second = Controller::new(
            session,
            second_tx,
            Handle::current(),
            String::new(),
            "kick".into(),
        )
        .with_sources(None, Some(&producer));
        assert!(Arc::ptr_eq(&first.state, &producer.state));
        assert!(Arc::ptr_eq(&first.kick_user_ids, &second.kick_user_ids));
        producer.note_kick_user("Viewer", 123);
        assert_eq!(
            second
                .kick_user_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get("viewer"),
            Some(123)
        );
        *first.target.lock().unwrap_or_else(|e| e.into_inner()) = SendTarget::Both;
        assert!(second.send_target() == SendTarget::Kick);
        first.notice("local error");
        assert!(matches!(
            first_rx.try_recv(),
            Ok(d) if matches!(d.event.as_ref(), ChatEvent::Error(text) if text == "local error")
        ));
        assert!(second_rx.try_recv().is_err());
        assert!(source_rx.try_recv().is_err());
    }

    #[test]
    fn kick_user_ids_evicts_oldest_without_clearing_recent() {
        let mut cache = KickUserIds::default();
        for ix in 0..MAX_KICK_USER_IDS {
            cache.note(&format!("user{ix}"), ix as u64);
        }
        cache.note("user0", 99_999);
        assert_eq!(cache.ids.len(), MAX_KICK_USER_IDS);
        assert_eq!(cache.get("USER0"), Some(99_999));

        cache.note("newest", 123_456);
        assert_eq!(cache.ids.len(), MAX_KICK_USER_IDS);
        assert_eq!(cache.get("user0"), None);
        assert_eq!(cache.get("user1"), Some(1));
        assert_eq!(cache.get("Newest"), Some(123_456));
    }

    #[tokio::test]
    async fn closing_a_feed_does_not_cancel_its_shared_twitch_source() {
        let session = Session::for_test();
        let (source_tx, _source_rx) = smol::channel::bounded(1);
        let producer = Controller::new(
            session.clone(),
            source_tx,
            Handle::current(),
            "channel".into(),
            String::new(),
        );
        let task = tokio::spawn(std::future::pending::<()>());
        let abort = task.abort_handle();
        producer.state.lock().await.twitch_task = Some(task);
        let (tx, rx) = smol::channel::bounded(1);
        let feed = Controller::new(
            session,
            tx,
            Handle::current(),
            "channel".into(),
            String::new(),
        )
        .with_sources(Some(&producer), None);
        let target = Arc::downgrade(&feed.target);
        feed.start();
        drop(feed);
        drop(rx);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while target.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!abort.is_finished());
        producer.stop_twitch().await;
        assert!(abort.is_finished());
    }

    #[tokio::test]
    async fn stopping_twitch_cancels_a_connection_still_starting() {
        let (tx, _rx) = smol::channel::bounded(1);
        let controller = Controller::new(
            Session::for_test(),
            tx,
            Handle::current(),
            "channel".into(),
            String::new(),
        );
        let task = tokio::spawn(std::future::pending::<()>());
        let abort = task.abort_handle();
        {
            let mut state = controller.state.lock().await;
            state.twitch = Some(Arc::new(TwitchSource::new()));
            state.twitch_task = Some(task);
        }
        controller.stop_twitch().await;
        assert!(abort.is_finished());
        let state = controller.state.lock().await;
        assert!(state.twitch.is_none());
        assert!(state.twitch_task.is_none());
    }

    #[tokio::test]
    async fn closing_the_event_receiver_releases_the_login_watcher() {
        let (tx, rx) = smol::channel::bounded(1);
        let controller = Controller::new(
            Session::for_test(),
            tx,
            Handle::current(),
            String::new(),
            String::new(),
        );
        let state = Arc::downgrade(&controller.state);
        controller.start();
        drop(controller);
        tokio::task::yield_now().await;
        assert!(state.upgrade().is_some());
        drop(rx);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while state.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("closed tab retained its controller");
    }
}
