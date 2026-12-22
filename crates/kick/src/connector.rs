//! Anonymous Kick chat connector.
//!
//! We resolve the channel's chatroom id via the REST API ([`crate::api`]), ask
//! Kick which realtime transport carries its chat (Centrifugo since October
//! 2026 via [`crate::feed_manager`], Pusher before via [`crate::pusher`]),
//! subscribe to `chatrooms.{id}.v2` and its sibling channels, and hand incoming
//! frames to [`crate::events::EventState`] to translate into [`ChatEvent`]s.

use std::collections::VecDeque;
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use bks_core::Platform;
use bks_platform::transport::{
    DEFAULT_HEALTHY_THRESHOLD, ErrorReport, OutageTracker, ReconnectPolicy, until_closed,
};
use bks_platform::{ChannelMeta, ChatEvent, ChatSink, ChatSource, ChatStream};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use crate::api::{self, Realtime};
use crate::events::EventState;
use crate::feed_manager::ControlState;
use crate::pusher::{self, PusherFrame};

/// Anonymous Kick connector. Each `join` resolves the channel and runs its own
/// realtime socket (or registers on a multiplexed Centrifugo shard); events
/// cross to the UI only through the returned stream. Channel resolution +
/// history hit Kick's Cloudflare-fronted endpoints directly via the emulated
/// client (see [`crate::api`]) — no broker needed for reads.
#[derive(Default)]
pub struct KickSource;

impl KickSource {
    pub fn new() -> Self {
        Self
    }
}

/// Kick's servers reset healthy sockets now and then (kick.com reconnects
/// silently too), and reconnects gap-fill from history, so a drop after a
/// healthy connection is logged silently while the first unhealthy failure is
/// shown once per outage.
fn kick_reconnect_policy() -> ReconnectPolicy {
    ReconnectPolicy::new(DEFAULT_HEALTHY_THRESHOLD).with_silent_after_healthy(true)
}

#[async_trait]
impl ChatSource for KickSource {
    async fn join(&self, channel: &str) -> anyhow::Result<ChatStream> {
        let channel = api::slugify(channel);
        let (tx, rx) = bks_platform::chat_channel();

        // A failed connection (network drop, server hiccup) is retried with
        // capped exponential backoff instead of leaving the tab dead. The task
        // ends when the UI drops the receiver. The first attempt fetches the
        // full history backlog; reconnects gap-fill just the disconnect window
        // (bounded by `last_seen`, parsed as live — see `run_client`).
        tokio::spawn(async move {
            let connection = async {
                let mut outage = OutageTracker::new(kick_reconnect_policy());
                let mut first_attempt = true;
                // When the last chat message arrived — the `after` bound for a
                // reconnect's gap-fill (everything since was missed).
                let mut last_seen = chrono::Utc::now();
                loop {
                    let started = std::time::Instant::now();
                    let result = run_client(
                        channel.clone(),
                        tx.clone(),
                        &mut first_attempt,
                        &mut last_seen,
                    )
                    .await;
                    if tx.is_closed() {
                        break; // tab gone — no retry
                    }
                    let held = started.elapsed();
                    let decision = outage.on_disconnect(held, result.is_err());
                    match (result, decision.report) {
                        (Err(err), ErrorReport::ShowUser) => {
                            let _ = tx
                                .send(ChatEvent::Error(format!(
                                    "kick error: {err:#} — reconnecting in {}s",
                                    decision.delay.as_secs()
                                )))
                                .await;
                        }
                        (Err(err), ErrorReport::LogOnly) => tracing::warn!(
                            "kick connection to {channel} ended after {}s: {err:#}; reconnecting",
                            held.as_secs()
                        ),
                        (Ok(()), _) => {
                            tracing::warn!("kick connection to {channel} closed; reconnecting")
                        }
                    }
                    tokio::time::sleep(decision.delay).await;
                }
            };
            let _ = until_closed(&tx, connection).await;
        });

        Ok(rx)
    }
}

enum Transport {
    Pusher {
        session: pusher::Session,
        pending: VecDeque<PusherFrame>,
    },
    Centrifugo {
        _reg: crate::feed_manager::FeedRegistration,
        ctrl_rx: watch::Receiver<ControlState>,
        frame_rx: mpsc::Receiver<PusherFrame>,
        last_reconnect_gen: u64,
        pending: VecDeque<PusherFrame>,
    },
}

