//! Link inspection commands: `/test` (send-only) and `/debug` (parse-only
//! HTML report), plus their admission gate.

use super::{is_bot_admin, reply_to_cmd, supported_sites_list};
use crate::ctx::AppContext;
use crate::handlers::log_key;
use crate::handlers::urls::{PostSend, url_media};
use crate::i18n::Locale;
use std::sync::{Arc, LazyLock};
use teloxide::RequestError;
use teloxide::types::{ChatId, Message};
use x_media::site::CaptionFields;

/// Telegram's plain-text message limit is 4096 chars; the report stays under
/// it even for very large threads (many media lines + a long caption).
const MAX_DEBUG_REPORT_CHARS: usize = 4000;

/// A small admission gate for `/test` and `/debug`, which run directly in
/// dispatcher handlers instead of the URL worker pool.
static COMMAND_FETCH_SLOTS: LazyLock<Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(2)));

async fn acquire_command_fetch_slot() -> tokio::sync::OwnedSemaphorePermit {
    Arc::clone(&COMMAND_FETCH_SLOTS)
        .acquire_owned()
        .await
        .expect("command fetch gate closed")
}

pub(super) async fn handle_test(
    ctx: &AppContext<'_>,
    message: &Message,
    arg: String,
    locale: Locale,
) -> Result<(), RequestError> {
    if !message.chat.is_private() && !is_bot_admin(ctx, message) {
        return reply_to_cmd(
            ctx,
            message,
            crate::tr!(locale, "inspect.test_private_only"),
        )
        .await;
    }
    let url = arg.trim();
    if url.is_empty() {
        return reply_to_cmd(ctx, message, crate::tr!(locale, "inspect.test_usage")).await;
    }
    if x_media::site::cache_key(url).is_none() {
        return reply_to_cmd(
            ctx,
            message,
            crate::tr!(
                locale,
                "inspect.no_site_match",
                sites = supported_sites_list(locale)
            ),
        )
        .await;
    }
    if !crate::handlers::check_user_fetch_limit(
        ctx,
        message.chat.id.0,
        message.id,
        message.from.as_ref().map(|u| u.id.0 as i64),
        locale,
    )
    .await
    {
        return Ok(());
    }
    let _command_fetch = acquire_command_fetch_slot().await;
    let user_id = message.from.as_ref().map(|u| u.id.0 as i64).unwrap_or(-1);
    log::info!(
        "test: sending [key={}] chat={} user={user_id}",
        log_key(url),
        message.chat.id.0
    );
    let user_lang = message
        .from
        .as_ref()
        .and_then(|u| u.language_code.as_deref());
    url_media(
        ctx,
        message.chat.id.0,
        message.id.0 as i64,
        url,
        PostSend::Suppressed,
        user_lang,
    )
    .await;
    drop(_command_fetch);
    Ok(())
}

pub(super) async fn handle_debug(
    ctx: &AppContext<'_>,
    message: &Message,
    arg: String,
    locale: Locale,
) -> Result<(), RequestError> {
    let url = arg.trim();
    if url.is_empty() {
        return reply_to_cmd(ctx, message, crate::tr!(locale, "inspect.debug_usage")).await;
    }
    if !crate::handlers::check_user_fetch_limit(
        ctx,
        message.chat.id.0,
        message.id,
        message.from.as_ref().map(|u| u.id.0 as i64),
        locale,
    )
    .await
    {
        return Ok(());
    }
    let _command_fetch = acquire_command_fetch_slot().await;
    let user_id = message.from.as_ref().map(|u| u.id.0 as i64).unwrap_or(-1);
    let key = log_key(url);
    log::info!(
        "debug: parsing [key={key}] chat={} user={user_id}",
        message.chat.id.0
    );
    match x_media::site::fetch(url).await {
        Ok(None) => {
            reply_to_cmd(
                ctx,
                message,
                crate::tr!(
                    locale,
                    "inspect.no_site_match",
                    sites = supported_sites_list(locale)
                ),
            )
            .await?;
        }
        Err(e) => {
            log::warn!(
                "debug: fetch failed for [key={key}] chat={}: {}",
                message.chat.id.0,
                crate::handlers::log_escape(&e.to_string())
            );
            reply_to_cmd(
                ctx,
                message,
                crate::tr!(locale, "inspect.fetch_failed", error = e),
            )
            .await?;
        }
        Ok(Some(fetched)) => {
            let format = ctx
                .chat_store
                .get(message.chat.id.0)
                .await
                .format_for(fetched.site_id);
            let caption = preview_caption(
                &format,
                &fetched.caption,
                &fetched.source_url,
                fetched.render_fields(),
                ctx.config.caption_quote_text_chars,
            );
            let report = debug_report(&DebugReportInput {
                url,
                site_id: fetched.site_id,
                source_url: &fetched.source_url,
                title: &fetched.title,
                content: &fetched.content,
                render: fetched.render_fields(),
                sensitive: fetched.sensitive,
                caption: &caption,
                media: &fetched.media,
            });
            ctx.sender
                .send_html_message(ChatId(message.chat.id.0), report, Some(message.id))
                .await?;
        }
    }
    Ok(())
}

