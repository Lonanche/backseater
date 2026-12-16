//! Multiplexed 7TV EventAPI (`wss://events.7tv.io/v3`) client for live
//! channel emote updates (`emote_set.update`: added, removed, and renamed
//! emotes). All open channels share a single WebSocket connection with no idle
//! socket kept open when zero channels are registered.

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

use crate::seventv::{to_emote, ActiveEmote};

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

/// One live change to a channel's 7TV emote set.
#[derive(Clone, Debug)]
pub enum EmoteSetDelta {
    Added(Emote),
    Removed { id: String },
    Renamed { id: String, new_name: String },
}

enum Command {
    Register {
        emote_set_id: String,
        id: u64,
        sink: mpsc::Sender<EmoteSetDelta>,
    },
    Unregister {
        emote_set_id: String,
        id: u64,
    },
}

static NEXT_REG_ID: AtomicU64 = AtomicU64::new(1);

/// Registration guard keeping a channel subscribed on the shared 7TV EventAPI
/// socket. Dropping it unregisters and unsubscribes once the last tab drops.
pub struct SeventvRegistration {
    emote_set_id: String,
    id: u64,
    manager: Arc<ManagerInner>,
}

impl Drop for SeventvRegistration {
    fn drop(&mut self) {
        self.manager.send(Command::Unregister {
            emote_set_id: std::mem::take(&mut self.emote_set_id),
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

/// Registers `emote_set_id` for live `emote_set.update` deltas routed into
/// `sink`. Must run on a tokio runtime.
pub fn register_emote_set(
    emote_set_id: String,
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
        id,
        sink,
    });
    SeventvRegistration {
        emote_set_id,
        id,
        manager: mgr.clone(),
    }
}

struct SetState {
    sinks: HashMap<u64, mpsc::Sender<EmoteSetDelta>>,
}

impl SetState {
    fn new() -> Self {
        Self {
            sinks: HashMap::new(),
        }
    }

    async fn fan_out(&mut self, deltas: Vec<EmoteSetDelta>) {
        if deltas.is_empty() {
            return;
        }
        let mut dead = Vec::new();
        for delta in &deltas {
            for (&id, sink) in &self.sinks {
                if sink.send(delta.clone()).await.is_err() {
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
    let mut sets: HashMap<String, SetState> = HashMap::new();
    let mut attempt: u32 = 0;

    loop {
        if sets.is_empty() && wait_for_set(&mut sets, &mut commands).await {
            break;
        }
        let started = Instant::now();
        let shutdown = run_session(&mut sets, &mut commands).await;
        if shutdown {
            break;
        }
        if started.elapsed() > Duration::from_secs(60) {
            attempt = 0;
        } else {
            attempt = attempt.saturating_add(1);
        }
        let delay = bks_core::reconnect_delay(attempt);
        tracing::debug!("7tv event_api: reconnecting in {delay:?}");
        if sleep_or_shutdown(delay, &mut sets, &mut commands).await {
            break;
        }
    }
}

async fn wait_for_set(
    sets: &mut HashMap<String, SetState>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> bool {
    loop {
        match commands.recv().await {
            Some(cmd) => {
                apply_offline_command(cmd, sets);
                if !sets.is_empty() {
                    return false;
                }
            }
            None => return true,
        }
    }
}

async fn sleep_or_shutdown(
    delay: Duration,
    sets: &mut HashMap<String, SetState>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> bool {
    let timer = tokio::time::sleep(delay);
    tokio::pin!(timer);
    loop {
        tokio::select! {
            _ = &mut timer => return false,
            cmd = commands.recv() => match cmd {
                Some(cmd) => apply_offline_command(cmd, sets),
                None => return true,
            }
        }
    }
}

fn apply_offline_command(cmd: Command, sets: &mut HashMap<String, SetState>) {
    match cmd {
        Command::Register {
            emote_set_id,
            id,
            sink,
        } => {
            sets.entry(emote_set_id)
                .or_insert_with(SetState::new)
                .sinks
                .insert(id, sink);
        }
        Command::Unregister { emote_set_id, id } => {
            if let Some(state) = sets.get_mut(&emote_set_id) {
                state.sinks.remove(&id);
                if state.sinks.is_empty() {
                    sets.remove(&emote_set_id);
                }
            }
        }
    }
}

async fn run_session(
    sets: &mut HashMap<String, SetState>,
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

    for set_id in sets.keys() {
        if send_subscription(&mut write, OP_SUBSCRIBE, set_id)
            .await
            .is_err()
        {
            return false;
        }
    }

    let mut silence_timeout = DEFAULT_HEARTBEAT * 2 + Duration::from_secs(10);
    let mut last_frame = Instant::now();

    loop {
        if sets.is_empty() {
            return false;
        }
        let deadline = tokio::time::Instant::from_std(last_frame + silence_timeout);
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                tracing::debug!("7tv event_api: heartbeat silence timeout");
                return false;
            }
            cmd = commands.recv() => match cmd {
                Some(Command::Register { emote_set_id, id, sink }) => {
                    let is_new = !sets.contains_key(&emote_set_id);
                    sets.entry(emote_set_id.clone())
                        .or_insert_with(SetState::new)
                        .sinks
                        .insert(id, sink);
                    if is_new && send_subscription(&mut write, OP_SUBSCRIBE, &emote_set_id).await.is_err() {
                        return false;
                    }
                }
                Some(Command::Unregister { emote_set_id, id }) => {
                    if let Some(state) = sets.get_mut(&emote_set_id) {
                        state.sinks.remove(&id);
                        if state.sinks.is_empty() {
                            sets.remove(&emote_set_id);
                            if send_subscription(&mut write, OP_UNSUBSCRIBE, &emote_set_id).await.is_err() {
                                return false;
                            }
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
                            if let Some((set_id, deltas)) = msg.d.and_then(parse_dispatch) {
                                if let Some(state) = sets.get_mut(&set_id) {
                                    state.fan_out(deltas).await;
                                    if state.sinks.is_empty() {
                                        sets.remove(&set_id);
                                        let _ = send_subscription(&mut write, OP_UNSUBSCRIBE, &set_id).await;
                                    }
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

async fn send_subscription<S>(write: &mut S, op: u64, set_id: &str) -> Result<(), ()>
where
    S: futures_util::Sink<WsMessage> + Unpin,
{
    let payload = serde_json::json!({
        "op": op,
        "d": {
            "type": "emote_set.update",
            "condition": { "object_id": set_id },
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
    body: EmoteSetUpdateBody,
}

#[derive(Deserialize)]
struct EmoteSetUpdateBody {
    id: String,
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

fn parse_dispatch(d: Value) -> Option<(String, Vec<EmoteSetDelta>)> {
    let dispatch: DispatchData = serde_json::from_value(d).ok()?;
    if dispatch.kind != "emote_set.update" || dispatch.body.id.is_empty() {
        return None;
    }
    let mut deltas = Vec::new();
    for entry in dispatch.body.pushed {
        if entry.key == "emotes" {
            if let Some(active) = entry
                .value
                .and_then(|v| serde_json::from_value::<ActiveEmote>(v).ok())
            {
                if let Some(emote) = to_emote(active) {
                    deltas.push(EmoteSetDelta::Added(emote));
                }
            }
        }
    }
    for entry in dispatch.body.pulled {
        if entry.key == "emotes" {
            if let Some(old) = entry
                .old_value
                .and_then(|v| serde_json::from_value::<EmoteIdentity>(v).ok())
            {
                deltas.push(EmoteSetDelta::Removed { id: old.id });
            }
        }
    }
    for entry in dispatch.body.updated {
        if entry.key == "emotes" {
            if let Some(new_val) = entry
                .value
                .and_then(|v| serde_json::from_value::<EmoteIdentity>(v).ok())
            {
                if let Some(new_name) = new_val.name.filter(|n| !n.is_empty()) {
                    deltas.push(EmoteSetDelta::Renamed {
                        id: new_val.id,
                        new_name,
                    });
                }
            }
        }
    }
    Some((dispatch.body.id, deltas))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pushed_pulled_and_updated_dispatches() {
        let _g = crate::http::scale_test_guard();
        bks_core::set_preferred_scale(1);
        let d = serde_json::json!({
            "type": "emote_set.update",
            "body": {
                "id": "set_abc",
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
        let (set_id, deltas) = parse_dispatch(d).expect("valid dispatch");
        assert_eq!(set_id, "set_abc");
        assert_eq!(deltas.len(), 3);
        assert!(
            matches!(&deltas[0], EmoteSetDelta::Added(e) if e.name == "catJam" && e.id == "e1")
        );
        assert!(matches!(&deltas[1], EmoteSetDelta::Removed { id } if id == "e2"));
        assert!(
            matches!(&deltas[2], EmoteSetDelta::Renamed { id, new_name } if id == "e3" && new_name == "After")
        );
    }
}