async fn emit_channel_state(info: &api::ChannelInfo, tx: &ChatSink) {
    let _ = tx
        .send(ChatEvent::ChatModes {
            platform: Platform::Kick,
            modes: info.chat_modes,
        })
        .await;

    let _ = tx
        .send(ChatEvent::Live(Box::new(bks_platform::LiveEvent {
            platform: Platform::Kick,
            historical: false,
            live: info.is_live,
            title: info.livestream_title.clone(),
            game: info.livestream_category.clone(),
            started_at: info.livestream_started_at,
            last_stream: info.last_stream.clone(),
            link: None,
        })))
        .await;
}

/// Waits until the Centrifugo shard confirms the primary chatroom subscription,
/// preserving any frames that arrive ahead of the ack. Uses the dedicated
/// control channel so chat-frame backpressure can never drop or delay `Connected`.
async fn wait_for_centrifugo_connected(
    ctrl_rx: &mut watch::Receiver<ControlState>,
    frame_rx: &mut mpsc::Receiver<PusherFrame>,
    chatroom: &str,
) -> anyhow::Result<(VecDeque<PusherFrame>, u64)> {
    const MAX_PENDING: usize = 256;
    let mut pending = VecDeque::new();
    let check_state = |state: ControlState| -> anyhow::Result<Option<u64>> {
        if state.primary_unsubscribed {
            anyhow::bail!("Kick realtime unsubscribed {chatroom}");
        }
        if state.connected {
            return Ok(Some(state.reconnect_gen));
        }
        Ok(None)
    };

    if let Some(reconnect_gen) = check_state(*ctrl_rx.borrow_and_update())? {
        while pending.len() < MAX_PENDING {
            match frame_rx.try_recv() {
                Ok(frame) => pending.push_back(frame),
                Err(_) => break,
            }
        }
        return Ok((pending, reconnect_gen));
    }

    loop {
        tokio::select! {
            biased;
            res = ctrl_rx.changed() => {
                let state = *ctrl_rx.borrow_and_update();
                if let Some(reconnect_gen) = check_state(state)? {
                    while pending.len() < MAX_PENDING {
                        match frame_rx.try_recv() {
                            Ok(frame) => pending.push_back(frame),
                            Err(_) => break,
                        }
                    }
                    return Ok((pending, reconnect_gen));
                }
                if res.is_err() {
                    anyhow::bail!("Kick realtime closed before confirming {chatroom}");
                }
            }
            frame = frame_rx.recv() => match frame {
                Some(frame) => {
                    if pending.len() >= MAX_PENDING {
                        pending.pop_front();
                    }
                    pending.push_back(frame);
                }
                None => {
                    let state = *ctrl_rx.borrow_and_update();
                    let _ = check_state(state)?;
                    anyhow::bail!("Kick realtime closed before confirming {chatroom}");
                }
            }
        }
    }
}

fn spawn_reconnect_refresh(
    background_tasks: &mut JoinSet<()>,
    tx: &ChatSink,
    channel: &str,
    channel_id: u64,
    subscriber_badges: &[api::SubscriberBadge],
    last_seen: chrono::DateTime<chrono::Utc>,
) {
    let (tx, channel) = (tx.clone(), channel.to_string());
    let sub_badges = subscriber_badges.to_vec();
    let after = last_seen - chrono::Duration::seconds(30);
    background_tasks.spawn(async move {
        let (gap_res, info_res) = tokio::join!(
            crate::history::fetch_gap(&channel, channel_id, &sub_badges, after),
            api::fetch_channel_info(&channel),
        );
        match gap_res {
            Ok(events) => {
                for event in events {
                    if tx.send(event).await.is_err() {
                        return;
                    }
                }
            }
            Err(err) => {
                tracing::warn!("kick gap history fetch failed: {err:#}");
            }
        }
        match info_res {
            Ok(fresh) => emit_channel_state(&fresh, &tx).await,
            Err(err) => {
                tracing::debug!("kick channel state refresh failed: {err:#}");
            }
        }
    });
}

