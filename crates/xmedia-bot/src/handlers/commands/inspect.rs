//! Link inspection commands: `/test` (send-only) and `/debug` (parse-only
//! HTML report), plus their admission gate.

use super::{is_bot_admin, reply_to_cmd, supported_sites_list};
use crate::ctx::AppContext;
use crate::handlers::page_select::{PagePlan, resolve_page_plan, split_url_and_selection};
use crate::handlers::urls::{PostSend, url_media_with_cache};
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
    let (url, pages) = split_url_and_selection(&arg);
    if url.is_empty() {
        return reply_to_cmd(ctx, message, crate::tr!(locale, "inspect.test_usage")).await;
    }
    let Some(key) = x_media::site::cache_key(url) else {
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
    };
    let cached = ctx.link_cache.get(&key, ctx.config.link_cache_ttl).await;
    if cached.is_none()
        && !crate::handlers::check_user_fetch_limit(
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
        "test: sending [key={key}] chat={} user={user_id}",
        message.chat.id.0
    );
    let user_lang = message
        .from
        .as_ref()
        .and_then(|u| u.language_code.as_deref());
    url_media_with_cache(
        ctx,
        message.chat.id.0,
        message.id.0 as i64,
        url,
        Some(key),
        cached,
        pages.as_ref(),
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
    let is_admin = is_bot_admin(ctx, message);
    if !message.chat.is_private() && !is_admin {
        return reply_to_cmd(ctx, message, crate::tr!(locale, "hints.group_link_only")).await;
    }
    let (url, pages) = split_url_and_selection(&arg);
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
    let cache_key = x_media::site::cache_key(url);
    let key = cache_key.as_deref().unwrap_or("<unsupported>");
    log::info!(
        "debug: parsing [key={key}] chat={} user={user_id}",
        message.chat.id.0
    );
    let outcome = ctx.singleflight.fetch(url, cache_key.as_deref()).await;
    match &*outcome {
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
            let err_text = e.to_string();
            let site = cache_key
                .as_deref()
                .and_then(|k| k.split(':').next())
                .unwrap_or("unknown");
            ctx.telemetry.record_fetch_error(site, &err_text);
            log::warn!(
                "debug: fetch failed for [key={key}] chat={}: {}",
                message.chat.id.0,
                crate::handlers::log_escape(&err_text)
            );
            reply_to_cmd(ctx, message, debug_error_reply(locale, e, is_admin)).await?;
        }
        Ok(Some(fetched)) => {
            let chat_data = ctx.chat_store.get(message.chat.id.0).await;
            let format = chat_data.format_for(fetched.site_id);
            let caption = crate::send::render_fetched_caption(
                fetched,
                &format,
                ctx.config.caption_quote_text_chars,
            );
            let selected_media: Vec<x_media::media::Media>;
            let media_slice: &[x_media::media::Media] =
                match resolve_page_plan(fetched.media.len(), pages.as_ref(), chat_data.max_pages) {
                    PagePlan::All => &fetched.media,
                    PagePlan::OutOfRange { total } => {
                        return reply_to_cmd(
                            ctx,
                            message,
                            crate::tr!(locale, "pages.out_of_range", total = total),
                        )
                        .await;
                    }
                    PagePlan::Subset { indices, .. } => {
                        selected_media =
                            indices.iter().map(|&i| fetched.media[i].clone()).collect();
                        &selected_media
                    }
                };
            let report = debug_report(&DebugReportInput {
                url,
                site_id: fetched.site_id,
                source_url: &fetched.source_url,
                fields: fetched.fields(),
                sensitive: fetched.sensitive,
                caption: &caption,
                media: media_slice,
            });
            ctx.sender
                .send_html_message(ChatId(message.chat.id.0), report, Some(message.id))
                .await?;
        }
    }
    Ok(())
}

