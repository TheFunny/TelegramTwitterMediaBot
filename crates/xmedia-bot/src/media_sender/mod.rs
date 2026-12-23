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
    InlineQueryId, InlineQueryResult, InputFile, InputMedia, Message, MessageId, ParseMode,
    Recipient, ReplyParameters, UserId,
};

/// Result of verifying whether a Telegram target can be bound as a chat's
/// forward channel for `sender_id`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelValidation {
    Valid { channel_id: i64 },
    NotChannel,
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
    /// Sends a media group, replying to `reply_to`.
    fn send_media_group(
        &self,
        chat_id: ChatId,
        reply_to: MessageId,
        items: Vec<InputMedia>,
    ) -> BoxFuture<'_, Result<Vec<Message>, RequestError>>;

    /// Sends a lone animation, replying to `reply_to`.
    fn send_animation<'a>(
        &'a self,
        chat_id: ChatId,
        reply_to: MessageId,
        caption: &'a str,
        spoiler: bool,
        file: InputFile,
    ) -> BoxFuture<'a, Result<Message, RequestError>>;

    /// Sends a single file as a document (used for photos whose >20:1 aspect
    /// ratio Telegram rejects on `sendPhoto`).
    fn send_document<'a>(
        &'a self,
        chat_id: ChatId,
        reply_to: MessageId,
        caption: Option<&'a str>,
        file: InputFile,
    ) -> BoxFuture<'a, Result<Message, RequestError>>;

    /// Copies messages between chats (forward to channel).
    fn copy_messages(
        &self,
        to: ChatId,
        from: ChatId,
        ids: Vec<MessageId>,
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

    /// Answers an inline query with `results`, cached by Telegram for
    /// `cache_time` seconds. An empty `results` answers *empty*, which is a
    /// real answer: it stops the client spinning and lets Telegram serve a
    /// repeat itself instead of the bot re-running the query.
    fn answer_inline_query(
        &self,
        id: InlineQueryId,
        results: Vec<InlineQueryResult>,
        cache_time: u32,
    ) -> BoxFuture<'_, Result<(), RequestError>>;

    /// Answers a callback query, optionally with a toast `text` shown to the
    /// user who pressed the button.
    fn answer_callback_query(
        &self,
        id: CallbackQueryId,
        text: Option<String>,
    ) -> BoxFuture<'_, Result<(), RequestError>>;

    /// Rewrites a message's text and drops its inline keyboard: the
    /// edit-expiry sweep rewriting a prompt whose record expired (a button left
    /// behind could only answer "Expired").
    fn edit_message_text(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
        text: String,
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

    /// Verifies that `channel` is a Telegram channel where `sender_id` is an
    /// administrator and this bot is an administrator with post permissions.
    fn validate_forward_channel(
        &self,
        channel: Recipient,
        sender_id: UserId,
    ) -> BoxFuture<'_, Result<ChannelValidation, RequestError>>;
}

impl MediaSender for Bot {
    fn send_media_group(
        &self,
        chat_id: ChatId,
        reply_to: MessageId,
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
            <Bot as Requester>::send_media_group(self, chat_id, items)
                .reply_parameters(ReplyParameters::new(reply_to).allow_sending_without_reply())
                .await
        })
    }

    fn send_animation<'a>(
        &'a self,
        chat_id: ChatId,
        reply_to: MessageId,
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
                .parse_mode(ParseMode::Html)
                .reply_parameters(ReplyParameters::new(reply_to).allow_sending_without_reply());
            if spoiler {
                request = request.has_spoiler(true);
            }
            request.await
        })
    }

    fn send_document<'a>(
        &'a self,
        chat_id: ChatId,
        reply_to: MessageId,
        caption: Option<&'a str>,
        file: InputFile,
    ) -> BoxFuture<'a, Result<Message, RequestError>> {
        Box::pin(async move {
            crate::handlers::RATE_LIMITERS
                .acquire_chat_and_global(chat_id.0, 1.0)
                .await;
            let mut request = <Bot as Requester>::send_document(self, chat_id, file)
                .reply_parameters(ReplyParameters::new(reply_to).allow_sending_without_reply());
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
    ) -> BoxFuture<'_, Result<Vec<MessageId>, RequestError>> {
        Box::pin(async move {
            // Channel forwards are the burstiest path (batch copies); pace
            // them per message against both the channel and bot-wide budgets.
            crate::handlers::RATE_LIMITERS
                .acquire_chat_and_global(to.0, ids.len() as f64)
                .await;
            <Bot as Requester>::copy_messages(self, to, from, ids).await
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
        cache_time: u32,
    ) -> BoxFuture<'_, Result<(), RequestError>> {
        Box::pin(async move {
            <Bot as Requester>::answer_inline_query(self, id, results)
                .cache_time(cache_time)
                .await
                .map(|_| ())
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
                request = request.text(text);
            }
            request.await.map(|_| ())
        })
    }

    fn edit_message_text(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
        text: String,
    ) -> BoxFuture<'_, Result<(), RequestError>> {
        Box::pin(async move {
            crate::handlers::RATE_LIMITERS
                .acquire_chat_and_global(chat_id.0, 1.0)
                .await;
            <Bot as Requester>::edit_message_text(self, chat_id, message_id, text)
                .reply_markup(InlineKeyboardMarkup::default())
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
            if !chat.is_channel() {
                return Ok(ChannelValidation::NotChannel);
            }
            let channel_id = chat.id.0;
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
            if !admins.iter().any(|admin| admin.user.id == sender_id) {
                return Ok(ChannelValidation::SenderNotAdmin);
            }
            let bot_id = resolve_bot_id(&BOT_ID, || async {
                <Bot as Requester>::get_me(self).await.map(|me| me.user.id)
            })
            .await?;
            Ok(evaluate_forward_channel(
                true, channel_id, &admins, sender_id, bot_id,
            ))
        })
    }
}

fn evaluate_forward_channel(
    is_channel: bool,
    channel_id: i64,
    admins: &[teloxide::types::ChatMember],
    sender_id: UserId,
    bot_id: UserId,
) -> ChannelValidation {
    if !is_channel {
        return ChannelValidation::NotChannel;
    }
    if !admins.iter().any(|admin| admin.user.id == sender_id) {
        return ChannelValidation::SenderNotAdmin;
    }
    let bot_ok = admins
        .iter()
        .any(|admin| admin.user.id == bot_id && admin.can_post_messages());
    if !bot_ok {
        return ChannelValidation::BotCannotPost;
    }
    ChannelValidation::Valid { channel_id }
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
            evaluate_forward_channel(false, -1001, &[], sender, bot),
            ChannelValidation::NotChannel
        );
        assert_eq!(
            evaluate_forward_channel(true, -1001, &[admin_member(20, true)], sender, bot),
            ChannelValidation::SenderNotAdmin
        );
        assert_eq!(
            evaluate_forward_channel(
                true,
                -1001,
                &[admin_member(10, true), admin_member(20, false)],
                sender,
                bot
            ),
            ChannelValidation::BotCannotPost
        );
        assert_eq!(
            evaluate_forward_channel(
                true,
                -1001,
                &[admin_member(10, true), admin_member(20, true)],
                sender,
                bot
            ),
            ChannelValidation::Valid { channel_id: -1001 }
        );
    }
}
