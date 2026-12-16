use super::*;
use gpui_component::input::Input;

/// The ignore/suppress input placeholder for an add-entry mode. The static
/// table above seeds the Text one on creation; mode-segment clicks and the
/// editor keep it pointed at the current mode.
pub(super) fn term_placeholder(kind: TermEntryKind) -> &'static str {
    match kind {
        TermEntryKind::Text => "Word or phrase (e.g. buy now)",
        TermEntryKind::Regex => "Regular expression (e.g. (twitch\\.)?facepunch\\.com)",
        TermEntryKind::User => "Username (e.g. StreamElements)",
    }
}
/// Whether a term list is mention terms, ignore terms, or suppress terms.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TermKind {
    Mentions,
    Ignore,
    Suppress,
}

/// Whether a term list edits the app-wide (global) terms or one tab's own terms.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TermScope {
    Global,
    Tab(usize),
}

/// What an ignore/suppress editor's Add button composes from the input: the
/// text verbatim, a `re:` regex, or a `user:` rule (with the platform picked in
/// the selector). Mentions editors are always plain text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum TermEntryKind {
    #[default]
    Text,
    Regex,
    User,
}

/// One editable term list: a kind (mentions/ignore) at a scope (global/per-tab).
/// The per-tab lists are unioned with the global ones — see `tab_mentions` /
/// `tab_ignore`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct TermList {
    pub(crate) kind: TermKind,
    pub(crate) scope: TermScope,
}

impl TermList {
    pub(super) fn global(kind: TermKind) -> Self {
        Self {
            kind,
            scope: TermScope::Global,
        }
    }
    pub(super) fn tab(kind: TermKind, ix: usize) -> Self {
        Self {
            kind,
            scope: TermScope::Tab(ix),
        }
    }

