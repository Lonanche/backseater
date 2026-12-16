use bks_core::Platform;
use bks_platform::{ActivitySlot, PollStatus, PredictionStatus, StreamActivity};
use gpui::prelude::*;
use gpui::{App, Context, Entity, FontWeight, SharedString, Window, div, px, size};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputState};
use gpui_component::scroll::ScrollableElement;
use gpui_component::{ActiveTheme, Disableable, Icon, IconName, Sizable, h_flex, v_flex};

use super::ChatView;
use super::activity::inline_option_bar;
use crate::channel_store::ChannelModel;
use crate::child_window;
use crate::controller::Controller;
use crate::render;

const STREAM_TOOLS_SIZE: gpui::Size<gpui::Pixels> = size(px(620.), px(540.));
const STREAM_TOOLS_MIN: gpui::Size<gpui::Pixels> = size(px(480.), px(380.));

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StreamToolsTab {
    Polls,
    Predictions,
    Redemptions,
}

impl StreamToolsTab {
    const ALL: [Self; 3] = [Self::Polls, Self::Predictions, Self::Redemptions];

    fn title(self) -> &'static str {
        match self {
            Self::Polls => "Polls",
            Self::Predictions => "Predictions",
            Self::Redemptions => "Redemptions",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::Polls => IconName::LayoutDashboard,
            Self::Predictions => IconName::Info,
            Self::Redemptions => IconName::Bell,
        }
    }
}

enum RedemptionsState {
    Idle,
    Loading,
    Loaded(Vec<bks_twitch::CustomRewardRedemption>),
    Failed(String),
}

pub(super) struct StreamToolsView {
    channel: Entity<ChannelModel>,
    channel_name: String,
    controller: Controller,
    active_tab: StreamToolsTab,
    // Poll form
    poll_title: Entity<InputState>,
    poll_choices: [Entity<InputState>; 4],
    poll_duration: u32,
    poll_points_cost: Entity<InputState>,
    // Prediction form
    pred_title: Entity<InputState>,
    pred_outcomes: [Entity<InputState>; 4],
    pred_window: u32,
    form_error: Option<String>,
    // Redemptions queue
    redemptions: RedemptionsState,
    updating_ids: std::collections::HashSet<String>,
    fetch_task: Option<gpui::Task<()>>,
    _channel_sub: gpui::Subscription,
}

impl StreamToolsView {
    pub(super) fn new(
        host: &Entity<ChatView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let host_read = host.read(cx);
        let channel = host_read.channel.clone();
        let channel_name = host_read.config.twitch_channel.clone();
        let controller = host_read.controller.clone();
        let _channel_sub = cx.observe(&channel, |_, _, cx| cx.notify());

        let poll_title =
            cx.new(|cx| InputState::new(window, cx).placeholder("Ask chat a question…"));
        let poll_choices = [
            cx.new(|cx| InputState::new(window, cx).placeholder("Choice 1 (required)")),
            cx.new(|cx| InputState::new(window, cx).placeholder("Choice 2 (required)")),
            cx.new(|cx| InputState::new(window, cx).placeholder("Choice 3 (optional)")),
            cx.new(|cx| InputState::new(window, cx).placeholder("Choice 4 (optional)")),
        ];
        let poll_points_cost =
            cx.new(|cx| InputState::new(window, cx).placeholder("Extra vote cost (optional)"));

        let pred_title =
            cx.new(|cx| InputState::new(window, cx).placeholder("What are viewers predicting?"));
        let pred_outcomes = [
            cx.new(|cx| InputState::new(window, cx).placeholder("Outcome 1 (required)")),
            cx.new(|cx| InputState::new(window, cx).placeholder("Outcome 2 (required)")),
            cx.new(|cx| InputState::new(window, cx).placeholder("Outcome 3 (optional)")),
            cx.new(|cx| InputState::new(window, cx).placeholder("Outcome 4 (optional)")),
        ];

        Self {
            channel,
            channel_name,
            controller,
            active_tab: StreamToolsTab::Polls,
            poll_title,
            poll_choices,
            poll_duration: 120,
            poll_points_cost,
            pred_title,
            pred_outcomes,
            pred_window: 120,
            form_error: None,
            redemptions: RedemptionsState::Idle,
            updating_ids: std::collections::HashSet::new(),
            fetch_task: None,
            _channel_sub,
        }
    }

