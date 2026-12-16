use bks_core::Message;
use gpui::prelude::*;
use gpui::{App, Context, FontWeight, MouseButton, Pixels, Point, SharedString, Window, div, px};
use gpui_component::{ActiveTheme, h_flex, v_flex};

use super::ChatView;
use super::popups::*;
use super::types::*;
use crate::{commands, controller, render, selectable};

impl ChatView {
    /// Starts a reply to the message with `msg_id`: stashes its reply identity so
    /// the next sent line threads under it, focuses the input, and shows the
    /// "replying to" bar. No-op if the row is gone.
    pub(super) fn start_reply(
        &mut self,
        platform: bks_core::Platform,
        msg_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(msg) = self.message_by_id(platform, msg_id, cx) else {
            return;
        };
        if !matches!(
            msg.platform,
            bks_core::Platform::Twitch | bks_core::Platform::Kick
        ) {
            return;
        }
        self.replying_to = Some(controller::ReplyTo {
            platform: msg.platform,
            message_id: msg.id.clone(),
            parent: bks_core::ReplyParent {
                author: msg.author.display_name.clone(),
                text: msg.raw_text.clone(),
                parent_id: Some(msg.id.clone()),
                thread_root_id: Some(msg.thread_id().to_string()),
            },
            parent_elements: msg.elements.clone(),
        });
        // If the composer shows the full thread chain, open it at the newest
        // message (chat order) with older ones scrollable above. A *fresh* scroll
        // handle each open starts with zero bounds, so `open_at_bottom`'s
        // laid-out check isn't fooled by a previous open's stale bounds.
        self.reply_chain_scroll = gpui::ScrollHandle::new();
        self.scroll_to_newest.reply_chain = true;
        self.input.update(cx, |this, cx| this.focus(window, cx));
        cx.notify();
    }

    /// Opens the thread panel seeded from `msg_id` (a reply's "replying to" line
    /// was clicked at `anchor`, window coords). The chain itself is rebuilt from
    /// the live buffer each render, so the panel keeps up as new replies land.
    pub(super) fn open_thread_panel(
        &mut self,
        msg_id: &str,
        anchor: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.thread_panel = Some(ThreadPanel {
            seed_id: msg_id.to_string(),
            anchor,
        });
        // Open at the newest message, older ones scrollable above. A *fresh*
        // scroll handle each open starts with zero bounds, so `open_at_bottom`'s
        // laid-out check isn't fooled by a previous open's stale bounds.
        self.thread_scroll = gpui::ScrollHandle::new();
        self.scroll_to_newest.panel = true;
        cx.notify();
    }

    /// Closes the thread panel.
    pub(super) fn close_thread_panel(&mut self, cx: &mut Context<Self>) {
        self.thread_panel = None;
        cx.notify();
    }

    /// One-shot "open at the newest row": while the `target`'s flag is set, snap
    /// `scroll` to the bottom. `scroll` is a *fresh* handle each open (reset in
    /// `open_thread_panel`/`start_reply`), so its `bounds()` start zero and only
    /// become non-zero once the list has actually laid out — the signal this uses
    /// to know the `scroll_to_bottom` has real content to act on before clearing
    /// the flag. Until then it keeps the flag and schedules another frame. Called
    /// from render; the view rebuilds each frame while the view is open.
    pub(super) fn open_at_bottom(
        &mut self,
        target: ScrollTarget,
        scroll: &gpui::ScrollHandle,
        cx: &mut Context<Self>,
    ) {
        let flag = match target {
            ScrollTarget::Panel => &mut self.scroll_to_newest.panel,
            ScrollTarget::ReplyChain => &mut self.scroll_to_newest.reply_chain,
        };
        if !*flag {
            return;
        }
        scroll.scroll_to_bottom();
        // A just-built list reports zero bounds for a frame (not painted yet), so
        // `scroll_to_bottom` has nothing to act on. Once it's been laid out
        // (non-zero height) the scroll has taken — whether the list overflows or
        // fits fully — so clear the flag; until then keep it and request another
        // frame. This avoids spinning on a short, non-overflowing thread (whose
        // `max_offset` stays 0).
        if scroll.bounds().size.height > px(0.) {
            *flag = false;
        } else {
            cx.notify();
        }
    }

