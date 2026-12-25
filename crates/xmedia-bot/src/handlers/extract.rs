//! URL extraction and normalized deduplication from Telegram message entities
//! (both text and caption), preserving any trailing `#p...` page selector
//! attached to each link.

use super::page_select::{PageSelection, extract_following_selection, strip_url_page_fragment};
use std::collections::HashSet;
use teloxide::types::{Message, MessageEntityKind};

/// Maximum number of unique supported URL jobs extracted from a single message
/// so one entity-packed message cannot flood the shared URL worker pool.
pub(super) const MAX_URLS_PER_MESSAGE: usize = 10;

/// One extracted supported link paired with its normalized cache key and
/// optional `#p...` page selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ExtractedUrl {
    pub url: String,
    pub cache_key: String,
    pub pages: Option<PageSelection>,
}

/// Extracts URL and text-link entities (text + caption) that match a registered
/// site, deduped in order by `(cache_key, pages)` so two links to the same post
/// with different `#p...` selections are both kept.
pub(super) fn extract_supported_urls(message: &Message) -> Vec<ExtractedUrl> {
    let mut raw = Vec::new();
    collect_from_source(message.text(), message.parse_entities(), &mut raw);
    collect_from_source(
        message.caption(),
        message.parse_caption_entities(),
        &mut raw,
    );
    dedupe_supported_urls(raw)
}