    pub(super) fn refresh_redemptions(&mut self, cx: &mut Context<Self>) {
        self.form_error = None;
        self.redemptions = RedemptionsState::Loading;
        let (tx, rx) = smol::channel::bounded(1);
        self.controller.fetch_pending_redemptions(tx);
        self.fetch_task = Some(cx.spawn(async move |weak, cx| {
            let recv = rx.recv().await;
            let _ = weak.update(cx, |this, cx| {
                this.redemptions = match recv {
                    Ok(Ok(list)) => RedemptionsState::Loaded(list),
                    Ok(Err(err)) => RedemptionsState::Failed(format!("{err:#}")),
                    Err(_) => RedemptionsState::Failed("failed to load redemptions".into()),
                };
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn reconnect(
        &mut self,
        channel: &str,
        channel_model: Entity<ChannelModel>,
        controller: Controller,
        cx: &mut Context<Self>,
    ) {
        self.channel_name = channel.to_owned();
        self.channel = channel_model.clone();
        self._channel_sub = cx.observe(&channel_model, |_, _, cx| cx.notify());
        self.controller = controller;
        self.updating_ids.clear();
        self.form_error = None;
        if self.active_tab == StreamToolsTab::Redemptions {
            self.refresh_redemptions(cx);
        } else {
            self.redemptions = RedemptionsState::Idle;
            cx.notify();
        }
    }

    #[cfg(test)]
    pub(super) fn set_tab_for_test(&mut self, tab: StreamToolsTab, cx: &mut Context<Self>) {
        self.active_tab = tab;
        cx.notify();
    }

    fn submit_poll(&mut self, cx: &mut Context<Self>) {
        let title = self.poll_title.read(cx).value().trim().to_string();
        if title.is_empty() {
            self.form_error = Some("Enter a poll question first.".into());
            cx.notify();
            return;
        }
        let choices: Vec<String> = self
            .poll_choices
            .iter()
            .map(|c| c.read(cx).value().trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if choices.len() < 2 {
            self.form_error = Some("Polls need at least 2 choices.".into());
            cx.notify();
            return;
        }
        let cost_raw = self.poll_points_cost.read(cx).value().trim().to_string();
        let cost = if cost_raw.is_empty() {
            None
        } else {
            match cost_raw.parse::<u64>() {
                Ok(v) if v > 0 => Some(v),
                _ => {
                    self.form_error = Some("Channel points cost must be a positive number.".into());
                    cx.notify();
                    return;
                }
            }
        };
        self.form_error = None;
        self.controller
            .create_poll(title, choices, self.poll_duration, cost);
        cx.notify();
    }

    fn submit_prediction(&mut self, cx: &mut Context<Self>) {
        let title = self.pred_title.read(cx).value().trim().to_string();
        if title.is_empty() {
            self.form_error = Some("Enter a prediction question first.".into());
            cx.notify();
            return;
        }
        let outcomes: Vec<String> = self
            .pred_outcomes
            .iter()
            .map(|o| o.read(cx).value().trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if outcomes.len() < 2 {
            self.form_error = Some("Predictions need at least 2 outcomes.".into());
            cx.notify();
            return;
        }
        self.form_error = None;
        self.controller
            .create_prediction(title, outcomes, self.pred_window);
        cx.notify();
    }

    fn resolve_redemption(
        &mut self,
        reward_id: String,
        redemption_id: String,
        fulfill: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.updating_ids.insert(redemption_id.clone()) {
            return;
        }
        self.form_error = None;
        let (tx, rx) = smol::channel::bounded(1);
        self.controller
            .update_redemption(reward_id, redemption_id.clone(), fulfill, tx);
        cx.spawn(async move |weak, cx| {
            let recv = rx.recv().await;
            let _ = weak.update(cx, |this, cx| {
                this.updating_ids.remove(&redemption_id);
                match recv {
                    Ok(Ok(())) => {
                        if let RedemptionsState::Loaded(ref mut list) = this.redemptions {
                            list.retain(|r| r.id != redemption_id);
                        }
                    }
                    Ok(Err(err)) => {
                        this.form_error = Some(format!("{err:#}"));
                    }
                    Err(_) => {
                        this.form_error = Some("failed to update redemption".into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn render_polls_tab(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let active_poll = match self
            .channel
            .read(cx)
            .activities
            .get(&(Platform::Twitch, ActivitySlot::Poll))
        {
            Some(StreamActivity::Poll(p)) if p.status == PollStatus::Active => Some(p.clone()),
            _ => None,
        };

        let mut col = v_flex().gap_4().w_full();
        if let Some(poll) = active_poll {
            let total: u64 = poll.choices.iter().map(|c| c.votes).sum();
            let pid_end = poll.id.clone();
            let pid_arch = poll.id.clone();
            let choices_ui: Vec<_> = poll
                .choices
                .iter()
                .map(|c| {
                    let ratio = if total > 0 {
                        c.votes as f32 / total as f32
                    } else {
                        0.0
                    };
                    let pct = (ratio * 100.0).round();
                    inline_option_bar(
                        ratio,
                        cx.theme().primary,
                        false,
                        c.title.clone(),
                        format!("{pct:.0}% · {}", c.votes),
                        None,
                        cx,
                    )
                })
                .collect();

            col = col.child(
                v_flex().gap_2().child(section_title("Live Poll")).child(
                    grouped_card()
                        .p_3()
                        .gap_2()
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    div()
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(SharedString::from(poll.title)),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(SharedString::from(format!("{total} votes"))),
                                ),
                        )
                        .children(choices_ui)
                        .child(
                            h_flex()
                                .justify_end()
                                .gap_2()
                                .pt_1()
                                .child(
                                    Button::new("st-end-poll")
                                        .label("End Poll")
                                        .outline()
                                        .xsmall()
                                        .compact()
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            this.controller.end_poll(pid_end.clone(), false);
                                        })),
                                )
                                .child(
                                    Button::new("st-arch-poll")
                                        .label("Archive")
                                        .ghost()
                                        .xsmall()
                                        .compact()
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            this.controller.end_poll(pid_arch.clone(), true);
                                        })),
                                ),
                        ),
                ),
            );
        }

        let durations = [60u32, 120, 300, 600];
        let mut dur_row = h_flex().gap_1().items_center();
        for secs in durations {
            let selected = self.poll_duration == secs;
            dur_row = dur_row.child(
                duration_chip(("st-poll-dur", secs), secs, selected, cx).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.poll_duration = secs;
                        cx.notify();
                    },
                )),
            );
        }

        col = col.child(
            v_flex().gap_2().child(section_title("New Poll")).child(
                grouped_card()
                    .child(
                        v_flex()
                            .p_3()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(cx.theme().muted_foreground)
                                    .child("Question & Options"),
                            )
                            .child(Input::new(&self.poll_title).small())
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .child(Input::new(&self.poll_choices[0]).small()),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .child(Input::new(&self.poll_choices[1]).small()),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .child(Input::new(&self.poll_choices[2]).small()),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .child(Input::new(&self.poll_choices[3]).small()),
                                    ),
                            ),
                    )
                    .child(card_divider())
                    .child(
                        h_flex()
                            .px_3()
                            .py_2()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .text_color(cx.theme().foreground)
                                    .child("Duration"),
                            )
                            .child(dur_row),
                    )
                    .child(card_divider())
                    .child(
                        h_flex()
                            .px_3()
                            .py_2()
                            .justify_between()
                            .items_center()
                            .gap_3()
                            .child(
                                v_flex()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .text_color(cx.theme().foreground)
                                            .child("Channel Points vote"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child("Leave empty to disable"),
                                    ),
                            )
                            .child(
                                div()
                                    .w(px(180.))
                                    .child(Input::new(&self.poll_points_cost).small()),
                            ),
                    )
                    .when_some(self.form_error.as_ref(), |c, err| {
                        c.child(card_divider()).child(
                            div()
                                .px_3()
                                .py_2()
                                .text_xs()
                                .text_color(cx.theme().danger)
                                .child(SharedString::from(err.clone())),
                        )
                    })
                    .child(card_divider())
                    .child(
                        h_flex().px_3().py_2().justify_end().child(
                            Button::new("st-start-poll")
                                .label("Start Poll")
                                .primary()
                                .small()
                                .compact()
                                .on_click(cx.listener(|this, _, _, cx| this.submit_poll(cx))),
                        ),
                    ),
            ),
        );
        col.into_any_element()
    }

    fn render_predictions_tab(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let active_pred = match self
            .channel
            .read(cx)
            .activities
            .get(&(Platform::Twitch, ActivitySlot::Prediction))
        {
            Some(StreamActivity::Prediction(p))
                if matches!(
                    p.status,
                    PredictionStatus::Active | PredictionStatus::Locked
                ) =>
            {
                Some(p.clone())
            }
            _ => None,
        };

        let mut col = v_flex().gap_4().w_full();
        if let Some(pred) = active_pred {
            let total_pts: u64 = pred.outcomes.iter().map(|o| o.channel_points).sum();
            let pid_lock = pred.id.clone();
            let pid_cancel = pred.id.clone();
            let outcomes_ui: Vec<_> = pred
                .outcomes
                .iter()
                .enumerate()
                .map(|(ix, o)| {
                    let color_hex = match o.color.as_str() {
                        "PINK" => 0xF5009B,
                        "BLUE" => 0x387AFF,
                        _ if ix % 2 == 0 => 0x387AFF,
                        _ => 0xF5009B,
                    };
                    let fill: gpui::Hsla = gpui::rgb(color_hex).into();
                    let ratio = if total_pts > 0 {
                        o.channel_points as f32 / total_pts as f32
                    } else {
                        0.0
                    };
                    inline_option_bar(
                        ratio,
                        fill,
                        false,
                        o.title.clone(),
                        format!("{} pts · {} users", o.channel_points, o.users),
                        Some(fill),
                        cx,
                    )
                })
                .collect();

            let mut actions = h_flex().justify_end().gap_1p5().flex_wrap().pt_1();
            if pred.status == PredictionStatus::Active {
                actions = actions.child(
                    Button::new("st-lock-pred")
                        .label("Lock Submissions")
                        .outline()
                        .xsmall()
                        .compact()
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.controller.lock_prediction(pid_lock.clone());
                        })),
                );
            } else {
                for (ix, o) in pred.outcomes.iter().enumerate() {
                    let pid = pred.id.clone();
                    let oid = o.id.clone();
                    actions = actions.child(
                        Button::new(("st-win-pred", ix))
                            .label(format!("Winner: {}", o.title))
                            .outline()
                            .xsmall()
                            .compact()
                            .on_click(cx.listener(move |this, _, _, _| {
                                this.controller.resolve_prediction(pid.clone(), oid.clone());
                            })),
                    );
                }
            }
            actions = actions.child(
                Button::new("st-cancel-pred")
                    .label("Refund")
                    .danger()
                    .xsmall()
                    .compact()
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.controller.cancel_prediction(pid_cancel.clone());
                    })),
            );

            col = col.child(
                v_flex()
                    .gap_2()
                    .child(section_title(if pred.status == PredictionStatus::Locked {
                        "Locked Prediction"
                    } else {
                        "Live Prediction"
                    }))
                    .child(
                        grouped_card()
                            .p_3()
                            .gap_2()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(SharedString::from(pred.title)),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(SharedString::from(format!("{total_pts} pts"))),
                                    ),
                            )
                            .children(outcomes_ui)
                            .child(actions),
                    ),
            );
        }

        let windows = [60u32, 120, 300, 600];
        let mut win_row = h_flex().gap_1().items_center();
        for secs in windows {
            let selected = self.pred_window == secs;
            win_row = win_row.child(
                duration_chip(("st-pred-win", secs), secs, selected, cx).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.pred_window = secs;
                        cx.notify();
                    },
                )),
            );
        }

        col = col.child(
            v_flex()
                .gap_2()
                .child(section_title("New Prediction"))
                .child(
                    grouped_card()
                        .child(
                            v_flex()
                                .p_3()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(cx.theme().muted_foreground)
                                        .child("Question & Outcomes"),
                                )
                                .child(Input::new(&self.pred_title).small())
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex_1()
                                                .child(Input::new(&self.pred_outcomes[0]).small()),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .child(Input::new(&self.pred_outcomes[1]).small()),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex_1()
                                                .child(Input::new(&self.pred_outcomes[2]).small()),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .child(Input::new(&self.pred_outcomes[3]).small()),
                                        ),
                                ),
                        )
                        .child(card_divider())
                        .child(
                            h_flex()
                                .px_3()
                                .py_2()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .text_color(cx.theme().foreground)
                                        .child("Submission window"),
                                )
                                .child(win_row),
                        )
                        .when_some(self.form_error.as_ref(), |c, err| {
                            c.child(card_divider()).child(
                                div()
                                    .px_3()
                                    .py_2()
                                    .text_xs()
                                    .text_color(cx.theme().danger)
                                    .child(SharedString::from(err.clone())),
                            )
                        })
                        .child(card_divider())
                        .child(
                            h_flex().px_3().py_2().justify_end().child(
                                Button::new("st-start-pred")
                                    .label("Start Prediction")
                                    .primary()
                                    .small()
                                    .compact()
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.submit_prediction(cx)),
                                    ),
                            ),
                        ),
                ),
        );
        col.into_any_element()
    }

    fn render_redemptions_tab(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let header_bar = h_flex()
            .w_full()
            .justify_between()
            .items_center()
            .child(section_title("Pending Queue"))
            .child(
                Button::new("st-refresh-redemptions")
                    .label("Refresh")
                    .outline()
                    .xsmall()
                    .compact()
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_redemptions(cx))),
            );

        let card_content: gpui::AnyElement = match &self.redemptions {
            RedemptionsState::Idle | RedemptionsState::Loading => div()
                .p_4()
                .text_size(px(13.))
                .text_color(cx.theme().muted_foreground)
                .child("Loading pending redemptions…")
                .into_any_element(),
            RedemptionsState::Failed(err) => div()
                .p_4()
                .text_size(px(13.))
                .text_color(cx.theme().danger)
                .child(SharedString::from(err.clone()))
                .into_any_element(),
            RedemptionsState::Loaded(list) if list.is_empty() => div()
                .p_4()
                .text_size(px(13.))
                .text_color(cx.theme().muted_foreground)
                .child("No unfulfilled Channel Points redemptions.")
                .into_any_element(),
            RedemptionsState::Loaded(list) => {
                let mut rows = v_flex().w_full();
                for (ix, r) in list.iter().enumerate() {
                    if ix > 0 {
                        rows = rows.child(card_divider());
                    }
                    let busy = self.updating_ids.contains(&r.id);
                    let rid_complete = r.reward_id.clone();
                    let id_complete = r.id.clone();
                    let rid_refund = r.reward_id.clone();
                    let id_refund = r.id.clone();
                    let user_label = if r.user_name.is_empty() {
                        r.user_login.clone()
                    } else {
                        r.user_name.clone()
                    };
                    rows = rows.child(
                        h_flex()
                            .px_3()
                            .py_2()
                            .justify_between()
                            .items_center()
                            .gap_3()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .text_size(px(13.))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(cx.theme().foreground)
                                                    .child(SharedString::from(
                                                        r.reward_title.clone(),
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .px_1p5()
                                                    .rounded_sm()
                                                    .bg(cx.theme().secondary)
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(SharedString::from(format!(
                                                        "{} pts",
                                                        r.reward_cost
                                                    ))),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(SharedString::from(format!(
                                                "Redeemed by {user_label}"
                                            ))),
                                    )
                                    .when(!r.user_input.is_empty(), |card| {
                                        card.child(
                                            div()
                                                .text_size(px(12.5))
                                                .text_color(cx.theme().foreground)
                                                .child(SharedString::from(r.user_input.clone())),
                                        )
                                    }),
                            )
                            .child(
                                h_flex()
                                    .flex_none()
                                    .gap_1p5()
                                    .child(
                                        Button::new(("st-fulfill", ix))
                                            .label("Complete")
                                            .primary()
                                            .xsmall()
                                            .compact()
                                            .disabled(busy)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.resolve_redemption(
                                                    rid_complete.clone(),
                                                    id_complete.clone(),
                                                    true,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        Button::new(("st-refund", ix))
                                            .label("Refund")
                                            .outline()
                                            .xsmall()
                                            .compact()
                                            .disabled(busy)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.resolve_redemption(
                                                    rid_refund.clone(),
                                                    id_refund.clone(),
                                                    false,
                                                    cx,
                                                );
                                            })),
                                    ),
                            ),
                    );
                }
                rows.into_any_element()
            }
        };

        v_flex()
            .gap_2()
            .w_full()
            .child(header_bar)
            .when_some(self.form_error.as_ref(), |col, err| {
                col.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().danger)
                        .child(SharedString::from(err.clone())),
                )
            })
            .child(grouped_card().child(card_content))
            .into_any_element()
    }
}

