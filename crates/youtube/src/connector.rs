//! Anonymous YouTube live-chat connector over InnerTube.
//!
//! [`YouTubeSource`] implements [`ChatSource`]. On `join` it spawns a task that:
//! 1. resolves the tab's source (handle / URL / video) to a *currently live*
//!    video id ([`crate::resolve`]), retrying with backoff while offline;
//! 2. bootstraps an InnerTube context ([`crate::api`]);
//! 3. POSTs `youtubei/v1/next` to get the initial live-chat continuation token
//!    plus the stream title / owner channel id / start time;
//! 4. long-polls `get_live_chat`, honoring each response's `timeoutMs`, turning
//!    chat items into [`ChatEvent`]s via [`crate::builder`].
//!
//! There is no push socket (unlike Kick's Pusher) — the browser itself polls, so
//! we do too. A dropped/expired continuation re-runs step 3; a stream ending
//! sends an offline `Live` event and returns to step 1 to wait for the next.

use async_trait::async_trait;
use std::time::Duration;

use bks_core::{BoundedSet, Platform};
use bks_platform::transport::{OutageTracker, ReconnectPolicy, sleep_or_closed, until_closed};
use bks_platform::{ChannelMeta, ChatEvent, ChatSink, ChatSource, ChatStream};
use chrono::Utc;
use serde_json::{Value, json};

use crate::api::{GET_LIVE_CHAT_URL, InnertubeContext, NEXT_URL, PLAYER_URL, UPDATED_METADATA_URL};
use crate::builder::{item_to_event, parse_runs_text};

/// Base delay before re-checking a channel that isn't live yet.
const OFFLINE_RETRY: Duration = Duration::from_secs(15);
const MAX_OFFLINE_RETRY: Duration = Duration::from_secs(60);
/// Floor and ceiling for the server-provided poll delay.
const MIN_POLL_DELAY: Duration = Duration::from_millis(1000);
const MAX_POLL_DELAY: Duration = Duration::from_secs(30);
/// How often to refresh the concurrent-viewer count while live.
const VIEWER_POLL: Duration = Duration::from_secs(30);

/// Anonymous YouTube connector. Each `join` resolves the source and runs its own
/// InnerTube poll loop; events reach the UI only through the returned stream.
#[derive(Default)]
pub struct YouTubeSource;

