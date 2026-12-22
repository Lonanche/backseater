//! Helix moderation, chat settings, roles, chatters, pins, blocks, and whispers.

use std::collections::HashMap;

use anyhow::{Context, anyhow};
use serde::Deserialize;

use super::{
    Chatter, Chatters, HELIX, Helix, PaginatedPage, Pagination, ensure_ok, normalize_chat_color,
};
use crate::fragments::{MessageFragment, fragments_to_elements};

#[derive(Deserialize)]
struct RoleMembersResponse {
    #[serde(default)]
    data: Vec<Chatter>,
    #[serde(default)]
    pagination: Pagination,
}

#[derive(Deserialize)]
struct ChattersResponse {
    #[serde(default)]
    data: Vec<Chatter>,
    #[serde(default)]
    pagination: Pagination,
    #[serde(default)]
    total: u64,
}

#[derive(Deserialize)]
struct SendMessageResponse {
    #[serde(default)]
    data: Vec<SentMessage>,
}

/// One entry of `POST /helix/chat/messages`: the sent message's id, or why it
/// was dropped (AutoMod, chat modes, ...).
#[derive(Default, Deserialize)]
struct SentMessage {
    #[serde(default)]
    message_id: String,
    #[serde(default)]
    is_sent: bool,
    #[serde(default)]
    drop_reason: Option<DropReason>,
}

#[derive(Default, Deserialize)]
struct DropReason {
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct PinsResponse {
    #[serde(default)]
    data: Vec<PinnedChat>,
}

/// One entry of `GET /helix/chat/pins`: the pinned message with its sender, who
/// pinned it, and the expiry. All fields defaulted — the endpoint is new and a
/// partial parse still seeds a usable banner.
#[derive(Default, Deserialize)]
pub struct PinnedChat {
    #[serde(default)]
    pub message_id: String,
    #[serde(default)]
    sender_user_id: String,
    #[serde(default)]
    sender_user_login: String,
    #[serde(default)]
    sender_user_name: String,
    #[serde(default)]
    pub pinned_by_user_name: String,
    #[serde(default)]
    message: PinnedChatBody,
    /// RFC-3339; when the message was pinned.
    #[serde(default)]
    starts_at: String,
    /// RFC-3339; empty/null when pinned until the stream ends.
    #[serde(default)]
    ends_at: Option<String>,
}

#[derive(Default, Deserialize)]
struct PinnedChatBody {
    #[serde(default)]
    text: String,
    #[serde(default)]
    fragments: Vec<MessageFragment>,
}

impl PinnedChat {
    /// When the pin expires; `None` = until unpinned / stream end.
    pub fn ends_at(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        bks_core::parse_rfc3339(self.ends_at.as_deref().unwrap_or_default())
    }

    /// The pinned message as a renderable [`bks_core::Message`] (text + native
    /// emote + GIF fragments; no badges — the banner doesn't need them).
    pub fn to_message(&self, channel: &str) -> bks_core::Message {
        let elements = fragments_to_elements(&self.message.fragments, &self.message.text);
        bks_core::Message {
            id: self.message_id.clone(),
            platform: bks_core::Platform::Twitch,
            channel: channel.to_string(),
            // The sent time isn't in the response; the pin time is close enough
            // for the banner's timestamp.
            timestamp: bks_core::parse_rfc3339(&self.starts_at).unwrap_or_else(chrono::Utc::now),
            author: bks_core::Author {
                login: self.sender_user_login.clone(),
                display_name: if self.sender_user_name.is_empty() {
                    self.sender_user_login.clone()
                } else {
                    self.sender_user_name.clone()
                },
                color: None,
                badges: Vec::new(),
                user_id: self.sender_user_id.clone(),
            },
            raw_text: self.message.text.clone(),
            elements,
            reply: None,
            first_message: false,
            highlighted: false,
            historical: false,
            is_action: false,
            returning_chatter: false,
            effect: None,
            reward_id: None,
            source: None,
        }
    }
}

impl Helix {
    /// Bans (`duration` = `None`) or times out (`Some(secs)`) `target` in
    /// `broadcaster`. Both are logins, resolved to ids here.
    pub async fn ban(
        &self,
        broadcaster: &str,
        target: &str,
        duration: Option<u32>,
        reason: Option<&str>,
    ) -> anyhow::Result<()> {
        let (broadcaster_id, target_id) = self.resolve_pair(broadcaster, target).await?;

        let mut data = HashMap::new();
        data.insert("user_id", serde_json::Value::String(target_id));
        if let Some(secs) = duration {
            data.insert("duration", serde_json::Value::from(secs));
        }
        if let Some(reason) = reason {
            data.insert("reason", serde_json::Value::String(reason.to_string()));
        }
        let body = serde_json::json!({ "data": data });

        let url = format!(
            "{HELIX}/moderation/bans?broadcaster_id={broadcaster_id}&moderator_id={}",
            self.moderator_id
        );
        let resp = self
            .post(url)
            .json(&body)
            .send()
            .await
            .context("ban request")?;
        ensure_ok(resp, "ban").await
    }

