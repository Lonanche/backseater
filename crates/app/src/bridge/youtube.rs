//! YouTube InnerTube + optional Official API chat bridge and 7TV/custom-emoji resolution.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use bks_emotes::EmoteRegistry;
use bks_platform::{ChatEvent, ChatSource};
use bks_youtube::YouTubeSource;

use super::runtime::runtime;
use super::seventv::SeventvLiveDriver;
use super::{
    drain_while, emit_emotes, harvest_emotes, load_emotes, merge_picker_emotes, seventv_globals,
    youtube_providers,
};
use crate::session::Session;
use crate::source_hub::EventSink as Sink;

/// Drives the YouTube connection: like Kick, YouTube's own (custom channel)
/// emojis arrive already inline-parsed, so 7TV resolution only fills remaining
/// text runs. On the `Channel` event (which carries the owner `UC…` id) we load
/// 7TV for that channel and emit the picker set; native YouTube emojis are
/// harvested from messages as they arrive (there's no channel-emoji endpoint).
pub(super) async fn run_youtube(
    source: Arc<YouTubeSource>,
    channel: String,
    tx: Sink,
    session: Session,
) {
    let emote_providers = youtube_providers();
    let mut login = session.subscribe();
    let initial_login = login.borrow_and_update().clone();
    let mut last_yt_gen = initial_login.youtube_generation;
    let mut mod_status = YoutubeModStatus::default();
    if let Some(status) = mod_status.login_changed(initial_login.youtube_channel_id)
        && tx.send(status).await.is_err()
    {
        return;
    }
    let mut registry = EmoteRegistry::with_globals(seventv_globals().await);
    let mut native_emotes: Vec<Arc<bks_core::Emote>> = Vec::new();
    let mut seen_native_names: HashSet<String> = HashSet::new();
    let mut seventv = SeventvLiveDriver::new(bks_core::Platform::YouTube);
    let mut pending: VecDeque<ChatEvent> = VecDeque::new();

    let mut official = OfficialChat::default();

    let mut stream = match source.join(&channel).await {
        Ok(stream) => stream,
        Err(err) => {
            let _ = tx
                .send(ChatEvent::Error(format!("youtube failed: {err:#}")))
                .await;
            return;
        }
    };

    loop {
        let event = if let Some(ev) = pending.pop_front() {
            ev
        } else {
            tokio::select! {
                event = stream.recv() => match event {
                    Some(event) => event,
                    None => break,
                },
                ev = seventv.next_event() => {
                    seventv.apply_event(ev, &mut registry, &native_emotes, &tx).await;
                    continue;
                }
                event = official.next() => match event {
                    Some(event) => event,
                    None => {
                        official.finished(&channel, &tx).await;
                        continue;
                    }
                },
                changed = login.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let now = login.borrow_and_update().clone();
                    // Ignore unrelated Twitch/Kick login changes so they don't
                    // restart YouTube feeds or clear owner/mod state.
                    if now.youtube_generation == last_yt_gen {
                        continue;
                    }
                    last_yt_gen = now.youtube_generation;
                    let me = now.youtube_channel_id;
                    // A different (or no) account: drop the feed bound to the old one.
                    official.stop(&channel, &tx).await;
                    official.reset();
                    if let Some(status) = mod_status.login_changed(me)
                        && tx.send(status).await.is_err() {
                            break;
                        }
                    official.reconcile(&channel, &session, &mod_status, &tx).await;
                    continue;
                }
            }
        };
        let forward = match event {
            ChatEvent::Message(mut msg) => {
                if native_emotes.len() < 1024
                    && harvest_emotes(&msg, &mut native_emotes, &mut seen_native_names)
                {
                    let ch = seventv.channel_name().unwrap_or(&msg.channel);
                    let merged = merge_picker_emotes(&registry, ch, &native_emotes);
                    emit_emotes(bks_core::Platform::YouTube, merged, &tx).await;
                }
                {
                    let resolved = Arc::make_mut(&mut msg);
                    if !registry.is_empty() {
                        let els = std::mem::take(&mut resolved.elements);
                        resolved.elements = registry.resolve_elements(&resolved.channel, els);
                    }
                    let els = std::mem::take(&mut resolved.elements);
                    resolved.elements = resolve_youtube_emojis(els, &native_emotes);
                }
                let me = session.login_state().youtube_channel_id;
                if let Some(status) = mod_status.own_message(me.as_deref(), &msg) {
                    let _ = tx.send(status).await;
                }
                ChatEvent::Message(msg)
            }
            ChatEvent::Channel(meta) => {
                let me = session.login_state().youtube_channel_id;
                if let Some(status) = mod_status.owner_known(me, meta.id.clone()) {
                    let _ = tx.send(status).await;
                }
                // Drain `stream` concurrently while 7TV emotes load so the
                // InnerTube producer never stalls behind a slow HTTP fetch.
                drain_while(
                    &mut stream,
                    &mut pending,
                    load_emotes(&mut registry, &emote_providers, &meta),
                )
                .await;
                seventv.sync(&meta);
                let merged = merge_picker_emotes(&registry, &meta.name, &native_emotes);
                emit_emotes(bks_core::Platform::YouTube, merged, &tx).await;
                official
                    .reconcile(&channel, &session, &mod_status, &tx)
                    .await;
                continue;
            }
            other => other,
        };
        if tx.send(forward).await.is_err() {
            break;
        }
        official
            .reconcile(&channel, &session, &mod_status, &tx)
            .await;
    }
    official.stop(&channel, &tx).await;
}

