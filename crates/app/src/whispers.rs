//! Session-only Twitch whispers inbox and reply composer.
//!
//! Twitch provides no API to read historical whispers, so entries exist in memory
//! for the current session only (both incoming EventSub `user.whisper.message`
//! notifications and outgoing `/w` sends).

use std::collections::{HashSet, VecDeque};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, Local, Utc};
use gpui::prelude::*;
use gpui::{Context, Entity, FontWeight, SharedString, Window, div, px};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::scroll::ScrollableElement;
use gpui_component::{ActiveTheme, Disableable as _, Sizable, h_flex, v_flex};

use crate::commands;
use crate::render;
use crate::session::{Session, twitch_granted_scopes, twitch_scope_missing};

const MAX_WHISPERS: usize = 500;

#[derive(Clone, Debug)]
pub struct WhisperEntry {
    pub id: u64,
    pub peer_login: String,
    pub peer_name: String,
    pub outgoing: bool,
    pub text: String,
    pub timestamp: DateTime<Utc>,
}

impl WhisperEntry {
    pub fn peer_label(&self) -> &str {
        if self.peer_name.is_empty() {
            &self.peer_login
        } else {
            &self.peer_name
        }
    }
}

/// Session-only in-memory store for received & sent Twitch whispers.
#[derive(Default)]
pub struct WhisperStore {
    entries: VecDeque<WhisperEntry>,
    seen_ids: VecDeque<String>,
    seen_id_set: HashSet<String>,
    next_id: u64,
}

impl WhisperStore {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn push(
        &mut self,
        peer_login: String,
        peer_name: String,
        outgoing: bool,
        text: String,
        timestamp: DateTime<Utc>,
        cx: &mut Context<Self>,
    ) {
        self.push_inner(None, peer_login, peer_name, outgoing, text, timestamp);
        cx.notify();
    }

    /// Inserts an incoming whisper while deduplicating on non-empty `whisper_id`
    /// (returns `false` when already seen so duplicate EventSub deliveries don't
    /// trigger repeat sounds/toasts).
    pub fn push_incoming_dedup(
        &mut self,
        whisper_id: &str,
        peer_login: String,
        peer_name: String,
        text: String,
        timestamp: DateTime<Utc>,
        cx: &mut Context<Self>,
    ) -> bool {
        let added = self.push_inner(
            (!whisper_id.is_empty()).then_some(whisper_id),
            peer_login,
            peer_name,
            false,
            text,
            timestamp,
        );
        if added {
            cx.notify();
        }
        added
    }

    fn push_inner(
        &mut self,
        whisper_id: Option<&str>,
        peer_login: String,
        peer_name: String,
        outgoing: bool,
        text: String,
        timestamp: DateTime<Utc>,
    ) -> bool {
        if let Some(id) = whisper_id {
            if self.seen_id_set.contains(id) {
                return false;
            }
            self.seen_id_set.insert(id.to_string());
            self.seen_ids.push_back(id.to_string());
            while self.seen_ids.len() > MAX_WHISPERS * 2 {
                if let Some(old) = self.seen_ids.pop_front() {
                    self.seen_id_set.remove(&old);
                }
            }
        }
        let peer_login = peer_login
            .trim()
            .trim_start_matches('@')
            .to_ascii_lowercase();
        let peer_name = if peer_name.trim().is_empty() {
            peer_login.clone()
        } else {
            peer_name.trim().to_string()
        };
        if peer_login.is_empty() || text.trim().is_empty() {
            return false;
        }
        self.next_id += 1;
        self.entries.push_back(WhisperEntry {
            id: self.next_id,
            peer_login,
            peer_name,
            outgoing,
            text,
            timestamp,
        });
        while self.entries.len() > MAX_WHISPERS {
            self.entries.pop_front();
        }
        true
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.seen_ids.clear();
        self.seen_id_set.clear();
        if !self.entries.is_empty() {
            self.entries.clear();
            cx.notify();
        }
    }

    /// Unique conversation partners sorted with most-recent activity first.
    pub fn peers(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        for entry in self.entries.iter().rev() {
            if !out.iter().any(|(login, _)| login == &entry.peer_login) {
                out.push((entry.peer_login.clone(), entry.peer_label().to_string()));
            }
        }
        out
    }

