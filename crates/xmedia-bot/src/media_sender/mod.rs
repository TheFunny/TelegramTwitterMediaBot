//! Send abstraction: the message-sending surface [`send`](crate::send)
//! needs, so the send pipeline can be tested with a scripted mock instead of
//! a live teloxide `Bot`.

use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;
use teloxide::RequestError;
use teloxide::prelude::Requester;
use teloxide::prelude::*;
use teloxide::types::{
    CallbackQueryId, ChatAction, ChatId, ChatMember, ChatMemberKind, InlineKeyboardMarkup,
    InlineQueryId, InlineQueryResult, InlineQueryResultsButton, InputFile, InputMedia, Message,
    MessageId, ParseMode, Recipient, ReplyParameters, ThreadId, UserId,
};

/// Delivery options for [`MediaSender::answer_inline_query`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InlineAnswerOptions {
    pub cache_time: u32,
    pub is_personal: bool,
    pub button: Option<InlineQueryResultsButton>,
}

/// Optional delivery controls shared by media sends and message copies
/// (Forum Topic routing and silent delivery).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ForwardOptions {
    pub thread_id: Option<i32>,
    pub disable_notification: bool,
}

/// Result of verifying whether a Telegram target can be bound as a chat's
/// forward destination (channel or supergroup Forum Topic) for `sender_id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChannelValidation {
    Valid {
        channel_id: i64,
        title: Option<String>,
    },
    NotChannel,
    NotForum,
    SenderNotAdmin,
    BotCannotPost,
}

/// Bot's own Telegram user id, populated from startup `get_me()` (or lazily on
/// first `validate_forward_channel` call if startup `get_me()` failed).
static BOT_ID: OnceLock<UserId> = OnceLock::new();

/// Caches the bot's Telegram user id once known (startup `get_me()`).
pub(crate) fn set_bot_id(id: UserId) {
    let _ = BOT_ID.set(id);
}

async fn resolve_bot_id<F, Fut>(slot: &OnceLock<UserId>, fetch: F) -> Result<UserId, RequestError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<UserId, RequestError>>,
{
    if let Some(&id) = slot.get() {
        return Ok(id);
    }
    let id = fetch().await?;
    let _ = slot.set(id);
    Ok(id)
}

/// True when `member` holds group/supergroup owner or administrator status.
pub(crate) fn is_chat_admin_member(member: &ChatMember) -> bool {
    matches!(
        member.kind,
        ChatMemberKind::Owner(_) | ChatMemberKind::Administrator(_)
    )
}

/// Boxed, `Send` future returned by a [`MediaSender`] method (`async fn` in
/// traits is not dyn-compatible).
type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The message-sending surface the send pipeline uses. The production
/// implementation is teloxide's [`Bot`]; tests inject a scripted mock to
/// cover the fallback and classification logic without touching the
/// Telegram API.
pub trait MediaSender: Send + Sync {
    /// Sends a media group, optionally replying to `reply_to` and applying
    /// [`ForwardOptions`] (forum topic / silent notification).
    fn send_media_group(
        &self,
        chat_id: ChatId,
        reply_to: Option<MessageId>,
        opts: ForwardOptions,
        items: Vec<InputMedia>,
    ) -> BoxFuture<'_, Result<Vec<Message>, RequestError>>;

