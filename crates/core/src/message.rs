use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::emote::Emote;

/// Which service a message came from. The UI uses this for accent colors and
/// platform indicators; connectors set it once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Platform {
    Twitch,
    Kick,
    YouTube,
    TikTok,
}

/// Static capability flags describing what features a platform supports in chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlatformCapabilities {
    /// Whether chat is receive-only (no outbound message sending supported).
    pub read_only: bool,
    /// Whether the platform supports replying to specific messages.
    pub supports_replies: bool,
    /// Whether moderation actions (timeout/ban/delete) are supported.
    pub supports_moderation: bool,
    /// Whether pinned message banners are emitted/supported.
    pub supports_pins: bool,
}

impl Platform {
    /// Static capability flags for this platform.
    pub const fn capabilities(self) -> PlatformCapabilities {
        match self {
            Platform::Twitch => PlatformCapabilities {
                read_only: false,
                supports_replies: true,
                supports_moderation: true,
                supports_pins: true,
            },
            Platform::Kick => PlatformCapabilities {
                read_only: false,
                supports_replies: true,
                supports_moderation: true,
                supports_pins: true,
            },
            Platform::YouTube => PlatformCapabilities {
                read_only: false,
                supports_replies: false,
                supports_moderation: true,
                supports_pins: false,
            },
            Platform::TikTok => PlatformCapabilities {
                read_only: true,
                supports_replies: false,
                supports_moderation: false,
                supports_pins: false,
            },
        }
    }

    /// A short label for the platform, e.g. for tooltips or the channel header.
    pub fn label(self) -> &'static str {
        match self {
            Platform::Twitch => "Twitch",
            Platform::Kick => "Kick",
            Platform::YouTube => "YouTube",
            Platform::TikTok => "TikTok",
        }
    }

    /// The platform's brand/accent color, used to tint its glyph.
    pub fn color(self) -> Color {
        match self {
            Platform::Twitch => Color::rgb(0x91, 0x47, 0xff),
            Platform::Kick => Color::rgb(0x53, 0xfc, 0x18),
            Platform::YouTube => Color::rgb(0xff, 0x00, 0x00),
            Platform::TikTok => Color::rgb(0x69, 0xc9, 0xd0),
        }
    }

    /// The channel's page URL (for a link/tooltip click). Twitch/Kick channels
    /// are plain logins/slugs; a YouTube source can be a handle, bare name, `UC…`
    /// id, or a pasted URL — normalized here.
    pub fn channel_url(self, channel: &str) -> String {
        let c = channel.trim().trim_start_matches('#');
        match self {
            Platform::Twitch => format!("https://www.twitch.tv/{c}"),
            Platform::Kick => format!("https://kick.com/{c}"),
            Platform::YouTube => {
                if c.contains("youtube.com") || c.contains("youtu.be") {
                    if c.starts_with("http") {
                        c.to_string()
                    } else {
                        format!("https://{c}")
                    }
                } else if c.starts_with("UC") && c.len() == 24 {
                    format!("https://www.youtube.com/channel/{c}")
                } else {
                    format!("https://www.youtube.com/@{}", c.trim_start_matches('@'))
                }
            }
            Platform::TikTok => {
                let name = crate::normalize_tiktok_channel(c).unwrap_or_default();
                format!("https://www.tiktok.com/@{name}/live")
            }
        }
    }
}

/// A plain RGB color, decoupled from any GUI type. The UI converts this into
/// its own color representation when rendering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Color {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Packs the color into a `0xRRGGBB` integer, as GUI color helpers expect.
    pub const fn to_u32(self) -> u32 {
        ((self.r as u32) << 16) | ((self.g as u32) << 8) | self.b as u32
    }

    /// Parses a `#RRGGBB` hex string (as Twitch sends in the `color` tag).
    pub fn from_hex(s: &str) -> Option<Self> {
        let s = s.strip_prefix('#').unwrap_or(s);
        if s.len() != 6 || !s.is_ascii() {
            return None;
        }
        let r = u8::from_str_radix(&s[0..2], 16).ok()?;
        let g = u8::from_str_radix(&s[2..4], 16).ok()?;
        let b = u8::from_str_radix(&s[4..6], 16).ok()?;
        Some(Self { r, g, b })
    }
}

