//! Anonymous Twitch channel-point + pinned-message + viewer-count connector
//! over the Hermes WebSocket.
//!
//! Channel-point redemptions, pinned-chat updates, and the live viewer count
//! are *not* delivered over IRC — twitch.tv subscribes to them on
//! `wss://hermes.twitch.tv` using the public web client id (no user auth),
//! which is what lets a logged-out viewer see "X redeemed <reward>", the pinned
//! banner, and the moving viewer number. We do the same: open Hermes, subscribe
//! to `community-points-channel-v1.<channel_id>`,
//! `pinned-chat-updates-v1.<channel_id>` and
//! `video-playback-by-id.<channel_id>`, and translate `reward-redeemed`
//! notifications into highlighted event rows, `pin-message`/`unpin-message`
//! into [`ChatEvent::PinMessage`]/[`ChatEvent::UnpinMessage`], and `viewcount`
//! pushes (every ~30s while live — the exact number the site shows; GQL's
//! `viewersCount` only moves in coarser buckets) into [`ChatEvent::Viewers`].
//!
//! Hermes wraps each notification as `{type:"notification", notification:{pubsub}}`
//! where `pubsub` is itself a JSON *string* (parsed a second time, like Kick's
//! Pusher frames).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::builder::emote_url;
use anyhow::Context;
use bks_core::{Author, Color, Message, MessageElement, Platform, plural};
use bks_platform::{ChatEvent, ChatSink, EventKind};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;

/// Hermes endpoint + the public web client id (not a secret; the same id our
/// badge lookup uses). Works anonymously.
const HERMES_URL: &str = "wss://hermes.twitch.tv/v1?clientId=kimne78kx3ncx6brgo4mv6wki5h1ko";
/// Three topics per channel (`points`, `pins`, `vc`), capped at 30 channels (90
/// topics, comfortably below Hermes' ~100-topic per-socket limit).
const MAX_CHANNELS_PER_SOCKET: usize = 30;

const TOPICS: [(&str, &str); 3] = [
    ("points", "community-points-channel-v1"),
    ("pins", "pinned-chat-updates-v1"),
    ("vc", "video-playback-by-id"),
];

/// The Hermes envelope.
#[derive(Deserialize)]
struct HermesFrame {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    notification: Option<Notification>,
    #[serde(rename = "subscribeResponse", default)]
    subscribe_response: Option<SubscribeResponse>,
}

#[derive(Deserialize)]
struct SubscribeResponse {
    #[serde(default)]
    result: String,
    #[serde(default)]
    error: Option<Value>,
}

#[derive(Deserialize)]
struct Notification {
    #[serde(default)]
    subscription: Option<SubscriptionRef>,
    /// The inner PubSub payload — a JSON *string* we parse again.
    #[serde(default)]
    pubsub: String,
}

#[derive(Deserialize)]
struct SubscriptionRef {
    #[serde(default)]
    id: String,
}

/// The decoded PubSub payload — shared envelope for all three topics; `data`'s
/// shape depends on `type` (`reward-redeemed` vs `pin-message`/`unpin-message`),
/// so it's kept raw and parsed per kind. The video-playback topic's payloads are
/// flat (no `data`): a `viewcount` carries `viewers` at the top level.
#[derive(Deserialize)]
struct PubSubPayload {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    data: serde_json::Value,
    #[serde(default)]
    viewers: Option<u64>,
}

#[derive(Deserialize)]
struct RedeemData {
    redemption: Redemption,
}

#[derive(Deserialize)]
struct Redemption {
    user: RedeemUser,
    reward: Reward,
    /// The viewer's typed message, present only when the reward requires text.
    /// Used to pair the event with its IRC message; absent/empty otherwise.
    #[serde(default)]
    user_input: String,
}

#[derive(Deserialize)]
struct RedeemUser {
    display_name: String,
}

#[derive(Deserialize)]
struct Reward {
    title: String,
    #[serde(default)]
    cost: u64,
}

// ---- `pinned-chat-updates-v1` payloads --------------------------------------
// The shapes below are the (undocumented) web-client ones, so every field is
// defaulted — a partial parse still yields a usable banner, and an unparseable
// payload is logged at debug instead of erroring.