fn collect_from_source(
    source: Option<&str>,
    entities: Option<Vec<teloxide::types::MessageEntityRef<'_>>>,
    out: &mut Vec<(String, Option<PageSelection>)>,
) {
    let Some(entities) = entities else {
        return;
    };
    for entity in entities {
        let Some(raw_url) = url_of(entity.kind(), entity.text()) else {
            continue;
        };
        let (clean_url, frag_sel) = strip_url_page_fragment(&raw_url);
        let tail_sel = source
            .and_then(|src| src.get(entity.end()..))
            .and_then(extract_following_selection);
        out.push((clean_url.to_string(), tail_sel.or(frag_sel)));
    }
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
        .any(|url| {
            let (clean, _) = strip_url_page_fragment(&url);
            x_media::site::cache_key(clean).is_some()
        })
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

/// Keeps the first occurrence of each supported `(cache_key, pages)` pair in
/// order. Variant URLs of the same post with the same selection collapse to one
/// job, while distinct `#p...` slices of the same post are preserved.
fn dedupe_supported_urls(
    urls: impl IntoIterator<Item = (String, Option<PageSelection>)>,
) -> Vec<ExtractedUrl> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (url, pages) in urls {
        let (clean_url, frag_sel) = strip_url_page_fragment(&url);
        let pages = pages.or(frag_sel);
        let Some(cache_key) = x_media::site::cache_key(clean_url) else {
            continue;
        };
        if seen.insert((cache_key.clone(), pages.clone())) {
            out.push(ExtractedUrl {
                url: clean_url.to_string(),
                cache_key,
                pages,
            });
            if out.len() >= MAX_URLS_PER_MESSAGE {
                break;
            }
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
    fn dedupe_supported_urls_normalizes_and_preserves_distinct_page_selections() {
        let p1_4 = PageSelection::parse("#p1-4").unwrap();
        let p5_8 = PageSelection::parse("#p5-8").unwrap();
        assert_eq!(
            dedupe_supported_urls([
                ("https://x.com/u/status/1".into(), None),
                ("https://x.com/u/status/1/photo/1".into(), None),
                ("https://x.com/u/status/1".into(), None),
            ]),
            vec![ExtractedUrl {
                url: "https://x.com/u/status/1".into(),
                cache_key: "twitter:1".into(),
                pages: None,
            }]
        );
        assert_eq!(
            dedupe_supported_urls([
                (
                    "https://www.pixiv.net/artworks/123".into(),
                    Some(p1_4.clone())
                ),
                (
                    "https://www.pixiv.net/en/artworks/123".into(),
                    Some(p1_4.clone())
                ),
                (
                    "https://www.pixiv.net/artworks/123".into(),
                    Some(p5_8.clone())
                ),
            ]),
            vec![
                ExtractedUrl {
                    url: "https://www.pixiv.net/artworks/123".into(),
                    cache_key: "pixiv:123".into(),
                    pages: Some(p1_4),
                },
                ExtractedUrl {
                    url: "https://www.pixiv.net/artworks/123".into(),
                    cache_key: "pixiv:123".into(),
                    pages: Some(p5_8),
                },
            ]
        );
        assert!(dedupe_supported_urls(Vec::new()).is_empty());
    }

    #[test]
    fn extracts_and_dedupes_from_message_text_caption_utf16_and_page_selectors() {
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
            vec![ExtractedUrl {
                url: first_url.to_string(),
                cache_key: "twitter:1".to_string(),
                pages: None,
            }]
        );

        // 2. Trailing `#p1-4` and inline `#p5-6` fragment on Pixiv URLs.
        let pixiv_text =
            "https://www.pixiv.net/artworks/42 #p1-4\nhttps://www.pixiv.net/artworks/42#p5-6";
        let u1 = "https://www.pixiv.net/artworks/42";
        let u2 = "https://www.pixiv.net/artworks/42#p5-6";
        let u2_off = "https://www.pixiv.net/artworks/42 #p1-4\n"
            .encode_utf16()
            .count();
        let pixiv_msg = MessageBuilder::private(1, pixiv_text)
            .url_entity(0, u1.encode_utf16().count())
            .url_entity(u2_off, u2.encode_utf16().count())
            .build();
        assert_eq!(
            extract_supported_urls(&pixiv_msg),
            vec![
                ExtractedUrl {
                    url: u1.to_string(),
                    cache_key: "pixiv:42".to_string(),
                    pages: PageSelection::parse("#p1-4"),
                },
                ExtractedUrl {
                    url: u1.to_string(),
                    cache_key: "pixiv:42".to_string(),
                    pages: PageSelection::parse("#p5-6"),
                },
            ]
        );

        // 3. Caption entities (photo message with URL + TextLink) across multiple sites.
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
            "caption": "art https://www.pixiv.net/artworks/42 #p2 link",
            "caption_entities": [
                { "type": "url", "offset": 4, "length": 33 },
                {
                    "type": "text_link",
                    "offset": 42,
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
                ExtractedUrl {
                    url: "https://www.pixiv.net/artworks/42".to_string(),
                    cache_key: "pixiv:42".to_string(),
                    pages: PageSelection::parse("#p2"),
                },
                ExtractedUrl {
                    url: "https://t.bilibili.com/987654321".to_string(),
                    cache_key: "bilibili:987654321".to_string(),
                    pages: None,
                },
            ]
        );

        // 4. Unsupported link returns false / empty.
        let unsupported = MessageBuilder::private(1, "https://example.com/post")
            .url_entity(0, 24)
            .build();
        assert!(!has_supported_url(&unsupported));
        assert!(extract_supported_urls(&unsupported).is_empty());
    }

    #[test]
    fn extract_supported_urls_enforces_per_message_cap_after_dedupe() {
        use crate::ctx::test_support::MessageBuilder;

        // Build a message containing an unsupported URL, a duplicate, and
        // MAX_URLS_PER_MESSAGE + 5 distinct supported links (including `#p...`
        // slices of the same post).
        let mut parts: Vec<String> = vec![
            "https://example.com/ignored".to_string(),
            "https://x.com/u/status/1".to_string(),
            "https://fxtwitter.com/u/status/1".to_string(),
        ];
        for p in 1..=(MAX_URLS_PER_MESSAGE + 4) {
            parts.push(format!("https://www.pixiv.net/artworks/42#p{p}"));
        }
        let text = parts.join(" ");
        let mut builder = MessageBuilder::private(1, &text);
        let mut utf16_offset = 0usize;
        for (i, part) in parts.iter().enumerate() {
            let len = part.encode_utf16().count();
            builder = builder.url_entity(utf16_offset, len);
            utf16_offset += len;
            if i + 1 < parts.len() {
                utf16_offset += 1; // single ASCII space
            }
        }
        let msg = builder.build();
        let extracted = extract_supported_urls(&msg);
        assert_eq!(extracted.len(), MAX_URLS_PER_MESSAGE);
        // Unsupported URL and duplicate `fxtwitter` collapsed before the cap,
        // so the first item is `twitter:1` followed by `#p1`..`#p9`.
        assert_eq!(extracted[0].cache_key, "twitter:1");
        assert_eq!(extracted[0].pages, None);
        assert_eq!(extracted[1].cache_key, "pixiv:42");
        assert_eq!(extracted[1].pages, PageSelection::parse("#p1"));
        assert_eq!(
            extracted[MAX_URLS_PER_MESSAGE - 1].pages,
            PageSelection::parse(&format!("#p{}", MAX_URLS_PER_MESSAGE - 1))
        );
    }
}
