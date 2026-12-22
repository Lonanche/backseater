//! GPUI entity attaching a single tab's overlay to a shared [`ChannelModel`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use bks_core::Platform;
use gpui::{Context, Entity, Subscription, WeakEntity};

use crate::channel_store::{ChannelEvent, ChannelModel, RowChange, StrikeTarget};
use crate::chatview::Row;
use crate::tabs::OverlayConfig;

use super::filter;
use super::hub::OverlayHub;
use super::wire::{self, WireFrame, WireStyle};

const FLUSH_INTERVAL: Duration = Duration::from_millis(50);

/// Subscribes to one [`ChannelModel`], applies one overlay's independent
/// filters, batches encoded frames, and publishes them to [`OverlayHub`].
pub struct OverlaySink {
    slug: String,
    config: OverlayConfig,
    filter: filter::OverlayFilter,
    hub: Arc<OverlayHub>,
    model: WeakEntity<ChannelModel>,
    _sub: Subscription,
    rows_generation: u64,
    events_watermark: u64,
    sent_msgs: VecDeque<(Platform, String)>,
    /// O(1) lookup index mirroring `sent_msgs` (nested by platform for
    /// zero-allocation `&str` probes during `RowsChanged`).
    sent_msg_set: HashMap<Platform, HashSet<String>>,
    pending: Vec<WireFrame>,
    flush_scheduled: bool,
}

impl OverlaySink {
    pub fn new(
        model: &Entity<ChannelModel>,
        config: OverlayConfig,
        hub: Arc<OverlayHub>,
        cx: &mut Context<Self>,
    ) -> Self {
        let config = config.sanitized();
        let slug = config.slug.clone();
        let compiled_filter = filter::OverlayFilter::from_config(&config);
        let (rows_generation, events_watermark) = {
            let m = model.read(cx);
            (
                m.rows_generation(),
                m.events_base.saturating_add(m.events.len() as u64),
            )
        };
        hub.upsert(
            &slug,
            &WireStyle::from(&config),
            config.max_messages as usize,
            false,
        );
        let sub = cx.subscribe(model, Self::on_channel_event);
        Self {
            slug,
            config,
            filter: compiled_filter,
            hub,
            model: model.downgrade(),
            _sub: sub,
            rows_generation,
            events_watermark,
            sent_msgs: VecDeque::new(),
            sent_msg_set: HashMap::new(),
            pending: Vec::new(),
            flush_scheduled: false,
        }
    }

    pub fn rebind_model(
        &mut self,
        model: &Entity<ChannelModel>,
        reset: bool,
        cx: &mut Context<Self>,
    ) {
        if self.model.entity_id() == model.entity_id() {
            return;
        }
        let (rows_generation, events_watermark) = {
            let m = model.read(cx);
            (
                m.rows_generation(),
                m.events_base.saturating_add(m.events.len() as u64),
            )
        };
        self.rows_generation = rows_generation;
        self.events_watermark = events_watermark;
        if reset {
            self.sent_msgs.clear();
            self.sent_msg_set.clear();
            self.pending.clear();
        } else if !self.pending.is_empty() {
            let batch = std::mem::take(&mut self.pending);
            self.hub.publish_batch(&self.slug, batch);
        }
        self._sub = cx.subscribe(model, Self::on_channel_event);
        self.model = model.downgrade();
        if reset {
            self.hub.upsert(
                &self.slug,
                &WireStyle::from(&self.config),
                self.config.max_messages as usize,
                true,
            );
        }
    }

    pub fn update_config(&mut self, new_cfg: OverlayConfig) {
        let new_cfg = new_cfg.sanitized();
        let filter_changed = self.config.platforms != new_cfg.platforms
            || self.config.hide_bots != new_cfg.hide_bots
            || self.config.bot_names != new_cfg.bot_names
            || self.config.hide_commands != new_cfg.hide_commands
            || self.config.hide_events != new_cfg.hide_events;
        let slug_changed = self.slug != new_cfg.slug;

        if slug_changed {
            self.hub.remove(&self.slug);
            self.slug = new_cfg.slug.clone();
            self.sent_msgs.clear();
            self.sent_msg_set.clear();
            self.pending.clear();
        } else if filter_changed {
            self.sent_msgs.clear();
            self.sent_msg_set.clear();
            self.pending.clear();
        }

        if filter_changed {
            self.filter = filter::OverlayFilter::from_config(&new_cfg);
        }
        self.config = new_cfg;
        self.hub.upsert(
            &self.slug,
            &WireStyle::from(&self.config),
            self.config.max_messages as usize,
            filter_changed && !slug_changed,
        );
    }

