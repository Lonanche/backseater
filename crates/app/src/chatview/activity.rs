use std::time::Duration;

use bks_core::Platform;
use bks_platform::{
    ActivitySlot, CharityActivity, GoalActivity, HypeTrainActivity, PollActivity, PollStatus,
    PredictionActivity, PredictionStatus, SharedChatActivity, StreamActivity,
};
use chrono::{DateTime, Utc};
use gpui::prelude::*;
use gpui::{Context, FontWeight, SharedString, div, img, px};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{ActiveTheme, Icon, IconName, Sizable, h_flex, v_flex};

use super::ChatView;
use crate::render;

const SLOT_ORDER: [ActivitySlot; 6] = [
    ActivitySlot::HypeTrain,
    ActivitySlot::Poll,
    ActivitySlot::Prediction,
    ActivitySlot::SharedChat,
    ActivitySlot::Goal,
    ActivitySlot::Charity,
];

fn twitch_channel_url(login_or_channel: &str) -> Option<String> {
    let login = bks_core::channel_login(login_or_channel);
    (!login.is_empty() && login.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .then(|| Platform::Twitch.channel_url(&login))
}

impl ChatView {
    /// Seeds seen activity state from the active channel model and starts the countdown
    /// tick if any non-dismissed live activity currently has a deadline.
    pub(super) fn init_activity_state(&mut self, clear_view: bool, cx: &mut Context<Self>) {
        if clear_view {
            self.expanded_activity = None;
            self.dismissed_activities.clear();
        }
        let activities = &self.channel.read(cx).activities;
        if !clear_view {
            self.dismissed_activities
                .retain(|k, id| activities.get(k).is_some_and(|a| a.id() == id));
            if let Some(exp) = self.expanded_activity
                && (!activities.contains_key(&exp) || self.dismissed_activities.contains_key(&exp))
            {
                self.expanded_activity = None;
            }
        }
        self.seen_activity_ids.clear();
        for (&k, act) in activities {
            self.seen_activity_ids.insert(k, act.id().to_string());
        }
        if self.has_live_activity_countdown(cx) {
            self.schedule_activity_tick(cx);
        }
    }

    /// Handles `ChannelEvent::ActivityChanged`: cleans up stale dismissals/expansions,
    /// optionally auto-expands newly started Hype Trains/Polls/Predictions, and arms
    /// the 1s countdown tick if any active card displays a timer.
    pub(super) fn on_activity_changed(&mut self, cx: &mut Context<Self>) {
        let activities = &self.channel.read(cx).activities;
        self.dismissed_activities
            .retain(|k, id| activities.get(k).is_some_and(|a| a.id() == id));
        if let Some(exp) = self.expanded_activity
            && (!activities.contains_key(&exp) || self.dismissed_activities.contains_key(&exp))
        {
            self.expanded_activity = None;
        }
        let auto_expand = crate::settings::auto_expand_activity_cards();
        let mut keys: Vec<_> = activities.keys().copied().collect();
        keys.sort_by_key(|(p, slot)| {
            (
                SLOT_ORDER
                    .iter()
                    .position(|s| s == slot)
                    .unwrap_or(usize::MAX),
                format!("{p:?}"),
            )
        });
        let mut newly_auto_expand = None;
        for key in keys {
            let Some(act) = activities.get(&key) else {
                continue;
            };
            let id = act.id().to_string();
            let is_new = self
                .seen_activity_ids
                .get(&key)
                .is_none_or(|prev| prev != &id);
            if is_new {
                self.seen_activity_ids.insert(key, id);
                let is_live_expandable = match act {
                    StreamActivity::HypeTrain(h) => !h.ended,
                    StreamActivity::Poll(p) => p.status == PollStatus::Active,
                    StreamActivity::Prediction(p) => p.status == PredictionStatus::Active,
                    _ => false,
                };
                if auto_expand
                    && !self.dismissed_activities.contains_key(&key)
                    && is_live_expandable
                    && newly_auto_expand.is_none()
                {
                    newly_auto_expand = Some(key);
                }
            }
        }
        self.seen_activity_ids
            .retain(|k, _| activities.contains_key(k));
        if newly_auto_expand.is_some() {
            self.expanded_activity = newly_auto_expand;
        }
        if self.has_live_activity_countdown(cx) {
            self.schedule_activity_tick(cx);
        }
        cx.notify();
    }

    fn has_live_activity_countdown(&self, cx: &gpui::App) -> bool {
        let now = Utc::now();
        self.channel.read(cx).activities.iter().any(|(k, act)| {
            if self
                .dismissed_activities
                .get(k)
                .is_some_and(|id| id == act.id())
            {
                return false;
            }
            match act {
                StreamActivity::HypeTrain(h) => !h.ended && h.expires_at.is_some_and(|t| t > now),
                StreamActivity::Poll(p) => {
                    p.status == PollStatus::Active && p.ends_at.is_some_and(|t| t > now)
                }
                StreamActivity::Prediction(p) => {
                    p.status == PredictionStatus::Active && p.locks_at.is_some_and(|t| t > now)
                }
                _ => false,
            }
        })
    }

    fn schedule_activity_tick(&mut self, cx: &mut Context<Self>) {
        if self.activity_timer_pending {
            return;
        }
        self.activity_timer_pending = true;
        cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let _ = weak.update(cx, |this, cx| {
                this.activity_timer_pending = false;
                if this.has_live_activity_countdown(cx) {
                    this.schedule_activity_tick(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Renders the slim theme-integrated Activity strip above the panels + at
    /// most one inset modern card underneath. Returns `None` when nothing is active.
    pub(super) fn render_activity_strip(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let now = Utc::now();
        let entries: Vec<((Platform, ActivitySlot), StreamActivity)> = {
            let activities = &self.channel.read(cx).activities;
            let mut entries = Vec::new();
            for &slot in &SLOT_ORDER {
                for ((platform, s), act) in activities {
                    if *s != slot {
                        continue;
                    }
                    if self
                        .dismissed_activities
                        .get(&(*platform, *s))
                        .is_some_and(|id| id == act.id())
                    {
                        continue;
                    }
                    if let StreamActivity::HypeTrain(ht) = act
                        && (ht.ended || ht.expires_at.is_some_and(|t| t <= now))
                    {
                        continue;
                    }
                    entries.push(((*platform, *s), act.clone()));
                }
            }
            entries
        };
        if entries.is_empty() {
            return None;
        }
        let expanded_ix = self
            .expanded_activity
            .and_then(|key| entries.iter().position(|(k, _)| *k == key));

        let mut bar = v_flex()
            .flex_none()
            .w_full()
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(gpui::rgb(render::chat_bg()));

        let mut strip = h_flex()
            .w_full()
            .px_3()
            .py_1()
            .gap_1p5()
            .items_center()
            .flex_wrap();
        for (ix, (key, act)) in entries.iter().enumerate() {
            let is_expanded = self.expanded_activity == Some(*key);
            strip = strip.child(self.render_activity_pill(ix, *key, act, is_expanded, now, cx));
        }
        bar = bar.child(strip);

        if let Some(ix) = expanded_ix {
            let (key, act) = &entries[ix];
            bar = bar.child(self.render_activity_card(*key, act, now, cx));
        }

        Some(bar.into_any_element())
    }

    fn render_activity_pill(
        &self,
        ix: usize,
        key: (Platform, ActivitySlot),
        act: &StreamActivity,
        is_expanded: bool,
        now: DateTime<Utc>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let accent = activity_accent(act, cx);
        let label = pill_label(act, now);
        let small = px((self.font_size * 0.78).clamp(11., 14.));

        h_flex()
            .id(("activity-pill", ix))
            .items_center()
            .gap_1p5()
            .px_2p5()
            .py_0p5()
            .rounded_full()
            .bg(if is_expanded {
                cx.theme().secondary
            } else {
                render::row_hover()
            })
            .border_1()
            .border_color(if is_expanded {
                accent.opacity(0.65)
            } else {
                gpui::rgb(render::panel_border()).into()
            })
            .cursor_pointer()
            .hover(|s| s.bg(render::chrome_hover()))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.expanded_activity = if this.expanded_activity == Some(key) {
                    None
                } else {
                    Some(key)
                };
                cx.notify();
            }))
            .child(div().size(px(6.)).flex_none().rounded_full().bg(accent))
            .child(
                div()
                    .text_size(small)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(cx.theme().foreground)
                    .child(SharedString::from(label)),
            )
            .child(
                div()
                    .text_size(px(10.))
                    .text_color(cx.theme().muted_foreground)
                    .child(if is_expanded { "▾" } else { "▸" }),
            )
            .into_any_element()
    }

    fn render_activity_card(
        &self,
        key: (Platform, ActivitySlot),
        act: &StreamActivity,
        now: DateTime<Utc>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let is_broadcaster = self.channel.read(cx).is_broadcaster(Platform::Twitch);
        let twitch_url = twitch_channel_url(&self.config.twitch_channel);
        let act_id = act.id().to_string();
        let accent = activity_accent(act, cx);
        let (tag_label, headline, meta) = card_header(act, now);
        let body = match act {
            StreamActivity::SharedChat(sc) => self.render_shared_chat_card(sc, cx),
            StreamActivity::HypeTrain(ht) => self.render_hype_train_card(ht, now, cx),
            StreamActivity::Poll(poll) => {
                self.render_poll_card(poll, is_broadcaster, twitch_url.as_deref(), cx)
            }
            StreamActivity::Prediction(pred) => {
                self.render_prediction_card(pred, is_broadcaster, twitch_url.as_deref(), cx)
            }
            StreamActivity::Goal(goal) => self.render_goal_card(goal, cx),
            StreamActivity::Charity(charity) => self.render_charity_card(charity, cx),
        };

        let header = h_flex()
            .w_full()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_none()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(accent.opacity(0.14))
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(accent)
                            .child(tag_label),
                    )
                    .when(!headline.is_empty(), |r| {
                        r.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px((self.font_size * 0.88).clamp(13., 16.)))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(cx.theme().foreground)
                                .child(SharedString::from(headline)),
                        )
                    }),
            )
            .child(
                h_flex()
                    .flex_none()
                    .items_center()
                    .gap_1p5()
                    .when(!meta.is_empty(), |r| {
                        r.child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(SharedString::from(meta)),
                        )
                    })
                    .child(
                        Button::new("activity-dismiss")
                            .icon(IconName::Close)
                            .ghost()
                            .xsmall()
                            .compact()
                            .tooltip("Dismiss")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.dismissed_activities.insert(key, act_id.clone());
                                if this.expanded_activity == Some(key) {
                                    this.expanded_activity = None;
                                }
                                cx.notify();
                            })),
                    ),
            );

        div()
            .w_full()
            .px_3()
            .pb_2()
            .pt_0p5()
            .child(
                v_flex()
                    .w_full()
                    .rounded_lg()
                    .bg(gpui::rgb(render::panel_bg()))
                    .border_1()
                    .border_color(gpui::rgb(render::panel_border()))
                    .shadow_sm()
                    .px_3()
                    .py_2p5()
                    .gap_2()
                    .child(header)
                    .child(body),
            )
            .into_any_element()
    }

    fn render_shared_chat_card(
        &self,
        sc: &SharedChatActivity,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let mut row = h_flex().w_full().gap_1p5().flex_wrap().items_center();
        for (ix, p) in sc.participants.iter().enumerate() {
            let url = twitch_channel_url(&p.login);
            let avatar = match &p.avatar_url {
                Some(src) => img(SharedString::from(src.clone()))
                    .size(px(18.))
                    .rounded_full()
                    .into_any_element(),
                None => div()
                    .size(px(18.))
                    .rounded_full()
                    .bg(cx.theme().secondary)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(10.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(cx.theme().muted_foreground)
                    .child(SharedString::from(
                        p.display_name
                            .chars()
                            .next()
                            .unwrap_or('?')
                            .to_uppercase()
                            .to_string(),
                    ))
                    .into_any_element(),
            };
            row = row.child(
                h_flex()
                    .id(("shared-chat-user", ix))
                    .items_center()
                    .gap_1p5()
                    .px_2()
                    .py_0p5()
                    .rounded_full()
                    .bg(render::row_hover())
                    .border_1()
                    .border_color(gpui::rgb(render::panel_border()))
                    .when_some(url, |chip, url| {
                        chip.cursor_pointer()
                            .hover(|s| s.bg(render::chrome_hover()))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.open_url(&url);
                            }))
                            .child(
                                Icon::new(IconName::ExternalLink)
                                    .size(px(11.))
                                    .text_color(cx.theme().muted_foreground),
                            )
                    })
                    .child(avatar)
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(if p.is_host {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(cx.theme().foreground)
                            .child(SharedString::from(p.display_name.clone())),
                    )
                    .when(p.is_host, |chip| {
                        chip.child(
                            div()
                                .text_size(px(10.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .px_1()
                                .rounded_sm()
                                .bg(cx.theme().primary.opacity(0.16))
                                .text_color(cx.theme().primary)
                                .child("Host"),
                        )
                    }),
            );
        }
        gpui::image_cache(self.image_cache.clone())
            .w_full()
            .child(row)
            .into_any_element()
    }

    fn render_hype_train_card(
        &self,
        ht: &HypeTrainActivity,
        now: DateTime<Utc>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = render::palette();
        let ratio = (ht.progress as f32 / ht.goal.max(1) as f32).clamp(0.0, 1.0);
        let pct = (ratio * 100.0).round();
        let fill: gpui::Hsla = if ht.is_golden_kappa {
            gpui::rgb(p.activity_golden_kappa()).into()
        } else if ht.is_treasure {
            gpui::rgb(p.activity_treasure()).into()
        } else {
            cx.theme().primary
        };
        let status_label = if ht.ended {
            ht.cooldown_ends_at
                .map(|t| format!("Cooldown {}", fmt_remaining(t, now)))
                .unwrap_or_else(|| "Completed".into())
        } else {
            format!("{} / {} ({pct:.0}%)", ht.progress, ht.goal)
        };

        let mut col = v_flex().w_full().gap_1p5();
        col = col.child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .text_xs()
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(cx.theme().foreground)
                        .child(SharedString::from(format!("Total {} pts", ht.total))),
                )
                .child(
                    div()
                        .text_color(cx.theme().muted_foreground)
                        .child(SharedString::from(status_label)),
                ),
        );
        col = col.child(progress_track(ratio, fill, cx));
        if !ht.top_contributions.is_empty() {
            let mut contribs = h_flex().gap_1p5().flex_wrap().items_center().pt_0p5();
            for c in ht.top_contributions.iter().take(3) {
                let kind_label = if c.kind.is_empty() {
                    String::new()
                } else {
                    format!(" {}", c.kind)
                };
                contribs = contribs.child(
                    div()
                        .px_2()
                        .py_0p5()
                        .rounded_full()
                        .bg(render::row_hover())
                        .border_1()
                        .border_color(gpui::rgb(render::panel_border()))
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(SharedString::from(format!(
                            "{}: {}{kind_label}",
                            c.user_name, c.total
                        ))),
                );
            }
            col = col.child(contribs);
        }
        col.into_any_element()
    }

    fn render_poll_card(
        &self,
        poll: &PollActivity,
        is_broadcaster: bool,
        twitch_url: Option<&str>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        poll_card_body(
            poll,
            &self.controller,
            "poll",
            is_broadcaster,
            twitch_url,
            true,
            cx,
        )
    }

    fn render_prediction_card(
        &self,
        pred: &PredictionActivity,
        is_broadcaster: bool,
        twitch_url: Option<&str>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        prediction_card_body(
            pred,
            &self.controller,
            "pred",
            is_broadcaster,
            twitch_url,
            true,
            cx,
        )
    }

    fn render_goal_card(&self, goal: &GoalActivity, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = render::palette();
        let ratio = (goal.current_amount as f32 / goal.target_amount.max(1) as f32).clamp(0.0, 1.0);
        let pct = (ratio * 100.0).round();
        v_flex()
            .w_full()
            .gap_1p5()
            .child(
                h_flex()
                    .justify_between()
                    .text_xs()
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(cx.theme().foreground)
                            .child(SharedString::from(format!(
                                "{} / {}",
                                goal.current_amount, goal.target_amount
                            ))),
                    )
                    .child(
                        div()
                            .text_color(cx.theme().muted_foreground)
                            .child(SharedString::from(format!("{pct:.0}%"))),
                    ),
            )
            .child(progress_track(
                ratio,
                gpui::rgb(p.activity_success()).into(),
                cx,
            ))
            .into_any_element()
    }

    fn render_charity_card(
        &self,
        charity: &CharityActivity,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = render::palette();
        let current = format_money(
            charity.current_value,
            charity.decimal_places,
            &charity.currency,
        );
        let target_text = charity.target_value.map(|t| {
            format!(
                " / {}",
                format_money(t, charity.decimal_places, &charity.currency)
            )
        });
        let ratio = charity
            .target_value
            .map(|t| (charity.current_value as f32 / t.max(1) as f32).clamp(0.0, 1.0));
        v_flex()
            .w_full()
            .gap_1p5()
            .child(
                h_flex()
                    .justify_between()
                    .text_xs()
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(cx.theme().foreground)
                            .child(SharedString::from(format!(
                                "{current}{}",
                                target_text.as_deref().unwrap_or("")
                            ))),
                    )
                    .when_some(ratio, |r, val| {
                        r.child(
                            div()
                                .text_color(cx.theme().muted_foreground)
                                .child(SharedString::from(format!("{:.0}%", val * 100.0))),
                        )
                    }),
            )
            .when_some(ratio, |c, r| {
                c.child(progress_track(
                    r,
                    gpui::rgb(p.activity_charity()).into(),
                    cx,
                ))
            })
            .into_any_element()
    }
}

