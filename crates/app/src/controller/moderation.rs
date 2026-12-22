//! Cross-platform moderation actions (Twitch, Kick, YouTube) and pins.

use bks_kick::KickActions;
use bks_platform::ChatEvent;
use bks_twitch::TwitchActions;
use bks_youtube::YoutubeActions;

use super::{Controller, Role, SendTarget};

/// A moderation request parsed from a `/command` or triggered by a UI button.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ModAction {
    Ban {
        user: String,
        reason: Option<String>,
    },
    Timeout {
        user: String,
        secs: u32,
        reason: Option<String>,
    },
    Unban {
        user: String,
    },
    Delete {
        message_id: String,
    },
}

impl Controller {
    /// Default pin duration (seconds) — the web clients' usual 20 minutes
    /// (Twitch allows 30–1800s, Kick sends 1200). The pin dialog's chips and
    /// `/pin`'s leading duration override it.
    pub(crate) const PIN_DURATION_SECS: u32 = 1200;

    /// The notice for pin/unpin attempts on Kick: those only exist on
    /// kick.com's site API, which rejects public-API OAuth tokens (it wants the
    /// web client's session token) — disabled until Kick adds public endpoints
    /// (like it eventually did for delete-message).
    pub(crate) const KICK_UNSUPPORTED: &'static str =
        "Kick's API doesn't let third-party apps do this yet — disabled until Kick adds it";

    /// Bans `user` on Twitch directly (used by the per-message mod buttons, which
    /// act on the row's platform regardless of the current send target).
    pub fn ban_twitch(&self, user: String) {
        self.spawn_twitch_mod(ModAction::Ban { user, reason: None });
    }

    /// Times `user` out on Twitch for `secs` seconds (per-message mod button).
    pub fn timeout_twitch(&self, user: String, secs: u32) {
        self.spawn_twitch_mod(ModAction::Timeout {
            user,
            secs,
            reason: None,
        });
    }

    /// Lifts a ban/timeout on `user` on Twitch (usercard Unban button).
    pub fn unban_twitch(&self, user: String) {
        self.spawn_twitch_mod(ModAction::Unban { user });
    }

    /// Allows (`true`) or denies a message AutoMod is holding for review (the
    /// held row's Allow/Deny buttons). The result lands back as an EventSub
    /// `automod.message.update`, which resolves the row in place.
    pub fn automod_twitch(&self, message_id: String, allow: bool) {
        let this = self.clone();
        self.rt.spawn(async move {
            let Some(actions) = this.twitch_actions_or_hint().await else {
                return;
            };
            if let Err(err) = actions.automod_message(&message_id, allow).await {
                this.notice(format!("{err:#}"));
            }
        });
    }

    /// Grants (`grant`) or revokes a Twitch [`Role`] for `user` (usercard
    /// mod/VIP buttons). Owner-only on Twitch's side; a non-owner attempt reports
    /// the API error as a notice.
    pub fn set_role_twitch(&self, role: Role, grant: bool, user: String) {
        let this = self.clone();
        self.rt.spawn(async move {
            let Some(actions) = this.twitch_actions_or_hint().await else {
                return;
            };
            if !this.require_twitch_channel() {
                return;
            }
            if let Err(err) = apply_role(&actions, &this.twitch_channel, role, grant, &user).await {
                this.notice(format!("{err:#}"));
            }
        });
    }

    /// Warns `user` on Twitch with `reason` (usercard Warn button — acts on the
    /// Twitch chatter regardless of the tab's send target, like the ban/timeout
    /// buttons). The chatter must acknowledge the warning before chatting again.
    pub fn warn_twitch(&self, user: String, reason: String) {
        let this = self.clone();
        self.rt.spawn(async move {
            let Some(actions) = this.twitch_actions_or_hint().await else {
                return;
            };
            if !this.require_twitch_channel() {
                return;
            }
            match actions.warn(&this.twitch_channel, &user, &reason).await {
                Ok(()) => this.confirm(format!("warned {user}")),
                Err(err) => this.notice(format!("{err:#}")),
            }
        });
    }

