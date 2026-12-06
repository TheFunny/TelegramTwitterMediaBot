//! Per-chat configuration commands: forwarding channel, edit-before-forward,
//! caption templates, caption formats, and `/settings`.

use super::{
    CHAT_STATE_READ_ERROR, MAX_SETTINGS_CHARS, cap_text, reply_to_cmd, require_chat_admin,
    supported_sites_list,
};
use crate::ctx::AppContext;
use crate::state::ChatData;
use teloxide::RequestError;
use teloxide::prelude::*;
use teloxide::types::{ChatId, Message, Recipient};
use x_media::site::FORMAT_PLACEHOLDERS;

/// Cap on template names echoed by `/settings`: a chat with hundreds of
/// templates must not produce a message Telegram rejects for length.
const MAX_SETTINGS_TEMPLATE_NAMES: usize = 30;
/// Telegram's callback data limit is 64 bytes. Reserve the `template|` prefix
/// so a name can always be carried by a prompt button.
const MAX_TEMPLATE_NAME_BYTES: usize =
    crate::send::MAX_CALLBACK_DATA_BYTES - crate::send::CALLBACK_TEMPLATE_PREFIX.len();
/// Keep the persisted map bounded well below the prompt keyboard's 60-button
/// cap so every stored template remains usable in a prompt.
const MAX_TEMPLATES: usize = 50;
/// Keep the persisted template body within a caption-sized value. Validation
/// applies to the escaped body after `html_escape::encode_text` (before the
/// `[]` placeholder is substituted at apply time).
const MAX_TEMPLATE_BODY_CHARS: usize = x_media::site::MAX_CAPTION_CHARS;

/// Sorted template names: the order `/settings`, `/remove_template` and the
/// prompt's buttons all show.
fn sorted_template_names(data: &ChatData) -> Vec<String> {
    let mut names: Vec<String> = data.template.keys().cloned().collect();
    names.sort();
    names
}

/// `/settings`: what this chat is configured to do, readable by anyone in it
/// (unlike `/bot_dict`, which dumps the raw state and is admin-only).
fn settings_text(data: &ChatData) -> String {
    let mut lines = Vec::new();
    match data.forward_channel_id {
        Some(id) => lines.push(format!("Forward channel: {id}")),
        None => lines.push(
            "Forward channel: not set (use /set_forward_channel <@channel or id>)".to_string(),
        ),
    }
    lines.push(format!(
        "Edit before forward: {}",
        if data.edit_before_forward {
            "on"
        } else {
            "off"
        }
    ));
    let mut formats: Vec<String> = data
        .message_format
        .iter()
        .map(|(site, format)| format!("{site} => {format}"))
        .collect();
    formats.sort();
    lines.push(if formats.is_empty() {
        "Caption formats: built-in for every site".to_string()
    } else {
        format!("Caption formats:\n  {}", formats.join("\n  "))
    });
    let names = sorted_template_names(data);
    lines.push(match names.len() {
        0 => "Templates: none".to_string(),
        n => format!(
            "Templates ({n}): {}{}",
            names
                .iter()
                .take(MAX_SETTINGS_TEMPLATE_NAMES)
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
            if n > MAX_SETTINGS_TEMPLATE_NAMES {
                format!(", +{} more", n - MAX_SETTINGS_TEMPLATE_NAMES)
            } else {
                String::new()
            }
        ),
    });
    cap_text(lines.join("\n"), MAX_SETTINGS_CHARS)
}

/// The first `{…}` token in a caption format that is not a known placeholder
/// (`None` when all of them are). The renderer replaces exact keys only, so an
/// unknown token would be published verbatim in every caption of that site —
/// caught here instead.
fn unknown_placeholder(format: &str) -> Option<&str> {
    let mut rest = format;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        let close = after.find('}')?;
        let token = &after[..close];
        if !FORMAT_PLACEHOLDERS.contains(&token) {
            return Some(token);
        }
        rest = &after[close + 1..];
    }
    None
}

enum SetForwardChannelError {
    EmptyParameter,
    NotChannel,
    NotAdmin,
    NotBotAdmin(RequestError),
    NotBotCanPost,
}

