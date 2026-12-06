//! Bot command parsing, `setMyCommands` registration, shared permission gates
//! and the top-level `/`-command dispatcher.
//!
//! Per-domain command handlers live in [`config`] (forwarding, templates,
//! caption formats, `/settings`), [`admin`] (`/status`, `/bot_dict`,
//! `/clear_cache`, `/recheck_pixiv`) and [`inspect`] (`/test`, `/debug`).

mod admin;
mod config;
mod inspect;

use super::reply;
use crate::ctx::AppContext;
use teloxide::RequestError;
use teloxide::prelude::*;
use teloxide::types::{Message, MessageId};
use teloxide::utils::command::{BotCommands, ParseError};

#[derive(BotCommands, Clone)]
#[command(
    rename_rule = "snake_case",
    description = "Turn X/Pixiv/Bluesky/Misskey/Bilibili links into media messages"
)]
pub(crate) enum Command {
    #[command(description = "Get started")]
    Start,
    #[command(description = "Show command help")]
    Help,
    #[command(
        description = "Set forward channel (@channel or ID)",
        parse_with = parse_single_arg
    )]
    SetForwardChannel(String),
    #[command(description = "Remove forward channel")]
    RemoveForwardChannel,
    #[command(description = "Toggle edit-before-forward")]
    EditBeforeForward,
    #[command(
        description = "Reply with [] to save as template",
        parse_with = parse_single_arg
    )]
    SetTemplate(String),
    #[command(description = "Remove a saved template", parse_with = parse_single_arg)]
    RemoveTemplate(String),
    #[command(description = "Show this chat's settings")]
    Settings,
    #[command(description = "Show chat state (debug; admin only)")]
    BotDict,
    #[command(description = "Show bot runtime status (admin only)")]
    Status,
    #[command(description = "Re-validate and re-enable Pixiv (admin only)")]
    RecheckPixiv,
    #[command(
        description = "Set site caption format (- to reset)",
        parse_with = parse_arg_remainder
    )]
    SetFormat(String),
    #[command(
        description = "Clear link cache (admin; optional URL, else all)",
        parse_with = parse_arg_remainder
    )]
    ClearCache(String),
    #[command(
        description = "Send a link's media (no forwarding)",
        parse_with = parse_arg_remainder
    )]
    Test(String),
    #[command(
        description = "Parse a link and report it (debug; nothing sent)",
        parse_with = parse_arg_remainder
    )]
    Debug(String),
}

/// Single-token parser equivalent to teloxide's built-in `"split"` for one
/// `String` field. Avoids `teloxide-macros` 0.10's generated
/// `<String as FromStr>::from_str(...).map_err(...)` call, which trips Rust
/// 1.100's `unreachable_code` lint on `Infallible` (upstream teloxide#1485).
fn parse_single_arg(s: String) -> Result<(String,), ParseError> {
    let mut parts = s.split(' ');
    let first = parts.next().unwrap_or_default().to_owned();
    if let Some(excess) = parts.next()
        && !s.is_empty()
    {
        return Err(ParseError::TooManyArguments {
            expected: 1,
            found: 2 + parts.count(),
            message: format!("Excess argument: {excess}"),
        });
    }
    Ok((first,))
}

/// `/test`, `/debug`, `/set_format` and `/clear_cache` argument parser: the
/// whole remainder after the command name, trimmed. The built-in `split` parser
/// takes exactly one space-separated token and rejects the rest, so a URL
/// followed by a trailing space (or pasted text) would silently fall through to
/// the URL flow instead.
fn parse_arg_remainder(s: String) -> Result<(String,), ParseError> {
    Ok((s.trim().to_string(),))
}

pub(super) const CHAT_STATE_READ_ERROR: &str = "Couldn't read chat settings; try again.";
pub(super) const MAX_SETTINGS_CHARS: usize = 4000;

/// `/start`'s welcome: what the bot is for, where links work, where to look
/// next. The old "Hello!" left a first-time user with nothing.
const START_TEXT: &str = "\
Send me a post link and I'll send back its images, videos and GIFs with the title, author and tags.