    /// Sends a lone animation, optionally replying to `reply_to`.
    fn send_animation<'a>(
        &'a self,
        chat_id: ChatId,
        reply_to: Option<MessageId>,
        opts: ForwardOptions,
        caption: &'a str,
        spoiler: bool,
        file: InputFile,
    ) -> BoxFuture<'a, Result<Message, RequestError>>;

    /// Sends a single file as a document (used for >20:1 tall photos and
    /// single-photo lossless original delivery).
    fn send_document<'a>(
        &'a self,
        chat_id: ChatId,
        reply_to: Option<MessageId>,
        opts: ForwardOptions,
        caption: Option<&'a str>,
        file: InputFile,
    ) -> BoxFuture<'a, Result<Message, RequestError>>;

    /// Copies messages between chats (forward to channel / forum topic).
    fn copy_messages(
        &self,
        to: ChatId,
        from: ChatId,
        ids: Vec<MessageId>,
        opts: ForwardOptions,
    ) -> BoxFuture<'_, Result<Vec<MessageId>, RequestError>>;

    /// Sends a plain text message, optionally replying to `reply_to` and
    /// attaching `reply_markup`. Returns the sent message's id: the bot only
    /// ever needs that (the edit-before-forward prompt's record is keyed by
    /// it), and returning the whole `Message` would force every test mock to
    /// construct one.
    fn send_message(
        &self,
        chat_id: ChatId,
        text: String,
        reply_to: Option<MessageId>,
        reply_markup: Option<InlineKeyboardMarkup>,
    ) -> BoxFuture<'_, Result<i64, RequestError>>;

    /// Sends an HTML-formatted plain message.
    fn send_html_message(
        &self,
        chat_id: ChatId,
        text: String,
        reply_to: Option<MessageId>,
    ) -> BoxFuture<'_, Result<i64, RequestError>>;

    /// Answers an inline query with `results` and [`InlineAnswerOptions`]
    /// (`cache_time`, `is_personal`, and optional top-of-results button). An
    /// empty `results` answers *empty*, which is a real answer: it stops the
    /// client spinning and lets Telegram show the button when present.
    fn answer_inline_query(
        &self,
        id: InlineQueryId,
        results: Vec<InlineQueryResult>,
        opts: InlineAnswerOptions,
    ) -> BoxFuture<'_, Result<(), RequestError>>;

    /// Answers a callback query, optionally with a toast `text` shown to the
    /// user who pressed the button.
    fn answer_callback_query(
        &self,
        id: CallbackQueryId,
        text: Option<String>,
    ) -> BoxFuture<'_, Result<(), RequestError>>;

    /// Rewrites a message's text and inline keyboard (`None` clears the
    /// keyboard, e.g. when expiring a prompt; `Some(markup)` updates the
    /// interactive edit-before-forward panel in place).
    fn edit_message_text(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
        text: String,
        reply_markup: Option<InlineKeyboardMarkup>,
    ) -> BoxFuture<'_, Result<(), RequestError>>;

    /// Rewrites a message's caption, always with HTML parse mode (every caller
    /// in this bot renders escaped HTML: templates and edit-before-forward
    /// links).
    fn edit_message_caption(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
        caption: String,
    ) -> BoxFuture<'_, Result<(), RequestError>>;

    /// Deletes a message (the edit-before-forward prompt after a forward).
    fn delete_message(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
    ) -> BoxFuture<'_, Result<(), RequestError>>;

    /// Sets the chat's "typing / uploading …" indicator (cosmetic).
    fn send_chat_action(
        &self,
        chat_id: ChatId,
        action: ChatAction,
    ) -> BoxFuture<'_, Result<(), RequestError>>;

        /// Checks whether `user_id` is an owner or administrator of `chat_id`.
    fn is_chat_admin(
        &self,
        chat_id: ChatId,
        user_id: UserId,
    ) -> BoxFuture<'_, Result<bool, RequestError>>;

    /// Verifies that `channel` is a Telegram channel (or forum supergroup when
    /// `require_forum` is set or targeting a forum's General topic) where
    /// `sender_id` is an administrator and this bot can post.
    fn validate_forward_channel(
        &self,
        channel: Recipient,
        require_forum: bool,
        sender_id: UserId,
    ) -> BoxFuture<'_, Result<ChannelValidation, RequestError>>;
}

/// Telegram's `answerCallbackQuery.text` limit (characters). Sending a longer
/// toast fails with HTTP 400 and drops the user's feedback completely.
const MAX_CALLBACK_TOAST_CHARS: usize = 200;

