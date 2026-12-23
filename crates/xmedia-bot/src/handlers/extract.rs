//! URL extraction and normalized deduplication from Telegram message entities
//! (both text and caption).

use std::collections::HashSet;
use teloxide::types::{Message, MessageEntityKind};

/// Extracts URL and text-link entities (text + caption) that match a registered
/// site, deduped in order and paired with their normalized cache key so callers
/// never re-run site regexes to recover the key.
pub(super) fn extract_supported_urls(message: &Message) -> Vec<(String, String)> {
    let entities = message
        .parse_entities()
        .into_iter()
        .flatten()
        .chain(message.parse_caption_entities().into_iter().flatten());
    dedupe_supported_urls(entities.filter_map(|entity| url_of(entity.kind(), entity.text())))
}

/// True when `message` carries at least one URL claimed by a registered site
/// (short-circuits on the first match for the group-chat hint).
pub(super) fn has_supported_url(message: &Message) -> bool {
    message
        .parse_entities()
        .into_iter()
        .flatten()
        .chain(message.parse_caption_entities().into_iter().flatten())
        .filter_map(|entity| url_of(entity.kind(), entity.text()))
        .any(|url| x_media::site::cache_key(&url).is_some())
}

/// The URL an entity carries: a bare `Url` entity is its own text, a
/// `TextLink` is its target (its display text is often a different string).
/// Every other entity kind (bold, code, hashtag, …) carries none.
fn url_of(kind: &MessageEntityKind, text: &str) -> Option<String> {
    match kind {
        MessageEntityKind::Url => Some(text.to_string()),
        MessageEntityKind::TextLink { url } => Some(url.to_string()),
        _ => None,
    }
}

/// Keeps the first occurrence of each supported link, in order, paired with its
/// normalized cache key. Dedup is by the normalized post id so variant URLs of
/// the same post (`/status/1` vs `/status/1/photo/1`, or a text link whose
/// target equals a pasted URL) are sent once; URLs no site claims are dropped
/// in the same pass.
fn dedupe_supported_urls(urls: impl IntoIterator<Item = String>) -> Vec<(String, String)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for url in urls {
        let Some(key) = x_media::site::cache_key(&url) else {
            continue;
        };
        if seen.insert(key.clone()) {
            out.push((url, key));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_url_carrying_entities_yield_a_link() {
        let post = "https://x.com/u/status/1";
        assert_eq!(
            url_of(&MessageEntityKind::Url, post),
            Some(post.to_string())
        );
        assert_eq!(
            url_of(
                &MessageEntityKind::TextLink {
                    url: url::Url::parse(post).unwrap()
                },
                "the post"
            ),
            Some(post.to_string())
        );
        for kind in [
            MessageEntityKind::Bold,
            MessageEntityKind::Code,
            MessageEntityKind::Hashtag,
            MessageEntityKind::Mention,
        ] {
            assert_eq!(url_of(&kind, "#nope"), None, "{kind:?}");
        }
        assert_eq!(
            url_of(&MessageEntityKind::Url, "https://example.com/x"),
            Some("https://example.com/x".to_string())
        );
    }

    #[test]
    fn dedupe_supported_urls_normalizes_and_filters() {
        assert_eq!(
            dedupe_supported_urls([
                "https://x.com/u/status/1".into(),
                "https://x.com/u/status/1/photo/1".into(),
                "https://x.com/u/status/1".into(),
            ]),
            vec![("https://x.com/u/status/1".into(), "twitter:1".into())]
        );
        assert_eq!(
            dedupe_supported_urls([
                "https://example.com/a".into(),
                "https://x.com/a/status/1".into(),
                "https://x.com/b/status/2".into(),
                "https://example.com/b".into(),
            ]),
            vec![
                ("https://x.com/a/status/1".into(), "twitter:1".into()),
                ("https://x.com/b/status/2".into(), "twitter:2".into()),
            ]
        );
        assert!(dedupe_supported_urls(Vec::<String>::new()).is_empty());
    }

    #[test]
    fn extracts_and_dedupes_from_message_text_caption_and_utf16_offsets() {
        use crate::ctx::test_support::MessageBuilder;

        // 1. UTF-16 offset handling: CJK (1 unit) + surrogate-pair emoji (2 units) + space (1 unit) = 4 units.
        let text = "看🩷 https://x.com/u/status/1 和 https://fxtwitter.com/u/status/1/photo/1";
        let first_url = "https://x.com/u/status/1";
        let second_url = "https://fxtwitter.com/u/status/1/photo/1";
        let off1 = "看🩷 ".encode_utf16().count();
        let off2 = "看🩷 https://x.com/u/status/1 和 ".encode_utf16().count();
        let msg = MessageBuilder::private(1, text)
            .url_entity(off1, first_url.encode_utf16().count())
            .url_entity(off2, second_url.encode_utf16().count())
            .build();
        assert!(has_supported_url(&msg));
        assert_eq!(
            extract_supported_urls(&msg),
            vec![(first_url.to_string(), "twitter:1".to_string())]
        );

        // 2. Caption entities (photo message with URL + TextLink) across multiple sites.
        let caption_msg: Message = serde_json::from_value(serde_json::json!({
            "message_id": 10,
            "date": 0,
            "chat": { "id": 1, "type": "private" },
            "photo": [{
                "file_id": "f1",
                "file_unique_id": "u1",
                "width": 10,
                "height": 10
            }],
            "caption": "art https://www.pixiv.net/artworks/42 link",
            "caption_entities": [
                { "type": "url", "offset": 4, "length": 33 },
                {
                    "type": "text_link",
                    "offset": 38,
                    "length": 4,
                    "url": "https://t.bilibili.com/987654321"
                }
            ]
        }))
        .unwrap();
        assert!(has_supported_url(&caption_msg));
        assert_eq!(
            extract_supported_urls(&caption_msg),
            vec![
                (
                    "https://www.pixiv.net/artworks/42".to_string(),
                    "pixiv:42".to_string()
                ),
                (
                    "https://t.bilibili.com/987654321".to_string(),
                    "bilibili:987654321".to_string()
                ),
            ]
        );

        // 3. Unsupported link returns false / empty.
        let unsupported = MessageBuilder::private(1, "https://example.com/post")
            .url_entity(0, 24)
            .build();
        assert!(!has_supported_url(&unsupported));
        assert!(extract_supported_urls(&unsupported).is_empty());
    }
}
