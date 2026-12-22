//! Bounded fanout and join replay for one processed platform/channel stream.
//!
//! Publishing never waits for a UI consumer. A lagging feed gets an explicit
//! warning and a fresh snapshot, while other feeds continue receiving events.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use bks_platform::ChatEvent;
use tokio::sync::{Notify, broadcast};

const HISTORY_CAPACITY: usize = 1000;
const STATE_CAPACITY: usize = 4096;
const BROADCAST_CAPACITY: usize = 2048;

#[derive(Clone, Debug)]
pub(crate) struct DeliveredEvent {
    pub event: Arc<ChatEvent>,
    pub historical: bool,
}

impl DeliveredEvent {
    pub(crate) fn live(event: ChatEvent) -> Self {
        Self {
            event: Arc::new(event),
            historical: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn historical(event: ChatEvent) -> Self {
        Self {
            event: Arc::new(event),
            historical: true,
        }
    }
}

#[derive(Default)]
pub(crate) struct CloseSignal {
    closed: AtomicBool,
    notify: Notify,
}

impl CloseSignal {
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(crate) async fn closed(&self) {
        loop {
            let notified = self.notify.notified();
            if self.is_closed() {
                return;
            }
            notified.await;
        }
    }
}

#[derive(Clone)]
pub(crate) enum EventSink {
    Hub {
        hub: Arc<SourceHub>,
        signal: Arc<CloseSignal>,
    },
    Channel(smol::channel::Sender<DeliveredEvent>),
}

impl From<smol::channel::Sender<DeliveredEvent>> for EventSink {
    fn from(tx: smol::channel::Sender<DeliveredEvent>) -> Self {
        Self::Channel(tx)
    }
}

impl EventSink {
    pub(crate) fn is_closed(&self) -> bool {
        match self {
            Self::Hub { signal, .. } => signal.is_closed(),
            Self::Channel(tx) => tx.is_closed(),
        }
    }

    pub(crate) async fn closed(&self) {
        match self {
            Self::Hub { signal, .. } => signal.closed().await,
            Self::Channel(tx) => tx.closed().await,
        }
    }

    pub(crate) async fn send(&self, event: ChatEvent) -> Result<(), ()> {
        match self {
            Self::Hub { hub, signal } => {
                if signal.is_closed() {
                    Err(())
                } else if matches!(event, ChatEvent::LiveRefresh { .. }) {
                    hub.notify_live_refresh();
                    Ok(())
                } else {
                    hub.publish(event);
                    Ok(())
                }
            }
            Self::Channel(tx) => tx.send(DeliveredEvent::live(event)).await.map_err(|_| ()),
        }
    }

    pub(crate) fn try_send(
        &self,
        event: ChatEvent,
    ) -> Result<(), smol::channel::TrySendError<DeliveredEvent>> {
        match self {
            Self::Hub { hub, signal } => {
                if signal.is_closed() {
                    Err(smol::channel::TrySendError::Closed(DeliveredEvent::live(
                        event,
                    )))
                } else if matches!(event, ChatEvent::LiveRefresh { .. }) {
                    hub.notify_live_refresh();
                    Ok(())
                } else {
                    hub.publish(event);
                    Ok(())
                }
            }
            Self::Channel(tx) => tx.try_send(DeliveredEvent::live(event)),
        }
    }

    pub(crate) async fn send_delivered(&self, delivered: DeliveredEvent) -> Result<(), ()> {
        match self {
            Self::Hub { hub, signal } => {
                if signal.is_closed() {
                    Err(())
                } else {
                    hub.publish_arc(delivered.event);
                    Ok(())
                }
            }
            Self::Channel(tx) => tx.send(delivered).await.map_err(|_| ()),
        }
    }
}

#[derive(Clone)]
pub(crate) struct SourceEvent {
    pub sequence: u64,
    pub event: Arc<ChatEvent>,
}

pub(crate) struct Subscription {
    pub seed: Vec<SourceEvent>,
    pub through: u64,
    pub events: broadcast::Receiver<SourceEvent>,
}

#[derive(Hash, PartialEq, Eq)]
enum StateKey {
    Channel,
    Emotes,
    Live,
    Viewers,
    Modes,
    ModStatus,
    ModFeed,
    Pin,
    Activity(bks_core::Platform, bks_platform::ActivitySlot),
    Cosmetics(String),
    Deleted(String),
    Cleared(Option<String>),
    Suspicious(String),
    AutoModResolved(String),
}

impl StateKey {
    fn persistent(&self) -> bool {
        matches!(
            self,
            Self::Channel
                | Self::Emotes
                | Self::Live
                | Self::Viewers
                | Self::Modes
                | Self::ModStatus
                | Self::ModFeed
                | Self::Pin
                | Self::Activity(_, _)
        )
    }
}

struct Inner {
    sequence: u64,
    history: VecDeque<SourceEvent>,
    state: HashMap<StateKey, SourceEvent>,
    events: broadcast::Sender<SourceEvent>,
}

pub(crate) struct SourceHub {
    inner: Mutex<Inner>,
    live_refresh: Notify,
}

impl SourceHub {
    pub fn new() -> Self {
        Self::with_capacity(BROADCAST_CAPACITY)
    }

    fn with_capacity(capacity: usize) -> Self {
        let (events, _) = broadcast::channel(capacity);
        Self {
            inner: Mutex::new(Inner {
                sequence: 0,
                history: VecDeque::new(),
                state: HashMap::new(),
                events,
            }),
            live_refresh: Notify::new(),
        }
    }

    pub(crate) fn notify_live_refresh(&self) {
        self.live_refresh.notify_one();
    }

    pub(crate) async fn wait_live_refresh(&self) {
        self.live_refresh.notified().await;
    }

    pub fn publish(&self, mut event: ChatEvent) {
        // Kick's untimestamped clears mean "now". Capture that instant once so
        // replay cannot apply an old timeout to later messages from that user.
        if let ChatEvent::ClearChat { timestamp, .. } = &mut event {
            timestamp.get_or_insert_with(chrono::Utc::now);
        }
        self.publish_arc(Arc::new(event));
    }

    pub fn publish_arc(&self, event: Arc<ChatEvent>) {
        let key = match event.as_ref() {
            ChatEvent::Channel(_) => Some(StateKey::Channel),
            ChatEvent::Emotes { .. } => Some(StateKey::Emotes),
            ChatEvent::Live(_) => Some(StateKey::Live),
            ChatEvent::Viewers { .. } => Some(StateKey::Viewers),
            ChatEvent::ChatModes { .. } => Some(StateKey::Modes),
            ChatEvent::ModStatus { .. } => Some(StateKey::ModStatus),
            ChatEvent::ModFeed { .. } => Some(StateKey::ModFeed),
            ChatEvent::PinMessage { .. } | ChatEvent::UnpinMessage { .. } => Some(StateKey::Pin),
            ChatEvent::Activity(ev) => Some(StateKey::Activity(ev.platform, ev.slot)),
            ChatEvent::Cosmetics(c) => Some(StateKey::Cosmetics(c.user_id.clone())),
            ChatEvent::DeleteMessage { message_id, .. } => {
                Some(StateKey::Deleted(message_id.clone()))
            }
            ChatEvent::ClearChat { user, .. } => Some(StateKey::Cleared(user.clone())),
            ChatEvent::Suspicious { message, .. } => Some(StateKey::Suspicious(message.id.clone())),
            ChatEvent::AutoModResolved { message_id, .. } => {
                Some(StateKey::AutoModResolved(message_id.clone()))
            }
            _ => None,
        };
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let event_arc = if let ChatEvent::Activity(ev) = event.as_ref()
            && ev.slot == bks_platform::ActivitySlot::SharedChat
            && let Some(bks_platform::StreamActivity::SharedChat(sc)) = &ev.activity
            && let Some(prev_src) = inner.state.get(&StateKey::Activity(ev.platform, ev.slot))
            && let ChatEvent::Activity(prev_ev) = prev_src.event.as_ref()
            && let Some(bks_platform::StreamActivity::SharedChat(prev_sc)) = &prev_ev.activity
        {
            let mut merged = sc.clone();
            for p in &mut merged.participants {
                if p.avatar_url.is_none()
                    && let Some(old) = prev_sc
                        .participants
                        .iter()
                        .find(|o| o.broadcaster_id == p.broadcaster_id)
                {
                    p.avatar_url = old.avatar_url.clone();
                }
            }
            Arc::new(ChatEvent::Activity(Box::new(
                bks_platform::ActivityUpdate {
                    platform: ev.platform,
                    slot: ev.slot,
                    activity: Some(bks_platform::StreamActivity::SharedChat(merged)),
                },
            )))
        } else {
            event
        };
        inner.sequence += 1;
        let event = SourceEvent {
            sequence: inner.sequence,
            event: event_arc,
        };
        if let Some(key) = key {
            inner.state.insert(key, event.clone());
            if inner.state.len() > STATE_CAPACITY {
                // Most events never reach this path: prune in batches so a busy
                // channel does not scan its whole cosmetics/deletion cache per line.
                let mut stale: Vec<_> = inner
                    .state
                    .iter()
                    .filter(|(key, _)| !key.persistent())
                    .map(|(_, value)| value.sequence)
                    .collect();
                stale.sort_unstable();
                let through = stale[STATE_CAPACITY / 4 - 1];
                inner
                    .state
                    .retain(|key, value| key.persistent() || value.sequence > through);
            }
        } else if !matches!(
            &*event.event,
            ChatEvent::System(_)
                | ChatEvent::Notice(_)
                | ChatEvent::PlatformNotice { .. }
                | ChatEvent::RedemptionsChanged { .. }
        ) {
            // Routine notices have no historical flag and would create false
            // unread activity on join. Source errors remain visible in replay:
            // a failed connection must still explain itself to a later feed.
            inner.history.push_back(event.clone());
            while inner.history.len() > HISTORY_CAPACITY {
                inner.history.pop_front();
            }
        }
        let _ = inner.events.send(event);
    }

    /// The snapshot and live subscription are captured under the publish lock:
    /// an event is either in the seed or the receiver, never lost between them.
    /// On lag, only unseen rows and state changes replay.
    pub fn subscribe(&self, after: u64) -> Subscription {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut seed: Vec<_> = inner
            .state
            .values()
            .filter(|event| event.sequence > after)
            .cloned()
            .chain(
                inner
                    .history
                    .iter()
                    .filter(|event| event.sequence > after)
                    .cloned(),
            )
            .collect();
        seed.sort_unstable_by_key(|event| event.sequence);
        Subscription {
            seed,
            through: inner.sequence,
            events: inner.events.subscribe(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bks_core::{Author, Message, Platform};

    fn message(text: &str) -> ChatEvent {
        ChatEvent::Message(Arc::new(Message {
            id: text.into(),
            platform: Platform::Twitch,
            channel: "fixture".into(),
            timestamp: chrono::Utc::now(),
            author: Author::default(),
            raw_text: text.into(),
            elements: vec![],
            reply: None,
            first_message: false,
            highlighted: false,
            historical: false,
            is_action: false,
            returning_chatter: false,
            effect: None,
            reward_id: None,
            source: None,
        }))
    }

    #[test]
    fn a_late_join_receives_current_state_and_backlog_then_live_events() {
        let hub = SourceHub::new();
        hub.publish(ChatEvent::Viewers {
            platform: Platform::Kick,
            count: Some(1),
        });
        hub.publish(message("backlog"));
        hub.publish(ChatEvent::Viewers {
            platform: Platform::Kick,
            count: Some(2),
        });
        let mut joined = hub.subscribe(0);
        assert_eq!(joined.seed.len(), 2);
        assert!(
            matches!(&*joined.seed[0].event, ChatEvent::Message(message) if message.raw_text == "backlog")
        );
        assert!(matches!(
            &*joined.seed[1].event,
            ChatEvent::Viewers { count: Some(2), .. }
        ));
        hub.publish(message("live"));
        assert_eq!(
            joined.events.try_recv().unwrap().sequence,
            joined.through + 1
        );
    }

    #[test]
    fn slow_subscribers_do_not_block_fast_ones_and_recover_unseen_moderation() {
        let hub = SourceHub::with_capacity(2);
        let mut slow = hub.subscribe(0);
        let mut fast = hub.subscribe(0);
        hub.publish(message("already seen"));
        let seen = slow.events.try_recv().unwrap().sequence;
        fast.events.try_recv().unwrap();
        for index in 0..10 {
            hub.publish(ChatEvent::DeleteMessage {
                platform: Platform::Twitch,
                message_id: index.to_string(),
            });
            assert!(fast.events.try_recv().is_ok());
        }
        assert!(matches!(
            slow.events.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));
        let recovered = hub.subscribe(seen);
        assert_eq!(recovered.seed.len(), 10);
        assert!(
            recovered
                .seed
                .iter()
                .all(|event| matches!(&*event.event, ChatEvent::DeleteMessage { .. }))
        );
    }

    #[test]
    fn replay_is_bounded_but_preserves_infrequent_channel_state() {
        let hub = SourceHub::new();
        hub.publish(ChatEvent::Emotes {
            platform: Platform::Kick,
            emotes: Arc::from([]),
        });
        for index in 0..STATE_CAPACITY + 20 {
            hub.publish(message(&index.to_string()));
            hub.publish(ChatEvent::DeleteMessage {
                platform: Platform::Kick,
                message_id: index.to_string(),
            });
        }
        let replay = hub.subscribe(0);
        assert!(replay.seed.len() <= HISTORY_CAPACITY + STATE_CAPACITY);
        assert!(
            replay
                .seed
                .iter()
                .any(|event| matches!(&*event.event, ChatEvent::Emotes { .. }))
        );
    }

    #[test]
    fn replayed_clear_keeps_its_original_time_for_shared_replay() {
        let hub = SourceHub::new();
        hub.publish(ChatEvent::ClearChat {
            platform: Platform::Kick,
            user: Some("user".into()),
            historical: false,
            timestamp: None,
        });
        let replay = hub.subscribe(0);
        let original = &replay.seed[0].event;
        assert!(matches!(
            &**original,
            ChatEvent::ClearChat {
                timestamp: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn recovery_replays_latest_state_without_repeating_already_delivered_rows() {
        let hub = SourceHub::new();
        hub.publish(message("already delivered"));
        hub.publish(ChatEvent::ModStatus {
            platform: Platform::Twitch,
            is_mod: true,
            is_broadcaster: true,
        });
        let delivered = hub.subscribe(0).through;
        hub.publish(ChatEvent::ModStatus {
            platform: Platform::Twitch,
            is_mod: false,
            is_broadcaster: false,
        });
        hub.publish(ChatEvent::UnpinMessage {
            platform: Platform::Twitch,
        });
        hub.publish(message("unseen"));
        let recovery = hub.subscribe(delivered);
        assert_eq!(recovery.seed.len(), 3);
        assert!(matches!(
            &*recovery.seed[0].event,
            ChatEvent::ModStatus {
                is_mod: false,
                is_broadcaster: false,
                ..
            }
        ));
        assert!(matches!(
            &*recovery.seed[1].event,
            ChatEvent::UnpinMessage { .. }
        ));
        assert!(
            matches!(&*recovery.seed[2].event, ChatEvent::Message(message) if message.raw_text == "unseen")
        );
        assert!(hub.subscribe(recovery.through).seed.is_empty());
    }

    #[test]
    fn notices_are_live_only_but_source_failures_remain_visible_on_join() {
        let hub = SourceHub::new();
        let mut live = hub.subscribe(0);
        hub.publish(ChatEvent::Notice("routine moderation notice".into()));
        hub.publish(ChatEvent::Error("connection failed".into()));
        assert!(matches!(
            &*live.events.try_recv().unwrap().event,
            ChatEvent::Notice(_)
        ));
        assert!(matches!(
            &*live.events.try_recv().unwrap().event,
            ChatEvent::Error(_)
        ));
        let joined = hub.subscribe(0);
        assert_eq!(joined.seed.len(), 1);
        assert!(
            matches!(&*joined.seed[0].event, ChatEvent::Error(text) if text == "connection failed")
        );
    }

    #[tokio::test]
    async fn live_refresh_wakes_poller_without_broadcasting_a_row() {
        let hub = Arc::new(SourceHub::new());
        let signal = Arc::new(CloseSignal::default());
        let sink = EventSink::Hub {
            hub: Arc::clone(&hub),
            signal,
        };
        let mut sub = hub.subscribe(0);
        let waiter = tokio::spawn({
            let hub = Arc::clone(&hub);
            async move { hub.wait_live_refresh().await }
        });
        tokio::task::yield_now().await;
        sink.send(ChatEvent::LiveRefresh {
            platform: Platform::Twitch,
        })
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
        assert!(sub.events.try_recv().is_err());
        assert!(hub.subscribe(0).seed.is_empty());
    }

    #[test]
    fn shared_chat_preserves_participant_avatars_across_updates_and_replay() {
        let hub = SourceHub::new();
        let mut live = hub.subscribe(0);
        let mk = |avatar: Option<&str>| {
            ChatEvent::Activity(Box::new(bks_platform::ActivityUpdate {
                platform: Platform::Twitch,
                slot: bks_platform::ActivitySlot::SharedChat,
                activity: Some(bks_platform::StreamActivity::SharedChat(
                    bks_platform::SharedChatActivity {
                        session_id: "s1".into(),
                        host_broadcaster_id: "1".into(),
                        participants: vec![bks_platform::SharedChatParticipant {
                            broadcaster_id: "1".into(),
                            login: "host".into(),
                            display_name: "Host".into(),
                            avatar_url: avatar.map(str::to_string),
                            is_host: true,
                        }],
                    },
                )),
            }))
        };
        hub.publish(mk(Some("https://cdn.example/host.png")));
        let _ = live.events.try_recv().unwrap();
        // Follow-up EventSub update without avatars keeps the seeded avatar.
        hub.publish(mk(None));
        let updated = live.events.try_recv().unwrap();
        let check = |ev: &ChatEvent| {
            let ChatEvent::Activity(upd) = ev else {
                panic!("expected activity");
            };
            let Some(bks_platform::StreamActivity::SharedChat(sc)) = &upd.activity else {
                panic!("expected shared chat");
            };
            assert_eq!(
                sc.participants[0].avatar_url.as_deref(),
                Some("https://cdn.example/host.png")
            );
        };
        check(&updated.event);
        // Late joiner replay also receives the merged avatar.
        let joined = hub.subscribe(0);
        assert_eq!(joined.seed.len(), 1);
        check(&joined.seed[0].event);
    }
}
