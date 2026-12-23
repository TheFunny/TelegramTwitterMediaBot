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
    let (workers_running, workers_queued) = ctx.url_workers.status();
    let cache_entries = snap.cache_entries;
    let (chat_cache, chat_locks) = ctx.chat_store.cache_stats();
    let live_edits = snap.live_edits;
    let (chat_buckets, user_buckets) = ctx.rate_limiters.bucket_counts();
    let inline_states = ctx.inline_debounce.state_count();
    let sites = x_media::site::site_status_labels();
    let tel = ctx.telemetry.snapshot();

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
    use super::super::{Command, execute_command};
    use crate::ctx::test_support::{TestStores, cached_photo, message_from};
    use crate::media_sender::test_support::{MockSender, Outcome};
    use std::time::Duration;

    #[tokio::test]
    async fn the_admin_only_commands_refuse_a_non_admin() {
        let sender = MockSender::ok(vec![Outcome::MessageOk]);
        let mut stores = TestStores::new();
        stores.config_mut().admin_ids = vec![5];
        stores.link_cache().put("twitter:1", &cached_photo()).await;
        let ctx = stores.ctx(&sender);
        let outsider = message_from(9, "/clear_cache");

        for command in [
            Command::BotDict,
            Command::Status,
            Command::RecheckPixiv,
            Command::ClearCache(String::new()),
            Command::ClearCache("https://x.com/u/status/1".into()),
        ] {
            execute_command(&ctx, &outsider, command).await.unwrap();
        }
        assert_eq!(
            sender.messages(),
            vec!["Admin only."; 5],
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
        let sender = MockSender::ok(vec![Outcome::MessageOk]);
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
        let admin = message_from(5, "/bot_dict");

        execute_command(&ctx, &admin, Command::BotDict)
            .await
            .unwrap();

        let sent = &sender.messages()[0];
        assert!(sent.contains("ChatData"), "{sent}");
        assert!(
            !sent.contains("&quot;") && !sent.contains("&amp;"),
            "plain-text reply must not HTML-escape debug output: {sent}"
        );

        // When edit_messages exist and dump exceeds MAX_DEBUG_DUMP_CHARS, it
        // includes edit_messages and truncates cleanly within UTF-16 budget.
        stores
            .chat_store()
            .update_with_edits(1, |data, edits| {
                data.message_format
                    .insert("twitter".into(), "界".repeat(4000));
                edits.insert(
                    99,
                    crate::state::EditMessage {
                        url: "https://x.com/u/status/1".into(),
                        chat_id: 1,
                        forward_message_ids: vec![10],
                        template: String::new(),
                        created_at: crate::db::unix_now(),
                        locale: None,
                        ..crate::state::EditMessage::default()
                    },
                );
            })
            .await
            .unwrap();
        execute_command(&ctx, &admin, Command::BotDict)
            .await
            .unwrap();
        let msgs = sender.messages();
        let truncated = msgs.last().unwrap();
        assert!(
            truncated.encode_utf16().count() <= super::MAX_DEBUG_DUMP_CHARS,
            "utf16={}",
            truncated.encode_utf16().count()
        );
        assert!(truncated.ends_with('…'), "{truncated}");
    }

    #[tokio::test]
    async fn status_reports_subsystem_state_for_admin() {
        let mut stores = TestStores::new();
        stores.config_mut().admin_ids = vec![42];

        let admin = message_from(42, "/status");
        let admin_sender = MockSender::ok(vec![Outcome::MessageOk]);
        let admin_ctx = stores.ctx(&admin_sender);
        execute_command(&admin_ctx, &admin, Command::Status)
            .await
            .unwrap();
        let report = &admin_sender.messages()[0];
        assert!(report.contains("DB: ok"), "{report}");
        assert!(report.contains("Queue ("), "{report}");
        assert!(report.contains("Sites:"), "{report}");
        assert!(report.contains("Errors:"), "{report}");

        // Recent errors show up in /status when telemetry has recorded failures.
        admin_ctx.telemetry.record_fetch_error("twitter", "timeout");
        admin_ctx.telemetry.record_send_error("chat not found");
        execute_command(&admin_ctx, &admin, Command::Status)
            .await
            .unwrap();
        let msgs = admin_sender.messages();
        let with_errors = msgs.last().unwrap();
        assert!(
            with_errors.contains("Errors: fetch=1, send=1"),
            "{with_errors}"
        );
        assert!(with_errors.contains("Recent errors:"), "{with_errors}");
        assert!(
            with_errors.contains("fetch:twitter: timeout"),
            "{with_errors}"
        );

        // When the DB is unreachable, /status reports `DB: error` cleanly.
        let broken_db = crate::db::DbPool::new("/nonexistent/path/cannot_open.db");
        let mut broken_ctx = stores.ctx(&admin_sender);
        broken_ctx.db = &broken_db;
        execute_command(&broken_ctx, &admin, Command::Status)
            .await
            .unwrap();
        let msgs = admin_sender.messages();
        assert!(
            msgs.last().unwrap().contains("DB: error"),
            "{}",
            msgs.last().unwrap()
        );
    }

    #[tokio::test]
    async fn clear_cache_covers_all_singular_plural_unrecognized_and_alias_paths() {
        let sender = MockSender::ok(vec![Outcome::MessageOk]);
        let mut stores = TestStores::new();
        stores.config_mut().admin_ids = vec![5];
        let ctx = stores.ctx(&sender);
        let admin = message_from(5, "/clear_cache");

        // 1. Unrecognized URL is reported cleanly.
        execute_command(
            &ctx,
            &admin,
            Command::ClearCache("https://example.com/nope".into()),
        )
        .await
        .unwrap();
        assert!(sender.messages().last().unwrap().contains("Unrecognized"));

        // 2. Clearing an absent key reports 0 entries cleared.
        execute_command(
            &ctx,
            &admin,
            Command::ClearCache("https://x.com/u/status/99".into()),
        )
        .await
        .unwrap();
        assert!(
            sender.messages().last().unwrap().contains("0 entries"),
            "{:?}",
            sender.messages().last()
        );

        // 3. Clearing all with 1 entry vs multiple entries (including aliases).
        stores.link_cache().put("twitter:1", &cached_photo()).await;
        execute_command(&ctx, &admin, Command::ClearCache(String::new()))
            .await
            .unwrap();
        assert!(sender.messages().last().unwrap().contains("1 "));

        let mut bsky = cached_photo();
        bsky.url = "https://bsky.app/profile/alice.bsky.social/post/3abc".into();
        bsky.alias_keys = vec!["bsky:did:plc:abc/3abc".into()];
        stores
            .link_cache()
            .put_post("bsky:alice.bsky.social/3abc", &bsky)
            .await;
        execute_command(
            &ctx,
            &admin,
            Command::ClearCache("https://bsky.app/profile/did:plc:abc/post/3abc".into()),
        )
        .await
        .unwrap();
        assert!(
            stores
                .link_cache()
                .get("bsky:alice.bsky.social/3abc", Duration::from_secs(60))
                .await
                .is_none()
        );
    }
}