    /// Unbans (or removes a timeout for) `target` in `broadcaster`. Both are
    /// logins, resolved to ids here.
    pub async fn unban(&self, broadcaster: &str, target: &str) -> anyhow::Result<()> {
        let (broadcaster_id, target_id) = self.resolve_pair(broadcaster, target).await?;
        let url = format!(
            "{HELIX}/moderation/bans?broadcaster_id={broadcaster_id}\
             &moderator_id={}&user_id={target_id}",
            self.moderator_id
        );
        let resp = self.delete(url).send().await.context("unban request")?;
        ensure_ok(resp, "unban").await
    }

    /// Grants moderator to `target` in `broadcaster` (broadcaster token only —
    /// only the channel owner can add/remove mods, so this 401/403s for a regular
    /// mod, surfaced as the error body). Both args are logins, resolved to ids.
    pub async fn add_moderator(&self, broadcaster: &str, target: &str) -> anyhow::Result<()> {
        self.set_role(
            "moderation/moderators",
            true,
            broadcaster,
            target,
            "add mod",
        )
        .await
    }

    /// Revokes moderator from `target` in `broadcaster` (broadcaster token only).
    pub async fn remove_moderator(&self, broadcaster: &str, target: &str) -> anyhow::Result<()> {
        self.set_role(
            "moderation/moderators",
            false,
            broadcaster,
            target,
            "remove mod",
        )
        .await
    }

    /// Grants VIP to `target` in `broadcaster` (broadcaster token only).
    pub async fn add_vip(&self, broadcaster: &str, target: &str) -> anyhow::Result<()> {
        self.set_role("channels/vips", true, broadcaster, target, "add VIP")
            .await
    }

    /// Revokes VIP from `target` in `broadcaster` (broadcaster token only).
    pub async fn remove_vip(&self, broadcaster: &str, target: &str) -> anyhow::Result<()> {
        self.set_role("channels/vips", false, broadcaster, target, "remove VIP")
            .await
    }

    /// Lists `broadcaster`'s channel moderators (`channel:manage:moderators`).
    /// Twitch requires `broadcaster_id` to match the logged-in token user.
    pub async fn moderators(&self, broadcaster: &str) -> anyhow::Result<Vec<Chatter>> {
        self.role_members("moderation/moderators", broadcaster, "moderators")
            .await
    }

    /// Lists `broadcaster`'s channel VIPs (`channel:manage:vips`). Twitch
    /// requires `broadcaster_id` to match the logged-in token user.
    pub async fn vips(&self, broadcaster: &str) -> anyhow::Result<Vec<Chatter>> {
        self.role_members("channels/vips", broadcaster, "VIPs")
            .await
    }

