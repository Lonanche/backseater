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

impl Platform {
    /// A short label for the platform, e.g. for tooltips or the channel header.
    pub fn label(self) -> &'static str {
        match self {
            Platform::Twitch => "Twitch",
            Platform::Kick => "Kick",
            Platform::YouTube => "YouTube",
            Platform::TikTok => "TikTok",
        }
    }

    /// The platform's logo image, shown as an icon before each message — an app
    /// **asset path** (served by the UI's `AssetSource`, a small bundled raster),
    /// not a URL. `None` for platforms without one yet — the UI falls back to
    /// [`glyph`](Self::glyph). We bundle a small PNG rather than fetch the logo SVG:
    /// gpui rasterizes an `img()` SVG at its huge intrinsic size (the Twitch logo →
    /// ~105 MB decoded for a 16px icon). TikTok's SVG is only 24px square.
    pub fn icon_url(self) -> Option<&'static str> {
        match self {
            Platform::Twitch => Some("twitch/twitch.png"),
            Platform::Kick => Some("kick/kick.png"),
            Platform::YouTube => Some("youtube/youtube.png"),
            Platform::TikTok => Some("tiktok/tiktok.svg"),
        }
    }

    /// The logo's display size `(w, h)` for a nominal square icon size: each
    /// bundled asset keeps its natural aspect instead of being stretched into a
    /// square (Twitch is 55×64, YouTube's play button 57×41), and each is
    /// optically balanced so their visual mass matches — the wide YouTube logo
    /// runs a touch shorter, the full-bleed Kick square a touch smaller than
    /// the tight-cropped Twitch glyph.
    pub fn icon_size(self, nominal: f32) -> (f32, f32) {
        match self {
            Platform::Twitch => (nominal * 55.0 / 64.0, nominal),
            Platform::Kick => (nominal * 0.92, nominal * 0.92),
            Platform::YouTube => {
                let h = nominal * 0.84;
                (h * 57.0 / 41.0, h)
            }
            _ => (nominal, nominal),
        }
    }

    /// The width of the fixed slot chat rows reserve for the platform logo: the
    /// widest platform's display width at this nominal size. Logos of different
    /// aspects center inside equal space, so the timestamp after the icon
    /// starts at the same x on every row no matter the platform.
    pub fn icon_slot_width(nominal: f32) -> f32 {
        // icon_size is linear in `nominal`, so the widest platform's factor is
        // a constant — computed once, not re-folded per chat row per frame.
        static FACTOR: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
        nominal
            * FACTOR.get_or_init(|| {
                [
                    Platform::Twitch,
                    Platform::Kick,
                    Platform::YouTube,
                    Platform::TikTok,
                ]
                .into_iter()
                .map(|p| p.icon_size(1.0).0)
                .fold(0.0, f32::max)
            })
    }

    /// A single-character glyph marking a message's source. Used as the icon when
    /// [`icon_url`](Self::icon_url) has no logo. Kept here (not in the UI) so each
    /// platform defines its own indicator.
    pub fn glyph(self) -> &'static str {
        match self {
            Platform::Twitch => "T",
            Platform::Kick => "K",
            Platform::YouTube => "Y",
            Platform::TikTok => "♪",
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Badge {
    pub id: String,
    pub url: String,
    /// Human-readable name shown on hover (e.g. "Subscriber", "Moderator", "VIP").
    /// Filled by the platform that knows it (Twitch); `None` omits the tooltip.
    #[serde(default)]
    pub title: Option<String>,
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
    /// moderation targets on platforms (e.g. Kick) whose API can't look up a
    /// user by name — we remember ids from chatters we've seen. Empty if unknown.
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