/// One connection attempt: resolve the channel, subscribe to its feed, pump
/// events until the socket dies (`Err`, retried by the caller) or closes/the
/// tab is gone (`Ok`). The first successful join (`first_attempt`) fetches the
/// full history backlog (faded, `historical`); reconnects instead gap-fill the
/// disconnect window from `last_seen`, parsed as live. `last_seen` is updated
/// as chat messages arrive so the caller can bound the next gap.
async fn run_client(
    channel: String,
    tx: ChatSink,
    first_attempt: &mut bool,
    last_seen: &mut chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<()> {
    let info = api::fetch_channel_info(&channel)
        .await
        .with_context(|| format!("resolving kick channel {channel}"))?;

    let chatroom = format!("chatrooms.{}.v2", info.chatroom_id);
    // Kick spreads its (undocumented) realtime feed across several channels with
    // *inconsistent* routing and naming: chat + bans + subs arrive on
    // `chatrooms.X.v2`, but other public events (gifts/hosts/kicks/rewards) land
    // on the legacy `chatroom_X` / `chatrooms.X` channels or the broadcaster's
    // `channel.X` / `channel_X` (kick.com's own bundle binds the same split). So
    // we subscribe to all of them; the server ignores or refuses any that don't
    // exist without affecting the rest.
    //
    // The broadcaster `channel.X` form is keyed by the v2 `chatroom.channel_id`
    // (== `info.channel_id`), NOT the `user_id` — confirmed live: `StreamerIsLive`
    // arrives on `channel.{channel_id}`. That event lands *only* there, so this id
    // must be right or live-status (now push-based, no poll) silently never fires.
    // We keep the `user_id` variants too, since other events were observed on them.
    let mut aliases = vec![
        format!("chatrooms.{}", info.chatroom_id),
        format!("chatroom_{}", info.chatroom_id),
        format!("channel.{}", info.channel_id),
        format!("channel_{}", info.channel_id),
    ];
    if info.user_id != info.channel_id {
        aliases.push(format!("channel.{}", info.user_id));
        aliases.push(format!("channel_{}", info.user_id));
    }
    let client_id = uuid::Uuid::new_v4().to_string();
    let mut transport = match api::fetch_realtime(info.channel_id, &client_id).await? {
        Realtime::Pusher { url } => {
            let (session, pending) = tokio::time::timeout(
                Duration::from_secs(20),
                pusher::Session::open(url, &chatroom, &aliases),
            )
            .await
            .context("Kick chat connection/subscription timed out")??;
            Transport::Pusher { session, pending }
        }
        Realtime::Centrifugo { url } => {
            let (ctrl_tx, mut ctrl_rx) = watch::channel(ControlState::default());
            let (frame_tx, mut frame_rx) = mpsc::channel(256);
            let reg =
                crate::feed_manager::register(url, chatroom.clone(), aliases, ctrl_tx, frame_tx);
            let (pending, last_reconnect_gen) = tokio::time::timeout(
                Duration::from_secs(20),
                wait_for_centrifugo_connected(&mut ctrl_rx, &mut frame_rx, &chatroom),
            )
            .await
            .context("Kick chat connection/subscription timed out")??;
            Transport::Centrifugo {
                _reg: reg,
                ctrl_rx,
                frame_rx,
                last_reconnect_gen,
                pending,
            }
        }
    };

    if *first_attempt {
        let _ = tx
            .send(ChatEvent::System(format!("connected to kick #{channel}")))
            .await;
        let _ = tx
            .send(ChatEvent::Channel(ChannelMeta {
                platform: Platform::Kick,
                id: info.user_id.to_string(),
                name: channel.clone(),
            }))
            .await;
    }

    // `ChatroomUpdatedEvent` only reports changes, so seed the modes and live
    // status active at join (and refresh them after Centrifugo reconnects).
    emit_channel_state(&info, &tx).await;

    // Session-scoped background tasks (initial history/gap-fill + Centrifugo
    // reconnect gap-fill/state-refresh). Dropping this `JoinSet` when
    // `run_client` exits cancels any in-flight tasks cleanly.
    let mut background_tasks: JoinSet<()> = JoinSet::new();

    // The pinned banner is seeded from the history payload's `pinned_message`
    // (Kick has no anonymous pin GET endpoint) — see `history::fetch_recent`. A pin
    // created/removed while connected arrives live as `PinnedMessageCreated/
    // DeletedEvent`.
    //
    // Kick's realtime feed sends no backlog, so fetch recent history (direct from
    // Kick) and replay it as faded messages — or, on a reconnect, gap-fill just
    // the disconnect window as *live* messages. Run it in its own task so the
    // round-trip doesn't delay the live read loop below — the UI sorts `historical`
    // messages ahead of live ones by timestamp, so order across the two is fine.
    // Started only after the live subscription is confirmed: a rejected socket
    // must not masquerade as live chat by repeatedly replaying history.
    {
        let (tx, channel) = (tx.clone(), channel.clone());
        let sub_badges = info.subscriber_badges.clone();
        let channel_id = info.channel_id;
        // Reconnect gap-fill bound: everything since the last seen message,
        // with a margin absorbing clock skew between Kick's message timestamps
        // and our receive clock (the store's row-key dedupe eats the overlap).
        let gap_after = (!*first_attempt).then(|| *last_seen - chrono::Duration::seconds(30));
        *first_attempt = false;
        background_tasks.spawn(async move {
            let events = match gap_after {
                None => crate::history::fetch_recent(&channel, channel_id, &sub_badges).await,
                Some(after) => {
                    crate::history::fetch_gap(&channel, channel_id, &sub_badges, after).await
                }
            };
            match events {
                Ok(events) => {
                    for event in events {
                        if tx.send(event).await.is_err() {
                            return; // UI dropped the stream.
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!("kick history fetch failed: {err:#}");
                }
            }
        });
    }

    let mut events = EventState::default();

    loop {
        // Reap finished background tasks so completed handles don't accumulate.
        while background_tasks.try_join_next().is_some() {}

        // The UI dropped the receiver (tab closed): only the chat-message send
        // would notice, so a quiet channel could hold the socket open for hours.
        if tx.is_closed() {
            break;
        }
        let envelope = match &mut transport {
            Transport::Pusher { session, pending } => match pending.pop_front() {
                Some(frame) => frame,
                None => match session.next_frame_until(events.gift_deadline()).await? {
                    pusher::NextEvent::Frame(frame) => frame,
                    pusher::NextEvent::Closed => break,
                    pusher::NextEvent::Timeout => {
                        events.flush_stale_gifts(&tx).await;
                        continue;
                    }
                },
            },
            Transport::Centrifugo {
                ctrl_rx,
                frame_rx,
                last_reconnect_gen,
                pending,
                ..
            } => {
                let ctrl_changed = ctrl_rx.has_changed();
                if matches!(ctrl_changed, Ok(true) | Err(_)) {
                    let state = *ctrl_rx.borrow_and_update();
                    if state.primary_unsubscribed {
                        anyhow::bail!("Kick realtime unsubscribed {chatroom}");
                    }
                    if state.reconnect_gen != *last_reconnect_gen {
                        *last_reconnect_gen = state.reconnect_gen;
                        spawn_reconnect_refresh(
                            &mut background_tasks,
                            &tx,
                            &channel,
                            info.channel_id,
                            &info.subscriber_badges,
                            *last_seen,
                        );
                    }
                    if ctrl_changed.is_err() {
                        break;
                    }
                }
                match pending.pop_front() {
                    Some(frame) => frame,
                    None => {
                        let deadline = events.gift_deadline();
                        let sleep = async {
                            match deadline {
                                Some(dl) => tokio::time::sleep_until(dl).await,
                                None => std::future::pending().await,
                            }
                        };
                        tokio::select! {
                            biased;
                            res = ctrl_rx.changed() => {
                                let state = *ctrl_rx.borrow_and_update();
                                if state.primary_unsubscribed {
                                    anyhow::bail!("Kick realtime unsubscribed {chatroom}");
                                }
                                if state.reconnect_gen != *last_reconnect_gen {
                                    *last_reconnect_gen = state.reconnect_gen;
                                    spawn_reconnect_refresh(
                                        &mut background_tasks,
                                        &tx,
                                        &channel,
                                        info.channel_id,
                                        &info.subscriber_badges,
                                        *last_seen,
                                    );
                                }
                                if res.is_err() {
                                    break;
                                }
                                continue;
                            }
                            frame = frame_rx.recv() => match frame {
                                Some(frame) => frame,
                                None => {
                                    let state = *ctrl_rx.borrow_and_update();
                                    if state.primary_unsubscribed {
                                        anyhow::bail!("Kick realtime unsubscribed {chatroom}");
                                    }
                                    break;
                                }
                            },
                            _ = sleep => {
                                events.flush_stale_gifts(&tx).await;
                                continue;
                            }
                        }
                    }
                }
            }
        };

        if !events
            .handle_frame(&channel, &info.subscriber_badges, envelope, &tx, last_seen)
            .await
        {
            break;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn healthy_drops_reconnect_quietly_and_failed_connects_show_once() {
        let mut outage = OutageTracker::new(kick_reconnect_policy());
        let long = Duration::from_secs(30 * 60);
        let short = Duration::from_secs(1);

        let assert_in_band = |actual: Duration, base_secs: u64| {
            let base_ms = u128::from(base_secs) * 1000;
            let ms = actual.as_millis();
            assert!(
                (base_ms * 3 / 4..=base_ms * 5 / 4).contains(&ms),
                "delay {actual:?} outside ±25% of {base_secs}s"
            );
        };

        // A long-lived socket reset by the server: quick, quiet reconnect.
        let d0 = outage.on_disconnect(long, true);
        assert_in_band(d0.delay, 2);
        assert_eq!(d0.report, ErrorReport::LogOnly);

        // That reconnect fails: shown once, then backed off quietly.
        let d1 = outage.on_disconnect(short, true);
        assert_in_band(d1.delay, 4);
        assert_eq!(d1.report, ErrorReport::ShowUser);
        let d2 = outage.on_disconnect(short, true);
        assert_in_band(d2.delay, 8);
        assert_eq!(d2.report, ErrorReport::LogOnly);

        // Recovered and held again: the next outage can show its first failure.
        assert_eq!(
            outage.on_disconnect(long, true).report,
            ErrorReport::LogOnly
        );
        assert_eq!(
            outage.on_disconnect(short, true).report,
            ErrorReport::ShowUser
        );

        // A failed first connect is shown straight away.
        let mut fresh = OutageTracker::new(kick_reconnect_policy());
        let d_fresh = fresh.on_disconnect(short, true);
        assert_in_band(d_fresh.delay, 2);
        assert_eq!(d_fresh.report, ErrorReport::ShowUser);

        // A clean close is never an error row.
        assert_eq!(
            OutageTracker::new(kick_reconnect_policy())
                .on_disconnect(short, false)
                .report,
            ErrorReport::LogOnly
        );
    }

    #[tokio::test]
    async fn wait_for_centrifugo_connected_buffers_early_frames_and_rejects_unsub() {
        let (ctrl_tx, mut ctrl_rx) = watch::channel(ControlState::default());
        let (frame_tx, mut frame_rx) = mpsc::channel(1);
        // Saturate the frame channel before Connected arrives.
        frame_tx
            .send(PusherFrame {
                event: "ChatMessageEvent".into(),
                channel: Some("chatrooms.1.v2".into()),
                data: r#"{"id":"early"}"#.into(),
            })
            .await
            .unwrap();
        ctrl_tx.send_modify(|s| s.connected = true);

        let (pending, reconnect_gen) =
            wait_for_centrifugo_connected(&mut ctrl_rx, &mut frame_rx, "chatrooms.1.v2")
                .await
                .unwrap();
        assert_eq!(reconnect_gen, 0);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].data, r#"{"id":"early"}"#);

        // PrimaryUnsubscribed still surfaces even if the sender drops immediately after.
        let (ctrl_tx, mut ctrl_rx) = watch::channel(ControlState::default());
        let (_frame_tx, mut frame_rx) = mpsc::channel(4);
        ctrl_tx.send_modify(|s| s.primary_unsubscribed = true);
        drop(ctrl_tx);
        let err = wait_for_centrifugo_connected(&mut ctrl_rx, &mut frame_rx, "chatrooms.1.v2")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unsubscribed chatrooms.1.v2"));

        let (ctrl_tx, mut ctrl_rx) = watch::channel(ControlState::default());
        let (frame_tx, mut frame_rx) = mpsc::channel(4);
        drop(ctrl_tx);
        drop(frame_tx);
        let err = wait_for_centrifugo_connected(&mut ctrl_rx, &mut frame_rx, "chatrooms.1.v2")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("closed before confirming"));
    }
}