Supported: X/Twitter, Pixiv, Bluesky, Misskey (misskey.io), Bilibili.
In a private chat just paste the link. In a group, use inline mode (type @, pick me, then the link).

/help lists every command.";

/// Appended to `/help`'s command list: argument syntax, caption
/// placeholders and the private-chat rule — none of which teloxide's
/// `descriptions()` renders (it prints `/command — description` only).
const HELP_FOOTER: &str = "\
Arguments
  /set_forward_channel <@channel or channel id>
  /set_template <name> — reply to a message containing [] to save it
  /remove_template <name> — see /settings for the saved names
  /set_format <site> <format> — '-' restores the built-in format
  /test <link> / /debug <link>

Caption placeholders (for /set_format)
  {url} {author} {author_url} {title} {content} {tags}
  A template's [] is replaced by the post link when forwarding.

Links are handled in private chats only; in a group use inline mode.";

/// Registered site ids joined for user-facing error hints, derived from the
/// `x_media` site registry so adding a site never requires updating command
/// prose.
pub(super) fn supported_sites_list() -> String {
    let ids = x_media::site::site_ids();
    match ids.as_slice() {
        [] => String::new(),
        [only] => (*only).to_string(),
        [head @ .., last] => format!("{} or {last}", head.join(", ")),
    }
}

/// Runs one parsed command. Takes its context (stores + the sender) and the
/// `Bot`, the same shape [`crate::handlers::handle_message`] uses: `bot` is
/// only for the calls the [`MediaSender`] surface does not carry (channel
/// admin lookups, group member lookups).
///
/// [`MediaSender`]: crate::media_sender::MediaSender
pub(crate) async fn execute_command(
    ctx: &AppContext<'_>,
    bot: &Bot,
    message: &Message,
    command: Command,
) -> Result<(), RequestError> {
    match command {
        Command::Start => {
            ctx.sender
                .send_message(message.chat.id, START_TEXT.to_string(), None, None)
                .await?;
            Ok(())
        }
        Command::Help => {
            ctx.sender
                .send_message(
                    message.chat.id,
                    format!("{}\n\n{}", Command::descriptions(), HELP_FOOTER),
                    None,
                    None,
                )
                .await?;
            Ok(())
        }
        Command::SetForwardChannel(channel) => {
            config::handle_set_forward_channel(ctx, bot, message, channel).await
        }
        Command::RemoveForwardChannel => {
            config::handle_remove_forward_channel(ctx, bot, message).await
        }
        Command::EditBeforeForward => config::handle_edit_before_forward(ctx, bot, message).await,
        Command::SetTemplate(name) => config::handle_set_template(ctx, bot, message, name).await,
        Command::RemoveTemplate(name) => {
            config::handle_remove_template(ctx, bot, message, name).await
        }
        Command::Settings => config::handle_settings(ctx, message).await,
        Command::SetFormat(arg) => config::handle_set_format(ctx, bot, message, arg).await,
        Command::BotDict => admin::handle_bot_dict(ctx, message).await,
        Command::Status => admin::handle_status(ctx, message).await,
        Command::RecheckPixiv => admin::handle_recheck_pixiv(ctx, message).await,
        Command::ClearCache(arg) => admin::handle_clear_cache(ctx, message, arg).await,
        Command::Test(arg) => inspect::handle_test(ctx, message, arg).await,
        Command::Debug(arg) => inspect::handle_debug(ctx, message, arg).await,
    }
}

pub(super) fn is_bot_admin(ctx: &AppContext<'_>, message: &Message) -> bool {
    message
        .from
        .as_ref()
        .is_some_and(|user| ctx.config.admin_ids.contains(&(user.id.0 as i64)))
}

pub(super) fn is_chat_admin_member(member: &teloxide::types::ChatMember) -> bool {
    matches!(
        member.kind,
        teloxide::types::ChatMemberKind::Owner(_)
            | teloxide::types::ChatMemberKind::Administrator(_)
    )
}

