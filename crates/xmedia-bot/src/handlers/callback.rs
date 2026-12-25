//! Callback query handling: the edit-before-forward prompt's `"forward"` and
//! `"template|<name>"` buttons.
//!
//! [`callback_query_handler`] is the dptree entry; it only pulls the plain
//! values out of the teloxide update and hands them to [`handle_callback`],
//! which holds the button logic and is driven directly by tests.

use crate::ctx::AppContext;
use crate::db::unix_now;
use crate::i18n::{Locale, resolve_locale, resolve_locale_from};
use crate::send::{
    self, CALLBACK_ACTION_ORIGINAL, CALLBACK_ACTION_RESTORE, CALLBACK_ACTION_SILENT,
    CALLBACK_ACTION_SPOILER, CALLBACK_FORWARD, CALLBACK_SKIP, CALLBACK_TARGET_PREFIX,
    CALLBACK_TEMPLATE_PAGE_PREFIX, CALLBACK_TEMPLATE_PREFIX, Task,
};
use crate::state::{ChatData, EditMessage, ForwardTarget, OriginalFileMode};
use teloxide::RequestError;
use teloxide::prelude::*;
use teloxide::types::{CallbackQuery, CallbackQueryId, MessageId};

/// Max wait before sending an interim callback ack on a slow batch forward so
/// Telegram's button spinner never hangs past its callback window.
const CALLBACK_ACK_DEADLINE: std::time::Duration = std::time::Duration::from_secs(4);

enum ClaimResult {
    Missing,
    Expired,
    NoChannel,
    SaveFailed,
    Claimed {
        edit: Box<EditMessage>,
        target: Option<ForwardTarget>,
    },
}

fn resolve_edit_target(data: &ChatData, edit: &EditMessage) -> Option<ForwardTarget> {
    match edit.target_name.as_deref() {
        // Fail closed when the prompt was bound to an explicit target alias
        // that has since been removed: never silently fall back to the default
        // target (which could mis-route an NSFW card into an SFW channel).
        Some(name) => data.get_target(name),
        None => data
            .default_target_name()
            .and_then(|name| data.get_target(&name)),
    }
}

/// Atomically validates and claims an edit-before-forward prompt under the
/// chat's lock so concurrent Confirm/Skip taps and the expiry sweep cannot race.
async fn claim_prompt(
    ctx: &AppContext<'_>,
    chat_id: i64,
    prompt_message_id: i64,
    require_channel: bool,
) -> Result<ClaimResult, ()> {
    let ttl = ctx.config.edit_message_ttl;
    let (outcome, saved) = ctx
        .chat_store
        .update_with_edits(chat_id, |data, edits| {
            let Some(entry) = edits.get(&prompt_message_id) else {
                return ClaimResult::Missing;
            };
            if entry.is_expired(unix_now(), ttl) {
                edits.remove(&prompt_message_id);
                return ClaimResult::Expired;
            }
            let target = resolve_edit_target(data, entry);
            if require_channel && target.is_none() {
                return ClaimResult::NoChannel;
            }
            let edit = edits.remove(&prompt_message_id).expect("checked present");
            ClaimResult::Claimed {
                edit: Box::new(edit),
                target,
            }
        })
        .await?;
    if !saved && matches!(outcome, ClaimResult::Claimed { .. }) {
        return Ok(ClaimResult::SaveFailed);
    }
    Ok(outcome)
}

/// Claims a prompt for Confirm/Skip or answers the callback toast explaining
/// why it cannot proceed.
async fn claim_or_answer(
    ctx: &AppContext<'_>,
    callback_query_id: &CallbackQueryId,
    chat_id: i64,
    prompt_message_id: i64,
    require_channel: bool,
    locale: Locale,
) -> Option<(EditMessage, Option<ForwardTarget>)> {
    let toast = match claim_prompt(ctx, chat_id, prompt_message_id, require_channel).await {
        Ok(ClaimResult::Claimed { edit, target }) => return Some((*edit, target)),
        Ok(ClaimResult::Missing | ClaimResult::Expired) => {
            log::debug!(
                "callback from {chat_id}: no live edit record for prompt {prompt_message_id}"
            );
            crate::tr!(locale, "callback.expired")
        }
        Ok(ClaimResult::NoChannel) => {
            log::debug!(
                "forward callback without a forward channel set chat={chat_id} prompt={prompt_message_id}"
            );
            crate::tr!(locale, "callback.no_channel")
        }
        Ok(ClaimResult::SaveFailed) => crate::tr!(locale, "common.chat_state_save_error"),
        Err(()) => crate::tr!(locale, "common.chat_state_read_error"),
    };
    let _ = ctx
        .sender
        .answer_callback_query(callback_query_id.clone(), Some(toast))
        .await;
    None
}

/// Refreshes the edit-before-forward card's text and inline keyboard in place.
async fn refresh_edit_card(
    ctx: &AppContext<'_>,
    chat_id: i64,
    prompt_message_id: i64,
    chat_data: &ChatData,
    edit: &EditMessage,
    locale: Locale,
) {
    let (text, keyboard) =
        send::render_edit_card(locale, ctx.config.edit_message_ttl, chat_data, edit);
    if let Err(e) = ctx
        .sender
        .edit_message_text(
            ChatId(chat_id),
            MessageId(prompt_message_id as i32),
            text,
            Some(keyboard),
        )
        .await
    {
        let err_text = e.to_string();
        if !err_text
            .to_ascii_lowercase()
            .contains("message is not modified")
        {
            log::debug!(
                "failed to refresh edit card chat={chat_id} prompt={prompt_message_id}: {}",
                super::log_escape(&err_text)
            );
        }
    }
}

pub async fn callback_query_handler(bot: Bot, query: CallbackQuery) -> Result<(), RequestError> {
    handle_callback_query(&AppContext::from_statics(&bot), query).await;
    respond(())
}

/// Body of [`callback_query_handler`] taking `&AppContext` so allowlist checks
/// and malformed-update guards are testable without a concrete `Bot`.
async fn handle_callback_query(ctx: &AppContext<'_>, query: CallbackQuery) {
    let Some(message) = &query.message else {
        return;
    };
    let Some(data) = query.data.clone() else {
        return;
    };
    let user_lang = query.from.language_code.as_deref();
    if !ctx
        .config
        .is_allowed(Some(message.chat().id.0), Some(query.from.id.0 as i64))
    {
        log::debug!(
            "ignoring callback from unauthorized chat={} user={}",
            message.chat().id.0,
            query.from.id.0
        );
        let locale = resolve_locale(ctx, message.chat().id.0, user_lang).await;
        let _ = ctx
            .sender
            .answer_callback_query(query.id, Some(crate::tr!(locale, "common.not_authorized")))
            .await;
        return;
    }
    handle_callback(
        ctx,
        query.id.clone(),
        message.chat().id.0,
        message.id().0 as i64,
        &data,
        user_lang,
    )
    .await;
}

