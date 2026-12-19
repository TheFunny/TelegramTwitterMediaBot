//! Normalization of Bilibili [`model::Item`] responses into [`Fetched`]:
//! text extraction (opus/desc/card/forward), media mapping (pics, GIFs, Live
//! Photos, card covers), and hdslb HTTPS/thumbnail rewriting.

use super::model;
use crate::media::{Media, MediaSource};
use crate::site::{Fetched, PostMeta, compose_text};

/// hdslb image variant used as thumbnail (and as the oversized fallback): a
/// downscaled still of the same image, ~30 KB instead of ~570 KB. Verified
/// live for `.jpg` and `.webp` sources. Not applied to `.gif` (unverified for
/// animated sources, and Telegram generates its own frame preview).
const THUMB_SUFFIX: &str = "@518w.jpg";

impl From<model::Item> for Fetched {
    fn from(item: model::Item) -> Self {
        let url = format!("https://www.bilibili.com/opus/{}", item.id_str);
        let author = author_name(&item).to_string();
        let author_url = author_url(&item).unwrap_or_else(|| url.clone());
        let (title, content) = text_parts(&item);
        let text = compose_text(&title, &content);
        let tags = topic_name(&item).to_string();

        let caption = crate::site::caption(&url, &author_url, &author, &text);
        let media = media_of(&item);

        Fetched::from_meta(
            "bilibili",
            url,
            caption,
            PostMeta {
                author,
                author_url,
                title,
                content,
                tags,
            },
            media,
            false,
        )
    }
}

fn author_name(item: &model::Item) -> &str {
    item.modules
        .as_ref()
        .and_then(|modules| modules.module_author.as_ref())
        .map(|author| author.name.as_str())
        .unwrap_or_default()
}

fn author_url(item: &model::Item) -> Option<String> {
    item.modules
        .as_ref()
        .and_then(|modules| modules.module_author.as_ref())
        .and_then(|author| author.mid)
        .map(|mid| format!("https://space.bilibili.com/{mid}"))
}

fn desc_text(item: &model::Item) -> &str {
    item.modules
        .as_ref()
        .and_then(|modules| modules.module_dynamic.as_ref())
        .and_then(|dynamic| dynamic.desc.as_ref())
        .map(|desc| desc.text.as_str())
        .unwrap_or_default()
}

fn major(item: &model::Item) -> Option<&model::Major> {
    item.modules
        .as_ref()
        .and_then(|modules| modules.module_dynamic.as_ref())
        .and_then(|dynamic| dynamic.major.as_ref())
}

fn opus(item: &model::Item) -> Option<&model::Opus> {
    major(item).and_then(|major| major.opus.as_ref())
}