    /// Blocks `user` on the logged-in Twitch account and updates the synced cache.
    pub fn block_twitch(&self, user: String) {
        let this = self.clone();
        self.rt.spawn(async move {
            let Some(actions) = this.twitch_actions_or_hint().await else {
                return;
            };
            match actions.block_user(&user).await {
                Ok(id) => {
                    crate::session::mark_twitch_blocked(id, user.clone());
                    this.confirm(format!("blocked {user} on Twitch"));
                }
                Err(err) => this.notice(format!("{err:#}")),
            }
        });
    }

    /// Unblocks `user` on the logged-in Twitch account and updates the synced cache.
    pub fn unblock_twitch(&self, user: String) {
        let this = self.clone();
        self.rt.spawn(async move {
            let Some(actions) = this.twitch_actions_or_hint().await else {
                return;
            };
            match actions.unblock_user(&user).await {
                Ok(id) => {
                    crate::session::unmark_twitch_blocked(&id, &user);
                    this.confirm(format!("unblocked {user} on Twitch"));
                }
                Err(err) => this.notice(format!("{err:#}")),
            }
        });
    }

    /// Runs a Twitch moderation action, reporting "log in first" when not authed.
    fn spawn_twitch_mod(&self, action: ModAction) {
        let this = self.clone();
        self.rt.spawn(async move {
            if let Some(a) = this.twitch_actions_or_hint().await {
                this.moderate_twitch(&a, action).await;
            }
        });
    }

    /// Bans `user` on Kick (usercard Ban button — acts on the Kick chatter
    /// regardless of the tab's send target).
    pub fn ban_kick(&self, user: String) {
        self.spawn_kick_mod(ModAction::Ban { user, reason: None });
    }

    /// Times `user` out on Kick for `secs` seconds (usercard preset button).
    pub fn timeout_kick(&self, user: String, secs: u32) {
        self.spawn_kick_mod(ModAction::Timeout {
            user,
            secs,
            reason: None,
        });
    }

    /// Lifts a Kick ban/timeout on `user` (usercard Unban button).
    pub fn unban_kick(&self, user: String) {
        self.spawn_kick_mod(ModAction::Unban { user });
    }

    /// Hides `user` (a login or `UC…` channel id) from this tab's YouTube chat
    /// — YouTube's permanent ban (usercard Hide button).
    pub fn hide_youtube(&self, user: String) {
        self.spawn_youtube_mod(ModAction::Ban { user, reason: None });
    }

    /// Times `user` out of this tab's YouTube chat for `secs` seconds.
    pub fn timeout_youtube(&self, user: String, secs: u32) {
        self.spawn_youtube_mod(ModAction::Timeout {
            user,
            secs,
            reason: None,
        });
    }

    /// Lifts a hide/timeout this session placed on `user` in YouTube chat.
    pub fn unhide_youtube(&self, user: String) {
        self.spawn_youtube_mod(ModAction::Unban { user });
    }

    fn spawn_youtube_mod(&self, action: ModAction) {
        let this = self.clone();
        self.rt.spawn(async move {
            if let Some(a) = this.youtube_actions_or_hint().await {
                this.moderate_youtube(&a, action).await;
            }
        });
    }

    /// Runs a Kick moderation action, reporting "log in first" when not authed.
    fn spawn_kick_mod(&self, action: ModAction) {
        let this = self.clone();
        self.rt.spawn(async move {
            if let Some(a) = this.kick_actions_or_hint().await {
                this.moderate_kick(&a, action).await;
            }
        });
    }

    /// Pins the Twitch message `message_id` in this tab's channel for
    /// `duration_secs` (`None` = until the stream ends) — the pin dialog's
    /// choice. Needs to moderate the channel; a 403 surfaces as the error row.
    pub fn pin_twitch(&self, message_id: String, duration_secs: Option<u32>) {
        let this = self.clone();
        self.rt.spawn(async move {
            let Some(actions) = this.twitch_actions_or_hint().await else {
                return;
            };
            if !this.require_twitch_channel() {
                return;
            }
            if let Err(err) = actions
                .pin_message(&this.twitch_channel, &message_id, duration_secs)
                .await
            {
                this.notice(format!("{err:#}"));
            }
        });
    }

