//! Bounded background queues for 7TV cosmetics and shared-chat source metadata.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use bks_platform::{ChatEvent, CosmeticsEvent};

use super::runtime::runtime;
use crate::source_hub::EventSink as Sink;

// Smaller than the model's cosmetic retention budget, so it cannot suppress a
// returning author's lookup after the model has evicted their styling.
const MAX_SEEN_COSMETICS: usize = 1024;
const MAX_CONCURRENT_LOOKUPS: usize = 8;

/// Bounded, deduplicated cosmetic lookups that never block the chat reader.
pub(super) struct CosmeticsQueue {
    tx: tokio::sync::mpsc::Sender<(String, bks_core::Platform)>,
    seen: HashSet<String>,
    order: VecDeque<(Instant, String)>,
    task: tokio::task::JoinHandle<()>,
}

impl CosmeticsQueue {
    pub(super) fn new(sink: Sink) -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<(String, bks_core::Platform)>(1024);
        let task = runtime().spawn(async move {
            let mut jobs = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = sink.closed() => break,
                    Some(_) = jobs.join_next(), if !jobs.is_empty() => {},
                    request = rx.recv(), if jobs.len() < MAX_CONCURRENT_LOOKUPS => {
                        let Some((user_id, platform)) = request else { break };
                        let sink = sink.clone();
                        jobs.spawn(async move {
                            let cosmetics = bks_emotes::resolve_cosmetics(&user_id).await;
                            if !cosmetics.is_empty() {
                                let _ = sink
                                    .send(ChatEvent::Cosmetics(Box::new(CosmeticsEvent {
                                        platform,
                                        user_id,
                                        paint: cosmetics.paint,
                                        badge: cosmetics.badge,
                                    })))
                                    .await;
                            }
                        });
                    }
                }
            }
        });
        Self {
            tx,
            seen: Default::default(),
            order: Default::default(),
            task,
        }
    }

    pub(super) fn enqueue(&mut self, id: &str, platform: bks_core::Platform) {
        if !bks_emotes::paints_enabled() || id.is_empty() {
            return;
        }
        let now = Instant::now();
        while self
            .order
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) >= bks_emotes::COSMETICS_TTL)
        {
            let (_, id) = self.order.pop_front().unwrap();
            self.seen.remove(&id);
        }
        if self.seen.contains(id) {
            return;
        }
        // Never stall chat for optional cosmetics. A full queue leaves the user
        // eligible for another attempt the next time they speak.
        if self.tx.try_send((id.to_owned(), platform)).is_err() {
            return;
        }
        if self.order.len() == MAX_SEEN_COSMETICS {
            let (_, old) = self.order.pop_front().unwrap();
            self.seen.remove(&old);
        }
        self.seen.insert(id.to_owned());
        self.order.push_back((now, id.to_owned()));
    }
}

impl Drop for CosmeticsQueue {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Bounded background loads of shared-chat source channels (avatar + badge set),
/// capped to [`MAX_CONCURRENT_LOOKUPS`] concurrent tasks matching [`CosmeticsQueue`].
/// Relayed messages are forwarded immediately; when a source finishes loading
/// a `SourceResolved` tells the UI to re-render that channel's rows. The load
/// itself is shared process-wide, so tabs on the same session fetch it once.
pub(super) struct SourceQueue {
    tx: tokio::sync::mpsc::Sender<(bks_core::Platform, String)>,
    pending: Arc<Mutex<HashSet<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl SourceQueue {
    pub(super) fn new(sink: Sink) -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<(bks_core::Platform, String)>(256);
        let pending: Arc<Mutex<HashSet<String>>> = Default::default();
        let worker_pending = Arc::clone(&pending);
        let task = runtime().spawn(async move {
            let mut jobs = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = sink.closed() => break,
                    Some(_) = jobs.join_next(), if !jobs.is_empty() => {},
                    request = rx.recv(), if jobs.len() < MAX_CONCURRENT_LOOKUPS => {
                        let Some((platform, id)) = request else { break };
                        let sink = sink.clone();
                        let pending = Arc::clone(&worker_pending);
                        jobs.spawn(async move {
                            let loaded = bks_twitch::load_shared_source(&id).await;
                            pending
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&id);
                            if loaded {
                                let _ = sink
                                    .send(ChatEvent::SourceResolved {
                                        platform,
                                        source_id: id,
                                    })
                                    .await;
                            }
                        });
                    }
                }
            }
        });
        Self { tx, pending, task }
    }

    pub(super) fn enqueue(&mut self, msg: &bks_core::Message) {
        if let Some(source) = &msg.source {
            self.enqueue_id(msg.platform, &source.id);
        }
    }

    pub(super) fn enqueue_id(&mut self, platform: bks_core::Platform, source_id: &str) {
        if source_id.is_empty() || bks_twitch::shared_source(source_id).is_some() {
            return;
        }
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if !pending.insert(source_id.to_string()) {
            return;
        }
        if self.tx.try_send((platform, source_id.to_string())).is_err() {
            pending.remove(source_id);
        }
    }
}

impl Drop for SourceQueue {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bks_core::Platform;

    #[tokio::test]
    async fn full_queue_retries_and_recent_authors_are_bounded() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let mut queue = CosmeticsQueue {
            tx,
            seen: Default::default(),
            order: Default::default(),
            task: tokio::spawn(std::future::pending()),
        };
        queue.enqueue("first", Platform::Twitch);
        queue.enqueue("retry", Platform::Twitch);
        assert!(!queue.seen.contains("retry"));
        assert_eq!(rx.try_recv().unwrap().0, "first");
        queue.enqueue("retry", Platform::Twitch);
        assert_eq!(rx.try_recv().unwrap().0, "retry");
        queue.enqueue("retry", Platform::Twitch);
        assert!(rx.try_recv().is_err());

        for ix in 0..MAX_SEEN_COSMETICS {
            queue.enqueue(&format!("user-{ix}"), Platform::Twitch);
            rx.try_recv().unwrap();
        }
        assert_eq!(queue.seen.len(), MAX_SEEN_COSMETICS);
        assert_eq!(queue.order.len(), MAX_SEEN_COSMETICS);
        queue.enqueue("first", Platform::Twitch);
        assert_eq!(rx.try_recv().unwrap().0, "first");

        for (at, _) in &mut queue.order {
            *at -= bks_emotes::COSMETICS_TTL;
        }
        queue.enqueue("first", Platform::Twitch);
        assert_eq!(rx.try_recv().unwrap().0, "first");
        assert_eq!(queue.seen.len(), 1);
    }

    #[tokio::test]
    async fn source_queue_deduplicates_and_retries_when_full() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let pending = Arc::new(Mutex::new(HashSet::new()));
        let mut queue = SourceQueue {
            tx,
            pending: Arc::clone(&pending),
            task: tokio::spawn(std::future::pending()),
        };

        queue.enqueue_id(Platform::Twitch, "src-1");
        // Duplicate while still pending is ignored.
        queue.enqueue_id(Platform::Twitch, "src-1");
        // Queue is full (cap 1): src-2 is dropped without getting stuck in `pending`.
        queue.enqueue_id(Platform::Twitch, "src-2");
        assert!(!pending.lock().unwrap().contains("src-2"));

        assert_eq!(rx.try_recv().unwrap(), (Platform::Twitch, "src-1".into()));
        // Now src-2 succeeds on retry.
        queue.enqueue_id(Platform::Twitch, "src-2");
        assert_eq!(rx.try_recv().unwrap(), (Platform::Twitch, "src-2".into()));
    }
}
