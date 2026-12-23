//! Per-chat configuration commands: forwarding channel, edit-before-forward,
//! caption templates, caption formats, and `/settings`.

use super::{
    MAX_SETTINGS_CHARS, cap_text, chat_state_read_error, chat_state_save_error, reply_to_cmd,
    require_chat_admin, supported_sites_list,
};
use crate::ctx::AppContext;
use crate::i18n::{Locale, resolve_locale_from};
use crate::media_sender::ChannelValidation;
use crate::state::ChatData;
use teloxide::RequestError;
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
fn settings_text(data: &ChatData, default_language: Locale, locale: Locale) -> String {
    let mut lines = Vec::new();
    match data.language {
        Some(lang) => lines.push(crate::tr!(
            locale,
            "settings.language_set",
            lang = lang.display_label()
        )),
        None => lines.push(crate::tr!(
            locale,
            "settings.language_auto",
            default = default_language.display_label()
        )),
    }
    match data.forward_channel_id {
        Some(id) => lines.push(crate::tr!(locale, "settings.forward_channel_set", id = id)),
        None => lines.push(crate::tr!(locale, "settings.forward_channel_unset")),
    }
    let state = if data.edit_before_forward {
        crate::tr!(locale, "settings.state_on")
    } else {
        crate::tr!(locale, "settings.state_off")
    };
    lines.push(crate::tr!(
        locale,
        "settings.edit_before_forward",
        state = state
    ));
    let mut formats: Vec<String> = data
        .message_format
        .iter()
        .map(|(site, format)| format!("{site} => {format}"))
        .collect();
    formats.sort();
    lines.push(if formats.is_empty() {
        crate::tr!(locale, "settings.formats_default")
    } else {
        format!(
            "{}\n  {}",
            crate::tr!(locale, "settings.formats_header"),
            formats.join("\n  ")
        )
    });
    let names = sorted_template_names(data);
    lines.push(match names.len() {
        0 => crate::tr!(locale, "settings.templates_none"),
        n => {
            let shown = names
                .iter()
                .take(MAX_SETTINGS_TEMPLATE_NAMES)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            let mut line = crate::tr!(locale, "settings.templates_list", count = n, names = shown);
            if n > MAX_SETTINGS_TEMPLATE_NAMES {
                line.push_str(&crate::tr!(
                    locale,
                    "settings.templates_more",
                    count = n - MAX_SETTINGS_TEMPLATE_NAMES
                ));
            }
            line
        }
    });
    cap_text(lines.join("\n"), MAX_SETTINGS_CHARS)
}

pub(super) async fn handle_language(
    ctx: &AppContext<'_>,
    message: &Message,
    arg: String,
    user_lang: Option<&str>,
    locale: Locale,
) -> Result<(), RequestError> {
    let chat_id = message.chat.id.0;
    let arg = arg.trim();
    if arg.is_empty() {
        let data = ctx.chat_store.get(chat_id).await;
        let text = match data.language {
            Some(lang) => crate::tr!(
                locale,
                "language.current_set",
                lang = lang.display_label(),
                available = Locale::available_codes()
            ),
            None => crate::tr!(
                locale,
                "language.current_auto",
                default = ctx.config.default_language.display_label(),
                available = Locale::available_codes()
            ),
        };
        return reply_to_cmd(ctx, message, text).await;
    }
    if !require_chat_admin(ctx, message, locale).await? {
        return Ok(());
    }
    if arg.eq_ignore_ascii_case("auto") || arg == "-" {
        let effective = resolve_locale_from(None, user_lang, ctx.config.default_language);
        let text = match ctx
            .chat_store
            .update(chat_id, |data| {
                data.language = None;
            })
            .await
        {
            Ok((_, true)) => crate::tr!(effective, "language.reset_auto"),
            Ok((_, false)) => chat_state_save_error(locale),
            Err(()) => chat_state_read_error(locale),
        };
        return reply_to_cmd(ctx, message, text).await;
    }
    let Some(target) = Locale::parse_code(arg) else {
        return reply_to_cmd(
            ctx,
            message,
            crate::tr!(
                locale,
                "language.unknown",
                input = arg,
                available = Locale::available_codes()
            ),
        )
        .await;
    };
    let text = match ctx
        .chat_store
        .update(chat_id, |data| {
            data.language = Some(target);
        })
        .await
    {
        Ok((_, true)) => crate::tr!(target, "language.updated", lang = target.display_label()),
        Ok((_, false)) => chat_state_save_error(locale),
        Err(()) => chat_state_read_error(locale),
    };
    reply_to_cmd(ctx, message, text).await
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
    ctx: &AppContext<'_>,
    message: &Message,
    channel: String,
) -> Result<i64, SetForwardChannelError> {
    if channel.is_empty() {
        return Err(SetForwardChannelError::EmptyParameter);
    }
    let Some(sender) = message.from.as_ref() else {
        return Err(SetForwardChannelError::NotAdmin);
    };
    let channel = match channel.parse::<i64>() {
        Ok(id) => Recipient::Id(ChatId(id)),
        Err(_) => Recipient::ChannelUsername(channel),
    };
    match ctx
        .sender
        .validate_forward_channel(channel, sender.id)
        .await
    {
        Ok(ChannelValidation::Valid { channel_id }) => Ok(channel_id),
        Ok(ChannelValidation::NotChannel) => Err(SetForwardChannelError::NotChannel),
        Ok(ChannelValidation::SenderNotAdmin) => Err(SetForwardChannelError::NotAdmin),
        Ok(ChannelValidation::BotCannotPost) => Err(SetForwardChannelError::NotBotCanPost),
        Err(e) => Err(SetForwardChannelError::NotBotAdmin(e)),
    }
}

