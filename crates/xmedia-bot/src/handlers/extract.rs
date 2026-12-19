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
}
