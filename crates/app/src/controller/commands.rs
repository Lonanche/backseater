//! Slash-command parsing and Twitch Helix command dispatch.

use super::moderation::{ModAction, apply_role};
use super::{Controller, ReplyTo, Role, SendTarget};

/// A Twitch-only slash command beyond the shared ban family, parsed in
/// [`parse_command_line`] / [`parse_command_parts`] and run against Helix by
/// [`Controller::twitch_cmd`]. Chat-mode changes show up via ROOMSTATE (the
/// mode bar) and announcements/clears in chat, so only the variants with no
/// visible effect post a confirmation notice.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum TwitchCmd {
    Announce {
        message: String,
        /// blue/green/orange/purple; `None` = the channel's accent color.
        color: Option<&'static str>,
    },
    Warn {
        user: String,
        reason: String,
    },
    /// Suspicious-user (Low Trust) treatment: `Some(true)` restricts,
    /// `Some(false)` monitors, `None` removes the treatment.
    Suspicious {
        user: String,
        status: Option<bool>,
    },
    /// twitch.tv's `/pin`: send the message, then pin it for `duration_secs`
    /// (`None` = until the stream ends).
    Pin {
        message: String,
        duration_secs: Option<u32>,
    },
    Clear,
    /// `Some(secs)` on (Twitch allows 3–120), `None` off.
    Slow(Option<u32>),
    /// `Some(minutes)` of minimum follow age on (0 = any follower), `None` off.
    Followers(Option<u32>),
    SubOnly(bool),
    EmoteOnly(bool),
    UniqueChat(bool),
    Role {
        role: Role,
        grant: bool,
        user: String,
    },
    ListRole(Role),
    Shoutout {
        user: String,
    },
    Raid {
        target: String,
    },
    Unraid,
    Color {
        color: String,
    },
    Block {
        user: String,
    },
    Unblock {
        user: String,
    },
    Whisper {
        user: String,
        message: String,
    },
    Title(String),
    Game(String),
    Marker(Option<String>),
    Commercial(u32),
    Clip,
}