    fn track_sent(&mut self, platform: Platform, id: String) {
        let cap = (self.config.max_messages as usize).max(64);
        if !self
            .sent_msg_set
            .entry(platform)
            .or_default()
            .insert(id.clone())
        {
            return;
        }
        self.sent_msgs.push_back((platform, id));
        while self.sent_msgs.len() > cap {
            if let Some((evicted_p, evicted_id)) = self.sent_msgs.pop_front()
                && let Some(ids) = self.sent_msg_set.get_mut(&evicted_p)
            {
                ids.remove(evicted_id.as_str());
            }
        }
    }

    fn has_sent(&self, platform: Platform, id: &str) -> bool {
        self.sent_msg_set
            .get(&platform)
            .is_some_and(|ids| ids.contains(id))
    }

    fn on_channel_event(
        &mut self,
        model_entity: Entity<ChannelModel>,
        event: &ChannelEvent,
        cx: &mut Context<Self>,
    ) {
        if let ChannelEvent::Appended { generation, .. }
        | ChannelEvent::Inserted { generation, .. }
        | ChannelEvent::RemovedFront { generation } = event
        {
            if *generation <= self.rows_generation {
                return;
            }
            self.rows_generation = *generation;
        }

        match event {
            ChannelEvent::Appended {
                msg: Some(msg),
                is_message: true,
                historical: false,
                ..
            } => {
                let model = model_entity.read(cx);
                if model.is_struck(msg) || !self.filter.allows_message(msg) {
                    return;
                }
                let cosmetics = model.cosmetics_for(msg.platform, &msg.author.user_id);
                let frame = WireFrame::Msg(wire::encode_message(msg, cosmetics));
                self.track_sent(msg.platform, msg.id.clone());
                self.pending.push(frame);
                self.schedule_flush(cx);
            }
            ChannelEvent::EventAppended { seq } => {
                if *seq < self.events_watermark {
                    return;
                }
                self.events_watermark = *seq + 1;
                let model = model_entity.read(cx);
                let Some(ev) = seq
                    .checked_sub(model.events_base)
                    .and_then(|ix| usize::try_from(ix).ok())
                    .and_then(|ix| model.events.get(ix))
                else {
                    return;
                };
                if ev.group.is_some() || !self.filter.allows_event(ev.platform) {
                    return;
                }
                let cosmetics = ev
                    .message
                    .as_deref()
                    .and_then(|m| model.cosmetics_for(m.platform, &m.author.user_id));
                self.pending
                    .push(WireFrame::Ev(wire::encode_event(*seq, ev, cosmetics)));
                self.schedule_flush(cx);
            }
            ChannelEvent::EventsGrouped { platform, seqs } => {
                if !self.filter.allows_event(*platform) {
                    return;
                }
                let p = wire::platform_code(*platform);
                let mut pushed = false;
                for &seq in seqs {
                    if seq < self.events_watermark {
                        self.pending.push(WireFrame::Del {
                            p,
                            id: format!("ev-{seq}"),
                        });
                        pushed = true;
                    }
                }
                if pushed {
                    self.schedule_flush(cx);
                }
            }
            ChannelEvent::Struck { platform, target } => {
                let frame = match target {
                    StrikeTarget::Message(id) => WireFrame::Del {
                        p: wire::platform_code(*platform),
                        id: id.clone(),
                    },
                    StrikeTarget::Author { login, cutoff_ms } => WireFrame::Ban {
                        p: wire::platform_code(*platform),
                        login: login.clone(),
                        cutoff: *cutoff_ms,
                    },
                    StrikeTarget::ClearAll => WireFrame::Clear {
                        p: wire::platform_code(*platform),
                    },
                };
                self.pending.push(frame);
                self.schedule_flush(cx);
            }
            ChannelEvent::RowsChanged(change) => {
                if self.sent_msgs.is_empty() {
                    return;
                }
                let model = model_entity.read(cx);
                let mut updates = Vec::new();
                for row in model.rows.iter().rev() {
                    if let Row::Message { msg, .. } = row
                        && change.matches(row)
                        && self.has_sent(msg.platform, &msg.id)
                        && !model.is_struck(msg)
                        && self.filter.allows_message(msg)
                    {
                        let cosmetics = model.cosmetics_for(msg.platform, &msg.author.user_id);
                        updates.push(WireFrame::Upd(wire::encode_message(msg, cosmetics)));
                        if matches!(change, RowChange::Message(_, _)) {
                            break;
                        }
                    }
                }
                if !updates.is_empty() {
                    updates.reverse();
                    self.pending.extend(updates);
                    self.schedule_flush(cx);
                }
            }
            _ => {}
        }
    }