async fn validate_forward_channel(
    bot: &Bot,
    message: &Message,
    channel: String,
) -> Result<i64, SetForwardChannelError> {
    if channel.is_empty() {
        return Err(SetForwardChannelError::EmptyParameter);
    }
    let channel = match channel.parse::<i64>() {
        Ok(id) => Recipient::Id(ChatId(id)),
        Err(_) => Recipient::ChannelUsername(channel),
    };
    if let Some(from) = &message.from {
        log::info!(
            "Set forward channel for {} ({}) to {}",
            crate::handlers::log_escape(&from.full_name()),
            message.chat.id,
            crate::handlers::log_escape(&channel.to_string())
        );
    }
    let chat = match bot.get_chat(channel.clone()).await {
        Err(e) => {
            log::warn!(
                "Failed to get channel {}: {}",
                crate::handlers::log_escape(&channel.to_string()),
                e
            );
            return Err(SetForwardChannelError::NotBotAdmin(e));
        }
        Ok(chat) => chat,
    };
    if !chat.is_channel() {
        return Err(SetForwardChannelError::NotChannel);
    }
    let channel_id = chat.id.0;
    let Some(sender) = message.from.as_ref() else {
        return Err(SetForwardChannelError::NotAdmin);
    };
    match bot.get_chat_administrators(channel.clone()).await {
        Err(e) => {
            log::warn!(
                "Failed to get channel administrators {}: {}",
                crate::handlers::log_escape(&channel.to_string()),
                e
            );
            return Err(SetForwardChannelError::NotBotAdmin(e));
        }
        Ok(admins) => {
            if !admins.iter().any(|admin| admin.user.id == sender.id) {
                return Err(SetForwardChannelError::NotAdmin);
            }
            let bot_id = match bot.get_me().await {
                Ok(me) => me.user.id,
                Err(e) => return Err(SetForwardChannelError::NotBotAdmin(e)),
            };
            let bot_ok = admins
                .iter()
                .any(|admin| admin.user.id == bot_id && admin.can_post_messages());
            if !bot_ok {
                return Err(SetForwardChannelError::NotBotCanPost);
            }
        }
    }
    Ok(channel_id)
}

pub(super) async fn handle_set_forward_channel(
    ctx: &AppContext<'_>,
    bot: &Bot,
    message: &Message,
    channel: String,
) -> Result<(), RequestError> {
    if !require_chat_admin(ctx, bot, message).await? {
        return Ok(());
    }
    let result = match validate_forward_channel(bot, message, channel).await {
        Ok(channel_id) => match ctx
            .chat_store
            .update(message.chat.id.0, |data| {
                data.forward_channel_id = Some(channel_id);
            })
            .await
        {
            Ok((_, true)) => "Add successfully.".to_string(),
            Ok((_, false)) => "Forward channel set only in memory; retry later.".to_string(),
            Err(()) => CHAT_STATE_READ_ERROR.to_string(),
        },
        Err(SetForwardChannelError::EmptyParameter) => {
            "Receive empty parameter.\nYou should enter a channel id or username".to_string()
        }
        Err(SetForwardChannelError::NotChannel) => {
            "Given id / username is not a channel".to_string()
        }
        Err(SetForwardChannelError::NotAdmin) => {
            "You are not an administrator of the channel".to_string()
        }
        Err(SetForwardChannelError::NotBotAdmin(e)) => {
            e.to_string() + "\nPlease add the bot as an admin to the channel"
        }
        Err(SetForwardChannelError::NotBotCanPost) => {
            "Bot can't post messages to the channel".to_string()
        }
    };
    reply_to_cmd(ctx, message, result).await
}

pub(super) async fn handle_remove_forward_channel(
    ctx: &AppContext<'_>,
    bot: &Bot,
    message: &Message,
) -> Result<(), RequestError> {
    if !require_chat_admin(ctx, bot, message).await? {
        return Ok(());
    }
    let text = match ctx
        .chat_store
        .update(message.chat.id.0, |data| {
            if data.forward_channel_id.is_some() {
                data.forward_channel_id = None;
                data.edit_before_forward = false;
                data.edit_message.clear();
                "Remove successfully.".to_string()
            } else {
                "No channel to remove.".to_string()
            }
        })
        .await
    {
        Ok((text, _)) => text,
        Err(()) => CHAT_STATE_READ_ERROR.to_string(),
    };
    reply_to_cmd(ctx, message, text).await
}

pub(super) async fn handle_edit_before_forward(
    ctx: &AppContext<'_>,
    bot: &Bot,
    message: &Message,
) -> Result<(), RequestError> {
    if !require_chat_admin(ctx, bot, message).await? {
        return Ok(());
    }
    let text = match ctx
        .chat_store
        .update(message.chat.id.0, |data| {
            if data.forward_channel_id.is_none() {
                "Please enable forward channel first.".to_string()
            } else if data.edit_before_forward {
                data.edit_before_forward = false;
                data.edit_message.clear();
                "Disable edit before forward.".to_string()
            } else {
                data.edit_before_forward = true;
                "Enable edit before forward.".to_string()
            }
        })
        .await
    {
        Ok((text, _)) => text,
        Err(()) => CHAT_STATE_READ_ERROR.to_string(),
    };
    reply_to_cmd(ctx, message, text).await
}

