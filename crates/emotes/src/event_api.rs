//! Multiplexed 7TV EventAPI (`wss://events.7tv.io/v3`) client for live
//! channel emote updates (`emote_set.update`: added, removed, and renamed
//! emotes) and active emote-set swaps (`user.update`). All open channels share a
//! single WebSocket connection with no idle socket kept open when zero channels
//! are registered.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bks_core::Emote;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::seventv::{ActiveEmote, to_emote};

const EVENT_API_URL: &str = "wss://events.7tv.io/v3";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_HEARTBEAT: Duration = Duration::from_secs(45);
const OP_DISPATCH: u64 = 0;
const OP_HELLO: u64 = 1;
const OP_HEARTBEAT: u64 = 2;
const OP_RECONNECT: u64 = 4;
const OP_END_OF_STREAM: u64 = 7;
const OP_SUBSCRIBE: u64 = 35;
const OP_UNSUBSCRIBE: u64 = 36;

/// One live change to a channel's 7TV emote set or active emote-set binding.
#[derive(Clone, Debug)]
pub enum EmoteSetDelta {
    Added {
        emote_set_id: String,
        emote: Emote,
        actor: Option<String>,
    },
    Removed {
        emote_set_id: String,
        id: String,
        name: Option<String>,
        actor: Option<String>,
    },
    Renamed {
        emote_set_id: String,
        id: String,
        old_name: Option<String>,
        new_name: String,
        actor: Option<String>,
    },
    SetSwitched {
        new_set_id: Option<String>,
        new_set_name: Option<String>,
        actor: Option<String>,
    },
}

impl EmoteSetDelta {
    /// The emote set this delta applies to, or `None` for user-level
    /// [`SetSwitched`](Self::SetSwitched) dispatches.
    pub fn emote_set_id(&self) -> Option<&str> {
        match self {
            Self::Added { emote_set_id, .. }
            | Self::Removed { emote_set_id, .. }
            | Self::Renamed { emote_set_id, .. } => Some(emote_set_id.as_str()),
            Self::SetSwitched { .. } => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum SubscriptionKey {
    EmoteSet(String),
    User(String),
}

impl SubscriptionKey {
    fn event_type(&self) -> &'static str {
        match self {
            SubscriptionKey::EmoteSet(_) => "emote_set.update",
            SubscriptionKey::User(_) => "user.update",
        }
    }

    fn object_id(&self) -> &str {
        match self {
            SubscriptionKey::EmoteSet(id) | SubscriptionKey::User(id) => id,
        }
    }
}

enum Command {
    Register {
        emote_set_id: Option<String>,
        user_id: Option<String>,
        id: u64,
        sink: mpsc::Sender<EmoteSetDelta>,
    },
    SwitchEmoteSet {
        old_set_id: Option<String>,
        new_set_id: Option<String>,
        id: u64,
        sink: mpsc::Sender<EmoteSetDelta>,
    },
    Unregister {
        emote_set_id: Option<String>,
        user_id: Option<String>,
        id: u64,
    },
}

static NEXT_REG_ID: AtomicU64 = AtomicU64::new(1);

/// Registration guard keeping a channel subscribed on the shared 7TV EventAPI
/// socket (`emote_set.update` and, when available, `user.update`). Dropping it
/// unregisters and unsubscribes once the last tab drops.
pub struct SeventvRegistration {
    emote_set_id: Option<String>,
    user_id: Option<String>,
    id: u64,
    sink: mpsc::Sender<EmoteSetDelta>,
    manager: Arc<ManagerInner>,
}

impl SeventvRegistration {
    /// Returns the currently subscribed 7TV `emote_set` id, if any.
    pub fn emote_set_id(&self) -> Option<&str> {
        self.emote_set_id.as_deref()
    }

    /// Moves this registration's `emote_set.update` subscription to `new_set_id`
    /// while keeping any `user.update` subscription active.
    pub fn switch_emote_set(&mut self, new_set_id: Option<String>) {
        if self.emote_set_id == new_set_id {
            return;
        }
        let old_set_id = std::mem::replace(&mut self.emote_set_id, new_set_id.clone());
        self.manager.send(Command::SwitchEmoteSet {
            old_set_id,
            new_set_id,
            id: self.id,
            sink: self.sink.clone(),
        });
    }
}

impl Drop for SeventvRegistration {
    fn drop(&mut self) {
        self.manager.send(Command::Unregister {
            emote_set_id: self.emote_set_id.take(),
            user_id: self.user_id.take(),
            id: self.id,
        });
    }
}

struct ManagerInner {
    tx: Mutex<Option<mpsc::UnboundedSender<Command>>>,
}

impl ManagerInner {
    fn send(&self, cmd: Command) {
        if let Some(tx) = self.tx.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = tx.send(cmd);
        }
    }
}

fn manager() -> &'static Arc<ManagerInner> {
    static M: OnceLock<Arc<ManagerInner>> = OnceLock::new();
    M.get_or_init(|| {
        Arc::new(ManagerInner {
            tx: Mutex::new(None),
        })
    })
}