/// Reading YouTube chat through the official API is switched off: measured
/// live, `streamList` calls end every ~10 s and each is billed 5 units, about
/// 1,400 units an hour per open tab against the project's shared 10,000 a day.
/// The feed below stays wired so it can be re-enabled if Google raises the
/// quota; until then the InnerTube reader shows all chat.
const OFFICIAL_CHAT_ENABLED: bool = false;

#[derive(Default)]
struct OfficialChat {
    task: Option<tokio::task::JoinHandle<anyhow::Result<bool>>>,
    rx: Option<bks_platform::ChatStream>,
    disabled: bool,
    ended_video: Option<String>,
}

impl Drop for OfficialChat {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl OfficialChat {
    async fn next(&mut self) -> Option<ChatEvent> {
        match self.rx.as_mut() {
            Some(rx) => rx.recv().await,
            None => std::future::pending().await,
        }
    }

    fn reset(&mut self) {
        self.disabled = false;
        self.ended_video = None;
    }

    /// Starts or stops the feed to match: logged in, the stream live, and not
    /// given up on. Short-circuits immediately when [`OFFICIAL_CHAT_ENABLED`] is
    /// `false` so the hot message loop avoids `bks_youtube::live_video` lookups.
    async fn reconcile(
        &mut self,
        channel: &str,
        session: &Session,
        mod_status: &YoutubeModStatus,
        tx: &Sink,
    ) {
        if !OFFICIAL_CHAT_ENABLED {
            return;
        }
        let video = bks_youtube::live_video(channel);
        let want = session.login_state().youtube_channel_id.is_some()
            && mod_status.is_mod()
            && video.is_some()
            && video != self.ended_video
            && !self.disabled;
        let running = self.rx.is_some();
        if want && !running {
            let Some(actions) = session.youtube_actions().await else {
                return;
            };
            let cutoff = bks_youtube::last_chat_time(channel);
            bks_youtube::set_official_chat(channel, true);
            let (feed, rx) = bks_platform::chat_channel();
            let source = channel.to_string();
            self.task = Some(
                runtime().spawn(async move { actions.stream_chat(&source, &feed, cutoff).await }),
            );
            self.rx = Some(rx);
            tracing::info!("reading YouTube chat for {channel} through the official API");
            let _ = tx
                .send(ChatEvent::ModFeed {
                    platform: bks_core::Platform::YouTube,
                    active: true,
                })
                .await;
        } else if !want && running {
            self.stop(channel, tx).await;
        }
    }