    pub(super) fn title(self) -> &'static str {
        match (self.kind, self.scope) {
            (TermKind::Mentions, TermScope::Global) => "Mentions",
            (TermKind::Ignore, TermScope::Global) => "Ignore",
            (TermKind::Suppress, TermScope::Global) => "Suppress",
            (TermKind::Mentions, TermScope::Tab(_)) => "Extra mentions (this tab)",
            (TermKind::Ignore, TermScope::Tab(_)) => "Extra ignore (this tab)",
            (TermKind::Suppress, TermScope::Tab(_)) => "Extra suppress (this tab)",
        }
    }

    /// Stem for per-term element ids; includes the scope so a global and a per-tab
    /// editor on screen at once don't collide.
    pub(super) fn id_stem(self) -> String {
        let kind = match self.kind {
            TermKind::Mentions => "mention",
            TermKind::Ignore => "ignore",
            TermKind::Suppress => "suppress",
        };
        match self.scope {
            TermScope::Global => kind.to_string(),
            TermScope::Tab(ix) => format!("{kind}-tab{ix}"),
        }
    }

    /// The add-mode slot this editor uses (see `SettingsView::term_add_modes`):
    /// one per widget — the global and per-tab editors each share one input
    /// entity, so their mode is shared the same way. Mentions editors have no
    /// mode row and never read theirs.
    pub(super) fn mode_key(self) -> &'static str {
        match (self.kind, self.scope) {
            (TermKind::Ignore, TermScope::Global) => "ignore",
            (TermKind::Suppress, TermScope::Global) => "suppress",
            (TermKind::Ignore, TermScope::Tab(_)) => "ignore-tab",
            (TermKind::Suppress, TermScope::Tab(_)) => "suppress-tab",
            (TermKind::Mentions, _) => "mentions",
        }
    }

    pub(super) fn description(self) -> &'static str {
        match (self.kind, self.scope) {
            (TermKind::Mentions, TermScope::Global) => {
                "Highlight messages containing these words (your account names always count)."
            }
            (TermKind::Ignore, TermScope::Global) => {
                "Hide matching messages. Text matches as a case-insensitive \
                 substring — e.g. twitch.facepunch.com hides every message with \
                 that link; Regex takes a regular expression; User hides \
                 everything a chatter sends (on any platforms you pick, or all \
                 — you can also toggle this from their usercard)."
            }
            (TermKind::Suppress, TermScope::Global) => {
                "Dim matching messages instead of hiding them — the message \
                 stays in chat at very low opacity so you can skip it but still \
                 read it if you want. Same matching as ignore (Text, Regex, or \
                 User entries). If a term is in both lists, ignore wins."
            }
            (TermKind::Mentions, TermScope::Tab(_)) => {
                "Extra highlight terms for this tab only, added to your global mentions."
            }
            (TermKind::Ignore, TermScope::Tab(_)) => {
                "Hide messages in this tab only (added to your global ignore). \
                 The message still shows in other tabs on the same channel."
            }
            (TermKind::Suppress, TermScope::Tab(_)) => {
                "Dim (but keep visible) messages in this tab only, added to \
                 your global suppress."
            }
        }
    }
}
impl SettingsView {
    /// Renders one Highlights term list (Mentions or Ignore): the current terms
    /// as removable chips plus an input + Add button.
    /// The shared bell/bell-off sound-toggle chrome (mention chips + event
    /// kinds): `ringing` = the sound is on. Vector icons, not 🔔/🔕 emoji —
    /// small emoji bells render ambiguously (the plain bell read as "crossed"),
    /// so the two states looked alike.
    pub(super) fn bell_toggle(
        id: SharedString,
        ringing: bool,
        cx: &Context<Self>,
        on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
    ) -> gpui::AnyElement {
        div()
            .id(id)
            .px_1()
            .py_0p5()
            .rounded_md()
            .cursor_pointer()
            .hover(|s| s.bg(cx.theme().muted))
            .when(!ringing, |s| s.opacity(0.55))
            .child(
                gpui::svg()
                    .path(if ringing {
                        "icons/bell.svg"
                    } else {
                        "icons/bell-off.svg"
                    })
                    .size(px(14.))
                    .flex_none()
                    .text_color(cx.theme().muted_foreground),
            )
            .on_click(on_click)
            .into_any_element()
    }
    /// A mention chip's bell toggle (only mention terms get one; ignore terms
    /// have no sound). Muting is app-wide by normalized term.
    pub(super) fn term_bell(
        &self,
        id_stem: &str,
        term: &str,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let muted = self
            .settings
            .muted_mentions
            .contains(&bks_core::normalize_term(term));
        let toggle = term.to_string();
        Self::bell_toggle(
            SharedString::from(format!("bell-{id_stem}-{term}")),
            !muted,
            cx,
            cx.listener(move |this, _, _, cx| {
                this.with_app(cx, |app, cx| app.toggle_mention_mute(&toggle, cx));
            }),
        )
    }
    /// An event kind's bell toggle in the events-panel settings: whether that
    /// kind plays the alert ping when it arrives live.
    pub(super) fn event_bell(
        &self,
        ix: usize,
        kind: EventKind,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let on = self
            .tabs
            .get(ix)
            .is_some_and(|t| t.config.event_sounds.enabled(kind));
        Self::bell_toggle(
            SharedString::from(format!("event-bell-{}", kind.label())),
            on,
            cx,
            cx.listener(move |this, _, _, cx| {
                this.with_tab(cx, |app, ix, cx| {
                    let on = app.tabs[ix].config.event_sounds.enabled(kind);
                    app.set_event_sound(ix, kind, !on, cx);
                });
            }),
        )
    }
    pub(super) fn term_list_section(
        &self,
        list: TermList,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let is_mentions = list.kind == TermKind::Mentions;
        // The global Mentions list also shows the logged-in account names as
        // fixed chips (they always highlight — no ✕), so their sound is
        // muteable like any custom term's.
        let mut chips: Vec<gpui::AnyElement> = Vec::new();
        if is_mentions && list.scope == TermScope::Global {
            let state = self.session.login_state();
            // One chip per distinct name — the same handle on Twitch and Kick
            // is one mention term (matching + muting are by normalized term).
            let mut seen: Vec<String> = Vec::new();
            for name in state.twitch.into_iter().chain(state.kick) {
                let norm = bks_core::normalize_term(&name);
                if seen.contains(&norm) {
                    continue;
                }
                seen.push(norm);
                chips.push(
                    term_chip(cx)
                        .child(SharedString::from(name.clone()))
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(SharedString::from("(you)")),
                        )
                        .child(self.term_bell(&list.id_stem(), &name, cx))
                        .into_any_element(),
                );
            }
        }
        chips.extend(self.terms(list).iter().map(|term| {
            let remove = term.clone();
            // A `user:` entry renders as a labeled user chip — a mono user
            // glyph, the name, and the scope as the platform's logo (mono
            // globe = all platforms) — instead of the raw grammar string;
            // anything else shows verbatim.
            let body: gpui::AnyElement = match bks_core::parse_user_entry(term) {
                Some((platform, name)) => {
                    let scope: gpui::AnyElement = match platform {
                        Some(p) => match crate::assets::platform_icon_url(p) {
                            Some(url) => {
                                let (w, h) = crate::assets::platform_icon_size(p, 12.0);
                                img(url).w(px(w)).h(px(h)).flex_none().into_any_element()
                            }
                            None => div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(SharedString::from(p.label()))
                                .into_any_element(),
                        },
                        None => gpui::svg()
                            .path("icons/globe.svg")
                            .size(px(12.))
                            .flex_none()
                            .text_color(cx.theme().muted_foreground)
                            .into_any_element(),
                    };
                    h_flex()
                        .items_center()
                        .gap_1()
                        .child(
                            gpui::svg()
                                .path("icons/user.svg")
                                .size(px(12.))
                                .flex_none()
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(SharedString::from(name.to_string()))
                        .child(scope)
                        .into_any_element()
                }
                None => SharedString::from(term.clone()).into_any_element(),
            };
            term_chip(cx)
                .child(body)
                .when(is_mentions, |chip| {
                    chip.child(self.term_bell(&list.id_stem(), term, cx))
                })
                .child(chip_remove(
                    SharedString::from(format!("rm-{}-{remove}", list.id_stem())),
                    cx.listener(move |this, _, _, cx| this.remove_term(list, &remove, cx)),
                    cx,
                ))
                .into_any_element()
        }));

        v_flex()
            .gap_2()
            .child(section_title(list.title()))
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(SharedString::from(list.description())),
            )
            .when(is_mentions && list.scope == TermScope::Global, |s| {
                use gpui_component::switch::Switch;
                s.child(
                    setting_card().child(setting_row(
                        "Play a sound on mention",
                        Some(
                            "A term's bell button mutes just that term; streamer mode \
                         mutes all sounds unless changed in Streamer Mode settings.",
                        ),
                        Switch::new("mention-sound")
                            .small()
                            .checked(self.settings.mention_sound)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.with_app(cx, |app, cx| app.set_mention_sound(*checked, cx));
                            }))
                            .into_any_element(),
                    )),
                )
            })
            .when(!chips.is_empty(), |s| {
                s.child(h_flex().flex_wrap().gap_2().children(chips))
            })
            .when(!is_mentions, |s| s.child(self.term_add_mode_row(list, cx)))
            .child(
                // `flex_wrap` + a minimum input width: when the panel is narrow
                // the Add button wraps below instead of squeezing the input away.
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(160.))
                            .child(Input::new(self.term_input(list))),
                    )
                    .child(
                        Button::new(SharedString::from(format!("add-{}", list.id_stem())))
                            .label("Add")
                            .primary()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.add_term(list, window, cx);
                            })),
                    ),
            )
            .into_any_element()
    }
    /// The add-entry mode selector shown above an ignore/suppress editor's
    /// input: Text / Regex / User segments, plus a platform scope row while
    /// User is picked. What's selected here decides how [`add_term`](
    /// Self::add_term) composes the typed value into a list entry (typing the
    /// raw `re:`/`user:` grammar in Text mode still works). The platform row is
    /// **multi-select** — no platform picked means all platforms; picking two
    /// (say Twitch + Kick) adds one `user:` entry per platform on Add.
    pub(super) fn term_add_mode_row(
        &self,
        list: TermList,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let key = list.mode_key();
        let (add_kind, add_platforms) = self.term_add_mode(list);

        // Kind is a single choice → the kit segmented control.
        const KINDS: [TermEntryKind; 3] = [
            TermEntryKind::Text,
            TermEntryKind::Regex,
            TermEntryKind::User,
        ];
        let kind_seg = segmented(
            SharedString::from(format!("term-kind-{key}")),
            ["Text", "Regex", "User"],
            KINDS.iter().position(|k| *k == add_kind).unwrap_or(0),
            cx.listener(move |this, ix: &usize, window, cx| {
                this.term_add_modes.entry(key).or_default().0 = KINDS[*ix];
                this.sync_term_placeholder(list, window, cx);
                cx.notify();
            }),
            cx,
        );

        // Platforms are multi-select (empty = all), so they stay individual
        // toggle chips — a segmented control would imply a single choice.
        let plat_chip =
            |selected: bool, id: String, label: &'static str, cx: &mut Context<Self>| {
                let base = div()
                    .id(SharedString::from(id))
                    .flex_none()
                    .px_2p5()
                    .py_0p5()
                    .rounded_full()
                    .border_1()
                    .cursor_pointer()
                    .text_xs()
                    .child(SharedString::from(label));
                if selected {
                    base.bg(cx.theme().primary)
                        .border_color(cx.theme().primary)
                        .text_color(cx.theme().primary_foreground)
                        .font_weight(FontWeight::MEDIUM)
                } else {
                    base.border_color(cx.theme().border)
                        .text_color(cx.theme().muted_foreground)
                        .hover(|s| {
                            s.bg(cx.theme().secondary_hover)
                                .text_color(cx.theme().foreground)
                        })
                }
            };
        let all_chip = plat_chip(
            add_platforms.is_empty(),
            format!("term-plat-{key}-all"),
            "All platforms",
            cx,
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            this.term_add_modes.entry(key).or_default().1.clear();
            cx.notify();
        }));
        let one_chip =
            |platform: bks_core::Platform, label: &'static str, cx: &mut Context<Self>| {
                plat_chip(
                    add_platforms.contains(&platform),
                    format!("term-plat-{key}-{label}"),
                    label,
                    cx,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    let picked = &mut this.term_add_modes.entry(key).or_default().1;
                    if let Some(pos) = picked.iter().position(|p| *p == platform) {
                        picked.remove(pos);
                    } else {
                        picked.push(platform);
                    }
                    cx.notify();
                }))
            };

        h_flex()
            .w_full()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(kind_seg)
            .when(add_kind == TermEntryKind::User, |row| {
                row.child(
                    h_flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1()
                        .child(all_chip)
                        .child(one_chip(bks_core::Platform::Twitch, "Twitch", cx))
                        .child(one_chip(bks_core::Platform::Kick, "Kick", cx))
                        .child(one_chip(bks_core::Platform::YouTube, "YouTube", cx))
                        .child(one_chip(bks_core::Platform::TikTok, "TikTok", cx)),
                )
            })
            .into_any_element()
    }
    /// The add-entry mode of one term editor (see [`term_add_mode_row`](
    /// Self::term_add_mode_row)); plain Text + all platforms until changed.
    pub(super) fn term_add_mode(&self, list: TermList) -> (TermEntryKind, Vec<bks_core::Platform>) {
        self.term_add_modes
            .get(list.mode_key())
            .cloned()
            .unwrap_or_default()
    }
    /// Points the editor's input placeholder at its current add mode whenever
    /// the user changes the mode selector.
    pub(super) fn sync_term_placeholder(
        &self,
        list: TermList,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (kind, _) = self.term_add_mode(list);
        self.term_input(list).clone().update(cx, |s, cx| {
            s.set_placeholder(term_placeholder(kind), window, cx)
        });
    }
    pub(super) fn term_input(&self, list: TermList) -> &Entity<InputState> {
        match (list.scope, list.kind) {
            (TermScope::Global, TermKind::Mentions) => &self.settings_inputs.mention,
            (TermScope::Global, TermKind::Ignore) => &self.settings_inputs.ignore,
            (TermScope::Global, TermKind::Suppress) => &self.settings_inputs.suppress,
            (TermScope::Tab(_), TermKind::Mentions) => &self.settings_inputs.tab_mention,
            (TermScope::Tab(_), TermKind::Ignore) => &self.settings_inputs.tab_ignore,
            (TermScope::Tab(_), TermKind::Suppress) => &self.settings_inputs.tab_suppress,
        }
    }
    /// Adds the term currently in the list's input (if new), clears the input,
    /// persists, and refreshes matching. Mention terms drop a leading `@`;
    /// ignore/suppress terms are composed per the editor's add-entry mode
    /// (Text = verbatim, so a typed `re:`/`user:` prefix is kept; Regex/User
    /// wrap the value in the grammar). In User mode a multi-platform selection
    /// adds one `user:` entry per picked platform. All de-duplicate
    /// case-insensitively; the input is cleared only if something was added.
    pub(super) fn add_term(&mut self, list: TermList, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.term_input(list).clone();
        let mut term = input.read(cx).value().trim().to_string();
        if list.kind == TermKind::Mentions {
            term = term.trim_start_matches('@').to_string();
        }
        if term.is_empty() {
            return;
        }
        // One or (User mode, multiple platforms picked) more entries to add.
        let entries: Vec<String> = if list.kind == TermKind::Mentions {
            vec![term]
        } else {
            let (kind, platforms) = self.term_add_mode(list);
            match kind {
                TermEntryKind::Text => vec![term],
                TermEntryKind::Regex if term.starts_with("re:") => vec![term],
                TermEntryKind::Regex => vec![format!("re:{term}")],
                // Empty selection = all platforms (one unscoped entry).
                TermEntryKind::User if platforms.is_empty() => {
                    vec![bks_core::user_entry(None, &term)]
                }
                TermEntryKind::User => platforms
                    .iter()
                    .map(|p| bks_core::user_entry(Some(*p), &term))
                    .collect(),
            }
        };
        let added = self
            .app
            .update(cx, |app, cx| {
                self.resolve_term_list(list, app)
                    .is_some_and(|list| app.add_terms(list, entries, cx))
            })
            .unwrap_or(false);
        if added {
            input.update(cx, |s, cx| s.set_value("", window, cx));
            cx.notify();
        }
    }
}