    /// Right-click-to-tag: appends `@name ` to the composer and switches the send
    /// target to the chatter's platform so the tag lands in the right chat. The
    /// name is inserted with one leading space when the box already has content
    /// (so "hi" + tag = "hi @name ") and always a trailing space so the next word
    /// is separate. Tagging a second person on the same platform leaves the target
    /// unchanged (the switch is a no-op).
    ///
    /// UX note on cross-platform tagging: in a merged Twitch+Kick feed, tagging a
    /// Twitch user then a Kick user switches the target to Kick (the last-tagged
    /// platform wins). That's intentional — a tag is only meaningful on the
    /// platform the message goes to, so the target follows the most recent tag;
    /// the send-target toggle stays visible if the user wants to correct it.
    pub(super) fn tag_user(
        &mut self,
        display_name: &str,
        platform: bks_core::Platform,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Switch the composer to the tagged chatter's platform (a no-op notice-
        // wise when already there or the platform isn't sendable here).
        self.controller.set_send_target(platform);
        let current = self.input.read(cx).value().to_string();
        let sep = if current.is_empty() || current.ends_with(' ') {
            ""
        } else {
            " "
        };
        let next = format!("{current}{sep}@{display_name} ");
        self.input.update(cx, |state, cx| {
            state.set_value(&next, window, cx);
            state.focus(window, cx);
        });
        // Repaint so the send-target toggle reflects a possibly-switched platform.
        cx.notify();
    }

    /// Runs a moderation button's command against message `msg_id`: substitutes
    /// `{user}` (the author's login) and `{msg-id}` in the template and
    /// dispatches the line at the *row's* platform — a button on a Kick message
    /// moderates Kick no matter where the composer is sending.
    /// The placeholders are optional for known commands: a template without any
    /// gets the row's target inserted right after the command name, per the
    /// registry's usage shape (`commands::implicit_target`) — "/timeout 600
    /// spam" acts on the message's author, a bare "/delete" on the message.
    pub(super) fn run_mod_button(
        &mut self,
        platform: bks_core::Platform,
        msg_id: &str,
        command: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(msg) = self.message_by_id(platform, msg_id, cx) else {
            return;
        };
        let is_cmd = command.trim_start().starts_with('/');
        // YouTube names aren't unique, so its commands get the author's
        // channel id (plain-text templates keep the readable name).
        let by_id =
            msg.platform == bks_core::Platform::YouTube && is_cmd && !msg.author.user_id.is_empty();
        let user = if by_id {
            msg.author.user_id.as_str()
        } else {
            msg.author.login.as_str()
        };
        let Some(expanded) = commands::expand_mod_template(command, user, Some(&msg.id)) else {
            return;
        };
        match expanded {
            commands::ExpandedModTemplate::Message(text) => {
                self.controller.send_at(text, msg.platform);
            }
            commands::ExpandedModTemplate::Command { cmd, args } => {
                let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
                if self.handle_ui_command_at(&cmd, &arg_refs, msg.platform, cx) {
                    return;
                }
                self.controller
                    .handle_command_at(&cmd, &arg_refs, msg.platform);
            }
        }
    }

    /// Finds a message row by `(platform, id)` so merged multi-platform tabs
    /// never collide across platforms with matching or empty IDs.
    pub(super) fn message_by_id(
        &self,
        platform: bks_core::Platform,
        id: &str,
        cx: &App,
    ) -> Option<std::sync::Arc<Message>> {
        self.channel
            .read(cx)
            .rows
            .iter()
            .rev()
            .find_map(|row| match row {
                Row::Message { msg, .. } if msg.platform == platform && msg.id == id => {
                    Some(msg.clone())
                }
                _ => None,
            })
    }

    /// The "Replying to" bar above the input when a reply is pending. When the
    /// message being replied to is part of a multi-message thread that's still in
    /// the buffer, the bar shows the whole chain (scrollable, oldest first) so the
    /// user sees the conversation they're joining; the message they're replying to
    /// is tinted. Otherwise it's a single "Replying to name: preview" line. An ✕
    /// cancels. `None` when not replying.
    pub(super) fn render_reply_bar(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        // Copy the reply's fields so the rest of the method can take `&mut self`
        // (the chain scroll needs it) without holding a borrow of `replying_to`.
        let reply = self.replying_to.as_ref()?;
        let message_id = reply.message_id.clone();
        let parent_author = reply.parent.author.clone();
        let parent_elements = reply.parent_elements.clone();
        let reply_platform = reply.platform;
        // A stable per-reply id seed so the preview's emote images animate.
        let seed = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            message_id.hash(&mut h);
            h.finish()
        };