    async fn finished(&mut self, channel: &str, tx: &Sink) {
        self.rx = None;
        let result = match self.task.take() {
            Some(task) => task.await,
            None => return,
        };
        self.hand_back(channel, tx).await;
        match result {
            Ok(Ok(true)) => self.ended_video = bks_youtube::live_video(channel),
            Ok(Ok(false)) => {}
            Ok(Err(err)) => {
                self.disabled = true;
                tracing::warn!("youtube official chat for {channel} stopped: {err:#}");
                let _ = tx
                    .send(ChatEvent::Error(format!(
                        "YouTube moderator chat stopped, showing the regular chat instead: {err:#}"
                    )))
                    .await;
            }
            Err(err) => {
                self.disabled = true;
                tracing::warn!("youtube official chat task for {channel} failed: {err}");
            }
        }
    }

    async fn stop(&mut self, channel: &str, tx: &Sink) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if self.rx.take().is_some() {
            self.hand_back(channel, tx).await;
        }
    }

    async fn hand_back(&self, channel: &str, tx: &Sink) {
        bks_youtube::set_official_chat(channel, false);
        let _ = tx
            .send(ChatEvent::ModFeed {
                platform: bks_core::Platform::YouTube,
                active: false,
            })
            .await;
    }
}

/// Replaces `:shortcut:` words with the matching custom channel emoji images
/// (learned from InnerTube messages). Only colon-wrapped names, so ordinary
/// words never turn into images.
fn resolve_youtube_emojis(
    elements: Vec<bks_core::MessageElement>,
    emotes: &[Arc<bks_core::Emote>],
) -> Vec<bks_core::MessageElement> {
    use bks_core::MessageElement;
    let is_shortcut = |word: &str| word.len() > 2 && word.starts_with(':') && word.ends_with(':');
    let has_any = elements.iter().any(
        |el| matches!(el, MessageElement::Text { text, .. } if text.split(' ').any(is_shortcut)),
    );
    if emotes.is_empty() || !has_any {
        return elements;
    }
    let mut out = Vec::with_capacity(elements.len());
    for element in elements {
        let MessageElement::Text { text, color } = element else {
            out.push(element);
            continue;
        };
        let mut buf = String::new();
        for (i, word) in text.split(' ').enumerate() {
            if i > 0 {
                buf.push(' ');
            }
            let emote = is_shortcut(word)
                .then(|| emotes.iter().find(|e| e.name == word))
                .flatten();
            match emote {
                Some(emote) => {
                    if !buf.is_empty() {
                        out.push(MessageElement::Text {
                            text: std::mem::take(&mut buf),
                            color,
                        });
                    }
                    out.push(MessageElement::Emote(Arc::clone(emote)));
                }
                None => buf.push_str(word),
            }
        }
        if !buf.is_empty() {
            out.push(MessageElement::Text { text: buf, color });
        }
    }
    out
}

#[derive(Default)]
struct YoutubeModStatus {
    owner: Option<String>,
    reported: Option<(bool, bool)>,
}

impl YoutubeModStatus {
    fn is_mod(&self) -> bool {
        self.reported.is_some_and(|(is_mod, _)| is_mod)
    }

    fn owner_known(&mut self, me: Option<String>, owner: String) -> Option<ChatEvent> {
        self.owner = (!owner.is_empty()).then_some(owner);
        self.recompute(me, None)
    }

    fn login_changed(&mut self, me: Option<String>) -> Option<ChatEvent> {
        self.reported = None;
        self.recompute(me, None)
    }

    fn own_message(&mut self, me: Option<&str>, msg: &bks_core::Message) -> Option<ChatEvent> {
        let me = me?;
        if msg.historical || msg.author.user_id != me {
            return None;
        }
        let roles = bks_youtube::author_roles(&msg.channel, me).unwrap_or_default();
        self.recompute(Some(me.to_string()), Some(roles))
    }

    fn recompute(
        &mut self,
        me: Option<String>,
        roles: Option<bks_youtube::AuthorRoles>,
    ) -> Option<ChatEvent> {
        let owner = me.is_some() && me == self.owner;
        let (is_mod, is_broadcaster) = match (me, roles) {
            (None, _) => (false, false),
            (Some(_), Some(r)) => (true, owner || r.owner),
            (Some(_), None) => (true, owner),
        };
        if self.reported == Some((is_mod, is_broadcaster)) {
            return None;
        }
        self.reported = Some((is_mod, is_broadcaster));
        Some(ChatEvent::ModStatus {
            platform: bks_core::Platform::YouTube,
            is_mod,
            is_broadcaster,
        })
    }
}