/// `pin-message` (and `update-message`) data: the pin id, who pinned, and the
/// pinned chat message itself.
#[derive(Default, Deserialize)]
struct PinData {
    #[serde(default)]
    pinned_by: PinUser,
    #[serde(default)]
    message: Option<PinnedMessage>,
}

#[derive(Default, Deserialize)]
struct PinUser {
    #[serde(default)]
    display_name: String,
}

#[derive(Default, Deserialize)]
struct PinnedMessage {
    #[serde(default)]
    id: String,
    #[serde(default)]
    sender: PinSender,
    #[serde(default)]
    content: PinContent,
    /// Unix time (seconds) the message was sent; 0 when absent.
    #[serde(default)]
    sent_at: i64,
    /// Unix time (seconds) the pin expires; 0 = until unpinned / stream end.
    #[serde(default)]
    ends_at: i64,
}

#[derive(Default, Deserialize)]
struct PinSender {
    #[serde(default)]
    id: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    chat_color: String,
}

#[derive(Default, Deserialize)]
struct PinContent {
    #[serde(default)]
    text: String,
    #[serde(default)]
    fragments: Vec<PinFragment>,
}

/// One content fragment: plain text, or an emote (the fragment `text` is then
/// the emote code). The emote id key differs across Twitch payload generations,
/// hence the aliases.
#[derive(Default, Deserialize)]
struct PinFragment {
    #[serde(default)]
    text: String,
    #[serde(default)]
    emote: Option<PinEmote>,
    #[serde(default)]
    gif: Option<PinGif>,
}

#[derive(Default, Deserialize)]
struct PinGif {
    #[serde(default)]
    id: String,
    #[serde(default)]
    url: String,
}

#[derive(Default, Deserialize)]
struct PinEmote {
    #[serde(default, alias = "emoticonID", alias = "emote_id")]
    id: String,
}

enum Command {
    Register {
        channel_id: String,
        id: u64,
        sink: ChatSink,
    },
    Unregister {
        channel_id: String,
        id: u64,
    },
}

static NEXT_REG_ID: AtomicU64 = AtomicU64::new(1);

struct Shard {
    tx: mpsc::UnboundedSender<Command>,
    channels: HashMap<String, usize>,
}

struct ManagerInner {
    shards: Mutex<Vec<Shard>>,
}

/// Keeps `channel_id` subscribed on the shared Hermes WebSocket until dropped.
pub struct PubsubRegistration {
    channel_id: String,
    id: u64,
    shard_idx: usize,
    manager: Arc<ManagerInner>,
}

impl Drop for PubsubRegistration {
    fn drop(&mut self) {
        let mut shards = self
            .manager
            .shards
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(shard) = shards.get_mut(self.shard_idx) {
            if let Some(count) = shard.channels.get_mut(&self.channel_id) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    shard.channels.remove(&self.channel_id);
                }
            }
            let _ = shard.tx.send(Command::Unregister {
                channel_id: std::mem::take(&mut self.channel_id),
                id: self.id,
            });
        }
    }
}

fn manager() -> &'static Arc<ManagerInner> {
    static M: OnceLock<Arc<ManagerInner>> = OnceLock::new();
    M.get_or_init(|| {
        Arc::new(ManagerInner {
            shards: Mutex::new(Vec::new()),
        })
    })
}

/// Registers `channel_id` on a shared anonymous Twitch Hermes WebSocket.
/// Multiple tabs (including tabs watching the same channel) share one socket up
/// to [`MAX_CHANNELS_PER_SOCKET`]. Must run on a tokio runtime.
pub fn register(channel_id: String, sink: ChatSink) -> PubsubRegistration {
    let mgr = manager();
    let id = NEXT_REG_ID.fetch_add(1, Ordering::Relaxed);
    let shard_idx = {
        let mut shards = mgr.shards.lock().unwrap_or_else(|e| e.into_inner());
        let idx = shards
            .iter()
            .position(|s| s.channels.contains_key(&channel_id))
            .or_else(|| {
                shards
                    .iter()
                    .position(|s| s.channels.len() < MAX_CHANNELS_PER_SOCKET)
            })
            .unwrap_or_else(|| {
                let (tx, rx) = mpsc::unbounded_channel();
                tokio::spawn(async move { socket_task(rx).await });
                shards.push(Shard {
                    tx,
                    channels: HashMap::new(),
                });
                shards.len() - 1
            });
        let shard = &mut shards[idx];
        *shard.channels.entry(channel_id.clone()).or_insert(0) += 1;
        let _ = shard.tx.send(Command::Register {
            channel_id: channel_id.clone(),
            id,
            sink,
        });
        idx
    };

    PubsubRegistration {
        channel_id,
        id,
        shard_idx,
        manager: mgr.clone(),
    }
}