    /// Unpins the Twitch pinned message `message_id` (the banner's Unpin button).
    pub fn unpin_twitch(&self, message_id: String) {
        let this = self.clone();
        self.rt.spawn(async move {
            let Some(actions) = this.twitch_actions_or_hint().await else {
                return;
            };
            if !this.require_twitch_channel() {
                return;
            }
            if let Err(err) = actions
                .unpin_message(&this.twitch_channel, &message_id)
                .await
            {
                this.notice(format!("{err:#}"));
            }
        });
    }

    /// Runs a moderation action on this tab's current single-platform target.
    /// Disabled in `Both` mode; reports "log in first" when not authed.
    pub(super) fn moderate(&self, target: SendTarget, action: ModAction) {
        let this = self.clone();
        self.rt.spawn(async move {
            match target {
                SendTarget::Both => this.notice("switch to one platform to moderate"),
                SendTarget::Twitch => {
                    if let Some(a) = this.twitch_actions_or_hint().await {
                        this.moderate_twitch(&a, action).await;
                    }
                }
                SendTarget::Kick => {
                    if let Some(a) = this.kick_actions_or_hint().await {
                        this.moderate_kick(&a, action).await;
                    }
                }
                SendTarget::YouTube => {
                    if let Some(a) = this.youtube_actions_or_hint().await {
                        this.moderate_youtube(&a, action).await;
                    }
                }
            }
        });
    }

    /// YouTube moderation through the Data API. Bans key on the chatter's
    /// channel id, resolved from chatters the reader has seen (or a raw `UC…`).
    async fn moderate_youtube(&self, actions: &YoutubeActions, action: ModAction) {
        if self.youtube_channel.is_empty() {
            return self.notice("this tab has no YouTube channel");
        }
        let source = &self.youtube_channel;
        let user = match &action {
            ModAction::Delete { message_id } => {
                match actions.delete_message(source, message_id).await {
                    // The official feed has no "message deleted" event, so strike
                    // the line ourselves.
                    Ok(()) => {
                        let _ = self
                            .events
                            .send(ChatEvent::DeleteMessage {
                                platform: bks_core::Platform::YouTube,
                                message_id: message_id.clone(),
                            })
                            .await;
                    }
                    Err(err) => self.report_youtube_error(&err),
                }
                return;
            }
            ModAction::Ban { user, .. }
            | ModAction::Timeout { user, .. }
            | ModAction::Unban { user } => user.clone(),
        };
        let Some(channel_id) = bks_youtube::channel_id_for(&user) else {
            return self.notice(format!(
                "haven't seen '{user}' in YouTube chat yet — can't resolve their channel"
            ));
        };
        // YouTube bans carry no reason field. An unhide has no chat event to
        // show it worked, so it confirms itself.
        let unhide = matches!(action, ModAction::Unban { .. });
        let result = match action {
            ModAction::Ban { .. } => actions.ban(source, &channel_id, None).await,
            ModAction::Timeout { secs, .. } => actions.ban(source, &channel_id, Some(secs)).await,
            ModAction::Unban { .. } => actions.unban(source, &channel_id).await,
            ModAction::Delete { .. } => unreachable!("handled above"),
        };
        match result {
            Ok(()) if unhide => {
                let name = bks_youtube::login_for(&channel_id).unwrap_or(user);
                self.confirm(format!("{name} can chat again"));
            }
            Ok(()) => {}
            Err(err) => self.report_youtube_error(&err),
        }
    }

    async fn moderate_twitch(&self, actions: &TwitchActions, action: ModAction) {
        if !self.require_twitch_channel() {
            return;
        }
        let ch = &self.twitch_channel;
        let target_user = match &action {
            ModAction::Ban { user, .. }
            | ModAction::Timeout { user, .. }
            | ModAction::Unban { user } => user.clone(),
            ModAction::Delete { .. } => String::new(),
        };
        let result = match action {
            ModAction::Ban { user, reason } => actions.ban(ch, &user, reason.as_deref()).await,
            ModAction::Timeout { user, secs, reason } => {
                actions.timeout(ch, &user, secs, reason.as_deref()).await
            }
            ModAction::Unban { user } => actions.unban(ch, &user).await,
            ModAction::Delete { message_id } => actions.delete_message(ch, &message_id).await,
        };
        if let Err(err) = result {
            self.report_twitch_mod_error(&target_user, &err);
        }
    }