fn site_title(site: &str) -> String {
    if site == "yandere" {
        return "Yande.re".to_string();
    }
    let mut chars = site.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Formats a `/debug` fetch failure: bot admins see the raw [`FetchError`]
/// diagnostic, while non-admins receive the same sanitized user-facing error
/// text as the URL pipeline so internal HTTP, proxy, ffmpeg, or filesystem
/// details are never disclosed.
fn debug_error_reply(locale: Locale, err: &x_media::site::FetchError, is_admin: bool) -> String {
    if is_admin {
        return crate::tr!(locale, "inspect.fetch_failed", error = err);
    }
    use x_media::site::FetchError;
    match err {
        FetchError::NotFound => crate::tr!(locale, "fetch_error.not_found"),
        FetchError::Sensitive => crate::tr!(locale, "fetch_error.sensitive"),
        FetchError::Restricted { site } => {
            crate::tr!(locale, "fetch_error.restricted", site = site_title(site))
        }
        FetchError::Blocked => crate::tr!(locale, "fetch_error.blocked"),
        FetchError::Disabled { site } => {
            crate::tr!(locale, "fetch_error.disabled", site = site_title(site))
        }
        FetchError::RateLimited { .. }
        | FetchError::RiskControl { .. }
        | FetchError::Transient(_)
        | FetchError::Http(_) => crate::tr!(locale, "fetch_error.unavailable"),
        FetchError::MediaPrep(_) => crate::tr!(locale, "fetch_error.media_prep"),
        _ => crate::tr!(locale, "fetch_error.generic"),
    }
}

struct DebugReportInput<'a> {
    url: &'a str,
    site_id: &'a str,
    source_url: &'a str,
    fields: CaptionFields<'a>,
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
        format!("title: {}", html_escape::encode_text(input.fields.title)),
        format!(
            "content: {}",
            html_escape::encode_text(input.fields.content)
        ),
        format!("author: {}", html_escape::encode_text(input.fields.author)),
        format!(
            "author_url: {}",
            html_escape::encode_text(input.fields.author_url)
        ),
        format!("tags: {}", html_escape::encode_text(input.fields.tags)),
    ];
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
        let display_source = match item.source() {
            x_media::media::MediaSource::Remote(url) => html_escape::encode_text(url).into_owned(),
            x_media::media::MediaSource::Local { .. } => {
                html_escape::encode_text("<local temp media>").into_owned()
            }
        };
        lines.push(format!("  {}. {kind}: {display_source}", i + 1));
    }
    let out = lines.join("\n");
    x_media::site::truncate_html(&out, MAX_DEBUG_REPORT_CHARS)
}

#[cfg(test)]
mod tests {
    use super::super::{Command, execute_command};
    use super::{DebugReportInput, MAX_DEBUG_REPORT_CHARS, debug_report};
    use crate::ctx::test_support::{TestStores, group_message, message_from};
    use crate::media_sender::test_support::{MockSender, Outcome};
    use x_media::media::Media;
    use x_media::site::CaptionFields;

    fn sample_report_input<'a>(caption: &'a str, media: &'a [Media]) -> DebugReportInput<'a> {
        DebugReportInput {
            url: "https://x.com/u/status/1",
            site_id: "twitter",
            source_url: "https://x.com/u/status/1",
            fields: CaptionFields {
                author: "",
                author_url: "",
                title: "t",
                content: "c",
                tags: "",
            },
            sensitive: false,
            caption,
            media,
        }
    }

