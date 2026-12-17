use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::{Badge, Message, MessageElement};

/// Channel roles resolved for a message author across platforms.
///
/// Most platforms expose these via [`Author::badges`](crate::Author::badges);
/// platforms that track role standing out-of-band (such as YouTube) can merge
/// an extra `AuthorRoles` alongside the badge-derived one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AuthorRoles {
    pub broadcaster: bool,
    pub moderator: bool,
    pub vip: bool,
    pub subscriber: bool,
}

impl AuthorRoles {
    /// Extracts author roles from normalized platform badges.
    pub fn from_badges(badges: &[Arc<Badge>]) -> Self {
        let mut roles = Self::default();
        for badge in badges {
            let set_id = badge.id.split('/').next().unwrap_or("");
            match set_id {
                "broadcaster" => roles.broadcaster = true,
                "moderator" | "lead_moderator" => roles.moderator = true,
                "vip" => roles.vip = true,
                "subscriber" | "founder" | "member" => roles.subscriber = true,
                _ => {}
            }
        }
        roles
    }

    /// Combines two role sets using logical OR per role.
    pub fn merge(self, other: Self) -> Self {
        Self {
            broadcaster: self.broadcaster || other.broadcaster,
            moderator: self.moderator || other.moderator,
            vip: self.vip || other.vip,
            subscriber: self.subscriber || other.subscriber,
        }
    }
}

