//! Update handlers and the per-URL media pipeline.
//!
//! Split into per-concern modules: [`commands`] (the `/`-command executor),
//! [`urls`] (URL extraction + the bounded worker pool + send dispatch),
//! [`inline`] (debounced inline queries), [`callback`] (edit-before-forward
//! buttons) and [`statics`] (the shared process-wide stores). This module
//! holds the message entry point and the helpers the others share.

mod callback;
mod chat_action;
mod commands;
mod extract;
mod inline;
mod inline_cache_tokens;
mod inline_debounce;
pub(crate) mod page_select;
mod repair;
mod singleflight;
mod statics;
mod url_workers;
mod urls;

pub use callback::callback_query_handler;
pub use commands::register_commands;
pub use inline::inline_query_handler;
pub use inline_cache_tokens::InlineCacheTokens;
pub use inline_debounce::InlineDebounce;
pub(crate) use repair::{repair_lost_local_media, run_bounded};
pub use singleflight::SingleFlight;
/// The resolved `$DATA_DIR/task_queue.db` path, for the startup config line.
pub(crate) use statics::db_path;
pub use statics::{
    CHAT_STORE, CONFIG, DB, INLINE_CACHE_TOKENS, INLINE_DEBOUNCE, KEEP_ALIVE, LINK_CACHE,
    RATE_LIMITERS, SINGLEFLIGHT, TASK_QUEUE, TELEMETRY, URL_WORKERS,
};
pub use url_workers::UrlWorkerPool;

use crate::ctx::AppContext;
use crate::i18n::{Locale, resolve_locale, resolve_locale_from};
use crate::media_sender::MediaSender;
use commands::{Command, execute_command};
use extract::{extract_supported_urls, has_supported_url};
use teloxide::RequestError;
use teloxide::prelude::*;
use teloxide::types::{ChatId, Message, MessageId};
use teloxide::utils::command::BotCommands;
use url_workers::{EnqueueError, UrlJob};

static BOT_USERNAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Caches the bot's Telegram username at startup so group `/cmd@BotName`
/// invocations parse correctly.
pub(crate) fn set_bot_username(username: String) {
    let _ = BOT_USERNAME.set(username);
}

fn bot_username() -> &'static str {
    BOT_USERNAME.get().map(String::as_str).unwrap_or("")
}

/// True when `post` has a non-empty Telegram `file_id` for every media item
/// that this request will send (all items when `pages` is `None`, or every
/// resolved index when a `#p...` selection is present). Degraded entries (empty
/// `file_id`) still download/re-encode/upload and must therefore count against
/// the per-user fetch rate limit.
fn cached_has_usable_file_ids(
    post: &crate::link_cache::CachedPost,
    pages: Option<&page_select::PageSelection>,
) -> bool {
    if post.media.is_empty() {
        return false;
    }
    match pages {
        Some(sel) => {
            let indices = sel.resolve(post.media.len());
            !indices.is_empty()
                && indices.iter().all(|&i| {
                    post.media
                        .get(i)
                        .is_some_and(crate::link_cache::CachedMedia::has_file_id)
                })
        }
        None => post
            .media
            .iter()
            .all(crate::link_cache::CachedMedia::has_file_id),
    }
}

/// Non-admin per-user fetch throttle: consumes one fetch permit and replies
/// when exhausted. Returns `false` if throttled.
pub(crate) async fn check_user_fetch_limit(
    ctx: &AppContext<'_>,
    chat_id: i64,
    reply_to: MessageId,
    user_id: Option<i64>,
    locale: Locale,
) -> bool {
    let Some(uid) = user_id else {
        return true;
    };
    if ctx.config.admin_ids.contains(&uid) {
        return true;
    }
    if ctx.rate_limiters.try_acquire_user_fetch(uid).is_some() {
        log::debug!("user fetch throttled chat={chat_id} user={uid}");
        let _ = reply(
            ctx.sender,
            chat_id,
            reply_to,
            crate::tr!(locale, "common.rate_limited"),
        )
        .await;
        return false;
    }
    true
}

/// Reply to a message by id, keeping the reply decoration even if the
/// original was already deleted.
pub(crate) async fn reply(
    sender: &dyn MediaSender,
    chat_id: i64,
    reply_to: MessageId,
    text: impl Into<String>,
) -> Result<(), RequestError> {
    sender
        .send_message(ChatId(chat_id), text.into(), Some(reply_to), None)
        .await
        .map(|_| ())
}