/// A small image shown next to a username (moderator, subscriber, 7TV, ...).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Badge {
    pub id: String,
    pub url: String,
    /// Human-readable name shown on hover (e.g. "Subscriber", "Moderator", "VIP").
    /// Filled by the platform that knows it (Twitch); `None` omits the tooltip.
    #[serde(default)]
    pub title: Option<String>,
    /// Optional raw metadata from IRC `badge-info` / `source-badge-info` (e.g.
    /// exact subscriber months or prediction outcome label) used during badge
    /// resolution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub info: Option<String>,
}

/// One step of a paint gradient: a position in `0.0..=1.0` along the gradient
/// and the packed `0xRRGGBB` color at that position (alpha is dropped — text is
/// drawn opaque).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct PaintStop {
    pub at: f32,
    pub color: u32,
}

/// How a [`NamePaint`] colors a username.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum PaintKind {
    /// A single flat color (or a URL/image paint we can't render as a gradient,
    /// collapsed to its representative color).
    Solid(u32),
    /// A linear gradient at `angle` degrees across the name's width.
    Linear { angle: f32, stops: Vec<PaintStop> },
    /// A radial gradient from the name's center outward.
    Radial { stops: Vec<PaintStop> },
}

/// A 7TV "paint" — a cosmetic that recolors a username with a gradient or solid
/// color. Resolved from 7TV's cosmetics API and rendered by the UI as a gradient
/// (or flat) fill over the name. Platform-agnostic so the UI never touches 7TV.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NamePaint {
    /// The paint's name, shown on hover.
    pub name: String,
    pub kind: PaintKind,
}

/// The author of a message, normalized across platforms.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Author {
    pub login: String,
    pub display_name: String,
    pub color: Option<Color>,
    pub badges: Vec<Arc<Badge>>,
    /// Platform numeric user id, when the connector provides it. Used to resolve
    /// moderation targets without an extra lookup (or at all on platforms without
    /// a name-lookup endpoint). Empty if unknown.
    #[serde(default)]
    pub user_id: String,
}

impl Author {
    /// Twitch shows the account login alongside a localized display name.
    /// Keep this presentation separate from names used for mentions and lookups.
    pub fn chat_name(&self, platform: Platform) -> std::borrow::Cow<'_, str> {
        if platform == Platform::Twitch
            && !self.display_name.is_ascii()
            && !self.login.is_empty()
            && !self.display_name.eq_ignore_ascii_case(&self.login)
        {
            format!("{} ({})", self.display_name, self.login).into()
        } else {
            self.display_name.as_str().into()
        }
    }
}

#[cfg(test)]
mod author_tests {
    use super::{Author, Platform};

    #[test]
    fn twitch_localized_names_include_the_account_login() {
        for name in ["한글이름", "日本語", "中文"] {
            let author = Author {
                display_name: name.into(),
                login: "viewer123".into(),
                ..Author::default()
            };
            assert_eq!(
                author.chat_name(Platform::Twitch),
                format!("{name} (viewer123)")
            );
            for platform in [Platform::Kick, Platform::YouTube, Platform::TikTok] {
                assert_eq!(author.chat_name(platform), name);
            }
        }
    }

    #[test]
    fn ordinary_or_missing_logins_do_not_add_parentheses() {
        for (name, login) in [("Viewer", "viewer"), ("日本語", ""), ("日本語", "日本語")] {
            let author = Author {
                display_name: name.into(),
                login: login.into(),
                ..Author::default()
            };
            assert_eq!(author.chat_name(Platform::Twitch), name);
        }
    }

    #[test]
    fn color_from_hex_rejects_multibyte_six_byte_strings_without_panicking() {
        use super::Color;
        assert_eq!(
            Color::from_hex("#12abEF"),
            Some(Color::rgb(0x12, 0xab, 0xef))
        );
        assert_eq!(Color::from_hex("ééé"), None);
        assert_eq!(Color::from_hex("#😀ab"), None);
        assert_eq!(Color::from_hex("😀ab"), None);
    }

    #[test]
    fn hot_struct_sizes_stay_compact() {
        assert!(std::mem::size_of::<super::MessageElement>() <= 32);
        assert!(std::mem::size_of::<super::Message>() <= 304);
    }

