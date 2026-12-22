use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashSet;

use gpui::prelude::*;
use gpui::{App, Context, Entity, MouseButton, SharedString, Window, div, img, px};
use gpui_component::button::ButtonVariants;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::tooltip::Tooltip;
use gpui_component::{ActiveTheme, Icon, IconName, Sizable, h_flex, v_flex};

use super::ChatView;
use super::types::*;
use crate::{commands, controller, render, usercard};

impl ChatView {
    /// On Enter: hand the text to the controller (which parses `/commands` vs
    /// plain chat), then clear the box. On any text change, recompute the
    /// autocomplete popup from the word at the cursor.
    pub(super) fn on_input_event(
        &mut self,
        state: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let InputEvent::Change = event {
            // A manual edit ends history browsing (the box is the user's draft
            // again). A recall's own `set_value` also fires Change; the flag it
            // sets tells us to keep browsing instead of resetting. Consume it so
            // the *next* Change (real typing) resets as normal.
            if std::mem::take(&mut self.history_setting) {
                // programmatic recall — keep `history_index`
            } else {
                self.history_index = None;
            }
            self.update_input_popup(cx);
        }
        if let InputEvent::PressEnter { .. } = event {
            if self.config.read_only() {
                return;
            }
            let text = state.read(cx).value().to_string();
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                // UI commands (viewer list, usercard, pin) act on view state and
                // never reach the controller; everything else does. A pending
                // reply threads a plain line and is then cleared; a `/command`
                // never replies (the controller ignores the target).
                if !self.handle_ui_command(trimmed, cx) {
                    self.controller.handle_input(&text, self.replying_to.take());
                    self.scroll_to_newest.reply_chain = false;
                    self.scroll_to_newest_attempts[1] = 0;
                }
                self.record_sent(&text);
            }
            self.input.update(cx, |this, cx| {
                this.set_value("", window, cx);
            });
            self.completion = None;
            self.popup = None;
            self.history_index = None;
            self.history_draft.clear();
            cx.notify();
        }
    }

    /// Records a just-sent line at the front of this tab's input history (newest
    /// first), skipping an immediate duplicate of the last send and capping at
    /// [`SENT_HISTORY_MAX`].
    pub(super) fn record_sent(&mut self, text: &str) {
        if self.sent_history.first().map(String::as_str) == Some(text) {
            return;
        }
        self.sent_history.insert(0, text.to_string());
        self.sent_history.truncate(SENT_HISTORY_MAX);
    }

    /// Commands that act on this view rather than the chat APIs — the viewer
    /// list, stream tools, usercards, and unpin (which needs the pins map for
    /// the active pin's id). Resolves the target platform and delegates to
    /// [`handle_ui_command_at`](Self::handle_ui_command_at). Returns whether
    /// `line` was one of them (and was consumed); everything else goes to the
    /// controller. The Both-mode gate matches the controller's: platform-scoped
    /// commands act on ONE chat.
    pub(super) fn handle_ui_command(&mut self, line: &str, cx: &mut Context<Self>) -> bool {
        let Some(rest) = line.strip_prefix('/') else {
            return false;
        };
        let mut parts = rest.split_whitespace();
        let cmd = parts.next().unwrap_or("").to_lowercase();
        let args: Vec<&str> = parts.collect();
        match cmd.as_str() {
            "chatters" | "viewers" | "streamtools" | "tools" => {
                self.handle_ui_command_at(&cmd, &args, bks_core::Platform::Twitch, cx)
            }
            "usercard" | "user" | "unpin" => {
                if self.controller.send_target() == controller::SendTarget::Both {
                    self.controller.notice(
                        "commands don't work while sending to both platforms — \
                         switch the send target to one",
                    );
                    return true;
                }
                let Some(&platform) = self.target_platforms().first() else {
                    if matches!(cmd.as_str(), "usercard" | "user") && args.is_empty() {
                        self.controller.notice("usage: /usercard <user>");
                    }
                    return true;
                };
                self.handle_ui_command_at(&cmd, &args, platform, cx)
            }
            _ => false,
        }
    }

    /// Opens the usercard for `name` on `platform` (`/usercard`, mention
    /// clicks). A message the chatter sent this session gives the real
    /// login/id/color/badges; otherwise a bare card opens and the async stats
    /// fetch fills in what it can — or shows it's not a real user.
    pub(crate) fn open_usercard_named(
        &mut self,
        name: &str,
        platform: bks_core::Platform,
        cx: &mut Context<Self>,
    ) {
        let name = name.trim_start_matches('@');
        let seen = self
            .channel
            .read(cx)
            .rows
            .iter()
            .rev()
            .find_map(|row| match row {
                Row::Message { msg, .. }
                    if msg.platform == platform
                        && (msg.author.login.eq_ignore_ascii_case(name)
                            || msg.author.display_name.eq_ignore_ascii_case(name)) =>
                {
                    Some(msg.id.clone())
                }
                _ => None,
            });
        match seen {
            Some(id) => self.open_usercard(platform, &id, cx),
            None => {
                let card = usercard::UserCard::new(
                    name.to_lowercase(),
                    name.to_string(),
                    String::new(),
                    platform,
                    None,
                );
                self.show_usercard(card, cx);
            }
        }
    }

    /// Recalls a previous/next sent line into the input while browsing history
    /// with Up (`delta = -1`, older) / Down (`delta = +1`, newer). Returns whether
    /// it consumed the key: only when there's history and the move stays in range
    /// (Up past the oldest is ignored; Down past the newest restores the stashed
    /// draft). Stashes the live draft on entry so it isn't lost.
    pub(super) fn history_recall(
        &mut self,
        delta: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.sent_history.is_empty() {
            return false;
        }
        // Current position: None (draft) is "one below newest" = -1.
        let cur = self.history_index.map(|i| i as isize).unwrap_or(-1);
        if self.history_index.is_none() {
            // Entering history browse: stash whatever's in the box as the draft.
            self.history_draft = self.input.read(cx).value().to_string();
        }
        // Up moves toward older (higher index), Down toward newer (lower).
        let next = cur - delta;
        if next < -1 || next >= self.sent_history.len() as isize {
            return false; // past the oldest (Up) — leave the input untouched.
        }
        let value = if next < 0 {
            self.history_index = None;
            self.history_draft.clone()
        } else {
            self.history_index = Some(next as usize);
            self.sent_history[next as usize].clone()
        };
        // `set_value` fires a deferred Change; the flag tells that handler this was
        // a programmatic recall so it keeps `history_index` (see `on_input_event`).
        // Only arm it when the text actually changes — a no-op `set_value` emits no
        // Change, which would otherwise leave the flag armed for the next keystroke.
        let changed = self.input.read(cx).value() != value.as_str();
        self.history_setting = changed;
        self.input.update(cx, |state, cx| {
            state.set_value(&value, window, cx);
        });
        self.popup = None;
        cx.notify();
        true
    }

    /// A Down press outside history browsing clears a typed draft (Chatterino-
    /// style: Down = discard what I was writing). Returns whether it consumed
    /// the key (there was text to clear).
    pub(super) fn clear_typed_draft(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.history_index.is_some() || self.input.read(cx).value().is_empty() {
            return false;
        }
        self.input.update(cx, |state, cx| {
            state.set_value("", window, cx);
        });
        cx.notify();
        true
    }

    pub(super) fn handle_ui_command_at(
        &mut self,
        cmd: &str,
        args: &[&str],
        platform: bks_core::Platform,
        cx: &mut Context<Self>,
    ) -> bool {
        match cmd {
            "chatters" | "viewers" => {
                self.open_viewer_list(cx);
                true
            }
            "streamtools" | "tools" => {
                self.open_stream_tools(cx);
                true
            }
            "usercard" | "user" => {
                match args.first() {
                    Some(name) if !name.is_empty() => self.open_usercard_named(name, platform, cx),
                    _ => self.controller.notice("usage: /usercard <user>"),
                }
                true
            }
            "unpin" => {
                let pinned = self
                    .channel
                    .read(cx)
                    .pins
                    .get(&platform)
                    .map(|pin| pin.message.id.clone());
                match pinned {
                    Some(id) if platform == bks_core::Platform::Twitch => {
                        self.controller.unpin_twitch(id)
                    }
                    Some(_) => self
                        .controller
                        .notice(controller::Controller::KICK_UNSUPPORTED),
                    None => self
                        .controller
                        .notice(format!("no pinned message on {}", platform.label())),
                }
                true
            }
            _ => false,
        }
    }
}