/// Handles one button press on the edit-before-forward prompt.
async fn handle_callback(
    ctx: &AppContext<'_>,
    callback_query_id: CallbackQueryId,
    chat_id: i64,
    prompt_message_id: i64,
    data: &str,
    user_lang: Option<&str>,
) {
    if data == CALLBACK_SKIP {
        let locale = resolve_locale(ctx, chat_id, user_lang).await;
        handle_skip(ctx, callback_query_id, chat_id, prompt_message_id, locale).await;
    } else if data == CALLBACK_FORWARD {
        let locale = resolve_locale(ctx, chat_id, user_lang).await;
        handle_forward(ctx, callback_query_id, chat_id, prompt_message_id, locale).await;
    } else if let Some(name) = data.strip_prefix(CALLBACK_TEMPLATE_PREFIX) {
        handle_template(
            ctx,
            callback_query_id,
            chat_id,
            prompt_message_id,
            name,
            user_lang,
        )
        .await;
    } else if let Some(target_name) = data.strip_prefix(CALLBACK_TARGET_PREFIX) {
        handle_select_target(
            ctx,
            callback_query_id,
            chat_id,
            prompt_message_id,
            target_name,
            user_lang,
        )
        .await;
    } else if let Some(page_str) = data.strip_prefix(CALLBACK_TEMPLATE_PAGE_PREFIX) {
        if let Ok(page) = page_str.parse::<usize>() {
            handle_template_page(
                ctx,
                callback_query_id,
                chat_id,
                prompt_message_id,
                page,
                user_lang,
            )
            .await;
        } else {
            let _ = ctx
                .sender
                .answer_callback_query(callback_query_id, None)
                .await;
        }
    } else if data == CALLBACK_ACTION_RESTORE {
        handle_restore_caption(
            ctx,
            callback_query_id,
            chat_id,
            prompt_message_id,
            user_lang,
        )
        .await;
    } else if data == CALLBACK_ACTION_SPOILER {
        handle_toggle_spoiler(
            ctx,
            callback_query_id,
            chat_id,
            prompt_message_id,
            user_lang,
        )
        .await;
    } else if data == CALLBACK_ACTION_SILENT {
        handle_toggle_silent(
            ctx,
            callback_query_id,
            chat_id,
            prompt_message_id,
            user_lang,
        )
        .await;
    } else if data == CALLBACK_ACTION_ORIGINAL {
        handle_cycle_original(
            ctx,
            callback_query_id,
            chat_id,
            prompt_message_id,
            user_lang,
        )
        .await;
    } else {
        log::debug!("ignoring unknown callback chat={chat_id} prompt={prompt_message_id}");
        let _ = ctx
            .sender
            .answer_callback_query(callback_query_id, None)
            .await;
    }
}

async fn handle_skip(
    ctx: &AppContext<'_>,
    callback_query_id: CallbackQueryId,
    chat_id: i64,
    prompt_message_id: i64,
    locale: Locale,
) {
    let Some((edit, _)) = claim_or_answer(
        ctx,
        &callback_query_id,
        chat_id,
        prompt_message_id,
        false,
        locale,
    )
    .await
    else {
        return;
    };
    let key = super::log_key(&edit.url);
    log::debug!("callback chat={chat_id} prompt={prompt_message_id}: {CALLBACK_SKIP}");
    // Skip works with or without a forward channel: it is the explicit
    // "do not forward this" answer, and the record was already dropped.
    log::info!("edit-before-forward prompt {prompt_message_id} skipped chat={chat_id} [key={key}]");
    let _ = ctx
        .sender
        .delete_message(ChatId(chat_id), MessageId(prompt_message_id as i32))
        .await;
    let _ = ctx
        .sender
        .answer_callback_query(
            callback_query_id,
            Some(crate::tr!(locale, "callback.skipped")),
        )
        .await;
}

struct ForwardOutcome {
    answer: String,
    settled: bool,
    succeeded_cleanly: bool,
}

async fn run_forward_with_early_ack(
    ctx: &AppContext<'_>,
    callback_query_id: &CallbackQueryId,
    forward_task: &Task,
    locale: Locale,
) -> (Result<(), send::SendError>, bool) {
    let mut forward_fut = std::pin::pin!(send::execute_forward_task(ctx, forward_task));
    tokio::select! {
        res = &mut forward_fut => (res, false),
        () = tokio::time::sleep(CALLBACK_ACK_DEADLINE) => {
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id.clone(),
                    Some(crate::tr!(locale, "callback.forwarding")),
                )
                .await;
            (forward_fut.await, true)
        }
    }
}

async fn classify_forward_outcome(
    ctx: &AppContext<'_>,
    result: Result<(), send::SendError>,
    chat_id: i64,
    channel_id: i64,
    key: &str,
    message_count: usize,
    locale: Locale,
) -> ForwardOutcome {
    match result {
        Ok(()) => {
            log::info!(
                "forwarded {message_count} message(s) chat={chat_id} channel={channel_id} [key={key}]"
            );
            ForwardOutcome {
                answer: crate::tr!(locale, "callback.forwarded"),
                settled: true,
                succeeded_cleanly: true,
            }
        }
        Err(send::SendError::Retryable {
            delay_seconds,
            task,
        }) => {
            let queued = send::enqueue_retry(ctx, &task, delay_seconds).await;
            if queued {
                log::warn!(
                    "forward queued for retry in {delay_seconds:.1}s chat={chat_id} channel={channel_id} [key={key}]"
                );
                ForwardOutcome {
                    answer: crate::tr!(locale, "callback.forward_retry_queued"),
                    settled: true,
                    succeeded_cleanly: false,
                }
            } else {
                log::error!(
                    "forward retry could not be queued chat={chat_id} channel={channel_id} [key={key}]"
                );
                ForwardOutcome {
                    answer: crate::tr!(locale, "callback.forward_retry_failed"),
                    settled: true,
                    succeeded_cleanly: false,
                }
            }
        }
        Err(send::SendError::Permanent { message, task }) => {
            log::error!(
                "forward failed permanently chat={chat_id} channel={channel_id} [key={key}]: {}",
                super::log_escape(&message)
            );
            let partial = task.has_partial_forward_progress();
            let answer = if partial {
                crate::tr!(locale, "callback.forward_failed_partway", reason = message)
            } else {
                crate::tr!(locale, "callback.forward_failed", reason = message)
            };
            ForwardOutcome {
                answer,
                settled: partial,
                succeeded_cleanly: false,
            }
        }
    }
}

async fn settle_forward_prompt(
    ctx: &AppContext<'_>,
    callback_query_id: CallbackQueryId,
    chat_id: i64,
    prompt_message_id: i64,
    edit: EditMessage,
    outcome: ForwardOutcome,
    acked_early: bool,
) {
    let mut restored = false;
    if !outcome.settled {
        // Nothing was copied yet; restore the prompt so the user can retry,
        // unless edit-before-forward or the prompt's target was removed while
        // the copy was in flight.
        if let Ok((did_restore, true)) = ctx
            .chat_store
            .update_with_edits(chat_id, |data, edits| {
                if data.edit_before_forward && resolve_edit_target(data, &edit).is_some() {
                    edits.entry(prompt_message_id).or_insert(edit);
                    true
                } else {
                    false
                }
            })
            .await
        {
            restored = did_restore;
        }
    }
    let prompt_closed = outcome.settled || !restored;
    if prompt_closed {
        let _ = ctx
            .sender
            .delete_message(ChatId(chat_id), MessageId(prompt_message_id as i32))
            .await;
    }
    if !acked_early {
        let _ = ctx
            .sender
            .answer_callback_query(callback_query_id, Some(outcome.answer))
            .await;
    } else if !outcome.succeeded_cleanly {
        send::notify_failure(
            ctx.sender,
            Some(chat_id),
            (!prompt_closed).then_some(prompt_message_id),
            &outcome.answer,
        )
        .await;
    }
}

async fn handle_forward(
    ctx: &AppContext<'_>,
    callback_query_id: CallbackQueryId,
    chat_id: i64,
    prompt_message_id: i64,
    locale: Locale,
) {
    let Some((edit, target)) = claim_or_answer(
        ctx,
        &callback_query_id,
        chat_id,
        prompt_message_id,
        true,
        locale,
    )
    .await
    else {
        return;
    };
    let key = super::log_key(&edit.url);
    log::debug!("callback chat={chat_id} prompt={prompt_message_id}: {CALLBACK_FORWARD}");
    let Some(target) = target else {
        unreachable!("require_channel ensures target is Some");
    };
    let forward_task = send::build_forward_task_from_edit(
        &target,
        &edit,
        Some(chat_id),
        Some(prompt_message_id),
        locale,
    );
    let (result, acked_early) =
        run_forward_with_early_ack(ctx, &callback_query_id, &forward_task, locale).await;
    let outcome = classify_forward_outcome(
        ctx,
        result,
        chat_id,
        target.chat_id,
        &key,
        edit.forward_message_ids.len(),
        locale,
    )
    .await;
    settle_forward_prompt(
        ctx,
        callback_query_id,
        chat_id,
        prompt_message_id,
        edit,
        outcome,
        acked_early,
    )
    .await;
}