pub(super) async fn handle_set_forward_channel(
    ctx: &AppContext<'_>,
    message: &Message,
    channel: String,
    locale: Locale,
) -> Result<(), RequestError> {
    if !require_chat_admin(ctx, message, locale).await? {
        return Ok(());
    }
    let result = match validate_forward_channel(ctx, message, channel).await {
        Ok(channel_id) => {
            let user_id = message.from.as_ref().map(|u| u.id.0 as i64).unwrap_or(-1);
            match ctx
                .chat_store
                .update(message.chat.id.0, |data| {
                    data.forward_channel_id = Some(channel_id);
                })
                .await
            {
                Ok((_, persisted)) => {
                    log::info!(
                        "forward channel set chat={} user={user_id} channel={channel_id} persisted={persisted}",
                        message.chat.id.0
                    );
                    if persisted {
                        crate::tr!(locale, "forward_channel.set_ok")
                    } else {
                        chat_state_save_error(locale)
                    }
                }
                Err(()) => chat_state_read_error(locale),
            }
        }
        Err(SetForwardChannelError::EmptyParameter) => {
            crate::tr!(locale, "forward_channel.usage")
        }
        Err(SetForwardChannelError::NotChannel) => {
            crate::tr!(locale, "forward_channel.not_channel")
        }
        Err(SetForwardChannelError::NotAdmin) => crate::tr!(locale, "forward_channel.not_admin"),
        Err(SetForwardChannelError::NotBotAdmin(e)) => {
            crate::tr!(locale, "forward_channel.not_bot_admin", error = e)
        }
        Err(SetForwardChannelError::NotBotCanPost) => {
            crate::tr!(locale, "forward_channel.not_bot_can_post")
        }
    };
    reply_to_cmd(ctx, message, result).await
}

pub(super) async fn handle_remove_forward_channel(
    ctx: &AppContext<'_>,
    message: &Message,
    locale: Locale,
) -> Result<(), RequestError> {
    if !require_chat_admin(ctx, message, locale).await? {
        return Ok(());
    }
    let text = match ctx
        .chat_store
        .update_with_edits(message.chat.id.0, |data, edits| {
            if data.forward_channel_id.is_some() {
                data.forward_channel_id = None;
                data.edit_before_forward = false;
                edits.clear();
                crate::tr!(locale, "forward_channel.removed")
            } else {
                crate::tr!(locale, "forward_channel.none_to_remove")
            }
        })
        .await
    {
        Ok((text, true)) => text,
        Ok((_, false)) => chat_state_save_error(locale),
        Err(()) => chat_state_read_error(locale),
    };
    reply_to_cmd(ctx, message, text).await
}