fn channel_id_from_sub_id(sub_id: &str) -> Option<&str> {
    for (tag, _) in TOPICS {
        if let Some(rest) = sub_id
            .strip_prefix("ps-")
            .and_then(|s| s.strip_prefix(tag))
            .and_then(|s| s.strip_prefix('-'))
            && !rest.is_empty()
        {
            return Some(rest);
        }
    }
    None
}

fn subscribe_payload(tag: &str, prefix: &str, channel_id: &str) -> String {
    serde_json::json!({
        "type": "subscribe",
        "id": format!("sub-{tag}-{channel_id}"),
        "subscribe": {
            "id": format!("ps-{tag}-{channel_id}"),
            "type": "pubsub",
            "pubsub": {
                "topic": format!("{prefix}.{channel_id}")
            }
        }
    })
    .to_string()
}

fn unsubscribe_payload(tag: &str, channel_id: &str) -> String {
    serde_json::json!({
        "type": "unsubscribe",
        "id": format!("unsub-{tag}-{channel_id}"),
        "unsubscribe": {
            "id": format!("ps-{tag}-{channel_id}")
        }
    })
    .to_string()
}

enum SessionOutcome {
    Shutdown,
    Idle,
    Disconnected(anyhow::Error),
}

async fn socket_task(mut commands: mpsc::UnboundedReceiver<Command>) {
    let mut channels: HashMap<String, HashMap<u64, ChatSink>> = HashMap::new();
    let mut attempt: u32 = 0;

    loop {
        if channels.is_empty() && wait_for_channel(&mut channels, &mut commands).await {
            break;
        }
        let started = Instant::now();
        match run_session(&mut channels, &mut commands).await {
            SessionOutcome::Shutdown => break,
            SessionOutcome::Idle => {
                attempt = 0;
            }
            SessionOutcome::Disconnected(err) => {
                tracing::debug!("twitch hermes disconnected: {err:#}");
                if started.elapsed() > Duration::from_secs(60) {
                    attempt = 0;
                }
                let delay = bks_core::reconnect_delay(attempt);
                attempt = attempt.saturating_add(1);
                if sleep_or_shutdown(delay, &mut channels, &mut commands).await {
                    break;
                }
            }
        }
    }
}

async fn wait_for_channel(
    channels: &mut HashMap<String, HashMap<u64, ChatSink>>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> bool {
    loop {
        match commands.recv().await {
            Some(cmd) => {
                apply_offline_command(cmd, channels);
                if !channels.is_empty() {
                    return false;
                }
            }
            None => return true,
        }
    }
}

async fn sleep_or_shutdown(
    delay: Duration,
    channels: &mut HashMap<String, HashMap<u64, ChatSink>>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> bool {
    let timer = tokio::time::sleep(delay);
    tokio::pin!(timer);
    loop {
        tokio::select! {
            _ = &mut timer => return false,
            cmd = commands.recv() => match cmd {
                Some(cmd) => apply_offline_command(cmd, channels),
                None => return true,
            }
        }
    }
}

fn apply_offline_command(cmd: Command, channels: &mut HashMap<String, HashMap<u64, ChatSink>>) {
    match cmd {
        Command::Register {
            channel_id,
            id,
            sink,
        } => {
            channels.entry(channel_id).or_default().insert(id, sink);
        }
        Command::Unregister { channel_id, id } => {
            if let Some(sinks) = channels.get_mut(&channel_id) {
                sinks.remove(&id);
                if sinks.is_empty() {
                    channels.remove(&channel_id);
                }
            }
        }
    }
}

async fn send_channel_subscribe<S>(write: &mut S, channel_id: &str) -> anyhow::Result<()>
where
    S: futures_util::Sink<WsMessage, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    for (tag, prefix) in TOPICS {
        let msg = subscribe_payload(tag, prefix, channel_id);
        write
            .send(WsMessage::Text(msg.into()))
            .await
            .with_context(|| format!("subscribing to {prefix}.{channel_id}"))?;
    }
    Ok(())
}

async fn send_channel_unsubscribe<S>(write: &mut S, channel_id: &str) -> anyhow::Result<()>
where
    S: futures_util::Sink<WsMessage, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    for (tag, _) in TOPICS {
        let msg = unsubscribe_payload(tag, channel_id);
        write
            .send(WsMessage::Text(msg.into()))
            .await
            .context("unsubscribing Twitch Hermes topic")?;
    }
    Ok(())
}