async fn handle_template(
    ctx: &AppContext<'_>,
    callback_query_id: CallbackQueryId,
    chat_id: i64,
    prompt_message_id: i64,
    name: &str,
    user_lang: Option<&str>,
) {
    let (chat_data, edit) = super::load_live_prompt(ctx, chat_id, prompt_message_id).await;
    let locale = resolve_locale_from(chat_data.language, user_lang, ctx.config.default_language);
    let Some(edit) = edit else {
        log::debug!("callback from {chat_id}: no live edit record for prompt {prompt_message_id}");
        let _ = ctx
            .sender
            .answer_callback_query(
                callback_query_id,
                Some(crate::tr!(locale, "callback.expired")),
            )
            .await;
        return;
    };

    let key = super::log_key(&edit.url);
    log::debug!(
        "callback chat={chat_id} prompt={prompt_message_id}: {CALLBACK_TEMPLATE_PREFIX}{}",
        super::log_escape(name)
    );

    let mut answer = None;
    if let Some(template_html) = chat_data.template.get(name).cloned()
        && let Some(first_forward_id) = edit.forward_message_ids.first().copied()
    {
        // Raw template including the [] placeholder (Python parity).
        match super::apply_caption_edit(
            ctx.sender,
            ChatId(chat_id),
            MessageId(first_forward_id as i32),
            template_html.clone(),
        )
        .await
        {
            super::EditOutcome::Applied => {
                if let Ok((fresh_data, Some((updated, ())), true)) = ctx
                    .chat_store
                    .update_edit_message(chat_id, prompt_message_id, |_, record| {
                        record.template = name.to_string();
                        record.current_caption = template_html;
                    })
                    .await
                {
                    refresh_edit_card(
                        ctx,
                        chat_id,
                        prompt_message_id,
                        &fresh_data,
                        &updated,
                        locale,
                    )
                    .await;
                }
                log::info!(
                    "template '{}' applied to prompt {prompt_message_id} chat={chat_id} [key={key}]",
                    super::log_escape(name)
                );
            }
            super::EditOutcome::Failed(reason) => {
                log::error!(
                    "template '{}' could not be applied to prompt {prompt_message_id} chat={chat_id} [key={key}]: {}",
                    super::log_escape(name),
                    super::log_escape(&reason)
                );
                answer = Some(crate::tr!(
                    locale,
                    "callback.template_apply_failed",
                    reason = reason
                ));
            }
        }
    }
    let _ = ctx
        .sender
        .answer_callback_query(callback_query_id, answer)
        .await;
}

async fn handle_select_target(
    ctx: &AppContext<'_>,
    callback_query_id: CallbackQueryId,
    chat_id: i64,
    prompt_message_id: i64,
    target_name: &str,
    user_lang: Option<&str>,
) {
    let ttl = ctx.config.edit_message_ttl;
    let now = unix_now();
    let res = ctx
        .chat_store
        .update_edit_message(chat_id, prompt_message_id, |data, edit| {
            if edit.is_expired(now, ttl) {
                return Err("expired");
            }
            if data.get_target(target_name).is_none() {
                return Err("missing_target");
            }
            let changed = edit.target_name.as_deref() != Some(target_name);
            edit.target_name = Some(target_name.to_string());
            edit.route_reason = None;
            Ok(changed)
        })
        .await;
    match res {
        Ok((chat_data, Some((updated, Ok(changed))), true)) => {
            let locale =
                resolve_locale_from(chat_data.language, user_lang, ctx.config.default_language);
            if changed {
                refresh_edit_card(
                    ctx,
                    chat_id,
                    prompt_message_id,
                    &chat_data,
                    &updated,
                    locale,
                )
                .await;
            }
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(
                        locale,
                        "callback.target_selected",
                        target = target_name
                    )),
                )
                .await;
        }
        Ok((chat_data, Some((_, Err("missing_target"))), _)) => {
            let locale =
                resolve_locale_from(chat_data.language, user_lang, ctx.config.default_language);
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(locale, "callback.no_channel")),
                )
                .await;
        }
        Ok((chat_data, None | Some((_, Err("expired"))), _)) => {
            let _ = ctx
                .chat_store
                .remove_edit_message(chat_id, prompt_message_id)
                .await;
            let locale =
                resolve_locale_from(chat_data.language, user_lang, ctx.config.default_language);
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(locale, "callback.expired")),
                )
                .await;
        }
        Ok((chat_data, Some((_, Ok(_))), false)) => {
            let locale =
                resolve_locale_from(chat_data.language, user_lang, ctx.config.default_language);
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(locale, "common.chat_state_save_error")),
                )
                .await;
        }
        Err(()) => {
            let locale = resolve_locale(ctx, chat_id, user_lang).await;
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(locale, "common.chat_state_read_error")),
                )
                .await;
        }
        _ => {}
    }
}

async fn handle_template_page(
    ctx: &AppContext<'_>,
    callback_query_id: CallbackQueryId,
    chat_id: i64,
    prompt_message_id: i64,
    page: usize,
    user_lang: Option<&str>,
) {
    let ttl = ctx.config.edit_message_ttl;
    let now = unix_now();
    match ctx
        .chat_store
        .update_edit_message(chat_id, prompt_message_id, |_, edit| {
            if edit.is_expired(now, ttl) {
                return Err(());
            }
            let changed = edit.template_page != page;
            edit.template_page = page;
            Ok(changed)
        })
        .await
    {
        Ok((chat_data, Some((updated, Ok(changed))), true)) => {
            if changed {
                let locale =
                    resolve_locale_from(chat_data.language, user_lang, ctx.config.default_language);
                refresh_edit_card(
                    ctx,
                    chat_id,
                    prompt_message_id,
                    &chat_data,
                    &updated,
                    locale,
                )
                .await;
            }
            let _ = ctx
                .sender
                .answer_callback_query(callback_query_id, None)
                .await;
        }
        Ok((chat_data, None | Some((_, Err(()))), _)) => {
            let _ = ctx
                .chat_store
                .remove_edit_message(chat_id, prompt_message_id)
                .await;
            let locale =
                resolve_locale_from(chat_data.language, user_lang, ctx.config.default_language);
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(locale, "callback.expired")),
                )
                .await;
        }
        Ok((chat_data, Some((_, Ok(_))), false)) => {
            let locale =
                resolve_locale_from(chat_data.language, user_lang, ctx.config.default_language);
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(locale, "common.chat_state_save_error")),
                )
                .await;
        }
        Err(()) => {
            let locale = resolve_locale(ctx, chat_id, user_lang).await;
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(locale, "common.chat_state_read_error")),
                )
                .await;
        }
    }
}

async fn handle_restore_caption(
    ctx: &AppContext<'_>,
    callback_query_id: CallbackQueryId,
    chat_id: i64,
    prompt_message_id: i64,
    user_lang: Option<&str>,
) {
    let (chat_data, edit) = super::load_live_prompt(ctx, chat_id, prompt_message_id).await;
    let locale = resolve_locale_from(chat_data.language, user_lang, ctx.config.default_language);
    let Some(edit) = edit else {
        let _ = ctx
            .sender
            .answer_callback_query(
                callback_query_id,
                Some(crate::tr!(locale, "callback.expired")),
            )
            .await;
        return;
    };
    if edit.original_caption.is_empty()
        || (edit.template.is_empty() && edit.current_caption == edit.original_caption)
    {
        let _ = ctx
            .sender
            .answer_callback_query(
                callback_query_id,
                Some(crate::tr!(locale, "callback.already_original")),
            )
            .await;
        return;
    }
    let Some(first_forward_id) = edit.forward_message_ids.first().copied() else {
        let _ = ctx
            .sender
            .answer_callback_query(callback_query_id, None)
            .await;
        return;
    };
    let original = edit.original_caption.clone();
    match super::apply_caption_edit(
        ctx.sender,
        ChatId(chat_id),
        MessageId(first_forward_id as i32),
        original.clone(),
    )
    .await
    {
        super::EditOutcome::Applied => {
            if let Ok((fresh_data, Some((updated, ())), true)) = ctx
                .chat_store
                .update_edit_message(chat_id, prompt_message_id, |_, record| {
                    record.template.clear();
                    record.current_caption = original;
                })
                .await
            {
                refresh_edit_card(
                    ctx,
                    chat_id,
                    prompt_message_id,
                    &fresh_data,
                    &updated,
                    locale,
                )
                .await;
            }
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(locale, "callback.caption_restored")),
                )
                .await;
        }
        super::EditOutcome::Failed(reason) => {
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(
                        locale,
                        "callback.restore_failed",
                        reason = reason
                    )),
                )
                .await;
        }
    }
}