    pub fn filtered<'a>(
        &'a self,
        peer_login: Option<&'a str>,
    ) -> impl Iterator<Item = &'a WhisperEntry> {
        self.entries
            .iter()
            .filter(move |e| peer_login.is_none_or(|p| e.peer_login.eq_ignore_ascii_case(p)))
    }
}

#[derive(Clone, Debug)]
pub struct OutgoingWhisper {
    pub peer_login: String,
    pub peer_name: String,
    pub text: String,
    pub timestamp: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub enum WhisperFeedEvent {
    Incoming(bks_twitch::WhisperEvent),
    Outgoing(OutgoingWhisper),
    Reset,
}

static OUTGOING_TX: OnceLock<Mutex<Option<smol::channel::Sender<WhisperFeedEvent>>>> =
    OnceLock::new();

pub(crate) fn record_outgoing(peer_login: String, peer_name: String, text: String) {
    let guard = OUTGOING_TX.get_or_init(|| Mutex::new(None)).lock().unwrap();
    if let Some(tx) = guard.as_ref() {
        let _ = tx.try_send(WhisperFeedEvent::Outgoing(OutgoingWhisper {
            peer_login,
            peer_name,
            text,
            timestamp: Utc::now(),
        }));
    }
}

/// Bridges incoming EventSub whispers and outgoing `/w` sends onto a single
/// `smol` receiver for the UI task. Automatically re-subscribes on Twitch
/// login/logout/permission changes.
pub(crate) fn start_bridge(session: Session) -> smol::channel::Receiver<WhisperFeedEvent> {
    let (tx, rx) = smol::channel::bounded(256);
    *OUTGOING_TX.get_or_init(|| Mutex::new(None)).lock().unwrap() = Some(tx.clone());
    crate::bridge::runtime().spawn(async move {
        let mut login_rx = session.subscribe();
        let mut active_key: Option<(String, String, Vec<String>)> = None;
        let mut active_sub: Option<(
            bks_twitch::WhisperRegistration,
            tokio::sync::mpsc::UnboundedReceiver<bks_twitch::WhisperEvent>,
        )> = None;

        let sync_auth = async |session: &Session,
                               active_key: &mut Option<(String, String, Vec<String>)>,
                               active_sub: &mut Option<(
            bks_twitch::WhisperRegistration,
            tokio::sync::mpsc::UnboundedReceiver<bks_twitch::WhisperEvent>,
        )>| {
            let auth = session.twitch_connect_auth().await.1;
            let next_key = auth
                .as_ref()
                .map(|a| (a.user_id.clone(), a.token.clone(), a.scopes.clone()));
            if next_key == *active_key {
                return;
            }
            if active_key.as_ref().map(|k| &k.0) != next_key.as_ref().map(|k| &k.0) {
                let _ = tx.send(WhisperFeedEvent::Reset).await;
            }
            *active_key = next_key;
            *active_sub = auth.and_then(bks_twitch::register_whispers);
        };

        sync_auth(&session, &mut active_key, &mut active_sub).await;

        loop {
            tokio::select! {
                _ = tx.closed() => break,
                changed = login_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    sync_auth(&session, &mut active_key, &mut active_sub).await;
                }
                ev = async {
                    match active_sub.as_mut() {
                        Some((_, rx)) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => match ev {
                    Some(whisper) => {
                        if tx.send(WhisperFeedEvent::Incoming(whisper)).await.is_err() {
                            break;
                        }
                    }
                    None => {
                        active_sub = None;
                    }
                }
            }
        }
    });
    rx
}

/// Interactive view rendered for the global Whispers tab.
pub struct WhisperTabView {
    session: Session,
    store: Entity<WhisperStore>,
    selected_peer: Option<String>,
    to_input: Entity<InputState>,
    msg_input: Entity<InputState>,
    send_error: Option<String>,
    sending: bool,
    _subs: Vec<gpui::Subscription>,
}

impl WhisperTabView {
    pub fn new(
        session: Session,
        store: Entity<WhisperStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let to_input = cx.new(|cx| InputState::new(window, cx).placeholder("recipient login"));
        let msg_input = cx.new(|cx| InputState::new(window, cx).placeholder("Send a whisper..."));
        let sub_store = cx.observe(&store, |this, store, cx| {
            if let Some(sel) = &this.selected_peer
                && !store
                    .read(cx)
                    .peers()
                    .iter()
                    .any(|(login, _)| login.eq_ignore_ascii_case(sel))
            {
                this.selected_peer = None;
            }
            cx.notify();
        });
        let sub_enter = cx.subscribe_in(&msg_input, window, |this, _, ev, window, cx| {
            if matches!(ev, InputEvent::PressEnter { .. }) {
                this.submit(window, cx);
            }
        });
        Self {
            session,
            store,
            selected_peer: None,
            to_input,
            msg_input,
            send_error: None,
            sending: false,
            _subs: vec![sub_store, sub_enter],
        }
    }

    pub fn focus_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = if self.to_input.read(cx).value().trim().is_empty() {
            &self.to_input
        } else {
            &self.msg_input
        };
        target.update(cx, |s, cx| s.focus(window, cx));
    }

    fn select_peer(
        &mut self,
        peer_login: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_peer = peer_login.clone();
        if let Some(login) = peer_login {
            self.to_input.update(cx, |s, cx| {
                s.set_value(login, window, cx);
            });
            self.msg_input.update(cx, |s, cx| s.focus(window, cx));
        }
        cx.notify();
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sending {
            return;
        }
        let target = self
            .to_input
            .read(cx)
            .value()
            .trim()
            .trim_start_matches('@')
            .to_string();
        let text = self.msg_input.read(cx).value().trim().to_string();
        if target.is_empty() {
            self.send_error = Some("Enter a recipient username first".to_string());
            self.to_input.update(cx, |s, cx| s.focus(window, cx));
            cx.notify();
            return;
        }
        if text.is_empty() {
            return;
        }
        self.send_error = None;
        self.sending = true;
        cx.notify();

        let session = self.session.clone();
        let store = self.store.clone();
        let msg_input = self.msg_input.clone();
        let target_send = target.clone();
        let text_send = text.clone();
        let win = window.window_handle();
        cx.spawn(async move |this, cx| {
            let result = crate::bridge::runtime()
                .spawn(async move {
                    let Some(actions) = session.twitch_actions().await else {
                        anyhow::bail!("Log into Twitch with Whispers permission first");
                    };
                    actions.send_whisper(&target_send, &text_send).await
                })
                .await
                .unwrap_or_else(|e| Err(anyhow::anyhow!("{e}")));

            let _ = this.update(cx, |view, cx| {
                view.sending = false;
                match result {
                    Ok(info) => {
                        view.send_error = None;
                        store.update(cx, |s, cx| {
                            s.push(
                                target.clone(),
                                info.display_name,
                                true,
                                text.clone(),
                                Utc::now(),
                                cx,
                            );
                        });
                        let _ = win.update(cx, |_, window, cx| {
                            msg_input.update(cx, |s, cx| s.set_value("", window, cx));
                        });
                    }
                    Err(err) => {
                        view.send_error = Some(format!("{err:#}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for WhisperTabView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.read(cx);
        let peers = store.peers();
        let selected_peer = self.selected_peer.as_deref();
        let rows: Vec<WhisperEntry> = store.filtered(selected_peer).cloned().collect();
        let font_size = crate::settings::chat_font_size();
        let logged_in = self.session.login_state().twitch.is_some();
        let scopes_missing = logged_in
            && twitch_granted_scopes().is_some_and(|s| !s.is_empty())
            && twitch_scope_missing(commands::SCOPE_WHISPERS_READ);

        let peer_strip = (!peers.is_empty()).then(|| {
            h_flex()
                .w_full()
                .flex_wrap()
                .gap_1()
                .px_3()
                .py_1p5()
                .border_b_1()
                .border_color(cx.theme().border)
                .child(
                    Button::new("whisper-peer-all")
                        .label("All")
                        .xsmall()
                        .compact()
                        .when(selected_peer.is_none(), |b| b.primary())
                        .when(selected_peer.is_some(), |b| b.outline())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.select_peer(None, window, cx);
                        })),
                )
                .children(peers.into_iter().map(|(login, label)| {
                    let active = selected_peer.is_some_and(|p| p.eq_ignore_ascii_case(&login));
                    let login_click = login.clone();
                    Button::new(SharedString::from(format!("whisper-peer-{login}")))
                        .label(SharedString::from(label))
                        .xsmall()
                        .compact()
                        .when(active, |b| b.primary())
                        .when(!active, |b| b.outline())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.select_peer(Some(login_click.clone()), window, cx);
                        }))
                }))
        });

        let list_content: gpui::AnyElement = if rows.is_empty() {
            div()
                .px_3()
                .py_4()
                .text_size(px(font_size * 0.9))
                .text_color(cx.theme().muted_foreground)
                .child(if !logged_in {
                    "Log into Twitch in Settings → Account and check Whispers to receive and send whispers."
                } else if scopes_missing {
                    "Your Twitch login lacks whisper scopes. Open Settings → Account → Permissions…, check Whispers, and re-login."
                } else {
                    "No whispers this session yet. Use /w <user> <message> or the composer below."
                })
                .into_any_element()
        } else {
            v_flex()
                .w_full()
                .px_3()
                .py_2()
                .gap_1p5()
                .children(rows.into_iter().map(|entry| {
                    let local_ts = entry
                        .timestamp
                        .with_timezone(&Local)
                        .format("%H:%M")
                        .to_string();
                    let dir = if entry.outgoing { "To" } else { "From" };
                    let peer_label = SharedString::from(format!("{dir} {}", entry.peer_label()));
                    let peer_login = entry.peer_login.clone();
                    h_flex()
                        .id(("whisper-row", entry.id))
                        .w_full()
                        .items_baseline()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(|s| s.bg(render::row_hover()))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let target = peer_login.clone();
                            this.to_input
                                .update(cx, |s, cx| s.set_value(target, window, cx));
                            this.msg_input.update(cx, |s, cx| s.focus(window, cx));
                        }))
                        .child(
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(SharedString::from(local_ts)),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(font_size))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if entry.outgoing {
                                    cx.theme().muted_foreground
                                } else {
                                    cx.theme().link
                                })
                                .child(peer_label),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(font_size))
                                .child(SharedString::from(entry.text)),
                        )
                }))
                .into_any_element()
        };

        let _ = window;
        v_flex()
            .size_full()
            .min_h_0()
            .bg(gpui::rgb(render::chat_bg()))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .bg(gpui::rgb(render::chat_bg()))
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_1p5()
                            .child(
                                gpui_component::Icon::new(gpui_component::IconName::Info)
                                    .size(px(13.))
                                    .flex_none()
                                    .text_color(cx.theme().muted_foreground),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(
                                        "Session-only inbox — Twitch provides no API for whisper history. Whispers sent or received while Backseater is open appear here.",
                                    ),
                            ),
                    )
                    .when(!self.store.read(cx).is_empty(), |bar| {
                        bar.child(
                            Button::new("whispers-clear")
                                .label("Clear")
                                .xsmall()
                                .compact()
                                .outline()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.selected_peer = None;
                                    this.store.update(cx, WhisperStore::clear);
                                })),
                        )
                    }),
            )
            .when_some(peer_strip, |col, strip| col.child(strip))
            .child(
                div()
                    .id("whispers-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(list_content),
            )
            .when_some(self.send_error.as_ref(), |col, err| {
                col.child(
                    div()
                        .px_3()
                        .py_1()
                        .text_xs()
                        .text_color(cx.theme().danger)
                        .child(SharedString::from(err.clone())),
                )
            })
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .bg(gpui::rgb(render::tab_bar_bg()))
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(div().w(px(150.)).child(Input::new(&self.to_input).small()))
                    .child(div().flex_1().min_w_0().child(Input::new(&self.msg_input).small()))
                    .child(
                        Button::new("whisper-send")
                            .label("Send")
                            .small()
                            .primary()
                            .disabled(self.sending)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit(window, cx);
                            })),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_caps_at_limit_and_filters_peers() {
        let mut store = WhisperStore::default();
        for ix in 0..(MAX_WHISPERS + 15) {
            store.push_inner(
                None,
                if ix % 2 == 0 { "Alice" } else { "Bob" }.into(),
                if ix % 2 == 0 { "Alice" } else { "Bob" }.into(),
                ix % 3 == 0,
                format!("msg {ix}"),
                Utc::now(),
            );
        }
        assert_eq!(store.entries.len(), MAX_WHISPERS);
        let peers = store.peers();
        assert_eq!(peers.len(), 2);
        assert_eq!(store.filtered(Some("alice")).count(), MAX_WHISPERS / 2);
    }
}
