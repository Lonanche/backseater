//! Pure message/event filtering for per-tab OBS overlays.
//!
//! Overlay filtering is intentionally simple and completely independent from the
//! tab's own chat filters, ignore lists, and mention settings.

use bks_core::{Message, Platform, is_bot_message};

use crate::tabs::OverlayConfig;

/// Returns `true` if `msg` passes the overlay's platform, bot, and `!command` filters.
pub fn allows_message(msg: &Message, cfg: &OverlayConfig) -> bool {
    if !cfg.platforms.enabled(msg.platform) {
        return false;
    }
    if cfg.hide_bots {
        if is_bot_message(msg) {
            return false;
        }
        if !cfg.bot_names.is_empty() {
            let matches_bot = cfg.bot_names.iter().any(|entry| {
                let bot = entry.trim();
                !bot.is_empty()
                    && (msg.author.login.eq_ignore_ascii_case(bot)
                        || msg.author.display_name.eq_ignore_ascii_case(bot))
            });
            if matches_bot {
                return false;
            }
        }
    }
    !(cfg.hide_commands && msg.raw_text.trim_start().starts_with('!'))
}

/// Returns `true` if public channel events (subs, gifts, raids, donations) are shown for `platform`.
pub fn allows_event(platform: Platform, cfg: &OverlayConfig) -> bool {
    !cfg.hide_events && cfg.platforms.enabled(platform)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bks_core::{Author, Badge, Message, MessageElement, Platform};
    use chrono::Utc;

    use super::*;

    fn msg(login: &str, display_name: &str, text: &str, badges: Vec<&str>) -> Message {
        Message {
            id: "1".into(),
            platform: Platform::Twitch,
            channel: "ch".into(),
            timestamp: Utc::now(),
            author: Author {
                login: login.into(),
                display_name: display_name.into(),
                color: None,
                badges: badges
                    .into_iter()
                    .map(|id| {
                        Arc::new(Badge {
                            id: id.into(),
                            url: String::new(),
                            title: None,
                            info: None,
                        })
                    })
                    .collect(),
                user_id: "100".into(),
            },
            elements: vec![MessageElement::Text {
                text: text.into(),
                color: None,
            }],
            raw_text: text.into(),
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

    #[test]
    fn hides_bot_badges_and_bot_names_case_insensitively() {
        let mut cfg = OverlayConfig::default();
        assert!(!allows_message(
            &msg("viewer", "Viewer", "hi", vec!["bot-badge/1"]),
            &cfg
        ));
        assert!(!allows_message(
            &msg("NightBot", "Nightbot", "hi", vec![]),
            &cfg
        ));
        assert!(allows_message(
            &msg("alice", "Alice", "hello chat", vec![]),
            &cfg
        ));

        cfg.hide_bots = false;
        assert!(allows_message(
            &msg("NightBot", "Nightbot", "hi", vec!["bot-badge/1"]),
            &cfg
        ));
    }

    #[test]
    fn custom_bot_names_list_matches_trimmed_login_or_display_name() {
        let cfg = OverlayConfig {
            hide_bots: true,
            bot_names: vec!["  MyCustomBot  ".into(), String::new()],
            hide_commands: false,
            ..OverlayConfig::default()
        };
        assert!(!allows_message(
            &msg("mycustombot", "MyCustomBot", "ok", vec![]),
            &cfg
        ));
        assert!(!allows_message(
            &msg("other", "mycustombot", "ok", vec![]),
            &cfg
        ));
        assert!(allows_message(&msg("viewer", "Viewer", "ok", vec![]), &cfg));
    }

    #[test]
    fn hides_commands_when_enabled() {
        let mut cfg = OverlayConfig::default();
        assert!(!allows_message(
            &msg("alice", "Alice", "   !uptime", vec![]),
            &cfg
        ));
        assert!(allows_message(
            &msg("alice", "Alice", "wow! cool", vec![]),
            &cfg
        ));

        cfg.hide_commands = false;
        assert!(allows_message(
            &msg("alice", "Alice", "!uptime", vec![]),
            &cfg
        ));
    }

    #[test]
    fn allows_event_and_message_respect_platform_filter() {
        let mut cfg = OverlayConfig::default();
        cfg.platforms.youtube = false;

        let mut yt_msg = msg("alice", "Alice", "hello", vec![]);
        yt_msg.platform = Platform::YouTube;
        let mut kick_msg = msg("alice", "Alice", "hello", vec![]);
        kick_msg.platform = Platform::Kick;

        assert!(allows_message(
            &msg("alice", "Alice", "hello", vec![]),
            &cfg
        ));
        assert!(allows_message(&kick_msg, &cfg));
        assert!(!allows_message(&yt_msg, &cfg));

        assert!(allows_event(Platform::Twitch, &cfg));
        assert!(allows_event(Platform::Kick, &cfg));
        assert!(!allows_event(Platform::YouTube, &cfg));

        cfg.hide_events = true;
        assert!(!allows_event(Platform::Twitch, &cfg));
    }
}