/// The caption a link would actually send for this chat: the per-site format
/// override (empty = the site's built-in caption) and, on a long post, the
/// same text quoting the send paths apply. `/debug` shows this so the preview
/// cannot drift from what the send paths produce.
fn preview_caption(
    format: &str,
    built_in: &str,
    url: &str,
    fields: Option<CaptionFields<'_>>,
    quote_chars: usize,
) -> String {
    let caption = match fields {
        Some(fields) => x_media::site::caption_from_fields(format, built_in, url, fields),
        None => x_media::site::truncate_caption(built_in),
    };
    let text = fields
        .map(|f| x_media::site::compose_text(f.title, f.content))
        .unwrap_or_default();
    crate::send::quote_long_caption(&caption, &text, quote_chars).into_owned()
}

struct DebugReportInput<'a> {
    url: &'a str,
    site_id: &'a str,
    source_url: &'a str,
    title: &'a str,
    content: &'a str,
    render: Option<CaptionFields<'a>>,
    sensitive: bool,
    caption: &'a str,
    media: &'a [x_media::media::Media],
}

/// Builds the HTML report for the `/debug` command: what the parser produced
/// for a link (site, canonical URL, title/author/tags, caption and the media
/// list) — no media is sent and nothing is cached or forwarded.
fn debug_report(input: &DebugReportInput<'_>) -> String {
    let mut lines = vec![
        format!("Parse result for {}", html_escape::encode_text(input.url)),
        format!("site: {}", input.site_id),
        format!(
            "key: {}",
            html_escape::encode_text(
                &x_media::site::cache_key(input.url).unwrap_or_else(|| "<unsupported>".to_string())
            )
        ),
        format!("source_url: {}", html_escape::encode_text(input.source_url)),
        format!("title: {}", html_escape::encode_text(input.title)),
        format!("content: {}", html_escape::encode_text(input.content)),
    ];
    if let Some(fields) = input.render {
        lines.push(format!("author: {}", fields.author));
        lines.push(format!(
            "author_url: {}",
            html_escape::encode_text(fields.author_url)
        ));
        lines.push(format!("tags: {}", fields.tags));
    }
    lines.push(format!("sensitive: {}", input.sensitive));
    let caption = if input.caption.contains("<blockquote") {
        x_media::site::truncate_html(input.caption, x_media::site::MAX_CAPTION_CHARS + 128)
    } else {
        format!(
            "<blockquote>{}</blockquote>",
            x_media::site::truncate_caption(input.caption)
        )
    };
    lines.push(format!("caption: {caption}"));
    lines.push(format!("media ({}):", input.media.len()));
    for (i, item) in input.media.iter().enumerate() {
        let kind = match item {
            x_media::media::Media::Illustration { .. } => "image",
            x_media::media::Media::Video { .. } => "video",
            x_media::media::Media::Animated { .. } => "gif",
        };
        lines.push(format!(
            "  {}. {kind}: {}",
            i + 1,
            html_escape::encode_text(item.url())
        ));
    }
    let out = lines.join("\n");
    x_media::site::truncate_html(&out, MAX_DEBUG_REPORT_CHARS)
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::{group_message, message_from};
    use super::super::{Command, execute_command};
    use super::{DebugReportInput, MAX_DEBUG_REPORT_CHARS, debug_report, preview_caption};
    use crate::ctx::test_support::{TestStores, api_error};
    use crate::media_sender::test_support::{MockSender, Outcome};
    use teloxide::Bot;
    use x_media::media::Media;
    use x_media::site::CaptionFields;

    #[tokio::test]
    async fn debug_replies_without_sending_media() {
        let sender = MockSender::scripted(vec![Outcome::MessageOk], || api_error("boom"));
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let bot = Bot::new("42:TEST");
        let message = message_from(5, "/debug https://example.com/x");

        execute_command(
            &ctx,
            &bot,
            &message,
            Command::Debug("https://example.com/x".into()),
        )
        .await
        .unwrap();

        assert_eq!(sender.calls(), vec!["send_message"]);
        assert!(
            sender.messages()[0].contains("No enabled site matches this link"),
            "{:?}",
            sender.messages()
        );
    }

    #[test]
    fn debug_report_renders_fields_and_media() {
        let media = vec![
            Media::Illustration {
                source: x_media::media::MediaSource::remote("https://cdn.example/1.jpg"),
                thumbnail_url: None,
                fallback_url: None,
            },
            Media::Video {
                source: x_media::media::MediaSource::remote("https://cdn.example/2.mp4"),
                thumbnail_url: Some("https://cdn.example/2.jpg".into()),
                fallback_url: None,
            },
        ];
        let report = debug_report(&DebugReportInput {
            url: "https://x.com/u/status/1",
            site_id: "twitter",
            source_url: "https://x.com/u/status/1",
            title: "My title",
            content: "My content",
            render: Some(CaptionFields {
                author: "Author",
                author_url: "https://x.com/u",
                title: "My title",
                content: "My content",
                tags: "tag1 tag2",
            }),
            sensitive: false,
            caption: "<a href=\"https://x.com/u\">Author</a> · My title",
            media: &media,
        });
        assert!(report.contains("site: twitter"), "{report}");
        assert!(report.contains("key: twitter:1"), "{report}");
        assert!(report.contains("content: My content"), "{report}");
        assert!(report.contains("author_url: https://x.com/u"), "{report}");
        assert!(report.contains("sensitive: false"), "{report}");
        assert!(report.contains("media (2):"), "{report}");
        assert!(
            report.contains("1. image: https://cdn.example/1.jpg"),
            "{report}"
        );
        assert!(
            report.contains("2. video: https://cdn.example/2.mp4"),
            "{report}"
        );
    }

    #[test]
    fn debug_report_without_render_data_has_no_author_line() {
        let report = debug_report(&DebugReportInput {
            url: "u",
            site_id: "pixiv",
            source_url: "s",
            title: "t",
            content: "c",
            render: None,
            sensitive: true,
            caption: "p",
            media: &[],
        });
        assert!(!report.contains("author:"), "{report}");
    }

    #[test]
    fn debug_report_wraps_caption_in_blockquote() {
        let report = debug_report(&DebugReportInput {
            url: "https://x.com/u/status/1",
            site_id: "twitter",
            source_url: "https://x.com/u/status/1",
            title: "A & B <C>",
            content: "body & <more>",
            render: Some(CaptionFields {
                author: "A &amp; B",
                author_url: "https://x.com/u",
                title: "A &amp; B &lt;C&gt;",
                content: "body &amp; &lt;more&gt;",
                tags: "#a &amp; #b",
            }),
            sensitive: false,
            caption: "<a href=\"https://x.com/u\">A &amp; B</a>: C &lt;D&gt; &amp; E",
            media: &[],
        });
        assert!(report.contains("title: A &amp; B &lt;C&gt;"), "{report}");
        assert!(
            report.contains("source_url: https://x.com/u/status/1"),
            "{report}"
        );
        assert!(report.contains("author: A &amp; B"), "{report}");
        assert!(report.contains("tags: #a &amp; #b"), "{report}");
        assert!(
            report.contains(
                "caption: <blockquote><a href=\"https://x.com/u\">A &amp; B</a>: C &lt;D&gt; &amp; E</blockquote>"
            ),
            "{report}"
        );
    }

    #[test]
    fn debug_report_does_not_nest_a_quoted_caption() {
        let quoted = "intro <blockquote expandable>long text</blockquote>";
        let report = debug_report(&DebugReportInput {
            url: "https://x.com/u/status/1",
            site_id: "twitter",
            source_url: "https://x.com/u/status/1",
            title: "t",
            content: "c",
            render: None,
            sensitive: false,
            caption: quoted,
            media: &[],
        });
        assert!(
            report.contains(&format!("caption: {quoted}")),
            "the quoted caption must be shown as-is: {report}"
        );
        assert_eq!(
            report.matches("<blockquote").count(),
            1,
            "no outer wrapper may be added: {report}"
        );
    }

    #[test]
    fn debug_report_is_capped() {
        let media: Vec<Media> = (0..200)
            .map(|i| Media::Illustration {
                source: x_media::media::MediaSource::remote(format!("https://cdn.example/{i}.jpg")),
                thumbnail_url: None,
                fallback_url: None,
            })
            .collect();
        let report = debug_report(&DebugReportInput {
            url: "u",
            site_id: "twitter",
            source_url: "s",
            title: "t",
            content: "c",
            render: None,
            sensitive: false,
            caption: "p",
            media: &media,
        });
        assert!(report.chars().count() <= MAX_DEBUG_REPORT_CHARS, "{report}");
        assert!(report.ends_with('…'), "{report}");
    }

    #[test]
    fn debug_report_preserves_balanced_html_under_truncation() {
        let quoted = format!("<blockquote expandable>{}</blockquote>", "a".repeat(1020));
        let report = debug_report(&DebugReportInput {
            url: "u",
            site_id: "twitter",
            source_url: "s",
            title: "t",
            content: "c",
            render: None,
            sensitive: false,
            caption: &quoted,
            media: &[],
        });
        assert_eq!(
            report.matches("<blockquote").count(),
            report.matches("</blockquote>").count(),
            "quoted caption lost its closing blockquote: {report}"
        );

        let long_content = "界".repeat(3500);
        let caption = format!(
            "<a href=\"https://x.com/u\">Author</a>: {}",
            "a".repeat(600)
        );
        let report = debug_report(&DebugReportInput {
            url: "https://x.com/u/status/1",
            site_id: "twitter",
            source_url: "https://x.com/u/status/1",
            title: "",
            content: &long_content,
            render: None,
            sensitive: false,
            caption: &caption,
            media: &[],
        });
        assert!(
            report.encode_utf16().count() <= MAX_DEBUG_REPORT_CHARS,
            "utf16 len: {}",
            report.encode_utf16().count()
        );
        assert_eq!(
            report.matches("<blockquote>").count(),
            report.matches("</blockquote>").count(),
            "truncated report lost closing blockquote: {report}"
        );
    }

    #[test]
    fn preview_caption_applies_the_chat_format_and_the_long_post_quote() {
        let fields = Some(CaptionFields {
            author: "Author",
            author_url: "https://x.com/u",
            title: "Pinned title",
            content: "Pinned body",
            tags: "#tag",
        });

        assert_eq!(
            preview_caption(
                "",
                "built-in caption",
                "https://x.com/u/status/1",
                fields,
                200
            ),
            "built-in caption"
        );

        let formatted = preview_caption(
            "{author} · {title}",
            "built-in caption",
            "https://x.com/u/status/1",
            fields,
            200,
        );
        assert_eq!(formatted, "Author · Pinned title");

        assert_eq!(
            preview_caption(
                "{url} {title}",
                "built-in",
                "https://x.com/u/status/1",
                fields,
                200
            ),
            "https://x.com/u/status/1 Pinned title"
        );

        let long = "正".repeat(300);
        let fields = Some(CaptionFields {
            author: "Author",
            author_url: "https://x.com/u",
            title: "",
            content: long.as_str(),
            tags: "",
        });
        let quoted = preview_caption(
            "",
            "https://x.com/u/status/1\n<a href=\"https://x.com/u\">Author</a>: 正…",
            "https://x.com/u/status/1",
            fields,
            200,
        );
        assert!(quoted.contains("<blockquote expandable>"), "{quoted}");

        assert_eq!(
            preview_caption("", "built-in", "https://x.com/u/status/1", None, 200),
            "built-in"
        );
    }

    #[tokio::test]
    async fn test_command_refuses_non_admin_in_group() {
        let sender = MockSender::scripted(vec![Outcome::MessageOk, Outcome::MessageOk], || {
            api_error("boom")
        });
        let mut stores = TestStores::new();
        stores.config_mut().admin_ids = vec![5];
        let ctx = stores.ctx(&sender);
        let bot = Bot::new("42:TEST");

        let outsider = group_message(-100, Some(9), "/test https://x.com/u/status/1");
        execute_command(
            &ctx,
            &bot,
            &outsider,
            Command::Test("https://x.com/u/status/1".into()),
        )
        .await
        .unwrap();
        assert_eq!(sender.messages(), vec!["Use /test in a private chat."]);

        let admin = group_message(-100, Some(5), "/test");
        execute_command(&ctx, &bot, &admin, Command::Test(String::new()))
            .await
            .unwrap();
        assert_eq!(
            sender.messages(),
            vec![
                "Use /test in a private chat.".to_string(),
                "Usage: /test <post url>".to_string(),
            ]
        );
    }
}