/// Invisible filler characters commonly appended to bypass duplicate-message
/// filters (Twitch/7TV/Chatterino). Treated as whitespace when checking whether
/// a message contains only emotes.
fn is_invisible_filler(ch: char) -> bool {
    matches!(
        ch,
        '\u{034F}'
            | '\u{115F}'
            | '\u{1160}'
            | '\u{17B4}'
            | '\u{17B5}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2800}'
            | '\u{3164}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

/// Returns `true` when `msg` contains at least one emote token and no visible
/// non-emote content (text, mentions, links, or GIFs).
pub fn is_emote_only(msg: &Message) -> bool {
    let mut has_emote = false;
    for el in &msg.elements {
        match el {
            MessageElement::Emote(_) => has_emote = true,
            MessageElement::Text { text, .. } => {
                if text
                    .chars()
                    .any(|ch| !ch.is_whitespace() && !is_invisible_filler(ch))
                {
                    return false;
                }
            }
            MessageElement::Mention { .. } | MessageElement::Link(_) | MessageElement::Gif(_) => {
                return false;
            }
        }
    }
    has_emote
}

/// Returns `true` when the author carries a platform bot badge (`bot-badge` on
/// Twitch, `bot` on Kick).
pub fn is_bot_message(msg: &Message) -> bool {
    msg.author.badges.iter().any(|badge| {
        let set_id = badge.id.split('/').next().unwrap_or("");
        matches!(set_id, "bot-badge" | "bot")
    })
}

/// Per-pane message filter persisted in tab configuration.
///
/// Allowlist toggles (`only_*`) act as a union (OR semantics when one or more
/// are enabled). Content toggles (`hide_emote_only`, `hide_bots`, `hide_events`)
/// act as additional exclusions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatFilter {
    pub only_broadcaster: bool,
    pub only_moderators: bool,
    pub only_vips: bool,
    pub only_subscribers: bool,
    pub only_mentions: bool,
    pub hide_emote_only: bool,
    pub hide_bots: bool,
    pub hide_events: bool,
}

impl ChatFilter {
    /// Whether any filter rule is currently enabled.
    pub fn is_active(&self) -> bool {
        self.has_include_filter() || self.hide_emote_only || self.hide_bots || self.hide_events
    }

    /// Whether at least one role allowlist toggle is enabled.
    pub fn has_role_filter(&self) -> bool {
        self.only_broadcaster || self.only_moderators || self.only_vips || self.only_subscribers
    }

    /// Whether at least one allowlist toggle (`only_*`) is enabled.
    pub fn has_include_filter(&self) -> bool {
        self.has_role_filter() || self.only_mentions
    }

    /// Whether `msg` passes this filter, given any out-of-band `extra_roles` and
    /// whether it matched this active chat's mention terms (`mentioned`).
    pub fn matches_message(
        &self,
        msg: &Message,
        extra_roles: AuthorRoles,
        mentioned: bool,
    ) -> bool {
        if self.hide_bots && is_bot_message(msg) {
            return false;
        }
        if self.has_include_filter() {
            let mention_match = self.only_mentions && mentioned;
            if !mention_match {
                let roles = AuthorRoles::from_badges(&msg.author.badges).merge(extra_roles);
                let role_match = (self.only_broadcaster && roles.broadcaster)
                    || (self.only_moderators && roles.moderator)
                    || (self.only_vips && roles.vip)
                    || (self.only_subscribers && roles.subscriber);
                if !role_match {
                    return false;
                }
            }
        }
        !(self.hide_emote_only && is_emote_only(msg))
    }

    /// Whether non-chat rows (events, live status, system notices) are shown.
    pub fn allows_non_chat_row(&self) -> bool {
        !self.hide_events
    }

    /// Concise human-readable summary of active filters, or `None` when inactive.
    pub fn summary(&self) -> Option<String> {
        if !self.is_active() {
            return None;
        }
        let mut parts = Vec::new();
        let mut included = Vec::new();
        if self.only_broadcaster {
            included.push("Broadcaster");
        }
        if self.only_moderators {
            included.push("Mods");
        }
        if self.only_vips {
            included.push("VIPs");
        }
        if self.only_subscribers {
            included.push("Subs");
        }
        if self.only_mentions {
            included.push("Mentions");
        }
        if !included.is_empty() {
            parts.push(included.join(", "));
        }
        if self.hide_emote_only {
            parts.push("No emote-only".to_string());
        }
        if self.hide_bots {
            parts.push("No bots".to_string());
        }
        if self.hide_events {
            parts.push("No events".to_string());
        }
        Some(parts.join(" · "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Author, Emote, EmoteTooltip, GifData, LinkData, Platform};
    use chrono::Utc;

    fn badge(id: &str) -> Arc<Badge> {
        Arc::new(Badge {
            id: id.into(),
            url: String::new(),
            title: None,
            info: None,
        })
    }

    fn emote(name: &str) -> Arc<Emote> {
        Arc::new(Emote {
            id: name.into(),
            name: name.into(),
            url: String::new(),
            animated: false,
            tooltip: EmoteTooltip::default(),
        })
    }

    fn msg(platform: Platform, badges: Vec<Arc<Badge>>, elements: Vec<MessageElement>) -> Message {
        Message {
            id: "1".into(),
            platform,
            channel: "ch".into(),
            timestamp: Utc::now(),
            author: Author {
                login: "user".into(),
                display_name: "User".into(),
                color: None,
                badges,
                user_id: "42".into(),
            },
            elements,
            raw_text: String::new(),
            reply: None,
            first_message: false,
            highlighted: false,
            historical: false,
            is_action: false,
            returning_chatter: false,
            effect: None,
            reward_id: None,
            source: None,
        }
    }

    fn text(s: &str) -> MessageElement {
        MessageElement::Text {
            text: s.into(),
            color: None,
        }
    }

    #[test]
    fn default_filter_allows_all_and_has_no_summary() {
        let filter = ChatFilter::default();
        assert!(!filter.is_active());
        assert!(!filter.has_role_filter());
        assert!(filter.allows_non_chat_row());
        assert_eq!(filter.summary(), None);

        let plain = msg(Platform::Twitch, vec![], vec![text("hello")]);
        let emote_only = msg(
            Platform::Twitch,
            vec![],
            vec![MessageElement::Emote(emote("Kappa"))],
        );
        assert!(filter.matches_message(&plain, AuthorRoles::default(), false));
        assert!(filter.matches_message(&emote_only, AuthorRoles::default(), false));
    }

    #[test]
    fn role_matching_covers_all_platforms_and_or_semantics() {
        let mod_vip_sub = ChatFilter {
            only_moderators: true,
            only_vips: true,
            only_subscribers: true,
            ..Default::default()
        };

        // Twitch badges (`set-id/version`)
        for id in [
            "moderator/1",
            "lead_moderator/1",
            "vip/1",
            "subscriber/12",
            "founder/0",
        ] {
            let m = msg(Platform::Twitch, vec![badge(id)], vec![text("hi")]);
            assert!(
                mod_vip_sub.matches_message(&m, AuthorRoles::default(), false),
                "{id}"
            );
        }
        let twitch_broadcaster = msg(
            Platform::Twitch,
            vec![badge("broadcaster/1")],
            vec![text("hi")],
        );
        assert!(!mod_vip_sub.matches_message(&twitch_broadcaster, AuthorRoles::default(), false));
        let broadcaster_filter = ChatFilter {
            only_broadcaster: true,
            ..Default::default()
        };
        assert!(broadcaster_filter.matches_message(
            &twitch_broadcaster,
            AuthorRoles::default(),
            false
        ));

        // Kick badges (bare or `subscriber/months`)
        for id in ["moderator", "vip", "subscriber/5", "founder"] {
            let m = msg(Platform::Kick, vec![badge(id)], vec![text("hi")]);
            assert!(
                mod_vip_sub.matches_message(&m, AuthorRoles::default(), false),
                "{id}"
            );
        }
        let kick_broadcaster = msg(Platform::Kick, vec![badge("broadcaster")], vec![text("hi")]);
        assert!(broadcaster_filter.matches_message(
            &kick_broadcaster,
            AuthorRoles::default(),
            false
        ));

        // YouTube member badge + out-of-band owner/moderator roles
        let yt_member = msg(
            Platform::YouTube,
            vec![badge("member/Member (6 months)")],
            vec![text("hi")],
        );
        assert!(mod_vip_sub.matches_message(&yt_member, AuthorRoles::default(), false));
        let yt_mod = msg(Platform::YouTube, vec![], vec![text("hi")]);
        assert!(!mod_vip_sub.matches_message(&yt_mod, AuthorRoles::default(), false));
        assert!(mod_vip_sub.matches_message(
            &yt_mod,
            AuthorRoles {
                moderator: true,
                ..Default::default()
            },
            false
        ));
        assert!(broadcaster_filter.matches_message(
            &yt_mod,
            AuthorRoles {
                broadcaster: true,
                ..Default::default()
            },
            false
        ));

        // TikTok badges
        for id in ["moderator", "subscriber"] {
            let m = msg(Platform::TikTok, vec![badge(id)], vec![text("hi")]);
            assert!(
                mod_vip_sub.matches_message(&m, AuthorRoles::default(), false),
                "{id}"
            );
        }
        let tiktok_broadcaster = msg(
            Platform::TikTok,
            vec![badge("broadcaster")],
            vec![text("hi")],
        );
        assert!(broadcaster_filter.matches_message(
            &tiktok_broadcaster,
            AuthorRoles::default(),
            false
        ));

        // Regular viewer without matching role
        let pleb = msg(Platform::Twitch, vec![badge("turbo/1")], vec![text("hi")]);
        assert!(!mod_vip_sub.matches_message(&pleb, AuthorRoles::default(), false));
    }

    #[test]
    fn emote_only_detection_handles_fillers_whitespace_and_mixed_content() {
        let single = msg(
            Platform::Twitch,
            vec![],
            vec![MessageElement::Emote(emote("Kappa"))],
        );
        assert!(is_emote_only(&single));

        let multi_with_fillers = msg(
            Platform::Twitch,
            vec![],
            vec![
                MessageElement::Emote(emote("Kappa")),
                text("   \u{034F}\u{E0000}\u{200B} "),
                MessageElement::Emote(emote("PogChamp")),
            ],
        );
        assert!(is_emote_only(&multi_with_fillers));

        let mixed = msg(
            Platform::Twitch,
            vec![],
            vec![MessageElement::Emote(emote("Kappa")), text(" hello")],
        );
        assert!(!is_emote_only(&mixed));

        let cheer = msg(
            Platform::Twitch,
            vec![],
            vec![MessageElement::Emote(emote("Cheer")), text("100")],
        );
        assert!(!is_emote_only(&cheer));

        let text_only = msg(Platform::Twitch, vec![], vec![text("hello")]);
        assert!(!is_emote_only(&text_only));

        let empty = msg(Platform::Twitch, vec![], vec![]);
        assert!(!is_emote_only(&empty));

        let mention_and_emote = msg(
            Platform::Twitch,
            vec![],
            vec![
                MessageElement::Mention {
                    login: "alice".into(),
                },
                MessageElement::Emote(emote("Kappa")),
            ],
        );
        assert!(!is_emote_only(&mention_and_emote));

        let link_and_emote = msg(
            Platform::Twitch,
            vec![],
            vec![
                MessageElement::Emote(emote("Kappa")),
                MessageElement::Link(Box::new(LinkData {
                    url: "https://example.com".into(),
                    display_text: None,
                })),
            ],
        );
        assert!(!is_emote_only(&link_and_emote));

        let gif_only = msg(
            Platform::Twitch,
            vec![],
            vec![MessageElement::Gif(Box::new(GifData {
                id: "g".into(),
                url: "https://example.com/g.gif".into(),
                text: "gif".into(),
            }))],
        );
        assert!(!is_emote_only(&gif_only));
    }

    #[test]
    fn mentions_filter_works_alone_with_roles_and_with_emote_exclusion() {
        let pleb = msg(Platform::Twitch, vec![], vec![text("@streamer hi")]);
        let mod_msg = msg(
            Platform::Twitch,
            vec![badge("moderator/1")],
            vec![text("hi")],
        );
        let mention_emote = msg(
            Platform::Twitch,
            vec![],
            vec![MessageElement::Emote(emote("Kappa"))],
        );

        let mentions_only = ChatFilter {
            only_mentions: true,
            ..Default::default()
        };
        assert!(mentions_only.is_active());
        assert!(mentions_only.has_include_filter());
        assert!(!mentions_only.has_role_filter());
        assert!(mentions_only.matches_message(&pleb, AuthorRoles::default(), true));
        assert!(!mentions_only.matches_message(&pleb, AuthorRoles::default(), false));
        assert!(!mentions_only.matches_message(&mod_msg, AuthorRoles::default(), false));
        assert_eq!(mentions_only.summary().as_deref(), Some("Mentions"));

        let mods_or_mentions = ChatFilter {
            only_moderators: true,
            only_mentions: true,
            hide_emote_only: true,
            ..Default::default()
        };
        assert!(mods_or_mentions.matches_message(&pleb, AuthorRoles::default(), true));
        assert!(mods_or_mentions.matches_message(&mod_msg, AuthorRoles::default(), false));
        assert!(!mods_or_mentions.matches_message(&pleb, AuthorRoles::default(), false));
        assert!(!mods_or_mentions.matches_message(&mention_emote, AuthorRoles::default(), true));
        assert_eq!(
            mods_or_mentions.summary().as_deref(),
            Some("Mods, Mentions · No emote-only")
        );
    }

    #[test]
    fn bot_detection_and_hide_bots_cover_twitch_kick_and_mod_bots() {
        let twitch_bot = msg(
            Platform::Twitch,
            vec![badge("moderator/1"), badge("bot-badge/1")],
            vec![text("!commands")],
        );
        let kick_bot = msg(
            Platform::Kick,
            vec![badge("moderator"), badge("bot")],
            vec![text("!uptime")],
        );
        let human_mod = msg(
            Platform::Twitch,
            vec![badge("moderator/1")],
            vec![text("hi")],
        );
        let plain = msg(Platform::Twitch, vec![badge("turbo/1")], vec![text("hi")]);

        assert!(is_bot_message(&twitch_bot));
        assert!(is_bot_message(&kick_bot));
        assert!(!is_bot_message(&human_mod));
        assert!(!is_bot_message(&plain));

        let hide_bots = ChatFilter {
            hide_bots: true,
            ..Default::default()
        };
        assert!(hide_bots.is_active());
        assert!(!hide_bots.matches_message(&twitch_bot, AuthorRoles::default(), true));
        assert!(!hide_bots.matches_message(&kick_bot, AuthorRoles::default(), false));
        assert!(hide_bots.matches_message(&human_mod, AuthorRoles::default(), false));
        assert!(hide_bots.matches_message(&plain, AuthorRoles::default(), false));

        let mods_no_bots = ChatFilter {
            only_moderators: true,
            hide_bots: true,
            ..Default::default()
        };
        assert!(!mods_no_bots.matches_message(&twitch_bot, AuthorRoles::default(), false));
        assert!(!mods_no_bots.matches_message(&kick_bot, AuthorRoles::default(), false));
        assert!(mods_no_bots.matches_message(&human_mod, AuthorRoles::default(), false));
        assert!(!mods_no_bots.matches_message(&plain, AuthorRoles::default(), false));
        assert_eq!(mods_no_bots.summary().as_deref(), Some("Mods · No bots"));
    }

    #[test]
    fn filter_summary_formats_active_rules() {
        let filter = ChatFilter {
            only_moderators: true,
            only_vips: true,
            only_subscribers: true,
            only_mentions: true,
            hide_emote_only: true,
            hide_bots: true,
            hide_events: true,
            only_broadcaster: false,
        };
        assert_eq!(
            filter.summary().as_deref(),
            Some("Mods, VIPs, Subs, Mentions · No emote-only · No bots · No events")
        );
        assert!(!filter.allows_non_chat_row());
    }
}