    /// Reports a failed Twitch moderation action. Some Helix "errors" are really
    /// just information the user should see (e.g. unbanning someone who isn't
    /// banned) — those render as a muted [`confirm`](Self::confirm) notice rather
    /// than a red error row.
    fn report_twitch_mod_error(&self, user: &str, err: &anyhow::Error) {
        const INFO: &[(&str, &str)] = &[(
            "user in the user_id query parameter is not banned",
            "{user} is not banned",
        )];
        let text = format!("{err:#}");
        for (needle, friendly) in INFO {
            if text.contains(needle) {
                self.confirm(friendly.replace("{user}", user));
                return;
            }
        }
        self.notice(text);
    }

    async fn moderate_kick(&self, actions: &KickActions, action: ModAction) {
        if !self.require_kick_channel() {
            return;
        }
        // Delete keys on the message id alone (public API
        // `DELETE /chat/{message_id}`), not on a chatter id like the ban family.
        if let ModAction::Delete { message_id } = &action {
            if let Err(err) = actions.delete_message(message_id).await {
                self.report_kick_error(&err);
            }
            return;
        }
        // Ban/timeout/unban all need numeric ids: check seen chatters first, then
        // fall back to `GET /public/v1/channels?slug=…` and cache the result.
        let user = match &action {
            ModAction::Ban { user, .. }
            | ModAction::Timeout { user, .. }
            | ModAction::Unban { user } => user.clone(),
            ModAction::Delete { .. } => unreachable!("handled above"),
        };
        let cache_key = user.trim().trim_start_matches(['@', '#']).trim();
        let cached = self
            .kick_user_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(cache_key);
        let target_id = match cached {
            Some(id) => id,
            None => match actions.resolve_user_id(&user).await {
                Ok(id) => {
                    self.note_kick_user(cache_key, id);
                    id
                }
                Err(err) => return self.report_kick_error(&err),
            },
        };
        let broadcaster_id = match actions.broadcaster_id(&self.kick_channel).await {
            Ok(id) => id,
            Err(err) => return self.report_kick_error(&err),
        };
        let result = match action {
            ModAction::Ban { reason, .. } => {
                actions
                    .ban(broadcaster_id, target_id, None, reason.as_deref())
                    .await
            }
            // Twitch /timeout is seconds; Kick wants minutes (round up, min 1).
            ModAction::Timeout { secs, reason, .. } => {
                let minutes = secs.div_ceil(60).max(1);
                actions
                    .ban(broadcaster_id, target_id, Some(minutes), reason.as_deref())
                    .await
            }
            ModAction::Unban { .. } => actions.unban(broadcaster_id, target_id).await,
            ModAction::Delete { .. } => unreachable!("handled above"),
        };
        if let Err(err) = result {
            self.report_kick_error(&err);
        }
    }
}

