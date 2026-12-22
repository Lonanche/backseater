//! Compact JSON wire types and encoders for the local OBS overlay WebSocket.

use std::fmt::Write as _;

use bks_core::{Badge, Message, MessageElement, NamePaint, PaintKind, PaintStop, Platform};
use bks_emotes::Cosmetics;
use serde::Serialize;

use crate::channel_store::RetainedEvent;
use crate::tabs::OverlayConfig;

/// One protocol frame emitted to overlay clients (batched into a JSON array per WS frame).
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum WireFrame {
    Msg(WireMsg),
    Upd(WireMsg),
    Ev(WireEvent),
    Del {
        p: &'static str,
        id: String,
    },
    Ban {
        p: &'static str,
        login: String,
        cutoff: i64,
    },
    Clear {
        p: &'static str,
    },
    Style(WireStyle),
    Reset,
}

#[derive(Clone, Debug, Serialize)]
pub struct WireMsg {
    pub id: String,
    pub p: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p_icon: Option<String>,
    pub ts: i64,
    pub user: WireUser,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub badges: Vec<WireBadge>,
    pub parts: Vec<WirePart>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<WireReply>,
}

#[derive(Clone, Debug, Serialize)]
pub struct WireUser {
    pub n: String,
    pub login: String,
    pub c: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paint_grad: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct WireBadge {
    pub u: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "x", rename_all = "snake_case")]
pub enum WirePart {
    T {
        v: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        c: Option<String>,
    },
    E {
        u: String,
        n: String,
        a: bool,
    },
    G {
        u: String,
    },
    M {
        v: String,
    },
    L {
        u: String,
        v: String,
    },
}

#[derive(Clone, Debug, Serialize)]
pub struct WireReply {
    pub a: String,
    pub t: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct WireEvent {
    pub id: String,
    pub p: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p_icon: Option<String>,
    pub ts: i64,
    pub accent: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg: Option<Box<WireMsg>>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WireStyle {
    pub font_family: String,
    pub font_size: f32,
    pub emote_scale: f32,
    pub message_gap: f32,
    pub text_color: String,
    pub bg_color: String,
    pub name_outline: bool,
    pub show_badges: bool,
    pub show_platform_icon: bool,
    pub max_messages: u32,
    pub fade_after_secs: Option<u32>,
    pub newest_on_top: bool,
    pub custom_css: String,
}

impl From<&OverlayConfig> for WireStyle {
    fn from(cfg: &OverlayConfig) -> Self {
        let cfg = cfg.sanitized();
        let r = (cfg.bg_color >> 16) & 0xff;
        let g = (cfg.bg_color >> 8) & 0xff;
        let b = cfg.bg_color & 0xff;
        Self {
            font_family: cfg.font_family,
            font_size: cfg.font_size,
            emote_scale: cfg.emote_scale,
            message_gap: cfg.message_gap,
            text_color: format!("#{:06x}", cfg.text_color),
            bg_color: format!("rgba({r}, {g}, {b}, {:.3})", cfg.bg_opacity),
            name_outline: cfg.name_outline,
            show_badges: cfg.show_badges,
            show_platform_icon: cfg.show_platform_icon,
            max_messages: cfg.max_messages,
            fade_after_secs: cfg.fade_after_secs,
            newest_on_top: cfg.newest_on_top,
            custom_css: cfg.custom_css,
        }
    }
}

pub fn platform_code(platform: Platform) -> &'static str {
    match platform {
        Platform::Twitch => "twitch",
        Platform::Kick => "kick",
        Platform::YouTube => "youtube",
        Platform::TikTok => "tiktok",
    }
}

fn platform_icon_asset(platform: Platform) -> Option<String> {
    crate::assets::platform_icon_url(platform).map(|path| format!("/assets/{path}"))
}

fn encode_badge(platform: Platform, badge: &Badge) -> Option<WireBadge> {
    let url = if badge.url.starts_with("http://") || badge.url.starts_with("https://") {
        badge.url.clone()
    } else if !badge.url.is_empty() && crate::assets::bundled_image(&badge.url).is_some() {
        format!("/assets/{}", badge.url)
    } else if badge.url.is_empty() && platform == Platform::Kick {
        let path = crate::assets::kick_badge_path(&badge.id)?;
        format!("/assets/{path}")
    } else {
        return None;
    };
    Some(WireBadge {
        u: url,
        title: badge.title.clone(),
    })
}

fn format_stops(stops: &[PaintStop]) -> String {
    let mut out = String::new();
    for (i, s) in stops.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let rgb = s.color & 0x00ff_ffff;
        let pct = (s.at * 100.0).clamp(0.0, 100.0);
        let _ = write!(&mut out, "#{rgb:06x} {pct:.1}%");
    }
    out
}