/// Gate for commands that mutate a chat's settings: always allowed in private
/// chats or for bot admins; groups/supergroups require group admin status.
pub(super) async fn require_chat_admin(
    ctx: &AppContext<'_>,
    bot: &Bot,
    message: &Message,
) -> Result<bool, RequestError> {
    if message.chat.is_private() || is_bot_admin(ctx, message) {
        return Ok(true);
    }
    if message.chat.is_group() || message.chat.is_supergroup() {
        let Some(sender) = message.from.as_ref() else {
            reply(
                ctx.sender,
                message.chat.id.0,
                message.id,
                "Only group administrators can change chat settings.",
            )
            .await?;
            return Ok(false);
        };
        match bot.get_chat_member(message.chat.id, sender.id).await {
            Ok(member) if is_chat_admin_member(&member) => return Ok(true),
            Ok(_) => {
                reply(
                    ctx.sender,
                    message.chat.id.0,
                    message.id,
                    "Only group administrators can change chat settings.",
                )
                .await?;
                return Ok(false);
            }
            Err(e) => {
                log::warn!("failed to verify group admin in {}: {e}", message.chat.id);
                reply(
                    ctx.sender,
                    message.chat.id.0,
                    message.id,
                    "Could not verify your group administrator status.",
                )
                .await?;
                return Ok(false);
            }
        }
    }
    reply(
        ctx.sender,
        message.chat.id.0,
        message.id,
        "Only group administrators can change chat settings.",
    )
    .await?;
    Ok(false)
}

/// The gate the admin-only commands share: `Some(sender_id)` for an admin,
/// `None` after the refusal has been sent (the command then returns).
pub(super) async fn require_admin(
    ctx: &AppContext<'_>,
    message: &Message,
) -> Result<Option<i64>, RequestError> {
    if is_bot_admin(ctx, message) {
        let sender_id = message
            .from
            .as_ref()
            .map(|user| user.id.0 as i64)
            .unwrap_or(-1);
        return Ok(Some(sender_id));
    }
    reply(ctx.sender, message.chat.id.0, message.id, "Admin only.").await?;
    Ok(None)
}

/// Truncates `text` to at most `max` bytes (on a UTF-8 char boundary).
/// Telegram's message limit is character-based, so this remains conservative
/// for non-ASCII text.
pub(super) fn cap_text(text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let end = text.floor_char_boundary(max.saturating_sub(1));
    format!("{}…", &text[..end])
}

/// Convenience helper for replying to a command message.
pub(super) async fn reply_to_cmd(
    ctx: &AppContext<'_>,
    message: &Message,
    text: impl Into<String>,
) -> Result<(), RequestError> {
    reply(ctx.sender, message.chat.id.0, MessageId(message.id.0), text).await
}

/// Bot profile texts (Bot API `setMyDescription` / `setMyShortDescription`):
/// shown on the bot's profile page and in the share sheet. Without them a
/// shared link says nothing about what the bot does.
const BOT_DESCRIPTION: &str = "\
Send a post link from X/Twitter, Pixiv, Bluesky, Misskey (misskey.io) or Bilibili and get its images, videos and GIFs back with the title, author and tags.
Links are handled in private chats; a group can use inline mode. /help lists every command.";
const BOT_SHORT_DESCRIPTION: &str =
    "Post links (X, Pixiv, Bluesky, Misskey, Bilibili) -> media messages";

