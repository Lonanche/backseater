//! Thread-safe fan-out hub bridging GPUI [`OverlaySink`]s to the tokio WS server.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use tokio::sync::broadcast;

use super::wire::{WireFrame, WireStyle};

const BROADCAST_CAPACITY: usize = 256;

fn reset_frame_json() -> &'static str {
    static JSON: OnceLock<String> = OnceLock::new();
    JSON.get_or_init(|| {
        serde_json::to_string(&WireFrame::Reset).expect("WireFrame::Reset serialization")
    })
}

#[derive(Clone)]
struct HistoryEntry {
    platform: &'static str,
    id: String,
    login: Option<String>,
    ts: i64,
    /// Pre-serialized JSON for this `WireFrame::Msg` or `WireFrame::Ev` so
    /// `subscribe()`/`subscribe_resync()` never re-serialize history entries.
    json: Arc<str>,
}

impl HistoryEntry {
    fn from_frame(frame: WireFrame, json: Arc<str>) -> Option<Self> {
        match frame {
            WireFrame::Msg(m) => Some(Self {
                platform: m.p,
                id: m.id,
                login: Some(m.user.login),
                ts: m.ts,
                json,
            }),
            WireFrame::Ev(e) => Some(Self {
                platform: e.p,
                id: e.id,
                login: e.msg.map(|m| m.user.login),
                ts: e.ts,
                json,
            }),
            _ => None,
        }
    }
}

enum HistoryOp {
    Push(HistoryEntry),
    Update {
        platform: &'static str,
        id: String,
        json: Arc<str>,
    },
    Del {
        platform: &'static str,
        id: String,
    },
    Ban {
        platform: &'static str,
        login: String,
        cutoff: i64,
    },
    Clear {
        platform: &'static str,
    },
}

struct ChannelState {
    style_json: Arc<str>,
    max_messages: usize,
    history: VecDeque<HistoryEntry>,
}

struct OverlayChannel {
    tx: broadcast::Sender<Arc<str>>,
    state: Mutex<ChannelState>,
}

/// Registry of active overlays keyed by `slug`.
#[derive(Default)]
pub struct OverlayHub {
    channels: RwLock<HashMap<String, Arc<OverlayChannel>>>,
}