/// Log prefix tying the whole lifecycle of one link (fetch → send → cache →
/// forward) together: the normalized cache key (`twitter:123…`, `pixiv:123`,
/// `bsky:handle/rkey`, `bilibili:123…`) instead of the raw URL, so logs stay
/// short and do not echo full user-submitted URLs at info level.
pub fn log_key(url: &str) -> String {
    x_media::site::cache_key(url).unwrap_or_else(|| "<unsupported>".to_string())
}

/// Makes user-supplied text (a display name, callback data, a channel handle)
/// fit one log line: newlines and other control characters are escaped, so a
/// crafted value cannot forge a second log entry or hide inside one. Tab is
/// kept — it cannot break the line.
pub(crate) fn log_escape(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.chars().any(|c| c.is_control() && c != '\t') {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c != '\t' && c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    std::borrow::Cow::Owned(out)
}

/// How long a caption edit may sleep before it gives up on retrying: the reply
/// (or button press) that carried the text is already consumed, so the update
/// must not stall the chat's queue behind a long flood-control wait — the user
/// is told to send it again instead.
const CAPTION_EDIT_MAX_RETRY_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether a caption edit landed.
enum EditOutcome {
    Applied,
    /// The API's reason, for the message the user gets.
    Failed(String),
}

/// Applies a caption edit, retrying once when the API names a short retryable
/// delay (`RetryAfter`/network/5xx). A failed edit used to be logged and
/// swallowed while the record was updated anyway: the user saw nothing, the
/// caption never changed, and the text they typed was gone. Callers report
/// [`EditOutcome::Failed`] instead.
async fn apply_caption_edit(
    sender: &dyn MediaSender,
    chat_id: ChatId,
    message_id: MessageId,
    caption: String,
) -> EditOutcome {
    let mut attempt = 0;
    loop {
        match sender
            .edit_message_caption(chat_id, message_id, caption.clone())
            .await
        {
            Ok(()) => return EditOutcome::Applied,
            Err(e) => {
                let reason = e.to_string();
                if reason
                    .to_ascii_lowercase()
                    .contains("message is not modified")
                {
                    return EditOutcome::Applied;
                }
                if attempt == 0
                    && let crate::send::Classification::Retryable { delay_seconds } =
                        crate::send::classify_request_error(&e)
                    && std::time::Duration::from_secs_f64(delay_seconds)
                        <= CAPTION_EDIT_MAX_RETRY_WAIT
                {
                    attempt = 1;
                    log::debug!(
                        "caption edit failed chat={} msg={} ({}), retrying once",
                        chat_id.0,
                        message_id.0,
                        log_escape(&reason)
                    );
                    tokio::time::sleep(std::time::Duration::from_secs_f64(delay_seconds)).await;
                    continue;
                }
                log::error!(
                    "edit_message_caption failed chat={} msg={}: {}",
                    chat_id.0,
                    message_id.0,
                    log_escape(&reason)
                );
                return EditOutcome::Failed(reason);
            }
        }
    }
}

/// Loads the chat's settings and a live edit-before-forward prompt, lazily
/// dropping an expired record if it has aged past `edit_message_ttl`. Shared by
/// reply-to-prompt edits and template-button callbacks so both enforce the exact
/// same expiry semantics.
pub(super) async fn load_live_prompt(
    ctx: &AppContext<'_>,
    chat_id: i64,
    prompt_message_id: i64,
) -> (crate::state::ChatData, Option<crate::state::EditMessage>) {
    let (chat_data, edit) = ctx
        .chat_store
        .get_with_edit_message(chat_id, prompt_message_id)
        .await;
    let Some(edit) = edit else {
        return (chat_data, None);
    };
    if edit.is_expired(crate::db::unix_now(), ctx.config.edit_message_ttl) {
        let _ = ctx
            .chat_store
            .remove_edit_message(chat_id, prompt_message_id)
            .await;
        return (chat_data, None);
    }
    (chat_data, Some(edit))
}

/// Edit-before-forward: a reply to the prompt swaps the caption of the first
/// forwarded message. Returns true when the message was consumed as an edit.
/// Body of [`message_handler`]'s edit branch, without teloxide update types so
/// it can be driven by tests.
async fn edit_message_handler(
    ctx: &AppContext<'_>,
    chat_id: i64,
    reply_to_message_id: i64,
    text: &str,
    user_lang: Option<&str>,
) -> bool {
    let (chat_data, Some(edit)) = load_live_prompt(ctx, chat_id, reply_to_message_id).await else {
        return false;
    };
    let locale = resolve_locale_from(chat_data.language, user_lang, ctx.config.default_language);
    let Some(first_forward_id) = edit.forward_message_ids.first() else {
        return false;
    };
    let link = format!(
        "<a href=\"{0}\">{1}</a>",
        html_escape::encode_double_quoted_attribute(&edit.url),
        html_escape::encode_text(text)
    );
    let new_text = if edit.template.is_empty() {
        link
    } else {
        chat_data
            .template
            .get(&edit.template)
            .map(|template| template.replace("[]", &link))
            .unwrap_or(link)
    };
    let new_text = x_media::site::truncate_caption(&new_text);
    match apply_caption_edit(
        ctx.sender,
        ChatId(chat_id),
        MessageId(*first_forward_id as i32),
        new_text.clone(),
    )
    .await
    {
        EditOutcome::Applied => {
            if let Ok((fresh_data, Some((updated, ())), true)) = ctx
                .chat_store
                .update_edit_message(chat_id, reply_to_message_id, |_, record| {
                    record.current_caption = new_text;
                })
                .await
            {
                let (card_text, keyboard) = crate::send::render_edit_card(
                    locale,
                    ctx.config.edit_message_ttl,
                    &fresh_data,
                    &updated,
                );
                let _ = ctx
                    .sender
                    .edit_message_text(
                        ChatId(chat_id),
                        MessageId(reply_to_message_id as i32),
                        card_text,
                        Some(keyboard),
                    )
                    .await;
            }
            log::info!(
                "edit-before-forward: caption swapped on message {first_forward_id} for prompt {reply_to_message_id}"
            );
        }
        // The reply was a caption for this prompt, so it stays consumed either
        // way — but the user is told the swap failed instead of losing it
        // silently (and can send it again).
        EditOutcome::Failed(reason) => {
            let _ = reply(
                ctx.sender,
                chat_id,
                MessageId(reply_to_message_id as i32),
                crate::tr!(
                    locale,
                    "edit_before_forward.caption_update_failed",
                    reason = reason
                ),
            )
            .await;
        }
    }
    true
}

fn message_text_preview(message: &Message) -> std::borrow::Cow<'_, str> {
    message
        .text()
        .map(|t| {
            let end = t.floor_char_boundary(120.min(t.len()));
            log_escape(&t[..end])
        })
        .unwrap_or_else(|| std::borrow::Cow::Borrowed("<no text>"))
}