pub(super) async fn handle_set_template(
    ctx: &AppContext<'_>,
    bot: &Bot,
    message: &Message,
    name: String,
) -> Result<(), RequestError> {
    if !require_chat_admin(ctx, bot, message).await? {
        return Ok(());
    }
    let chat_id = message.chat.id.0;
    let name = name.trim().to_string();
    let text = match message.reply_to_message() {
        None => "Please reply to a message to set as template.".to_string(),
        Some(reply) => {
            let reply_text = reply.text().unwrap_or_default();
            if !reply_text.contains("[]") {
                "Please reply to a message with [] to set as template.".to_string()
            } else if name.is_empty() {
                "Please provide a name for the template.".to_string()
            } else if name.len() > MAX_TEMPLATE_NAME_BYTES {
                format!("Template name is too long (max {MAX_TEMPLATE_NAME_BYTES} bytes).")
            } else {
                let template = html_escape::encode_text(reply_text);
                if template.chars().count() > MAX_TEMPLATE_BODY_CHARS {
                    format!("Template is too long (max {MAX_TEMPLATE_BODY_CHARS} characters).")
                } else {
                    match ctx
                        .chat_store
                        .update(chat_id, |data| {
                            if data.template.len() >= MAX_TEMPLATES
                                && !data.template.contains_key(&name)
                            {
                                return Err(());
                            }
                            data.template.insert(name.clone(), template.into_owned());
                            Ok(())
                        })
                        .await
                    {
                        Ok((Ok(()), true)) => "Template set.".to_string(),
                        Ok((Ok(()), false)) => {
                            "Template set only in memory; retry later.".to_string()
                        }
                        Ok((Err(()), _)) => format!(
                            "This chat already has the maximum of {MAX_TEMPLATES} templates."
                        ),
                        Err(()) => CHAT_STATE_READ_ERROR.to_string(),
                    }
                }
            }
        }
    };
    reply_to_cmd(ctx, message, text).await
}

pub(super) async fn handle_remove_template(
    ctx: &AppContext<'_>,
    bot: &Bot,
    message: &Message,
    name: String,
) -> Result<(), RequestError> {
    if !require_chat_admin(ctx, bot, message).await? {
        return Ok(());
    }
    let chat_id = message.chat.id.0;
    let name = name.trim().to_string();
    if name.is_empty() {
        return reply_to_cmd(
            ctx,
            message,
            "Usage: /remove_template <name> (see /settings for the saved names)",
        )
        .await;
    }
    let text = match ctx
        .chat_store
        .update(chat_id, |data| data.template.remove(&name).is_some())
        .await
    {
        Ok((true, _)) => format!("Template '{name}' removed."),
        Ok((false, _)) => {
            let names = sorted_template_names(&ctx.chat_store.get(chat_id).await);
            if names.is_empty() {
                format!("No template named '{name}'. None are saved yet.")
            } else {
                format!("No template named '{name}'. Saved: {}", names.join(", "))
            }
        }
        Err(()) => CHAT_STATE_READ_ERROR.to_string(),
    };
    reply_to_cmd(ctx, message, text).await
}

pub(super) async fn handle_settings(
    ctx: &AppContext<'_>,
    message: &Message,
) -> Result<(), RequestError> {
    let data = ctx.chat_store.get(message.chat.id.0).await;
    reply_to_cmd(ctx, message, settings_text(&data)).await
}