fn resolve_user_colors(msg: &Message, cosmetics: Option<&Cosmetics>) -> (String, Option<String>) {
    let fallback = msg
        .author
        .color
        .map(|c| format!("#{:06x}", c.to_u32()))
        .unwrap_or_else(|| "#a06bff".to_string());
    let Some(NamePaint { kind, .. }) = cosmetics.and_then(|c| c.paint.as_ref()) else {
        return (fallback, None);
    };
    match kind {
        PaintKind::Solid(rgb) => (format!("#{:06x}", rgb & 0x00ff_ffff), None),
        PaintKind::Linear { angle, stops } if !stops.is_empty() => (
            fallback,
            Some(format!(
                "linear-gradient({angle:.1}deg, {})",
                format_stops(stops)
            )),
        ),
        PaintKind::Radial { stops } if !stops.is_empty() => (
            fallback,
            Some(format!("radial-gradient(circle, {})", format_stops(stops))),
        ),
        _ => (fallback, None),
    }
}

/// Encodes a [`Message`] plus resolved 7TV cosmetics into a [`WireMsg`].
pub fn encode_message(msg: &Message, cosmetics: Option<&Cosmetics>) -> WireMsg {
    let (c, paint_grad) = resolve_user_colors(msg, cosmetics);
    let badges = crate::render::resolved_author_badges(msg, cosmetics)
        .into_iter()
        .filter_map(|b| encode_badge(msg.platform, &b))
        .collect();

    let parts = msg
        .elements
        .iter()
        .map(|el| match el {
            MessageElement::Text { text, color } => WirePart::T {
                v: text.clone(),
                c: color.map(|col| format!("#{:06x}", col.to_u32())),
            },
            MessageElement::Emote(emote) => WirePart::E {
                u: emote.url.clone(),
                n: emote.name.clone(),
                a: emote.animated,
            },
            MessageElement::Gif(gif) => WirePart::G { u: gif.url.clone() },
            MessageElement::Mention { login } => WirePart::M { v: login.clone() },
            MessageElement::Link(link) => WirePart::L {
                u: link.url.clone(),
                v: link
                    .display_text
                    .clone()
                    .unwrap_or_else(|| link.url.clone()),
            },
        })
        .collect();

    let kind = if msg.highlighted {
        Some("highlight")
    } else if msg.first_message {
        Some("first")
    } else if msg.is_action {
        Some("action")
    } else {
        None
    };

    let reply = msg.reply.as_ref().map(|r| WireReply {
        a: r.author.clone(),
        t: r.text.clone(),
    });

    WireMsg {
        id: msg.id.clone(),
        p: platform_code(msg.platform),
        p_icon: platform_icon_asset(msg.platform),
        ts: msg.timestamp.timestamp_millis(),
        user: WireUser {
            n: msg.author.chat_name(msg.platform).into_owned(),
            login: msg.author.login.to_lowercase(),
            c,
            paint_grad,
        },
        badges,
        parts,
        kind,
        reply,
    }
}