/// Registers a channel's active `emote_set_id` and/or 7TV `user_id` for live
/// EventAPI updates routed into `sink`. Must run on a tokio runtime.
pub fn register_channel(
    emote_set_id: Option<String>,
    user_id: Option<String>,
    sink: mpsc::Sender<EmoteSetDelta>,
) -> SeventvRegistration {
    let mgr = manager();
    {
        let mut slot = mgr.tx.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            let (tx, rx) = mpsc::unbounded_channel();
            *slot = Some(tx);
            tokio::spawn(async move { socket_task(rx).await });
        }
    }
    let id = NEXT_REG_ID.fetch_add(1, Ordering::Relaxed);
    mgr.send(Command::Register {
        emote_set_id: emote_set_id.clone(),
        user_id: user_id.clone(),
        id,
        sink: sink.clone(),
    });
    SeventvRegistration {
        emote_set_id,
        user_id,
        id,
        sink,
        manager: mgr.clone(),
    }
}

/// Registers `emote_set_id` for live `emote_set.update` deltas routed into
/// `sink`. Must run on a tokio runtime.
pub fn register_emote_set(
    emote_set_id: String,
    sink: mpsc::Sender<EmoteSetDelta>,
) -> SeventvRegistration {
    register_channel(Some(emote_set_id), None, sink)
}

struct SubState {
    sinks: HashMap<u64, mpsc::Sender<EmoteSetDelta>>,
}

impl SubState {
    fn new() -> Self {
        Self {
            sinks: HashMap::new(),
        }
    }

    fn fan_out(&mut self, deltas: &[EmoteSetDelta]) {
        if deltas.is_empty() {
            return;
        }
        let mut dead = Vec::new();
        for delta in deltas {
            for (&id, sink) in &self.sinks {
                if let Err(mpsc::error::TrySendError::Closed(_)) = sink.try_send(delta.clone()) {
                    dead.push(id);
                }
            }
        }
        for id in dead {
            self.sinks.remove(&id);
        }
    }
}

async fn socket_task(mut commands: mpsc::UnboundedReceiver<Command>) {
    let mut subs: HashMap<SubscriptionKey, SubState> = HashMap::new();
    let mut attempt: u32 = 0;

    loop {
        if subs.is_empty() && wait_for_sub(&mut subs, &mut commands).await {
            break;
        }
        let started = Instant::now();
        let shutdown = run_session(&mut subs, &mut commands).await;
        if shutdown {
            break;
        }
        if subs.is_empty() {
            attempt = 0;
            continue;
        }
        if started.elapsed() > Duration::from_secs(60) {
            attempt = 0;
        } else {
            attempt = attempt.saturating_add(1);
        }
        let delay = bks_core::reconnect_delay(attempt);
        tracing::debug!("7tv event_api: reconnecting in {delay:?}");
        if sleep_or_shutdown(delay, &mut subs, &mut commands).await {
            break;
        }
    }
}