async fn handle_toggle_spoiler(
    ctx: &AppContext<'_>,
    callback_query_id: CallbackQueryId,
    chat_id: i64,
    prompt_message_id: i64,
    user_lang: Option<&str>,
) {
    let ttl = ctx.config.edit_message_ttl;
    let now = unix_now();
    match ctx
        .chat_store
        .update_edit_message(chat_id, prompt_message_id, |_, edit| {
            if edit.is_expired(now, ttl) {
                return Err(());
            }
            let next = !edit.effective_spoiler();
            edit.spoiler_override = Some(next);
            Ok(next)
        })
        .await
    {
        Ok((chat_data, Some((updated, Ok(enabled))), true)) => {
            let locale =
                resolve_locale_from(chat_data.language, user_lang, ctx.config.default_language);
            refresh_edit_card(
                ctx,
                chat_id,
                prompt_message_id,
                &chat_data,
                &updated,
                locale,
            )
            .await;
            let state = if enabled {
                crate::tr!(locale, "settings.state_on")
            } else {
                crate::tr!(locale, "settings.state_off")
            };
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(
                        locale,
                        "callback.spoiler_toggled",
                        state = state
                    )),
                )
                .await;
        }
        Ok((chat_data, None | Some((_, Err(()))), _)) => {
            let _ = ctx
                .chat_store
                .remove_edit_message(chat_id, prompt_message_id)
                .await;
            let locale =
                resolve_locale_from(chat_data.language, user_lang, ctx.config.default_language);
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(locale, "callback.expired")),
                )
                .await;
        }
        Ok((chat_data, Some((_, Ok(_))), false)) => {
            let locale =
                resolve_locale_from(chat_data.language, user_lang, ctx.config.default_language);
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(locale, "common.chat_state_save_error")),
                )
                .await;
        }
        Err(()) => {
            let locale = resolve_locale(ctx, chat_id, user_lang).await;
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(locale, "common.chat_state_read_error")),
                )
                .await;
        }
    }
}

async fn handle_toggle_silent(
    ctx: &AppContext<'_>,
    callback_query_id: CallbackQueryId,
    chat_id: i64,
    prompt_message_id: i64,
    user_lang: Option<&str>,
) {
    let ttl = ctx.config.edit_message_ttl;
    let now = unix_now();
    match ctx
        .chat_store
        .update_edit_message(chat_id, prompt_message_id, |_, edit| {
            if edit.is_expired(now, ttl) {
                return Err(());
            }
            edit.silent = !edit.silent;
            Ok(edit.silent)
        })
        .await
    {
        Ok((chat_data, Some((updated, Ok(silent))), true)) => {
            let locale =
                resolve_locale_from(chat_data.language, user_lang, ctx.config.default_language);
            refresh_edit_card(
                ctx,
                chat_id,
                prompt_message_id,
                &chat_data,
                &updated,
                locale,
            )
            .await;
            let state = if silent {
                crate::tr!(locale, "settings.state_on")
            } else {
                crate::tr!(locale, "settings.state_off")
            };
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(locale, "callback.silent_toggled", state = state)),
                )
                .await;
        }
        Ok((chat_data, None | Some((_, Err(()))), _)) => {
            let _ = ctx
                .chat_store
                .remove_edit_message(chat_id, prompt_message_id)
                .await;
            let locale =
                resolve_locale_from(chat_data.language, user_lang, ctx.config.default_language);
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(locale, "callback.expired")),
                )
                .await;
        }
        Ok((chat_data, Some((_, Ok(_))), false)) => {
            let locale =
                resolve_locale_from(chat_data.language, user_lang, ctx.config.default_language);
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(locale, "common.chat_state_save_error")),
                )
                .await;
        }
        Err(()) => {
            let locale = resolve_locale(ctx, chat_id, user_lang).await;
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(locale, "common.chat_state_read_error")),
                )
                .await;
        }
    }
}