pub(super) async fn handle_edit_before_forward(
    ctx: &AppContext<'_>,
    message: &Message,
    locale: Locale,
) -> Result<(), RequestError> {
    if !require_chat_admin(ctx, message, locale).await? {
        return Ok(());
    }
    let text = match ctx
        .chat_store
        .update_with_edits(message.chat.id.0, |data, edits| {
            if data.forward_channel_id.is_none() {
                crate::tr!(locale, "edit_before_forward.need_channel")
            } else if data.edit_before_forward {
                data.edit_before_forward = false;
                edits.clear();
                crate::tr!(locale, "edit_before_forward.disabled")
            } else {
                data.edit_before_forward = true;
                crate::tr!(locale, "edit_before_forward.enabled")
            }
        })
        .await
    {
        Ok((text, true)) => text,
        Ok((_, false)) => chat_state_save_error(locale),
        Err(()) => chat_state_read_error(locale),
    };
    reply_to_cmd(ctx, message, text).await
}

pub(super) async fn handle_set_template(
    ctx: &AppContext<'_>,
    message: &Message,
    name: String,
    locale: Locale,
) -> Result<(), RequestError> {
    if !require_chat_admin(ctx, message, locale).await? {
        return Ok(());
    }
    let chat_id = message.chat.id.0;
    let name = name.trim().to_string();
    let text = match message.reply_to_message() {
        None => crate::tr!(locale, "template.need_reply"),
        Some(reply) => {
            let reply_text = reply.text().unwrap_or_default();
            if !reply_text.contains("[]") {
                crate::tr!(locale, "template.need_placeholder")
            } else if name.is_empty() {
                crate::tr!(locale, "template.need_name")
            } else if name.len() > MAX_TEMPLATE_NAME_BYTES {
                crate::tr!(
                    locale,
                    "template.name_too_long",
                    max = MAX_TEMPLATE_NAME_BYTES
                )
            } else {
                let template = html_escape::encode_text(reply_text);
                if template.encode_utf16().count() > MAX_TEMPLATE_BODY_CHARS {
                    crate::tr!(
                        locale,
                        "template.body_too_long",
                        max = MAX_TEMPLATE_BODY_CHARS
                    )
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
                        Ok((Ok(()), true)) => crate::tr!(locale, "template.saved", name = name),
                        Ok((Ok(()), false)) => chat_state_save_error(locale),
                        Ok((Err(()), _)) => {
                            crate::tr!(locale, "template.max_reached", max = MAX_TEMPLATES)
                        }
                        Err(()) => chat_state_read_error(locale),
                    }
                }
            }
        }
    };
    reply_to_cmd(ctx, message, text).await
}

pub(super) async fn handle_remove_template(
    ctx: &AppContext<'_>,
    message: &Message,
    name: String,
    locale: Locale,
) -> Result<(), RequestError> {
    if !require_chat_admin(ctx, message, locale).await? {
        return Ok(());
    }
    let chat_id = message.chat.id.0;
    let name = name.trim().to_string();
    if name.is_empty() {
        return reply_to_cmd(ctx, message, crate::tr!(locale, "template.remove_usage")).await;
    }
    let text = match ctx
        .chat_store
        .update(chat_id, |data| data.template.remove(&name).is_some())
        .await
    {
        Ok((true, true)) => crate::tr!(locale, "template.removed", name = name),
        Ok((true, false)) => chat_state_save_error(locale),
        Ok((false, _)) => {
            let names = sorted_template_names(&ctx.chat_store.get(chat_id).await);
            if names.is_empty() {
                crate::tr!(locale, "template.not_found_none", name = name)
            } else {
                crate::tr!(
                    locale,
                    "template.not_found_saved",
                    name = name,
                    names = names.join(", ")
                )
            }
        }
        Err(()) => chat_state_read_error(locale),
    };
    reply_to_cmd(ctx, message, text).await
}

pub(super) async fn handle_settings(
    ctx: &AppContext<'_>,
    message: &Message,
    locale: Locale,
) -> Result<(), RequestError> {
    let data = ctx.chat_store.get(message.chat.id.0).await;
    reply_to_cmd(
        ctx,
        message,
        settings_text(&data, ctx.config.default_language, locale),
    )
    .await
}