/// Registers the bot's command list with Telegram so clients show it in the
/// `/` menu (Bot API `setMyCommands`), plus its profile description texts.
pub async fn register_commands(bot: &Bot) -> Result<(), RequestError> {
    let commands = Command::bot_commands();
    bot.set_my_commands(commands.clone()).await?;
    log::info!("registered {} commands", commands.len());
    // Profile texts are cosmetic: a failure (rare) must not abort startup.
    if let Err(e) = bot.set_my_description().description(BOT_DESCRIPTION).await {
        log::warn!("failed to set the bot description: {e}");
    }
    if let Err(e) = bot
        .set_my_short_description()
        .short_description(BOT_SHORT_DESCRIPTION)
        .await
    {
        log::warn!("failed to set the bot short description: {e}");
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod test_helpers {
    use teloxide::types::Message;

    /// A private message from `user_id`, as the dispatcher would hand it over.
    pub(super) fn message_from(user_id: i64, text: &str) -> Message {
        serde_json::from_value(serde_json::json!({
            "message_id": 2,
            "date": 0,
            "chat": { "id": 1, "type": "private" },
            "from": { "id": user_id, "is_bot": false, "first_name": "u" },
            "text": text,
        }))
        .expect("a minimal message deserializes")
    }

    pub(super) fn group_message(chat_id: i64, user_id: Option<i64>, text: &str) -> Message {
        let mut val = serde_json::json!({
            "message_id": 2,
            "date": 0,
            "chat": { "id": chat_id, "type": "supergroup", "title": "g" },
            "text": text,
        });
        if let Some(uid) = user_id {
            val["from"] = serde_json::json!({ "id": uid, "is_bot": false, "first_name": "u" });
        }
        serde_json::from_value(val).expect("group message deserializes")
    }
}

#[cfg(test)]
mod tests {
    use super::test_helpers::message_from;
    use super::{Command, HELP_FOOTER, START_TEXT, cap_text, execute_command};
    use crate::ctx::test_support::{TestStores, api_error};
    use crate::media_sender::test_support::{MockSender, Outcome};
    use teloxide::Bot;
    use teloxide::utils::command::{BotCommands, ParseError};
    use x_media::site::FORMAT_PLACEHOLDERS;

    #[tokio::test]
    async fn the_executor_uses_the_context_it_is_given() {
        let sender = MockSender::scripted(vec![Outcome::MessageOk], || api_error("boom"));
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let bot = Bot::new("42:TEST");
        let message = message_from(5, "/settings");

        execute_command(&ctx, &bot, &message, Command::Settings)
            .await
            .unwrap();
        assert!(
            sender.messages()[0].contains("Forward channel: not set"),
            "{:?}",
            sender.messages()
        );

        execute_command(
            &ctx,
            &bot,
            &message,
            Command::SetFormat("twitter {author}: {content}".into()),
        )
        .await
        .unwrap();
        assert_eq!(
            stores.chat_store().get(1).await.format_for("twitter"),
            "{author}: {content}"
        );
        execute_command(&ctx, &bot, &message, Command::SetFormat("twitter -".into()))
            .await
            .unwrap();
        assert_eq!(stores.chat_store().get(1).await.format_for("twitter"), "");
    }

    #[test]
    fn cap_text_cuts_on_a_char_boundary() {
        assert_eq!(cap_text("short".into(), 10), "short");
        assert_eq!(cap_text("exactly".into(), 7), "exactly");
        assert_eq!(cap_text("truncated".into(), 5), "trun…");
        assert_eq!(cap_text("aaaa漢bb".into(), 6), "aaaa…");
    }

    #[test]
    fn help_and_start_cover_what_the_command_list_cannot() {
        for placeholder in FORMAT_PLACEHOLDERS {
            assert!(
                HELP_FOOTER.contains(&format!("{{{placeholder}}}")),
                "help does not document {{{placeholder}}}"
            );
        }
        assert!(HELP_FOOTER.contains("private chats only"));
        assert!(HELP_FOOTER.contains("[]"));
        assert!(START_TEXT.contains("inline mode"));
        assert!(START_TEXT.contains("/help"));
        assert!(HELP_FOOTER.chars().count() < 2000);
        assert!(START_TEXT.chars().count() < 2000);
    }

    #[test]
    fn every_command_is_registered_and_parses() {
        let registered: Vec<String> = Command::bot_commands()
            .into_iter()
            .map(|command| command.command.trim_start_matches('/').to_string())
            .collect();
        for expected in [
            "start",
            "help",
            "settings",
            "set_forward_channel",
            "remove_template",
            "set_format",
            "test",
            "debug",
        ] {
            assert!(
                registered.iter().any(|name| name == expected),
                "{expected} missing from {registered:?}"
            );
        }
        for command in Command::bot_commands() {
            assert!(
                command.description.chars().count() <= 256,
                "{}: description too long",
                command.command
            );
        }
    }

    #[test]
    fn every_documented_invocation_parses() {
        type Check = fn(&Command) -> bool;
        let cases: Vec<(&str, Check)> = vec![
            ("/start", |c| matches!(c, Command::Start)),
            ("/help", |c| matches!(c, Command::Help)),
            ("/settings", |c| matches!(c, Command::Settings)),
            ("/edit_before_forward", |c| {
                matches!(c, Command::EditBeforeForward)
            }),
            ("/remove_forward_channel", |c| {
                matches!(c, Command::RemoveForwardChannel)
            }),
            ("/bot_dict", |c| matches!(c, Command::BotDict)),
            ("/status", |c| matches!(c, Command::Status)),
            ("/recheck_pixiv", |c| matches!(c, Command::RecheckPixiv)),
            (
                "/set_forward_channel @a_channel",
                |c| matches!(c, Command::SetForwardChannel(a) if a == "@a_channel"),
            ),
            (
                "/set_template tpl",
                |c| matches!(c, Command::SetTemplate(a) if a == "tpl"),
            ),
            (
                "/remove_template tpl",
                |c| matches!(c, Command::RemoveTemplate(a) if a == "tpl"),
            ),
            (
                "/set_format twitter {author}: {title}",
                |c| matches!(c, Command::SetFormat(a) if a == "twitter {author}: {title}"),
            ),
            (
                "/set_format twitter -",
                |c| matches!(c, Command::SetFormat(a) if a == "twitter -"),
            ),
            (
                "/clear_cache",
                |c| matches!(c, Command::ClearCache(a) if a.is_empty()),
            ),
            (
                "/clear_cache https://x.com/u/status/1",
                |c| matches!(c, Command::ClearCache(a) if a == "https://x.com/u/status/1"),
            ),
            (
                "/test https://x.com/u/status/1",
                |c| matches!(c, Command::Test(a) if a == "https://x.com/u/status/1"),
            ),
            (
                "/debug https://x.com/u/status/1",
                |c| matches!(c, Command::Debug(a) if a == "https://x.com/u/status/1"),
            ),
        ];

        for (text, ok) in cases {
            match Command::parse(text, "") {
                Ok(parsed) => assert!(ok(&parsed), "{text} parsed as the wrong variant"),
                Err(e) => panic!("{text} did not parse: {e}"),
            }
        }
        assert!(matches!(
            Command::parse("/status@mybot", "mybot"),
            Ok(Command::Status)
        ));
        assert!(matches!(
            Command::parse("/recheck_pixiv@mybot", "mybot"),
            Ok(Command::RecheckPixiv)
        ));
    }

    #[test]
    fn parse_single_arg_matches_split_semantics() {
        assert!(matches!(
            Command::parse("/set_forward_channel", ""),
            Ok(Command::SetForwardChannel(arg)) if arg.is_empty()
        ));
        assert!(matches!(
            Command::parse("/set_template tpl", ""),
            Ok(Command::SetTemplate(arg)) if arg == "tpl"
        ));
        assert!(matches!(
            Command::parse("/set_forward_channel @a extra", ""),
            Err(ParseError::TooManyArguments {
                expected: 1,
                found: 2,
                ..
            })
        ));
        assert!(matches!(
            Command::parse("/remove_template a b c", ""),
            Err(ParseError::TooManyArguments {
                expected: 1,
                found: 3,
                ..
            })
        ));
    }

    #[test]
    fn command_description_and_bot_username_parsing() {
        let desc = Command::descriptions().to_string();
        assert!(desc.contains("Misskey"), "{desc}");
        assert!(desc.contains("Bilibili"), "{desc}");
        assert!(matches!(
            Command::parse("/help@test_bot", "test_bot"),
            Ok(Command::Help)
        ));
        assert!(Command::parse("/help@other_bot", "test_bot").is_err());
    }
}