    fn schedule_flush(&mut self, cx: &mut Context<Self>) {
        if self.flush_scheduled {
            return;
        }
        self.flush_scheduled = true;
        cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(FLUSH_INTERVAL).await;
            let _ = weak.update(cx, |this, _| {
                this.flush_scheduled = false;
                if !this.pending.is_empty() {
                    let batch = std::mem::take(&mut this.pending);
                    this.hub.publish_batch(&this.slug, batch);
                }
            });
        })
        .detach();
    }
}

impl Drop for OverlaySink {
    fn drop(&mut self) {
        self.hub.remove(&self.slug);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bks_core::{Author, Message, MessageElement};
    use bks_platform::{ChatEvent, EventDetails, EventKind};
    use chrono::Utc;
    use gpui::AppContext;

    use crate::channel_store::register_for_test;
    use crate::session::Session;
    use crate::source_hub::DeliveredEvent;

    fn sub_event_with_message() -> ChatEvent {
        let msg = Message {
            id: "sub-msg-1".into(),
            platform: Platform::Twitch,
            channel: "fixture".into(),
            timestamp: Utc::now(),
            author: Author {
                login: "alice".into(),
                display_name: "Alice".into(),
                color: None,
                badges: Vec::new(),
                user_id: "1".into(),
            },
            elements: vec![MessageElement::Text {
                text: "hype sub!".into(),
                color: None,
            }],
            raw_text: "hype sub!".into(),
            reply: None,
            first_message: false,
            highlighted: false,
            historical: false,
            is_action: false,
            returning_chatter: false,
            effect: None,
            reward_id: None,
            source: None,
        };
        ChatEvent::Event(Box::new(bks_platform::EventPayload {
            platform: Platform::Twitch,
            kind: EventKind::Sub,
            text: "Alice subscribed!".into(),
            timestamp: Utc::now(),
            message: Some(Arc::new(msg)),
            details: EventDetails::default(),
        }))
    }

    #[gpui::test]
    fn event_with_attached_message_is_not_duplicated_and_respects_hide_events(
        cx: &mut gpui::TestAppContext,
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();
        let model = cx.update(|cx| register_for_test(Session::for_test(), "fixture", cx));
        let hub = Arc::new(OverlayHub::new());

        let show_cfg = OverlayConfig {
            enabled: true,
            slug: "show-ev".into(),
            hide_events: false,
            ..OverlayConfig::default()
        };
        let hide_cfg = OverlayConfig {
            enabled: true,
            slug: "hide-ev".into(),
            hide_events: true,
            ..OverlayConfig::default()
        };
        let show_sink = cx.update(|cx| {
            let hub = Arc::clone(&hub);
            cx.new(|cx| OverlaySink::new(&model, show_cfg, hub, cx))
        });
        let hide_sink = cx.update(|cx| {
            let hub = Arc::clone(&hub);
            cx.new(|cx| OverlaySink::new(&model, hide_cfg, hub, cx))
        });

        cx.update(|cx| {
            model.update(cx, |m, cx| {
                m.push(DeliveredEvent::live(sub_event_with_message()), cx);
            });
        });

        cx.update(|cx| {
            show_sink.update(cx, |s, _| {
                assert_eq!(
                    s.pending.len(),
                    1,
                    "event with attached message must emit only once"
                );
                assert!(matches!(s.pending[0], WireFrame::Ev(_)));
            });
            hide_sink.update(cx, |s, _| {
                assert!(
                    s.pending.is_empty(),
                    "hide_events must suppress event and its attached message"
                );
            });
        });
    }
}