    #[tokio::test]
    async fn debug_replies_without_sending_media() {
        let sender = MockSender::ok(vec![Outcome::MessageOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let message = message_from(5, "/debug https://example.com/x");

        execute_command(
            &ctx,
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
            fields: CaptionFields {
                author: "Author",
                author_url: "https://x.com/u",
                title: "My title",
                content: "My content",
                tags: "tag1 tag2",
            },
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
    fn debug_report_wraps_caption_in_blockquote() {
        let report = debug_report(&DebugReportInput {
            url: "https://x.com/u/status/1",
            site_id: "twitter",
            source_url: "https://x.com/u/status/1",
            fields: CaptionFields {
                author: "A & B",
                author_url: "https://x.com/u",
                title: "A & B <C>",
                content: "body & <more>",
                tags: "#a & #b",
            },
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
        let report = debug_report(&sample_report_input(quoted, &[]));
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
        let report = debug_report(&sample_report_input("p", &media));
        assert!(report.chars().count() <= MAX_DEBUG_REPORT_CHARS, "{report}");
        assert!(report.ends_with('…'), "{report}");
    }

    #[test]
    fn debug_report_preserves_balanced_html_under_truncation() {
        let quoted = format!("<blockquote expandable>{}</blockquote>", "a".repeat(1020));
        let report = debug_report(&sample_report_input(&quoted, &[]));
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
        let mut input = sample_report_input(&caption, &[]);
        input.fields.title = "";
        input.fields.content = &long_content;
        let report = debug_report(&input);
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

    #[tokio::test]
    async fn test_command_refuses_non_admin_in_group() {
        let sender = MockSender::ok(vec![Outcome::MessageOk, Outcome::MessageOk]);
        let mut stores = TestStores::new();
        stores.config_mut().admin_ids = vec![5];
        let ctx = stores.ctx(&sender);

        let outsider = group_message(-100, Some(9), "/test https://x.com/u/status/1");
        execute_command(
            &ctx,
            &outsider,
            Command::Test("https://x.com/u/status/1".into()),
        )
        .await
        .unwrap();
        assert_eq!(sender.messages(), vec!["Use /test in a private chat."]);

        let admin = group_message(-100, Some(5), "/test");
        execute_command(&ctx, &admin, Command::Test(String::new()))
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

    #[tokio::test]
    async fn test_and_debug_cover_usage_unrecognized_cache_bypass_and_rate_limit() {
        use crate::ctx::test_support::cached_photo;

        let sender = MockSender::ok(vec![
            Outcome::MessageOk,
            Outcome::MessageOk,
            Outcome::GroupOk,
            Outcome::MessageOk,
            Outcome::MessageOk,
        ]);
        let stores = TestStores::new();
        stores
            .chat_store()
            .update(1, |d| {
                d.forward_channel_id = Some(2);
                d.edit_before_forward = true;
            })
            .await
            .unwrap();
        stores.link_cache().put("twitter:1", &cached_photo()).await;
        let ctx = stores.ctx(&sender);
        let msg = message_from(5, "/cmd");

        // 1. /debug empty usage.
        execute_command(&ctx, &msg, Command::Debug(String::new()))
            .await
            .unwrap();
        assert!(sender.messages()[0].contains("Usage: /debug"));

        // 2. /test unrecognized URL.
        execute_command(&ctx, &msg, Command::Test("https://example.com/x".into()))
            .await
            .unwrap();
        assert!(sender.messages()[1].contains("No enabled site"));

        // 3. Exhaust user 5's fetch rate limit: cached /test still succeeds and
        //    suppresses post-send actions (no copy_messages, no edit prompt).
        for _ in 0..10 {
            assert!(ctx.rate_limiters.try_acquire_user_fetch(5).is_none());
        }
        execute_command(&ctx, &msg, Command::Test("https://x.com/u/status/1".into()))
            .await
            .unwrap();
        assert_eq!(
            sender
                .calls()
                .iter()
                .filter(|c| **c == "send_media_group")
                .count(),
            1
        );

        // 4. Uncached /test and /debug for the throttled user reply rate-limited.
        execute_command(&ctx, &msg, Command::Test("https://x.com/u/status/2".into()))
            .await
            .unwrap();
        execute_command(
            &ctx,
            &msg,
            Command::Debug("https://x.com/u/status/2".into()),
        )
        .await
        .unwrap();
        assert!(sender.messages()[2].contains("Too many requests"));
        assert!(sender.messages()[3].contains("Too many requests"));
    }

    #[tokio::test]
    async fn debug_command_refuses_non_admin_in_group() {
        let sender = MockSender::ok(vec![Outcome::MessageOk, Outcome::MessageOk]);
        let mut stores = TestStores::new();
        stores.config_mut().admin_ids = vec![5];
        let ctx = stores.ctx(&sender);

        let outsider = group_message(-100, Some(9), "/debug https://x.com/u/status/1");
        execute_command(
            &ctx,
            &outsider,
            Command::Debug("https://x.com/u/status/1".into()),
        )
        .await
        .unwrap();
        assert!(
            sender.messages()[0].contains("private chat"),
            "{:?}",
            sender.messages()
        );

        let admin = group_message(-100, Some(5), "/debug");
        execute_command(&ctx, &admin, Command::Debug(String::new()))
            .await
            .unwrap();
        assert_eq!(sender.messages()[1], "Usage: /debug <post url>");
    }

    #[test]
    fn debug_report_redacts_local_temp_media_paths() {
        let dir = std::sync::Arc::new(tempfile::tempdir().unwrap());
        let local_path = dir.path().join("ugoira.mp4");
        let media = vec![
            Media::Illustration {
                source: x_media::media::MediaSource::remote("https://cdn.example/1.jpg"),
                thumbnail_url: None,
                fallback_url: None,
            },
            Media::Video {
                source: x_media::media::MediaSource::local(local_path.clone(), dir.clone()),
                thumbnail_url: None,
                fallback_url: None,
            },
        ];
        let report = debug_report(&sample_report_input("cap", &media));
        assert!(
            report.contains("1. image: https://cdn.example/1.jpg"),
            "{report}"
        );
        assert!(
            report.contains("2. video: &lt;local temp media&gt;"),
            "{report}"
        );
        assert!(
            !report.contains(local_path.to_string_lossy().as_ref()),
            "local filesystem path must never appear in debug output: {report}"
        );
        assert!(
            !report.contains(dir.path().to_string_lossy().as_ref()),
            "temp directory path must never appear in debug output: {report}"
        );
    }

    #[test]
    fn debug_error_reply_sanitizes_internal_errors_for_non_admins() {
        use super::debug_error_reply;
        use crate::i18n::Locale;
        use x_media::site::FetchError;

        let internal = FetchError::MediaPrep(
            "ffmpeg failed on /tmp/xmedia-bot-secret/ugoira.mp4 via http://user:pass@127.0.0.1:7890"
                .into(),
        );
        let non_admin = debug_error_reply(Locale::En, &internal, false);
        assert!(!non_admin.contains("/tmp/xmedia-bot-secret"), "{non_admin}");
        assert!(!non_admin.contains("user:pass"), "{non_admin}");
        assert!(non_admin.contains("Could not prepare"), "{non_admin}");

        let admin = debug_error_reply(Locale::En, &internal, true);
        assert!(admin.starts_with("Fetch failed:"), "{admin}");
        assert!(admin.contains("ffmpeg failed"), "{admin}");

        let transient = FetchError::Transient("upstream 502 from internal-node-4".into());
        let non_admin_transient = debug_error_reply(Locale::En, &transient, false);
        assert!(
            !non_admin_transient.contains("internal-node-4"),
            "{non_admin_transient}"
        );
        assert!(
            non_admin_transient.contains("unavailable"),
            "{non_admin_transient}"
        );

        let disabled = FetchError::Disabled { site: "pixiv" };
        assert!(debug_error_reply(Locale::En, &disabled, false).contains("Pixiv"));
    }
}