async fn run_session(
    channels: &mut HashMap<String, HashMap<u64, ChatSink>>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> SessionOutcome {
    match run_session_inner(channels, commands).await {
        Ok(outcome) => outcome,
        Err(err) => SessionOutcome::Disconnected(err),
    }
}

async fn run_session_inner(
    channels: &mut HashMap<String, HashMap<u64, ChatSink>>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> anyhow::Result<SessionOutcome> {
    let (ws, _) = tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async(HERMES_URL),
    )
    .await
    .context("connecting to Twitch Hermes timed out")?
    .context("connecting to Twitch Hermes")?;
    let (mut write, mut read) = ws.split();

    for channel_id in channels.keys() {
        send_channel_subscribe(&mut write, channel_id).await?;
    }

    // Hermes sends periodic keepalive frames; if silent for 90s (half-open TCP
    // after sleep/wake), probe with a WebSocket Ping and bail 30s later.
    // Track deadline explicitly so Register/Unregister commands do not reset it.
    const IDLE_PING: Duration = Duration::from_secs(90);
    const PONG_GRACE: Duration = Duration::from_secs(30);
    let mut ping_sent = false;
    let mut deadline = tokio::time::Instant::now() + IDLE_PING;

    loop {
        if channels.is_empty() {
            return Ok(SessionOutcome::Idle);
        }
        tokio::select! {
            cmd = commands.recv() => match cmd {
                Some(Command::Register { channel_id, id, sink }) => {
                    let is_new = !channels.contains_key(&channel_id);
                    channels.entry(channel_id.clone()).or_default().insert(id, sink);
                    if is_new {
                        send_channel_subscribe(&mut write, &channel_id).await?;
                    }
                }
                Some(Command::Unregister { channel_id, id }) => {
                    if let Some(sinks) = channels.get_mut(&channel_id) {
                        sinks.remove(&id);
                        if sinks.is_empty() {
                            channels.remove(&channel_id);
                            send_channel_unsubscribe(&mut write, &channel_id).await?;
                        }
                    }
                }
                None => return Ok(SessionOutcome::Shutdown),
            },
            _ = tokio::time::sleep_until(deadline) => {
                if !ping_sent {
                    write
                        .send(WsMessage::Ping(Default::default()))
                        .await
                        .context("sending Hermes keepalive ping")?;
                    ping_sent = true;
                    deadline = tokio::time::Instant::now() + PONG_GRACE;
                } else {
                    anyhow::bail!("Twitch Hermes connection timed out");
                }
            }
            frame = read.next() => {
                ping_sent = false;
                deadline = tokio::time::Instant::now() + IDLE_PING;
                let frame = match frame {
                    Some(frame) => frame,
                    None => anyhow::bail!("Twitch Hermes websocket closed"),
                };
                let text = match frame.context("hermes websocket error")? {
                    WsMessage::Text(t) => t,
                    WsMessage::Ping(p) => {
                        let _ = write.send(WsMessage::Pong(p)).await;
                        continue;
                    }
                    WsMessage::Close(_) => anyhow::bail!("Twitch Hermes sent close"),
                    _ => continue,
                };
                let Ok(envelope) = serde_json::from_str::<HermesFrame>(&text) else {
                    continue;
                };
                if handle_hermes_frame(envelope, &mut write, channels).await? {
                    anyhow::bail!("Twitch Hermes requested reconnect");
                }
            }
        }
    }
}

/// Processes one parsed Hermes frame, returning `Ok(true)` if Hermes asked the
/// socket to reconnect.
async fn handle_hermes_frame<S>(
    envelope: HermesFrame,
    write: &mut S,
    channels: &mut HashMap<String, HashMap<u64, ChatSink>>,
) -> anyhow::Result<bool>
where
    S: futures_util::Sink<WsMessage, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    match envelope.kind.as_str() {
        "reconnect" => return Ok(true),
        "subscribeResponse" => {
            if let Some(resp) = envelope.subscribe_response
                && let Some(err) = resp.error
            {
                tracing::warn!("twitch hermes subscribe failed ({}): {err}", resp.result);
            }
            return Ok(false);
        }
        "notification" => {}
        _ => return Ok(false),
    }

    let Some(notification) = envelope.notification else {
        return Ok(false);
    };
    let Some(channel_id) = notification
        .subscription
        .as_ref()
        .and_then(|s| channel_id_from_sub_id(&s.id))
        .map(str::to_owned)
    else {
        return Ok(false);
    };
    let Some(event) = parse_pubsub_event(&channel_id, &notification.pubsub) else {
        return Ok(false);
    };
    if let Some(sinks) = channels.get_mut(&channel_id) {
        let mut dead = Vec::new();
        for (&id, sink) in sinks.iter() {
            match sink.try_send(event.clone()) {
                Ok(()) => {}
                Err(bks_platform::TrySendError::Full(_)) => {
                    tracing::debug!("dropping hermes event for stalled sink {id} on {channel_id}");
                }
                Err(bks_platform::TrySendError::Closed(_)) => {
                    dead.push(id);
                }
            }
        }
        for id in dead {
            sinks.remove(&id);
        }
        if sinks.is_empty() {
            channels.remove(&channel_id);
            send_channel_unsubscribe(write, &channel_id).await?;
        }
    }
    Ok(false)
}