/// Expands a custom moderation button's command template for `(platform, login,
/// user_id, msg_id)` and dispatches it: plain chat lines go to
/// `controller.send_at`, while `/commands` try `try_ui_command` first (handling
/// UI-intercepted commands like `/chatters`, `/streamtools`, `/usercard`,
/// `/unpin`) before falling back to `controller.handle_command_at`.
pub(super) fn dispatch_mod_template(
    controller: &controller::Controller,
    command: &str,
    platform: bks_core::Platform,
    login: &str,
    user_id: &str,
    msg_id: Option<&str>,
    try_ui_command: impl FnOnce(&str, &[&str], bks_core::Platform) -> bool,
) {
    let is_cmd = command.trim_start().starts_with('/');
    // YouTube names aren't unique, so its commands get the author's
    // channel id (plain-text templates keep the readable name).
    let by_id = platform == bks_core::Platform::YouTube && is_cmd && !user_id.is_empty();
    let user = if by_id { user_id } else { login };
    let Some(expanded) = commands::expand_mod_template(command, user, msg_id) else {
        return;
    };
    match expanded {
        commands::ExpandedModTemplate::Message(text) => {
            controller.send_at(text, platform);
        }
        commands::ExpandedModTemplate::Command { cmd, args } => {
            let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
            if try_ui_command(&cmd, &arg_refs, platform) {
                return;
            }
            controller.handle_command_at(&cmd, &arg_refs, platform);
        }
    }
}