impl Render for StreamToolsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::stale_hover::clear(window, cx);

        let rail: Vec<_> = StreamToolsTab::ALL
            .into_iter()
            .map(|tab| {
                let is_sel = self.active_tab == tab;
                h_flex()
                    .id(("st-tab", tab as usize))
                    .w_full()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .text_size(px(13.))
                    .when(is_sel, |s| {
                        s.bg(cx.theme().secondary).font_weight(FontWeight::MEDIUM)
                    })
                    .when(!is_sel, |s| s.text_color(cx.theme().muted_foreground))
                    .hover(|s| s.bg(cx.theme().secondary))
                    .child(Icon::new(tab.icon()).size(px(15.)).text_color(if is_sel {
                        cx.theme().foreground
                    } else {
                        cx.theme().muted_foreground
                    }))
                    .child(tab.title())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.active_tab = tab;
                        this.form_error = None;
                        if tab == StreamToolsTab::Redemptions {
                            this.refresh_redemptions(cx);
                        } else {
                            cx.notify();
                        }
                    }))
            })
            .collect();

        let body = match self.active_tab {
            StreamToolsTab::Polls => self.render_polls_tab(cx),
            StreamToolsTab::Predictions => self.render_predictions_tab(cx),
            StreamToolsTab::Redemptions => self.render_redemptions_tab(cx),
        };

        h_flex()
            .size_full()
            .items_stretch()
            .bg(gpui::rgb(render::panel_bg()))
            .text_color(cx.theme().foreground)
            .child(
                v_flex()
                    .flex_none()
                    .w(px(148.))
                    .h_full()
                    .gap_0p5()
                    .p_2()
                    .bg(cx.theme().sidebar)
                    .border_r_1()
                    .border_color(cx.theme().sidebar_border)
                    .children(rail)
                    .child(
                        div()
                            .mt_auto()
                            .px_2()
                            .py_1()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .truncate()
                            .child(SharedString::from(self.channel_name.clone())),
                    ),
            )
            .child(
                div()
                    .id("st-body-scroll")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_y_scrollbar()
                    .px_5()
                    .py_4()
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(px(520.))
                            .gap_4()
                            .child(
                                div()
                                    .text_size(px(17.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(self.active_tab.title()),
                            )
                            .child(body),
                    ),
            )
    }
}