fn parse_pubsub_event(channel_id: &str, raw_pubsub: &str) -> Option<ChatEvent> {
    let payload: PubSubPayload = serde_json::from_str(raw_pubsub).ok()?;
    match payload.kind.as_str() {
        "reward-redeemed" => {
            let data: RedeemData = serde_json::from_value(payload.data).ok()?;
            Some(ChatEvent::Event(Box::new(bks_platform::EventPayload {
                platform: Platform::Twitch,
                kind: EventKind::Reward,
                text: redeem_text(&data.redemption),
                timestamp: chrono::Utc::now(),
                // The viewer's message (for a text-requiring reward) arrives
                // separately over IRC (with badges/emotes); the UI pairs it
                // with this event and renders it under the header. So no
                // message is attached here.
                message: None,
                details: redeem_details(&data.redemption),
            })))
        }
        // A new pin, or an existing pin's duration updated — both carry the
        // full message, and one mod pin is active at a time, so both just
        // (re)set the banner.
        "pin-message" | "update-message" => match serde_json::from_value::<PinData>(payload.data) {
            Ok(data) => pin_event(data),
            Err(err) => {
                tracing::debug!("unparsed twitch pin payload ({err}): {raw_pubsub}");
                None
            }
        },
        "unpin-message" => Some(ChatEvent::UnpinMessage {
            platform: Platform::Twitch,
        }),
        // The site's live viewer number, pushed every ~30s while
        // broadcasting. `stream-down` is deliberately NOT mapped to a
        // count-clear: the topic also fires it on ad transitions / brief
        // encoder drops mid-stream, which blanked a valid number; a real
        // offline is cleared by the IVR poll's `Live { live: false }`.
        "viewcount" => {
            let count = payload.viewers?;
            tracing::debug!("twitch viewer count for channel {channel_id}: {count}");
            Some(ChatEvent::Viewers {
                platform: Platform::Twitch,
                count: Some(count),
            })
        }
        _ => None,
    }
}