impl YouTubeSource {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ChatSource for YouTubeSource {
    async fn join(&self, channel: &str) -> anyhow::Result<ChatStream> {
        let channel = channel.trim().to_string();
        let (tx, rx) = bks_platform::chat_channel();

        tokio::spawn(async move {
            if let Some(Err(err)) = until_closed(&tx, run(channel, tx.clone())).await {
                let _ = tx
                    .send(ChatEvent::Error(format!("youtube failed: {err:#}")))
                    .await;
            }
        });

        Ok(rx)
    }
}

/// The outer loop: resolve → connect → poll, waiting for the stream to be live
/// and reconnecting when a live session ends. Returns only when the UI drops the
/// stream (a send error).
fn offline_backoff(attempt: u32) -> Duration {
    let shift = attempt.min(2);
    (OFFLINE_RETRY * (1 << shift)).min(MAX_OFFLINE_RETRY)
}

async fn run(source: String, tx: ChatSink) -> anyhow::Result<()> {
    // The `Channel` meta (for emote loading) is emitted once, keyed on the owner
    // channel id we learn on the first successful `next`. We (re)send it each live
    // session in case the owner id wasn't known before.
    //
    // The offline status (with the "last live …" info scraped from the /streams
    // tab) is sent once per offline stretch — on the first failed resolve and on a
    // stream ending — not on every retry poll, so waiting offline costs no extra
    // requests.
    let fixed_video = crate::resolve::extract_video_id(&source).is_some();
    let mut fixed_was_live = false;
    let mut fixed_ended_once = false;
    let mut offline_sent = false;
    let mut offline_attempt: u32 = 0;
    let mut outage = OutageTracker::new(ReconnectPolicy::new(Duration::from_secs(30)));
    loop {
        let video_id = match crate::resolve::resolve_live_video_id(&source).await {
            Some(id) => id,
            None => {
                // Not live (or resolution failed). Wait with gentle backoff,
                // then retry — no chat until then.
                if !offline_sent {
                    offline_sent = true;
                    let last = crate::streams::fetch_last_stream(&source).await;
                    let _ = tx.send(offline_live(last)).await;
                }
                let wait = offline_backoff(offline_attempt);
                offline_attempt = offline_attempt.saturating_add(1);
                if sleep_or_closed(&tx, wait).await {
                    return Ok(());
                }
                continue;
            }
        };

        let started = tokio::time::Instant::now();
        let mut went_live = false;
        let outcome = watch_live_chat(&source, &video_id, &tx, &mut went_live).await;
        if went_live {
            offline_sent = false;
            offline_attempt = 0;
            fixed_was_live = true;
            fixed_ended_once = false;
        }
        match outcome {
            Ok(Outcome::StreamEnded) => {
                outage.reset();
                // On a fixed video, a transient continuation expiry or
                // scheduled → live transition can yield null liveChatContinuation
                // once while the broadcast is live; re-probe `next` before
                // declaring the video permanently offline.
                if fixed_video && !fixed_ended_once {
                    fixed_ended_once = true;
                    if sleep_or_closed(&tx, OFFLINE_RETRY).await {
                        return Ok(());
                    }
                    continue;
                }
                if !offline_sent {
                    offline_sent = true;
                    let last = crate::streams::fetch_last_stream(&source).await;
                    let _ = tx.send(offline_live(last)).await;
                }
                if fixed_video && fixed_was_live {
                    tx.closed().await;
                    return Ok(());
                }
                if sleep_or_closed(&tx, OFFLINE_RETRY).await {
                    return Ok(());
                }
            }
            Ok(Outcome::NotLive) => {
                outage.reset();
                // No live chat continuation yet: could be an ended VOD or an
                // upcoming scheduled broadcast. Emit offline once and poll
                // slowly for fixed videos so scheduled streams still connect.
                if !offline_sent {
                    offline_sent = true;
                    let last = crate::streams::fetch_last_stream(&source).await;
                    let _ = tx.send(offline_live(last)).await;
                }
                if fixed_video && fixed_was_live {
                    tx.closed().await;
                    return Ok(());
                }
                let wait = if fixed_video {
                    MAX_OFFLINE_RETRY
                } else {
                    let w = offline_backoff(offline_attempt);
                    offline_attempt = offline_attempt.saturating_add(1);
                    w
                };
                if sleep_or_closed(&tx, wait).await {
                    return Ok(());
                }
            }
            Ok(Outcome::Stopped) => return Ok(()),
            Err(err) => {
                tracing::warn!("youtube live chat error for {source}: {err:#}");
                let held = if went_live {
                    started.elapsed()
                } else {
                    Duration::ZERO
                };
                let decision = outage.on_disconnect(held, true);
                if sleep_or_closed(&tx, decision.delay).await {
                    return Ok(());
                }
            }
        }
    }
}

/// Why the inner watch loop returned.
enum Outcome {
    /// A live session ran and ended (continuation gone, broadcast offline).
    StreamEnded,
    /// The video currently has no live chat (VOD, ended, or upcoming stream).
    NotLive,
    /// The UI dropped the stream; stop entirely.
    Stopped,
}

/// Connects to one live session and polls its chat until it ends or the UI drops.
async fn watch_live_chat(
    source: &str,
    video_id: &str,
    tx: &ChatSink,
    went_live: &mut bool,
) -> anyhow::Result<Outcome> {
    let ctx = InnertubeContext::shared().await?;

    // `next` gives the initial continuation + live metadata.
    let next = match ctx
        .post(NEXT_URL, video_id, json!({ "videoId": video_id }))
        .await
    {
        Ok(next) => next,
        Err(err) => {
            InnertubeContext::invalidate_if_rejected(&ctx, &err).await;
            return Err(err);
        }
    };

    let live_chat_renderer =
        &next["contents"]["twoColumnWatchNextResults"]["conversationBar"]["liveChatRenderer"];
    let Some(continuation) = initial_continuation(live_chat_renderer) else {
        // No live chat continuation → VOD, ended, or scheduled/upcoming stream.
        return Ok(Outcome::NotLive);
    };

    let owner_id = live_owner_channel_id(&next).unwrap_or_default();
    let title = live_title(&next);
    // `next` rarely carries the microformat; the `player` endpoint's
    // `liveBroadcastDetails.startTimestamp` is the reliable source for the
    // tooltip's uptime readout. One extra request per live session.
    let mut started_at = live_started_at(&next);
    if started_at.is_none() {
        started_at = player_started_at(&ctx, video_id).await;
    }

    // Channel identity (for emote loading) + a live notice with the metadata.
    if tx
        .send(ChatEvent::Channel(ChannelMeta {
            platform: Platform::YouTube,
            id: owner_id,
            name: source.to_string(),
        }))
        .await
        .is_err()
    {
        return Ok(Outcome::Stopped);
    }
    *went_live = true;
    let watch_link = Some(format!("https://www.youtube.com/watch?v={video_id}"));
    let _ = tx
        .send(ChatEvent::Live(Box::new(bks_platform::LiveEvent {
            platform: Platform::YouTube,
            historical: false,
            live: true,
            title: title.clone(),
            game: String::new(),
            started_at,
            last_stream: None,
            // The stream's own watch link — a YouTube live is a specific video, so
            // the tab tooltip can open it directly instead of the channel page.
            link: watch_link.clone(),
        })))
        .await;

    // The send/moderate actions target this video's chat (cleared on drop too,
    // so cancelling this future on tab close never leaks a stale video id).
    struct LiveVideoGuard<'a>(&'a str);
    impl Drop for LiveVideoGuard<'_> {
        fn drop(&mut self) {
            crate::seen::set_live_video(self.0, None);
        }
    }
    crate::seen::set_live_video(source, Some(video_id));
    let _live_guard = LiveVideoGuard(source);

    // Run metadata polling concurrently so a slow `updated_metadata` call
    // never stalls live chat message delivery. `JoinSet` aborts the poller on
    // drop if `watch_live_chat` is cancelled.
    let mut viewer_tasks = tokio::task::JoinSet::new();
    {
        let ctx = ctx.clone();
        let source = source.to_string();
        let video_id = video_id.to_string();
        let tx = tx.clone();
        let mut current_title = title;
        viewer_tasks.spawn(async move {
            let mut viewers: Option<u64> = None;
            loop {
                let Some(result) = until_closed(&tx, fetch_live_metadata(&ctx, &video_id)).await
                else {
                    break;
                };
                if let Some((fetched_viewers, fetched_title)) = result {
                    tracing::debug!("youtube viewer count for {source}: {fetched_viewers:?}");
                    if viewers != fetched_viewers {
                        viewers = fetched_viewers;
                        if tx
                            .send(ChatEvent::Viewers {
                                platform: Platform::YouTube,
                                count: viewers,
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    if let Some(new_title) = fetched_title {
                        if current_title.is_empty() {
                            current_title = new_title;
                        } else if new_title != current_title {
                            current_title = new_title.clone();
                            if tx
                                .send(ChatEvent::PlatformNotice {
                                    platform: Platform::YouTube,
                                    text: format!("Stream title updated — {new_title}"),
                                })
                                .await
                                .is_err()
                            {
                                break;
                            }
                            if tx
                                .send(ChatEvent::Live(Box::new(bks_platform::LiveEvent {
                                    platform: Platform::YouTube,
                                    historical: false,
                                    live: true,
                                    title: new_title,
                                    game: String::new(),
                                    started_at,
                                    last_stream: None,
                                    link: watch_link.clone(),
                                })))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
                if sleep_or_closed(&tx, VIEWER_POLL).await {
                    break;
                }
            }
        });
    }

    let outcome = poll_live_chat(source, video_id, &ctx, continuation, tx).await;
    viewer_tasks.shutdown().await;
    if let Err(err) = &outcome {
        InnertubeContext::invalidate_if_rejected(&ctx, err).await;
    }
    outcome
}

/// The chat poll loop of one live session (see [`watch_live_chat`]).
async fn poll_live_chat(
    source: &str,
    video_id: &str,
    ctx: &InnertubeContext,
    mut continuation: String,
    tx: &ChatSink,
) -> anyhow::Result<Outcome> {
    const MAX_SEEN_IDS: usize = 10_000;
    let mut seen = BoundedSet::new(MAX_SEEN_IDS);
    // Skip the first page's backlog so we don't dump a wall of old messages on
    // join. History interleaving is handled elsewhere.
    let mut skip_backlog = true;
    // `next`'s initial continuation defaults to "Top chat" (filtered), and its
    // own `subMenuItems` only carry stub tokens without the chat id (400 on
    // `get_live_chat`). Once the first `get_live_chat` response lands with real
    // view-selector tokens, we switch to unfiltered "Live chat" once.
    let mut checked_chat_view = false;

    loop {
        let body = json!({ "continuation": continuation });
        let resp = ctx.post(GET_LIVE_CHAT_URL, video_id, body).await?;

        let live_chat = &resp["continuationContents"]["liveChatContinuation"];
        if live_chat.is_null() {
            // Continuation expired or the broadcast went offline.
            return Ok(Outcome::StreamEnded);
        }

        // `next`'s initial continuation starts in "Top chat" (filtered). On the
        // first `get_live_chat` response, inspect the view-selector header once
        // and reload into unfiltered "Live chat" before delivering messages
        // (keeping `skip_backlog = true` so the reloaded page's backlog is
        // skipped too).
        if !checked_chat_view {
            checked_chat_view = true;
            if let Some(LiveChatView::SwitchTo(live_token)) = live_chat_view(live_chat) {
                tracing::debug!("youtube {source}: switching from Top chat to Live chat");
                continuation = live_token;
                if tx.is_closed() {
                    return Ok(Outcome::Stopped);
                }
                continue;
            }
        }

        if !skip_backlog {
            // In chats read through the official API, keep polling (live status,
            // viewers) and keep recording ids, but show no chat from here.
            let suppressed = crate::seen::official_chat(source);
            for action in live_chat["actions"].as_array().into_iter().flatten() {
                if suppressed {
                    if let Some(id) = item_id(&action["addChatItemAction"]["item"]) {
                        seen.insert(id);
                    }
                    continue;
                }
                if let Some(event) = moderation_event(action) {
                    if tx.send(event).await.is_err() {
                        return Ok(Outcome::Stopped);
                    }
                    continue;
                }
                let item = &action["addChatItemAction"]["item"];
                if item.is_null() {
                    continue;
                }
                let Some(id) = item_id(item) else { continue };
                if !seen.insert(id) {
                    continue;
                }
                if let Some(event) = item_to_event(source, item) {
                    if let ChatEvent::Message(msg) = &event {
                        crate::seen::record(msg, crate::builder::item_author_roles(item));
                        crate::seen::note_shown(source, msg.timestamp);
                    }
                    if tx.send(event).await.is_err() {
                        return Ok(Outcome::Stopped);
                    }
                }
            }
        } else {
            // Still record the backlog ids so we don't re-deliver them next page.
            for action in live_chat["actions"].as_array().into_iter().flatten() {
                if let Some(id) = item_id(&action["addChatItemAction"]["item"]) {
                    seen.insert(id);
                }
            }
            skip_backlog = false;
        }

        let (next_continuation, delay) = match next_continuation(live_chat) {
            Some(pair) => pair,
            // No further continuation → the live chat is done.
            None => return Ok(Outcome::StreamEnded),
        };
        continuation = next_continuation;

        if sleep_or_closed(tx, delay).await {
            return Ok(Outcome::Stopped);
        }
    }
}

/// A moderation action in the chat feed: one deleted message
/// (`markChatItemAsDeletedAction`) strikes that row; a ban/timeout
/// (`markChatItemsByAuthorAsDeletedAction`, which names only the channel id)
/// strikes the author's messages when we've seen them chat.
fn moderation_event(action: &Value) -> Option<ChatEvent> {
    if let Some(id) = action["markChatItemAsDeletedAction"]["targetItemId"].as_str() {
        return Some(ChatEvent::DeleteMessage {
            platform: Platform::YouTube,
            message_id: id.to_string(),
        });
    }
    let channel_id =
        action["markChatItemsByAuthorAsDeletedAction"]["externalChannelId"].as_str()?;
    Some(ChatEvent::ClearChat {
        platform: Platform::YouTube,
        user: Some(crate::seen::login_for(channel_id)?),
        historical: false,
        timestamp: None,
    })
}

/// The initial continuation token from the `liveChatRenderer` (its first
/// `continuations[]` entry, whatever data variant it uses).
///
/// Do NOT take tokens from `next`'s `header…subMenuItems`: YouTube emits short
/// stub tokens there without the chat id that return HTTP 400 on `get_live_chat`
/// (verified live). Switching to unfiltered "Live chat" happens from the first
/// `get_live_chat` response's header instead ([`live_chat_view`]).
fn initial_continuation(renderer: &Value) -> Option<String> {
    if renderer["isReplay"].as_bool() == Some(true) {
        return None;
    }
    renderer["continuations"]
        .as_array()?
        .iter()
        .find_map(continuation_token)
}

/// Whether a `liveChatContinuation` header's view selector is already on
/// unfiltered "Live chat" or needs a reload token to switch to it.
#[derive(Debug, PartialEq, Eq)]
enum LiveChatView {
    /// Already on the "Live chat" view.
    AlreadySelected,
    /// Currently on another view (typically "Top chat"); reload with this token.
    SwitchTo(String),
}

/// Reads `header.liveChatHeaderRenderer.viewSelector.sortFilterSubMenuRenderer.subMenuItems`
/// on a `liveChatContinuation` response to determine whether we're on unfiltered
/// "Live chat" or need to reload with its continuation token.
fn live_chat_view(container: &Value) -> Option<LiveChatView> {
    let items =
        container["header"]["liveChatHeaderRenderer"]["viewSelector"]["sortFilterSubMenuRenderer"]
            ["subMenuItems"]
            .as_array()?;

    // Primary match: title is "Live chat" (our InnerTube client requests `hl: "en"`).
    let item = items
        .iter()
        .find(|item| submenu_title(item).eq_ignore_ascii_case("live chat"))
        // Fallback if YouTube ever serves localized titles: in the standard
        // 2-entry [Top chat (selected), Live chat] menu, pick the unselected 2nd entry.
        .or_else(|| {
            if items.len() == 2
                && items[0]["selected"].as_bool() == Some(true)
                && items[1]["selected"].as_bool() != Some(true)
            {
                Some(&items[1])
            } else {
                None
            }
        })?;

    if item["selected"].as_bool() == Some(true) {
        return Some(LiveChatView::AlreadySelected);
    }
    submenu_continuation(item).map(LiveChatView::SwitchTo)
}

/// The label of a `sortFilterSubMenuRenderer` item (plain string or text runs).
fn submenu_title(item: &Value) -> String {
    if let Some(s) = item["title"].as_str() {
        return s.trim().to_string();
    }
    parse_runs_text(&item["title"])
}

/// Extracts the reload continuation token from a `subMenuItems` entry, handling
/// both the `continuation.reloadContinuationData` shape and the newer
/// `endpoint`/`serviceEndpoint.continuationCommand` shape.
fn submenu_continuation(item: &Value) -> Option<String> {
    if let Some(token) = continuation_token(&item["continuation"]) {
        return Some(token);
    }
    for key in ["endpoint", "serviceEndpoint"] {
        if let Some(token) = item[key]["continuationCommand"]["token"].as_str()
            && !token.is_empty()
        {
            return Some(token.to_string());
        }
    }
    None
}

/// The next continuation token + poll delay from a `liveChatContinuation`, reading
/// whichever of `timedContinuationData` / `invalidationContinuationData` /
/// `reloadContinuationData` is present.
fn next_continuation(live_chat: &Value) -> Option<(String, Duration)> {
    for c in live_chat["continuations"].as_array()?.iter() {
        for key in [
            "timedContinuationData",
            "invalidationContinuationData",
            "reloadContinuationData",
        ] {
            let data = &c[key];
            if let Some(token) = data["continuation"].as_str()
                && !token.is_empty()
            {
                let ms = data["timeoutMs"].as_u64().unwrap_or(1000);
                let delay = Duration::from_millis(ms).clamp(MIN_POLL_DELAY, MAX_POLL_DELAY);
                return Some((token.to_string(), delay));
            }
        }
    }
    None
}

/// A continuation token from any `continuations[]` entry variant.
fn continuation_token(c: &Value) -> Option<String> {
    for key in [
        "timedContinuationData",
        "invalidationContinuationData",
        "reloadContinuationData",
    ] {
        if let Some(token) = c[key]["continuation"].as_str()
            && !token.is_empty()
        {
            return Some(token.to_string());
        }
    }
    None
}

/// The renderer id of a chat item (the single nested renderer's `id`).
fn item_id(item: &Value) -> Option<String> {
    let (_, renderer) = item.as_object()?.iter().next()?;
    renderer["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The live broadcast's owner channel id, from the `next` response.
fn live_owner_channel_id(next: &Value) -> Option<String> {
    // Present under the watch-next results' owner renderer.
    let results = next["contents"]["twoColumnWatchNextResults"]["results"]["results"]["contents"]
        .as_array()?;
    for c in results {
        let owner = &c["videoSecondaryInfoRenderer"]["owner"]["videoOwnerRenderer"];
        if let Some(id) = owner["navigationEndpoint"]["browseEndpoint"]["browseId"].as_str()
            && !id.is_empty()
        {
            return Some(id.to_string());
        }
    }
    None
}

/// The live stream title from the `next` response's primary info renderer.
fn live_title(next: &Value) -> String {
    let results =
        next["contents"]["twoColumnWatchNextResults"]["results"]["results"]["contents"].as_array();
    for c in results.into_iter().flatten() {
        let title = &c["videoPrimaryInfoRenderer"]["title"];
        if !title.is_null() {
            let text = parse_runs_text(title);
            if !text.is_empty() {
                return text;
            }
        }
    }
    String::new()
}

/// The live stream start time (the microformat `startTimestamp`), if the `next`
/// response carries it; `None` otherwise (the `player` fallback then runs).
fn live_started_at(next: &Value) -> Option<chrono::DateTime<Utc>> {
    next["microformat"]["playerMicroformatRenderer"]["liveBroadcastDetails"]["startTimestamp"]
        .as_str()
        .and_then(bks_core::parse_rfc3339)
}

/// The live stream start time from the `player` endpoint's
/// `liveBroadcastDetails` — the reliable source (`next` usually has no
/// microformat). `None` on any failure (the uptime readout just won't show).
async fn player_started_at(
    ctx: &InnertubeContext,
    video_id: &str,
) -> Option<chrono::DateTime<Utc>> {
    let resp = ctx
        .post(PLAYER_URL, video_id, json!({ "videoId": video_id }))
        .await
        .ok()?;
    resp["microformat"]["playerMicroformatRenderer"]["liveBroadcastDetails"]["startTimestamp"]
        .as_str()
        .and_then(bks_core::parse_rfc3339)
}

/// The live stream's concurrent viewer count and current title from the
/// `updated_metadata` endpoint. The outer `Option` is the *request*: `None` =
/// it failed (keep previous values).
async fn fetch_live_metadata(
    ctx: &InnertubeContext,
    video_id: &str,
) -> Option<(Option<u64>, Option<String>)> {
    let resp = ctx
        .post(
            UPDATED_METADATA_URL,
            video_id,
            json!({ "videoId": video_id }),
        )
        .await
        .ok()?;
    Some((viewership_count(&resp), updated_title(&resp)))
}

/// The current stream title in an `updated_metadata` response's
/// `updateTitleAction`. `None` when absent or empty.
fn updated_title(resp: &Value) -> Option<String> {
    let title = resp["actions"].as_array()?.iter().find_map(|a| {
        let t = &a["updateTitleAction"]["title"];
        (!t.is_null()).then_some(t)
    })?;
    let text = parse_runs_text(title);
    (!text.is_empty()).then_some(text)
}

/// The number in an `updated_metadata` response's `updateViewershipAction`
/// ("1,234 watching now" → 1234). `None` when the action is absent or the text
/// has no digits ("No one watching").
fn viewership_count(resp: &Value) -> Option<u64> {
    let view_count = resp["actions"].as_array()?.iter().find_map(|a| {
        let vc = &a["updateViewershipAction"]["viewCount"]["videoViewCountRenderer"]["viewCount"];
        (!vc.is_null()).then_some(vc)
    })?;
    let text = parse_runs_text(view_count);
    let digits: String = text.chars().filter(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// An offline `Live` event (title/start cleared), carrying the most recent past
/// stream for the tooltip's "last live …" line when known.
fn offline_live(last_stream: Option<bks_platform::LastStream>) -> ChatEvent {
    ChatEvent::Live(Box::new(bks_platform::LiveEvent {
        platform: Platform::YouTube,
        historical: false,
        live: false,
        title: String::new(),
        game: String::new(),
        started_at: None,
        last_stream,
        link: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleted_item_actions_become_delete_events() {
        let action: Value = serde_json::from_str(
            r#"{ "markChatItemAsDeletedAction": { "targetItemId": "ChwKGk" } }"#,
        )
        .unwrap();
        assert!(matches!(
            moderation_event(&action),
            Some(ChatEvent::DeleteMessage { message_id, .. }) if message_id == "ChwKGk"
        ));
        let add: Value = serde_json::from_str(r#"{ "addChatItemAction": {} }"#).unwrap();
        assert!(moderation_event(&add).is_none());
    }

    #[test]
    fn viewership_count_parses_watching_now_runs() {
        let resp: Value = serde_json::from_str(
            r#"{ "actions": [
                { "updateTitleAction": { "title": { "simpleText": "t" } } },
                { "updateViewershipAction": { "viewCount": { "videoViewCountRenderer": {
                    "viewCount": { "runs": [ { "text": "12,345" }, { "text": " watching now" } ] },
                    "isLive": true
                } } } }
            ] }"#,
        )
        .unwrap();
        assert_eq!(viewership_count(&resp), Some(12345));
    }

    #[test]
    fn viewership_count_absent_or_digitless_is_none() {
        let no_action: Value = serde_json::from_str(r#"{ "actions": [] }"#).unwrap();
        assert_eq!(viewership_count(&no_action), None);
        let no_digits: Value = serde_json::from_str(
            r#"{ "actions": [ { "updateViewershipAction": { "viewCount": { "videoViewCountRenderer": {
                "viewCount": { "simpleText": "No one watching" } } } } } ] }"#,
        )
        .unwrap();
        assert_eq!(viewership_count(&no_digits), None);
    }

    #[test]
    fn initial_continuation_uses_renderer_continuations_not_next_submenu_stubs() {
        // `next`'s subMenuItems carry short stub tokens without the chat id
        // (400 on get_live_chat); initial_continuation must use continuations[0].
        let renderer = json!({
            "continuations": [
                { "reloadContinuationData": { "continuation": "FULL_INITIAL_TOKEN" } }
            ],
            "header": {
                "liveChatHeaderRenderer": {
                    "viewSelector": {
                        "sortFilterSubMenuRenderer": {
                            "subMenuItems": [
                                {
                                    "title": "Top chat",
                                    "selected": true,
                                    "continuation": {
                                        "reloadContinuationData": { "continuation": "STUB_TOP" }
                                    }
                                },
                                {
                                    "title": "Live chat",
                                    "selected": false,
                                    "continuation": {
                                        "reloadContinuationData": { "continuation": "STUB_LIVE" }
                                    }
                                }
                            ]
                        }
                    }
                }
            }
        });
        assert_eq!(
            initial_continuation(&renderer).as_deref(),
            Some("FULL_INITIAL_TOKEN")
        );
    }

    #[test]
    fn live_chat_view_extracts_reload_token_from_get_live_chat_header() {
        let live_chat = json!({
            "header": {
                "liveChatHeaderRenderer": {
                    "viewSelector": {
                        "sortFilterSubMenuRenderer": {
                            "subMenuItems": [
                                {
                                    "title": "Top chat",
                                    "selected": true,
                                    "continuation": {
                                        "reloadContinuationData": { "continuation": "TOP_TOKEN" }
                                    }
                                },
                                {
                                    "title": "Live chat",
                                    "selected": false,
                                    "continuation": {
                                        "reloadContinuationData": { "continuation": "LIVE_TOKEN" }
                                    }
                                }
                            ]
                        }
                    }
                }
            }
        });
        assert_eq!(
            live_chat_view(&live_chat),
            Some(LiveChatView::SwitchTo("LIVE_TOKEN".to_string()))
        );
    }

    #[test]
    fn live_chat_view_handles_already_selected_and_endpoint_command_shape() {
        let already = json!({
            "header": {
                "liveChatHeaderRenderer": {
                    "viewSelector": {
                        "sortFilterSubMenuRenderer": {
                            "subMenuItems": [
                                { "title": "Top chat", "selected": false },
                                { "title": "Live chat", "selected": true }
                            ]
                        }
                    }
                }
            }
        });
        assert_eq!(
            live_chat_view(&already),
            Some(LiveChatView::AlreadySelected)
        );

        let endpoint_shape = json!({
            "header": {
                "liveChatHeaderRenderer": {
                    "viewSelector": {
                        "sortFilterSubMenuRenderer": {
                            "subMenuItems": [
                                {
                                    "title": "Top chat",
                                    "selected": true,
                                    "endpoint": { "continuationCommand": { "token": "TOP_CMD" } }
                                },
                                {
                                    "title": "Live chat",
                                    "selected": false,
                                    "endpoint": { "continuationCommand": { "token": "LIVE_CMD" } }
                                }
                            ]
                        }
                    }
                }
            }
        });
        assert_eq!(
            live_chat_view(&endpoint_shape),
            Some(LiveChatView::SwitchTo("LIVE_CMD".to_string()))
        );
    }

    #[test]
    fn live_chat_view_falls_back_to_second_item_when_localized_and_skips_ambiguous_menus() {
        let localized = json!({
            "header": {
                "liveChatHeaderRenderer": {
                    "viewSelector": {
                        "sortFilterSubMenuRenderer": {
                            "subMenuItems": [
                                {
                                    "title": "上位のチャット",
                                    "selected": true,
                                    "continuation": {
                                        "reloadContinuationData": { "continuation": "TOP_JP" }
                                    }
                                },
                                {
                                    "title": "チャット",
                                    "selected": false,
                                    "continuation": {
                                        "reloadContinuationData": { "continuation": "LIVE_JP" }
                                    }
                                }
                            ]
                        }
                    }
                }
            }
        });
        assert_eq!(
            live_chat_view(&localized),
            Some(LiveChatView::SwitchTo("LIVE_JP".to_string()))
        );

        let three_unknown = json!({
            "header": {
                "liveChatHeaderRenderer": {
                    "viewSelector": {
                        "sortFilterSubMenuRenderer": {
                            "subMenuItems": [
                                { "title": "Mode A", "selected": true },
                                { "title": "Mode B", "selected": false },
                                { "title": "Mode C", "selected": false }
                            ]
                        }
                    }
                }
            }
        });
        assert_eq!(live_chat_view(&three_unknown), None);
    }

    #[test]
    fn initial_continuation_rejects_vod_chat_replay() {
        let replay = json!({
            "isReplay": true,
            "continuations": [{
                "reloadContinuationData": { "continuation": "LIVE_RELOAD" }
            }]
        });
        assert_eq!(initial_continuation(&replay), None);

        let replay_only_token = json!({
            "continuations": [{
                "liveChatReplayContinuationData": { "continuation": "REPLAY_TOKEN" }
            }]
        });
        assert_eq!(initial_continuation(&replay_only_token), None);

        let live = json!({
            "continuations": [{
                "reloadContinuationData": { "continuation": "LIVE_TOKEN" }
            }]
        });
        assert_eq!(initial_continuation(&live), Some("LIVE_TOKEN".to_string()));
    }

    #[test]
    fn updated_title_reads_runs_and_simple_text() {
        let with_runs = json!({
            "actions": [
                { "updateTitleAction": { "title": { "runs": [{ "text": "  New Stream Title  " }] } } }
            ]
        });
        assert_eq!(
            updated_title(&with_runs).as_deref(),
            Some("New Stream Title")
        );

        let with_simple = json!({
            "actions": [
                { "updateTitleAction": { "title": { "simpleText": "Boss Attempts" } } }
            ]
        });
        assert_eq!(
            updated_title(&with_simple).as_deref(),
            Some("Boss Attempts")
        );

        let absent = json!({ "actions": [] });
        assert_eq!(updated_title(&absent), None);
    }
}
