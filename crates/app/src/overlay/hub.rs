//! Thread-safe fan-out hub bridging GPUI [`OverlaySink`]s to the tokio WS server.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, RwLock};

use tokio::sync::broadcast;

use super::wire::{WireFrame, WireStyle};

const BROADCAST_CAPACITY: usize = 256;

#[derive(Clone)]
struct HistoryEntry {
    platform: &'static str,
    id: String,
    login: Option<String>,
    ts: i64,
    frame: WireFrame,
}

impl HistoryEntry {
    fn from_frame(frame: WireFrame) -> Option<Self> {
        match &frame {
            WireFrame::Msg(m) => Some(Self {
                platform: m.p,
                id: m.id.clone(),
                login: Some(m.user.login.clone()),
                ts: m.ts,
                frame,
            }),
            WireFrame::Ev(e) => Some(Self {
                platform: e.p,
                id: e.id.clone(),
                login: e.msg.as_ref().map(|m| m.user.login.clone()),
                ts: e.ts,
                frame,
            }),
            _ => None,
        }
    }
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
            let batch = {
                let mut st = ch.state.lock().unwrap_or_else(|e| e.into_inner());
                st.style_json = style_json;
                st.max_messages = max_messages.max(1);
                if reset {
                    st.history.clear();
                    encode_batch(&[WireFrame::Reset, style_frame])
                } else {
                    while st.history.len() > st.max_messages {
                        st.history.pop_front();
                    }
                    encode_batch(&[style_frame])
                }
            };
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

        let payload = {
            let mut st = ch.state.lock().unwrap_or_else(|e| e.into_inner());
            for frame in &frames {
                match frame {
                    WireFrame::Msg(_) | WireFrame::Ev(_) => {
                        if let Some(entry) = HistoryEntry::from_frame(frame.clone()) {
                            st.history.push_back(entry);
                            while st.history.len() > st.max_messages {
                                st.history.pop_front();
                            }
                        }
                    }
                    WireFrame::Upd(m) => {
                        if let Some(slot) = st
                            .history
                            .iter_mut()
                            .rev()
                            .find(|e| e.platform == m.p && e.id == m.id)
                        {
                            slot.frame = WireFrame::Msg(m.clone());
                        }
                    }
                    WireFrame::Del { p, id } => {
                        st.history.retain(|e| !(e.platform == *p && e.id == *id));
                    }
                    WireFrame::Ban { p, login, cutoff } => {
                        st.history.retain(|e| {
                            !(e.platform == *p
                                && e.login.as_deref() == Some(login.as_str())
                                && e.ts <= *cutoff)
                        });
                    }
                    WireFrame::Clear { p } => {
                        st.history.retain(|e| e.platform != *p);
                    }
                    WireFrame::Style(_) | WireFrame::Reset => {}
                }
            }
            encode_batch(&frames)
        };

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
        let st = ch.state.lock().unwrap_or_else(|e| e.into_inner());
        let rx = ch.tx.subscribe();
        let mut initial_frames = Vec::with_capacity(st.history.len());
        // Style frame is stored pre-serialized; deserialize-free emit: build array string directly.
        for entry in &st.history {
            if let Ok(item) = serde_json::to_string(&entry.frame) {
                initial_frames.push(item);
            }
        }
        let reset_json = prepend_reset.then(|| {
            serde_json::to_string(&WireFrame::Reset).expect("WireFrame::Reset serialization")
        });
        let extra = reset_json.as_ref().map_or(0, |r| r.len() + 1);
        let mut combined =
            String::with_capacity(2 + extra + st.style_json.len() + initial_frames.len() * 128);
        combined.push('[');
        if let Some(reset) = reset_json {
            combined.push_str(&reset);
            combined.push(',');
        }
        combined.push_str(&st.style_json);
        for item in initial_frames {
            combined.push(',');
            combined.push_str(&item);
        }
        combined.push(']');
        Some((Arc::from(combined), rx))
    }
}

fn encode_batch(frames: &[WireFrame]) -> Arc<str> {
    Arc::from(serde_json::to_string(frames).expect("WireFrame batch serialization cannot fail"))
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