impl OverlayHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates or updates an overlay channel's style/cap and optionally clears history (`reset`).
    pub fn upsert(&self, slug: &str, style: &WireStyle, max_messages: usize, reset: bool) {
        let style_frame = WireFrame::Style(style.clone());
        let style_json: Arc<str> = Arc::from(
            serde_json::to_string(&style_frame).expect("WireStyle serialization cannot fail"),
        );

        let existing = {
            let channels = self.channels.read().unwrap_or_else(|e| e.into_inner());
            channels.get(slug).cloned()
        };

        if let Some(ch) = existing {
            // Build the broadcast batch before acquiring `ch.state` so no
            // serialization or formatting happens while holding the mutex.
            let batch: Arc<str> = if reset {
                let reset_json = reset_frame_json();
                let mut s = String::with_capacity(reset_json.len() + style_json.len() + 3);
                s.push('[');
                s.push_str(reset_json);
                s.push(',');
                s.push_str(&style_json);
                s.push(']');
                Arc::from(s)
            } else {
                let mut s = String::with_capacity(style_json.len() + 2);
                s.push('[');
                s.push_str(&style_json);
                s.push(']');
                Arc::from(s)
            };
            {
                let mut st = ch.state.lock().unwrap_or_else(|e| e.into_inner());
                st.style_json = style_json;
                st.max_messages = max_messages.max(1);
                if reset {
                    st.history.clear();
                } else {
                    while st.history.len() > st.max_messages {
                        st.history.pop_front();
                    }
                }
            }
            let _ = ch.tx.send(batch);
            return;
        }

        let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        let ch = Arc::new(OverlayChannel {
            tx,
            state: Mutex::new(ChannelState {
                style_json,
                max_messages: max_messages.max(1),
                history: VecDeque::new(),
            }),
        });
        let mut channels = self.channels.write().unwrap_or_else(|e| e.into_inner());
        channels.insert(slug.to_string(), ch);
    }

    /// Unregisters an overlay slug (when disabled or its tab is closed).
    pub fn remove(&self, slug: &str) {
        let mut channels = self.channels.write().unwrap_or_else(|e| e.into_inner());
        channels.remove(slug);
    }

    /// Returns whether `slug` is currently active.
    pub fn has_slug(&self, slug: &str) -> bool {
        let channels = self.channels.read().unwrap_or_else(|e| e.into_inner());
        channels.contains_key(slug)
    }

    /// Records a batch of frames in the channel's history ring and broadcasts them
    /// as a single JSON array `Arc<str>` to all connected WebSocket clients.
    pub fn publish_batch(&self, slug: &str, frames: Vec<WireFrame>) {
        if frames.is_empty() {
            return;
        }
        let ch = {
            let channels = self.channels.read().unwrap_or_else(|e| e.into_inner());
            channels.get(slug).cloned()
        };
        let Some(ch) = ch else {
            return;
        };

        // Serialize all frames and build history ops *before* locking `ch.state`
        // so mutex hold time is purely in-memory VecDeque updates.
        let mut ops = Vec::with_capacity(frames.len());
        let mut batch_json = String::with_capacity(2 + frames.len() * 128);
        batch_json.push('[');
        for (ix, frame) in frames.into_iter().enumerate() {
            if ix > 0 {
                batch_json.push(',');
            }
            let serialized =
                serde_json::to_string(&frame).expect("WireFrame serialization cannot fail");
            batch_json.push_str(&serialized);
            match frame {
                WireFrame::Msg(_) | WireFrame::Ev(_) => {
                    let json: Arc<str> = Arc::from(serialized);
                    if let Some(entry) = HistoryEntry::from_frame(frame, json) {
                        ops.push(HistoryOp::Push(entry));
                    }
                }
                WireFrame::Upd(m) => {
                    let platform = m.p;
                    let id = m.id.clone();
                    let as_msg = WireFrame::Msg(m);
                    let json: Arc<str> = Arc::from(
                        serde_json::to_string(&as_msg)
                            .expect("WireFrame::Msg serialization cannot fail"),
                    );
                    ops.push(HistoryOp::Update { platform, id, json });
                }
                WireFrame::Del { p, id } => ops.push(HistoryOp::Del { platform: p, id }),
                WireFrame::Ban { p, login, cutoff } => ops.push(HistoryOp::Ban {
                    platform: p,
                    login,
                    cutoff,
                }),
                WireFrame::Clear { p } => ops.push(HistoryOp::Clear { platform: p }),
                WireFrame::Style(_) | WireFrame::Reset => {}
            }
        }
        batch_json.push(']');
        let payload: Arc<str> = Arc::from(batch_json);

        {
            let mut st = ch.state.lock().unwrap_or_else(|e| e.into_inner());
            for op in ops {
                match op {
                    HistoryOp::Push(entry) => {
                        st.history.push_back(entry);
                        while st.history.len() > st.max_messages {
                            st.history.pop_front();
                        }
                    }
                    HistoryOp::Update { platform, id, json } => {
                        if let Some(slot) = st
                            .history
                            .iter_mut()
                            .rev()
                            .find(|e| e.platform == platform && e.id == id)
                        {
                            slot.json = json;
                        }
                    }
                    HistoryOp::Del { platform, id } => {
                        st.history
                            .retain(|e| !(e.platform == platform && e.id == id));
                    }
                    HistoryOp::Ban {
                        platform,
                        login,
                        cutoff,
                    } => {
                        st.history.retain(|e| {
                            !(e.platform == platform
                                && e.login.as_deref() == Some(login.as_str())
                                && e.ts <= cutoff)
                        });
                    }
                    HistoryOp::Clear { platform } => {
                        st.history.retain(|e| e.platform != platform);
                    }
                }
            }
        }

        let _ = ch.tx.send(payload);
    }

    /// Subscribes a newly connected WebSocket client, returning the initial
    /// `[style, ...history]` JSON payload (if any) and the live broadcast receiver.
    pub fn subscribe(&self, slug: &str) -> Option<(Arc<str>, broadcast::Receiver<Arc<str>>)> {
        self.subscribe_with_reset(slug, false)
    }

    /// Re-subscribes a lagged WebSocket client, returning a full
    /// `[reset, style, ...history]` resync snapshot and a fresh broadcast receiver.
    pub fn subscribe_resync(
        &self,
        slug: &str,
    ) -> Option<(Arc<str>, broadcast::Receiver<Arc<str>>)> {
        self.subscribe_with_reset(slug, true)
    }

    fn subscribe_with_reset(
        &self,
        slug: &str,
        prepend_reset: bool,
    ) -> Option<(Arc<str>, broadcast::Receiver<Arc<str>>)> {
        let ch = {
            let channels = self.channels.read().unwrap_or_else(|e| e.into_inner());
            channels.get(slug).cloned()
        }?;
        let (style_json, history_jsons, rx) = {
            let st = ch.state.lock().unwrap_or_else(|e| e.into_inner());
            let rx = ch.tx.subscribe();
            let style_json = Arc::clone(&st.style_json);
            let history_jsons: Vec<Arc<str>> =
                st.history.iter().map(|e| Arc::clone(&e.json)).collect();
            (style_json, history_jsons, rx)
        };
        // Assemble the JSON array outside the mutex from pre-serialized frames.
        let reset_json = prepend_reset.then(reset_frame_json);
        let total_len = 2
            + reset_json.map_or(0, |r| r.len() + 1)
            + style_json.len()
            + history_jsons.iter().map(|s| s.len() + 1).sum::<usize>();
        let mut combined = String::with_capacity(total_len);
        combined.push('[');
        if let Some(reset) = reset_json {
            combined.push_str(reset);
            combined.push(',');
        }
        combined.push_str(&style_json);
        for item in &history_jsons {
            combined.push(',');
            combined.push_str(item);
        }
        combined.push(']');
        Some((Arc::from(combined), rx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::wire::{WireMsg, WireUser};
    use crate::tabs::OverlayConfig;

    fn sample_msg(p: &'static str, id: &str, login: &str, ts: i64, text: &str) -> WireFrame {
        WireFrame::Msg(WireMsg {
            id: id.into(),
            p,
            p_icon: None,
            ts,
            user: WireUser {
                n: login.into(),
                login: login.into(),
                c: "#ffffff".into(),
                paint_grad: None,
            },
            badges: Vec::new(),
            parts: vec![crate::overlay::wire::WirePart::T {
                v: text.into(),
                c: None,
            }],
            kind: None,
            reply: None,
        })
    }

    #[test]
    fn caps_history_prunes_deletes_bans_clears_and_updates_in_place() {
        let hub = OverlayHub::new();
        let style = WireStyle::from(&OverlayConfig::default());
        hub.upsert("slug1", &style, 3, false);

        hub.publish_batch(
            "slug1",
            vec![
                sample_msg("twitch", "1", "alice", 100, "one"),
                sample_msg("twitch", "2", "bob", 200, "two"),
                sample_msg("twitch", "3", "bob", 300, "three"),
                sample_msg("kick", "4", "carol", 400, "four"),
            ],
        );

        // Capped to 3 (id "1" evicted).
        let (init, _) = hub.subscribe("slug1").unwrap();
        assert!(!init.contains("\"one\""));
        assert!(init.contains("\"two\""));
        assert!(init.contains("\"four\""));

        // Update in place + delete + ban with cutoff.
        let WireFrame::Msg(mut updated) = sample_msg("kick", "4", "carol", 400, "four-edited")
        else {
            unreachable!()
        };
        updated.id = "4".into();
        hub.publish_batch(
            "slug1",
            vec![
                WireFrame::Upd(updated),
                WireFrame::Del {
                    p: "twitch",
                    id: "2".into(),
                },
                WireFrame::Ban {
                    p: "twitch",
                    login: "bob".into(),
                    cutoff: 300,
                },
            ],
        );

        let (init2, _) = hub.subscribe("slug1").unwrap();
        assert!(!init2.contains("\"two\""));
        assert!(!init2.contains("\"three\""));
        assert!(init2.contains("\"four-edited\""));

        // Reset clears history.
        hub.upsert("slug1", &style, 3, true);
        let (init3, _) = hub.subscribe("slug1").unwrap();
        assert!(!init3.contains("\"four-edited\""));
    }

    #[test]
    fn subscribe_resync_prepends_reset_before_style_and_history() {
        let hub = OverlayHub::new();
        let style = WireStyle::from(&OverlayConfig::default());
        hub.upsert("slug1", &style, 5, false);
        hub.publish_batch(
            "slug1",
            vec![sample_msg("twitch", "10", "alice", 100, "hi")],
        );

        let (payload, _) = hub.subscribe_resync("slug1").unwrap();
        let frames: Vec<serde_json::Value> = serde_json::from_str(&payload).unwrap();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0]["t"], "reset");
        assert_eq!(frames[1]["t"], "style");
        assert_eq!(frames[2]["t"], "msg");
        assert_eq!(frames[2]["id"], "10");
    }
}