        let font_size = self.font_size;
        let accent = gpui::rgb(render::palette().reply);
        let label_size = font_size * 0.82;

        // A small circular ✕ that lifts on hover — a cleaner dismiss than a bare
        // glyph, matching the app's chrome buttons.
        let cancel = div()
            .id("cancel-reply")
            .flex_none()
            .size(px(font_size + 6.))
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .cursor_pointer()
            .text_color(cx.theme().muted_foreground)
            .text_size(px(font_size * 0.85))
            .hover(|s| {
                s.bg(render::chrome_hover())
                    .text_color(cx.theme().foreground)
            })
            .child(SharedString::from("✕"))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.replying_to = None;
                    this.scroll_to_newest.reply_chain = false;
                    cx.notify();
                }),
            );

        // The small reply icon + "Replying to <name>" caption, shared by both the
        // single-line bar and the thread header. `name` is emphasized in the reply
        // accent; the lead-in is muted and smaller. When a name is shown it's
        // clickable (opens the chatter's usercard on the reply's platform).
        let entity = cx.entity();
        let caption = |lead: &str, name: Option<SharedString>, fg: gpui::Hsla| {
            h_flex()
                .flex_none()
                .items_center()
                .gap_1p5()
                .child(
                    gpui::svg()
                        .path("icons/reply.svg")
                        .size(px(font_size * 0.9))
                        .flex_none()
                        .text_color(accent),
                )
                .child(
                    div()
                        .text_size(px(label_size))
                        .text_color(fg)
                        .child(SharedString::from(lead.to_string())),
                )
                .when_some(name, |row, name| {
                    let entity = entity.clone();
                    let target = name.to_string();
                    row.child(
                        div()
                            .id("reply-bar-name")
                            .text_size(px(label_size))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(accent)
                            .cursor_pointer()
                            .hover(|s| s.underline())
                            .child(name)
                            .on_mouse_down(
                                MouseButton::Left,
                                move |_, _window: &mut Window, cx: &mut App| {
                                    let name = target.clone();
                                    entity.update(cx, |this, cx| {
                                        this.open_usercard_named(&name, reply_platform, cx);
                                        cx.notify();
                                    });
                                },
                            ),
                    )
                })
        };

        // The modern reply-bar shell: a rounded, elevated pill inset from the
        // composer edges, with a reply-accent bar down its left edge — reads as a
        // distinct, dismissible affordance rather than a flat full-bleed strip.
        let shell = |body: gpui::AnyElement| {
            v_flex()
                .w_full()
                .mx_2()
                .mt_1()
                .rounded_lg()
                .bg(gpui::rgb(render::panel_bg()))
                .border_l_2()
                .border_color(accent)
                .overflow_hidden()
                .child(body)
        };

        // Reconstruct the thread the target belongs to; show the whole chain when
        // it's a real conversation (>1 message still buffered).
        let thread = self.build_thread(&message_id, cx);
        let show_chain = thread.as_ref().is_some_and(|t| t.is_multi());

        if let (true, Some(thread)) = (show_chain, thread) {
            let muted = cx.theme().muted_foreground;
            let entity = cx.entity();
            let lines: Vec<gpui::AnyElement> = thread
                .messages
                .iter()
                .map(|m| {
                    use std::hash::{Hash, Hasher};
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    m.id.hash(&mut h);
                    render::render_thread_line(
                        m,
                        font_size,
                        h.finish(),
                        m.id == message_id,
                        Some(name_click_for(&entity, m)),
                    )
                    .into_any_element()
                })
                .collect();
            // Open the chain at the newest message, older ones scrollable above.
            let scroll = self.reply_chain_scroll.clone();
            self.open_at_bottom(ScrollTarget::ReplyChain, &scroll, cx);
            let count = thread.len();
            let body = v_flex()
                .w_full()
                .child(
                    h_flex()
                        .w_full()
                        .px_2()
                        .py_1()
                        .items_center()
                        .justify_between()
                        .child(
                            caption("Replying in thread", None, muted).child(
                                div()
                                    .text_size(px(label_size))
                                    .text_color(muted)
                                    .child(SharedString::from(format!("· {count}"))),
                            ),
                        )
                        .child(cancel),
                )
                .child(
                    v_flex()
                        .id("reply-thread-chain")
                        .w_full()
                        .px_2()
                        .pb_1p5()
                        .gap_0p5()
                        // Cap the chain's height so a long thread scrolls rather
                        // than shoving the composer off-screen.
                        .max_h(px(140.))
                        .overflow_y_scroll()
                        .track_scroll(&scroll)
                        .children(lines),
                )
                .into_any_element();
            return Some(shell(body).into_any_element());
        }

        let muted = cx.theme().muted_foreground;
        let body = h_flex()
            .w_full()
            .px_2()
            .py_1()
            .gap_2()
            .items_center()
            .child(caption(
                "Replying to",
                Some(SharedString::from(parent_author)),
                muted,
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_size(px(label_size))
                    .text_color(muted)
                    .child(render::render_reply_preview(
                        &parent_elements,
                        font_size,
                        seed,
                    )),
            )
            .child(cancel)
            .into_any_element();
        Some(shell(body).into_any_element())
    }

    /// Reconstructs the thread seeded from `seed_id` off the live buffer, memoized
    /// by `(seed_id, rows_generation)` so the reply bar + thread panel (which call
    /// this every render — per keystroke while replying) don't re-scan the whole
    /// buffer unless the seed or the rows actually changed. `None` if the seed row
    /// is gone.
    pub(super) fn build_thread(&self, seed_id: &str, cx: &App) -> Option<crate::thread::Thread> {
        let model = self.channel.read(cx);
        let generation = model.rows_generation();
        // Serve from cache when the seed + buffer are unchanged (including
        // cached `None` so an aged-out seed doesn't rescan all rows per frame).
        if let Some((cached_seed, cached_gen, thread)) = self.thread_cache.borrow().as_ref()
            && cached_seed == seed_id
            && *cached_gen == generation
        {
            return thread.clone();
        }
        let messages = model.rows.iter().filter_map(|row| match row {
            Row::Message { msg, .. } => Some(msg),
            _ => None,
        });
        let thread = crate::thread::reconstruct(messages, seed_id);
        *self.thread_cache.borrow_mut() = Some((seed_id.to_string(), generation, thread.clone()));
        thread
    }

    /// The thread panel: a floating card listing the whole reply chain the clicked
    /// message belongs to, oldest at top, each row's name/`@mentions` opening the
    /// usercard. It's anchored just **above the "replying to" line the user
    /// clicked** (flipping below only when it won't fit), not centered — a
    /// full-window transparent layer catches an outside click to dismiss. The
    /// header has an ✕ and a "Reply to thread" button that replies to the message
    /// the panel was opened on (the seed). `None` when the panel is closed or its
    /// seed scrolled out of the buffer.
    pub(super) fn render_thread_panel(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let (seed_id, anchor) = self
            .thread_panel
            .as_ref()
            .map(|t| (t.seed_id.clone(), t.anchor))?;
        let thread = self.build_thread(&seed_id, cx)?;
        let entity = cx.entity();

        // Each message renders against a throwaway selection (the panel isn't part
        // of the log's drag-select); names + mentions open usercards like the log.
        let selection = selectable::Selection::new();
        selection.begin_frame();
        let mut ordinal = 0usize;
        let font_size = self.font_size;

        // Read the shared model once to snapshot which of this thread's messages
        // are struck (ban/delete), then drop the borrow — the render loop below
        // doesn't touch the model, so it can't re-borrow it per row.
        let struck_ids: std::collections::HashSet<&str> = {
            let model = self.channel.read(cx);
            thread
                .messages
                .iter()
                .filter(|m| model.is_struck(m))
                .map(|m| m.id.as_str())
                .collect()
        };
        let rows: Vec<gpui::AnyElement> = thread
            .messages
            .iter()
            .map(|msg| {
                let is_seed = msg.id == seed_id;
                let handlers = render::RowHandlers {
                    name_click: Some(name_click_for(&entity, msg)),
                    mention_click: Some(mention_click_for(&entity, msg)),
                    ..Default::default()
                };
                let struck = struck_ids.contains(msg.id.as_str());
                let body = render::render_message(
                    msg,
                    render::RowFlags {
                        struck,
                        ..Default::default()
                    },
                    font_size,
                    &selection,
                    &mut ordinal,
                    handlers,
                );
                let mut row = div().w_full().px_2().py_0p5().child(body);
                if is_seed {
                    // The message the user clicked from: a subtle tint + accent bar
                    // so it's findable in a long thread (tint only, not the text).
                    row = row
                        .bg(cx.theme().secondary)
                        .rounded_md()
                        .border_l_2()
                        .border_color(cx.theme().primary);
                }
                row.into_any_element()
            })
            .collect();

        let count = thread.len();
        // "Reply to thread" replies to the message the panel was opened on (the
        // one the user clicked), not the newest — the resulting thread is the same
        // either way (every member shares the root), and replying to the message
        // in view matches intent. Falls back to the newest if the seed somehow
        // isn't in the rebuilt chain.
        let reply_target = thread
            .messages
            .iter()
            .find(|m| m.id == seed_id)
            .or_else(|| thread.messages.last())
            .map(|m| (m.platform, m.id.clone()));

        let header = h_flex()
            .w_full()
            .px_3()
            .py_2()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(cx.theme().foreground)
                    .child(SharedString::from(format!("Thread ({count})"))),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .when_some(reply_target, |row, (platform, target)| {
                        row.child(
                            div()
                                .id("thread-reply")
                                .px_2()
                                .py_0p5()
                                .rounded_md()
                                .cursor_pointer()
                                .bg(cx.theme().secondary)
                                .text_color(cx.theme().secondary_foreground)
                                .text_size(px(font_size - 1.))
                                .child(SharedString::from("↩ Reply to thread"))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, window, cx| {
                                        this.close_thread_panel(cx);
                                        this.start_reply(platform, &target, window, cx);
                                    }),
                                ),
                        )
                    })
                    .child(
                        div()
                            .id("thread-close")
                            .px_1()
                            .cursor_pointer()
                            .text_color(cx.theme().muted_foreground)
                            .child(SharedString::from("✕"))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| this.close_thread_panel(cx)),
                            ),
                    ),
            );

        // Fixed card box so its placement above the click can be computed. The
        // list inside scrolls when the thread is taller than the body budget.
        const CARD_W: f32 = 440.;
        const CARD_H: f32 = 360.;
        const GAP: f32 = 8.;
        let card = v_flex()
            .id("thread-panel")
            .w(px(CARD_W))
            .h(px(CARD_H))
            .bg(cx.theme().popover)
            .border_1()
            .border_color(cx.theme().border)
            .rounded_lg()
            .shadow_lg()
            .text_color(cx.theme().popover_foreground)
            .text_size(px(font_size))
            .child(header)
            .child(
                v_flex()
                    .id("thread-panel-list")
                    .flex_1()
                    .min_h_0()
                    .py_1()
                    .overflow_y_scroll()
                    .track_scroll(&self.thread_scroll)
                    .children(rows),
            );

        // Open at the newest message: snap to the bottom on the first render(s)
        // after opening, until the list has laid out and the scroll takes (a
        // just-built list reports max_offset 0 for a frame).
        let scroll = self.thread_scroll.clone();
        self.open_at_bottom(ScrollTarget::Panel, &scroll, cx);

        // Place the card above the clicked line (its bottom GAP px above the
        // click), flipping below only when it won't fit; clamp to the viewport.
        // Same window→overlay-local conversion as the link-preview card: this
        // renders in the same `inset_0` layer, so it reuses `link_preview_offset`
        // (kept warm by the always-on probe).
        let viewport = window.viewport_size();
        let vw = f32::from(viewport.width);
        let vh = f32::from(viewport.height);
        let ax = f32::from(anchor.x);
        let ay = f32::from(anchor.y);
        // Center horizontally on the click, clamped into the viewport.
        let x = (ax - CARD_W / 2.).min(vw - CARD_W - 8.).max(8.);
        // The click sits mid-line; the line is ~one chat line tall.
        let half_line = self.font_size * 0.9;
        let line_top = ay - half_line;
        let line_bottom = ay + half_line;
        let top = if line_top - GAP - CARD_H >= 8. {
            line_top - GAP - CARD_H
        } else {
            (line_bottom + GAP).min(vh - CARD_H - 8.).max(8.)
        };
        let offset = self.link_preview_offset.get();
        let local_x = x - f32::from(offset.x);
        let local_top = top - f32::from(offset.y);

        // A full-window transparent layer catches an outside click to dismiss; the
        // card sits on top (its own clicks occluded so they don't dismiss).
        let layer = div()
            .id("thread-backdrop")
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.close_thread_panel(cx)),
            )
            .child(
                div()
                    .absolute()
                    .left(px(local_x))
                    .top(px(local_top))
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, _, _| {})
                    .child(card),
            );

        Some(
            gpui::deferred(
                gpui::image_cache(self.image_cache.clone())
                    .absolute()
                    .inset_0()
                    .child(layer),
            )
            .into_any_element(),
        )
    }
}