impl TwitchCmd {
    /// Whether this command acts on the logged-in Twitch account globally
    /// rather than on a single channel (so it is permitted even when
    /// [`SendTarget::Both`] is active).
    fn is_account_global(&self) -> bool {
        matches!(
            self,
            Self::Color { .. } | Self::Block { .. } | Self::Unblock { .. } | Self::Whisper { .. }
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ParsedCommand {
    Mod(ModAction),
    Me(String),
    Twitch { name: String, cmd: TwitchCmd },
    Notice(String),
}

fn is_account_global_cmd_name(cmd: &str) -> bool {
    matches!(cmd, "color" | "block" | "unblock" | "w" | "whisper")
}

/// Splits the leading whitespace-delimited token off `input`, returning
/// `(token, remainder)` with leading whitespace after `token` stripped while
/// preserving any internal whitespace inside `remainder`.
fn split_first_token(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.find(char::is_whitespace) {
        Some(idx) => Some((&trimmed[..idx], trimmed[idx..].trim_start())),
        None => Some((trimmed, "")),
    }
}

/// Splits a leading user argument off `input`, supporting double-quoted
/// multi-word usernames (`"John Doe" ...`) as well as ordinary single-token
/// usernames. Returns `(raw_user, remainder)` with internal spaces in
/// `remainder` preserved.
fn split_user_token(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim_start();
    if let Some(after_open) = trimmed.strip_prefix('"')
        && let Some(close_idx) = after_open.find('"')
    {
        let user = &after_open[..close_idx];
        let rest = after_open[close_idx + 1..].trim_start();
        return Some((user, rest));
    }
    split_first_token(trimmed)
}

fn non_empty_trimmed(s: &str) -> Option<String> {
    let trimmed = s.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn parse_duration_u32(token: &str) -> Option<u32> {
    bks_core::parse_duration(token).and_then(|secs| u32::try_from(secs).ok())
}

/// Parses `/timeout` raw arguments while supporting multi-word YouTube
/// usernames (either quoted `"John Doe" 10m` or unquoted `John Doe 10m` when
/// targeting YouTube) and preserving multiple spaces in the optional reason.
fn parse_timeout_raw(raw_args: &str, target: SendTarget) -> Option<(String, u32, Option<String>)> {
    let trimmed = raw_args.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Quoted user always wins unambiguously on every platform.
    if trimmed.starts_with('"') {
        let (raw_user, after_user) = split_user_token(trimmed)?;
        let user = user_arg(raw_user)?;
        let (dur_tok, reason_rest) = split_first_token(after_user)?;
        let secs = parse_duration_u32(dur_tok)?;
        return Some((user, secs, non_empty_trimmed(reason_rest)));
    }

    // Fast path: `<single-token-user> <duration> [reason]`
    let (first, after_first) = split_first_token(trimmed)?;
    let (second, after_second) = split_first_token(after_first)?;
    if let Some(secs) = parse_duration_u32(second) {
        let user = user_arg(first)?;
        return Some((user, secs, non_empty_trimmed(after_second)));
    }

    // Multi-word YouTube username fallback: scan subsequent whitespace-separated
    // tokens for the first valid duration; everything before it is the user and
    // everything after it is the reason (preserving internal spaces).
    if target == SendTarget::YouTube {
        let mut cursor = trimmed.len() - after_first.len();
        let bytes = trimmed.as_bytes();
        while cursor < bytes.len() {
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if cursor >= bytes.len() {
                break;
            }
            let tok_start = cursor;
            while cursor < bytes.len() && !bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            let token = &trimmed[tok_start..cursor];
            if let Some(secs) = parse_duration_u32(token) {
                let raw_user = trimmed[..tok_start].trim();
                let user = user_arg(raw_user)?;
                let reason = non_empty_trimmed(&trimmed[cursor..]);
                return Some((user, secs, reason));
            }
        }
    }
    None
}

fn announce_color(cmd: &str) -> Option<&'static str> {
    match cmd.strip_prefix("announce").unwrap_or("") {
        "" => None,
        c => Some(match c {
            "blue" => "blue",
            "green" => "green",
            "orange" => "orange",
            _ => "purple",
        }),
    }
}

fn parse_pin_args(first: &str, rest: &str, full: &str) -> Result<(Option<u32>, String), String> {
    const USAGE: &str = "usage: /pin [duration] <message> — sends your message and pins it \
                         (no duration = until the stream ends; start with -- to pin a \
                         message that begins with a number)";
    if first == "--" || first == "-" {
        return non_empty_trimmed(rest)
            .map(|msg| (None, msg))
            .ok_or_else(|| USAGE.to_string());
    }
    if !rest.is_empty() {
        let parsed = if first.bytes().all(|b| b.is_ascii_digit()) {
            first
                .parse::<u64>()
                .ok()
                .and_then(|mins| mins.checked_mul(60))
        } else {
            bks_core::parse_duration(first)
        };
        if let Some(secs) = parsed.and_then(|s| u32::try_from(s).ok()) {
            if (30..=1800).contains(&secs) {
                return Ok((Some(secs), rest.trim_end().to_string()));
            }
            return Err("pin duration must be between 30s and 30m".to_string());
        }
    }
    non_empty_trimmed(full)
        .map(|msg| (None, msg))
        .ok_or_else(|| USAGE.to_string())
}

fn parse_simple_twitch_cmd(cmd: &str, first_arg: Option<&str>) -> Option<ParsedCommand> {
    let parsed = match cmd {
        "monitor" | "restrict" => match first_arg.and_then(user_arg) {
            Some(user) => ParsedCommand::Twitch {
                name: cmd.to_string(),
                cmd: TwitchCmd::Suspicious {
                    user,
                    status: Some(cmd == "restrict"),
                },
            },
            None => ParsedCommand::Notice(format!("usage: /{cmd} <user>")),
        },
        "unmonitor" | "unrestrict" => match first_arg.and_then(user_arg) {
            Some(user) => ParsedCommand::Twitch {
                name: cmd.to_string(),
                cmd: TwitchCmd::Suspicious { user, status: None },
            },
            None => ParsedCommand::Notice(format!("usage: /{cmd} <user>")),
        },
        "clear" => ParsedCommand::Twitch {
            name: cmd.to_string(),
            cmd: TwitchCmd::Clear,
        },
        "slow" => match first_arg {
            None => ParsedCommand::Twitch {
                name: cmd.to_string(),
                cmd: TwitchCmd::Slow(Some(30)),
            },
            Some(arg) => match parse_duration_u32(arg) {
                Some(secs) if (3..=120).contains(&secs) => ParsedCommand::Twitch {
                    name: cmd.to_string(),
                    cmd: TwitchCmd::Slow(Some(secs)),
                },
                _ => ParsedCommand::Notice("usage: /slow [seconds — 3 to 120]".into()),
            },
        },
        "slowoff" => ParsedCommand::Twitch {
            name: cmd.to_string(),
            cmd: TwitchCmd::Slow(None),
        },
        "followers" => match first_arg {
            None => ParsedCommand::Twitch {
                name: cmd.to_string(),
                cmd: TwitchCmd::Followers(Some(0)),
            },
            Some(arg) => match arg.parse::<u32>().ok().or_else(|| {
                bks_core::parse_duration(arg)
                    .map(|secs| u32::try_from(secs.div_ceil(60)).unwrap_or(u32::MAX))
            }) {
                Some(minutes) => ParsedCommand::Twitch {
                    name: cmd.to_string(),
                    cmd: TwitchCmd::Followers(Some(minutes)),
                },
                None => ParsedCommand::Notice(
                    "usage: /followers [duration — 10 = 10m, 1h, 30d; 0 = any follower]".into(),
                ),
            },
        },
        "followersoff" => ParsedCommand::Twitch {
            name: cmd.to_string(),
            cmd: TwitchCmd::Followers(None),
        },
        "subscribers" => ParsedCommand::Twitch {
            name: cmd.to_string(),
            cmd: TwitchCmd::SubOnly(true),
        },
        "subscribersoff" => ParsedCommand::Twitch {
            name: cmd.to_string(),
            cmd: TwitchCmd::SubOnly(false),
        },
        "emoteonly" => ParsedCommand::Twitch {
            name: cmd.to_string(),
            cmd: TwitchCmd::EmoteOnly(true),
        },
        "emoteonlyoff" => ParsedCommand::Twitch {
            name: cmd.to_string(),
            cmd: TwitchCmd::EmoteOnly(false),
        },
        "uniquechat" => ParsedCommand::Twitch {
            name: cmd.to_string(),
            cmd: TwitchCmd::UniqueChat(true),
        },
        "uniquechatoff" => ParsedCommand::Twitch {
            name: cmd.to_string(),
            cmd: TwitchCmd::UniqueChat(false),
        },
        "mods" => ParsedCommand::Twitch {
            name: cmd.to_string(),
            cmd: TwitchCmd::ListRole(Role::Moderator),
        },
        "vips" => ParsedCommand::Twitch {
            name: cmd.to_string(),
            cmd: TwitchCmd::ListRole(Role::Vip),
        },
        "mod" | "unmod" | "vip" | "unvip" => match first_arg.and_then(user_arg) {
            Some(user) => ParsedCommand::Twitch {
                name: cmd.to_string(),
                cmd: TwitchCmd::Role {
                    role: if cmd.ends_with("vip") {
                        Role::Vip
                    } else {
                        Role::Moderator
                    },
                    grant: !cmd.starts_with("un"),
                    user,
                },
            },
            None => ParsedCommand::Notice(format!("usage: /{cmd} <user>")),
        },
        "shoutout" => match first_arg.and_then(user_arg) {
            Some(user) => ParsedCommand::Twitch {
                name: cmd.to_string(),
                cmd: TwitchCmd::Shoutout { user },
            },
            None => ParsedCommand::Notice("usage: /shoutout <channel>".into()),
        },
        "raid" => match first_arg.and_then(user_arg) {
            Some(raid_target) => ParsedCommand::Twitch {
                name: cmd.to_string(),
                cmd: TwitchCmd::Raid {
                    target: raid_target,
                },
            },
            None => ParsedCommand::Notice("usage: /raid <channel>".into()),
        },
        "unraid" => ParsedCommand::Twitch {
            name: cmd.to_string(),
            cmd: TwitchCmd::Unraid,
        },
        "block" => match first_arg.and_then(user_arg) {
            Some(user) => ParsedCommand::Twitch {
                name: cmd.to_string(),
                cmd: TwitchCmd::Block { user },
            },
            None => ParsedCommand::Notice("usage: /block <user>".into()),
        },
        "unblock" => match first_arg.and_then(user_arg) {
            Some(user) => ParsedCommand::Twitch {
                name: cmd.to_string(),
                cmd: TwitchCmd::Unblock { user },
            },
            None => ParsedCommand::Notice("usage: /unblock <user>".into()),
        },
        "commercial" => match first_arg.and_then(|s| s.parse::<u32>().ok()) {
            Some(len) if bks_twitch::validate_commercial_length(len).is_ok() => {
                ParsedCommand::Twitch {
                    name: cmd.to_string(),
                    cmd: TwitchCmd::Commercial(len),
                }
            }
            _ => ParsedCommand::Notice("usage: /commercial <30|60|90|120|150|180>".into()),
        },
        "clip" => ParsedCommand::Twitch {
            name: cmd.to_string(),
            cmd: TwitchCmd::Clip,
        },
        _ => return None,
    };
    Some(parsed)
}

/// Parses a raw slash command line (everything after the leading `/`), preserving
/// multiple internal spaces in free-text arguments and supporting multi-word
/// YouTube usernames cleanly.
fn parse_command_line(rest: &str, target: SendTarget) -> ParsedCommand {
    let (raw_cmd, raw_args) = match split_first_token(rest) {
        Some((c, r)) => (c, r.trim_end()),
        None => ("", ""),
    };
    let cmd = raw_cmd.to_lowercase();

    // Channel-scoped commands act on ONE chat; account-global Twitch commands
    // (`/color`, `/w`, `/block`, `/unblock`) are unambiguous even in Both mode.
    if target == SendTarget::Both && !is_account_global_cmd_name(&cmd) {
        return ParsedCommand::Notice(
            "commands don't work while sending to both platforms — \
             switch the send target to one"
                .into(),
        );
    }

    match cmd.as_str() {
        "ban" => {
            if raw_args.is_empty() {
                return ParsedCommand::Notice("usage: /ban <user> [reason]".into());
            }
            // YouTube bans take no reason field and YouTube display names may
            // contain spaces; accept the full unquoted remainder as the user
            // while still supporting quoted `"user" [reason]`.
            let (raw_user, raw_reason) =
                if target == SendTarget::YouTube && !raw_args.starts_with('"') {
                    (raw_args, "")
                } else {
                    match split_user_token(raw_args) {
                        Some(pair) => pair,
                        None => return ParsedCommand::Notice("usage: /ban <user> [reason]".into()),
                    }
                };
            match user_arg(raw_user) {
                Some(user) => ParsedCommand::Mod(ModAction::Ban {
                    user,
                    reason: non_empty_trimmed(raw_reason),
                }),
                None => ParsedCommand::Notice("usage: /ban <user> [reason]".into()),
            }
        }
        "timeout" => match parse_timeout_raw(raw_args, target) {
            Some((user, secs, reason)) => {
                ParsedCommand::Mod(ModAction::Timeout { user, secs, reason })
            }
            None => ParsedCommand::Notice(
                "usage: /timeout <user> <duration — 600, 30m, 1h, 3d, 1w> [reason]".into(),
            ),
        },
        "unban" | "untimeout" => {
            let raw_user = if raw_args.is_empty() {
                None
            } else if target == SendTarget::YouTube && !raw_args.starts_with('"') {
                Some(raw_args)
            } else {
                split_user_token(raw_args).map(|(u, _)| u)
            };
            match raw_user.and_then(user_arg) {
                Some(user) => ParsedCommand::Mod(ModAction::Unban { user }),
                None => ParsedCommand::Notice(format!("usage: /{cmd} <user>")),
            }
        }
        "delete" => match split_first_token(raw_args) {
            Some((id, _)) if !id.is_empty() => ParsedCommand::Mod(ModAction::Delete {
                message_id: id.to_string(),
            }),
            _ => ParsedCommand::Notice("usage: /delete <message-id>".into()),
        },
        "me" => match non_empty_trimmed(raw_args) {
            Some(text) => ParsedCommand::Me(text),
            None => ParsedCommand::Notice("usage: /me <message>".into()),
        },
        "announce" | "announceblue" | "announcegreen" | "announceorange" | "announcepurple" => {
            match non_empty_trimmed(raw_args) {
                Some(message) => ParsedCommand::Twitch {
                    name: cmd.clone(),
                    cmd: TwitchCmd::Announce {
                        message,
                        color: announce_color(&cmd),
                    },
                },
                None => ParsedCommand::Notice(format!("usage: /{cmd} <message>")),
            }
        }
        "warn" => match split_first_token(raw_args) {
            Some((raw_user, reason)) if !reason.is_empty() => match user_arg(raw_user) {
                Some(user) => ParsedCommand::Twitch {
                    name: cmd,
                    cmd: TwitchCmd::Warn {
                        user,
                        reason: reason.to_string(),
                    },
                },
                None => ParsedCommand::Notice("usage: /warn <user> <reason>".into()),
            },
            _ => ParsedCommand::Notice("usage: /warn <user> <reason>".into()),
        },
        "pin" => match split_first_token(raw_args) {
            Some((first, rest)) => match parse_pin_args(first, rest, raw_args) {
                Ok((duration_secs, message)) => ParsedCommand::Twitch {
                    name: cmd,
                    cmd: TwitchCmd::Pin {
                        message,
                        duration_secs,
                    },
                },
                Err(notice) => ParsedCommand::Notice(notice),
            },
            None => ParsedCommand::Notice(
                "usage: /pin [duration] <message> — sends your message and pins it \
                 (no duration = until the stream ends; start with -- to pin a \
                 message that begins with a number)"
                    .into(),
            ),
        },
        "color" => match non_empty_trimmed(raw_args) {
            Some(raw) => match bks_twitch::normalize_chat_color(&raw) {
                Ok(color) => ParsedCommand::Twitch {
                    name: cmd,
                    cmd: TwitchCmd::Color { color },
                },
                Err(err) => ParsedCommand::Notice(err),
            },
            None => ParsedCommand::Notice("usage: /color <color|#RRGGBB>".into()),
        },
        "w" | "whisper" => match split_first_token(raw_args) {
            Some((raw_user, msg)) if !msg.is_empty() => match user_arg(raw_user) {
                Some(user) => ParsedCommand::Twitch {
                    name: cmd,
                    cmd: TwitchCmd::Whisper {
                        user,
                        message: msg.to_string(),
                    },
                },
                None => ParsedCommand::Notice(format!("usage: /{cmd} <user> <message>")),
            },
            _ => ParsedCommand::Notice(format!("usage: /{cmd} <user> <message>")),
        },
        "title" => match non_empty_trimmed(raw_args) {
            Some(title) => ParsedCommand::Twitch {
                name: cmd,
                cmd: TwitchCmd::Title(title),
            },
            None => ParsedCommand::Notice("usage: /title <text>".into()),
        },
        "game" | "category" => match non_empty_trimmed(raw_args) {
            Some(query) => ParsedCommand::Twitch {
                name: cmd,
                cmd: TwitchCmd::Game(query),
            },
            None => ParsedCommand::Notice(format!("usage: /{cmd} <category>")),
        },
        "marker" => ParsedCommand::Twitch {
            name: cmd,
            cmd: TwitchCmd::Marker(non_empty_trimmed(raw_args)),
        },
        other => {
            let first_arg = split_first_token(raw_args).map(|(tok, _)| tok);
            parse_simple_twitch_cmd(other, first_arg)
                .unwrap_or_else(|| ParsedCommand::Notice(format!("unknown command: /{other}")))
        }
    }
}

/// Parses a pre-split slash command (from mod-button templates where `{user}`
/// may already contain spaces and must stay a single argument).
fn parse_command_parts(cmd: &str, args: &[&str], target: SendTarget) -> ParsedCommand {
    if target == SendTarget::Both && !is_account_global_cmd_name(cmd) {
        return ParsedCommand::Notice(
            "commands don't work while sending to both platforms — \
             switch the send target to one"
                .into(),
        );
    }
    match cmd {
        "ban" => match args.split_first() {
            Some((user, reason)) => match user_arg(user) {
                Some(user) => ParsedCommand::Mod(ModAction::Ban {
                    user,
                    reason: join(reason),
                }),
                None => ParsedCommand::Notice("usage: /ban <user> [reason]".into()),
            },
            None => ParsedCommand::Notice("usage: /ban <user> [reason]".into()),
        },
        "timeout" => match args {
            [user, duration, reason @ ..] => match (user_arg(user), parse_duration_u32(duration)) {
                (Some(user), Some(secs)) => ParsedCommand::Mod(ModAction::Timeout {
                    user,
                    secs,
                    reason: join(reason),
                }),
                _ => ParsedCommand::Notice(
                    "usage: /timeout <user> <duration — 600, 30m, 1h, 3d, 1w> [reason]".into(),
                ),
            },
            _ => ParsedCommand::Notice(
                "usage: /timeout <user> <duration — 600, 30m, 1h, 3d, 1w> [reason]".into(),
            ),
        },
        "unban" | "untimeout" => match args.first().and_then(|u| user_arg(u)) {
            Some(user) => ParsedCommand::Mod(ModAction::Unban { user }),
            None => ParsedCommand::Notice(format!("usage: /{cmd} <user>")),
        },
        "delete" => match args.first() {
            Some(id) if !id.is_empty() => ParsedCommand::Mod(ModAction::Delete {
                message_id: (*id).to_string(),
            }),
            _ => ParsedCommand::Notice("usage: /delete <message-id>".into()),
        },
        "me" => match join(args) {
            Some(text) => ParsedCommand::Me(text),
            None => ParsedCommand::Notice("usage: /me <message>".into()),
        },
        "announce" | "announceblue" | "announcegreen" | "announceorange" | "announcepurple" => {
            match join(args) {
                Some(message) => ParsedCommand::Twitch {
                    name: cmd.to_string(),
                    cmd: TwitchCmd::Announce {
                        message,
                        color: announce_color(cmd),
                    },
                },
                None => ParsedCommand::Notice(format!("usage: /{cmd} <message>")),
            }
        }
        "warn" => match args.split_first() {
            Some((user, reason)) if !reason.is_empty() => match user_arg(user) {
                Some(user) => ParsedCommand::Twitch {
                    name: cmd.to_string(),
                    cmd: TwitchCmd::Warn {
                        user,
                        reason: reason.join(" "),
                    },
                },
                None => ParsedCommand::Notice("usage: /warn <user> <reason>".into()),
            },
            _ => ParsedCommand::Notice("usage: /warn <user> <reason>".into()),
        },
        "pin" => match args.split_first() {
            Some((first, rest)) => {
                let rest_joined = rest.join(" ");
                let full_joined = args.join(" ");
                match parse_pin_args(first, &rest_joined, &full_joined) {
                    Ok((duration_secs, message)) => ParsedCommand::Twitch {
                        name: cmd.to_string(),
                        cmd: TwitchCmd::Pin {
                            message,
                            duration_secs,
                        },
                    },
                    Err(notice) => ParsedCommand::Notice(notice),
                }
            }
            None => ParsedCommand::Notice(
                "usage: /pin [duration] <message> — sends your message and pins it \
                 (no duration = until the stream ends; start with -- to pin a \
                 message that begins with a number)"
                    .into(),
            ),
        },
        "color" => match join(args) {
            Some(raw) => match bks_twitch::normalize_chat_color(&raw) {
                Ok(color) => ParsedCommand::Twitch {
                    name: cmd.to_string(),
                    cmd: TwitchCmd::Color { color },
                },
                Err(err) => ParsedCommand::Notice(err),
            },
            None => ParsedCommand::Notice("usage: /color <color|#RRGGBB>".into()),
        },
        "w" | "whisper" => match args.first().and_then(|u| user_arg(u)) {
            Some(user) => match join(&args[1..]) {
                Some(message) => ParsedCommand::Twitch {
                    name: cmd.to_string(),
                    cmd: TwitchCmd::Whisper { user, message },
                },
                None => ParsedCommand::Notice(format!("usage: /{cmd} <user> <message>")),
            },
            None => ParsedCommand::Notice(format!("usage: /{cmd} <user> <message>")),
        },
        "title" => match join(args) {
            Some(title) => ParsedCommand::Twitch {
                name: cmd.to_string(),
                cmd: TwitchCmd::Title(title),
            },
            None => ParsedCommand::Notice("usage: /title <text>".into()),
        },
        "game" | "category" => match join(args) {
            Some(query) => ParsedCommand::Twitch {
                name: cmd.to_string(),
                cmd: TwitchCmd::Game(query),
            },
            None => ParsedCommand::Notice(format!("usage: /{cmd} <category>")),
        },
        "marker" => ParsedCommand::Twitch {
            name: cmd.to_string(),
            cmd: TwitchCmd::Marker(join(args)),
        },
        other => parse_simple_twitch_cmd(other, args.first().copied())
            .unwrap_or_else(|| ParsedCommand::Notice(format!("unknown command: /{other}"))),
    }
}

impl Controller {
    /// Parses a UI input line: a `/command` or plain chat text to send. When
    /// `reply` is set the line is sent as a threaded reply to that message (on the
    /// parent's platform), ignoring the send-target toggle; `/commands` never reply.
    pub fn handle_input(&self, line: &str, reply: Option<ReplyTo>) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        if let Some(rest) = line.strip_prefix('/') {
            self.handle_command(rest, self.send_target());
        } else if let Some(reply) = reply {
            self.send_reply(line.to_string(), reply);
        } else {
            self.send(line.to_string(), self.send_target());
        }
    }

    /// Sends plain chat text explicitly to `platform` (never parsed as a slash
    /// command). Used by plain-text mod buttons so attacker-controlled usernames
    /// starting with `/` can never escalate into slash-command execution.
    pub fn send_at(&self, text: String, platform: bks_core::Platform) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let Some(target) = Self::platform_target(platform) else {
            return self.notice("mod actions aren't supported on this platform");
        };
        self.send(trimmed.to_string(), target);
    }

    /// Runs a pre-parsed slash command explicitly on `platform`, with arguments
    /// already separated (so spaces in substituted placeholders like YouTube
    /// display names cannot split into extra arguments).
    pub fn handle_command_at(&self, cmd: &str, args: &[&str], platform: bks_core::Platform) {
        let Some(target) = Self::platform_target(platform) else {
            return self.notice("mod actions aren't supported on this platform");
        };
        let parsed = parse_command_parts(&cmd.to_lowercase(), args, target);
        self.execute_parsed(parsed, target);
    }

    fn platform_target(platform: bks_core::Platform) -> Option<SendTarget> {
        match platform {
            bks_core::Platform::Twitch => Some(SendTarget::Twitch),
            bks_core::Platform::Kick => Some(SendTarget::Kick),
            bks_core::Platform::YouTube => Some(SendTarget::YouTube),
            _ => None,
        }
    }

    fn handle_command(&self, rest: &str, target: SendTarget) {
        let parsed = parse_command_line(rest, target);
        self.execute_parsed(parsed, target);
    }

    fn execute_parsed(&self, parsed: ParsedCommand, target: SendTarget) {
        match parsed {
            ParsedCommand::Mod(action) => self.moderate(target, action),
            ParsedCommand::Me(text) => self.send_me(text, target),
            ParsedCommand::Twitch { name, cmd } => self.twitch_cmd(target, &name, cmd),
            ParsedCommand::Notice(msg) => self.notice(msg),
        }
    }

    /// Runs a Twitch-only command against this tab's Twitch channel (or globally
    /// against the logged-in Twitch account for `/color`, `/w`, `/block`,
    /// `/unblock`, which are also allowed when [`SendTarget::Both`] is active).
    fn twitch_cmd(&self, target: SendTarget, name: &str, cmd: TwitchCmd) {
        let account_global = cmd.is_account_global();
        let allowed_target =
            target == SendTarget::Twitch || (account_global && target == SendTarget::Both);
        if !allowed_target {
            return self.notice(format!(
                "/{name} is Twitch-only — switch the send target to Twitch"
            ));
        }
        let this = self.clone();
        let name = name.to_owned();
        self.rt.spawn(async move {
            let Some(actions) = this.twitch_actions_or_hint().await else {
                return;
            };
            let needs_channel = !cmd.is_account_global();
            let is_own_cmd = crate::commands::is_broadcaster_only(&name)
                || matches!(
                    cmd,
                    TwitchCmd::Title(_)
                        | TwitchCmd::Game(_)
                        | TwitchCmd::Marker(_)
                        | TwitchCmd::Commercial(_)
                        | TwitchCmd::Clip
                        | TwitchCmd::Role { .. }
                        | TwitchCmd::ListRole(_)
                        | TwitchCmd::Raid { .. }
                        | TwitchCmd::Unraid
                );
            if is_own_cmd && !this.require_own_twitch_channel(&format!("/{name}")) {
                return;
            }
            if needs_channel && !this.require_twitch_channel() {
                return;
            }
            let ch = &this.twitch_channel;
            // Each command's Helix call, plus the confirmation for the ones
            // whose success is otherwise invisible in chat.
            let (result, done) = match cmd {
                TwitchCmd::Announce { message, color } => {
                    (actions.announce(ch, &message, color).await, None)
                }
                TwitchCmd::Warn { user, reason } => (
                    actions.warn(ch, &user, &reason).await,
                    Some(format!("warned {user}")),
                ),
                // No confirmation: the EventSub suspicious_user.update notice
                // reports the change ("You restricted X as a suspicious user").
                TwitchCmd::Suspicious { user, status } => (
                    match status {
                        Some(restricted) => actions.mark_suspicious(ch, &user, restricted).await,
                        None => actions.unmark_suspicious(ch, &user).await,
                    },
                    None,
                ),
                TwitchCmd::Pin {
                    message,
                    duration_secs,
                } => (
                    actions.send_and_pin(ch, &message, duration_secs).await,
                    None,
                ),
                TwitchCmd::Clear => (actions.clear_chat(ch).await, None),
                TwitchCmd::Slow(secs) => (actions.set_slow_mode(ch, secs).await, None),
                TwitchCmd::Followers(minutes) => {
                    (actions.set_follower_mode(ch, minutes).await, None)
                }
                TwitchCmd::SubOnly(on) => (actions.set_sub_only(ch, on).await, None),
                TwitchCmd::EmoteOnly(on) => (actions.set_emote_only(ch, on).await, None),
                TwitchCmd::UniqueChat(on) => (actions.set_unique_chat(ch, on).await, None),
                TwitchCmd::Role { role, grant, user } => {
                    let result = apply_role(&actions, ch, role, grant, &user).await;
                    let verb = match (role, grant) {
                        (Role::Moderator, true) => "modded",
                        (Role::Moderator, false) => "unmodded",
                        (Role::Vip, true) => "granted VIP to",
                        (Role::Vip, false) => "removed VIP from",
                    };
                    (result, Some(format!("{verb} {user}")))
                }
                TwitchCmd::ListRole(role) => match role {
                    Role::Moderator => match actions.moderators(ch).await {
                        Ok(members) => (Ok(()), Some(format_role_list("moderators", ch, &members))),
                        Err(err) => (Err(err), None),
                    },
                    Role::Vip => match actions.vips(ch).await {
                        Ok(members) => (Ok(()), Some(format_role_list("VIPs", ch, &members))),
                        Err(err) => (Err(err), None),
                    },
                },
                TwitchCmd::Shoutout { user } => (
                    actions.shoutout(ch, &user).await,
                    Some(format!("shouted out {user}")),
                ),
                TwitchCmd::Raid { target } => (
                    actions.raid(ch, &target).await,
                    Some(format!("raiding {target}")),
                ),
                TwitchCmd::Unraid => (actions.unraid(ch).await, Some("raid cancelled".into())),
                TwitchCmd::Color { color } => (
                    actions.update_chat_color(&color).await,
                    Some(format!("chat color set to {color}")),
                ),
                TwitchCmd::Block { user } => match actions.block_user(&user).await {
                    Ok(id) => {
                        crate::session::mark_twitch_blocked(id, user.clone());
                        (Ok(()), Some(format!("blocked {user} on Twitch")))
                    }
                    Err(err) => (Err(err), None),
                },
                TwitchCmd::Unblock { user } => match actions.unblock_user(&user).await {
                    Ok(id) => {
                        crate::session::unmark_twitch_blocked(&id, &user);
                        (Ok(()), Some(format!("unblocked {user} on Twitch")))
                    }
                    Err(err) => (Err(err), None),
                },
                TwitchCmd::Whisper { user, message } => {
                    match actions.send_whisper(&user, &message).await {
                        Ok(info) => {
                            let label = if info.display_name.is_empty() {
                                user.clone()
                            } else {
                                info.display_name.clone()
                            };
                            crate::whispers::record_outgoing(user, info.display_name, message);
                            (Ok(()), Some(format!("whispered {label}")))
                        }
                        Err(err) => (Err(err), None),
                    }
                }
                TwitchCmd::Title(title) => {
                    let res = actions.update_channel_title(&title).await;
                    if res.is_ok() {
                        this.confirm_platform(
                            bks_core::Platform::Twitch,
                            format!("stream title updated to \"{title}\""),
                        );
                    }
                    (res, None)
                }
                TwitchCmd::Game(query) => match actions.update_channel_game(&query).await {
                    Ok(name) => {
                        this.confirm_platform(
                            bks_core::Platform::Twitch,
                            format!("stream category updated to {name}"),
                        );
                        (Ok(()), None)
                    }
                    Err(err) => (Err(err), None),
                },
                TwitchCmd::Marker(desc) => {
                    match actions.create_stream_marker(desc.as_deref()).await {
                        Ok(pos) => {
                            let mins = pos / 60;
                            let secs = pos % 60;
                            (
                                Ok(()),
                                Some(format!("stream marker placed at {mins}:{secs:02}")),
                            )
                        }
                        Err(err) => (Err(err), None),
                    }
                }
                TwitchCmd::Commercial(len) => match actions.start_commercial(len).await {
                    Ok(actual) => (Ok(()), Some(format!("started {actual}s commercial break"))),
                    Err(err) => (Err(err), None),
                },
                TwitchCmd::Clip => match actions.create_clip().await {
                    Ok(url) => (Ok(()), Some(format!("clip created: {url}"))),
                    Err(err) => (Err(err), None),
                },
            };
            match result {
                Ok(()) => {
                    if let Some(done) = done {
                        this.confirm(done);
                    }
                }
                Err(err) => this.notice(format!("{err:#}")),
            }
        });
    }
}

fn format_role_list(label: &str, channel: &str, members: &[bks_twitch::Chatter]) -> String {
    if members.is_empty() {
        return format!("No {label} in {channel}.");
    }
    let mut names: Vec<&str> = members
        .iter()
        .map(|m| {
            if m.user_name.is_empty() {
                m.user_login.as_str()
            } else {
                m.user_name.as_str()
            }
        })
        .collect();
    names.sort_by_key(|name| name.to_lowercase());
    let mut title = label.chars();
    let heading = match title.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), title.as_str()),
        None => label.to_string(),
    };
    format!("{heading} ({}): {}", names.len(), names.join(", "))
}