pub(super) async fn handle_set_format(
    ctx: &AppContext<'_>,
    message: &Message,
    arg: String,
    locale: Locale,
) -> Result<(), RequestError> {
    if !require_chat_admin(ctx, message, locale).await? {
        return Ok(());
    }
    let chat_id = message.chat.id.0;
    let (site, format) = match arg.split_once(char::is_whitespace) {
        Some((site, format)) if !format.trim().is_empty() => {
            (site.trim(), format.trim().to_string())
        }
        _ => {
            return reply_to_cmd(ctx, message, crate::tr!(locale, "format.usage")).await;
        }
    };
    if !x_media::site::site_ids().contains(&site) {
        return reply_to_cmd(
            ctx,
            message,
            crate::tr!(
                locale,
                "format.unknown_site",
                sites = supported_sites_list(locale)
            ),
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
            Ok((_, true)) => crate::tr!(locale, "format.reset_ok"),
            Ok((_, false)) => chat_state_save_error(locale),
            Err(()) => chat_state_read_error(locale),
        };
        return reply_to_cmd(ctx, message, text).await;
    }
    if let Some(token) = unknown_placeholder(&format) {
        let available = FORMAT_PLACEHOLDERS
            .iter()
            .map(|name| format!("{{{name}}}"))
            .collect::<Vec<_>>()
            .join(" ");
        return reply_to_cmd(
            ctx,
            message,
            crate::tr!(
                locale,
                "format.unknown_placeholder",
                token = token,
                available = available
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
        Ok((_, true)) => crate::tr!(locale, "format.set_ok"),
        Ok((_, false)) => chat_state_save_error(locale),
        Err(()) => chat_state_read_error(locale),
    };
    reply_to_cmd(ctx, message, text).await
}

#[cfg(test)]
mod tests {
    use super::super::{Command, execute_command};
    use super::{
        MAX_SETTINGS_CHARS, MAX_TEMPLATE_BODY_CHARS, MAX_TEMPLATES, settings_text,
        unknown_placeholder,
    };
    use crate::ctx::test_support::{
        MessageBuilder, TestStores, api_error, group_message, message_from, seed_prompt,
    };
    use crate::i18n::Locale;
    use crate::media_sender::ChannelValidation;
    use crate::media_sender::test_support::{MockSender, Outcome};
    use crate::state::ChatData;

    #[test]
    fn settings_text_reports_defaults_and_configured_state() {
        let empty = settings_text(&ChatData::default(), Locale::En, Locale::En);
        assert!(empty.contains("Language: auto"), "{empty}");
        assert!(empty.contains("Forward channel: not set"), "{empty}");
        assert!(empty.contains("/set_forward_channel"), "{empty}");
        assert!(empty.contains("Edit before forward: off"), "{empty}");
        assert!(empty.contains("built-in for every site"), "{empty}");
        assert!(empty.contains("Templates: none"), "{empty}");

        let configured = ChatData {
            forward_channel_id: Some(-100123),
            edit_before_forward: true,
            language: Some(Locale::ZhCn),
            template: [("b", "[]"), ("a", "[]")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            message_format: [("twitter", "{author}: {content}")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        };
        let text = settings_text(&configured, Locale::En, Locale::En);
        assert!(text.contains("Language: 简体中文 (zh-CN)"), "{text}");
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
        let text = settings_text(&data, Locale::En, Locale::En);
        assert!(
            text.chars().count() <= MAX_SETTINGS_CHARS,
            "{}",
            text.chars().count()
        );
        assert!(text.ends_with('…'), "{text}");
    }

    #[tokio::test]
    async fn template_limits_reject_unusable_names_bodies_and_overflow() {
        let sender = MockSender::ok(vec![Outcome::MessageOk; 4]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let message = |reply: &str| {
            MessageBuilder::private(1, "/set_template x")
                .user(5)
                .reply_to(1, reply)
                .build()
        };
        let short = message("before [] after");

        execute_command(&ctx, &short, Command::SetTemplate("漢".repeat(22)))
            .await
            .unwrap();
        assert!(sender.messages()[0].contains("name is too long"));
        assert!(stores.chat_store().get(1).await.template.is_empty());

        let long_body = message(&format!("{} []", "<".repeat(MAX_TEMPLATE_BODY_CHARS)));
        execute_command(&ctx, &long_body, Command::SetTemplate("long".into()))
            .await
            .unwrap();
        assert!(sender.messages()[1].contains("Template is too long"));
        assert!(stores.chat_store().get(1).await.template.is_empty());

        execute_command(&ctx, &short, Command::SetTemplate("ok".into()))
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
        execute_command(&ctx, &short, Command::SetTemplate("overflow".into()))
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
        let sender = MockSender::ok(vec![Outcome::MessageOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;
        let message = message_from(5, "/remove_forward_channel");

        execute_command(&ctx, &message, Command::RemoveForwardChannel)
            .await
            .unwrap();

        let (data, edits) = stores.chat_store().debug_snapshot(1).await;
        assert_eq!(data.forward_channel_id, None);
        assert!(!data.edit_before_forward);
        assert!(edits.is_empty());
        assert_eq!(sender.messages(), vec!["Forward channel removed."]);
    }

    #[tokio::test]
    async fn group_config_commands_require_admin() {
        let sender = MockSender::ok(vec![Outcome::MessageOk]);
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
        let anon = group_message(-100, None, "/set_format");

        for cmd in [
            Command::SetFormat("twitter {url}".into()),
            Command::EditBeforeForward,
            Command::RemoveForwardChannel,
            Command::SetTemplate("x".into()),
            Command::RemoveTemplate("tpl".into()),
        ] {
            execute_command(&ctx, &anon, cmd).await.unwrap();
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
        execute_command(&ctx, &admin, Command::SetFormat("twitter {url}".into()))
            .await
            .unwrap();
        assert_eq!(
            stores.chat_store().get(-100).await.format_for("twitter"),
            "{url}"
        );
    }

    #[tokio::test]
    async fn language_command_switches_persists_resets_and_auto_detects() {
        let sender = MockSender::ok(vec![Outcome::MessageOk; 8]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);

        // Auto-detect from Telegram user language_code ("zh-hans").
        let zh_user = MessageBuilder::private(1, "/language")
            .user_lang(5, "zh-hans")
            .build();
        execute_command(&ctx, &zh_user, Command::Language(String::new()))
            .await
            .unwrap();
        assert!(
            sender.messages()[0].contains("自动检测"),
            "{:?}",
            sender.messages()[0]
        );

        // Explicitly switch to English; confirmation comes back in English immediately.
        execute_command(&ctx, &zh_user, Command::Language("en".into()))
            .await
            .unwrap();
        assert_eq!(stores.chat_store().get(1).await.language, Some(Locale::En));
        assert!(
            sender.messages()[1].contains("Language set to English (en)"),
            "{:?}",
            sender.messages()[1]
        );

        // Subsequent commands respect chat override even though user language_code is zh-hans.
        execute_command(&ctx, &zh_user, Command::Start)
            .await
            .unwrap();
        assert!(
            sender.messages()[2].contains("Send me a post link"),
            "{:?}",
            sender.messages()[2]
        );

        // Unknown language code is rejected without modifying chat state.
        execute_command(&ctx, &zh_user, Command::Language("xx".into()))
            .await
            .unwrap();
        assert!(sender.messages()[3].contains("Unknown language"));
        assert_eq!(stores.chat_store().get(1).await.language, Some(Locale::En));

        // Reset back to auto: replies in the now-auto-detected zh-CN.
        execute_command(&ctx, &zh_user, Command::Language("auto".into()))
            .await
            .unwrap();
        assert_eq!(stores.chat_store().get(1).await.language, None);
        assert!(
            sender.messages()[4].contains("已恢复为自动检测语言"),
            "{:?}",
            sender.messages()[4]
        );

        // In a group, anonymous/non-admin users cannot change language.
        let anon_group = group_message(-100, None, "/language zh-CN");
        execute_command(&ctx, &anon_group, Command::Language("zh-CN".into()))
            .await
            .unwrap();
        assert_eq!(
            sender.messages()[5],
            "Only group administrators can change chat settings."
        );
        assert_eq!(stores.chat_store().get(-100).await.language, None);
    }

    #[tokio::test]
    async fn group_admin_check_uses_sender_lookup_and_handles_member_admin_and_error() {
        let sender = MockSender::scripted(
            vec![
                Outcome::ChatAdmin(false),
                Outcome::MessageOk,
                Outcome::ChatAdminErr,
                Outcome::MessageOk,
                Outcome::ChatAdmin(true),
                Outcome::MessageOk,
            ],
            || api_error("chat not found"),
        );
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let member = group_message(-100, Some(99), "/set_format twitter {url}");

        execute_command(&ctx, &member, Command::SetFormat("twitter {url}".into()))
            .await
            .unwrap();
        assert_eq!(
            sender.messages()[0],
            "Only group administrators can change chat settings."
        );
        assert!(
            stores
                .chat_store()
                .get(-100)
                .await
                .format_for("twitter")
                .is_empty()
        );

        execute_command(&ctx, &member, Command::SetFormat("twitter {url}".into()))
            .await
            .unwrap();
        assert!(
            sender.messages()[1].contains("Could not verify your group administrator status"),
            "{:?}",
            sender.messages()[1]
        );
        assert!(
            stores
                .chat_store()
                .get(-100)
                .await
                .format_for("twitter")
                .is_empty()
        );

        execute_command(&ctx, &member, Command::SetFormat("twitter {url}".into()))
            .await
            .unwrap();
        assert_eq!(
            stores.chat_store().get(-100).await.format_for("twitter"),
            "{url}"
        );
    }

    #[tokio::test]
    async fn set_forward_channel_handles_every_validation_outcome() {
        let sender = MockSender::scripted(
            vec![
                Outcome::MessageOk,
                Outcome::ChannelCheck(ChannelValidation::NotChannel),
                Outcome::MessageOk,
                Outcome::ChannelCheck(ChannelValidation::SenderNotAdmin),
                Outcome::MessageOk,
                Outcome::ChannelCheck(ChannelValidation::BotCannotPost),
                Outcome::MessageOk,
                Outcome::ChannelCheckErr,
                Outcome::MessageOk,
                Outcome::ChannelCheck(ChannelValidation::Valid {
                    channel_id: -100777,
                }),
                Outcome::MessageOk,
            ],
            || api_error("chat not found"),
        );
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let msg = message_from(5, "/set_forward_channel @chan");

        for arg in ["", "@not_a_chan", "@not_admin", "@no_post", "@err", "@ok"] {
            execute_command(&ctx, &msg, Command::SetForwardChannel(arg.into()))
                .await
                .unwrap();
        }
        let replies = sender.messages();
        assert!(replies[0].contains("Usage:"), "{replies:?}");
        assert!(replies[1].contains("channel"), "{replies:?}");
        assert!(replies[2].contains("administrator"), "{replies:?}");
        assert!(replies[3].contains("post"), "{replies:?}");
        assert!(replies[4].contains("chat not found"), "{replies:?}");
        assert_eq!(replies[5], "Forward channel set.");
        assert_eq!(
            stores.chat_store().get(1).await.forward_channel_id,
            Some(-100777)
        );
    }

    #[tokio::test]
    async fn edit_before_forward_templates_format_and_language_cover_remaining_branches() {
        let sender = MockSender::ok(vec![
            Outcome::MessageOk,
            Outcome::MessageOk,
            Outcome::ChannelCheck(ChannelValidation::Valid {
                channel_id: -100555,
            }),
            Outcome::MessageOk,
        ]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let msg = message_from(5, "/cmd");

        // 1. /remove_forward_channel when unset & /edit_before_forward without channel.
        execute_command(&ctx, &msg, Command::RemoveForwardChannel)
            .await
            .unwrap();
        execute_command(&ctx, &msg, Command::EditBeforeForward)
            .await
            .unwrap();
        assert!(sender.messages()[0].contains("No forward channel"));
        assert!(sender.messages()[1].contains("/set_forward_channel"));

        // 2. Numeric channel ID (-100555) parses as Recipient::Id, then toggle edit_before_forward on/off.
        execute_command(&ctx, &msg, Command::SetForwardChannel("-100555".into()))
            .await
            .unwrap();
        assert_eq!(
            stores.chat_store().get(1).await.forward_channel_id,
            Some(-100555)
        );
        execute_command(&ctx, &msg, Command::EditBeforeForward)
            .await
            .unwrap();
        assert!(stores.chat_store().get(1).await.edit_before_forward);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;
        execute_command(&ctx, &msg, Command::EditBeforeForward)
            .await
            .unwrap();
        let (data, edits) = stores.chat_store().debug_snapshot(1).await;
        assert!(!data.edit_before_forward);
        assert!(edits.is_empty(), "disabling edit mode clears live prompts");

        // 3. /set_template missing reply, missing [], empty name, and overwrite at MAX_TEMPLATES.
        execute_command(&ctx, &msg, Command::SetTemplate("a".into()))
            .await
            .unwrap();
        assert!(
            sender
                .messages()
                .last()
                .unwrap()
                .contains("Reply to a message")
        );
        let no_placeholder = MessageBuilder::private(1, "/set_template a")
            .user(5)
            .reply_to(1, "no brackets")
            .build();
        execute_command(&ctx, &no_placeholder, Command::SetTemplate("a".into()))
            .await
            .unwrap();
        assert!(sender.messages().last().unwrap().contains("[]"));
        let with_placeholder = MessageBuilder::private(1, "/set_template")
            .user(5)
            .reply_to(1, "pre [] post")
            .build();
        execute_command(&ctx, &with_placeholder, Command::SetTemplate(String::new()))
            .await
            .unwrap();
        assert!(sender.messages().last().unwrap().contains("name"));

        stores
            .chat_store()
            .update(1, |d| {
                d.template.clear();
                for i in 0..MAX_TEMPLATES {
                    d.template.insert(format!("t{i}"), "old []".into());
                }
            })
            .await
            .unwrap();
        execute_command(&ctx, &with_placeholder, Command::SetTemplate("t0".into()))
            .await
            .unwrap();
        assert_eq!(
            stores.chat_store().get(1).await.template["t0"],
            "pre [] post"
        );

        // 4. /remove_template usage, not-found (saved vs none), and successful removal.
        execute_command(&ctx, &msg, Command::RemoveTemplate(String::new()))
            .await
            .unwrap();
        assert!(sender.messages().last().unwrap().contains("Usage:"));
        execute_command(&ctx, &msg, Command::RemoveTemplate("missing".into()))
            .await
            .unwrap();
        assert!(sender.messages().last().unwrap().contains("t0"));
        stores
            .chat_store()
            .update(1, |d| {
                d.template.clear();
                d.template.insert("only".into(), "[]".into());
            })
            .await
            .unwrap();
        execute_command(&ctx, &msg, Command::RemoveTemplate("only".into()))
            .await
            .unwrap();
        assert!(stores.chat_store().get(1).await.template.is_empty());
        execute_command(&ctx, &msg, Command::RemoveTemplate("only".into()))
            .await
            .unwrap();
        assert!(
            sender
                .messages()
                .last()
                .unwrap()
                .contains("None are saved yet")
        );

        // 5. /set_format error replies: usage, unknown site, unknown placeholder.
        execute_command(&ctx, &msg, Command::SetFormat("twitter".into()))
            .await
            .unwrap();
        assert!(sender.messages().last().unwrap().contains("Usage:"));
        execute_command(&ctx, &msg, Command::SetFormat("nope {url}".into()))
            .await
            .unwrap();
        assert!(sender.messages().last().unwrap().contains("Unknown site"));
        execute_command(&ctx, &msg, Command::SetFormat("twitter {bogus}".into()))
            .await
            .unwrap();
        assert!(sender.messages().last().unwrap().contains("bogus"));

        // 6. /language current-set display and `-` reset alias.
        execute_command(&ctx, &msg, Command::Language("zh-CN".into()))
            .await
            .unwrap();
        execute_command(&ctx, &msg, Command::Language(String::new()))
            .await
            .unwrap();
        assert!(sender.messages().last().unwrap().contains("zh-CN"));
        execute_command(&ctx, &msg, Command::Language("-".into()))
            .await
            .unwrap();
        assert_eq!(stores.chat_store().get(1).await.language, None);
    }
}