/// Encodes a [`RetainedEvent`] (and optional attached sub message) into a [`WireEvent`].
pub fn encode_event(seq: u64, ev: &RetainedEvent, msg_cosmetics: Option<&Cosmetics>) -> WireEvent {
    let accent = ev
        .details
        .accent
        .unwrap_or_else(|| crate::render::event_accent(ev.kind));
    WireEvent {
        id: format!("ev-{seq}"),
        p: platform_code(ev.platform),
        p_icon: platform_icon_asset(ev.platform),
        ts: ev.timestamp.timestamp_millis(),
        accent: format!("#{:06x}", accent & 0x00ff_ffff),
        text: ev.text.clone(),
        msg: ev
            .message
            .as_deref()
            .map(|m| Box::new(encode_message(m, msg_cosmetics))),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bks_core::{Author, Color, Emote, EmoteTooltip, GifData, LinkData, ReplyParent};
    use bks_platform::{EventDetails, EventKind};
    use chrono::Utc;

    use super::*;

    #[test]
    fn encodes_all_elements_kick_badges_and_7tv_paints() {
        let msg = Message {
            id: "m1".into(),
            platform: Platform::Kick,
            channel: "chan".into(),
            timestamp: Utc::now(),
            author: Author {
                login: "Alice".into(),
                display_name: "Alice".into(),
                color: Some(Color::rgb(0x11, 0x22, 0x33)),
                badges: vec![
                    Arc::new(Badge {
                        id: "moderator".into(),
                        url: String::new(),
                        title: Some("Moderator".into()),
                        info: None,
                    }),
                    Arc::new(Badge {
                        id: "sub/3".into(),
                        url: "https://cdn.example/sub.png".into(),
                        title: Some("Subscriber".into()),
                        info: None,
                    }),
                ],
                user_id: "42".into(),
            },
            elements: vec![
                MessageElement::Text {
                    text: "hello ".into(),
                    color: None,
                },
                MessageElement::Emote(Arc::new(Emote {
                    id: "e1".into(),
                    name: "Kappa".into(),
                    url: "https://cdn.example/kappa.webp".into(),
                    animated: true,
                    tooltip: EmoteTooltip::default(),
                })),
                MessageElement::Gif(Box::new(GifData {
                    id: "g1".into(),
                    url: "https://cdn.example/gif.webp".into(),
                    text: "dance".into(),
                })),
                MessageElement::Mention {
                    login: "bob".into(),
                },
                MessageElement::Link(Box::new(LinkData {
                    url: "https://example.com".into(),
                    display_text: Some("example.com".into()),
                })),
            ],
            raw_text: "hello Kappa dance @bob https://example.com".into(),
            reply: Some(Box::new(ReplyParent {
                author: "Bob".into(),
                text: "hey".into(),
                elements: Vec::new(),
                parent_id: None,
                thread_root_id: None,
            })),
            first_message: true,
            highlighted: false,
            historical: false,
            is_action: false,
            returning_chatter: false,
            effect: None,
            reward_id: None,
            source: None,
        };

        let cosmetics = Cosmetics {
            paint: Some(NamePaint {
                name: "Neon".into(),
                kind: PaintKind::Linear {
                    angle: 45.0,
                    stops: vec![
                        PaintStop {
                            at: 0.0,
                            color: 0xff0000,
                        },
                        PaintStop {
                            at: 1.0,
                            color: 0x00ff00,
                        },
                    ],
                },
            }),
            badge: Some(Arc::new(Badge {
                id: "7tv".into(),
                url: "https://cdn.7tv.app/badge.webp".into(),
                title: Some("7TV".into()),
                info: None,
            })),
        };

        let wire = encode_message(&msg, Some(&cosmetics));
        assert_eq!(wire.p, "kick");
        assert_eq!(wire.p_icon.as_deref(), Some("/assets/kick/kick.png"));
        assert_eq!(wire.user.login, "alice");
        assert_eq!(wire.user.c, "#112233");
        assert_eq!(
            wire.user.paint_grad.as_deref(),
            Some("linear-gradient(45.0deg, #ff0000 0.0%, #00ff00 100.0%)")
        );
        assert_eq!(wire.badges.len(), 3);
        assert_eq!(wire.badges[0].u, "https://cdn.7tv.app/badge.webp");
        assert_eq!(wire.badges[1].u, "/assets/kick/badges/moderator.webp");
        assert_eq!(wire.badges[2].u, "https://cdn.example/sub.png");
        assert_eq!(wire.kind, Some("first"));
        assert_eq!(wire.reply.as_ref().unwrap().a, "Bob");
        assert_eq!(wire.parts.len(), 5);
    }

    #[test]
    fn encodes_event_and_style() {
        let ev = RetainedEvent {
            platform: Platform::Twitch,
            kind: EventKind::Sub,
            text: "Alice subscribed!".into(),
            timestamp: Utc::now(),
            message: None,
            details: EventDetails::default(),
            group: None,
            has_grouped_children: false,
        };
        let wire_ev = encode_event(7, &ev, None);
        assert_eq!(wire_ev.id, "ev-7");
        assert_eq!(wire_ev.p, "twitch");
        assert_eq!(wire_ev.accent, "#a970ff");

        let style = WireStyle::from(&OverlayConfig {
            bg_color: 0x123456,
            bg_opacity: 0.5,
            message_gap: 10.0,
            newest_on_top: true,
            ..OverlayConfig::default()
        });
        assert_eq!(style.bg_color, "rgba(18, 52, 86, 0.500)");
        assert_eq!(style.text_color, "#ffffff");
        assert_eq!(style.message_gap, 10.0);
        assert_eq!(style.max_messages, 20);
        assert_eq!(style.fade_after_secs, Some(30));
        assert!(style.newest_on_top);

        let clamped_low = WireStyle::from(&OverlayConfig {
            message_gap: -5.0,
            ..OverlayConfig::default()
        });
        assert_eq!(clamped_low.message_gap, 0.0);
        let clamped_high = WireStyle::from(&OverlayConfig {
            message_gap: 99.0,
            ..OverlayConfig::default()
        });
        assert_eq!(clamped_high.message_gap, 32.0);
    }
}