async fn handle_cycle_original(
    ctx: &AppContext<'_>,
    callback_query_id: CallbackQueryId,
    chat_id: i64,
    prompt_message_id: i64,
    user_lang: Option<&str>,
) {
    let ttl = ctx.config.edit_message_ttl;
    let now = unix_now();
    match ctx
        .chat_store
        .update_edit_message(chat_id, prompt_message_id, |_, edit| {
            if edit.is_expired(now, ttl) {
                return Err(());
            }
            edit.original_file_mode = edit.original_file_mode.next();
            Ok(edit.original_file_mode)
        })
        .await
    {
        Ok((chat_data, Some((updated, Ok(mode))), true)) => {
            let locale =
                resolve_locale_from(chat_data.language, user_lang, ctx.config.default_language);
            refresh_edit_card(
                ctx,
                chat_id,
                prompt_message_id,
                &chat_data,
                &updated,
                locale,
            )
            .await;
            let mode_label = match mode {
                OriginalFileMode::Off => crate::tr!(locale, "original_file.mode_off"),
                OriginalFileMode::Attach => crate::tr!(locale, "original_file.mode_attach"),
                OriginalFileMode::Replace => crate::tr!(locale, "original_file.mode_replace"),
            };
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(
                        locale,
                        "callback.original_toggled",
                        mode = mode_label
                    )),
                )
                .await;
        }
        Ok((chat_data, None | Some((_, Err(()))), _)) => {
            let _ = ctx
                .chat_store
                .remove_edit_message(chat_id, prompt_message_id)
                .await;
            let locale =
                resolve_locale_from(chat_data.language, user_lang, ctx.config.default_language);
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(locale, "callback.expired")),
                )
                .await;
        }
        Ok((chat_data, Some((_, Ok(_))), false)) => {
            let locale =
                resolve_locale_from(chat_data.language, user_lang, ctx.config.default_language);
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(locale, "common.chat_state_save_error")),
                )
                .await;
        }
        Err(()) => {
            let locale = resolve_locale(ctx, chat_id, user_lang).await;
            let _ = ctx
                .sender
                .answer_callback_query(
                    callback_query_id,
                    Some(crate::tr!(locale, "common.chat_state_read_error")),
                )
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::test_support::{
        FORWARDED_ID, PROMPT_ID, TestStores, api_error, permanent_error, seed_prompt,
    };
    use crate::media_sender::test_support::{MockSender, Outcome};

    /// The Telegram wording the mocks answer with: a chat the bot cannot reach.
    const API_ERROR: &str = "Bad Request: chat not found";

    fn callback_id() -> CallbackQueryId {
        CallbackQueryId("cb-1".to_string())
    }

    #[tokio::test]
    async fn template_button_swaps_the_caption_and_records_the_choice() {
        let sender = MockSender::ok(vec![Outcome::EditOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;

        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "template|tpl", None).await;

        assert_eq!(
            sender.calls(),
            vec![
                "edit_message_caption",
                "edit_message_text",
                "answer_callback_query"
            ]
        );
        // The raw template, including the [] the user edits into.
        assert_eq!(sender.captions(), vec!["<b>[]</b>"]);
        assert_eq!(sender.answers(), vec![None]);
        let edit = ctx.chat_store.get_edit_message(1, PROMPT_ID).await.unwrap();
        assert_eq!(edit.template, "tpl");
    }

    #[tokio::test]
    async fn a_failed_template_swap_is_reported_in_the_toast() {
        let sender = MockSender::scripted(vec![Outcome::EditErr], || api_error(API_ERROR));
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;

        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "template|tpl", None).await;

        // The caption never changed, so the toast says so and the record does
        // not claim the template was applied.
        let toast = sender.answers().last().cloned().flatten();
        assert!(
            toast
                .as_deref()
                .is_some_and(|t| t.contains("Could not apply the template")),
            "{toast:?}"
        );
        assert_eq!(
            ctx.chat_store
                .get_edit_message(1, PROMPT_ID)
                .await
                .unwrap()
                .template,
            ""
        );
    }

    #[tokio::test]
    async fn forward_button_copies_then_clears_the_prompt() {
        let sender = MockSender::ok(vec![Outcome::CopyOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;

        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "forward", None).await;

        assert_eq!(
            sender.calls(),
            vec!["copy_messages", "delete_message", "answer_callback_query"]
        );
        assert_eq!(sender.answers(), vec![Some("✅ Forwarded".to_string())]);
        assert!(
            ctx.chat_store
                .get_edit_message(1, PROMPT_ID)
                .await
                .is_none(),
            "a settled prompt must drop its record"
        );
    }

    #[tokio::test]
    async fn skip_drops_the_prompt_without_forwarding() {
        // "skip" needs no forward channel and no scripted outcomes: it deletes
        // the prompt and drops the record, so no forward can ever happen.
        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;

        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "skip", None).await;

        assert_eq!(
            sender.calls(),
            vec!["delete_message", "answer_callback_query"]
        );
        assert_eq!(
            sender.answers(),
            vec![Some("Skipped — nothing was forwarded.".to_string())]
        );
        assert!(
            ctx.chat_store
                .get_edit_message(1, PROMPT_ID)
                .await
                .is_none(),
            "a skipped prompt must drop its record"
        );
    }

    /// The whole callback path against a stand-in API through a real `Bot`:
    /// copy, delete, toast, carrying the ids the prompt held. The scripted
    /// mock records that a call happened; this records what the API received.
    #[tokio::test]
    async fn the_forward_button_talks_to_the_api_through_a_real_bot() {
        use crate::media_sender::test_support::fake_api::FakeApi;
        use teloxide::Bot;

        let api = FakeApi::start().await;
        let bot = Bot::new("42:TEST").set_api_url(api.url());
        let stores = TestStores::new();
        let ctx = stores.ctx(&bot);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;

        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "forward", None).await;

        assert_eq!(
            api.methods(),
            vec!["CopyMessages", "DeleteMessage", "AnswerCallbackQuery"]
        );
        let copy = api.body("CopyMessages");
        assert_eq!(copy["chat_id"], 2, "the prompt's channel");
        assert_eq!(copy["from_chat_id"], 1);
        assert_eq!(copy["message_ids"], serde_json::json!([FORWARDED_ID]));
        assert_eq!(api.body("AnswerCallbackQuery")["text"], "✅ Forwarded");
    }

    #[tokio::test]
    async fn forward_without_a_channel_is_reported() {
        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;
        ctx.chat_store
            .update(1, |data| data.forward_channel_id = None)
            .await
            .unwrap();

        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "forward", None).await;

        assert_eq!(sender.calls(), vec!["answer_callback_query"]);
        assert_eq!(
            sender.answers(),
            vec![Some("No forward channel set.".to_string())]
        );
    }

    #[tokio::test]
    async fn retryable_forward_is_queued_and_settles_the_prompt() {
        use teloxide::types::Seconds;
        let sender = MockSender::scripted(vec![Outcome::CopyErr], || {
            RequestError::RetryAfter(Seconds::from_seconds(7))
        });
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;

        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "forward", None).await;

        // The queued row carries the message ids itself, so it owns the
        // forward from here and the prompt is closed with it. Keeping it live
        // (the old behaviour) let a second Confirm copy the same messages to
        // the channel twice, and let Skip answer "nothing was forwarded" while
        // the row still delivered it.
        assert_eq!(
            sender.calls(),
            vec!["copy_messages", "delete_message", "answer_callback_query"]
        );
        assert_eq!(
            sender.answers(),
            vec![Some("Forward queued for retry.".to_string())]
        );
        assert_eq!(stores.queued_tasks().await, 1);
        assert!(
            ctx.chat_store
                .get_edit_message(1, PROMPT_ID)
                .await
                .is_none(),
            "the record must be dropped so the prompt cannot be used again"
        );

        // A second tap finds no record: it cannot enqueue a duplicate copy.
        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "forward", None).await;
        assert_eq!(
            sender.calls(),
            vec![
                "copy_messages",
                "delete_message",
                "answer_callback_query",
                "answer_callback_query"
            ]
        );
        assert_eq!(
            sender.answers().last().map(|a| a.as_deref()),
            Some(Some("Expired"))
        );
        assert_eq!(stores.queued_tasks().await, 1, "no second forward row");
    }

    /// A Permanent forward failure that already copied some batches must settle
    /// the prompt: leaving it live rebuilt the task from offset 0 on a second
    /// Confirm and copied those messages to the channel a second time.
    #[tokio::test]
    async fn a_partial_permanent_forward_settles_the_prompt() {
        let sender = MockSender::scripted(vec![Outcome::CopyOk, Outcome::CopyErr], permanent_error);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;
        // Multiple copy batches: the first (`FORWARD_BATCH_SIZE`) succeeds, the
        // second fails, so the failed task's offset is non-zero — a partial
        // copy reached the channel.
        ctx.chat_store
            .update_with_edits(1, |_, edits| {
                edits.get_mut(&PROMPT_ID).unwrap().forward_message_ids = (1..=150).collect();
            })
            .await
            .unwrap();

        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "forward", None).await;

        assert_eq!(
            sender.calls(),
            vec![
                "copy_messages",
                "copy_messages",
                "delete_message",
                "answer_callback_query"
            ]
        );
        let answer = sender.answers()[0].clone().unwrap();
        assert!(answer.starts_with("Forward failed partway"), "{answer}");
        assert!(
            ctx.chat_store
                .get_edit_message(1, PROMPT_ID)
                .await
                .is_none(),
            "a partial copy must close the prompt so it cannot re-copy from 0"
        );

        // A second Confirm finds no record: it cannot copy the first batch again.
        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "forward", None).await;
        let copies = sender
            .calls()
            .iter()
            .filter(|c| **c == "copy_messages")
            .count();
        assert_eq!(copies, 2, "the second Confirm must not copy again");
    }

    /// A Permanent failure on the first batch copied nothing, so the prompt
    /// stays live for the user to retry.
    #[tokio::test]
    async fn a_permanent_forward_that_copied_nothing_keeps_the_prompt() {
        let sender = MockSender::scripted(vec![Outcome::CopyErr], permanent_error);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;

        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "forward", None).await;

        assert_eq!(
            sender.calls(),
            vec!["copy_messages", "answer_callback_query"]
        );
        let answer = sender.answers()[0].clone().unwrap();
        assert!(answer.starts_with("Forward failed: "), "{answer}");
        assert!(
            ctx.chat_store
                .get_edit_message(1, PROMPT_ID)
                .await
                .is_some(),
            "nothing was copied, so the prompt may be retried"
        );
    }

    #[tokio::test]
    async fn unknown_and_expired_prompts_answer_expired() {
        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);

        // No record at all.
        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "forward", None).await;
        assert_eq!(sender.answers(), vec![Some("Expired".to_string())]);

        // A record past its TTL (nothing swept it yet) is dropped on use.
        let stale = crate::db::unix_now() - ctx.config.edit_message_ttl.as_secs() as i64 - 1;
        seed_prompt(&ctx, "", stale).await;
        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "forward", None).await;
        assert_eq!(
            sender.answers(),
            vec![Some("Expired".to_string()), Some("Expired".to_string())]
        );
        assert!(
            ctx.chat_store
                .get_edit_message(1, PROMPT_ID)
                .await
                .is_none(),
            "the expired record must be dropped"
        );
        assert_eq!(sender.calls(), vec!["answer_callback_query"; 2]);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_forward_acknowledges_callback_early_and_blocks_concurrent_confirm_and_sweep() {
        let copy_started = std::sync::Arc::new(tokio::sync::Notify::new());
        let sender = MockSender::ok(vec![Outcome::CopyOk])
            .with_copy_delay(std::time::Duration::from_secs(5))
            .with_copy_started_notify(std::sync::Arc::clone(&copy_started));
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;

        let first = handle_callback(
            &ctx,
            CallbackQueryId("cb-1".into()),
            1,
            PROMPT_ID,
            "forward",
            None,
        );
        let second_and_sweep = async {
            copy_started.notified().await;
            // Concurrent expiry sweep must not see an already-claimed prompt.
            assert!(
                ctx.chat_store
                    .prune_expired(std::time::Duration::ZERO)
                    .await
                    .is_empty(),
                "sweep must not expire a claimed in-flight forward"
            );
            // Concurrent second Confirm must not trigger a duplicate copy.
            handle_callback(
                &ctx,
                CallbackQueryId("cb-2".into()),
                1,
                PROMPT_ID,
                "forward",
                None,
            )
            .await;
        };
        tokio::join!(first, second_and_sweep);

        assert_eq!(
            sender
                .calls()
                .iter()
                .filter(|c| **c == "copy_messages")
                .count(),
            1,
            "concurrent Confirm must not duplicate copy_messages: {:?}",
            sender.calls()
        );
        assert_eq!(
            sender.answers(),
            vec![Some("Expired".to_string()), Some("Forwarding…".to_string()),],
            "second Confirm sees Expired; slow first Confirm acks early with Forwarding…"
        );
        // The early ack ran at 4s before copy_messages completed at 5s.
        assert_eq!(
            sender.calls(),
            vec![
                "answer_callback_query",
                "answer_callback_query",
                "copy_messages",
                "delete_message",
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn slow_forward_failure_notifies_chat_after_early_ack() {
        let sender =
            MockSender::scripted(vec![Outcome::CopyErr, Outcome::MessageOk], permanent_error)
                .with_copy_delay(std::time::Duration::from_secs(5));
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;

        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "forward", None).await;

        assert_eq!(sender.answers(), vec![Some("Forwarding…".to_string())]);
        assert_eq!(
            sender.calls(),
            vec!["answer_callback_query", "copy_messages", "send_message"]
        );
        assert!(
            sender.messages()[0].starts_with("Forward failed: "),
            "{:?}",
            sender.messages()
        );
        assert!(
            ctx.chat_store
                .get_edit_message(1, PROMPT_ID)
                .await
                .is_some(),
            "a permanent failure that copied nothing restores the prompt for retry"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn permanent_forward_failure_does_not_resurrect_prompt_when_edit_mode_disabled() {
        let copy_started = std::sync::Arc::new(tokio::sync::Notify::new());
        let sender = MockSender::scripted(vec![Outcome::CopyErr], permanent_error)
            .with_copy_delay(std::time::Duration::from_secs(1))
            .with_copy_started_notify(std::sync::Arc::clone(&copy_started));
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;

        let forward = handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "forward", None);
        let disable_mid_flight = async {
            copy_started.notified().await;
            ctx.chat_store
                .update_with_edits(1, |data, edits| {
                    data.edit_before_forward = false;
                    edits.clear();
                })
                .await
                .unwrap();
        };
        tokio::join!(forward, disable_mid_flight);

        assert!(
            ctx.chat_store
                .get_edit_message(1, PROMPT_ID)
                .await
                .is_none(),
            "disabling edit-before-forward mid-flight must prevent rollback from resurrecting the prompt"
        );
        assert_eq!(
            sender.calls(),
            vec!["copy_messages", "delete_message", "answer_callback_query"]
        );
    }

    #[tokio::test]
    async fn callback_edge_cases_unknown_data_skip_no_channel_template_and_zh_locale() {
        // 1. Unknown callback data is acknowledged empty so the spinner stops.
        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;
        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "noop", None).await;
        assert_eq!(sender.calls(), vec!["answer_callback_query"]);
        assert_eq!(sender.answers(), vec![None]);

        // 2. Template button with unknown template name answers with None toast
        //    without editing the caption; expired prompt answers Expired.
        handle_callback(
            &ctx,
            callback_id(),
            1,
            PROMPT_ID,
            "template|missing",
            Some("zh-CN"),
        )
        .await;
        assert_eq!(
            sender.calls(),
            vec!["answer_callback_query", "answer_callback_query"]
        );
        assert_eq!(sender.answers(), vec![None, None]);

        handle_callback(
            &ctx,
            callback_id(),
            1,
            PROMPT_ID + 99,
            "template|tpl",
            Some("zh-CN"),
        )
        .await;
        assert_eq!(sender.answers().last().unwrap().as_deref(), Some("已过期"));

        // 3. Skip succeeds even when forward_channel_id is None, using zh-CN locale.
        ctx.chat_store
            .update(1, |data| data.forward_channel_id = None)
            .await
            .unwrap();
        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "skip", Some("zh-CN")).await;
        assert!(
            ctx.chat_store
                .get_edit_message(1, PROMPT_ID)
                .await
                .is_none()
        );
        assert!(
            sender
                .answers()
                .last()
                .unwrap()
                .as_deref()
                .unwrap()
                .contains("已跳过")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn slow_retryable_partial_and_failed_enqueue_forwards_settle_cleanly() {
        use teloxide::types::Seconds;

        // 1. Slow retryable forward (>4s early ack) queues retry and sends chat notice.
        let sender = MockSender::scripted(vec![Outcome::CopyErr, Outcome::MessageOk], || {
            RequestError::RetryAfter(Seconds::from_seconds(7))
        })
        .with_copy_delay(std::time::Duration::from_secs(5));
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;
        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "forward", None).await;
        assert_eq!(sender.answers(), vec![Some("Forwarding…".to_string())]);
        assert_eq!(stores.queued_tasks().await, 1);
        assert!(sender.messages()[0].contains("queued for retry"));
        assert!(
            ctx.chat_store
                .get_edit_message(1, PROMPT_ID)
                .await
                .is_none()
        );

        // 2. Retryable forward whose DB enqueue fails still closes prompt and tells user.
        let fail_sender = MockSender::scripted(vec![Outcome::CopyErr], || {
            RequestError::RetryAfter(Seconds::from_seconds(7))
        });
        let fail_stores = TestStores::new();
        let fail_ctx = fail_stores.ctx(&fail_sender);
        seed_prompt(&fail_ctx, "", crate::db::unix_now()).await;
        fail_ctx
            .db
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER block_cb_task_insert BEFORE INSERT ON tasks \
                     BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
                )
            })
            .await
            .unwrap();
        handle_callback(&fail_ctx, callback_id(), 1, PROMPT_ID, "forward", None).await;
        assert!(
            fail_sender.answers()[0]
                .as_deref()
                .unwrap()
                .contains("could not be queued"),
            "{:?}",
            fail_sender.answers()
        );
        assert!(
            fail_ctx
                .chat_store
                .get_edit_message(1, PROMPT_ID)
                .await
                .is_none()
        );

        // 3. Clearing forward_channel_id mid-flight prevents rollback from resurrecting prompt.
        let copy_started = std::sync::Arc::new(tokio::sync::Notify::new());
        let race_sender = MockSender::scripted(vec![Outcome::CopyErr], permanent_error)
            .with_copy_delay(std::time::Duration::from_secs(1))
            .with_copy_started_notify(std::sync::Arc::clone(&copy_started));
        let race_stores = TestStores::new();
        let race_ctx = race_stores.ctx(&race_sender);
        seed_prompt(&race_ctx, "", crate::db::unix_now()).await;
        let forward = handle_callback(&race_ctx, callback_id(), 1, PROMPT_ID, "forward", None);
        let clear_channel = async {
            copy_started.notified().await;
            race_ctx
                .chat_store
                .update(1, |data| data.forward_channel_id = None)
                .await
                .unwrap();
        };
        tokio::join!(forward, clear_channel);
        assert!(
            race_ctx
                .chat_store
                .get_edit_message(1, PROMPT_ID)
                .await
                .is_none()
        );

        // 4. Slow partial permanent failure (batch 1 succeeds, batch 2 fails
        //    after early ack): closes prompt and notifies chat about partial copy.
        let partial_sender = MockSender::scripted(
            vec![Outcome::CopyOk, Outcome::CopyErr, Outcome::MessageOk],
            permanent_error,
        )
        .with_copy_delay(std::time::Duration::from_secs(3));
        let partial_stores = TestStores::new();
        let partial_ctx = partial_stores.ctx(&partial_sender);
        seed_prompt(&partial_ctx, "", crate::db::unix_now()).await;
        partial_ctx
            .chat_store
            .update_with_edits(1, |_, edits| {
                edits.get_mut(&PROMPT_ID).unwrap().forward_message_ids = (1..=150).collect();
            })
            .await
            .unwrap();
        handle_callback(&partial_ctx, callback_id(), 1, PROMPT_ID, "forward", None).await;
        assert_eq!(
            partial_sender.answers(),
            vec![Some("Forwarding…".to_string())]
        );
        assert!(
            partial_sender.messages()[0].starts_with("Forward failed partway"),
            "{:?}",
            partial_sender.messages()
        );
        assert!(
            partial_ctx
                .chat_store
                .get_edit_message(1, PROMPT_ID)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn handle_callback_query_enforces_allowlist_and_ignores_incomplete_updates() {
        let make_query = |user_id: i64, with_msg: bool, data: Option<&str>| -> CallbackQuery {
            let mut val = serde_json::json!({
                "id": "cb-auth",
                "from": { "id": user_id, "is_bot": false, "first_name": "u" },
                "chat_instance": "inst",
            });
            if with_msg {
                val["message"] = serde_json::json!({
                    "message_id": PROMPT_ID,
                    "date": 0,
                    "chat": { "id": 1, "type": "private" },
                    "text": "prompt",
                });
            }
            if let Some(d) = data {
                val["data"] = serde_json::json!(d);
            }
            serde_json::from_value(val).unwrap()
        };

        let sender = MockSender::ok(vec![Outcome::CopyOk]);
        let mut stores = TestStores::new();
        stores.config_mut().allowed_users = vec![5];
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;

        // Missing message or missing data: ignored silently.
        handle_callback_query(&ctx, make_query(5, false, Some("forward"))).await;
        handle_callback_query(&ctx, make_query(5, true, None)).await;
        assert!(sender.calls().is_empty());

        // Unauthorized user gets Not authorized toast and cannot forward.
        handle_callback_query(&ctx, make_query(999, true, Some("forward"))).await;
        assert_eq!(sender.calls(), vec!["answer_callback_query"]);
        assert_eq!(sender.answers(), vec![Some("Not authorized.".to_string())]);
        assert!(
            ctx.chat_store
                .get_edit_message(1, PROMPT_ID)
                .await
                .is_some()
        );

        // Authorized user proceeds through normal forward flow.
        handle_callback_query(&ctx, make_query(5, true, Some("forward"))).await;
        assert!(
            ctx.chat_store
                .get_edit_message(1, PROMPT_ID)
                .await
                .is_none()
        );
        assert_eq!(
            sender.answers().last().unwrap().as_deref(),
            Some("✅ Forwarded")
        );
    }

    #[tokio::test]
    async fn target_switch_silent_and_forum_topic_options_propagate_to_copy_messages() {
        use crate::media_sender::ForwardOptions;

        let sender = MockSender::ok(vec![Outcome::CopyOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;
        ctx.chat_store
            .update_with_edits(1, |data, edits| {
                data.upsert_target(
                    "main".into(),
                    ForwardTarget {
                        chat_id: -1001,
                        thread_id: None,
                        title: Some("Main".into()),
                    },
                );
                data.upsert_target(
                    "art".into(),
                    ForwardTarget {
                        chat_id: -1002,
                        thread_id: Some(42),
                        title: Some("Forum".into()),
                    },
                );
                let edit = edits.get_mut(&PROMPT_ID).unwrap();
                edit.target_name = Some("main".into());
                edit.route_reason = Some("default".into());
            })
            .await
            .unwrap();

        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "ch|art", None).await;
        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "act|silent", None).await;
        let updated = ctx.chat_store.get_edit_message(1, PROMPT_ID).await.unwrap();
        assert_eq!(updated.target_name.as_deref(), Some("art"));
        assert_eq!(updated.route_reason, None);
        assert!(updated.silent);

        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "forward", None).await;
        assert_eq!(
            sender.copied_targets(),
            vec![(
                -1002,
                ForwardOptions {
                    thread_id: Some(42),
                    disable_notification: true,
                }
            )]
        );
    }

    #[tokio::test]
    async fn spoiler_toggle_forwards_via_file_id_with_updated_spoiler_and_caption() {
        use crate::link_cache::CachedMediaKind;
        use crate::media_sender::ForwardOptions;
        use crate::state::SentMediaItem;

        let sender = MockSender::ok(vec![Outcome::EditOk, Outcome::EditOk, Outcome::GroupOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;
        ctx.chat_store
            .update_with_edits(1, |_, edits| {
                let edit = edits.get_mut(&PROMPT_ID).unwrap();
                edit.original_caption = "orig caption".into();
                edit.current_caption = "orig caption".into();
                edit.original_sensitive = false;
                edit.sent_items = vec![SentMediaItem {
                    message_id: FORWARDED_ID,
                    kind: CachedMediaKind::Photo,
                    file_id: "AgAC-1".into(),
                    source_url: "https://pbs.twimg.com/media/1.jpg".into(),
                    fallback_url: None,
                    is_document: false,
                }];
            })
            .await
            .unwrap();

        // Apply template, then restore original caption, then toggle spoiler on.
        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "template|tpl", None).await;
        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "act|restore", None).await;
        // Second restore reports already original without editing caption again.
        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "act|restore", None).await;
        assert_eq!(
            sender.answers().last().unwrap().as_deref(),
            Some("Caption is already the original one.")
        );

        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "act|spoiler", None).await;
        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "act|orig", None).await;
        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "act|orig", None).await;
        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "act|orig", None).await;
        let edit = ctx.chat_store.get_edit_message(1, PROMPT_ID).await.unwrap();
        assert_eq!(edit.original_file_mode, OriginalFileMode::Off);
        assert!(edit.effective_spoiler());

        // Confirm uses send_media_group (not copy_messages) because spoiler changed.
        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "forward", None).await;
        assert!(sender.copied_batches().is_empty());
        assert_eq!(
            sender.group_sends(),
            vec![(2, ForwardOptions::default(), vec![true], 0)]
        );
        assert_eq!(
            sender.captions().last().map(String::as_str),
            Some("orig caption")
        );
    }

    #[tokio::test]
    async fn template_pagination_updates_page_and_refreshes_card() {
        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;

        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "tp|1", None).await;
        assert_eq!(
            ctx.chat_store
                .get_edit_message(1, PROMPT_ID)
                .await
                .unwrap()
                .template_page,
            1
        );
        assert_eq!(sender.edited_texts().len(), 1);
    }

    #[tokio::test]
    async fn template_pagination_save_failure_preserves_live_prompt_and_reports_save_error() {
        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;

        ctx.db
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER block_tp_edit_save BEFORE INSERT ON edit_messages \
                     BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
                )
            })
            .await
            .unwrap();

        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "tp|1", None).await;

        assert_eq!(
            sender.answers(),
            vec![Some(
                "Couldn't save chat settings. Please try again.".to_string()
            )],
            "transient DB save failure must report save error, not Expired"
        );
        assert!(
            sender.edited_texts().is_empty(),
            "card must not be refreshed when save failed"
        );
        let prompt = ctx
            .chat_store
            .get_edit_message(1, PROMPT_ID)
            .await
            .expect("live edit prompt must NOT be deleted on DB save failure");
        assert_eq!(prompt.template_page, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn deleted_named_target_fails_closed_even_after_concurrent_failed_forward() {
        // 1. A prompt whose `target_name` points to a removed target ("nsfw")
        //    must fail closed with NoChannel rather than falling back to "sfw".
        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;
        ctx.chat_store
            .update_with_edits(1, |data, edits| {
                data.clear_all_targets();
                data.edit_before_forward = true;
                data.upsert_target(
                    "sfw".into(),
                    ForwardTarget {
                        chat_id: -1001,
                        thread_id: None,
                        title: Some("SFW".into()),
                    },
                );
                data.routing.default_target = Some("sfw".into());
                let edit = edits.get_mut(&PROMPT_ID).unwrap();
                edit.target_name = Some("nsfw".into());
            })
            .await
            .unwrap();

        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "forward", None).await;

        assert!(
            sender.copied_batches().is_empty(),
            "stale nsfw prompt must never forward into sfw"
        );
        assert_eq!(
            sender.answers(),
            vec![Some("No forward channel set.".to_string())]
        );

        // 2. If `nsfw` is removed while a forward to `nsfw` is in flight and
        //    that forward fails before partial progress, `settle_forward_prompt`
        //    must close (not restore) the prompt instead of leaving a card that
        //    could be mis-routed to `sfw`.
        let copy_started = std::sync::Arc::new(tokio::sync::Notify::new());
        let race_sender = MockSender::scripted(vec![Outcome::CopyErr], permanent_error)
            .with_copy_delay(std::time::Duration::from_secs(1))
            .with_copy_started_notify(std::sync::Arc::clone(&copy_started));
        let race_stores = TestStores::new();
        let race_ctx = race_stores.ctx(&race_sender);
        seed_prompt(&race_ctx, "", crate::db::unix_now()).await;
        race_ctx
            .chat_store
            .update_with_edits(1, |data, edits| {
                data.clear_all_targets();
                data.edit_before_forward = true;
                data.upsert_target(
                    "sfw".into(),
                    ForwardTarget {
                        chat_id: -1001,
                        thread_id: None,
                        title: Some("SFW".into()),
                    },
                );
                data.upsert_target(
                    "nsfw".into(),
                    ForwardTarget {
                        chat_id: -1002,
                        thread_id: None,
                        title: Some("NSFW".into()),
                    },
                );
                data.routing.default_target = Some("sfw".into());
                let edit = edits.get_mut(&PROMPT_ID).unwrap();
                edit.target_name = Some("nsfw".into());
            })
            .await
            .unwrap();

        let forward = handle_callback(&race_ctx, callback_id(), 1, PROMPT_ID, "forward", None);
        let remove_nsfw = async {
            copy_started.notified().await;
            race_ctx
                .chat_store
                .update(1, |data| {
                    data.remove_target("nsfw");
                })
                .await
                .unwrap();
        };
        tokio::join!(forward, remove_nsfw);

        assert!(
            race_ctx
                .chat_store
                .get_edit_message(1, PROMPT_ID)
                .await
                .is_none(),
            "prompt bound to removed nsfw target must not be restored on failure"
        );
        assert_eq!(
            race_sender.calls(),
            vec!["copy_messages", "delete_message", "answer_callback_query"]
        );
        assert_eq!(race_sender.copied_targets().len(), 1);
        assert_eq!(
            race_sender.copied_targets()[0].0,
            -1002,
            "the only copy attempt must have targeted nsfw (-1002), never sfw (-1001)"
        );
    }

    #[tokio::test]
    async fn unknown_and_malformed_callbacks_are_acknowledged() {
        let sender = MockSender::ok(vec![Outcome::MessageOk, Outcome::MessageOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);

        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "unknown:action", None).await;
        handle_callback(
            &ctx,
            callback_id(),
            1,
            PROMPT_ID,
            "tplpage|notanumber",
            None,
        )
        .await;
        assert_eq!(
            sender.calls(),
            vec!["answer_callback_query", "answer_callback_query"]
        );
        assert_eq!(sender.answers(), vec![None, None]);
    }

    #[tokio::test]
    async fn repeated_template_not_modified_is_treated_as_applied() {
        let sender = MockSender::ok(vec![Outcome::EditOk, Outcome::MessageOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "tpl", crate::db::unix_now()).await;
        stores
            .chat_store()
            .update(1, |data| {
                data.template.insert("tpl".into(), "<b>[]</b>".into());
            })
            .await
            .unwrap();

        let err = crate::ctx::test_support::api_error("Bad Request: message is not modified");
        assert!(matches!(
            super::super::apply_caption_edit(
                &NotModifiedSender {
                    inner: &sender,
                    err_msg: "Bad Request: message is not modified",
                },
                ChatId(1),
                MessageId(FORWARDED_ID as i32),
                "<b>[]</b>".into(),
            )
            .await,
            super::super::EditOutcome::Applied
        ));
        let _ = err;

        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "template|tpl", None).await;
        assert_eq!(
            sender.answers(),
            vec![None],
            "not-modified must not surface a failure toast"
        );
    }

    struct NotModifiedSender<'a> {
        inner: &'a MockSender,
        err_msg: &'static str,
    }

    impl crate::media_sender::MediaSender for NotModifiedSender<'_> {
        fn send_media_group(
            &self,
            chat_id: ChatId,
            reply_to: Option<MessageId>,
            opts: crate::media_sender::ForwardOptions,
            items: Vec<teloxide::types::InputMedia>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Vec<teloxide::types::Message>, RequestError>,
                    > + Send
                    + '_,
            >,
        > {
            self.inner.send_media_group(chat_id, reply_to, opts, items)
        }

        fn send_animation<'a>(
            &'a self,
            chat_id: ChatId,
            reply_to: Option<MessageId>,
            opts: crate::media_sender::ForwardOptions,
            caption: &'a str,
            spoiler: bool,
            file: teloxide::types::InputFile,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<teloxide::types::Message, RequestError>>
                    + Send
                    + 'a,
            >,
        > {
            self.inner
                .send_animation(chat_id, reply_to, opts, caption, spoiler, file)
        }

        fn send_document<'a>(
            &'a self,
            chat_id: ChatId,
            reply_to: Option<MessageId>,
            opts: crate::media_sender::ForwardOptions,
            caption: Option<&'a str>,
            file: teloxide::types::InputFile,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<teloxide::types::Message, RequestError>>
                    + Send
                    + 'a,
            >,
        > {
            self.inner
                .send_document(chat_id, reply_to, opts, caption, file)
        }

        fn copy_messages(
            &self,
            to: ChatId,
            from: ChatId,
            ids: Vec<MessageId>,
            opts: crate::media_sender::ForwardOptions,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Vec<MessageId>, RequestError>> + Send + '_>,
        > {
            self.inner.copy_messages(to, from, ids, opts)
        }

        fn send_message(
            &self,
            chat_id: ChatId,
            text: String,
            reply_to: Option<MessageId>,
            reply_markup: Option<teloxide::types::InlineKeyboardMarkup>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<i64, RequestError>> + Send + '_>,
        > {
            self.inner
                .send_message(chat_id, text, reply_to, reply_markup)
        }

        fn send_html_message(
            &self,
            chat_id: ChatId,
            text: String,
            reply_to: Option<MessageId>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<i64, RequestError>> + Send + '_>,
        > {
            self.inner.send_html_message(chat_id, text, reply_to)
        }

        fn answer_inline_query(
            &self,
            id: teloxide::types::InlineQueryId,
            results: Vec<teloxide::types::InlineQueryResult>,
            opts: crate::media_sender::InlineAnswerOptions,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(), RequestError>> + Send + '_>,
        > {
            self.inner.answer_inline_query(id, results, opts)
        }

        fn answer_callback_query(
            &self,
            id: CallbackQueryId,
            text: Option<String>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(), RequestError>> + Send + '_>,
        > {
            self.inner.answer_callback_query(id, text)
        }

        fn edit_message_text(
            &self,
            chat_id: ChatId,
            message_id: MessageId,
            text: String,
            reply_markup: Option<teloxide::types::InlineKeyboardMarkup>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(), RequestError>> + Send + '_>,
        > {
            self.inner
                .edit_message_text(chat_id, message_id, text, reply_markup)
        }

        fn edit_message_caption(
            &self,
            _chat_id: ChatId,
            _message_id: MessageId,
            _caption: String,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(), RequestError>> + Send + '_>,
        > {
            let err = crate::ctx::test_support::api_error(self.err_msg);
            Box::pin(async move { Err(err) })
        }

        fn delete_message(
            &self,
            chat_id: ChatId,
            message_id: MessageId,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(), RequestError>> + Send + '_>,
        > {
            self.inner.delete_message(chat_id, message_id)
        }

        fn send_chat_action(
            &self,
            chat_id: ChatId,
            action: teloxide::types::ChatAction,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(), RequestError>> + Send + '_>,
        > {
            self.inner.send_chat_action(chat_id, action)
        }

        fn is_chat_admin(
            &self,
            chat_id: ChatId,
            user_id: teloxide::types::UserId,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<bool, RequestError>> + Send + '_>,
        > {
            self.inner.is_chat_admin(chat_id, user_id)
        }

        fn validate_forward_channel(
            &self,
            channel: teloxide::types::Recipient,
            require_forum: bool,
            sender_id: teloxide::types::UserId,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<crate::media_sender::ChannelValidation, RequestError>,
                    > + Send
                    + '_,
            >,
        > {
            self.inner
                .validate_forward_channel(channel, require_forum, sender_id)
        }
    }
}