impl ChatView {
    /// Opens the pin confirmation dialog for message `msg_id`: the message is
    /// shown as it will appear pinned, with duration chips (Twitch-web style —
    /// timed, or "Until stream ends" where the platform supports it), and only
    /// Pin actually pins it.
    /// Focuses the composer input. Called when this view becomes the active
    /// tab (and when its window opens): gpui only dispatches key events along
    /// the focus path, so with nothing focused the root's Ctrl+F listener
    /// never fires until the user clicks inside the view.
    pub(crate) fn focus_composer(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |state, cx| state.focus(window, cx));
    }

    /// Handles a Tab press in the input: completes the word at the cursor against
    /// emote names and chatter names. The first Tab replaces the
    /// word with the best match; subsequent Tabs cycle through the rest. Typing
    /// anything between presses restarts the cycle (detected via `last_text`).
    /// Returns whether it handled the key (so the caller can stop propagation).
    pub(super) fn complete_input(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let text = self.input.read(cx).value().to_string();
        let cursor = self.input.read(cx).cursor().min(text.len());

        // Continue an active cycle only if the text is exactly what we last wrote
        // (otherwise the user edited it — start fresh from the new word).
        if let Some(c) = &self.completion
            && c.last_text == text
            && c.candidates.len() > 1
        {
            let next = (c.index + 1) % c.candidates.len();
            return self.apply_completion(next, &text, window, cx);
        }

        // Start a new cycle: find the word ending at the cursor.
        let start = word_start(&text, cursor);
        let word = &text[start..cursor];
        if word.is_empty() {
            return false;
        }
        let at_prefixed = word.starts_with('@');
        let stem = word.trim_start_matches('@');
        if stem.is_empty() {
            return false;
        }

        let candidates = self.completion_candidates(stem, at_prefixed, cx);
        if candidates.is_empty() {
            return false;
        }
        self.completion = Some(Completion {
            start,
            candidates,
            index: 0,
            last_text: String::new(),
        });
        self.apply_completion(0, &text, window, cx)
    }

    /// Replaces the word being completed (from `start` to the old cursor) with
    /// candidate `index`, appends a trailing space, and records the result so the
    /// next Tab knows the cycle is still live. The current cursor is re-derived
    /// from the completion start each time so cycling replaces the prior insertion.
    pub(super) fn apply_completion(
        &mut self,
        index: usize,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(c) = self.completion.as_mut() else {
            return false;
        };
        let Some(candidate) = c.candidates.get(index).cloned() else {
            return false;
        };
        c.index = index;

        // The word being completed runs from `start` to the next space (on the
        // first apply that's the user's typed word; on a re-cycle it's the prior
        // candidate) — replace just it.
        let next = replace_word(text, c.start, &candidate);
        c.last_text = next.clone();
        self.input.update(cx, |state, cx| {
            state.set_value(&next, window, cx);
        });
        true
    }

    /// The completion candidates for `stem` (the word without a leading `@`),
    /// case-insensitive prefix match. Usernames come first when the word was
    /// `@`-prefixed (and are returned with the `@`); otherwise emotes come first,
    /// then usernames. Deduplicated, capped, in match order.
    pub(super) fn completion_candidates(
        &self,
        stem: &str,
        at_prefixed: bool,
        cx: &App,
    ) -> Vec<String> {
        let stem_lc = lowercase_cow(stem);
        let mut emotes: Vec<String> = Vec::new();
        // Set-based dedup + alloc-free prefix match: large 7TV channels carry
        // thousands of emotes, and the old per-candidate `to_lowercase` +
        // linear `contains` made each Tab press O(n²) with an allocation per
        // emote.
        let mut seen_emotes: HashSet<&str> = HashSet::new();
        let model = self.channel.read(cx);
        // Completion draws from every emote set the tab has — Twitch (channel +
        // personal), Kick, and YouTube — regardless of which picker tab is selected.
        let all = model
            .emotes(bks_core::Platform::Twitch)
            .iter()
            .chain(model.emotes(bks_core::Platform::Kick).iter())
            .chain(model.emotes(bks_core::Platform::YouTube).iter())
            .chain(self.personal_emotes(cx).iter());
        for e in all {
            if starts_with_ci(&e.name, &stem_lc) && seen_emotes.insert(e.name.as_str()) {
                emotes.push(e.name.clone());
            }
        }
        // Recent chatters (most-recent first), matched by display name or login.
        let mut names: Vec<String> = Vec::new();
        let mut seen_names: HashSet<Cow<'_, str>> = HashSet::new();
        for row in model.rows.iter().rev() {
            if let Row::Message { msg, .. } = row {
                let display = &msg.author.display_name;
                if starts_with_ci(display, &stem_lc) && seen_names.insert(lowercase_cow(display)) {
                    names.push(display.clone());
                }
            }
        }
        let names: Vec<String> = if at_prefixed {
            names.into_iter().map(|n| format!("@{n}")).collect()
        } else {
            names
        };

        const MAX_CANDIDATES: usize = 40;
        let mut out: Vec<String> = if at_prefixed {
            names.into_iter().chain(emotes).collect()
        } else {
            emotes.into_iter().chain(names).collect()
        };
        out.truncate(MAX_CANDIDATES);
        out
    }

    /// Recomputes the autocomplete popup from the input's current text + cursor
    /// (called on every input change). The popup exists exactly while the word
    /// ending at the cursor starts with `@` or `:`, so typing a space after the
    /// completed word dismisses it without special-casing.
    pub(super) fn update_input_popup(&mut self, cx: &mut Context<Self>) {
        let next = self.popup_state(cx);
        if next.is_some() || self.popup.is_some() {
            self.popup = next;
            cx.notify();
        }
    }

    /// Recomputes an already-open autocomplete popup (e.g. after the async native-
    /// emote fetch lands) so it reflects the new candidate set. A no-op when no
    /// popup is showing, so it never makes one appear on its own.
    pub(super) fn refresh_emote_popup(&mut self, cx: &mut Context<Self>) {
        if self.popup.is_some() {
            self.popup = self.popup_state(cx);
            cx.notify();
        }
    }

    /// The popup state for the input's current text + cursor, or `None` when the
    /// word at the cursor is neither an `@`-mention, a `:`-emote, nor a leading
    /// `/`-command (or this tab has no platform to complete for).
    pub(super) fn popup_state(&self, cx: &Context<Self>) -> Option<InputPopup> {
        let state = self.input.read(cx);
        let text = state.value().to_string();
        let cursor = state.cursor().min(text.len());
        let start = word_start(&text, cursor);
        let word = &text[start..cursor];
        if self.target_platforms().is_empty() {
            return None;
        }
        let items: Vec<PopupItem> = if let Some(stem) = word.strip_prefix('@') {
            self.mention_candidates(stem, cx)
                .into_iter()
                .map(PopupItem::Mention)
                .collect()
        } else if start == 0 && word.starts_with('/') {
            // A slash only triggers commands at the start of the line — "and/or"
            // or a mid-sentence path stays plain text.
            return Some(self.command_popup(&word[1..], cx));
        } else if let Some(colors) = self.color_popup(&text[..start], word) {
            colors
        } else {
            let stem = word.strip_prefix(':')?;
            self.emote_popup_candidates(stem, cx)
                .into_iter()
                .map(PopupItem::Emote)
                .collect()
        };
        Some(InputPopup {
            start,
            items,
            selected: 0,
            window_start: 0,
            empty_text: "No matches".into(),
        })
    }

    /// The command-popup state for `stem` (the typed text after the leading
    /// `/`): the send target platform's commands from the registry
    /// ([`crate::commands`]), with mod-only commands hidden unless the user can
    /// moderate that platform's channel and broadcaster-only ones (raid, role
    /// grants) hidden unless they own it. In Both send mode commands have no
    /// unambiguous target, so the popup is a single explanatory notice instead.
    pub(super) fn command_popup(&self, stem: &str, cx: &App) -> InputPopup {
        let (items, empty_text) = if self.controller.send_target() == controller::SendTarget::Both {
            (
                Vec::new(),
                "commands don't work while sending to both platforms — switch the send target",
            )
        } else {
            let items = self
                .target_platforms()
                .first()
                .map(|&platform| {
                    let model = self.channel.read(cx);
                    let can_mod = model.can_moderate(platform);
                    let owner = model.is_broadcaster(platform);
                    crate::commands::matching(platform, stem)
                        .into_iter()
                        .filter(|m| {
                            (can_mod || !m.def.mod_only) && (owner || !m.def.broadcaster_only)
                        })
                        // Commands the Twitch login tier opted out of (typing
                        // one anyway still runs it — the API returns the real
                        // error, same rule as the mod/broadcaster filters).
                        .filter(|m| {
                            platform != bks_core::Platform::Twitch
                                || !crate::session::twitch_scope_missing(m.def.twitch_scopes)
                        })
                        .map(PopupItem::Command)
                        .collect()
                })
                .unwrap_or_default();
            (items, "No matching commands")
        };
        InputPopup {
            start: 0,
            items,
            selected: 0,
            window_start: 0,
            empty_text: empty_text.into(),
        }
    }

    /// Standard Twitch color candidates when typing `/color <stem>`.
    fn color_popup(&self, prefix: &str, word: &str) -> Option<Vec<PopupItem>> {
        let trimmed = prefix.trim();
        if !trimmed.eq_ignore_ascii_case("/color") {
            return None;
        }
        if self.controller.send_target() == controller::SendTarget::Both {
            return None;
        }
        if !self
            .target_platforms()
            .contains(&bks_core::Platform::Twitch)
            || crate::session::twitch_scope_missing(crate::commands::SCOPE_CHAT_COLOR)
        {
            return None;
        }
        let stem: String = word
            .chars()
            .filter(|c| *c != '_')
            .map(|c| c.to_ascii_lowercase())
            .collect();
        let items: Vec<PopupItem> = bks_twitch::TWITCH_CHAT_COLORS
            .iter()
            .filter(|(name, _)| {
                let compact: String = name.chars().filter(|c| *c != '_').collect();
                compact.starts_with(&stem) || name.starts_with(&word.to_ascii_lowercase())
            })
            .map(|&(name, rgb)| PopupItem::Color(name, rgb))
            .collect();
        (!items.is_empty()).then_some(items)
    }

    /// The platform(s) popup candidates are drawn from: the send target
    /// narrowed to this tab's configured channels. When that intersection is
    /// empty (e.g. a Kick-only tab whose default target is Twitch), falls back
    /// to whatever chat platforms the tab has (YouTube only when targeted).
    pub(super) fn target_platforms(&self) -> Vec<bks_core::Platform> {
        use bks_core::Platform;
        let has_twitch = !self.config.twitch_channel.is_empty();
        let has_kick = !self.config.kick_channel.is_empty();
        let mut plats = Vec::new();
        match self.controller.send_target() {
            controller::SendTarget::Twitch if has_twitch => plats.push(Platform::Twitch),
            controller::SendTarget::Kick if has_kick => plats.push(Platform::Kick),
            controller::SendTarget::YouTube if !self.config.youtube_channel.is_empty() => {
                plats.push(Platform::YouTube)
            }
            controller::SendTarget::Both => {
                if has_twitch {
                    plats.push(Platform::Twitch);
                }
                if has_kick {
                    plats.push(Platform::Kick);
                }
            }
            _ => {}
        }
        if plats.is_empty() {
            if has_twitch {
                plats.push(Platform::Twitch);
            }
            if has_kick {
                plats.push(Platform::Kick);
            }
        }
        plats
    }

    /// The mention-popup candidates for `stem` (the typed word without the `@`).
    /// A bare `@` lists the broadcaster(s) first, then the most recent chatters;
    /// a non-empty stem prefix-matches every known chatter (broadcasters
    /// included) alphabetically. All matches — the popup windows them
    /// [`POPUP_VISIBLE_ITEMS`] at a time. May be empty ("No matches").
    pub(super) fn mention_candidates(&self, stem: &str, cx: &App) -> Vec<String> {
        use bks_core::Platform;
        let plats = self.target_platforms();
        let model = self.channel.read(cx);

        // Up to 2 target platforms' broadcasters: prefer the display name from
        // their most recent message in the single reverse pass below, falling
        // back to the configured channel name.
        let mut targets: Vec<(Platform, &str, Option<&str>)> = Vec::new();
        for &p in &plats {
            let channel = match p {
                Platform::Twitch => self.config.twitch_channel.as_str(),
                Platform::Kick => self.config.kick_channel.as_str(),
                _ => continue,
            };
            if !channel.is_empty() {
                targets.push((p, channel, None));
            }
        }

        if stem.is_empty() {
            // Bare `@`: single reverse pass gathers broadcaster display names
            // and deduplicated recent chatters simultaneously.
            let mut seen: HashSet<Cow<'_, str>> = HashSet::new();
            let mut recent: Vec<&str> = Vec::new();
            for row in model.rows.iter().rev() {
                let Row::Message { msg, .. } = row else {
                    continue;
                };
                if !plats.contains(&msg.platform) {
                    continue;
                }
                for (p, chan, found) in &mut targets {
                    if found.is_none()
                        && msg.platform == *p
                        && msg.author.login.eq_ignore_ascii_case(chan)
                    {
                        *found = Some(msg.author.display_name.as_str());
                    }
                }
                let name = msg.author.display_name.as_str();
                if seen.insert(lowercase_cow(name)) {
                    recent.push(name);
                }
            }
            let mut bc_seen: HashSet<Cow<'_, str>> = HashSet::with_capacity(targets.len());
            let mut out: Vec<String> = Vec::with_capacity(targets.len() + recent.len());
            for (_, chan, found) in targets {
                let display = found.unwrap_or(chan);
                if bc_seen.insert(lowercase_cow(display)) {
                    out.push(display.to_string());
                }
            }
            for name in recent {
                if !bc_seen.contains(&lowercase_cow(name)) {
                    out.push(name.to_string());
                }
            }
            return out;
        }

        let stem_lc = lowercase_cow(stem);
        let mut seen: HashSet<Cow<'_, str>> = HashSet::new();
        let mut matched: Vec<&str> = Vec::new();
        for row in model.rows.iter().rev() {
            let Row::Message { msg, .. } = row else {
                continue;
            };
            if !plats.contains(&msg.platform) {
                continue;
            }
            for (p, chan, found) in &mut targets {
                if found.is_none()
                    && msg.platform == *p
                    && msg.author.login.eq_ignore_ascii_case(chan)
                {
                    *found = Some(msg.author.display_name.as_str());
                }
            }
            let name = msg.author.display_name.as_str();
            if starts_with_ci(name, &stem_lc) && seen.insert(lowercase_cow(name)) {
                matched.push(name);
            }
        }
        for (_, chan, found) in targets {
            let display = found.unwrap_or(chan);
            if starts_with_ci(display, &stem_lc) && seen.insert(lowercase_cow(display)) {
                matched.push(display);
            }
        }
        matched.sort_by(|a, b| cmp_ci(a, b).then_with(|| a.cmp(b)));
        matched.into_iter().map(str::to_owned).collect()
    }

    /// The emote-popup candidates for `stem` (the typed word without the `:`):
    /// case-insensitive prefix matches from the send target's emote set(s),
    /// alphabetical — capped to the top matches via partial selection so large
    /// emote sets don't full-sort thousands of entries on every keystroke.
    /// Only in genuine **Both** send mode is the set restricted to emotes present
    /// on *every* targeted platform (by exact name) — a line sent to both must
    /// render on both. Otherwise (a single-platform target, including the logged-
    /// out fallback) every emote of that platform completes, so channel-specific
    /// Twitch emotes aren't dropped just because the tab also has a Kick channel.
    /// Personal Twitch emotes count as Twitch.
    pub(super) fn emote_popup_candidates(
        &self,
        stem: &str,
        cx: &App,
    ) -> Vec<std::sync::Arc<bks_core::Emote>> {
        /// Upper bound on autocomplete popup candidates: far above the visible
        /// window (`POPUP_VISIBLE_ITEMS = 4`) while letting large 7TV/personal
        /// sets avoid sorting thousands of entries on `:` or single-letter stems.
        const MAX_EMOTE_POPUP_CANDIDATES: usize = 64;
        use bks_core::Platform;
        let model = self.channel.read(cx);
        let set_for = |p: &Platform| -> Vec<&std::sync::Arc<bks_core::Emote>> {
            match p {
                Platform::Twitch => model
                    .emotes(Platform::Twitch)
                    .iter()
                    .chain(self.personal_emotes(cx).iter())
                    .collect(),
                _ => model.emotes(*p).iter().collect(),
            }
        };
        let sets: Vec<Vec<&std::sync::Arc<bks_core::Emote>>> =
            self.target_platforms().iter().map(set_for).collect();
        let Some((first, rest)) = sets.split_first() else {
            return Vec::new();
        };
        // Intersect across platforms only when the user is really sending to both;
        // a single-platform target (or the two-platform fallback used when logged
        // out) completes that platform's full set.
        let intersect = matches!(self.controller.send_target(), controller::SendTarget::Both);
        // Precompute the other platforms' name sets once — the old linear scan
        // of every other set per candidate made Both-mode O(n²·m) per keystroke.
        let rest_names: Vec<HashSet<&str>> = if intersect {
            rest.iter()
                .map(|s| s.iter().map(|e| e.name.as_str()).collect())
                .collect()
        } else {
            Vec::new()
        };
        let stem_lc = lowercase_cow(stem);
        let mut seen: HashSet<&str> = HashSet::new();
        let mut matched: Vec<&std::sync::Arc<bks_core::Emote>> = Vec::new();
        for &e in first {
            if !starts_with_ci(&e.name, &stem_lc)
                || !seen.insert(e.name.as_str())
                || !rest_names.iter().all(|s| s.contains(e.name.as_str()))
            {
                continue;
            }
            matched.push(e);
        }
        let cmp = |a: &&std::sync::Arc<bks_core::Emote>, b: &&std::sync::Arc<bks_core::Emote>| {
            cmp_ci(&a.name, &b.name).then_with(|| a.name.cmp(&b.name))
        };
        if matched.len() > MAX_EMOTE_POPUP_CANDIDATES {
            matched.select_nth_unstable_by(MAX_EMOTE_POPUP_CANDIDATES, cmp);
            matched.truncate(MAX_EMOTE_POPUP_CANDIDATES);
        }
        matched.sort_by(cmp);
        matched.into_iter().map(std::sync::Arc::clone).collect()
    }

    /// Moves the popup's highlight by `delta` (wrapping), scrolling the visible
    /// window along when the highlight steps past an edge. Returns whether it
    /// consumed the key (popup open with something to select).
    pub(super) fn popup_move(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        let Some(popup) = self.popup.as_mut() else {
            return false;
        };
        let len = popup.items.len();
        if len == 0 {
            return false;
        }
        popup.selected = (popup.selected as isize + delta).rem_euclid(len as isize) as usize;
        if popup.selected < popup.window_start {
            popup.window_start = popup.selected;
        } else if popup.selected >= popup.window_start + POPUP_VISIBLE_ITEMS {
            popup.window_start = popup.selected + 1 - POPUP_VISIBLE_ITEMS;
        }
        cx.notify();
        true
    }

    /// Inserts popup candidate `index` into the input: replaces the trigger
    /// word being completed with the candidate's text (`@Name ` for a mention,
    /// `Name ` for an emote — trailing space), keeping any
    /// text that followed it, and closes the popup.
    pub(super) fn popup_select(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(insert) = self
            .popup
            .as_ref()
            .and_then(|m| m.items.get(index))
            .map(PopupItem::insert_text)
        else {
            return;
        };
        let start = self.popup.take().map(|m| m.start).unwrap_or(0);
        let text = self.input.read(cx).value().to_string();
        let next = replace_word(&text, start.min(text.len()), &insert);
        self.input.update(cx, |state, cx| {
            state.set_value(&next, window, cx);
            state.focus(window, cx);
        });
        self.popup = None;
        cx.notify();
    }

    /// A Tab press while the popup is open: dismisses an empty ("No matches")
    /// popup, otherwise inserts the highlighted candidate — Tab confirms like
    /// Enter; Up/Down move the highlight.
    pub(super) fn popup_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.popup.as_ref().map(|m| (m.items.len(), m.selected)) {
            Some((0, _)) => {
                self.popup = None;
                cx.notify();
            }
            Some((_, ix)) => self.popup_select(ix, window, cx),
            None => {}
        }
    }

    /// The autocomplete popup, anchored just above the input bar (its parent).
    /// Rows are clickable; the highlighted one tracks Up/Down. Only
    /// [`POPUP_VISIBLE_ITEMS`] rows show at once — the window follows the
    /// highlight (and the mouse wheel), with muted "N more" hints past each
    /// edge. Emote rows show a first-frame poster thumbnail (cheap — no full
    /// animation decode while typing) next to the name.
    pub(super) fn render_input_popup(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let popup = self.popup.as_ref()?;
        let more_hint = |n: usize, arrow: &str| {
            div()
                .px_2()
                .text_size(px(11.))
                .text_color(cx.theme().muted_foreground)
                .child(SharedString::from(format!("{arrow} {n} more")))
                .into_any_element()
        };
        let len = popup.items.len();
        let win_start = popup.window_start.min(len.saturating_sub(1));
        let win_end = (win_start + POPUP_VISIBLE_ITEMS).min(len);
        let mut body: Vec<gpui::AnyElement> = Vec::new();
        if popup.items.is_empty() {
            body.push(
                div()
                    .px_2()
                    .py_1()
                    .text_size(px(13.))
                    .text_color(cx.theme().muted_foreground)
                    .child(popup.empty_text.clone())
                    .into_any_element(),
            );
        } else {
            if win_start > 0 {
                body.push(more_hint(win_start, "▲"));
            }
            body.extend(
                popup
                    .items
                    .iter()
                    .enumerate()
                    .take(win_end)
                    .skip(win_start)
                    .map(|(ix, item)| {
                        let selected = ix == popup.selected;
                        let content: gpui::AnyElement = match item {
                            PopupItem::Mention(name) => {
                                SharedString::from(name.clone()).into_any_element()
                            }
                            PopupItem::Emote(e) => h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    img(SharedString::from(format!(
                                        "{}{}",
                                        crate::image_cache::POSTER_PREFIX,
                                        e.url
                                    )))
                                    .image_cache(&self.image_cache)
                                    .h(px(20.))
                                    .max_w(px(40.)),
                                )
                                .child(SharedString::from(e.name.clone()))
                                .into_any_element(),
                            PopupItem::Command(m) => {
                                // YouTube's ban is a "hide"; say so where it applies.
                                let note = (self.target_platforms().first()
                                    == Some(&bks_core::Platform::YouTube))
                                .then(|| crate::commands::youtube_note(&format!("/{}", m.name)))
                                .flatten();
                                let description = match note {
                                    Some(note) => format!("{}. {note}", m.def.description),
                                    None => m.def.description.to_string(),
                                };
                                v_flex()
                                    .child(SharedString::from(m.usage()))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .when(!selected, |d| {
                                                d.text_color(cx.theme().muted_foreground)
                                            })
                                            .child(SharedString::from(description)),
                                    )
                                    .into_any_element()
                            }
                            PopupItem::Color(name, rgb) => h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .size(px(12.))
                                        .rounded_sm()
                                        .border_1()
                                        .border_color(cx.theme().border)
                                        .bg(gpui::rgb(*rgb)),
                                )
                                .child(SharedString::from(*name))
                                .into_any_element(),
                        };
                        div()
                            .id(("popup-item", ix))
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_size(px(14.))
                            .when(selected, |d| {
                                d.bg(cx.theme().accent)
                                    .text_color(cx.theme().accent_foreground)
                            })
                            .hover(|d| d.bg(cx.theme().accent.opacity(0.7)))
                            .child(content)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, window, cx| {
                                    this.popup_select(ix, window, cx);
                                }),
                            )
                            .into_any_element()
                    }),
            );
            if win_end < len {
                body.push(more_hint(len - win_end, "▼"));
            }
        }
        Some(
            v_flex()
                .id("input-popup")
                .occlude()
                .absolute()
                .bottom(gpui::relative(1.))
                .left(px(8.))
                .min_w(px(200.))
                .max_w(px(320.))
                .p_1()
                .bg(cx.theme().popover)
                .text_color(cx.theme().popover_foreground)
                .border_1()
                .border_color(cx.theme().border)
                .rounded_lg()
                .shadow_lg()
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    if this.popup.take().is_some() {
                        cx.notify();
                    }
                }))
                // Wheel scrolling shifts the visible window (the highlight stays
                // where it is, like a listbox); wheel up at the top / down at the
                // bottom is a no-op.
                .on_scroll(cx.listener(|this, ev: &gpui::ScrollEvent, _, cx| {
                    let Some(popup) = this.popup.as_mut() else {
                        return;
                    };
                    let max = popup.items.len().saturating_sub(POPUP_VISIBLE_ITEMS);
                    let dy = ev.delta.pixel_delta(px(20.)).y;
                    let step: isize = match dy {
                        d if d > px(0.) => -1,
                        d if d < px(0.) => 1,
                        _ => return,
                    };
                    let next = (popup.window_start as isize + step).clamp(0, max as isize) as usize;
                    if next != popup.window_start {
                        popup.window_start = next;
                        cx.notify();
                    }
                }))
                .children(body)
                .into_any_element(),
        )
    }

    /// A clickable chip showing/cycling the send target — only when the tab
    /// has two or more sendable targets (`Controller::send_targets`).
    pub(super) fn send_target_toggle(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if self.controller.send_targets().len() < 2 {
            return None;
        }
        use bks_core::Platform;
        // The icons that represent the current target, plus a tooltip label so the
        // meaning stays discoverable now that the letters are gone.
        let (platforms, tip): (&[Platform], &str) = match self.controller.send_target() {
            controller::SendTarget::Twitch => (&[Platform::Twitch], "Sending to Twitch"),
            controller::SendTarget::Kick => (&[Platform::Kick], "Sending to Kick"),
            controller::SendTarget::YouTube => (&[Platform::YouTube], "Sending to YouTube"),
            controller::SendTarget::Both => (
                &[Platform::Twitch, Platform::Kick],
                "Sending to Twitch + Kick",
            ),
        };
        // A subtle accent ring in the active platform's brand color (Both → neutral),
        // contrast-adjusted against the chrome surface so light themes stay legible.
        let ring_platform = match self.controller.send_target() {
            controller::SendTarget::Twitch => Some(Platform::Twitch),
            controller::SendTarget::Kick => Some(Platform::Kick),
            controller::SendTarget::YouTube => Some(Platform::YouTube),
            controller::SendTarget::Both => None,
        };
        let ring = render::palette().platform_ring_color(ring_platform);
        let icons = platforms.iter().filter_map(|p| {
            crate::assets::platform_icon_url(*p).map(|url| {
                img(SharedString::from(url))
                    .id(SharedString::from(p.label()))
                    .h(px(17.))
                    .w(px(17.))
            })
        });
        let tip = SharedString::from(tip);
        // Compact — it sits *inside* the input box as its prefix: a small pill
        // ringed in the active platform's color, click cycles the target.
        Some(
            h_flex()
                .id("send-target")
                .gap_1()
                .px_1p5()
                .py_0p5()
                .rounded_sm()
                .border_1()
                .border_color(gpui::rgb(ring))
                .cursor_pointer()
                .hover(|s| s.bg(render::chrome_hover()))
                .children(icons)
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.controller.cycle_send_target();
                        cx.notify();
                    }),
                )
                .into_any_element(),
        )
    }

    /// The status-bar button opening the Twitch viewer list — only when this tab
    /// has a Twitch channel (Kick/YouTube expose no chatters API at all). Lives
    /// on the status bar (a while-live, mods-only feature), and `/viewers` /
    /// `/chatters` still open it any time.
    pub(super) fn viewerlist_button(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if self.config.twitch_channel.is_empty()
            || crate::session::twitch_scope_missing(commands::SCOPE_CHATTERS)
        {
            return None;
        }
        Some(
            div()
                .id("viewer-list-toggle")
                .px_1p5()
                .rounded_sm()
                .cursor_pointer()
                .text_color(cx.theme().muted_foreground)
                .hover(|s| {
                    s.bg(render::chrome_hover())
                        .text_color(cx.theme().foreground)
                })
                .child(SharedString::from("👥"))
                .tooltip(|window, cx| {
                    Tooltip::new("Viewer list (mods only — Twitch restriction)").build(window, cx)
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.open_viewer_list(cx)),
                )
                .into_any_element(),
        )
    }

    /// The input's placeholder text: names where a plain message goes, from the
    /// tab's channels + logins + send target. Not logged in anywhere → a login
    /// hint instead. The leading space keeps the muted text clear of the caret,
    /// which the kit blinks exactly on the first glyph's left edge.
    pub(super) fn composer_placeholder(&self) -> Cow<'static, str> {
        if self.config.read_only() {
            return Cow::Borrowed(" This tab is read-only");
        }
        let has_twitch = !self.config.twitch_channel.trim().is_empty();
        let has_kick = !self.config.kick_channel.trim().is_empty();
        let has_youtube = !self.config.youtube_channel.trim().is_empty();
        let twitch = has_twitch && self.controller.twitch_logged_in();
        let kick = has_kick && self.controller.kick_logged_in();
        let youtube = has_youtube && self.controller.youtube_logged_in();
        let text = match self.controller.send_target() {
            controller::SendTarget::YouTube if youtube => " Send a message to YouTube",
            controller::SendTarget::Both if twitch && kick => " Send a message to Twitch + Kick",
            controller::SendTarget::Kick if kick => " Send a message to Kick",
            controller::SendTarget::Twitch if twitch => " Send a message to Twitch",
            _ if twitch => " Send a message to Twitch",
            _ if kick => " Send a message to Kick",
            _ if youtube => " Send a message to YouTube",
            _ => " Log in from Settings (⚙) → Account to chat",
        };
        Cow::Borrowed(text)
    }

    /// The composer under the chat log: the emote picker (when open), the
    /// "replying to" bar, and the input row. Rendered inside the chat panel's
    /// cell so it spans the chat column — with side panels open the input stays
    /// under the chat, not stretched across the whole window. The send-target
    /// toggle and the emote-picker button live *inside* the input box
    /// (prefix/suffix), so there's no button row to misalign.
    /// Compact composer controls for filtering the single chat pane and
    /// toggling split chat.
    pub(super) fn render_chat_pane_controls(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let single_panel = self.config.layout.columns.len() == 1
            && self.config.layout.columns[0].panels.len() == 1;
        let filter_active = self.config.chat_filter.is_active();
        let split_active = self.has_split_chat();
        let filter_tip = SharedString::from(match self.config.chat_filter.summary() {
            Some(s) => format!("Chat filters: {s}"),
            None => "Chat filters".to_string(),
        });
        let split_tip = if split_active {
            "Close split chat"
        } else {
            "Split chat"
        };
        h_flex()
            .flex_none()
            .gap_0p5()
            .items_center()
            .when(single_panel, |row| {
                row.child(
                    div()
                        .id("composer-chat-filter")
                        .debug_selector(|| "composer-chat-filter".to_string())
                        .px_1p5()
                        .py_1()
                        .rounded_md()
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .text_color(if filter_active {
                            gpui::Hsla::from(gpui::rgb(render::accent()))
                        } else {
                            cx.theme().muted_foreground
                        })
                        .hover(|s| s.bg(cx.theme().secondary))
                        .tooltip(move |window, cx| {
                            Tooltip::new(filter_tip.clone()).build(window, cx)
                        })
                        .child(Icon::new(IconName::Settings2).size(px(14.)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, ev: &gpui::MouseDownEvent, _, cx| {
                                this.open_filter_popup(
                                    crate::tabs::ChatPane::Primary,
                                    ev.position,
                                    cx,
                                );
                            }),
                        ),
                )
            })
            .child(
                div()
                    .id("composer-split-chat")
                    .debug_selector(|| "composer-split-chat".to_string())
                    .px_1p5()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .text_color(if split_active {
                        gpui::Hsla::from(gpui::rgb(render::accent()))
                    } else {
                        cx.theme().muted_foreground
                    })
                    .hover(|s| s.bg(cx.theme().secondary))
                    .tooltip(move |window, cx| Tooltip::new(split_tip).build(window, cx))
                    .child(Icon::new(IconName::PanelRight).size(px(14.)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.toggle_split_chat(cx);
                        }),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn render_composer(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        if self.config.read_only() {
            return h_flex()
                .w_full()
                .px_3()
                .py_2()
                .justify_between()
                .items_center()
                .text_color(cx.theme().muted_foreground)
                .child("This tab is read-only")
                .child(self.render_chat_pane_controls(cx))
                .into_any_element();
        }
        // Tab completion. A single-line `Input` binds Tab to its
        // `IndentInline` action, which for a non-indentable input
        // just *propagates* (no-op) — so the keystroke falls through
        // to Root's Tab → focus_next, moving focus away. We catch
        // that same `IndentInline` action on this ancestor (it runs
        // after the input's no-op) and run completion instead,
        // stopping propagation so focus doesn't move. Raw key
        // listeners can't be used here: gpui dispatches action
        // bindings before raw KeyDown listeners, and the input
        // consumes the keystroke as an action first.
        //
        // The autocomplete popup's keys need `capture_action`
        // instead: unlike Tab, the input *consumes* Up/Down/
        // Enter/Escape (single-line MoveUp/MoveDown return
        // without propagating; Enter emits PressEnter = send),
        // so a bubble-phase listener here never sees them.
        // Capture runs before the input's handler; when the
        // popup is closed each handler does nothing and the key
        // flows through normally.
        // The kit pads the input 12px each side; tighten the left so the
        // send-target pill hugs the box's edge (the right side is re-asserted
        // by the kit when a suffix is set — the picker button carries a
        // negative margin instead).
        let mut input = Input::new(&self.input)
            .pl(px(6.))
            .suffix(self.picker_button(cx));
        if let Some(toggle) = self.send_target_toggle(cx) {
            input = input.prefix(toggle);
        }
        v_flex()
            .w_full()
            .flex_none()
            // The emote picker, when open, sits between the feed and the input.
            .when(self.picker_open, |col| {
                col.child(self.render_emote_picker(cx))
            })
            // Active chat restrictions (follower-only, slow, ...), when any —
            // only when placed above the input (not at the top, or hidden).
            .when(
                crate::settings::chat_modes_placement()
                    == crate::settings::ChatModesPlacement::Bottom,
                |col| col.children(self.render_mode_bar(false, cx)),
            )
            // The "replying to" bar, when a reply is pending, sits just above input.
            .children(self.render_reply_bar(cx))
            .child(
                h_flex()
                    .w_full()
                    .relative()
                    .px_2()
                    .py_1p5()
                    .gap_1p5()
                    .items_center()
                    // The input bar sits on the chrome tone (one elevation step
                    // above the log), separated by a hairline instead of a
                    // recessed slab.
                    .bg(gpui::rgb(render::tab_bar_bg()))
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        div()
                            .flex_1()
                            .on_action(cx.listener(
                                |this, _: &gpui_component::input::IndentInline, window, cx| {
                                    if this.popup.is_some() {
                                        this.popup_tab(window, cx);
                                        cx.stop_propagation();
                                    } else if this.complete_input(window, cx) {
                                        cx.stop_propagation();
                                    }
                                },
                            ))
                            .capture_action(cx.listener(
                                |this, _: &gpui_component::input::MoveUp, window, cx| {
                                    // Popup selection first; else recall older history.
                                    if this.popup_move(-1, cx)
                                        || this.history_recall(-1, window, cx)
                                    {
                                        cx.stop_propagation();
                                    }
                                },
                            ))
                            .capture_action(cx.listener(
                                |this, _: &gpui_component::input::MoveDown, window, cx| {
                                    if this.popup_move(1, cx)
                                        || this.history_recall(1, window, cx)
                                        || this.clear_typed_draft(window, cx)
                                    {
                                        cx.stop_propagation();
                                    }
                                },
                            ))
                            .capture_action(cx.listener(
                                |this, _: &gpui_component::input::Enter, window, cx| {
                                    let Some(popup) = this.popup.as_ref() else {
                                        return;
                                    };
                                    if popup.items.is_empty() {
                                        // "No matches": close and let the Enter
                                        // through to send the line as typed.
                                        this.popup = None;
                                        cx.notify();
                                        return;
                                    }
                                    let ix = popup.selected;
                                    // Already fully typed (e.g. "/slow" with
                                    // "/slow" highlighted): inserting again
                                    // would just demand a second Enter — close
                                    // the popup and let this one send.
                                    if let Some(item) = popup.items.get(ix) {
                                        let state = this.input.read(cx);
                                        let text = state.value().to_string();
                                        let cursor = state.cursor().min(text.len());
                                        let word = &text[word_start(&text, cursor)..cursor];
                                        if item.insert_text().eq_ignore_ascii_case(word) {
                                            this.popup = None;
                                            cx.notify();
                                            return;
                                        }
                                    }
                                    this.popup_select(ix, window, cx);
                                    cx.stop_propagation();
                                },
                            ))
                            .capture_action(cx.listener(
                                |this, _: &gpui_component::input::Escape, _, cx| {
                                    if this.popup.take().is_some()
                                        || this.filter_popup.take().is_some()
                                    {
                                        cx.stop_propagation();
                                        cx.notify();
                                    }
                                },
                            ))
                            .child(input),
                    )
                    .when(
                        !self.config.twitch_channel.is_empty()
                            && self
                                .channel
                                .read(cx)
                                .is_broadcaster(bks_core::Platform::Twitch),
                        |row| {
                            row.child(
                                gpui_component::button::Button::new("open-stream-tools")
                                    .icon(gpui_component::IconName::LayoutDashboard)
                                    .label("Tools")
                                    .ghost()
                                    .small()
                                    .compact()
                                    .tooltip("Stream Tools — Polls, Predictions, Redemptions")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.open_stream_tools(cx);
                                    })),
                            )
                        },
                    )
                    .child(self.render_chat_pane_controls(cx))
                    .children(self.render_input_popup(cx)),
            )
            .into_any_element()
    }
}