/// The Helix call for one role grant/revoke — shared by the usercard buttons
/// ([`Controller::set_role_twitch`]) and the `/mod` command family so the two
/// dispatch tables can't drift.
pub(super) async fn apply_role(
    actions: &TwitchActions,
    channel: &str,
    role: Role,
    grant: bool,
    user: &str,
) -> anyhow::Result<()> {
    match (role, grant) {
        (Role::Moderator, true) => actions.add_moderator(channel, user).await,
        (Role::Moderator, false) => actions.remove_moderator(channel, user).await,
        (Role::Vip, true) => actions.add_vip(channel, user).await,
        (Role::Vip, false) => actions.remove_vip(channel, user).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Session;
    use tokio::runtime::Handle;

    async fn mock_http(
        responses: Vec<(u16, &'static str)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut requests = Vec::with_capacity(responses.len());
            for (status, body) in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                loop {
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&buf[..n]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let header = String::from_utf8_lossy(&request[..end]);
                        let length = header
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                let response = format!(
                    "HTTP/1.1 {status} Response\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                requests.push(String::from_utf8(request).unwrap());
            }
            requests
        });
        (url, server)
    }

    #[tokio::test]
    async fn moderate_kick_resolves_unseen_user_caches_and_reuses_cache() {
        let (url, server) = mock_http(vec![
            (200, r#"{"data":[{"broadcaster_user_id":555}]}"#),
            (200, r#"{"data":[{"broadcaster_user_id":1001}]}"#),
            (200, "{}"),
            (200, "{}"),
        ])
        .await;
        let actions = KickActions::new("tok".into(), "ref".into(), "https://broker.invalid".into())
            .with_api_base(url);
        let (tx, rx) = smol::channel::bounded(10);
        let controller = Controller::new(
            Session::for_test(),
            tx,
            Handle::current(),
            String::new(),
            "mychannel".into(),
        );

        controller
            .moderate_kick(
                &actions,
                ModAction::Ban {
                    user: "Unseen_Guy".into(),
                    reason: None,
                },
            )
            .await;

        assert_eq!(
            controller
                .kick_user_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get("unseen_guy"),
            Some(555)
        );
        assert!(rx.try_recv().is_err());

        controller
            .moderate_kick(
                &actions,
                ModAction::Unban {
                    user: "Unseen_Guy".into(),
                },
            )
            .await;
        assert!(rx.try_recv().is_err());

        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests[0].starts_with("GET /channels?slug=unseen_guy "));
        assert!(requests[1].starts_with("GET /channels?slug=mychannel "));
        assert!(requests[2].starts_with("POST /moderation/bans "));
        assert!(requests[2].contains(r#""broadcaster_user_id":1001"#));
        assert!(requests[2].contains(r#""user_id":555"#));
        assert!(requests[3].starts_with("DELETE /moderation/bans "));
        assert!(requests[3].contains(r#""broadcaster_user_id":1001"#));
        assert!(requests[3].contains(r#""user_id":555"#));
    }

    #[tokio::test]
    async fn moderate_kick_reports_missing_user_without_caching() {
        let (url, server) = mock_http(vec![(200, r#"{"data":[]}"#)]).await;
        let actions = KickActions::new("tok".into(), "ref".into(), "https://broker.invalid".into())
            .with_api_base(url);
        let (tx, rx) = smol::channel::bounded(10);
        let controller = Controller::new(
            Session::for_test(),
            tx,
            Handle::current(),
            String::new(),
            "mychannel".into(),
        );

        controller
            .moderate_kick(
                &actions,
                ModAction::Timeout {
                    user: "nobody".into(),
                    secs: 60,
                    reason: None,
                },
            )
            .await;

        assert_eq!(
            controller
                .kick_user_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get("nobody"),
            None
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(d) if matches!(d.event.as_ref(), ChatEvent::Error(text) if text.contains("no Kick user 'nobody' found"))
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn moderate_kick_auth_expired_during_resolve_logs_out_kick() {
        let (broker_url, broker_server) =
            mock_http(vec![(400, r#"{"error":"invalid_grant"}"#)]).await;
        let (api_url, api_server) = mock_http(vec![(401, r#"{"error":"unauthorized"}"#)]).await;
        let actions =
            KickActions::new("old-tok".into(), "bad-ref".into(), broker_url).with_api_base(api_url);
        let session = Session::for_test();
        session.set_kick_actions_for_test("moduser", actions).await;
        let mut changes = session.subscribe();
        assert!(session.kick_logged_in());

        let (tx, rx) = smol::channel::bounded(10);
        let controller = Controller::new(
            session.clone(),
            tx,
            Handle::current(),
            String::new(),
            "mychannel".into(),
        );
        let actions_arc = session.kick_actions().await.unwrap();

        controller
            .moderate_kick(
                &actions_arc,
                ModAction::Ban {
                    user: "unseen".into(),
                    reason: None,
                },
            )
            .await;

        assert!(matches!(
            rx.try_recv(),
            Ok(d) if matches!(d.event.as_ref(), ChatEvent::Error(text) if text.contains("Kick login expired"))
        ));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while session.kick_logged_in() {
                changes.changed().await.unwrap();
            }
        })
        .await
        .expect("Kick session should log out on AuthExpired");
        assert!(!session.kick_logged_in());

        api_server.await.unwrap();
        broker_server.await.unwrap();
    }
}