/// A pin payload's unix timestamp as UTC; `None` for 0/absent. Values that look
/// like milliseconds (some payload generations) are scaled down.
fn pin_time(secs: i64) -> Option<chrono::DateTime<chrono::Utc>> {
    if secs <= 0 {
        return None;
    }
    let secs = if secs > 1_000_000_000_000 {
        secs / 1000
    } else {
        secs
    };
    chrono::DateTime::from_timestamp(secs, 0)
}

/// Builds the [`ChatEvent::PinMessage`] for a `pin-message`/`update-message`
/// payload, turning the content fragments into text/emote tokens. `None` when
/// the payload carries no message (nothing to show).
fn pin_event(data: PinData) -> Option<ChatEvent> {
    let msg = data.message?;
    let mut elements: Vec<MessageElement> = Vec::new();
    for fragment in &msg.content.fragments {
        if let Some(gif) = fragment
            .gif
            .as_ref()
            .and_then(|gif| crate::builder::gif_element(&gif.id, &gif.url, &fragment.text))
        {
            elements.push(gif);
            continue;
        }
        match &fragment.emote {
            Some(emote) if !emote.id.is_empty() => {
                elements.push(MessageElement::Emote(std::sync::Arc::new(
                    bks_core::Emote {
                        url: emote_url(&emote.id),
                        id: emote.id.clone(),
                        name: fragment.text.clone(),
                        animated: false,
                        tooltip: bks_core::EmoteTooltip::provider("Twitch"),
                    },
                )));
            }
            _ if !fragment.text.is_empty() => {
                elements.push(MessageElement::Text {
                    text: fragment.text.clone(),
                    color: None,
                });
            }
            _ => {}
        }
    }
    // A payload with no fragments still has the plain text.
    if elements.is_empty() && !msg.content.text.is_empty() {
        elements.push(MessageElement::Text {
            text: msg.content.text.clone(),
            color: None,
        });
    }
    let elements = bks_core::mentionize(bks_core::linkify(elements));
    let ends_at = pin_time(msg.ends_at);
    let message = Message {
        id: msg.id,
        platform: Platform::Twitch,
        channel: String::new(),
        timestamp: pin_time(msg.sent_at).unwrap_or_else(chrono::Utc::now),
        author: Author {
            login: msg.sender.display_name.to_lowercase(),
            display_name: msg.sender.display_name,
            color: Color::from_hex(&msg.sender.chat_color),
            badges: Vec::new(),
            user_id: msg.sender.id,
        },
        raw_text: msg.content.text,
        elements,
        reply: None,
        first_message: false,
        highlighted: false,
        historical: false,
        reward_id: None,
        source: None,
    };
    Some(ChatEvent::PinMessage {
        platform: Platform::Twitch,
        pinned_by: data.pinned_by.display_name,
        message: std::sync::Arc::new(message),
        ends_at,
    })
}

/// "X redeemed <reward> (N points)." (singular when N == 1).
fn redeem_text(r: &Redemption) -> String {
    let unit = plural(r.reward.cost, "point", "points");
    format!(
        "{} redeemed {} ({} {unit}).",
        r.user.display_name, r.reward.title, r.reward.cost
    )
}