/// Shared poll option bars and broadcaster/viewer action footer used by both
/// the inline Activity card and the Stream Tools window.
pub(super) fn poll_card_body(
    poll: &PollActivity,
    controller: &crate::controller::Controller,
    id_prefix: &'static str,
    show_broadcaster_actions: bool,
    twitch_url: Option<&str>,
    show_footer_meta: bool,
    cx: &gpui::App,
) -> gpui::AnyElement {
    let p = render::palette();
    let total: u64 = poll.choices.iter().map(|c| c.votes).sum();
    let max_votes = poll.choices.iter().map(|c| c.votes).max().unwrap_or(0);
    let ended = poll.status != PollStatus::Active;

    let mut col = v_flex().w_full().gap_1p5();
    for c in &poll.choices {
        let ratio = if total > 0 {
            (c.votes as f32 / total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let pct = (ratio * 100.0).round();
        let is_winner = ended && max_votes > 0 && c.votes == max_votes;
        let fill: gpui::Hsla = if is_winner {
            gpui::rgb(p.activity_success()).into()
        } else {
            cx.theme().primary
        };
        col = col.child(inline_option_bar(
            ratio,
            fill,
            is_winner,
            c.title.clone(),
            format!("{pct:.0}% · {}", c.votes),
            None,
            cx,
        ));
    }

    let mut actions = h_flex().items_center().gap_1p5().flex_wrap();
    if show_broadcaster_actions && poll.status == PollStatus::Active {
        let ctrl_end = controller.clone();
        let ctrl_arch = controller.clone();
        let poll_id_end = poll.id.clone();
        let poll_id_arch = poll.id.clone();
        actions = actions
            .child(
                Button::new(SharedString::from(format!("{id_prefix}-end-btn")))
                    .label("End Poll")
                    .outline()
                    .xsmall()
                    .compact()
                    .on_click(move |_, _, _| {
                        ctrl_end.end_poll(poll_id_end.clone(), false);
                    }),
            )
            .child(
                Button::new(SharedString::from(format!("{id_prefix}-archive-btn")))
                    .label("Archive")
                    .ghost()
                    .xsmall()
                    .compact()
                    .on_click(move |_, _, _| {
                        ctrl_arch.end_poll(poll_id_arch.clone(), true);
                    }),
            );
    }
    if let Some(open_url) = twitch_url.map(str::to_owned) {
        actions = actions.child(
            Button::new(SharedString::from(format!("{id_prefix}-vote-twitch")))
                .label("Vote on Twitch")
                .icon(IconName::ExternalLink)
                .ghost()
                .xsmall()
                .compact()
                .on_click(move |_, _, cx| {
                    cx.open_url(&open_url);
                }),
        );
    }

    if show_footer_meta {
        let mut meta_parts = vec![format!(
            "{total} {}",
            bks_core::plural(total, "vote", "votes")
        )];
        if poll.channel_points_voting_enabled && poll.channel_points_per_vote > 0 {
            meta_parts.push(format!("+{} pts/vote", poll.channel_points_per_vote));
        }
        col = col.child(
            h_flex()
                .w_full()
                .pt_0p5()
                .items_center()
                .justify_between()
                .gap_2()
                .flex_wrap()
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(SharedString::from(meta_parts.join(" · "))),
                )
                .child(actions),
        );
    } else {
        col = col.child(h_flex().w_full().pt_1().justify_end().child(actions));
    }

    col.into_any_element()
}

/// Shared prediction outcome bars and broadcaster/viewer action footer used by
/// both the inline Activity card and the Stream Tools window.
pub(super) fn prediction_card_body(
    pred: &PredictionActivity,
    controller: &crate::controller::Controller,
    id_prefix: &'static str,
    show_broadcaster_actions: bool,
    twitch_url: Option<&str>,
    show_footer_meta: bool,
    cx: &gpui::App,
) -> gpui::AnyElement {
    let p = render::palette();
    let total_pts: u64 = pred.outcomes.iter().map(|o| o.channel_points).sum();
    let mut col = v_flex().w_full().gap_1p5();

    for (ix, o) in pred.outcomes.iter().enumerate() {
        let fill: gpui::Hsla = gpui::rgb(p.prediction_outcome_color(&o.color, ix)).into();
        let ratio = if total_pts > 0 {
            (o.channel_points as f32 / total_pts as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let mult = if o.channel_points > 0 && total_pts > 0 {
            format!("1:{:.2} · ", total_pts as f32 / o.channel_points as f32)
        } else {
            String::new()
        };
        let is_winner = pred.status == PredictionStatus::Resolved
            && pred.winning_outcome_id.as_deref() == Some(o.id.as_str());
        col = col.child(inline_option_bar(
            ratio,
            fill,
            is_winner,
            o.title.clone(),
            format!("{mult}{} pts · {}", o.channel_points, o.users),
            Some(fill),
            cx,
        ));
    }

    let mut actions = h_flex().items_center().gap_1p5().flex_wrap();
    if show_broadcaster_actions
        && matches!(
            pred.status,
            PredictionStatus::Active | PredictionStatus::Locked
        )
    {
        if pred.status == PredictionStatus::Active {
            let ctrl_lock = controller.clone();
            let lock_id = pred.id.clone();
            actions = actions.child(
                Button::new(SharedString::from(format!("{id_prefix}-lock-btn")))
                    .label("Lock")
                    .outline()
                    .xsmall()
                    .compact()
                    .on_click(move |_, _, _| {
                        ctrl_lock.lock_prediction(lock_id.clone());
                    }),
            );
        } else {
            for (ix, o) in pred.outcomes.iter().enumerate() {
                let ctrl_win = controller.clone();
                let pred_id = pred.id.clone();
                let outcome_id = o.id.clone();
                actions = actions.child(
                    Button::new((SharedString::from(format!("{id_prefix}-win-btn")), ix))
                        .label(format!("Winner: {}", o.title))
                        .outline()
                        .xsmall()
                        .compact()
                        .on_click(move |_, _, _| {
                            ctrl_win.resolve_prediction(pred_id.clone(), outcome_id.clone());
                        }),
                );
            }
        }
        let ctrl_cancel = controller.clone();
        let cancel_id = pred.id.clone();
        actions = actions.child(
            Button::new(SharedString::from(format!("{id_prefix}-cancel-btn")))
                .label("Refund")
                .danger()
                .xsmall()
                .compact()
                .on_click(move |_, _, _| {
                    ctrl_cancel.cancel_prediction(cancel_id.clone());
                }),
        );
    }
    if let Some(open_url) = twitch_url.map(str::to_owned) {
        actions = actions.child(
            Button::new(SharedString::from(format!("{id_prefix}-open-twitch")))
                .label("Predict on Twitch")
                .icon(IconName::ExternalLink)
                .ghost()
                .xsmall()
                .compact()
                .on_click(move |_, _, cx| {
                    cx.open_url(&open_url);
                }),
        );
    }

    if show_footer_meta {
        col = col.child(
            h_flex()
                .w_full()
                .pt_0p5()
                .items_center()
                .justify_between()
                .gap_2()
                .flex_wrap()
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(SharedString::from(format!("{total_pts} pts pool"))),
                )
                .child(actions),
        );
    } else {
        col = col.child(h_flex().w_full().pt_1().justify_end().child(actions));
    }

    col.into_any_element()
}

/// Sleek full-width option row with translucent background fill + crisp 2px bottom
/// progress bar, used by Polls & Predictions to match modern Twitch-style UI.
pub(super) fn inline_option_bar(
    ratio: f32,
    fill: gpui::Hsla,
    is_winner: bool,
    title: String,
    right_label: String,
    dot: Option<gpui::Hsla>,
    cx: &gpui::App,
) -> gpui::AnyElement {
    let ratio = ratio.clamp(0.0, 1.0);
    let border: gpui::Hsla = if is_winner {
        fill.opacity(0.65)
    } else {
        gpui::rgb(render::panel_border()).into()
    };
    div()
        .relative()
        .w_full()
        .rounded_md()
        .overflow_hidden()
        .bg(render::row_hover())
        .border_1()
        .border_color(border)
        .child(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left_0()
                .w(gpui::relative(ratio))
                .bg(fill.opacity(if is_winner { 0.22 } else { 0.14 })),
        )
        .child(
            div()
                .absolute()
                .bottom_0()
                .left_0()
                .h(px(2.))
                .w(gpui::relative(ratio))
                .bg(fill.opacity(0.85)),
        )
        .child(
            h_flex()
                .relative()
                .w_full()
                .items_center()
                .justify_between()
                .gap_2()
                .px_2p5()
                .py_1p5()
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap_1p5()
                        .when_some(dot, |r, c| {
                            r.child(div().size(px(7.)).flex_none().rounded_full().bg(c))
                        })
                        .when(is_winner, |r| {
                            r.child(Icon::new(IconName::Check).size(px(12.)).text_color(fill))
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.5))
                                .font_weight(if is_winner {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(cx.theme().foreground)
                                .child(SharedString::from(title)),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if is_winner {
                            cx.theme().foreground
                        } else {
                            cx.theme().muted_foreground
                        })
                        .child(SharedString::from(right_label)),
                ),
        )
        .into_any_element()
}

fn progress_track(ratio: f32, fill: gpui::Hsla, _cx: &gpui::App) -> gpui::AnyElement {
    div()
        .w_full()
        .h(px(8.))
        .rounded_full()
        .bg(render::row_hover())
        .border_1()
        .border_color(gpui::rgb(render::panel_border()))
        .overflow_hidden()
        .child(
            div()
                .h_full()
                .w(gpui::relative(ratio.clamp(0.0, 1.0)))
                .bg(fill),
        )
        .into_any_element()
}

fn activity_accent(act: &StreamActivity, cx: &gpui::App) -> gpui::Hsla {
    let p = render::palette();
    match act {
        StreamActivity::SharedChat(_) => cx.theme().primary,
        StreamActivity::HypeTrain(h) if h.is_golden_kappa => {
            gpui::rgb(p.activity_golden_kappa()).into()
        }
        StreamActivity::HypeTrain(h) if h.is_treasure => gpui::rgb(p.activity_treasure()).into(),
        StreamActivity::HypeTrain(_) => cx.theme().primary,
        StreamActivity::Poll(_) => cx.theme().primary,
        StreamActivity::Prediction(_) => gpui::rgb(p.activity_prediction()).into(),
        StreamActivity::Goal(_) => gpui::rgb(p.activity_success()).into(),
        StreamActivity::Charity(_) => gpui::rgb(p.activity_charity()).into(),
    }
}

fn card_header(act: &StreamActivity, now: DateTime<Utc>) -> (&'static str, String, String) {
    match act {
        StreamActivity::SharedChat(sc) => (
            "SHARED CHAT",
            format!("{} channels collaborating", sc.participants.len()),
            String::new(),
        ),
        StreamActivity::HypeTrain(h) => {
            let tag = if h.is_golden_kappa {
                "GOLDEN KAPPA"
            } else if h.is_treasure {
                "TREASURE TRAIN"
            } else {
                "HYPE TRAIN"
            };
            let title = format!("Level {}", h.level);
            let meta = if h.ended {
                h.cooldown_ends_at
                    .map(|t| format!("Cooldown {}", fmt_remaining(t, now)))
                    .unwrap_or_else(|| "Completed".into())
            } else {
                h.expires_at
                    .map(|t| fmt_remaining(t, now))
                    .unwrap_or_else(|| "Live".into())
            };
            (tag, title, meta)
        }
        StreamActivity::Poll(p) => {
            let meta = match p.status {
                PollStatus::Active => p
                    .ends_at
                    .map(|t| fmt_remaining(t, now))
                    .unwrap_or_else(|| "Live".into()),
                PollStatus::Completed => "Ended".into(),
                PollStatus::Terminated => "Terminated".into(),
                PollStatus::Archived => "Archived".into(),
                PollStatus::Moderated => "Moderated".into(),
                PollStatus::Invalid => "Invalid".into(),
            };
            ("POLL", p.title.clone(), meta)
        }
        StreamActivity::Prediction(p) => {
            let meta = match p.status {
                PredictionStatus::Active => p
                    .locks_at
                    .map(|t| format!("Locks in {}", fmt_remaining(t, now)))
                    .unwrap_or_else(|| "Open".into()),
                PredictionStatus::Locked => "Locked".into(),
                PredictionStatus::Resolved => "Resolved".into(),
                PredictionStatus::Canceled => "Refunded".into(),
            };
            ("PREDICTION", p.title.clone(), meta)
        }
        StreamActivity::Goal(g) => {
            let headline = if g.description.trim().is_empty() {
                format!("{} goal", g.kind)
            } else {
                g.description.clone()
            };
            ("GOAL", headline, g.kind.clone())
        }
        StreamActivity::Charity(c) => ("CHARITY", c.charity_name.clone(), c.currency.clone()),
    }
}

fn pill_label(act: &StreamActivity, now: DateTime<Utc>) -> String {
    match act {
        StreamActivity::SharedChat(sc) => {
            format!("Shared Chat · {}", sc.participants.len())
        }
        StreamActivity::HypeTrain(ht) => {
            let pct = ((ht.progress as f32 / ht.goal.max(1) as f32).clamp(0.0, 1.0) * 100.0).round()
                as u32;
            let prefix = if ht.is_golden_kappa {
                "Golden Lvl"
            } else {
                "Hype Lvl"
            };
            if ht.ended {
                let cd = ht
                    .cooldown_ends_at
                    .map(|t| fmt_remaining(t, now))
                    .unwrap_or_else(|| "done".into());
                format!("{prefix} {} · cooldown {cd}", ht.level)
            } else if let Some(t) = ht.expires_at {
                format!("{prefix} {} · {pct}% · {}", ht.level, fmt_remaining(t, now))
            } else {
                format!("{prefix} {} · {pct}%", ht.level)
            }
        }
        StreamActivity::Poll(p) => match p.ends_at {
            Some(t) if p.status == PollStatus::Active => {
                format!("Poll · {}", fmt_remaining(t, now))
            }
            _ => "Poll".to_string(),
        },
        StreamActivity::Prediction(p) => match p.locks_at {
            Some(t) if p.status == PredictionStatus::Active => {
                format!("Prediction · {}", fmt_remaining(t, now))
            }
            _ => "Prediction".to_string(),
        },
        StreamActivity::Goal(g) => format!("Goal · {}/{}", g.current_amount, g.target_amount),
        StreamActivity::Charity(c) => format!("Charity · {}", c.charity_name),
    }
}

fn fmt_remaining(target: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = (target - now).num_seconds().max(0);
    let mins = secs / 60;
    let rem = secs % 60;
    format!("{mins}:{rem:02}")
}

fn format_money(value: u64, decimal_places: u32, currency: &str) -> String {
    if decimal_places == 0 {
        return format!("{value} {currency}");
    }
    let scale = 10_u64.pow(decimal_places.min(6));
    let whole = value / scale;
    let frac = value % scale;
    let width = decimal_places.min(6) as usize;
    format!("{whole}.{frac:0width$} {currency}")
}
