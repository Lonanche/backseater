//! Shared parser for Twitch structured message fragments (PubSub pinned chat,
//! EventSub suspicious-user messages, and Helix pinned chat).

use std::sync::Arc;

use bks_core::{Emote, EmoteTooltip, MessageElement};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::builder::{emote_url, gif_element};

fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// One structured fragment from a Twitch message body: plain text, an inline
/// native emote, or a subscriber GIF.
#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct MessageFragment {
    #[serde(default, deserialize_with = "null_as_default")]
    pub text: String,
    #[serde(default)]
    pub emote: Option<FragmentEmote>,
    #[serde(default)]
    pub gif: Option<FragmentGif>,
}

/// Native emote reference inside a [`MessageFragment`]. The id key varies
/// across Twitch payload generations (`id`, `emoticonID`, `emote_id`).
#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct FragmentEmote {
    #[serde(
        default,
        alias = "emoticonID",
        alias = "emote_id",
        deserialize_with = "null_as_default"
    )]
    pub id: String,
}

/// Subscriber GIF reference inside a [`MessageFragment`].
#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct FragmentGif {
    #[serde(default, deserialize_with = "null_as_default")]
    pub id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub url: String,
}

/// Converts typed Twitch message fragments into linkified and mentionized
/// [`MessageElement`]s, falling back to `fallback_text` when `fragments`
/// yields no elements.
pub(crate) fn fragments_to_elements(
    fragments: &[MessageFragment],
    fallback_text: &str,
) -> Vec<MessageElement> {
    let mut elements: Vec<MessageElement> = Vec::new();
    for fragment in fragments {
        if let Some(gif) = fragment
            .gif
            .as_ref()
            .and_then(|g| gif_element(&g.id, &g.url, &fragment.text))
        {
            elements.push(gif);
            continue;
        }
        match &fragment.emote {
            Some(emote) if !emote.id.is_empty() => {
                elements.push(MessageElement::Emote(Arc::new(Emote {
                    url: emote_url(&emote.id),
                    id: emote.id.clone(),
                    name: fragment.text.clone(),
                    animated: false,
                    tooltip: EmoteTooltip::provider("Twitch"),
                })));
            }
            _ if !fragment.text.is_empty() => {
                elements.push(MessageElement::Text {
                    text: fragment.text.clone(),
                    color: None,
                });
            }
            _ => {}
        }
    }
    if elements.is_empty() && !fallback_text.is_empty() {
        elements.push(MessageElement::Text {
            text: fallback_text.to_string(),
            color: None,
        });
    }
    bks_core::mentionize(bks_core::linkify(elements))
}

/// Converts a raw JSON `fragments` array (as delivered by EventSub) into
/// linkified and mentionized [`MessageElement`]s.
pub(crate) fn json_fragments_to_elements(
    fragments: Option<&[Value]>,
    fallback_text: &str,
) -> Vec<MessageElement> {
    let parsed: Vec<MessageFragment> = fragments
        .map(|arr| {
            arr.iter()
                .filter_map(|v| serde_json::from_value::<MessageFragment>(v.clone()).ok())
                .collect()
        })
        .unwrap_or_default();
    fragments_to_elements(&parsed, fallback_text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gifs_emotes_and_text_using_shared_emote_url() {
        let raw = serde_json::json!([
            { "text": "hi ", "emote": null, "gif": null },
            { "text": "Kappa", "emote": { "emoticonID": "25" } },
            { "text": " " },
            {
                "text": "[Wave]",
                "gif": {
                    "id": "wave-1",
                    "url": "https://media.giphy.com/wave.gif?cid=keep"
                }
            }
        ]);
        let els = json_fragments_to_elements(raw.as_array().map(Vec::as_slice), "fallback");
        assert_eq!(els.len(), 4);
        assert!(matches!(&els[0], MessageElement::Text { text, .. } if text == "hi "));
        assert!(matches!(
            &els[1],
            MessageElement::Emote(e) if e.id == "25" && e.name == "Kappa" && e.url == emote_url("25")
        ));
        assert!(matches!(
            &els[3],
            MessageElement::Gif(g)
                if g.id == "wave-1"
                    && g.url == "https://media.giphy.com/wave.gif?cid=keep"
                    && g.text == "[Wave]"
        ));
    }

    #[test]
    fn invalid_gif_url_falls_back_to_caption_text() {
        let raw = serde_json::json!([
            {
                "text": "[Bad]",
                "gif": { "id": "bad-1", "url": "http://insecure.example/bad.gif" }
            }
        ]);
        let els = json_fragments_to_elements(raw.as_array().map(Vec::as_slice), "[Bad]");
        assert!(matches!(&els[..], [MessageElement::Text { text, .. }] if text == "[Bad]"));
    }

    #[test]
    fn empty_fragments_fall_back_to_plain_text() {
        let els = fragments_to_elements(&[], "hello @alice https://example.com");
        assert!(els.iter().any(|e| matches!(e, MessageElement::Link(_))));
        assert!(
            els.iter()
                .any(|e| matches!(e, MessageElement::Mention { .. }))
        );
    }
}