/// Truncates callback toast text to at most [`MAX_CALLBACK_TOAST_CHARS`]
/// Unicode scalar values (appending `…` when truncated).
fn truncate_callback_toast(text: String) -> String {
    if text.chars().count() <= MAX_CALLBACK_TOAST_CHARS {
        return text;
    }
    let mut out: String = text.chars().take(MAX_CALLBACK_TOAST_CHARS - 1).collect();
    out.push('…');
    out
}

impl MediaSender for Bot {
    fn send_media_group(
        &self,
        chat_id: ChatId,
        reply_to: Option<MessageId>,
        opts: ForwardOptions,
        items: Vec<InputMedia>,
    ) -> BoxFuture<'_, Result<Vec<Message>, RequestError>> {
        Box::pin(async move {
            // Pace media sends per chat (one token per item) and against the
            // bot-wide budget so bursts do not trip Telegram's flood control.
            crate::handlers::RATE_LIMITERS
                .acquire_chat_and_global(chat_id.0, items.len() as f64)
                .await;
            // `<Bot as Requester>::` disambiguates from this trait's same-named
            // method (teloxide's API lives in the `Requester` trait).
            let mut request = <Bot as Requester>::send_media_group(self, chat_id, items);
            if let Some(reply_to) = reply_to {
                request = request
                    .reply_parameters(ReplyParameters::new(reply_to).allow_sending_without_reply());
            }
            if let Some(thread_id) = opts.thread_id {
                request = request.message_thread_id(ThreadId(MessageId(thread_id)));
            }
            if opts.disable_notification {
                request = request.disable_notification(true);
            }
            request.await
        })
    }

    fn send_animation<'a>(
        &'a self,
        chat_id: ChatId,
        reply_to: Option<MessageId>,
        opts: ForwardOptions,
        caption: &'a str,
        spoiler: bool,
        file: InputFile,
    ) -> BoxFuture<'a, Result<Message, RequestError>> {
        Box::pin(async move {
            crate::handlers::RATE_LIMITERS
                .acquire_chat_and_global(chat_id.0, 1.0)
                .await;
            let mut request = <Bot as Requester>::send_animation(self, chat_id, file)
                .caption(caption)
                .parse_mode(ParseMode::Html);
            if let Some(reply_to) = reply_to {
                request = request
                    .reply_parameters(ReplyParameters::new(reply_to).allow_sending_without_reply());
            }
            if let Some(thread_id) = opts.thread_id {
                request = request.message_thread_id(ThreadId(MessageId(thread_id)));
            }
            if opts.disable_notification {
                request = request.disable_notification(true);
            }
            if spoiler {
                request = request.has_spoiler(true);
            }
            request.await
        })
    }

    fn send_document<'a>(
        &'a self,
        chat_id: ChatId,
        reply_to: Option<MessageId>,
        opts: ForwardOptions,
        caption: Option<&'a str>,
        file: InputFile,
    ) -> BoxFuture<'a, Result<Message, RequestError>> {
        Box::pin(async move {
            crate::handlers::RATE_LIMITERS
                .acquire_chat_and_global(chat_id.0, 1.0)
                .await;
            let mut request = <Bot as Requester>::send_document(self, chat_id, file);
            if let Some(reply_to) = reply_to {
                request = request
                    .reply_parameters(ReplyParameters::new(reply_to).allow_sending_without_reply());
            }
            if let Some(thread_id) = opts.thread_id {
                request = request.message_thread_id(ThreadId(MessageId(thread_id)));
            }
            if opts.disable_notification {
                request = request.disable_notification(true);
            }
            if let Some(caption) = caption.filter(|c| !c.is_empty()) {
                request = request.caption(caption).parse_mode(ParseMode::Html);
            }
            request.await
        })
    }

    fn copy_messages(
        &self,
        to: ChatId,
        from: ChatId,
        ids: Vec<MessageId>,
        opts: ForwardOptions,
    ) -> BoxFuture<'_, Result<Vec<MessageId>, RequestError>> {
        Box::pin(async move {
            // Channel forwards are the burstiest path (batch copies); pace
            // them per message against both the channel and bot-wide budgets.
            crate::handlers::RATE_LIMITERS
                .acquire_chat_and_global(to.0, ids.len() as f64)
                .await;
            let mut request = <Bot as Requester>::copy_messages(self, to, from, ids);
            if let Some(thread_id) = opts.thread_id {
                request = request.message_thread_id(ThreadId(MessageId(thread_id)));
            }
            if opts.disable_notification {
                request = request.disable_notification(true);
            }
            request.await
        })
    }

    fn send_message(
        &self,
        chat_id: ChatId,
        text: String,
        reply_to: Option<MessageId>,
        reply_markup: Option<InlineKeyboardMarkup>,
    ) -> BoxFuture<'_, Result<i64, RequestError>> {
        Box::pin(async move {
            crate::handlers::RATE_LIMITERS
                .acquire_chat_and_global(chat_id.0, 1.0)
                .await;
            let mut request = <Bot as Requester>::send_message(self, chat_id, text);
            if let Some(reply_to) = reply_to {
                request = request
                    .reply_parameters(ReplyParameters::new(reply_to).allow_sending_without_reply());
            }
            if let Some(markup) = reply_markup {
                request = request.reply_markup(markup);
            }
            request.await.map(|message| message.id.0 as i64)
        })
    }

    fn send_html_message(
        &self,
        chat_id: ChatId,
        text: String,
        reply_to: Option<MessageId>,
    ) -> BoxFuture<'_, Result<i64, RequestError>> {
        Box::pin(async move {
            crate::handlers::RATE_LIMITERS
                .acquire_chat_and_global(chat_id.0, 1.0)
                .await;
            let mut request =
                <Bot as Requester>::send_message(self, chat_id, text).parse_mode(ParseMode::Html);
            if let Some(reply_to) = reply_to {
                request = request
                    .reply_parameters(ReplyParameters::new(reply_to).allow_sending_without_reply());
            }
            request.await.map(|message| message.id.0 as i64)
        })
    }

    fn answer_inline_query(
        &self,
        id: InlineQueryId,
        results: Vec<InlineQueryResult>,
        opts: InlineAnswerOptions,
    ) -> BoxFuture<'_, Result<(), RequestError>> {
        Box::pin(async move {
            let mut request = <Bot as Requester>::answer_inline_query(self, id, results)
                .cache_time(opts.cache_time);
            if opts.is_personal {
                request = request.is_personal(true);
            }
            if let Some(button) = opts.button {
                request = request.button(button);
            }
            request.await.map(|_| ())
        })
    }

    fn answer_callback_query(
        &self,
        id: CallbackQueryId,
        text: Option<String>,
    ) -> BoxFuture<'_, Result<(), RequestError>> {
        Box::pin(async move {
            let mut request = <Bot as Requester>::answer_callback_query(self, id);
            if let Some(text) = text {
                request = request.text(truncate_callback_toast(text));
            }
            request.await.map(|_| ())
        })
    }

    fn edit_message_text(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
        text: String,
        reply_markup: Option<InlineKeyboardMarkup>,
    ) -> BoxFuture<'_, Result<(), RequestError>> {
        Box::pin(async move {
            crate::handlers::RATE_LIMITERS
                .acquire_chat_and_global(chat_id.0, 1.0)
                .await;
            <Bot as Requester>::edit_message_text(self, chat_id, message_id, text)
                .reply_markup(reply_markup.unwrap_or_default())
                .await
                .map(|_| ())
        })
    }
    fn edit_message_caption(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
        caption: String,
    ) -> BoxFuture<'_, Result<(), RequestError>> {
        Box::pin(async move {
            crate::handlers::RATE_LIMITERS
                .acquire_chat_and_global(chat_id.0, 1.0)
                .await;
            <Bot as Requester>::edit_message_caption(self, chat_id, message_id)
                .caption(caption)
                .parse_mode(ParseMode::Html)
                .await
                .map(|_| ())
        })
    }

    fn delete_message(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
    ) -> BoxFuture<'_, Result<(), RequestError>> {
        Box::pin(async move {
            crate::handlers::RATE_LIMITERS
                .acquire_chat_and_global(chat_id.0, 1.0)
                .await;
            <Bot as Requester>::delete_message(self, chat_id, message_id)
                .await
                .map(|_| ())
        })
    }

    fn send_chat_action(
        &self,
        chat_id: ChatId,
        action: ChatAction,
    ) -> BoxFuture<'_, Result<(), RequestError>> {
        Box::pin(async move {
            // Same gap as send_message: actions count against the bot-wide
            // budget too (see there); the refresh loop behind
            // `run_with_chat_action` makes them frequent enough to matter.
            crate::handlers::RATE_LIMITERS.acquire_global(1.0).await;
            // teloxide's `send_chat_action` returns `Result<True, _>` (its
            // unit marker type); map the success to `()`.
            <Bot as Requester>::send_chat_action(self, chat_id, action)
                .await
                .map(|_| ())
        })
    }

    fn is_chat_admin(
        &self,
        chat_id: ChatId,
        user_id: UserId,
    ) -> BoxFuture<'_, Result<bool, RequestError>> {
        Box::pin(async move {
            let member = <Bot as Requester>::get_chat_member(self, chat_id, user_id).await?;
            Ok(is_chat_admin_member(&member))
        })
    }

    fn validate_forward_channel(
        &self,
        channel: Recipient,
        require_forum: bool,
        sender_id: UserId,
    ) -> BoxFuture<'_, Result<ChannelValidation, RequestError>> {
        Box::pin(async move {
            let chat = match <Bot as Requester>::get_chat(self, channel.clone()).await {
                Ok(chat) => chat,
                Err(e) => {
                    log::warn!(
                        "Failed to get channel {}: {}",
                        crate::handlers::log_escape(&channel.to_string()),
                        e
                    );
                    return Err(e);
                }
            };
            let is_channel = chat.is_channel();
            let is_forum_supergroup = matches!(
                &chat.kind,
                teloxide::types::ChatFullInfoKind::Public(public)
                    if matches!(
                        &public.kind,
                        teloxide::types::ChatFullInfoPublicKind::Supergroup(sg) if sg.is_forum
                    )
            );
            if require_forum {
                if !is_forum_supergroup {
                    return Ok(ChannelValidation::NotForum);
                }
            } else if !is_channel && !is_forum_supergroup {
                return Ok(ChannelValidation::NotChannel);
            }
            let channel_id = chat.id.0;
            let title = chat.title().map(str::to_string);
            let admins =
                match <Bot as Requester>::get_chat_administrators(self, channel.clone()).await {
                    Ok(admins) => admins,
                    Err(e) => {
                        log::warn!(
                            "Failed to get channel administrators {}: {}",
                            crate::handlers::log_escape(&channel.to_string()),
                            e
                        );
                        return Err(e);
                    }
                };
            if !sender_can_bind_forward_target(is_channel, &admins, sender_id) {
                return Ok(ChannelValidation::SenderNotAdmin);
            }
            let bot_id = resolve_bot_id(&BOT_ID, || async {
                <Bot as Requester>::get_me(self).await.map(|me| me.user.id)
            })
            .await?;
            Ok(evaluate_forward_channel(
                is_channel,
                is_forum_supergroup,
                require_forum,
                channel_id,
                title,
                &admins,
                sender_id,
                bot_id,
            ))
        })
    }
}