fn non_empty_trimmed(opt: Option<&str>) -> Option<String> {
    opt.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn card_parts(item: &model::Item) -> (String, String) {
    let Some(major) = major(item) else {
        return (String::new(), String::new());
    };
    if let Some(title) = major
        .archive
        .as_ref()
        .and_then(|card| non_empty_trimmed(card.title.as_deref()))
    {
        return (title, String::new());
    }
    if let Some(article) = major.article.as_ref() {
        let title = article
            .title
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_string();
        let body = article
            .desc
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_string();
        if !title.is_empty() || !body.is_empty() {
            return (title, body);
        }
    }
    if let Some(title) = major
        .pgc
        .as_ref()
        .and_then(|card| non_empty_trimmed(card.title.as_deref()))
    {
        return (title, String::new());
    }
    if let Some(live_rcmd) = major.live_rcmd.as_ref()
        && let Some(content) = live_rcmd.parse()
        && let Some(title) = non_empty_trimmed(content.title())
    {
        return (title, String::new());
    }
    if let Some(title) = major
        .live
        .as_ref()
        .and_then(|card| non_empty_trimmed(card.title.as_deref()))
    {
        return (title, String::new());
    }
    (String::new(), String::new())
}

/// The dynamic's own words, richest source first: the opus document's
/// headline and body → the legacy body (`module_dynamic.desc.text`) → the
/// attached card's title/summary (for 视频投稿/专栏/番剧/直播动态 when `desc`
/// is empty).
fn own_parts(item: &model::Item) -> (String, String) {
    if let Some(opus) = opus(item) {
        let title = opus.title.as_deref().unwrap_or_default().trim().to_string();
        let body = opus
            .summary
            .as_ref()
            .map(|summary| summary.text.trim().to_string())
            .unwrap_or_default();
        if !title.is_empty() || !body.is_empty() {
            return (title, body);
        }
    }
    let body = desc_text(item).trim();
    if !body.is_empty() {
        return (String::new(), body.to_string());
    }
    card_parts(item)
}

fn topic_name(item: &model::Item) -> &str {
    item.modules
        .as_ref()
        .and_then(|modules| modules.module_dynamic.as_ref())
        .and_then(|dynamic| dynamic.topic.as_ref())
        .map(|topic| topic.name.as_str())
        .unwrap_or_default()
}

/// The post's title and body: the dynamic's own, with the quoted original's
/// text appended to the body the way bilibili's web UI shows forwards
/// (`//@author:`).
fn text_parts(item: &model::Item) -> (String, String) {
    let (title, mut content) = own_parts(item);
    let Some(orig) = item.orig.as_deref() else {
        return (title, content);
    };
    let (orig_title, orig_content) = own_parts(orig);
    let orig_text = compose_text(&orig_title, &orig_content);
    if orig_text.is_empty() {
        return (title, content);
    }
    let name = author_name(orig);
    if !content.is_empty() {
        content.push('\n');
    }
    if name.is_empty() {
        content.push_str(&orig_text);
    } else {
        content.push_str(&format!("//@{name}:\n{orig_text}"));
    }
    (title, content)
}

/// The dynamic's media: its own grid (or video cover), falling back to the
/// quoted original's when a forward shell has none (mirrors misskey's
/// `effective()` handling of renotes).
fn media_of(item: &model::Item) -> Vec<Media> {
    let own = own_media(item);
    if !own.is_empty() {
        return own;
    }
    item.orig.as_deref().map(own_media).unwrap_or_default()
}

fn cover_media(card: Option<&model::CoverCard>) -> Option<Media> {
    card.and_then(|c| c.cover.as_deref()).and_then(image)
}

fn own_media(item: &model::Item) -> Vec<Media> {
    // Flagged serialization first: image posts put their pictures in
    // `major.opus.pics` (and carry no `major.draw` at all).
    if let Some(opus) = opus(item) {
        let pics: Vec<Media> = opus.pics.iter().filter_map(pic_media).collect();
        if !pics.is_empty() {
            return pics;
        }
    }
    let Some(major) = major(item) else {
        return Vec::new();
    };
    if let Some(draw) = major.draw.as_ref() {
        let pics: Vec<Media> = draw.items.iter().filter_map(pic_media).collect();
        if !pics.is_empty() {
            return pics;
        }
    }
    if let Some(cover) = cover_media(major.archive.as_ref()) {
        return vec![cover];
    }
    if let Some(article) = major.article.as_ref() {
        let covers: Vec<Media> = article.covers.iter().filter_map(|url| image(url)).collect();
        if !covers.is_empty() {
            return covers;
        }
    }
    if let Some(cover) = cover_media(major.pgc.as_ref()) {
        return vec![cover];
    }
    if let Some(cover) = major
        .live_rcmd
        .as_ref()
        .and_then(model::LiveRcmd::parse)
        .and_then(|content| content.cover().and_then(image))
    {
        return vec![cover];
    }
    cover_media(major.live.as_ref()).into_iter().collect()
}

fn thumb_url_for(parsed: &url::Url, url: &str) -> String {
    if parsed.path().contains('@') {
        url.to_string()
    } else {
        let mut thumb = parsed.clone();
        thumb.set_path(&format!("{}{THUMB_SUFFIX}", parsed.path()));
        thumb.to_string()
    }
}

/// Maps a Live Photo motion URL: `.gif` stays [`Media::Animated`], while
/// video streams become [`Media::Video`] with a downscaled thumbnail derived
/// from the static frame when available (never a static image as `fallback_url`).
fn live_photo(live_url: &str, static_url: Option<&str>) -> Option<Media> {
    let url = to_https(live_url.trim());
    let parsed = url::Url::parse(&url).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    if parsed.path().to_ascii_lowercase().ends_with(".gif") {
        return Some(Media::Animated {
            source: MediaSource::remote(url),
            thumbnail_url: None,
        });
    }
    let thumbnail_url = static_url.and_then(|src| {
        let static_https = to_https(src.trim());
        let static_parsed = url::Url::parse(&static_https).ok()?;
        if static_parsed.scheme() != "https"
            || static_parsed.path().to_ascii_lowercase().ends_with(".gif")
        {
            return None;
        }
        Some(thumb_url_for(&static_parsed, &static_https))
    });
    Some(Media::Video {
        source: MediaSource::remote(url),
        thumbnail_url,
        fallback_url: None,
    })
}

fn pic_media(pic: &model::Pic) -> Option<Media> {
    if let Some(live) = pic
        .live_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && let Some(media) = live_photo(live, pic.url())
    {
        return Some(media);
    }
    pic.url().and_then(image)
}

/// Maps one image URL: bilibili serves it as `http://`, and a `.gif` source
/// is an animation rather than a photo.
fn image(url: &str) -> Option<Media> {
    let url = to_https(url.trim());
    let parsed = url::Url::parse(&url).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    let path = parsed.path();
    Some(if path.to_ascii_lowercase().ends_with(".gif") {
        Media::Animated {
            source: MediaSource::remote(url),
            // Left empty on purpose: the `@518w.jpg` variant is unverified for
            // animated sources, and Telegram generates a frame preview itself.
            thumbnail_url: None,
        }
    } else {
        Media::Illustration {
            thumbnail_url: Some(thumb_url_for(&parsed, &url)),
            source: MediaSource::remote(url),
            fallback_url: None,
        }
    })
}

/// Bilibili serves media as `http://` (and sometimes protocol-relative
/// `//host/…`); Telegram only accepts `https://`.
fn to_https(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("http://") {
        format!("https://{rest}")
    } else if let Some(rest) = url.strip_prefix("//") {
        format!("https://{rest}")
    } else {
        url.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item_json(major: serde_json::Value, text: &str) -> serde_json::Value {
        serde_json::json!({
            "id_str": "1245284537985925159",
            "modules": {
                "module_author": { "name": "索尼音乐中国", "mid": 486906719 },
                "module_dynamic": {
                    "desc": { "text": text },
                    "major": major,
                    "topic": { "id": 1347638, "name": "音乐" },
                },
            },
        })
    }

    fn parse(json: serde_json::Value) -> Fetched {
        serde_json::from_value::<model::Item>(json).unwrap().into()
    }

    fn draw_item(src: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "MAJOR_TYPE_DRAW",
            "draw": { "items": [{ "src": src, "width": 2304, "height": 2880, "size": 566.7 }] },
        })
    }

    #[test]
    fn from_item_maps_draw_images_and_topic() {
        let fetched = parse(item_json(
            draw_item("http://i0.hdslb.com/bfs/new_dyn/a.jpg"),
            "新歌上线",
        ));

        assert_eq!(
            fetched.source_url,
            "https://www.bilibili.com/opus/1245284537985925159"
        );
        assert_eq!(fetched.site_id, "bilibili");
        assert_eq!(fetched.title, "");
        assert_eq!(fetched.content, "新歌上线");
        assert!(!fetched.sensitive);
        assert_eq!(fetched.media.len(), 1);
        match &fetched.media[0] {
            media @ Media::Illustration {
                thumbnail_url,
                fallback_url,
                ..
            } => {
                assert_eq!(media.url(), "https://i0.hdslb.com/bfs/new_dyn/a.jpg");
                assert_eq!(
                    thumbnail_url.as_deref(),
                    Some("https://i0.hdslb.com/bfs/new_dyn/a.jpg@518w.jpg")
                );
                assert_eq!(*fallback_url, None);
            }
            other => panic!("{other:?}"),
        }
        let caption = &fetched.caption;
        assert!(
            caption.starts_with("https://www.bilibili.com/opus/1245284537985925159\n"),
            "{caption}"
        );
        assert!(
            caption.contains("https://space.bilibili.com/486906719"),
            "{caption}"
        );
        assert!(caption.contains("索尼音乐中国"), "{caption}");
        assert!(caption.ends_with(": 新歌上线"), "{caption}");
        assert_eq!(
            fetched.fields(),
            crate::site::CaptionFields {
                author: "索尼音乐中国",
                author_url: "https://space.bilibili.com/486906719",
                title: "",
                content: "新歌上线",
                tags: "音乐",
            }
        );
    }

    #[test]
    fn from_item_maps_gif_as_animation() {
        let fetched = parse(item_json(
            draw_item("http://i0.hdslb.com/bfs/new_dyn/a.gif"),
            "",
        ));
        match &fetched.media[0] {
            media @ Media::Animated { thumbnail_url, .. } => {
                assert_eq!(media.url(), "https://i0.hdslb.com/bfs/new_dyn/a.gif");
                assert_eq!(*thumbnail_url, None);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            fetched.caption,
            "https://www.bilibili.com/opus/1245284537985925159\n<a href=\"https://space.bilibili.com/486906719\">索尼音乐中国</a>"
        );
    }

    #[test]
    fn media_urls_are_normalized_to_https() {
        let fetched = parse(item_json(draw_item("//i0.hdslb.com/bfs/new_dyn/p.jpg"), ""));
        assert_eq!(
            fetched.media[0].url(),
            "https://i0.hdslb.com/bfs/new_dyn/p.jpg"
        );

        let fetched = parse(item_json(draw_item("not-a-url"), ""));
        assert!(fetched.media.is_empty());
    }

    #[test]
    fn from_item_opus_shape_carries_text_and_pics() {
        let major = serde_json::json!({
            "type": "MAJOR_TYPE_OPUS",
            "opus": {
                "title": "每个人的青春里，都有一首 A-Lin",
                "summary": { "text": "那些曾经陪你失恋的歌\n\n【活动】详情见正文" },
                "pics": [
                    { "url": "http://i0.hdslb.com/bfs/new_dyn/a.jpg", "width": 2304, "height": 2880 },
                    { "url": "http://i0.hdslb.com/bfs/new_dyn/b.jpg", "width": 2304, "height": 2880 },
                ],
                "fold_action": ["展开", "收起"],
                "jump_url": "//www.bilibili.com/opus/1245284537985925159",
            },
        });
        let item = {
            let mut json = item_json(major, "");
            json["modules"]["module_dynamic"]["desc"] = serde_json::Value::Null;
            json
        };
        let fetched = parse(item);

        assert_eq!(fetched.title, "每个人的青春里，都有一首 A-Lin");
        assert_eq!(
            fetched.content,
            "那些曾经陪你失恋的歌\n\n【活动】详情见正文"
        );
        assert!(
            fetched.caption.contains("那些曾经陪你失恋的歌"),
            "{}",
            fetched.caption
        );
        assert_eq!(fetched.media.len(), 2);
        match &fetched.media[0] {
            media @ Media::Illustration { thumbnail_url, .. } => {
                assert_eq!(media.url(), "https://i0.hdslb.com/bfs/new_dyn/a.jpg");
                assert_eq!(
                    thumbnail_url.as_deref(),
                    Some("https://i0.hdslb.com/bfs/new_dyn/a.jpg@518w.jpg")
                );
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            fetched.media[1].url(),
            "https://i0.hdslb.com/bfs/new_dyn/b.jpg"
        );

        for (title, body, expected) in [
            (None, "只有正文", ("", "只有正文")),
            (Some("只有标题"), "", ("只有标题", "")),
        ] {
            let major = serde_json::json!({
                "type": "MAJOR_TYPE_OPUS",
                "opus": { "title": title, "summary": { "text": body }, "pics": [] },
            });
            let mut json = item_json(major, "");
            json["modules"]["module_dynamic"]["desc"] = serde_json::Value::Null;
            let fetched = parse(json);
            assert_eq!((fetched.title.as_str(), fetched.content.as_str()), expected);
        }
    }

    #[test]
    fn from_item_maps_archive_cover() {
        let major = serde_json::json!({
            "type": "MAJOR_TYPE_ARCHIVE",
            "archive": {
                "aid": 117189055087158_i64,
                "bvid": "BV1JTtt6JEZu",
                "cover": "http://i0.hdslb.com/bfs/archive/c.jpg",
                "title": "Supersubmarina",
                "duration_text": "03:45",
            },
        });
        let fetched = parse(item_json(major, "投稿了视频"));
        assert_eq!(fetched.media.len(), 1);
        assert_eq!(
            fetched.media[0].url(),
            "https://i0.hdslb.com/bfs/archive/c.jpg"
        );
        assert!(matches!(fetched.media[0], Media::Illustration { .. }));
    }

    #[test]
    fn from_item_video_dynamic_uses_archive_title() {
        let major = serde_json::json!({
            "type": "MAJOR_TYPE_ARCHIVE",
            "archive": {
                "bvid": "BV1JTtt6JEZu",
                "cover": "http://i0.hdslb.com/bfs/archive/c.jpg",
                "title": "GTX760游戏性能测试，二手显卡尚能战否？",
                "desc": "入手一张2GB显存的七彩虹GTX760",
            },
        });
        let item = {
            let mut json = item_json(major, "");
            json["modules"]["module_dynamic"]["desc"] = serde_json::Value::Null;
            json
        };
        let fetched = parse(item.clone());

        assert_eq!(fetched.title, "GTX760游戏性能测试，二手显卡尚能战否？");
        assert!(
            fetched
                .caption
                .ends_with(": GTX760游戏性能测试，二手显卡尚能战否？"),
            "{}",
            fetched.caption
        );
        assert_eq!(
            fetched.fields().title,
            "GTX760游戏性能测试，二手显卡尚能战否？"
        );
        assert_eq!(fetched.content, "");
        assert_eq!(fetched.media.len(), 1);

        let mut forward = item_json(serde_json::Value::Null, "");
        forward["modules"]["module_dynamic"]["desc"] = serde_json::Value::Null;
        forward["orig"] = item;
        let fetched = parse(forward);
        assert_eq!(fetched.title, "");
        assert_eq!(
            fetched.content,
            "//@索尼音乐中国:\nGTX760游戏性能测试，二手显卡尚能战否？"
        );
        assert_eq!(
            fetched.media[0].url(),
            "https://i0.hdslb.com/bfs/archive/c.jpg"
        );
    }

    #[test]
    fn from_item_forward_uses_orig_media_and_text() {
        let mut json = item_json(serde_json::Value::Null, "转发理由");
        json["orig"] = serde_json::json!({
            "id_str": "1246767523595026450",
            "modules": {
                "module_author": { "name": "A-SOUL_Official", "mid": 703007996 },
                "module_dynamic": {
                    "desc": { "text": "原动态正文" },
                    "major": draw_item("http://i0.hdslb.com/bfs/new_dyn/o.jpg"),
                },
            },
        });
        let fetched = parse(json);

        assert_eq!(fetched.media.len(), 1);
        assert_eq!(
            fetched.media[0].url(),
            "https://i0.hdslb.com/bfs/new_dyn/o.jpg"
        );
        assert_eq!(fetched.title, "");
        assert_eq!(fetched.content, "转发理由\n//@A-SOUL_Official:\n原动态正文");
        assert!(
            fetched.caption.contains("索尼音乐中国"),
            "{}",
            fetched.caption
        );
        assert!(
            fetched.caption.contains("原动态正文"),
            "{}",
            fetched.caption
        );
    }

    #[test]
    fn from_item_without_major_has_no_media() {
        let fetched = parse(item_json(serde_json::Value::Null, "只有文字"));
        assert!(fetched.media.is_empty());
        assert_eq!(fetched.title, "");
        assert_eq!(fetched.content, "只有文字");
    }

    #[test]
    fn caption_escapes_site_text() {
        let fetched = parse(item_json(
            draw_item("http://i0.hdslb.com/bfs/new_dyn/a.jpg"),
            "<b>\"x\" & y</b>",
        ));
        assert_eq!(fetched.title, "");
        assert_eq!(fetched.content, "<b>\"x\" & y</b>");
        assert!(
            fetched.caption.contains("&lt;b&gt;\"x\" &amp; y&lt;/b&gt;"),
            "{}",
            fetched.caption
        );
        assert_eq!(fetched.fields().content, "<b>\"x\" & y</b>");
        assert_eq!(
            fetched.caption_with("{content}"),
            "&lt;b&gt;\"x\" &amp; y&lt;/b&gt;"
        );
    }

    #[test]
    fn image_handles_uppercase_gif_queries_and_existing_resize_suffix() {
        assert!(matches!(
            image("http://i0.hdslb.com/bfs/new_dyn/a.GIF?w=100"),
            Some(Media::Animated { source, .. }) if source.remote_url() == Some("https://i0.hdslb.com/bfs/new_dyn/a.GIF?w=100")
        ));
        assert!(matches!(
            image("https://i0.hdslb.com/bfs/new_dyn/b.jpg?x=1"),
            Some(Media::Illustration { thumbnail_url: Some(t), .. })
                if t == "https://i0.hdslb.com/bfs/new_dyn/b.jpg@518w.jpg?x=1"
        ));
        assert!(matches!(
            image("https://i0.hdslb.com/bfs/new_dyn/c.jpg@100w.jpg"),
            Some(Media::Illustration { thumbnail_url: Some(t), .. })
                if t == "https://i0.hdslb.com/bfs/new_dyn/c.jpg@100w.jpg"
        ));
    }

    #[test]
    fn live_photo_parses_mp4_gif_and_falls_back_on_invalid_url() {
        let opus_major = serde_json::json!({
            "type": "MAJOR_TYPE_OPUS",
            "opus": {
                "summary": { "text": "实况图混排" },
                "pics": [
                    {
                        "url": "http://i0.hdslb.com/bfs/new_dyn/still1.jpg",
                        "live_url": "http://upos-sz-mirrorcos.bilivideo.com/live1.mp4?e=1"
                    },
                    {
                        "url": "http://i0.hdslb.com/bfs/new_dyn/still2.jpg",
                        "live_url": null
                    },
                    {
                        "url": "http://i0.hdslb.com/bfs/new_dyn/still3.jpg",
                        "live_url": "//i0.hdslb.com/bfs/new_dyn/anim3.gif"
                    },
                    {
                        "url": "http://i0.hdslb.com/bfs/new_dyn/still4.jpg",
                        "live_url": "not-a-valid-url"
                    }
                ]
            }
        });
        let mut opus_item = item_json(opus_major, "");
        opus_item["modules"]["module_dynamic"]["desc"] = serde_json::Value::Null;
        let fetched = parse(opus_item);
        assert_eq!(fetched.media.len(), 4);
        assert!(matches!(
            &fetched.media[0],
            Media::Video {
                source,
                thumbnail_url,
                fallback_url: None,
            } if source.remote_url() == Some("https://upos-sz-mirrorcos.bilivideo.com/live1.mp4?e=1")
                && thumbnail_url.as_deref() == Some("https://i0.hdslb.com/bfs/new_dyn/still1.jpg@518w.jpg")
        ));
        assert!(matches!(
            &fetched.media[1],
            Media::Illustration { source, .. }
                if source.remote_url() == Some("https://i0.hdslb.com/bfs/new_dyn/still2.jpg")
        ));
        assert!(matches!(
            &fetched.media[2],
            Media::Animated { source, thumbnail_url }
                if source.remote_url() == Some("https://i0.hdslb.com/bfs/new_dyn/anim3.gif")
                    && thumbnail_url.is_none()
        ));
        assert!(matches!(
            &fetched.media[3],
            Media::Illustration { source, .. }
                if source.remote_url() == Some("https://i0.hdslb.com/bfs/new_dyn/still4.jpg")
        ));

        let draw_major = serde_json::json!({
            "type": "MAJOR_TYPE_DRAW",
            "draw": {
                "items": [{
                    "src": "http://i0.hdslb.com/bfs/new_dyn/draw_still.png",
                    "live_url": "https://upos-sz-mirrorali.bilivideo.cn/draw_live.mp4"
                }]
            }
        });
        let draw_fetched = parse(item_json(draw_major, "legacy live photo"));
        assert!(matches!(
            draw_fetched.media.as_slice(),
            [Media::Video {
                source,
                thumbnail_url,
                fallback_url: None,
            }] if source.remote_url() == Some("https://upos-sz-mirrorali.bilivideo.cn/draw_live.mp4")
                && thumbnail_url.as_deref() == Some("https://i0.hdslb.com/bfs/new_dyn/draw_still.png@518w.jpg")
        ));
    }

    #[test]
    fn from_item_maps_article_pgc_live_rcmd_and_live_cards() {
        let article_major = serde_json::json!({
            "type": "MAJOR_TYPE_ARTICLE",
            "article": {
                "title": "专栏标题",
                "desc": "专栏摘要正文",
                "covers": [
                    "http://i0.hdslb.com/bfs/article/1.jpg",
                    "//i0.hdslb.com/bfs/article/2.png"
                ]
            }
        });
        let mut article_item = item_json(article_major, "");
        article_item["modules"]["module_dynamic"]["desc"] = serde_json::Value::Null;
        let article = parse(article_item.clone());
        assert_eq!(article.title, "专栏标题");
        assert_eq!(article.content, "专栏摘要正文");
        assert_eq!(article.media.len(), 2);
        assert_eq!(
            article.media[0].url(),
            "https://i0.hdslb.com/bfs/article/1.jpg"
        );
        assert_eq!(
            article.media[1].url(),
            "https://i0.hdslb.com/bfs/article/2.png"
        );

        let shared_article = parse(item_json(
            article_item["modules"]["module_dynamic"]["major"].clone(),
            "推荐一篇好文章",
        ));
        assert_eq!(shared_article.title, "");
        assert_eq!(shared_article.content, "推荐一篇好文章");
        assert_eq!(shared_article.media.len(), 2);

        let pgc_major = serde_json::json!({
            "type": "MAJOR_TYPE_PGC",
            "pgc": {
                "title": "某科学番剧 第1集",
                "cover": "http://i0.hdslb.com/bfs/bangumi/ep1.jpg"
            }
        });
        let mut pgc_item = item_json(pgc_major, "");
        pgc_item["modules"]["module_dynamic"]["desc"] = serde_json::Value::Null;
        let pgc = parse(pgc_item);
        assert_eq!(pgc.title, "某科学番剧 第1集");
        assert_eq!(pgc.content, "");
        assert_eq!(pgc.media.len(), 1);
        assert_eq!(
            pgc.media[0].url(),
            "https://i0.hdslb.com/bfs/bangumi/ep1.jpg"
        );

        let rcmd_inner = serde_json::json!({
            "title": "outer title",
            "cover": "http://i0.hdslb.com/bfs/live/outer.jpg",
            "live_play_info": {
                "title": "今晚歌回直播",
                "cover": "http://i0.hdslb.com/bfs/live/inner.jpg"
            }
        })
        .to_string();
        let mut rcmd_item = item_json(
            serde_json::json!({
                "type": "MAJOR_TYPE_LIVE_RCMD",
                "live_rcmd": { "content": rcmd_inner }
            }),
            "",
        );
        rcmd_item["modules"]["module_dynamic"]["desc"] = serde_json::Value::Null;
        let rcmd = parse(rcmd_item);
        assert_eq!(rcmd.title, "今晚歌回直播");
        assert_eq!(
            rcmd.media[0].url(),
            "https://i0.hdslb.com/bfs/live/inner.jpg"
        );

        let rcmd_fallback_inner = serde_json::json!({
            "title": "备用直播标题",
            "cover": "//i0.hdslb.com/bfs/live/fallback.jpg"
        })
        .to_string();
        let mut rcmd_fallback_item = item_json(
            serde_json::json!({
                "type": "MAJOR_TYPE_LIVE_RCMD",
                "live_rcmd": { "content": rcmd_fallback_inner }
            }),
            "",
        );
        rcmd_fallback_item["modules"]["module_dynamic"]["desc"] = serde_json::Value::Null;
        let rcmd_fallback = parse(rcmd_fallback_item);
        assert_eq!(rcmd_fallback.title, "备用直播标题");
        assert_eq!(
            rcmd_fallback.media[0].url(),
            "https://i0.hdslb.com/bfs/live/fallback.jpg"
        );

        let mut bad_rcmd = item_json(
            serde_json::json!({
                "type": "MAJOR_TYPE_LIVE_RCMD",
                "live_rcmd": { "content": "{not-json" }
            }),
            "",
        );
        bad_rcmd["modules"]["module_dynamic"]["desc"] = serde_json::Value::Null;
        let bad_parsed = parse(bad_rcmd);
        assert!(bad_parsed.media.is_empty());
        assert!(bad_parsed.title.is_empty());
        assert!(bad_parsed.content.is_empty());

        let mut live_item = item_json(
            serde_json::json!({
                "type": "MAJOR_TYPE_LIVE",
                "live": {
                    "title": "日常闲聊直播间",
                    "cover": "http://i0.hdslb.com/bfs/live/room.jpg"
                }
            }),
            "",
        );
        live_item["modules"]["module_dynamic"]["desc"] = serde_json::Value::Null;
        let live = parse(live_item);
        assert_eq!(live.title, "日常闲聊直播间");
        assert_eq!(
            live.media[0].url(),
            "https://i0.hdslb.com/bfs/live/room.jpg"
        );
    }

    #[test]
    fn from_item_forward_inherits_article_live_rcmd_and_live_photo_orig() {
        let mut forward = item_json(serde_json::Value::Null, "转发看看");
        forward["orig"] = serde_json::json!({
            "id_str": "1246767523595026450",
            "modules": {
                "module_author": { "name": "A-SOUL_Official", "mid": 703007996 },
                "module_dynamic": {
                    "desc": null,
                    "major": {
                        "type": "MAJOR_TYPE_ARTICLE",
                        "article": {
                            "title": "原专栏",
                            "desc": "原专栏正文",
                            "covers": ["http://i0.hdslb.com/bfs/article/orig.jpg"]
                        }
                    }
                }
            }
        });
        let fetched = parse(forward);
        assert_eq!(fetched.media.len(), 1);
        assert_eq!(
            fetched.media[0].url(),
            "https://i0.hdslb.com/bfs/article/orig.jpg"
        );
        assert_eq!(
            fetched.content,
            "转发看看\n//@A-SOUL_Official:\n原专栏\n原专栏正文"
        );
    }
}
