//! Admin-only commands: `/bot_dict`, `/status`, `/recheck_pixiv`, and
//! `/clear_cache`.

use super::{MAX_SETTINGS_CHARS, cap_text, reply_to_cmd, require_admin, supported_sites_list};
use crate::ctx::AppContext;
use crate::i18n::Locale;
use teloxide::RequestError;
use teloxide::types::Message;

/// Cap for the `/bot_dict` debug dump: the state is echoed as one plain-text
/// message, so it must stay under Telegram's 4096-char limit.
const MAX_DEBUG_DUMP_CHARS: usize = 3500;

pub(super) async fn handle_bot_dict(
    ctx: &AppContext<'_>,
    message: &Message,
    locale: Locale,
) -> Result<(), RequestError> {
    if require_admin(ctx, message, locale).await?.is_none() {
        return Ok(());
    }
    let (chat_data, edit_messages) = ctx.chat_store.debug_snapshot(message.chat.id.0).await;
    let text = if edit_messages.is_empty() {
        cap_text(format!("{chat_data:?}"), MAX_DEBUG_DUMP_CHARS)
    } else {
        cap_text(
            format!("{chat_data:?}\nedit_messages: {edit_messages:?}"),
            MAX_DEBUG_DUMP_CHARS,
        )
    };
    reply_to_cmd(ctx, message, text).await
}

pub(super) async fn handle_status(
    ctx: &AppContext<'_>,
    message: &Message,
    locale: Locale,
) -> Result<(), RequestError> {
    if require_admin(ctx, message, locale).await?.is_none() {
        return Ok(());
    }
    let text = build_status_report(ctx).await;
    reply_to_cmd(ctx, message, text).await
}

pub(super) async fn handle_recheck_pixiv(
    ctx: &AppContext<'_>,
    message: &Message,
    locale: Locale,
) -> Result<(), RequestError> {
    let Some(sender_id) = require_admin(ctx, message, locale).await? else {
        return Ok(());
    };
    let text = match x_media::site::recheck_pixiv().await {
        Ok(()) => {
            log::info!("pixiv re-enabled by admin {sender_id}");
            crate::tr!(locale, "admin.pixiv_enabled")
        }
        Err(e) => {
            log::warn!("pixiv recheck failed (requested by {sender_id}): {e}");
            crate::tr!(locale, "admin.pixiv_failed", error = e)
        }
    };
    reply_to_cmd(ctx, message, text).await
}

pub(super) async fn handle_clear_cache(
    ctx: &AppContext<'_>,
    message: &Message,
    arg: String,
    locale: Locale,
) -> Result<(), RequestError> {
    let Some(sender_id) = require_admin(ctx, message, locale).await? else {
        return Ok(());
    };
    let arg = arg.trim();
    if arg.is_empty() {
        let removed = ctx.link_cache.clear(None).await;
        log::info!("cache cleared by {sender_id}: {removed} entries");
        let text = if removed == 1 {
            crate::tr!(locale, "admin.cache_cleared_one", count = removed)
        } else {
            crate::tr!(locale, "admin.cache_cleared_other", count = removed)
        };
        return reply_to_cmd(ctx, message, text).await;
    }
    let Some(key) = x_media::site::cache_key(arg) else {
        return reply_to_cmd(
            ctx,
            message,
            crate::tr!(
                locale,
                "admin.unrecognized_link",
                sites = supported_sites_list(locale)
            ),
        )
        .await;
    };
    let removed = ctx.link_cache.clear(Some(&key)).await;
    log::info!("cache entry cleared by user={sender_id}: [key={key}] ({removed} rows)");
    let text = if removed == 1 {
        crate::tr!(
            locale,
            "admin.cache_entry_cleared_one",
            url = arg,
            count = removed
        )
    } else {
        crate::tr!(
            locale,
            "admin.cache_entry_cleared_other",
            url = arg,
            count = removed
        )
    };
    reply_to_cmd(ctx, message, text).await
}