pub(super) async fn handle_set_format(
    ctx: &AppContext<'_>,
    bot: &Bot,
    message: &Message,
    arg: String,
) -> Result<(), RequestError> {
    if !require_chat_admin(ctx, bot, message).await? {
        return Ok(());
    }
    let chat_id = message.chat.id.0;
    let (site, format) = match arg.split_once(char::is_whitespace) {
        Some((site, format)) if !format.trim().is_empty() => {
            (site.trim(), format.trim().to_string())
        }
        _ => {
            return reply_to_cmd(ctx, message, "Usage: /set_format <site> <format>").await;
        }
    };
    if !x_media::site::site_ids().contains(&site) {
        return reply_to_cmd(
            ctx,
            message,
            format!("Unknown site. Use {}.", supported_sites_list()),
        )
        .await;
    }
    // `-` resets to the site's built-in caption: without it a chat that set a
    // format once could never get back to the default.
    if format == "-" {
        let text = match ctx
            .chat_store
            .update(chat_id, |data| {
                data.message_format.remove(site);
            })
            .await
        {
            Ok((_, true)) => "Format reset to the built-in one.".to_string(),
            Ok((_, false)) => "Reset in memory only; retry later.".to_string(),
            Err(()) => CHAT_STATE_READ_ERROR.to_string(),
        };
        return reply_to_cmd(ctx, message, text).await;
    }
    if let Some(token) = unknown_placeholder(&format) {
        return reply_to_cmd(
            ctx,
            message,
            format!(
                "Unknown placeholder {{{token}}}. Available: {}",
                FORMAT_PLACEHOLDERS
                    .iter()
                    .map(|name| format!("{{{name}}}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
        )
        .await;
    }
    let text = match ctx
        .chat_store
        .update(chat_id, |data| {
            data.message_format.insert(site.to_string(), format);
        })
        .await
    {
        Ok((_, true)) => "Format set. Use /debug <link> to preview the caption.".to_string(),
        Ok((_, false)) => "Format set only in memory; retry later.".to_string(),
        Err(()) => CHAT_STATE_READ_ERROR.to_string(),
    };
    reply_to_cmd(ctx, message, text).await
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::{group_message, message_from};
    use super::super::{Command, execute_command, is_chat_admin_member};
    use super::{
        MAX_SETTINGS_CHARS, MAX_TEMPLATE_BODY_CHARS, MAX_TEMPLATES, settings_text,
        unknown_placeholder,
    };
    use crate::ctx::test_support::{TestStores, api_error};
    use crate::media_sender::test_support::{MockSender, Outcome};
    use crate::state::ChatData;
    use teloxide::Bot;
    use teloxide::types::Message;

    #[test]
    fn settings_text_reports_defaults_and_configured_state() {
        let empty = settings_text(&ChatData::default());
        assert!(empty.contains("Forward channel: not set"), "{empty}");
        assert!(empty.contains("/set_forward_channel"), "{empty}");
        assert!(empty.contains("Edit before forward: off"), "{empty}");
        assert!(empty.contains("built-in for every site"), "{empty}");
        assert!(empty.contains("Templates: none"), "{empty}");

        let configured = ChatData {
            forward_channel_id: Some(-100123),
            edit_before_forward: true,
            template: [("b", "[]"), ("a", "[]")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            message_format: [("twitter", "{author}: {content}")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..ChatData::default()
        };
        let text = settings_text(&configured);
        assert!(text.contains("Forward channel: -100123"), "{text}");
        assert!(text.contains("Edit before forward: on"), "{text}");
        assert!(text.contains("twitter => {author}: {content}"), "{text}");
        assert!(text.contains("Templates (2): a, b"), "{text}");
    }

    #[test]
    fn settings_text_is_capped_before_telegram_limit() {
        let data = ChatData {
            message_format: [("twitter", "x".repeat(4000))]
                .into_iter()
                .map(|(site, format)| (site.to_string(), format))
                .collect(),
            template: (0..MAX_TEMPLATES)
                .map(|i| (format!("t{i}"), "[]".to_string()))
                .collect(),
            ..ChatData::default()
        };
        let text = settings_text(&data);
        assert!(
            text.chars().count() <= MAX_SETTINGS_CHARS,
            "{}",
            text.chars().count()
        );
        assert!(text.ends_with('…'), "{text}");
    }

    #[tokio::test]
    async fn template_limits_reject_unusable_names_bodies_and_overflow() {
        let sender = MockSender::scripted(vec![Outcome::MessageOk; 4], || api_error("boom"));
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let bot = Bot::new("42:TEST");
        let message = |reply: &str| {
            serde_json::from_value::<Message>(serde_json::json!({
                "message_id": 2,
                "date": 0,
                "chat": { "id": 1, "type": "private" },
                "from": { "id": 5, "is_bot": false, "first_name": "u" },
                "reply_to_message": {
                    "message_id": 1,
                    "date": 0,
                    "chat": { "id": 1, "type": "private" },
                    "text": reply,
                },
                "text": "/set_template x",
            }))
            .unwrap()
        };
        let short = message("before [] after");

        execute_command(&ctx, &bot, &short, Command::SetTemplate("漢".repeat(22)))
            .await
            .unwrap();
        assert!(sender.messages()[0].contains("name is too long"));
        assert!(stores.chat_store().get(1).await.template.is_empty());

        let long_body = message(&format!("{} []", "<".repeat(MAX_TEMPLATE_BODY_CHARS)));
        execute_command(&ctx, &bot, &long_body, Command::SetTemplate("long".into()))
            .await
            .unwrap();
        assert!(sender.messages()[1].contains("Template is too long"));
        assert!(stores.chat_store().get(1).await.template.is_empty());

        execute_command(&ctx, &bot, &short, Command::SetTemplate("ok".into()))
            .await
            .unwrap();
        stores
            .chat_store()
            .update(1, |data| {
                for i in 0..MAX_TEMPLATES - 1 {
                    data.template.insert(format!("t{i}"), "[]".into());
                }
            })
            .await
            .unwrap();
        execute_command(&ctx, &bot, &short, Command::SetTemplate("overflow".into()))
            .await
            .unwrap();
        assert!(sender.messages().last().unwrap().contains("maximum"));
        assert_eq!(
            stores.chat_store().get(1).await.template.len(),
            MAX_TEMPLATES
        );
    }

    #[test]
    fn unknown_placeholder_finds_typos_only() {
        assert_eq!(unknown_placeholder("{author} — {title}"), None);
        assert_eq!(
            unknown_placeholder("{url}{author}{author_url}{title}{content}{tags}"),
            None
        );
        assert_eq!(unknown_placeholder("{author} {titel}"), Some("titel"));
        assert_eq!(unknown_placeholder("plain {unclosed"), None);
    }

    #[tokio::test]
    async fn remove_forward_channel_disables_edit_before_forward_and_clears_prompts() {
        let sender = MockSender::scripted(vec![Outcome::MessageOk], || api_error("boom"));
        let stores = TestStores::new();
        stores
            .chat_store()
            .update(1, |data| {
                data.forward_channel_id = Some(-1001);
                data.edit_before_forward = true;
                data.edit_message.insert(
                    10,
                    crate::state::EditMessage {
                        url: "https://x.com/u/status/1".into(),
                        chat_id: 1,
                        forward_message_ids: vec![20],
                        template: String::new(),
                        created_at: crate::db::unix_now(),
                    },
                );
            })
            .await
            .unwrap();
        let ctx = stores.ctx(&sender);
        let bot = Bot::new("42:TEST");
        let message = message_from(5, "/remove_forward_channel");

        execute_command(&ctx, &bot, &message, Command::RemoveForwardChannel)
            .await
            .unwrap();

        let data = stores.chat_store().get(1).await;
        assert_eq!(data.forward_channel_id, None);
        assert!(!data.edit_before_forward);
        assert!(data.edit_message.is_empty());
        assert_eq!(sender.messages(), vec!["Remove successfully."]);
    }

    #[tokio::test]
    async fn group_config_commands_require_admin_and_classify_chat_members() {
        let sender = MockSender::scripted(vec![Outcome::MessageOk], || api_error("boom"));
        let mut stores = TestStores::new();
        stores.config_mut().admin_ids = vec![5];
        stores
            .chat_store()
            .update(-100, |data| {
                data.forward_channel_id = Some(-100999);
                data.template.insert("tpl".into(), "<b>[]</b>".into());
            })
            .await
            .unwrap();
        let ctx = stores.ctx(&sender);
        let bot = Bot::new("42:TEST");
        let anon = group_message(-100, None, "/set_format");

        for cmd in [
            Command::SetFormat("twitter {url}".into()),
            Command::EditBeforeForward,
            Command::RemoveForwardChannel,
            Command::SetTemplate("x".into()),
            Command::RemoveTemplate("tpl".into()),
        ] {
            execute_command(&ctx, &bot, &anon, cmd).await.unwrap();
        }
        assert_eq!(
            sender.messages(),
            vec!["Only group administrators can change chat settings."; 5]
        );
        let stored = stores.chat_store().get(-100).await;
        assert_eq!(stored.forward_channel_id, Some(-100999));
        assert!(stored.format_for("twitter").is_empty());
        assert!(stored.template.contains_key("tpl"));

        let admin = group_message(-100, Some(5), "/set_format twitter {url}");
        execute_command(
            &ctx,
            &bot,
            &admin,
            Command::SetFormat("twitter {url}".into()),
        )
        .await
        .unwrap();
        assert_eq!(
            stores.chat_store().get(-100).await.format_for("twitter"),
            "{url}"
        );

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
}