/// Condensed form for the events panel: "redeemed <reward> · N pts".
fn redeem_details(r: &Redemption) -> bks_platform::EventDetails {
    let input = r.user_input.trim();
    bks_platform::EventDetails {
        actor: Some(r.user.display_name.clone()),
        compact: Some(format!(
            "redeemed {} · {} pts",
            r.reward.title, r.reward.cost
        )),
        redeem_input: (!input.is_empty()).then(|| input.to_string()),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redemption(name: &str, title: &str, cost: u64) -> Redemption {
        Redemption {
            user: RedeemUser {
                display_name: name.into(),
            },
            reward: Reward {
                title: title.into(),
                cost,
            },
            user_input: String::new(),
        }
    }

    #[test]
    fn redeem_details_carries_trimmed_user_input() {
        let mut r = redemption("alice", "Say something", 50);
        assert_eq!(redeem_details(&r).redeem_input, None);

        r.user_input = "  gg wp  ".into();
        assert_eq!(redeem_details(&r).redeem_input.as_deref(), Some("gg wp"));
    }

    #[test]
    fn redeem_text_singular_and_plural() {
        assert_eq!(
            redeem_text(&redemption("alice", "testtest", 1)),
            "alice redeemed testtest (1 point)."
        );
        assert_eq!(
            redeem_text(&redemption("alice", "Hydrate", 500)),
            "alice redeemed Hydrate (500 points)."
        );
    }

    #[test]
    fn parses_real_notification_shape() {
        // The double-encoded shape captured live from Hermes.
        let inner = r#"{"type":"reward-redeemed","data":{"redemption":{"user":{"display_name":"alice"},"reward":{"title":"testtest","cost":1}}}}"#;
        let payload: PubSubPayload = serde_json::from_str(inner).unwrap();
        assert_eq!(payload.kind, "reward-redeemed");
        let data: RedeemData = serde_json::from_value(payload.data).unwrap();
        assert_eq!(
            redeem_text(&data.redemption),
            "alice redeemed testtest (1 point)."
        );
    }

    #[test]
    fn parses_flat_viewcount_payload() {
        // Captured live from Hermes `video-playback-by-id`: flat, no `data`.
        let inner = r#"{"type":"viewcount","server_time":1783794771.584091,"viewers":4090,"collaboration_status":"none","collaboration_viewers":0,"costream_status":"","costream_viewers":0}"#;
        let payload: PubSubPayload = serde_json::from_str(inner).unwrap();
        assert_eq!(payload.kind, "viewcount");
        assert_eq!(payload.viewers, Some(4090));
    }

    #[test]
    fn pin_message_payload_becomes_pin_event() {
        let inner = r##"{
            "type": "pin-message",
            "data": {
                "id": "pin-1",
                "pinned_by": {"id": "100", "display_name": "ModName"},
                "message": {
                    "id": "msg-1",
                    "sender": {"id": "200", "display_name": "Chatter", "chat_color": "#FF0000"},
                    "content": {
                        "text": "hello Kappa",
                        "fragments": [
                            {"text": "hello "},
                            {"text": "Kappa", "emote": {"emoticonID": "25"}}
                        ]
                    },
                    "type": "MOD",
                    "starts_at": 1700000000,
                    "ends_at": 1700001200,
                    "sent_at": 1699999990
                }
            }
        }"##;
        let payload: PubSubPayload = serde_json::from_str(inner).unwrap();
        assert_eq!(payload.kind, "pin-message");
        let data: PinData = serde_json::from_value(payload.data).unwrap();
        let ChatEvent::PinMessage {
            platform,
            pinned_by,
            message,
            ends_at,
        } = pin_event(data).unwrap()
        else {
            panic!("expected PinMessage");
        };
        assert_eq!(platform, Platform::Twitch);
        assert_eq!(pinned_by, "ModName");
        assert_eq!(message.id, "msg-1");
        assert_eq!(message.author.display_name, "Chatter");
        assert_eq!(message.author.color, Color::from_hex("#FF0000"));
        assert_eq!(message.raw_text, "hello Kappa");
        assert_eq!(message.elements.len(), 2);
        match &message.elements[1] {
            MessageElement::Emote(e) => {
                assert_eq!(e.name, "Kappa");
                assert!(e.url.contains("/25/"));
            }
            other => panic!("expected emote, got {other:?}"),
        }
        assert_eq!(ends_at, chrono::DateTime::from_timestamp(1700001200, 0));
        assert_eq!(
            message.timestamp,
            chrono::DateTime::from_timestamp(1699999990, 0).unwrap()
        );
    }

    #[test]
    fn pin_event_without_message_is_skipped() {
        // An `update-message` may carry only the pin id — nothing to (re)show.
        let data: PinData =
            serde_json::from_value(serde_json::json!({"id": "pin-1", "ends_at": 1700001200}))
                .unwrap();
        assert!(pin_event(data).is_none());
    }

    #[test]
    fn pin_message_preserves_gif_fragments() {
        let data: PinData = serde_json::from_value(serde_json::json!({
            "message": {"id": "gif-1", "content": {"text": "[Hi]", "fragments": [
                {"text": "[Hi]", "gif": {"id": "hi", "url": "https://media.giphy.com/hi.gif?cid=keep"}}
            ]}}
        })).unwrap();
        let ChatEvent::PinMessage { message, .. } = pin_event(data).unwrap() else {
            panic!("expected pin message");
        };
        assert!(matches!(&message.elements[..], [MessageElement::Gif(gif)]
            if gif.id == "hi" && gif.url.ends_with("?cid=keep") && gif.text == "[Hi]"));
    }

    #[test]
    fn pin_without_fragments_falls_back_to_plain_text() {
        let data: PinData = serde_json::from_value(serde_json::json!({
            "pinned_by": {"display_name": "Mod"},
            "message": {"id": "m", "content": {"text": "plain words"}, "ends_at": 0}
        }))
        .unwrap();
        let ChatEvent::PinMessage {
            message, ends_at, ..
        } = pin_event(data).unwrap()
        else {
            panic!("expected PinMessage");
        };
        assert_eq!(ends_at, None);
        assert_eq!(message.raw_text, "plain words");
        assert!(
            matches!(&message.elements[0], MessageElement::Text { text, .. } if text == "plain words")
        );
    }

    #[test]
    fn pin_time_handles_zero_seconds_and_millis() {
        assert_eq!(pin_time(0), None);
        assert_eq!(pin_time(-5), None);
        assert_eq!(
            pin_time(1700000000),
            chrono::DateTime::from_timestamp(1700000000, 0)
        );
        // Millisecond-looking values are scaled down.
        assert_eq!(
            pin_time(1700000000000),
            chrono::DateTime::from_timestamp(1700000000, 0)
        );
    }

    #[test]
    fn subscription_id_routing_and_subscribe_unsubscribe_shapes() {
        assert_eq!(channel_id_from_sub_id("ps-points-12345"), Some("12345"));
        assert_eq!(channel_id_from_sub_id("ps-pins-99"), Some("99"));
        assert_eq!(channel_id_from_sub_id("ps-vc-42"), Some("42"));
        assert_eq!(channel_id_from_sub_id("ps-points-"), None);
        assert_eq!(channel_id_from_sub_id("other-123"), None);

        let sub: Value =
            serde_json::from_str(&subscribe_payload("vc", "video-playback-by-id", "42")).unwrap();
        assert_eq!(sub["type"], "subscribe");
        assert_eq!(sub["subscribe"]["id"], "ps-vc-42");
        assert_eq!(
            sub["subscribe"]["pubsub"]["topic"],
            "video-playback-by-id.42"
        );

        let unsub: Value = serde_json::from_str(&unsubscribe_payload("vc", "42")).unwrap();
        assert_eq!(unsub["type"], "unsubscribe");
        assert_eq!(unsub["unsubscribe"]["id"], "ps-vc-42");
    }

    #[tokio::test]
    async fn handle_hermes_frame_routes_by_subscription_id_and_flags_reconnect() {
        let (tx1, mut rx1) = tokio::sync::mpsc::channel(4);
        let (tx2, mut rx2) = tokio::sync::mpsc::channel(4);
        let mut channels: HashMap<String, HashMap<u64, ChatSink>> = HashMap::new();
        channels
            .entry("100".to_string())
            .or_default()
            .insert(1, tx1);
        channels
            .entry("200".to_string())
            .or_default()
            .insert(2, tx2);

        let (client, _server) = tokio::io::duplex(1024);
        let mut ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
            client,
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;

        let notif: HermesFrame = serde_json::from_value(serde_json::json!({
            "type": "notification",
            "notification": {
                "subscription": { "id": "ps-vc-200" },
                "pubsub": r#"{"type":"viewcount","viewers":77}"#
            }
        }))
        .unwrap();
        assert!(
            !handle_hermes_frame(notif, &mut ws, &mut channels)
                .await
                .unwrap()
        );
        assert!(rx1.try_recv().is_err());
        assert!(matches!(
            rx2.recv().await,
            Some(ChatEvent::Viewers {
                count: Some(77),
                ..
            })
        ));

        let reconnect: HermesFrame =
            serde_json::from_value(serde_json::json!({ "type": "reconnect" })).unwrap();
        assert!(
            handle_hermes_frame(reconnect, &mut ws, &mut channels)
                .await
                .unwrap()
        );
    }
}
