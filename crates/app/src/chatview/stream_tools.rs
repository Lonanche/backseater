use bks_core::Platform;
use bks_platform::{ActivitySlot, PollStatus, PredictionStatus, StreamActivity};
use gpui::prelude::*;
use gpui::{App, Context, Entity, FontWeight, ScrollHandle, SharedString, Window, div, px, size};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputState};
use gpui_component::{ActiveTheme, Disableable, IconName, Sizable, h_flex, v_flex};

use super::ChatView;
use super::activity::inline_option_bar;
use crate::channel_store::{ChannelEvent, ChannelModel};
use crate::child_window;
use crate::controller::Controller;
use crate::render;
use crate::settings_ui::widgets::{
    card_divider, rail_item, section_title, setting_card, setting_row, sidebar_shell,
};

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
    scroll: ScrollHandle,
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
        let _channel_sub = Self::subscribe_channel(&channel, cx);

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
            scroll: ScrollHandle::new(),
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

    fn subscribe_channel(
        channel: &Entity<ChannelModel>,
        cx: &mut Context<Self>,
    ) -> gpui::Subscription {
        cx.subscribe(channel, |_, _, event: &ChannelEvent, cx| {
            if matches!(
                event,
                ChannelEvent::ActivityChanged | ChannelEvent::RedemptionsChanged
            ) {
                cx.notify();
            }
        })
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
        self._channel_sub = Self::subscribe_channel(&channel_model, cx);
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
                    setting_card()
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
                setting_card()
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
                    .child(setting_row("Duration", None, dur_row.into_any_element()))
                    .child(card_divider())
                    .child(setting_row(
                        "Channel Points vote",
                        Some("Leave empty to disable"),
                        div()
                            .w(px(180.))
                            .child(Input::new(&self.poll_points_cost).small())
                            .into_any_element(),
                    ))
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
                        setting_card()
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
                    setting_card()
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
                        .child(setting_row(
                            "Submission window",
                            None,
                            win_row.into_any_element(),
                        ))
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
            .child(setting_card().child(card_content))
            .into_any_element()
    }
}

impl Render for StreamToolsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rail: Vec<gpui::AnyElement> = StreamToolsTab::ALL
            .into_iter()
            .map(|tab| {
                rail_item(
                    ("st-tab", tab as usize),
                    tab.icon(),
                    tab.title(),
                    self.active_tab == tab,
                    cx,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.active_tab = tab;
                    this.form_error = None;
                    this.scroll.set_offset(gpui::point(px(0.), px(0.)));
                    if tab == StreamToolsTab::Redemptions {
                        this.refresh_redemptions(cx);
                    } else {
                        cx.notify();
                    }
                }))
                .into_any_element()
            })
            .collect();

        let body = match self.active_tab {
            StreamToolsTab::Polls => self.render_polls_tab(cx),
            StreamToolsTab::Predictions => self.render_predictions_tab(cx),
            StreamToolsTab::Redemptions => self.render_redemptions_tab(cx),
        };

        let footer = div()
            .mt_auto()
            .px_2()
            .py_1()
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .truncate()
            .child(SharedString::from(self.channel_name.clone()))
            .into_any_element();

        sidebar_shell(
            rail,
            Some(footer),
            self.active_tab.title(),
            body,
            "st-body-scroll",
            &self.scroll,
            cx,
        )
        .bg(gpui::rgb(render::panel_bg()))
        .text_color(cx.theme().foreground)
    }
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
        let opened_channel = self.config.twitch_channel.clone();
        let title = format!("Stream Tools - {opened_channel}");
        let host = cx.entity();
        child_window::ChildWindowSlot::open_or_focus(
            self,
            |this| &mut this.stream_tools,
            child_window::ChildWindowSpec {
                title,
                size: STREAM_TOOLS_SIZE,
                min_size: STREAM_TOOLS_MIN,
                parent: self.parent_window,
                persist: None,
            },
            (),
            |_, _, content, (), cx| {
                content.update(cx, |this, cx| this.refresh_redemptions(cx));
            },
            move |(), window, cx| StreamToolsView::new(&host, window, cx),
            move |host_entity, handle, content, _, cx| {
                let (current_channel, is_broadcaster, channel_model, controller) = {
                    let h = host_entity.read(cx);
                    (
                        h.config.twitch_channel.clone(),
                        h.channel.read(cx).is_broadcaster(Platform::Twitch),
                        h.channel.clone(),
                        h.controller.clone(),
                    )
                };
                if current_channel.is_empty() || !is_broadcaster {
                    host_entity.update(cx, |this, cx| this.stream_tools.close(cx));
                    return;
                }
                if current_channel != opened_channel {
                    let new_title = format!("Stream Tools - {current_channel}");
                    let _ = handle.update(cx, |_, window, _| window.set_window_title(&new_title));
                    content.update(cx, |this, cx| {
                        this.reconnect(&current_channel, channel_model, controller, cx);
                    });
                }
            },
            cx,
        );
    }

    pub(super) fn refresh_stream_tools_redemptions(&self, cx: &mut App) {
        if let Some(content) = self.stream_tools.view() {
            content.update(cx, |this, cx| this.refresh_redemptions(cx));
        }
    }
}