fn join(parts: &[&str]) -> Option<String> {
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

/// A typed user/channel argument, cleaned: the mention autocomplete inserts
/// `@name` (and typing the `@` by hand is habit), but Helix login lookups
/// reject it and the Kick `login → id` map is keyed on bare names. Returns
/// `None` for bare `@` / empty strings so APIs aren't called with empty targets.
fn user_arg(arg: &str) -> Option<String> {
    let clean = arg.trim_start_matches('@').trim();
    (!clean.is_empty()).then(|| clean.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Session;
    use bks_platform::ChatEvent;
    use tokio::runtime::Handle;

    #[test]
    fn format_role_list_handles_empty_and_sorts_with_login_fallback() {
        assert_eq!(
            format_role_list("moderators", "streamer", &[]),
            "No moderators in streamer."
        );
        let members = vec![
            bks_twitch::Chatter {
                user_id: "1".into(),
                user_login: "zack".into(),
                user_name: "".into(),
            },
            bks_twitch::Chatter {
                user_id: "2".into(),
                user_login: "alice".into(),
                user_name: "Alice".into(),
            },
            bks_twitch::Chatter {
                user_id: "3".into(),
                user_login: "bob".into(),
                user_name: "bob".into(),
            },
        ];
        assert_eq!(
            format_role_list("VIPs", "streamer", &members),
            "VIPs (3): Alice, bob, zack"
        );
    }

    #[test]
    fn broadcaster_only_lookup_matches_twitch_owner_commands_and_aliases() {
        for cmd in [
            "title",
            "game",
            "category",
            "marker",
            "commercial",
            "clip",
            "mod",
            "unmod",
            "vip",
            "unvip",
            "mods",
            "vips",
            "raid",
            "unraid",
        ] {
            assert!(
                crate::commands::is_broadcaster_only(cmd),
                "/{cmd} must be treated as broadcaster-only"
            );
        }
        for cmd in [
            "ban", "timeout", "slow", "announce", "shoutout", "color", "w",
        ] {
            assert!(
                !crate::commands::is_broadcaster_only(cmd),
                "/{cmd} must not require broadcaster ownership"
            );
        }
    }

    #[test]
    fn free_text_commands_preserve_multiple_internal_spaces() {
        assert_eq!(
            parse_command_line("title Speedrun   Any%  |  Day 2", SendTarget::Twitch),
            ParsedCommand::Twitch {
                name: "title".into(),
                cmd: TwitchCmd::Title("Speedrun   Any%  |  Day 2".into()),
            }
        );
        assert_eq!(
            parse_command_line("announceblue hello   from   mods", SendTarget::Twitch),
            ParsedCommand::Twitch {
                name: "announceblue".into(),
                cmd: TwitchCmd::Announce {
                    message: "hello   from   mods".into(),
                    color: Some("blue"),
                },
            }
        );
        assert_eq!(
            parse_command_line("me waves   at   everyone", SendTarget::Twitch),
            ParsedCommand::Me("waves   at   everyone".into())
        );
        assert_eq!(
            parse_command_line("pin 10m keep   chat   chill", SendTarget::Twitch),
            ParsedCommand::Twitch {
                name: "pin".into(),
                cmd: TwitchCmd::Pin {
                    message: "keep   chat   chill".into(),
                    duration_secs: Some(600),
                },
            }
        );
        assert_eq!(
            parse_command_line("pin -- 20   chickens", SendTarget::Twitch),
            ParsedCommand::Twitch {
                name: "pin".into(),
                cmd: TwitchCmd::Pin {
                    message: "20   chickens".into(),
                    duration_secs: None,
                },
            }
        );
        assert_eq!(
            parse_command_line("w @alice hello   there   friend", SendTarget::Twitch),
            ParsedCommand::Twitch {
                name: "w".into(),
                cmd: TwitchCmd::Whisper {
                    user: "alice".into(),
                    message: "hello   there   friend".into(),
                },
            }
        );
        assert_eq!(
            parse_command_line("warn @bob please   read   rules", SendTarget::Twitch),
            ParsedCommand::Twitch {
                name: "warn".into(),
                cmd: TwitchCmd::Warn {
                    user: "bob".into(),
                    reason: "please   read   rules".into(),
                },
            }
        );
        assert_eq!(
            parse_command_line("ban alice spam   links   here", SendTarget::Twitch),
            ParsedCommand::Mod(ModAction::Ban {
                user: "alice".into(),
                reason: Some("spam   links   here".into()),
            })
        );
        assert_eq!(
            parse_command_line("timeout alice 10m too   many   caps", SendTarget::Twitch),
            ParsedCommand::Mod(ModAction::Timeout {
                user: "alice".into(),
                secs: 600,
                reason: Some("too   many   caps".into()),
            })
        );
    }

    #[test]
    fn multi_word_youtube_usernames_parse_cleanly() {
        assert_eq!(
            parse_command_line("ban John Doe", SendTarget::YouTube),
            ParsedCommand::Mod(ModAction::Ban {
                user: "John Doe".into(),
                reason: None,
            })
        );
        assert_eq!(
            parse_command_line("ban @The Tech Guy", SendTarget::YouTube),
            ParsedCommand::Mod(ModAction::Ban {
                user: "The Tech Guy".into(),
                reason: None,
            })
        );
        assert_eq!(
            parse_command_line("unban John Doe", SendTarget::YouTube),
            ParsedCommand::Mod(ModAction::Unban {
                user: "John Doe".into(),
            })
        );
        assert_eq!(
            parse_command_line("timeout John Doe 10m", SendTarget::YouTube),
            ParsedCommand::Mod(ModAction::Timeout {
                user: "John Doe".into(),
                secs: 600,
                reason: None,
            })
        );
        assert_eq!(
            parse_command_line("timeout @John Doe 5m stop   spamming", SendTarget::YouTube),
            ParsedCommand::Mod(ModAction::Timeout {
                user: "John Doe".into(),
                secs: 300,
                reason: Some("stop   spamming".into()),
            })
        );
        assert_eq!(
            parse_command_line(r#"timeout "John 5m" 10m"#, SendTarget::YouTube),
            ParsedCommand::Mod(ModAction::Timeout {
                user: "John 5m".into(),
                secs: 600,
                reason: None,
            })
        );
    }

    #[test]
    fn send_target_both_permits_account_global_commands_only() {
        assert_eq!(
            parse_command_line("color #1E90FF", SendTarget::Both),
            ParsedCommand::Twitch {
                name: "color".into(),
                cmd: TwitchCmd::Color {
                    color: "#1E90FF".into(),
                },
            }
        );
        assert_eq!(
            parse_command_line("w alice hey   there", SendTarget::Both),
            ParsedCommand::Twitch {
                name: "w".into(),
                cmd: TwitchCmd::Whisper {
                    user: "alice".into(),
                    message: "hey   there".into(),
                },
            }
        );
        assert_eq!(
            parse_command_line("whisper bob hi", SendTarget::Both),
            ParsedCommand::Twitch {
                name: "whisper".into(),
                cmd: TwitchCmd::Whisper {
                    user: "bob".into(),
                    message: "hi".into(),
                },
            }
        );
        assert_eq!(
            parse_command_line("block troll", SendTarget::Both),
            ParsedCommand::Twitch {
                name: "block".into(),
                cmd: TwitchCmd::Block {
                    user: "troll".into(),
                },
            }
        );
        assert_eq!(
            parse_command_line("unblock troll", SendTarget::Both),
            ParsedCommand::Twitch {
                name: "unblock".into(),
                cmd: TwitchCmd::Unblock {
                    user: "troll".into(),
                },
            }
        );

        // Channel-scoped commands stay blocked in Both mode.
        for cmd in [
            "ban alice",
            "timeout alice 60",
            "slow 10",
            "me hi",
            "title x",
        ] {
            assert!(
                matches!(
                    parse_command_line(cmd, SendTarget::Both),
                    ParsedCommand::Notice(msg) if msg.contains("both platforms")
                ),
                "/{cmd} must remain rejected in SendTarget::Both"
            );
        }
    }

    #[tokio::test]
    async fn send_target_both_executes_global_command_instead_of_rejecting() {
        let (tx, rx) = smol::channel::bounded(10);
        let controller = Controller::new(
            Session::for_test(),
            tx,
            Handle::current(),
            "twitchchan".into(),
            "kickchan".into(),
        );
        *controller.target.lock().unwrap_or_else(|e| e.into_inner()) = SendTarget::Both;

        // Without Twitch login, reaching the login-hint proves `/color` bypassed
        // both the `SendTarget::Both` gate and the Twitch-only target gate.
        controller.handle_input("/color blue", None);
        let delivered = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            delivered.event.as_ref(),
            ChatEvent::Error(msg) if msg.contains("log into Twitch first")
        ));
    }
}
