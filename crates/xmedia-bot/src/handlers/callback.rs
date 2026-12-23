//! Callback query handling: the edit-before-forward prompt's `"forward"` and
//! `"template|<name>"` buttons.
//!
//! [`callback_query_handler`] is the dptree entry; it only pulls the plain
//! values out of the teloxide update and hands them to [`handle_callback`],
//! which holds the button logic and is driven directly by tests.

use crate::ctx::AppContext;
use crate::db::unix_now;
use crate::i18n::{Locale, resolve_locale, resolve_locale_from};
use crate::send::{self, CALLBACK_FORWARD, CALLBACK_SKIP, CALLBACK_TEMPLATE_PREFIX, Task};
use crate::state::EditMessage;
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
        edit: EditMessage,
        channel_id: Option<i64>,
    },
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
            if require_channel && data.forward_channel_id.is_none() {
                return ClaimResult::NoChannel;
            }
            let edit = edits.remove(&prompt_message_id).expect("checked present");
            ClaimResult::Claimed {
                edit,
                channel_id: data.forward_channel_id,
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
) -> Option<(EditMessage, Option<i64>)> {
    let toast = match claim_prompt(ctx, chat_id, prompt_message_id, require_channel).await {
        Ok(ClaimResult::Claimed { edit, channel_id }) => return Some((edit, channel_id)),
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
    let mut forward_fut = std::pin::pin!(send::forward_messages(ctx, forward_task));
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
            // `forward_offset` is where the failed batch began, so a non-zero
            // offset means earlier messages already reached the channel.
            let partial = matches!(
                *task,
                Task::ForwardMessages { forward_offset, .. } if forward_offset > 0
            );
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
        // unless edit-before-forward or the forward channel was disabled while
        // the copy was in flight (which cleared pending prompts).
        if let Ok((did_restore, true)) = ctx
            .chat_store
            .update_with_edits(chat_id, |data, edits| {
                if data.edit_before_forward && data.forward_channel_id.is_some() {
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
    let Some((edit, channel_id)) = claim_or_answer(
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
    let Some(channel_id) = channel_id else {
        unreachable!("require_channel ensures channel_id is Some");
    };
    let forward_task = Task::ForwardMessages {
        from_chat_id: edit.chat_id,
        to_chat_id: channel_id,
        message_ids: edit.forward_message_ids.clone(),
        forward_offset: 0,
        notify_chat_id: Some(chat_id),
        notify_message_id: Some(prompt_message_id),
        locale: Some(locale),
    };
    let (result, acked_early) =
        run_forward_with_early_ack(ctx, &callback_query_id, &forward_task, locale).await;
    let outcome = classify_forward_outcome(
        ctx,
        result,
        chat_id,
        channel_id,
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
            template_html,
        )
        .await
        {
            super::EditOutcome::Applied => {
                let _ = ctx
                    .chat_store
                    .set_edit_message_template(chat_id, prompt_message_id, name.to_string())
                    .await;
                log::info!(
                    "template '{}' applied to prompt {prompt_message_id} chat={chat_id} [key={key}]",
                    super::log_escape(name)
                );
            }
            // Nothing was applied, so nothing is recorded either: the prompt
            // keeps rendering through whatever it used before, and the toast
            // says why.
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
            vec!["edit_message_caption", "answer_callback_query"]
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
        // Two copy batches: the first (100) succeeds, the second fails, so the
        // failed task's offset is non-zero — a partial copy reached the channel.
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
        // 1. Unknown callback data is ignored without API calls.
        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;
        handle_callback(&ctx, callback_id(), 1, PROMPT_ID, "noop", None).await;
        assert!(sender.calls().is_empty());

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
        assert_eq!(sender.calls(), vec!["answer_callback_query"]);
        assert_eq!(sender.answers(), vec![None]);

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
}