fn section_title(text: &str) -> gpui::AnyElement {
    div()
        .font_weight(FontWeight::SEMIBOLD)
        .text_size(px(11.))
        .text_color(gpui::rgb(render::offline_text()))
        .child(SharedString::from(text.to_uppercase()))
        .into_any_element()
}

fn grouped_card() -> gpui::Div {
    v_flex()
        .w_full()
        .rounded_lg()
        .border_1()
        .border_color(gpui::rgb(render::panel_border()))
        .bg(render::row_hover())
        .overflow_hidden()
}

fn card_divider() -> gpui::AnyElement {
    div()
        .h(px(1.))
        .w_full()
        .bg(gpui::rgb(render::panel_border()))
        .into_any_element()
}

fn duration_chip(
    id: (&'static str, u32),
    secs: u32,
    selected: bool,
    cx: &gpui::App,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .px_2()
        .py_0p5()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .text_size(px(12.))
        .cursor_pointer()
        .when(selected, |d| {
            d.bg(cx.theme().accent)
                .text_color(cx.theme().accent_foreground)
        })
        .hover(|d| d.bg(cx.theme().accent.opacity(0.7)))
        .child(SharedString::from(format!("{secs}s")))
}

impl ChatView {
    pub(super) fn open_stream_tools(&mut self, cx: &mut Context<Self>) {
        if self.config.twitch_channel.is_empty() {
            return;
        }
        if !self.channel.read(cx).is_broadcaster(Platform::Twitch) {
            self.controller
                .notice("Stream Tools are available on your own Twitch channel only.");
            return;
        }
        if let Some(handle) = self.stream_tools_window
            && child_window::focus_existing(
                handle,
                Some(&format!("Stream Tools - {}", self.config.twitch_channel)),
                cx,
            )
        {
            if let Some(content) = self.stream_tools_view.as_ref().and_then(|v| v.upgrade()) {
                content.update(cx, |this, cx| this.refresh_redemptions(cx));
            }
            return;
        }
        if self.stream_tools_opening {
            return;
        }
        self.stream_tools_opening = true;
        let view = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            Self::show_stream_tools_window(view, cx).await;
        })
        .detach();
    }

    pub(super) fn refresh_stream_tools_redemptions(&self, cx: &mut App) {
        if let Some(content) = self.stream_tools_view.as_ref().and_then(|v| v.upgrade()) {
            content.update(cx, |this, cx| this.refresh_redemptions(cx));
        }
    }

    async fn show_stream_tools_window(view: gpui::WeakEntity<Self>, cx: &mut gpui::AsyncApp) {
        let next = cx.update(|cx| {
            let view_entity = view.upgrade()?;
            let (channel_name, is_broadcaster, existing_window, existing_view, parent_window) = {
                let v = view_entity.read(cx);
                (
                    v.config.twitch_channel.clone(),
                    v.channel.read(cx).is_broadcaster(Platform::Twitch),
                    v.stream_tools_window,
                    v.stream_tools_view.as_ref().and_then(|c| c.upgrade()),
                    v.parent_window,
                )
            };
            if channel_name.is_empty() || !is_broadcaster {
                view_entity.update(cx, |this, _| this.stream_tools_opening = false);
                return None;
            }
            let title = format!("Stream Tools - {channel_name}");
            if let Some(handle) = existing_window
                && child_window::focus_existing(handle, Some(&title), cx)
            {
                if let Some(content) = existing_view {
                    content.update(cx, |this, cx| this.refresh_redemptions(cx));
                }
                view_entity.update(cx, |this, _| this.stream_tools_opening = false);
                return None;
            }
            Some((channel_name, title, parent_window, view_entity))
        });
        let Some((opened_channel, title, parent_window, view_entity)) = next else {
            return;
        };
        let host = view_entity.clone();
        let Ok((handle, content)) = child_window::open_owned(
            &title,
            STREAM_TOOLS_SIZE,
            STREAM_TOOLS_MIN,
            parent_window,
            None,
            move |window, cx| StreamToolsView::new(&host, window, cx),
            cx,
        )
        .await
        else {
            cx.update(|cx| {
                if let Some(view_entity) = view.upgrade() {
                    view_entity.update(cx, |this, _| this.stream_tools_opening = false);
                }
            });
            return;
        };
        cx.update(|cx| {
            let Some(view_entity) = view.upgrade() else {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
                return;
            };
            let (current_channel, is_broadcaster, channel_model, controller) =
                view_entity.update(cx, |this, cx| {
                    this.stream_tools_opening = false;
                    (
                        this.config.twitch_channel.clone(),
                        this.channel.read(cx).is_broadcaster(Platform::Twitch),
                        this.channel.clone(),
                        this.controller.clone(),
                    )
                });
            if current_channel.is_empty() || !is_broadcaster {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
                return;
            }
            if current_channel != opened_channel {
                let new_title = format!("Stream Tools - {current_channel}");
                let _ = handle.update(cx, |_, window, _| window.set_window_title(&new_title));
                content.update(cx, |this, cx| {
                    this.reconnect(&current_channel, channel_model, controller, cx);
                });
            }
            view_entity.update(cx, |this, cx| {
                this.stream_tools_window = Some(handle);
                this.stream_tools_view = Some(content.downgrade());
                cx.observe_release(&content, move |this, _, _| {
                    if this.stream_tools_window == Some(handle) {
                        this.stream_tools_window = None;
                        this.stream_tools_view = None;
                    }
                })
                .detach();
            });
        });
    }
}