/// Borrows `s` directly when it is already ASCII-lowercase, avoiding a heap
/// allocation in autocomplete dedup sets.
fn lowercase_cow(s: &str) -> Cow<'_, str> {
    if s.bytes().all(|b| b.is_ascii() && !b.is_ascii_uppercase()) {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(s.to_lowercase())
    }
}

/// Allocation-free case-insensitive lexicographical comparison for sorting
/// autocomplete candidates without allocating `to_lowercase()` keys per entry.
fn cmp_ci(a: &str, b: &str) -> Ordering {
    if a.is_ascii() && b.is_ascii() {
        for (ab, bb) in a.bytes().zip(b.bytes()) {
            let ord = ab.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
            if ord != Ordering::Equal {
                return ord;
            }
        }
        return a.len().cmp(&b.len());
    }
    a.chars()
        .flat_map(char::to_lowercase)
        .cmp(b.chars().flat_map(char::to_lowercase))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lowercase_cow_borrows_ascii_lowercase_strings() {
        assert!(matches!(
            lowercase_cow("alice_123"),
            Cow::Borrowed("alice_123")
        ));
        assert!(matches!(lowercase_cow("Alice"), Cow::Owned(ref s) if s == "alice"));
        assert!(matches!(lowercase_cow("Ördög"), Cow::Owned(ref s) if s == "ördög"));
    }

    #[test]
    fn cmp_ci_orders_case_insensitively() {
        assert_eq!(cmp_ci("alpha", "BETA"), Ordering::Less);
        assert_eq!(cmp_ci("Beta", "beta"), Ordering::Equal);
        assert_eq!(cmp_ci("KappaPride", "kappa"), Ordering::Greater);
        assert_eq!(cmp_ci("Ördög", "ördög"), Ordering::Equal);
    }
}