async fn build_status_report(ctx: &AppContext<'_>) -> String {
    let snap = ctx.db.status_snapshot().await;
    let db_ok = snap.ok;
    let queue_state = crate::queue_state_label();
    let (pending, in_progress, done) = (snap.pending, snap.in_progress, snap.done);
    let (workers_running, workers_queued) = crate::handlers::url_worker_status();
    let cache_entries = snap.cache_entries;
    let (chat_cache, chat_locks) = ctx.chat_store.cache_stats();
    let live_edits = snap.live_edits;
    let (chat_buckets, user_buckets) = crate::rate_limit::bucket_counts();
    let inline_states = crate::handlers::inline_state_count();
    let sites = x_media::site::site_status_labels();
    let tel = crate::telemetry::snapshot();

    let mut lines = vec![
        format!("Uptime: {}s", tel.uptime_secs),
        format!("DB: {}", if db_ok { "ok" } else { "error" }),
        format!("Queue ({queue_state}): pending={pending}, in_progress={in_progress}, done={done}"),
        format!(
            "URL workers: {}, queued={workers_queued}",
            if workers_running {
                "running"
            } else {
                "stopped"
            }
        ),
    ];

    let site_summary: Vec<String> = sites
        .into_iter()
        .map(|(id, label)| format!("{id}({label})"))
        .collect();
    lines.push(format!("Sites: {}", site_summary.join(", ")));
    lines.push(format!(
        "Caches: links={cache_entries}, chats={chat_cache}, locks={chat_locks}, edits={live_edits}, inline={inline_states}"
    ));
    lines.push(format!(
        "Rate limiters: chat={chat_buckets}, user_fetch={user_buckets}"
    ));
    lines.push(format!(
        "Errors: fetch={}, send={}",
        tel.fetch_errors, tel.send_errors
    ));
    if !tel.recent.is_empty() {
        lines.push("Recent errors:".to_string());
        for err in tel.recent.iter().rev().take(5) {
            lines.push(format!(
                "  [{}] {}: {}",
                err.timestamp, err.component, err.detail
            ));
        }
    }
    cap_text(lines.join("\n"), MAX_SETTINGS_CHARS)
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::message_from;
    use super::super::{Command, execute_command};
    use crate::ctx::test_support::{TestStores, api_error, cached_photo};
    use crate::media_sender::test_support::{MockSender, Outcome};
    use std::time::Duration;
    use teloxide::Bot;

    #[tokio::test]
    async fn the_admin_only_commands_refuse_a_non_admin() {
        let sender = MockSender::scripted(vec![Outcome::MessageOk], || api_error("boom"));
        let mut stores = TestStores::new();
        stores.config_mut().admin_ids = vec![5];
        stores.link_cache().put("twitter:1", &cached_photo()).await;
        let ctx = stores.ctx(&sender);
        let bot = Bot::new("42:TEST");
        let outsider = message_from(9, "/clear_cache");

        for command in [
            Command::BotDict,
            Command::ClearCache(String::new()),
            Command::ClearCache("https://x.com/u/status/1".into()),
        ] {
            execute_command(&ctx, &bot, &outsider, command)
                .await
                .unwrap();
        }
        assert_eq!(
            sender.messages(),
            vec!["Admin only."; 3],
            "every admin-only command answers the refusal"
        );
        assert!(
            stores
                .link_cache()
                .get("twitter:1", Duration::from_secs(60))
                .await
                .is_some(),
            "a refusal must not clear the cache"
        );

        let admin = message_from(5, "/clear_cache");
        execute_command(
            &ctx,
            &bot,
            &admin,
            Command::ClearCache("https://x.com/u/status/1".into()),
        )
        .await
        .unwrap();
        assert!(
            stores
                .link_cache()
                .get("twitter:1", Duration::from_secs(60))
                .await
                .is_none(),
            "the admin's /clear_cache must clear the entry"
        );
    }

    #[tokio::test]
    async fn bot_dict_sends_unescaped_plain_text_for_admin() {
        let sender = MockSender::scripted(vec![Outcome::MessageOk], || api_error("boom"));
        let mut stores = TestStores::new();
        stores.config_mut().admin_ids = vec![5];
        stores
            .chat_store()
            .update(1, |data| {
                data.template.insert("t".into(), "pre & \"[]\"".into());
            })
            .await
            .unwrap();
        let ctx = stores.ctx(&sender);
        let bot = Bot::new("42:TEST");
        let admin = message_from(5, "/bot_dict");

        execute_command(&ctx, &bot, &admin, Command::BotDict)
            .await
            .unwrap();

        let sent = &sender.messages()[0];
        assert!(sent.contains("ChatData"), "{sent}");
        assert!(
            !sent.contains("&quot;") && !sent.contains("&amp;"),
            "plain-text reply must not HTML-escape debug output: {sent}"
        );
    }

    #[tokio::test]
    async fn status_and_recheck_pixiv_are_admin_only_and_report_state() {
        let mut stores = TestStores::new();
        stores.config_mut().admin_ids = vec![42];
        let bot = Bot::new("0:unused");

        let non_admin = message_from(1, "/status");
        let sender = MockSender::scripted(vec![Outcome::MessageOk], || api_error("boom"));
        let ctx = stores.ctx(&sender);
        execute_command(&ctx, &bot, &non_admin, Command::Status)
            .await
            .unwrap();
        execute_command(&ctx, &bot, &non_admin, Command::RecheckPixiv)
            .await
            .unwrap();
        assert_eq!(sender.messages(), vec!["Admin only.", "Admin only."]);

        let admin = message_from(42, "/status");
        let admin_sender = MockSender::scripted(vec![Outcome::MessageOk], || api_error("boom"));
        let admin_ctx = stores.ctx(&admin_sender);
        execute_command(&admin_ctx, &bot, &admin, Command::Status)
            .await
            .unwrap();
        let report = &admin_sender.messages()[0];
        assert!(report.contains("DB: ok"), "{report}");
        assert!(report.contains("Queue ("), "{report}");
        assert!(report.contains("Sites:"), "{report}");
        assert!(report.contains("Errors:"), "{report}");
    }
}