    #[test]
    fn elements_to_plain_text_flattens_every_element_variant() {
        use super::{GifData, LinkData, MessageElement, elements_to_plain_text};
        use crate::{Emote, EmoteTooltip};
        use std::sync::Arc;

        let elements = vec![
            MessageElement::Text {
                text: "hi ".into(),
                color: None,
            },
            MessageElement::Mention {
                login: "alice".into(),
            },
            MessageElement::Text {
                text: " ".into(),
                color: None,
            },
            MessageElement::Emote(Arc::new(Emote {
                id: "1".into(),
                name: "KEKW".into(),
                url: "https://example.com/kekw.png".into(),
                animated: false,
                tooltip: EmoteTooltip::provider("Kick"),
            })),
            MessageElement::Text {
                text: " ".into(),
                color: None,
            },
            MessageElement::Gif(Box::new(GifData {
                id: "g1".into(),
                url: "https://example.com/g1.gif".into(),
                text: "cat".into(),
            })),
            MessageElement::Text {
                text: " ".into(),
                color: None,
            },
            MessageElement::Link(Box::new(LinkData {
                url: "https://example.com".into(),
                display_text: Some("example.com".into()),
            })),
        ];
        assert_eq!(
            elements_to_plain_text(&elements),
            "hi @alice KEKW cat example.com"
        );
    }
}

/// Normalizes a raw platform username into a bare identity name: strips a
/// leading `@` sigil (Kick and YouTube deliver some accounts as `@name`; the
/// `@` is a mention/handle marker, never part of the identity) and surrounding
/// whitespace. Connectors should run their username through this before putting
/// it in an [`Author`] so the `@` never leaks into name-based matching
/// (mentions, highlights, ignore/suppress rules) or usercard lookups.
pub fn normalize_username(raw: &str) -> &str {
    raw.trim().trim_start_matches('@').trim()
}

/// One renderable token of a message. The UI maps each variant to an element;
/// this is the seam between connectors and rendering. Adding inline content
/// later (cheers, replies, ...) means adding a variant here.
///
/// `Emote` holds an [`Arc`] so the same emote (a global/channel set is shared
/// across every tab and re-resolved into every matching message) is interned —
/// cloning an element is a pointer bump, not a copy of its three `String`s. This
/// matters because the virtualized log re-renders visible rows every frame and
/// each on-screen emote clones itself into a click closure per frame.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GifData {
    pub id: String,
    pub url: String,
    pub text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LinkData {
    pub url: String,
    #[serde(default)]
    pub display_text: Option<String>,
}

impl LinkData {
    pub fn display(&self) -> &str {
        self.display_text.as_deref().unwrap_or(&self.url)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum MessageElement {
    Text {
        text: String,
        color: Option<Color>,
    },
    Emote(Arc<Emote>),
    /// An inline GIF, with its original caption for selection and search.
    Gif(Box<GifData>),
    Mention {
        login: String,
    },
    Link(Box<LinkData>),
}

/// Flattens a rendered element stream into plain text (emote names, `@login`
/// mentions, GIF captions, link display text) for `raw_text`, search, and
/// plain-text fallbacks.
pub fn elements_to_plain_text(elements: &[MessageElement]) -> String {
    let mut out = String::new();
    for el in elements {
        match el {
            MessageElement::Text { text, .. } => out.push_str(text),
            MessageElement::Emote(emote) => out.push_str(&emote.name),
            MessageElement::Gif(gif) => out.push_str(&gif.text),
            MessageElement::Mention { login } => {
                out.push('@');
                out.push_str(login);
            }
            MessageElement::Link(link) => out.push_str(link.display()),
        }
    }
    out
}

pub type ChannelId = String;

/// The message a reply points at, shown as a muted "replying to" line above the
/// message body. Both Twitch (IRC `reply-parent-*` tags) and Kick (`metadata.
/// original_*`) provide the parent's author + body for the one-line context the
/// UI renders, plus the parent's id and a best-effort thread-root id. Thread
/// reconstruction (`bks_app::thread`) walks the reliable `parent_id` links rather
/// than trusting `thread_root_id` — Twitch's is a stable root, but Kick's
/// `thread_parent_id` only names the direct parent past the first reply.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReplyParent {
    /// Display name of the user being replied to.
    pub author: String,
    /// The parent message's text (already stripped of any reply mention prefix).
    pub text: String,
    /// Renderable tokens for the parent preview (text + inline emotes). Empty
    /// when a connector only had plain text or when deserializing older data;
    /// the renderer falls back to `text` when empty.
    #[serde(default)]
    pub elements: Vec<MessageElement>,
    /// Id of the message this reply points at directly. `None` when the connector
    /// couldn't provide it (older serialized data, or a platform that omits it).
    /// This is the reliable link thread reconstruction walks.
    #[serde(default)]
    pub parent_id: Option<String>,
    /// The platform's best-effort thread-root id — reliable on Twitch, only the
    /// direct parent on Kick past the first level, so reconstruction resolves the
    /// real root from `parent_id` links instead. Kept for the reply-bar hint.
    #[serde(default)]
    pub thread_root_id: Option<String>,
}

/// A Twitch animated message effect (`animation-id` tag).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageAnimation {
    Simmer,
    RainbowEclipse,
    CosmicAbyss,
    Other,
}

