//! Broadcaster Stream Tools actions (Twitch Polls, Predictions, Channel Points
//! redemptions).

use bks_platform::ChatEvent;

use super::Controller;

impl Controller {
    /// Creates a Twitch poll on the broadcaster's own channel.
    pub fn create_poll(
        &self,
        title: String,
        choices: Vec<String>,
        duration_secs: u32,
        channel_points_per_vote: Option<u64>,
    ) {
        let this = self.clone();
        self.rt.spawn(async move {
            let Some(actions) = this.twitch_actions_or_hint().await else {
                return;
            };
            if !this.require_own_twitch_channel("Polls") {
                return;
            }
            match actions
                .create_poll(&title, &choices, duration_secs, channel_points_per_vote)
                .await
            {
                Ok(poll) => {
                    let _ = this
                        .events
                        .send(ChatEvent::Activity(Box::new(
                            bks_platform::ActivityUpdate {
                                platform: bks_core::Platform::Twitch,
                                slot: bks_platform::ActivitySlot::Poll,
                                activity: Some(bks_platform::StreamActivity::Poll(poll)),
                            },
                        )))
                        .await;
                }
                Err(err) => this.notice(format!("{err:#}")),
            }
        });
    }

    /// Ends (`archive = false` -> `TERMINATED`) or archives (`archive = true`) the
    /// broadcaster's active Twitch poll.
    pub fn end_poll(&self, poll_id: String, archive: bool) {
        let this = self.clone();
        self.rt.spawn(async move {
            let Some(actions) = this.twitch_actions_or_hint().await else {
                return;
            };
            if !this.require_own_twitch_channel("Ending polls") {
                return;
            }
            match actions.end_poll(&poll_id, archive).await {
                Ok(poll) => {
                    let _ = this
                        .events
                        .send(ChatEvent::Activity(Box::new(
                            bks_platform::ActivityUpdate {
                                platform: bks_core::Platform::Twitch,
                                slot: bks_platform::ActivitySlot::Poll,
                                activity: Some(bks_platform::StreamActivity::Poll(poll)),
                            },
                        )))
                        .await;
                }
                Err(err) => this.notice(format!("{err:#}")),
            }
        });
    }

    /// Creates a Twitch prediction on the broadcaster's own channel.
    pub fn create_prediction(
        &self,
        title: String,
        outcomes: Vec<String>,
        prediction_window_secs: u32,
    ) {
        let this = self.clone();
        self.rt.spawn(async move {
            let Some(actions) = this.twitch_actions_or_hint().await else {
                return;
            };
            if !this.require_own_twitch_channel("Predictions") {
                return;
            }
            match actions
                .create_prediction(&title, &outcomes, prediction_window_secs)
                .await
            {
                Ok(pred) => {
                    let _ = this
                        .events
                        .send(ChatEvent::Activity(Box::new(
                            bks_platform::ActivityUpdate {
                                platform: bks_core::Platform::Twitch,
                                slot: bks_platform::ActivitySlot::Prediction,
                                activity: Some(bks_platform::StreamActivity::Prediction(pred)),
                            },
                        )))
                        .await;
                }
                Err(err) => this.notice(format!("{err:#}")),
            }
        });
    }

    /// Locks submissions on a Twitch prediction (`status = "LOCKED"`).
    pub fn lock_prediction(&self, prediction_id: String) {
        self.patch_prediction(prediction_id, "LOCKED", None);
    }

    /// Resolves a Twitch prediction by declaring `winning_outcome_id`.
    pub fn resolve_prediction(&self, prediction_id: String, winning_outcome_id: String) {
        self.patch_prediction(prediction_id, "RESOLVED", Some(winning_outcome_id));
    }

    /// Cancels and refunds all points in a Twitch prediction.
    pub fn cancel_prediction(&self, prediction_id: String) {
        self.patch_prediction(prediction_id, "CANCELED", None);
    }

    fn patch_prediction(
        &self,
        prediction_id: String,
        status: &'static str,
        winning_outcome_id: Option<String>,
    ) {
        let this = self.clone();
        self.rt.spawn(async move {
            let Some(actions) = this.twitch_actions_or_hint().await else {
                return;
            };
            if !this.require_own_twitch_channel("Updating predictions") {
                return;
            }
            match actions
                .update_prediction(&prediction_id, status, winning_outcome_id.as_deref())
                .await
            {
                Ok(pred) => {
                    let _ = this
                        .events
                        .send(ChatEvent::Activity(Box::new(
                            bks_platform::ActivityUpdate {
                                platform: bks_core::Platform::Twitch,
                                slot: bks_platform::ActivitySlot::Prediction,
                                activity: Some(bks_platform::StreamActivity::Prediction(pred)),
                            },
                        )))
                        .await;
                }
                Err(err) => this.notice(format!("{err:#}")),
            }
        });
    }

    /// Fetches unfulfilled custom reward redemptions for the broadcaster's Stream Tools tab.
    pub fn fetch_pending_redemptions(
        &self,
        reply: smol::channel::Sender<anyhow::Result<Vec<bks_twitch::CustomRewardRedemption>>>,
    ) {
        let this = self.clone();
        self.rt.spawn(async move {
            if !this.is_own_twitch_channel() {
                let _ = reply
                    .send(Err(anyhow::anyhow!(
                        "Stream Tools redemptions require your own Twitch channel"
                    )))
                    .await;
                return;
            }
            let Some(actions) = this.session.twitch_actions().await else {
                let _ = reply
                    .send(Err(anyhow::anyhow!("log in to Twitch first")))
                    .await;
                return;
            };
            let res = actions.pending_redemptions().await;
            let _ = reply.send(res).await;
        });
    }

    /// Marks a Channel Points redemption fulfilled (`true`) or refunded (`false`).
    pub fn update_redemption(
        &self,
        reward_id: String,
        redemption_id: String,
        fulfill: bool,
        reply: smol::channel::Sender<anyhow::Result<()>>,
    ) {
        let this = self.clone();
        self.rt.spawn(async move {
            if !this.is_own_twitch_channel() {
                let _ = reply
                    .send(Err(anyhow::anyhow!(
                        "Stream Tools redemptions require your own Twitch channel"
                    )))
                    .await;
                return;
            }
            let Some(actions) = this.session.twitch_actions().await else {
                let _ = reply
                    .send(Err(anyhow::anyhow!("log in to Twitch first")))
                    .await;
                return;
            };
            let res = actions
                .update_redemption_status(&reward_id, &redemption_id, fulfill)
                .await;
            let _ = reply.send(res).await;
        });
    }
}