    async fn role_members(
        &self,
        endpoint: &str,
        broadcaster: &str,
        label: &str,
    ) -> anyhow::Result<Vec<Chatter>> {
        const MAX_ROLE_PAGES: usize = 50;
        let broadcaster_id = self.user_id(broadcaster).await?;
        if broadcaster_id != self.moderator_id {
            anyhow::bail!("Twitch only lets the broadcaster list channel {label}");
        }
        let base_url = format!("{HELIX}/{endpoint}?broadcaster_id={broadcaster_id}&first=100");
        let (members, _) = self
            .paginate_cursor(
                &base_url,
                MAX_ROLE_PAGES,
                "listing channel roles",
                |resp| async move {
                    let status = resp.status();
                    if status == reqwest::StatusCode::FORBIDDEN {
                        anyhow::bail!("Twitch only lets the broadcaster list channel {label}");
                    }
                    if status == reqwest::StatusCode::UNAUTHORIZED {
                        anyhow::bail!(
                            "Twitch rejected the request (401) — log in again with Broadcaster \
                             permissions (Settings → Account → Permissions)"
                        );
                    }
                    if !status.is_success() {
                        let body = resp.text().await.unwrap_or_default();
                        anyhow::bail!("listing {label} failed ({status}): {body}");
                    }
                    let page: RoleMembersResponse = resp.json().await?;
                    Ok(PaginatedPage {
                        items: page.data,
                        cursor: page.pagination.cursor,
                        total: None,
                    })
                },
            )
            .await?;
        Ok(members)
    }

    /// Grants (`POST`) or revokes (`DELETE`) a role at `endpoint` (moderators /
    /// VIPs share the same query shape) — the body of the four role methods.
    async fn set_role(
        &self,
        endpoint: &str,
        grant: bool,
        broadcaster: &str,
        target: &str,
        action: &str,
    ) -> anyhow::Result<()> {
        let (broadcaster_id, target_id) = self.resolve_pair(broadcaster, target).await?;
        let url = format!("{HELIX}/{endpoint}?broadcaster_id={broadcaster_id}&user_id={target_id}");
        let method = if grant {
            reqwest::Method::POST
        } else {
            reqwest::Method::DELETE
        };
        let resp = self
            .request(method, url)
            .send()
            .await
            .with_context(|| format!("{action} request"))?;
        ensure_ok(resp, action).await
    }

    /// Allows or denies a message AutoMod is holding for review. `message_id`
    /// comes from the EventSub `automod.message.hold` notification; the caller
    /// must moderate the channel it was held in (`moderator:manage:automod`).
    pub async fn manage_automod_message(
        &self,
        message_id: &str,
        allow: bool,
    ) -> anyhow::Result<()> {
        let body = serde_json::json!({
            "user_id": self.moderator_id,
            "msg_id": message_id,
            "action": if allow { "ALLOW" } else { "DENY" },
        });
        let url = format!("{HELIX}/moderation/automod/message");
        let resp = self
            .post(url)
            .json(&body)
            .send()
            .await
            .context("automod request")?;
        ensure_ok(
            resp,
            if allow {
                "automod allow"
            } else {
                "automod deny"
            },
        )
        .await
    }