/// Visual Power-Up effect attached to a chat message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageEffect {
    GigantifiedEmote,
    Animated(MessageAnimation),
}

/// A single chat message in platform-agnostic form.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    pub platform: Platform,
    pub channel: ChannelId,
    pub timestamp: DateTime<Utc>,
    pub author: Author,
    /// The renderable token stream (text runs, emotes, ...).
    pub elements: Vec<MessageElement>,
    /// Plain text of the whole message, kept for search and logging.
    pub raw_text: String,
    /// Set when this message is a reply: the parent's author + body for the
    /// "replying to" context line. `None` for normal messages.
    #[serde(default)]
    pub reply: Option<Box<ReplyParent>>,
    /// The author's first-ever message in this channel (Twitch `first-msg`
    /// tag). The UI tints its background like Twitch's "first time
    /// chatting" highlight. Only Twitch sets this; false everywhere else.
    #[serde(default)]
    pub first_message: bool,
    /// Sent by redeeming Twitch's built-in "Highlight My Message" channel-point
    /// reward (IRC `msg-id=highlighted-message`). The UI tints its background +
    /// tags it like a first message, in a separate theme-configurable color.
    /// Only Twitch sets this; false everywhere else.
    #[serde(default)]
    pub highlighted: bool,
    /// A backfilled message from chat history (loaded on channel join), not a
    /// live one. The UI renders these faded to set them apart.
    #[serde(default)]
    pub historical: bool,
    /// Whether the message is a `/me` action message.
    #[serde(default)]
    pub is_action: bool,
    /// Whether the author is flagged as a returning chatter (Twitch `returning-chatter=1`).
    #[serde(default)]
    pub returning_chatter: bool,
    /// Optional Power-Up visual effect (gigantified emote or animated message effect).
    #[serde(default)]
    pub effect: Option<MessageEffect>,
    /// The Twitch custom-reward id when this message was sent by redeeming a
    /// channel-point reward that requires text (IRC `custom-reward-id` tag).
    /// The UI pairs such a message with its "X redeemed …" event and renders it
    /// under that header instead of as a standalone row. `None` for normal
    /// messages and non-Twitch platforms.
    #[serde(default)]
    pub reward_id: Option<String>,
    /// Set when the message was relayed from another channel (Twitch shared
    /// chat): the UI shows that channel's avatar before the line, like the
    /// native client. `None` for messages sent in the channel itself.
    #[serde(default)]
    pub source: Option<MessageSource>,
}

/// The channel a relayed message was originally sent in (Twitch shared chat),
/// by platform channel id. Its name/avatar are looked up separately and drawn
/// at render time, so the message never waits for them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSource {
    pub id: String,
}

impl Message {
    /// The id of the thread this message belongs to: the reply's thread-root id
    /// if it's a reply, otherwise its own id (a message with replies under it is
    /// the root of its own thread). ⚠️ Only a *hint* — the platform-supplied root
    /// can be unreliable (Kick's `thread_parent_id` points at the direct parent,
    /// not the true root, past the first level), so the buffer-walking
    /// reconstruction in `bks_app::thread` resolves the real root via
    /// [`parent_id`](Self::parent_id) links instead of trusting this.
    pub fn thread_id(&self) -> &str {
        self.reply
            .as_ref()
            .and_then(|r| r.thread_root_id.as_deref())
            .unwrap_or(&self.id)
    }

    /// The id of the message this one directly replies to, if it's a reply.
    /// Reliable on both platforms (Twitch `reply-parent-msg-id`, Kick
    /// `metadata.original_message.id`), so it's what thread reconstruction walks.
    pub fn parent_id(&self) -> Option<&str> {
        self.reply.as_ref().and_then(|r| r.parent_id.as_deref())
    }
}