/// The `dptree` entry point: builds the process-wide context around the bot
/// the dispatcher handed us and delegates to [`handle_message`].
pub async fn message_handler(bot: Bot, message: Message) -> Result<(), RequestError> {
    handle_message(&AppContext::from_statics(&bot), message).await
}

/// Body of [`message_handler`], taking its context. Every branch here — the
/// edit-reply interception, the command path, the private-chat link enqueue and
/// the group hint — is driven directly through [`AppContext`] without a
/// concrete `Bot`.
pub(crate) async fn handle_message(
    ctx: &AppContext<'_>,
    message: Message,
) -> Result<(), RequestError> {
    let user_id = message.from.as_ref().map(|from| from.id.0 as i64);
    if !ctx.config.is_allowed(Some(message.chat.id.0), user_id) {
        log::debug!(
            "ignoring message from unauthorized chat={} user={user_id:?}",
            message.chat.id
        );
        return respond(());
    }
    let is_private = message.chat.is_private();
    // Per-request detail: who and where at `debug`; the message text itself is
    // user data and only ever appears at `trace`, so a `debug` log can be
    // shared without leaking what people pasted. Guarded so `info` avoids
    // eager String allocations and control-char scans on every message.
    if log::log_enabled!(log::Level::Debug) {
        let sender = message
            .from
            .as_ref()
            .map(|from| from.full_name())
            .unwrap_or_else(|| "unknown".to_string());
        log::debug!(
            "message from {} in {} (private={is_private})",
            log_escape(&sender),
            message.chat.id
        );
    }
    if log::log_enabled!(log::Level::Trace) {
        log::trace!("message text: {}", message_text_preview(&message));
    }
    let user_lang = message
        .from
        .as_ref()
        .and_then(|from| from.language_code.as_deref());
    // URL/edit flows only run in private chats; commands run in any chat.
    if is_private
        && let Some(reply) = message.reply_to_message()
        && let Some(text) = message.text()
        && edit_message_handler(ctx, message.chat.id.0, reply.id.0 as i64, text, user_lang).await
    {
        return respond(());
    }
    if let Some(text) = message.text()
        && let Ok(command) = Command::parse(text, bot_username())
    {
        // The command name is what the operator needs at `debug`; its argument
        // may be a user-supplied URL, which stays at `trace`.
        log::debug!(
            "command from {}: {}",
            message.chat.id,
            log_escape(text.split_whitespace().next().unwrap_or("<empty>"))
        );
        if log::log_enabled!(log::Level::Trace) {
            log::trace!("command text: {}", message_text_preview(&message));
        }
        execute_command(ctx, &message, command).await?;
        return respond(());
    }
    if is_private {
        // Only links a site adapter claims: an unsupported URL never gets a
        // media message, so enqueuing it would spend a queue slot, a worker
        // wake-up and (through `run_with_chat_action`) a Telegram call on
        // nothing. Same test the group branch below makes for its hint.
        let urls = extract_supported_urls(&message);
        if !urls.is_empty() && log::log_enabled!(log::Level::Debug) {
            // Debug only, and echo the normalized keys instead of the raw URLs.
            let keys: Vec<&str> = urls.iter().map(|u| u.cache_key.as_str()).collect();
            log::debug!("queuing {} supported URL(s): {keys:?}", urls.len());
        }
        let chat_id = message.chat.id.0;
        let reply_to_message_id = message.id.0 as i64;
        let single_url_message = urls.len() == 1;
        let mut resolved_locale = None;
        for extracted in urls {
            let url = extracted.url;
            let key = extracted.cache_key;
            let pages = extracted.pages;
            let cached = ctx.link_cache.get(&key, ctx.config.link_cache_ttl).await;
            // Only a single non-degraded full cache hit in a message skips the
            // per-user fetch throttle. Degraded cache hits still download/upload,
            // and multi-link or `#p...` slice bursts must not bypass throttling.
            let bypass_rate_limit = single_url_message
                && pages.is_none()
                && cached
                    .as_ref()
                    .is_some_and(|post| cached_has_usable_file_ids(post, pages.as_ref()));
            if !bypass_rate_limit {
                let locale = match resolved_locale {
                    Some(locale) => locale,
                    None => {
                        let locale = resolve_locale(ctx, chat_id, user_lang).await;
                        resolved_locale = Some(locale);
                        locale
                    }
                };
                if !check_user_fetch_limit(ctx, chat_id, message.id, user_id, locale).await {
                    break;
                }
            }
            let job = UrlJob {
                chat_id,
                reply_to_message_id,
                url,
                cache_key: key,
                cached,
                pages,
                user_lang: user_lang.map(str::to_string),
            };
            match ctx.url_workers.enqueue(job) {
                Ok(()) => {}
                Err(EnqueueError::Full) => {
                    log::warn!("url worker queue full; applying backpressure chat={chat_id}");
                    let locale = match resolved_locale {
                        Some(locale) => locale,
                        None => resolve_locale(ctx, chat_id, user_lang).await,
                    };
                    let _ = reply(
                        ctx.sender,
                        chat_id,
                        message.id,
                        crate::tr!(locale, "common.queue_busy"),
                    )
                    .await;
                    break;
                }
                Err(EnqueueError::NotStarted) => {
                    log::warn!("url workers not started; dropping link");
                    break;
                }
                Err(EnqueueError::Stopped) => {
                    log::warn!("url workers stopped; dropping link");
                    break;
                }
            }
        }
    } else if (message.chat.is_group() || message.chat.is_supergroup())
        && has_supported_url(&message)
    {
        // A supported link in a group used to be dropped in silence, which
        // reads as a broken bot (the command menu is registered globally, so
        // the expectation is there). Unsupported links stay ignored; the hint
        // names the two paths that do work. Channels are excluded — the reply
        // would be posted into the channel itself.
        let locale = resolve_locale(ctx, message.chat.id.0, user_lang).await;
        let _ = reply(
            ctx.sender,
            message.chat.id.0,
            message.id,
            crate::tr!(locale, "hints.group_link_only"),
        )
        .await;
    }
    respond(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::test_support::{
        FORWARDED_ID, MessageBuilder, PROMPT_ID, TestStores, api_error, seed_prompt,
    };
    use crate::media_sender::test_support::{MockSender, Outcome};
    use teloxide::RequestError;

    /// The Telegram wording the mocks answer with: a message the bot cannot
    /// edit (the prompt was deleted).
    const API_ERROR: &str = "Bad Request: message not found";

    #[test]
    fn log_escape_cannot_forge_a_second_log_line() {
        let forged = log_escape("alice\nINFO injected entry");
        assert!(!forged.contains('\n'), "no raw newline may survive");
        assert!(
            forged.contains("\\n"),
            "the break stays visible as an escape"
        );
        // The common case (clean input) borrows — logging must not allocate.
        assert!(matches!(
            log_escape("plain text"),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    #[tokio::test]
    async fn a_reply_to_an_expired_prompt_is_not_edited() {
        // 90 000 s ago: past the TTL under any config a test can hold.
        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "tpl", crate::db::unix_now() - 90_000).await;

        let consumed = edit_message_handler(&ctx, 1, PROMPT_ID, "new caption", None).await;

        assert!(!consumed, "an expired prompt must not consume the reply");
        assert!(
            sender.captions().is_empty(),
            "no caption edit may reach a dead prompt"
        );
        assert!(
            stores
                .chat_store()
                .get_edit_message(1, PROMPT_ID)
                .await
                .is_none(),
            "the stale record must be dropped for good"
        );
    }

    #[tokio::test]
    async fn reply_to_a_prompt_swaps_the_caption_through_its_template() {
        let sender = MockSender::ok(vec![Outcome::EditOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "tpl", crate::db::unix_now()).await;

        let consumed = edit_message_handler(&ctx, 1, PROMPT_ID, "new caption", None).await;

        assert!(consumed, "a reply to the prompt must be consumed");
        assert_eq!(
            sender.captions(),
            vec!["<b><a href=\"https://x.com/u/status/1\">new caption</a></b>"]
        );
    }

    #[tokio::test]
    async fn reply_text_and_url_are_escaped_into_the_caption() {
        let sender = MockSender::ok(vec![Outcome::EditOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;

        edit_message_handler(&ctx, 1, PROMPT_ID, "<script>alert(1)</script>", None).await;

        // No raw markup from user text may reach the HTML caption.
        assert_eq!(
            sender.captions(),
            vec!["<a href=\"https://x.com/u/status/1\">&lt;script&gt;alert(1)&lt;/script&gt;</a>"]
        );
    }

    #[tokio::test]
    async fn a_failed_caption_swap_is_reported_and_consumed() {
        // The script is per call, in order: the edit fails, the notice follows.
        let sender = MockSender::scripted(vec![Outcome::EditErr, Outcome::MessageOk], || {
            api_error(API_ERROR)
        });
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "tpl", crate::db::unix_now()).await;

        // The edit failed (message deleted etc.); the reply must still be
        // swallowed instead of being treated as a link to fetch — and the user
        // must be told, because the text they sent is gone either way.
        assert!(edit_message_handler(&ctx, 1, PROMPT_ID, "new caption", None).await);
        assert_eq!(sender.calls(), vec!["edit_message_caption", "send_message"]);
        let notice = sender.messages().join(" ");
        assert!(notice.contains("Could not update the caption"), "{notice}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_short_retryable_caption_failure_is_retried_once() {
        use teloxide::types::Seconds;
        // A one-second flood-control wait is worth honouring: the retry lands
        // and the user never hears about it.
        let sender = MockSender::scripted(vec![Outcome::EditErr, Outcome::EditOk], || {
            RequestError::RetryAfter(Seconds::from_seconds(1))
        });
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "tpl", crate::db::unix_now()).await;

        assert!(edit_message_handler(&ctx, 1, PROMPT_ID, "new caption", None).await);
        assert_eq!(
            sender.calls(),
            vec![
                "edit_message_caption",
                "edit_message_caption",
                "edit_message_text"
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_retryable_caption_failure_is_not_retried() {
        use teloxide::types::Seconds;
        // A minute-long wait must not stall the chat's update queue behind it:
        // the user is told to send the caption again instead.
        let sender = MockSender::scripted(vec![Outcome::EditErr, Outcome::MessageOk], || {
            RequestError::RetryAfter(Seconds::from_seconds(60))
        });
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "tpl", crate::db::unix_now()).await;

        assert!(edit_message_handler(&ctx, 1, PROMPT_ID, "new caption", None).await);
        assert_eq!(sender.calls(), vec!["edit_message_caption", "send_message"]);
    }

    #[tokio::test]
    async fn reply_to_an_unrelated_message_is_not_consumed() {
        let sender = MockSender::empty();
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);

        // No prompt record for that message id → the reply runs the normal
        // (URL/command) path instead.
        assert!(!edit_message_handler(&ctx, 1, PROMPT_ID, "hello", None).await);
        assert!(sender.calls().is_empty());
    }

    /// A reply driven through the real message entry point into a real `Bot`:
    /// the routing (reply-to-prompt → caption swap, before the command and URL
    /// branches) and the request teloxide builds.
    #[tokio::test]
    async fn a_prompt_reply_reaches_the_api_as_a_caption_edit() {
        use crate::media_sender::test_support::fake_api::FakeApi;
        use teloxide::Bot;

        let api = FakeApi::start().await;
        let bot = Bot::new("42:TEST").set_api_url(api.url());
        let stores = TestStores::new();
        let ctx = stores.ctx(&bot);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;
        let message = MessageBuilder::private(1, "new caption")
            .id(PROMPT_ID + 1)
            .user(5)
            .reply_to(PROMPT_ID, "prompt")
            .build();

        handle_message(&ctx, message).await.unwrap();

        assert_eq!(api.methods(), vec!["EditMessageCaption", "EditMessageText"]);
        let body = api.body("EditMessageCaption");
        assert_eq!(body["chat_id"], 1);
        assert_eq!(body["message_id"], FORWARDED_ID);
        assert_eq!(
            body["caption"],
            "<a href=\"https://x.com/u/status/1\">new caption</a>"
        );

        // The other branch of the same entry point: a supported link in a group
        // gets the one explanatory reply (the link pipeline is private-chat only,
        // and dropping it in silence reads as a broken bot).
        let group = MessageBuilder::group(-100, "https://x.com/u/status/1")
            .user(5)
            .url_entity(0, 24)
            .build();

        handle_message(&ctx, group).await.unwrap();

        assert_eq!(
            api.methods(),
            vec!["EditMessageCaption", "EditMessageText", "SendMessage"]
        );
        assert_eq!(
            api.body("SendMessage")["text"],
            crate::tr!(Locale::En, "hints.group_link_only")
        );

        // A channel stays silent: the hint reply would be posted into the
        // channel itself, so the same link must produce no further call.
        let channel = MessageBuilder::channel(-1001234567890, "https://x.com/u/status/1")
            .id(3)
            .url_entity(0, 24)
            .build();

        handle_message(&ctx, channel).await.unwrap();

        assert_eq!(
            api.methods(),
            vec!["EditMessageCaption", "EditMessageText", "SendMessage"],
            "a channel must not get the group hint"
        );

        // And an *unsupported* link in a group stays silent too: the hint is
        // for links a site adapter claims (the branch's own filter).
        let unsupported = MessageBuilder::group(-100, "https://example.com/x")
            .id(4)
            .url_entity(0, 19)
            .build();

        handle_message(&ctx, unsupported).await.unwrap();

        assert_eq!(
            api.methods(),
            vec!["EditMessageCaption", "EditMessageText", "SendMessage"],
            "an unsupported link must not get the hint"
        );
    }

    #[tokio::test]
    async fn edit_message_handler_caps_caption_to_telegram_limit() {
        let sender = MockSender::ok(vec![Outcome::EditOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "tpl", crate::db::unix_now()).await;

        let long_reply = "字".repeat(1200);
        assert!(edit_message_handler(&ctx, 1, PROMPT_ID, &long_reply, None).await);
        let caption = &sender.captions()[0];
        assert!(
            caption.encode_utf16().count() <= x_media::site::MAX_CAPTION_CHARS,
            "caption exceeded 1024 UTF-16 units: {}",
            caption.encode_utf16().count()
        );
        assert!(caption.ends_with("</b>"), "balanced closing tag: {caption}");
    }

    #[tokio::test(start_paused = true)]
    async fn allowlist_drops_unauthorized_and_throttles_uncached_link_bursts() {
        let sender = MockSender::ok(vec![Outcome::MessageOk]);
        let mut stores = TestStores::new();
        stores.config_mut().allowed_users = vec![500];
        let ctx = stores.ctx(&sender);

        let unauthorized = MessageBuilder::private(999, "/help")
            .id(1)
            .user(999)
            .build();
        handle_message(&ctx, unauthorized).await.unwrap();
        assert!(
            sender.calls().is_empty(),
            "unauthorized user must be ignored"
        );

        // Authorized non-admin user (unique high user_id so parallel tests do
        // not share its bucket): 10 uncached links pass, 11th triggers reply.
        let allowed_link = |idx: i64| {
            MessageBuilder::private(500, "https://x.com/u/status/1")
                .id(idx)
                .user(500)
                .url_entity(0, 24)
                .build()
        };
        for i in 1..=10 {
            handle_message(&ctx, allowed_link(i)).await.unwrap();
        }
        assert!(sender.messages().is_empty());
        handle_message(&ctx, allowed_link(11)).await.unwrap();
        assert_eq!(sender.messages().len(), 1);
        assert!(sender.messages()[0].contains("Too many requests"));
    }

    #[tokio::test(start_paused = true)]
    async fn private_links_enqueue_jobs_and_cache_hits_and_admins_bypass_rate_limit() {
        use crate::ctx::test_support::cached_photo;
        use std::sync::Arc;

        let sender = MockSender::ok(vec![Outcome::MessageOk]);
        let mut stores = TestStores::new();
        stores.config_mut().admin_ids = vec![900];
        let ctx = stores.ctx(&sender);

        let received = Arc::new(parking_lot::Mutex::new(
            Vec::<(String, bool, Option<String>)>::new(),
        ));
        let notify = Arc::new(tokio::sync::Notify::new());
        {
            let received = Arc::clone(&received);
            let notify = Arc::clone(&notify);
            ctx.url_workers
                .start_with(move |job| {
                    let received = Arc::clone(&received);
                    let notify = Arc::clone(&notify);
                    async move {
                        received
                            .lock()
                            .push((job.cache_key, job.cached.is_some(), job.user_lang));
                        notify.notify_one();
                    }
                })
                .await;
        }

        // 1. Exhaust user 600's 10-fetch burst with uncached links; 11th uncached is throttled.
        for i in 1..=10 {
            let msg = MessageBuilder::private(600, "https://x.com/u/status/1")
                .id(i)
                .user_lang(600, "zh-CN")
                .url_entity(0, 24)
                .build();
            handle_message(&ctx, msg).await.unwrap();
            notify.notified().await;
        }
        assert_eq!(received.lock().len(), 10);
        assert_eq!(
            received.lock()[0],
            ("twitter:1".into(), false, Some("zh-CN".into()))
        );

        // 2. A cached link for the already-throttled user 600 still enqueues with cached=Some.
        stores.link_cache().put("twitter:2", &cached_photo()).await;
        let cached_msg = MessageBuilder::private(600, "https://x.com/u/status/2")
            .id(11)
            .user(600)
            .url_entity(0, 24)
            .build();
        handle_message(&ctx, cached_msg).await.unwrap();
        notify.notified().await;
        assert_eq!(received.lock().last().unwrap().0, "twitter:2");
        assert!(received.lock().last().unwrap().1);
        assert!(sender.messages().is_empty());

        // 3. Admin user 900 bypasses per-user rate limit past 10 uncached links.
        for i in 1..=12 {
            let msg = MessageBuilder::private(900, "https://x.com/u/status/3")
                .id(100 + i)
                .user(900)
                .url_entity(0, 24)
                .build();
            handle_message(&ctx, msg).await.unwrap();
            notify.notified().await;
        }
        assert_eq!(received.lock().len(), 23);
        assert!(sender.messages().is_empty());

        // 4. Unsupported URL enqueues nothing.
        let unsupported = MessageBuilder::private(900, "https://example.com/nope")
            .id(200)
            .user(900)
            .url_entity(0, 24)
            .build();
        handle_message(&ctx, unsupported).await.unwrap();
        assert_eq!(received.lock().len(), 23);

        ctx.url_workers.stop().await;
    }

    #[test]
    fn cached_has_usable_file_ids_detects_degraded_and_partial_entries() {
        use crate::ctx::test_support::cached_photo;
        use crate::link_cache::{CachedMedia, CachedMediaKind};

        let mut post = cached_photo();
        assert!(cached_has_usable_file_ids(&post, None));

        // Fully degraded entry (empty file_id) is not usable without rate limiting.
        post.media[0].file_id.clear();
        assert!(!cached_has_usable_file_ids(&post, None));

        // Partial entry: page 1 has file_id, page 2 is degraded.
        post.media = vec![
            CachedMedia::new(
                CachedMediaKind::Photo,
                "file-1",
                "https://example.com/1.jpg",
            ),
            CachedMedia::new(CachedMediaKind::Photo, "", "https://example.com/2.jpg"),
        ];
        assert!(!cached_has_usable_file_ids(&post, None));
        assert!(cached_has_usable_file_ids(
            &post,
            page_select::PageSelection::parse("#p1").as_ref()
        ));
        assert!(!cached_has_usable_file_ids(
            &post,
            page_select::PageSelection::parse("#p2").as_ref()
        ));
        assert!(!cached_has_usable_file_ids(
            &post,
            page_select::PageSelection::parse("#p1-2").as_ref()
        ));
        assert!(!cached_has_usable_file_ids(
            &post,
            page_select::PageSelection::parse("#p9").as_ref()
        ));

        post.media.clear();
        assert!(!cached_has_usable_file_ids(&post, None));
    }

    #[tokio::test(start_paused = true)]
    async fn degraded_cache_and_page_slice_bursts_are_rate_limited() {
        use crate::ctx::test_support::cached_photo;
        use crate::link_cache::{CachedMedia, CachedMediaKind};

        let sender = MockSender::ok(vec![Outcome::MessageOk, Outcome::MessageOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);

        let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        ctx.url_workers
            .start_with(move |job| {
                let done_tx = done_tx.clone();
                async move {
                    let _ = done_tx.send(job.cache_key);
                }
            })
            .await;

        // 1. Degraded cache hit (empty file_id) must NOT bypass rate limit.
        let mut degraded = cached_photo();
        degraded.media[0].file_id.clear();
        stores.link_cache().put("twitter:10", &degraded).await;

        for i in 1..=10 {
            let msg = MessageBuilder::private(700, "https://x.com/u/status/1")
                .id(i)
                .user(700)
                .url_entity(0, 24)
                .build();
            handle_message(&ctx, msg).await.unwrap();
            assert_eq!(done_rx.recv().await.as_deref(), Some("twitter:1"));
        }
        let degraded_msg = MessageBuilder::private(700, "https://x.com/u/status/10")
            .id(11)
            .user(700)
            .url_entity(0, 25)
            .build();
        handle_message(&ctx, degraded_msg).await.unwrap();
        assert!(
            done_rx.try_recv().is_err(),
            "degraded hit must be throttled"
        );
        assert_eq!(sender.messages().len(), 1);
        assert!(sender.messages()[0].contains("Too many requests"));

        // 2. A message with 10 `#p...` slices of a fully-cached post must consume
        //    the user's fetch burst so subsequent slices cannot bypass throttling.
        let mut multi_page = cached_photo();
        multi_page.url = "https://www.pixiv.net/artworks/42".into();
        multi_page.media = (1..=12)
            .map(|p| {
                CachedMedia::new(
                    CachedMediaKind::Photo,
                    format!("file-{p}"),
                    format!("https://i.pximg.net/img-original/{p}.jpg"),
                )
            })
            .collect();
        stores.link_cache().put("pixiv:42", &multi_page).await;

        let slices: Vec<String> = (1..=10)
            .map(|p| format!("https://www.pixiv.net/artworks/42#p{p}"))
            .collect();
        let text = slices.join(" ");
        let mut builder = MessageBuilder::private(701, &text).id(20).user(701);
        let mut offset = 0usize;
        for (idx, slice) in slices.iter().enumerate() {
            let len = slice.encode_utf16().count();
            builder = builder.url_entity(offset, len);
            offset += len;
            if idx + 1 < slices.len() {
                offset += 1;
            }
        }
        handle_message(&ctx, builder.build()).await.unwrap();
        for _ in 0..10 {
            assert_eq!(done_rx.recv().await.as_deref(), Some("pixiv:42"));
        }
        assert_eq!(sender.messages().len(), 1);

        // Next `#p11` slice for user 701 must be rate-limited immediately.
        let overflow_slice = "https://www.pixiv.net/artworks/42#p11";
        let overflow_msg = MessageBuilder::private(701, overflow_slice)
            .id(21)
            .user(701)
            .url_entity(0, overflow_slice.encode_utf16().count())
            .build();
        handle_message(&ctx, overflow_msg).await.unwrap();
        assert!(done_rx.try_recv().is_err());
        assert_eq!(sender.messages().len(), 2);
        assert!(sender.messages()[1].contains("Too many requests"));

        ctx.url_workers.stop().await;
    }

    #[tokio::test]
    async fn full_url_worker_queue_replies_busy_without_blocking() {
        let sender = MockSender::ok(vec![Outcome::MessageOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);

        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        ctx.url_workers
            .start_with_capacity(1, move |_job| {
                let entered_tx = entered_tx.clone();
                let mut release_rx = release_rx.clone();
                async move {
                    let _ = entered_tx.send(());
                    let _ = release_rx.wait_for(|&done| done).await;
                }
            })
            .await;

        let dummy_job = |n: usize| UrlJob {
            chat_id: 1,
            reply_to_message_id: n as i64,
            url: format!("https://x.com/u/status/{n}"),
            cache_key: format!("twitter:{n}"),
            cached: None,
            pages: None,
            user_lang: None,
        };
        for i in 0..url_workers::URL_WORKERS {
            ctx.url_workers.enqueue(dummy_job(i)).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx.recv())
                .await
                .expect("worker must dequeue job")
                .unwrap();
        }
        // Fill the single queued buffer slot.
        ctx.url_workers.enqueue(dummy_job(99)).unwrap();
        assert_eq!(ctx.url_workers.status(), (true, 1));

        // Incoming private message must fail fast with a busy reply instead of blocking.
        let msg = MessageBuilder::private(800, "https://x.com/u/status/123")
            .id(1)
            .user(800)
            .url_entity(0, 26)
            .build();
        tokio::time::timeout(std::time::Duration::from_secs(1), handle_message(&ctx, msg))
            .await
            .expect("handle_message must not block when the URL queue is full")
            .unwrap();
        assert_eq!(
            sender.messages(),
            vec![crate::tr!(Locale::En, "common.queue_busy")]
        );

        let _ = release_tx.send(true);
        ctx.url_workers.stop().await;
    }
}