    /// Sends `text` to `broadcaster`'s chat as the logged-in user via Helix
    /// (`user:write:chat`), returning the new message's id — the send path for
    /// `/pin`, which needs the real id to pin (IRC gives a sent message no id;
    /// the message still arrives in chat through the read connection as a
    /// normal PRIVMSG).
    pub async fn send_message(&self, broadcaster: &str, text: &str) -> anyhow::Result<String> {
        let broadcaster_id = self.user_id(broadcaster).await?;
        let body = serde_json::json!({
            "broadcaster_id": broadcaster_id,
            "sender_id": self.moderator_id,
            "message": text,
        });
        let url = format!("{HELIX}/chat/messages");
        let resp = self
            .post(url)
            .json(&body)
            .send()
            .await
            .context("send request")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("send failed ({status}): {body}");
        }
        let resp: SendMessageResponse = resp.json().await.context("send response")?;
        let sent = resp
            .data
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("send returned no message"))?;
        if !sent.is_sent {
            let reason = sent
                .drop_reason
                .map(|r| r.message)
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "message dropped".into());
            anyhow::bail!("{reason}");
        }
        Ok(sent.message_id)
    }

    /// Pins the message with `message_id` in `broadcaster`'s chat for
    /// `duration_secs` (Twitch clamps to 30–1800; `None` pins until the stream
    /// ends). One mod pin is active per channel — pinning replaces the current one.
    pub async fn pin_message(
        &self,
        broadcaster: &str,
        message_id: &str,
        duration_secs: Option<u32>,
    ) -> anyhow::Result<()> {
        let broadcaster_id = self.user_id(broadcaster).await?;
        let encoded_id = bks_core::encode_url_component(message_id);
        let mut url = format!(
            "{HELIX}/chat/pins?broadcaster_id={broadcaster_id}\
             &moderator_id={}&message_id={encoded_id}",
            self.moderator_id
        );
        if let Some(secs) = duration_secs {
            url.push_str(&format!("&duration_seconds={secs}"));
        }
        let resp = self.put(url).send().await.context("pin request")?;
        ensure_ok(resp, "pin").await
    }

    /// Unpins the pinned message with `message_id` in `broadcaster`'s chat.
    pub async fn unpin_message(&self, broadcaster: &str, message_id: &str) -> anyhow::Result<()> {
        let broadcaster_id = self.user_id(broadcaster).await?;
        let encoded_id = bks_core::encode_url_component(message_id);
        let url = format!(
            "{HELIX}/chat/pins?broadcaster_id={broadcaster_id}\
             &moderator_id={}&message_id={encoded_id}",
            self.moderator_id
        );
        let resp = self.delete(url).send().await.context("unpin request")?;
        ensure_ok(resp, "unpin").await
    }

    /// The channel's currently pinned message, if any — used to seed the pinned
    /// banner on join. Requires the caller to moderate `broadcaster_id`'s channel
    /// (`moderator:manage:chat_messages` covers the read); a 403 just means "not
    /// a mod there", which callers treat as "no seed".
    pub async fn pinned_message(&self, broadcaster_id: &str) -> anyhow::Result<Option<PinnedChat>> {
        let url = format!(
            "{HELIX}/chat/pins?broadcaster_id={broadcaster_id}&moderator_id={}",
            self.moderator_id
        );
        let resp = self
            .send_get_with_ratelimit_retry(&url, &[], "pinned-message lookup")
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("pinned-message lookup failed ({status}): {body}");
        }
        let resp: PinsResponse = resp.json().await?;
        Ok(resp.data.into_iter().next())
    }

    /// The users currently connected to `broadcaster`'s chat, via
    /// `GET /chat/chatters` (paginated, 1000 per page). Twitch only exposes this
    /// to the broadcaster and their moderators (`moderator:read:chatters`).
    pub async fn chatters(&self, broadcaster: &str) -> anyhow::Result<Chatters> {
        const MAX_CHATTER_PAGES: usize = 50;
        let broadcaster_id = self.user_id(broadcaster).await?;
        let base_url = format!(
            "{HELIX}/chat/chatters?broadcaster_id={broadcaster_id}\
             &moderator_id={}&first=1000",
            self.moderator_id
        );
        let (chatters, total) = self
            .paginate_cursor(
                &base_url,
                MAX_CHATTER_PAGES,
                "chatters request",
                |resp| async move {
                    let status = resp.status();
                    if status == reqwest::StatusCode::FORBIDDEN {
                        anyhow::bail!(
                            "Twitch only shows the viewer list to the broadcaster and \
                             moderators of the channel"
                        );
                    }
                    if status == reqwest::StatusCode::UNAUTHORIZED {
                        anyhow::bail!(
                            "Twitch rejected the request (401) — your login didn't grant \
                             the viewer list; log in again with at least Basic moderation \
                             (Settings → Account → Permissions)"
                        );
                    }
                    if !status.is_success() {
                        let body = resp.text().await.unwrap_or_default();
                        anyhow::bail!("chatters lookup failed ({status}): {body}");
                    }
                    let page: ChattersResponse = resp.json().await?;
                    Ok(PaginatedPage {
                        items: page.data,
                        cursor: page.pagination.cursor,
                        total: Some(page.total),
                    })
                },
            )
            .await?;
        Ok(Chatters {
            total: total.unwrap_or(chatters.len() as u64),
            chatters,
        })
    }

    /// Deletes a single message by id in `broadcaster`.
    pub async fn delete_message(&self, broadcaster: &str, message_id: &str) -> anyhow::Result<()> {
        let broadcaster_id = self.user_id(broadcaster).await?;
        let encoded_id = bks_core::encode_url_component(message_id);
        let url = format!(
            "{HELIX}/moderation/chat?broadcaster_id={broadcaster_id}\
             &moderator_id={}&message_id={encoded_id}",
            self.moderator_id
        );
        let resp = self.delete(url).send().await.context("delete request")?;
        ensure_ok(resp, "delete").await
    }

    /// Clears `broadcaster`'s entire chat (the same endpoint as
    /// [`delete_message`](Self::delete_message), minus the message id).
    pub async fn clear_chat(&self, broadcaster: &str) -> anyhow::Result<()> {
        let broadcaster_id = self.user_id(broadcaster).await?;
        let url = format!(
            "{HELIX}/moderation/chat?broadcaster_id={broadcaster_id}&moderator_id={}",
            self.moderator_id
        );
        let resp = self.delete(url).send().await.context("clear request")?;
        ensure_ok(resp, "clear").await
    }

    /// Posts an announcement in `broadcaster`'s chat. `color` is one of
    /// blue/green/orange/purple (`None` = the channel's accent color). Needs
    /// `moderator:manage:announcements`.
    pub async fn announce(
        &self,
        broadcaster: &str,
        message: &str,
        color: Option<&str>,
    ) -> anyhow::Result<()> {
        let broadcaster_id = self.user_id(broadcaster).await?;
        let mut body = serde_json::json!({ "message": message });
        if let Some(color) = color {
            body["color"] = serde_json::Value::String(color.to_string());
        }
        let url = format!(
            "{HELIX}/chat/announcements?broadcaster_id={broadcaster_id}&moderator_id={}",
            self.moderator_id
        );
        let resp = self
            .post(url)
            .json(&body)
            .send()
            .await
            .context("announce request")?;
        ensure_ok(resp, "announce").await
    }

    /// Warns `target` in `broadcaster`'s chat with `reason` — the user must
    /// acknowledge it before chatting again. Needs `moderator:manage:warnings`.
    pub async fn warn(&self, broadcaster: &str, target: &str, reason: &str) -> anyhow::Result<()> {
        let (broadcaster_id, target_id) = self.resolve_pair(broadcaster, target).await?;
        let body = serde_json::json!({ "data": { "user_id": target_id, "reason": reason } });
        let url = format!(
            "{HELIX}/moderation/warnings?broadcaster_id={broadcaster_id}&moderator_id={}",
            self.moderator_id
        );
        let resp = self
            .post(url)
            .json(&body)
            .send()
            .await
            .context("warn request")?;
        ensure_ok(resp, "warn").await
    }

    /// Marks `target` as a suspicious user in `broadcaster`'s chat — restricted
    /// (messages withheld from chat, delivered to mods for review) or merely
    /// monitored. Needs `moderator:manage:suspicious_users`.
    pub async fn add_suspicious_user(
        &self,
        broadcaster: &str,
        target: &str,
        restricted: bool,
    ) -> anyhow::Result<()> {
        let (broadcaster_id, target_id) = self.resolve_pair(broadcaster, target).await?;
        let status = if restricted {
            "RESTRICTED"
        } else {
            "ACTIVE_MONITORING"
        };
        let body = serde_json::json!({ "user_id": target_id, "status": status });
        let url = format!(
            "{HELIX}/moderation/suspicious_users?broadcaster_id={broadcaster_id}&moderator_id={}",
            self.moderator_id
        );
        let resp = self
            .post(url)
            .json(&body)
            .send()
            .await
            .context("suspicious-user request")?;
        ensure_ok(resp, "suspicious user").await
    }

    /// Removes `target`'s suspicious-user treatment in `broadcaster`'s chat.
    /// Needs `moderator:manage:suspicious_users`.
    pub async fn remove_suspicious_user(
        &self,
        broadcaster: &str,
        target: &str,
    ) -> anyhow::Result<()> {
        let (broadcaster_id, target_id) = self.resolve_pair(broadcaster, target).await?;
        let url = format!(
            "{HELIX}/moderation/suspicious_users?broadcaster_id={broadcaster_id}\
             &moderator_id={}&user_id={target_id}",
            self.moderator_id
        );
        let resp = self
            .delete(url)
            .send()
            .await
            .context("suspicious-user request")?;
        ensure_ok(resp, "suspicious user").await
    }

    /// Patches `broadcaster`'s chat settings with the given (partial) `settings`
    /// body — only the fields present change. Needs
    /// `moderator:manage:chat_settings`. The typed toggles live on
    /// [`crate::TwitchActions`].
    pub async fn update_chat_settings(
        &self,
        broadcaster: &str,
        settings: serde_json::Value,
    ) -> anyhow::Result<()> {
        let broadcaster_id = self.user_id(broadcaster).await?;
        let url = format!(
            "{HELIX}/chat/settings?broadcaster_id={broadcaster_id}&moderator_id={}",
            self.moderator_id
        );
        let resp = self
            .patch(url)
            .json(&settings)
            .send()
            .await
            .context("chat-settings request")?;
        ensure_ok(resp, "chat settings").await
    }

    /// Sends an official shoutout for `target` in `broadcaster`'s chat. Needs
    /// `moderator:manage:shoutouts`; Twitch rate-limits these (surfaced as the
    /// error body).
    pub async fn shoutout(&self, broadcaster: &str, target: &str) -> anyhow::Result<()> {
        let (broadcaster_id, target_id) = self.resolve_pair(broadcaster, target).await?;
        let url = format!(
            "{HELIX}/chat/shoutouts?from_broadcaster_id={broadcaster_id}\
             &to_broadcaster_id={target_id}&moderator_id={}",
            self.moderator_id
        );
        let resp = self.post(url).send().await.context("shoutout request")?;
        ensure_ok(resp, "shoutout").await
    }

    /// Starts a raid from `broadcaster` to `target` (broadcaster token only —
    /// `channel:manage:raids`).
    pub async fn raid(&self, broadcaster: &str, target: &str) -> anyhow::Result<()> {
        let (broadcaster_id, target_id) = self.resolve_pair(broadcaster, target).await?;
        let url = format!(
            "{HELIX}/raids?from_broadcaster_id={broadcaster_id}&to_broadcaster_id={target_id}"
        );
        let resp = self.post(url).send().await.context("raid request")?;
        ensure_ok(resp, "raid").await
    }

    /// Cancels `broadcaster`'s pending raid (broadcaster token only).
    pub async fn cancel_raid(&self, broadcaster: &str) -> anyhow::Result<()> {
        let broadcaster_id = self.user_id(broadcaster).await?;
        let url = format!("{HELIX}/raids?broadcaster_id={broadcaster_id}");
        let resp = self.delete(url).send().await.context("unraid request")?;
        ensure_ok(resp, "unraid").await
    }

    /// Updates the logged-in user's Twitch chat name color (`PUT /chat/color`).
    /// Named colors work for all accounts; `#RRGGBB` requires Turbo/Prime.
    pub async fn update_chat_color(&self, color: &str) -> anyhow::Result<()> {
        let normalized = normalize_chat_color(color).map_err(anyhow::Error::msg)?;
        let encoded = bks_core::encode_url_component(&normalized);
        let url = format!(
            "{HELIX}/chat/color?user_id={}&color={encoded}",
            self.moderator_id
        );
        let resp = self.put(url).send().await.context("chat color request")?;
        ensure_ok(resp, "chat color").await
    }

    /// Lists users blocked by the logged-in Twitch account (`GET /users/blocks`),
    /// following pagination.
    pub async fn blocked_users(&self) -> anyhow::Result<Vec<Chatter>> {
        const MAX_BLOCK_PAGES: usize = 50;
        let base_url = format!(
            "{HELIX}/users/blocks?broadcaster_id={}&first=100",
            self.moderator_id
        );
        let (blocked, _) = self
            .paginate_cursor(
                &base_url,
                MAX_BLOCK_PAGES,
                "listing blocked users",
                |resp| async move {
                    if !resp.status().is_success() {
                        ensure_ok(resp, "list blocked users").await?;
                        unreachable!();
                    }
                    let page: RoleMembersResponse = resp.json().await?;
                    Ok(PaginatedPage {
                        items: page.data,
                        cursor: page.pagination.cursor,
                        total: None,
                    })
                },
            )
            .await?;
        Ok(blocked)
    }

    /// Blocks `target` on the logged-in Twitch account (`PUT /users/blocks`),
    /// returning the target's numeric user id.
    pub async fn block_user(&self, target: &str) -> anyhow::Result<String> {
        let target_id = self.user_id(target).await?;
        if target_id == self.moderator_id {
            anyhow::bail!("you cannot block yourself");
        }
        let url = format!("{HELIX}/users/blocks?target_user_id={target_id}&source_context=chat");
        let resp = self.put(url).send().await.context("block request")?;
        ensure_ok(resp, "block").await?;
        Ok(target_id)
    }

    /// Unblocks `target` on the logged-in Twitch account (`DELETE /users/blocks`),
    /// returning the target's numeric user id.
    pub async fn unblock_user(&self, target: &str) -> anyhow::Result<String> {
        let target_id = self.user_id(target).await?;
        let url = format!("{HELIX}/users/blocks?target_user_id={target_id}");
        let resp = self.delete(url).send().await.context("unblock request")?;
        ensure_ok(resp, "unblock").await?;
        Ok(target_id)
    }

    /// Sends a whisper to `target` from the logged-in Twitch account
    /// (`POST /whispers`, requires `user:manage:whispers` + verified phone).
    pub async fn send_whisper(
        &self,
        target: &str,
        message: &str,
    ) -> anyhow::Result<super::UserInfo> {
        let message = message.trim();
        if message.is_empty() {
            anyhow::bail!("whisper message cannot be empty");
        }
        let info = self.user_info(target).await?;
        if info.id == self.moderator_id {
            anyhow::bail!("you cannot whisper yourself");
        }
        let url = format!(
            "{HELIX}/whispers?from_user_id={}&to_user_id={}",
            self.moderator_id, info.id
        );
        let resp = self
            .post(url)
            .json(&serde_json::json!({ "message": message }))
            .send()
            .await
            .context("whisper request")?;
        ensure_ok(resp, "whisper").await?;
        Ok(info)
    }
}