async fn wait_for_sub(
    subs: &mut HashMap<SubscriptionKey, SubState>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> bool {
    loop {
        match commands.recv().await {
            Some(cmd) => {
                apply_offline_command(cmd, subs);
                if !subs.is_empty() {
                    return false;
                }
            }
            None => return true,
        }
    }
}

async fn sleep_or_shutdown(
    delay: Duration,
    subs: &mut HashMap<SubscriptionKey, SubState>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> bool {
    let timer = tokio::time::sleep(delay);
    tokio::pin!(timer);
    loop {
        tokio::select! {
            _ = &mut timer => return false,
            cmd = commands.recv() => match cmd {
                Some(cmd) => apply_offline_command(cmd, subs),
                None => return true,
            }
        }
    }
}

fn add_sub_key(
    subs: &mut HashMap<SubscriptionKey, SubState>,
    key: SubscriptionKey,
    id: u64,
    sink: mpsc::Sender<EmoteSetDelta>,
) -> Option<SubscriptionKey> {
    let is_new = !subs.contains_key(&key);
    subs.entry(key.clone())
        .or_insert_with(SubState::new)
        .sinks
        .insert(id, sink);
    is_new.then_some(key)
}

fn remove_sub_key(
    subs: &mut HashMap<SubscriptionKey, SubState>,
    key: &SubscriptionKey,
    id: u64,
) -> Option<SubscriptionKey> {
    let state = subs.get_mut(key)?;
    state.sinks.remove(&id);
    if state.sinks.is_empty() {
        subs.remove(key);
        return Some(key.clone());
    }
    None
}

fn apply_command_diff(
    cmd: Command,
    subs: &mut HashMap<SubscriptionKey, SubState>,
) -> (Vec<SubscriptionKey>, Vec<SubscriptionKey>) {
    let mut added = Vec::new();
    let mut removed = Vec::new();
    match cmd {
        Command::Register {
            emote_set_id,
            user_id,
            id,
            sink,
        } => {
            if let Some(set_id) = emote_set_id
                && let Some(k) =
                    add_sub_key(subs, SubscriptionKey::EmoteSet(set_id), id, sink.clone())
            {
                added.push(k);
            }
            if let Some(uid) = user_id
                && let Some(k) = add_sub_key(subs, SubscriptionKey::User(uid), id, sink)
            {
                added.push(k);
            }
        }
        Command::SwitchEmoteSet {
            old_set_id,
            new_set_id,
            id,
            sink,
        } => {
            if let Some(old) = old_set_id
                && let Some(k) = remove_sub_key(subs, &SubscriptionKey::EmoteSet(old), id)
            {
                removed.push(k);
            }
            if let Some(new_id) = new_set_id
                && let Some(k) = add_sub_key(subs, SubscriptionKey::EmoteSet(new_id), id, sink)
            {
                added.push(k);
            }
        }
        Command::Unregister {
            emote_set_id,
            user_id,
            id,
        } => {
            if let Some(set_id) = emote_set_id
                && let Some(k) = remove_sub_key(subs, &SubscriptionKey::EmoteSet(set_id), id)
            {
                removed.push(k);
            }
            if let Some(uid) = user_id
                && let Some(k) = remove_sub_key(subs, &SubscriptionKey::User(uid), id)
            {
                removed.push(k);
            }
        }
    }
    (added, removed)
}

fn apply_offline_command(cmd: Command, subs: &mut HashMap<SubscriptionKey, SubState>) {
    let _ = apply_command_diff(cmd, subs);
}

async fn run_session(
    subs: &mut HashMap<SubscriptionKey, SubState>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> bool {
    let connect = tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio_tungstenite::connect_async(EVENT_API_URL),
    )
    .await;
    let (ws, _) = match connect {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            tracing::debug!("7tv event_api connect failed: {err:#}");
            return false;
        }
        Err(_) => {
            tracing::debug!("7tv event_api connect timed out");
            return false;
        }
    };
    let (mut write, mut read) = ws.split();

    for key in subs.keys() {
        if send_subscription(&mut write, OP_SUBSCRIBE, key)
            .await
            .is_err()
        {
            return false;
        }
    }

    let mut silence_timeout = DEFAULT_HEARTBEAT * 2 + Duration::from_secs(10);
    let mut last_frame = Instant::now();

    loop {
        if subs.is_empty() {
            return false;
        }
        let deadline = tokio::time::Instant::from_std(last_frame + silence_timeout);
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                tracing::debug!("7tv event_api: heartbeat silence timeout");
                return false;
            }
            cmd = commands.recv() => match cmd {
                Some(cmd) => {
                    let (added, removed) = apply_command_diff(cmd, subs);
                    for key in &removed {
                        if send_subscription(&mut write, OP_UNSUBSCRIBE, key).await.is_err() {
                            return false;
                        }
                    }
                    for key in &added {
                        if send_subscription(&mut write, OP_SUBSCRIBE, key).await.is_err() {
                            return false;
                        }
                    }
                }
                None => return true,
            },
            frame = read.next() => match frame {
                Some(Ok(WsMessage::Text(text))) => {
                    last_frame = Instant::now();
                    let Ok(msg) = serde_json::from_str::<EventApiFrame>(&text) else {
                        continue;
                    };
                    match msg.op {
                        OP_HELLO => {
                            if let Some(d) = msg.d.as_ref().and_then(|d| d.get("heartbeat_interval")).and_then(Value::as_u64) {
                                let hb = Duration::from_millis(d).max(Duration::from_secs(15));
                                silence_timeout = (hb * 2 + Duration::from_secs(10)).max(Duration::from_secs(60));
                            }
                        }
                        OP_HEARTBEAT => {}
                        OP_RECONNECT | OP_END_OF_STREAM => return false,
                        OP_DISPATCH => {
                            if let Some((key, deltas)) = msg.d.and_then(parse_dispatch)
                                && let Some(state) = subs.get_mut(&key) {
                                    state.fan_out(&deltas);
                                    if state.sinks.is_empty() {
                                        subs.remove(&key);
                                        let _ = send_subscription(&mut write, OP_UNSUBSCRIBE, &key).await;
                                    }
                                }
                        }
                        _ => {}
                    }
                }
                Some(Ok(WsMessage::Ping(payload))) => {
                    last_frame = Instant::now();
                    if write.send(WsMessage::Pong(payload)).await.is_err() {
                        return false;
                    }
                }
                Some(Ok(WsMessage::Pong(_))) => {
                    last_frame = Instant::now();
                }
                Some(Ok(WsMessage::Close(_))) | Some(Err(_)) | None => return false,
                Some(Ok(_)) => {}
            }
        }
    }
}