/// True when `member` may publish posts in a channel: either the channel owner
/// or an administrator explicitly granted `can_post_messages`.
fn channel_member_can_post(member: &ChatMember) -> bool {
    match &member.kind {
        ChatMemberKind::Owner(_) => true,
        ChatMemberKind::Administrator(_) => member.can_post_messages(),
        _ => false,
    }
}

/// True when `sender_id` has authority to bind the forward target: in channels
/// the user must be the owner or an administrator with `can_post_messages` (so
/// a limited channel admin cannot use the bot as a confused deputy to publish);
/// in forum supergroups any owner/administrator suffices.
fn sender_can_bind_forward_target(
    is_channel: bool,
    admins: &[ChatMember],
    sender_id: UserId,
) -> bool {
    admins.iter().any(|member| {
        member.user.id == sender_id
            && if is_channel {
                channel_member_can_post(member)
            } else {
                is_chat_admin_member(member)
            }
    })
}

#[allow(clippy::too_many_arguments)]
fn evaluate_forward_channel(
    is_channel: bool,
    is_forum_supergroup: bool,
    require_forum: bool,
    channel_id: i64,
    title: Option<String>,
    admins: &[teloxide::types::ChatMember],
    sender_id: UserId,
    bot_id: UserId,
) -> ChannelValidation {
    if require_forum {
        if !is_forum_supergroup {
            return ChannelValidation::NotForum;
        }
    } else if !is_channel && !is_forum_supergroup {
        return ChannelValidation::NotChannel;
    }
    if !sender_can_bind_forward_target(is_channel, admins, sender_id) {
        return ChannelValidation::SenderNotAdmin;
    }
    let bot_ok = if is_channel {
        admins
            .iter()
            .any(|admin| admin.user.id == bot_id && admin.can_post_messages())
    } else {
        // Supergroup administrators do not carry `can_post_messages` (a
        // channel-only flag); being an administrator grants posting rights.
        admins
            .iter()
            .any(|admin| admin.user.id == bot_id && is_chat_admin_member(admin))
    };
    if !bot_ok {
        return ChannelValidation::BotCannotPost;
    }
    ChannelValidation::Valid { channel_id, title }
}

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn resolve_bot_id_caches_success_and_does_not_cache_errors() {
        let slot = OnceLock::new();
        let calls = AtomicUsize::new(0);

        let err = resolve_bot_id(&slot, || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(crate::ctx::test_support::api_error("temporary error"))
        })
        .await;
        assert!(err.is_err());
        assert!(slot.get().is_none(), "failed get_me must not be cached");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let first = resolve_bot_id(&slot, || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(UserId(12345))
        })
        .await
        .unwrap();
        assert_eq!(first, UserId(12345));
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        let second = resolve_bot_id(&slot, || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(UserId(99999))
        })
        .await
        .unwrap();
        assert_eq!(second, UserId(12345));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "cached bot_id must skip subsequent get_me calls"
        );
    }

    #[test]
    fn is_chat_admin_member_classifies_every_status() {
        for (status, expected) in [
            (
                serde_json::json!({ "status": "creator", "is_anonymous": false }),
                true,
            ),
            (
                serde_json::json!({
                    "status": "administrator",
                    "is_anonymous": false,
                    "can_be_edited": false,
                    "can_manage_chat": true,
                    "can_change_info": false,
                    "can_delete_messages": false,
                    "can_manage_video_chats": false,
                    "can_invite_users": false,
                    "can_restrict_members": false,
                    "can_promote_members": false
                }),
                true,
            ),
            (serde_json::json!({ "status": "member" }), false),
            (
                serde_json::json!({
                    "status": "restricted",
                    "is_member": true,
                    "can_send_messages": true,
                    "can_send_audios": true,
                    "can_send_documents": true,
                    "can_send_photos": true,
                    "can_send_videos": true,
                    "can_send_video_notes": true,
                    "can_send_voice_notes": true,
                    "can_send_polls": true,
                    "can_send_other_messages": true,
                    "can_add_web_page_previews": true,
                    "can_change_info": false,
                    "can_invite_users": false,
                    "can_pin_messages": false,
                    "can_manage_topics": false,
                    "until_date": 0
                }),
                false,
            ),
            (serde_json::json!({ "status": "left" }), false),
            (
                serde_json::json!({ "status": "kicked", "until_date": 0 }),
                false,
            ),
        ] {
            let mut val = status;
            val["user"] = serde_json::json!({ "id": 1, "is_bot": false, "first_name": "u" });
            let member: teloxide::types::ChatMember = serde_json::from_value(val).unwrap();
            assert_eq!(is_chat_admin_member(&member), expected, "{member:?}");
        }
    }

    #[test]
    fn evaluate_forward_channel_covers_every_validation_outcome() {
        let owner_member = |uid: u64| -> teloxide::types::ChatMember {
            serde_json::from_value(serde_json::json!({
                "status": "creator",
                "user": { "id": uid, "is_bot": false, "first_name": "u" },
                "is_anonymous": false
            }))
            .unwrap()
        };
        let admin_member = |uid: u64, can_post: bool| -> teloxide::types::ChatMember {
            serde_json::from_value(serde_json::json!({
                "status": "administrator",
                "user": { "id": uid, "is_bot": false, "first_name": "u" },
                "is_anonymous": false,
                "can_be_edited": false,
                "can_manage_chat": true,
                "can_change_info": false,
                "can_delete_messages": false,
                "can_manage_video_chats": false,
                "can_invite_users": false,
                "can_restrict_members": false,
                "can_promote_members": false,
                "can_post_messages": can_post
            }))
            .unwrap()
        };

        let sender = UserId(10);
        let bot = UserId(20);

        assert_eq!(
            evaluate_forward_channel(false, false, false, -1001, None, &[], sender, bot),
            ChannelValidation::NotChannel
        );
        assert_eq!(
            evaluate_forward_channel(true, false, true, -1001, None, &[], sender, bot),
            ChannelValidation::NotForum
        );
        assert_eq!(
            evaluate_forward_channel(
                true,
                false,
                false,
                -1001,
                Some("Ch".into()),
                &[admin_member(20, true)],
                sender,
                bot
            ),
            ChannelValidation::SenderNotAdmin
        );
        // Limited channel admin without `can_post_messages` cannot bind the channel.
        assert_eq!(
            evaluate_forward_channel(
                true,
                false,
                false,
                -1001,
                Some("Ch".into()),
                &[admin_member(10, false), admin_member(20, true)],
                sender,
                bot
            ),
            ChannelValidation::SenderNotAdmin
        );
        // Channel owner always has posting authority even without `can_post_messages`.
        assert_eq!(
            evaluate_forward_channel(
                true,
                false,
                false,
                -1001,
                Some("Ch".into()),
                &[owner_member(10), admin_member(20, true)],
                sender,
                bot
            ),
            ChannelValidation::Valid {
                channel_id: -1001,
                title: Some("Ch".into()),
            }
        );
        assert_eq!(
            evaluate_forward_channel(
                true,
                false,
                false,
                -1001,
                Some("Ch".into()),
                &[admin_member(10, true), admin_member(20, false)],
                sender,
                bot
            ),
            ChannelValidation::BotCannotPost
        );
        assert_eq!(
            evaluate_forward_channel(
                true,
                false,
                false,
                -1001,
                Some("Ch".into()),
                &[admin_member(10, true), admin_member(20, true)],
                sender,
                bot
            ),
            ChannelValidation::Valid {
                channel_id: -1001,
                title: Some("Ch".into()),
            }
        );
        // Forum supergroups allow admins without channel-only `can_post_messages`.
        assert_eq!(
            evaluate_forward_channel(
                false,
                true,
                true,
                -1002,
                Some("Forum".into()),
                &[admin_member(10, false), admin_member(20, false)],
                sender,
                bot
            ),
            ChannelValidation::Valid {
                channel_id: -1002,
                title: Some("Forum".into()),
            }
        );
    }

    #[test]
    fn truncate_callback_toast_caps_at_200_chars() {
        let exact = "a".repeat(MAX_CALLBACK_TOAST_CHARS);
        assert_eq!(truncate_callback_toast(exact.clone()), exact);

        let long_cjk = "错".repeat(MAX_CALLBACK_TOAST_CHARS + 20);
        let truncated = truncate_callback_toast(long_cjk);
        assert_eq!(truncated.chars().count(), MAX_CALLBACK_TOAST_CHARS);
        assert!(truncated.ends_with('…'));
    }
}