/// Fetches `broadcaster_id`'s currently pinned message with the logged-in
/// user's credentials (`auth`), for seeding the pinned banner on join. Returns
/// the message plus who pinned it and the expiry; `Ok(None)` when nothing is
/// pinned. Errors (including the 403 a non-moderator gets) are the caller's to
/// log-and-ignore — an unseeded banner is the normal fallback.
pub async fn fetch_pinned_message(
    auth: &crate::EventsubAuth,
    broadcaster_id: &str,
    channel: &str,
) -> anyhow::Result<
    Option<(
        bks_core::Message,
        String,
        Option<chrono::DateTime<chrono::Utc>>,
    )>,
> {
    let helix = Helix::new(
        auth.client_id.clone(),
        auth.token.clone(),
        auth.user_id.clone(),
    );
    let pin = helix.pinned_message(broadcaster_id).await?;
    Ok(pin.map(|p| {
        let ends_at = p.ends_at();
        (p.to_message(channel), p.pinned_by_user_name, ends_at)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bks_core::MessageElement;

    #[test]
    fn pinned_chat_to_message_preserves_gif_and_emote_fragments() {
        let pin: PinnedChat = serde_json::from_value(serde_json::json!({
            "message_id": "pin-msg-1",
            "sender_user_id": "10",
            "sender_user_login": "chatter",
            "sender_user_name": "Chatter",
            "pinned_by_user_name": "Mod",
            "starts_at": "2026-01-01T00:00:00Z",
            "message": {
                "text": "Kappa [Hi]",
                "fragments": [
                    { "text": "Kappa", "emote": { "id": "25" } },
                    { "text": " " },
                    {
                        "text": "[Hi]",
                        "gif": {
                            "id": "gif-hi",
                            "url": "https://media.giphy.com/hi.gif?cid=keep"
                        }
                    }
                ]
            }
        }))
        .unwrap();
        let msg = pin.to_message("streamer");
        assert_eq!(msg.id, "pin-msg-1");
        assert_eq!(msg.channel, "streamer");
        assert!(matches!(
            &msg.elements[0],
            MessageElement::Emote(e) if e.id == "25" && e.url == crate::builder::emote_url("25")
        ));
        assert!(matches!(
            &msg.elements[2],
            MessageElement::Gif(g)
                if g.id == "gif-hi"
                    && g.url == "https://media.giphy.com/hi.gif?cid=keep"
                    && g.text == "[Hi]"
        ));
    }
}