async fn send_subscription<S>(write: &mut S, op: u64, key: &SubscriptionKey) -> Result<(), ()>
where
    S: futures_util::Sink<WsMessage> + Unpin,
{
    let payload = serde_json::json!({
        "op": op,
        "d": {
            "type": key.event_type(),
            "condition": { "object_id": key.object_id() },
        }
    });
    write
        .send(WsMessage::Text(payload.to_string().into()))
        .await
        .map_err(|_| ())
}

#[derive(Deserialize)]
struct EventApiFrame {
    op: u64,
    #[serde(default)]
    d: Option<Value>,
}

#[derive(Deserialize)]
struct DispatchData {
    #[serde(rename = "type")]
    kind: String,
    body: DispatchBody,
}

#[derive(Deserialize)]
struct ActorInfo {
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    username: Option<String>,
}

impl ActorInfo {
    fn into_name(self) -> Option<String> {
        self.display_name
            .filter(|s| !s.is_empty())
            .or_else(|| self.username.filter(|s| !s.is_empty()))
    }
}

#[derive(Deserialize)]
struct DispatchBody {
    id: String,
    #[serde(default)]
    actor: Option<ActorInfo>,
    #[serde(default)]
    pushed: Vec<ChangeEntry>,
    #[serde(default)]
    pulled: Vec<ChangeEntry>,
    #[serde(default)]
    updated: Vec<ChangeEntry>,
}

#[derive(Deserialize)]
struct ChangeEntry {
    key: String,
    #[serde(default)]
    old_value: Option<Value>,
    #[serde(default)]
    value: Option<Value>,
}

#[derive(Deserialize)]
struct EmoteIdentity {
    id: String,
    #[serde(default)]
    name: Option<String>,
}

fn parse_emote_set_dispatch(
    body: DispatchBody,
    actor: Option<String>,
) -> Option<(SubscriptionKey, Vec<EmoteSetDelta>)> {
    let mut deltas = Vec::new();
    for entry in body.pushed {
        if entry.key == "emotes"
            && let Some(active) = entry
                .value
                .and_then(|v| serde_json::from_value::<ActiveEmote>(v).ok())
            && let Some(emote) = to_emote(active)
        {
            deltas.push(EmoteSetDelta::Added {
                emote_set_id: body.id.clone(),
                emote,
                actor: actor.clone(),
            });
        }
    }
    for entry in body.pulled {
        if entry.key == "emotes"
            && let Some(old) = entry
                .old_value
                .and_then(|v| serde_json::from_value::<EmoteIdentity>(v).ok())
        {
            deltas.push(EmoteSetDelta::Removed {
                emote_set_id: body.id.clone(),
                id: old.id,
                name: old.name.filter(|n| !n.is_empty()),
                actor: actor.clone(),
            });
        }
    }
    for entry in body.updated {
        if entry.key == "emotes" {
            let old_name = entry
                .old_value
                .and_then(|v| serde_json::from_value::<EmoteIdentity>(v).ok())
                .and_then(|o| o.name)
                .filter(|n| !n.is_empty());
            if let Some(new_val) = entry
                .value
                .and_then(|v| serde_json::from_value::<EmoteIdentity>(v).ok())
                && let Some(new_name) = new_val.name.filter(|n| !n.is_empty())
                && old_name.as_deref() != Some(new_name.as_str())
            {
                deltas.push(EmoteSetDelta::Renamed {
                    emote_set_id: body.id.clone(),
                    id: new_val.id,
                    old_name,
                    new_name,
                    actor: actor.clone(),
                });
            }
        }
    }
    Some((SubscriptionKey::EmoteSet(body.id), deltas))
}

fn parse_emote_set_switch_entry(entry: &ChangeEntry) -> Option<(Option<String>, Option<String>)> {
    match entry.key.as_str() {
        "emote_set" => match entry.value.as_ref() {
            None | Some(Value::Null) => Some((None, None)),
            Some(val) => {
                let id = val
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let name = val
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                Some((id, name))
            }
        },
        "emote_set_id" => {
            let id = entry
                .value
                .as_ref()
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            Some((id, None))
        }
        _ => None,
    }
}

fn collect_user_set_switches(
    entries: &[ChangeEntry],
    actor: Option<&str>,
    out: &mut Vec<EmoteSetDelta>,
) {
    for entry in entries {
        if let Some((new_set_id, new_set_name)) = parse_emote_set_switch_entry(entry) {
            out.push(EmoteSetDelta::SetSwitched {
                new_set_id,
                new_set_name,
                actor: actor.map(str::to_string),
            });
            continue;
        }
        if entry.key == "connections" {
            let Some(val) = entry.value.as_ref() else {
                continue;
            };
            match val {
                Value::Array(items) => {
                    for item in items {
                        if let Ok(nested) = serde_json::from_value::<ChangeEntry>(item.clone())
                            && let Some((new_set_id, new_set_name)) =
                                parse_emote_set_switch_entry(&nested)
                        {
                            out.push(EmoteSetDelta::SetSwitched {
                                new_set_id,
                                new_set_name,
                                actor: actor.map(str::to_string),
                            });
                        }
                    }
                }
                Value::Object(_) => {
                    if let Ok(nested) = serde_json::from_value::<ChangeEntry>(val.clone())
                        && let Some((new_set_id, new_set_name)) =
                            parse_emote_set_switch_entry(&nested)
                    {
                        out.push(EmoteSetDelta::SetSwitched {
                            new_set_id,
                            new_set_name,
                            actor: actor.map(str::to_string),
                        });
                    }
                }
                _ => {}
            }
        }
    }
}

fn parse_dispatch(d: Value) -> Option<(SubscriptionKey, Vec<EmoteSetDelta>)> {
    let dispatch: DispatchData = serde_json::from_value(d).ok()?;
    if dispatch.body.id.is_empty() {
        return None;
    }
    let actor = dispatch.body.actor.as_ref().and_then(|a| {
        ActorInfo {
            display_name: a.display_name.clone(),
            username: a.username.clone(),
        }
        .into_name()
    });
    match dispatch.kind.as_str() {
        "emote_set.update" => parse_emote_set_dispatch(dispatch.body, actor),
        "user.update" => {
            let mut deltas = Vec::new();
            collect_user_set_switches(&dispatch.body.updated, actor.as_deref(), &mut deltas);
            collect_user_set_switches(&dispatch.body.pushed, actor.as_deref(), &mut deltas);
            Some((SubscriptionKey::User(dispatch.body.id), deltas))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pushed_pulled_and_updated_dispatches_with_actor_and_old_name() {
        let _g = crate::http::scale_test_guard();
        bks_core::set_preferred_scale(1);
        let d = serde_json::json!({
            "type": "emote_set.update",
            "body": {
                "id": "set_abc",
                "actor": {"display_name": "ModUser", "username": "moduser"},
                "pushed": [{
                    "key": "emotes",
                    "value": {
                        "id": "e1",
                        "name": "catJam",
                        "data": {
                            "animated": true,
                            "host": {
                                "url": "//cdn.7tv.app/emote/e1",
                                "files": [{"name": "1x.webp", "format": "WEBP"}]
                            }
                        }
                    }
                }],
                "pulled": [{
                    "key": "emotes",
                    "old_value": {"id": "e2", "name": "OldEmote"}
                }],
                "updated": [{
                    "key": "emotes",
                    "old_value": {"id": "e3", "name": "Before"},
                    "value": {"id": "e3", "name": "After"}
                }]
            }
        });
        let (key, deltas) = parse_dispatch(d).expect("valid dispatch");
        assert_eq!(key, SubscriptionKey::EmoteSet("set_abc".into()));
        assert_eq!(deltas.len(), 3);
        assert!(matches!(
            &deltas[0],
            EmoteSetDelta::Added { emote_set_id, emote, actor }
                if emote_set_id == "set_abc"
                    && emote.name == "catJam"
                    && emote.id == "e1"
                    && actor.as_deref() == Some("ModUser")
        ));
        assert!(matches!(
            &deltas[1],
            EmoteSetDelta::Removed { emote_set_id, id, name, actor }
                if emote_set_id == "set_abc"
                    && id == "e2"
                    && name.as_deref() == Some("OldEmote")
                    && actor.as_deref() == Some("ModUser")
        ));
        assert!(matches!(
            &deltas[2],
            EmoteSetDelta::Renamed { emote_set_id, id, old_name, new_name, actor }
                if emote_set_id == "set_abc"
                    && id == "e3"
                    && old_name.as_deref() == Some("Before")
                    && new_name == "After"
                    && actor.as_deref() == Some("ModUser")
        ));
    }

    #[test]
    fn parses_actor_username_fallback_and_missing_actor() {
        let with_username = serde_json::json!({
            "type": "emote_set.update",
            "body": {
                "id": "set_1",
                "actor": {"display_name": "", "username": "fallback_editor"},
                "pulled": [{
                    "key": "emotes",
                    "old_value": {"id": "e2", "name": "Gone"}
                }]
            }
        });
        let (_, deltas) = parse_dispatch(with_username).unwrap();
        assert!(matches!(
            &deltas[0],
            EmoteSetDelta::Removed { emote_set_id, id, name, actor }
                if emote_set_id == "set_1"
                    && id == "e2"
                    && name.as_deref() == Some("Gone")
                    && actor.as_deref() == Some("fallback_editor")
        ));

        let no_actor = serde_json::json!({
            "type": "emote_set.update",
            "body": {
                "id": "set_1",
                "updated": [{
                    "key": "emotes",
                    "value": {"id": "e3", "name": "Renamed"}
                }, {
                    "key": "emotes",
                    "old_value": {"id": "e4", "name": "SameName"},
                    "value": {"id": "e4", "name": "SameName"}
                }]
            }
        });
        let (_, deltas) = parse_dispatch(no_actor).unwrap();
        assert_eq!(deltas.len(), 1);
        assert!(matches!(
            &deltas[0],
            EmoteSetDelta::Renamed { emote_set_id, id, old_name: None, new_name, actor: None }
                if emote_set_id == "set_1" && id == "e3" && new_name == "Renamed"
        ));
    }

    #[test]
    fn parses_user_update_emote_set_switches_and_ignores_unrelated_updates() {
        let nested = serde_json::json!({
            "type": "user.update",
            "body": {
                "id": "user_1",
                "actor": {"display_name": "Streamer", "username": "streamer"},
                "updated": [{
                    "key": "connections",
                    "value": [
                        {"key": "emote_set", "value": {"id": "set_new", "name": "Autumn Pack"}},
                        {"key": "display_name", "value": "NewName"}
                    ]
                }]
            }
        });
        let (key, deltas) = parse_dispatch(nested).unwrap();
        assert_eq!(key, SubscriptionKey::User("user_1".into()));
        assert_eq!(deltas.len(), 1);
        assert!(matches!(
            &deltas[0],
            EmoteSetDelta::SetSwitched { new_set_id, new_set_name, actor }
                if new_set_id.as_deref() == Some("set_new")
                    && new_set_name.as_deref() == Some("Autumn Pack")
                    && actor.as_deref() == Some("Streamer")
        ));

        let set_id_null = serde_json::json!({
            "type": "user.update",
            "body": {
                "id": "user_2",
                "updated": [
                    {"key": "style", "value": {"paint_id": "p1"}},
                    {"key": "emote_set_id", "value": null}
                ]
            }
        });
        let (key, deltas) = parse_dispatch(set_id_null).unwrap();
        assert_eq!(key, SubscriptionKey::User("user_2".into()));
        assert_eq!(deltas.len(), 1);
        assert!(matches!(
            &deltas[0],
            EmoteSetDelta::SetSwitched {
                new_set_id: None,
                new_set_name: None,
                actor: None,
            }
        ));
    }
}
