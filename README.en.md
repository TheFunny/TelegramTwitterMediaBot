# TelegramXMediaBot

[中文](README.md)

A Telegram bot that converts post links from X / Twitter, Pixiv, Bluesky, Misskey (`misskey.io`), Bilibili dynamics, and Danbooru / Gelbooru / Yande.re / Konachan into media messages with title, author, and tags.

## Features

- **Multi-site media fetching**: Images, videos, and GIFs; automatically transcodes Pixiv ugoira, Bluesky HLS, and Misskey/Booru WebM videos to MP4; sends Bilibili dynamic images/GIFs (cover image for embedded videos); supports Danbooru, Gelbooru, Yande.re, and Konachan with original/sample fallbacks and tag metadata
- **Smart formatting & handling**: Splits media into batches of 10 and auto-compresses oversized photos; delivers text-only posts as HTML messages and collapses long post bodies into expandable blockquotes
- **Inline mode & caching**: Supports `@bot <link>` inline queries (skips uncached media requiring a Referer or local transcoding); caches Telegram `file_id`s locally to re-send repeat links without re-fetching
- **Multi-target forwarding, routing & interactive editing**: Bind multiple named channels or supergroup Forum Topics with automatic NSFW/per-site routing; the edit-before-forward status card supports target switching, spoiler & silent toggles, 3-state lossless original file mode (`off`/`attach`/`replace`), caption restore, paginated templates, and per-site caption formats
- **Persistent retries**: Automatically retries failed sends with persistence and notifies on permanent failure
- **Multi-language UI**: Ships with English (`en`), Simplified Chinese (`zh-CN`), Traditional Chinese (`zh-TW`), and Japanese (`ja`); auto-detects each user's Telegram client language with per-chat `/language` override and `DEFAULT_LANGUAGE` fallback

## Quick Start

### Docker (Recommended)

```bash
cp .env.example .env   # Fill in TELOXIDE_TOKEN and options (documented inline)

# Run prebuilt image directly (polling mode)
docker run --rm -d --name tgxmb --env-file .env -v ./data:/app/data \
  yoursfunny/telegram-twitter-media-bot:latest

# Or use the bundled compose stack (nginx-proxy + acme-companion)
docker compose up -d
```

### Local Run

```bash
export TELOXIDE_TOKEN=<token>          # Required
export PIXIV_REFRESH_TOKEN=<token>     # Optional; Pixiv is disabled without it
cargo run -p xmedia-bot
```

> Local runs require `ffmpeg` in `PATH` (bundled in the Docker image).

### Webhook Deployment

`docker-compose.yml` bundles `nginx-proxy` + `acme-companion` and reads all instance values from `.env`. Telegram only accepts ports `443 / 80 / 88 / 8443`; `WEBHOOK_SECRET_TOKEN` is required when `WEBHOOK=true`, and a `/health` endpoint is exposed for health checks.

- **With a domain**: Point a DNS A record to your server, set `VIRTUAL_HOST`, `WEBHOOK_URL`, and `ACME_HOST` in `.env`, and uncomment `ACME_HOST` in `docker-compose.yml` for automatic certificate issuance and renewal.

<details>
<summary>Public IP only (Let's Encrypt shortlived + acme.sh)</summary>

Requires public port 80 (`http-01` validation); certificates last ~7 days and renew automatically via `acme.sh`:

1. Add an `acme-ip` service to `docker-compose.yml`:
   ```yaml
   acme-ip:
     image: neilpang/acme.sh
     container_name: acme-ip
     command: daemon
     restart: always
     volumes:
       - certs:/acme.sh
       - html:/usr/share/nginx/html
       - /var/run/docker.sock:/var/run/docker.sock:ro
     networks: [proxy]
   ```
2. Issue the initial certificate (replace `<SERVER_IP>`):
   ```bash
   docker compose exec acme-ip acme.sh --issue --server letsencrypt \
     -d <SERVER_IP> --cert-profile shortlived --days 3 \
     --webroot /usr/share/nginx/html \
     --install-cert --cert-file /acme.sh/<SERVER_IP>.crt \
     --key-file /acme.sh/<SERVER_IP>.key \
     --reloadcmd "curl --unix-socket /var/run/docker.sock -X POST http://localhost/containers/nginx-proxy/kill?signal=HUP"
   ```
3. Set `VIRTUAL_HOST=<SERVER_IP>`, `DEFAULT_HOST=<SERVER_IP>`, and `WEBHOOK_URL=https://<SERVER_IP>/` in `.env` (no `WEBHOOK_CERT` needed).

</details>

<details>
<summary>Environment variables</summary>

| Variable | Default | Description |
|---|---|---|
| `TELOXIDE_TOKEN` | — | Bot token (required) |
| `PIXIV_REFRESH_TOKEN` | — | Pixiv refresh token; Pixiv is disabled when unset |
| `TWITTER_AUTH_TOKEN` | — | Logged-in x.com `auth_token` cookie, used for NSFW tweets and as a fallback when anonymous guest GraphQL fails |
| `BILIBILI_COOKIE` | — | Full Bilibili cookie string (`SESSDATA=…; bili_jct=…`), needed only if egress IP stays risk-controlled (`-352`/412) |
| `DANBOORU_USERNAME` / `DANBOORU_API_KEY` | — | Optional Danbooru username & API key (HTTP Basic Auth) for higher rate limits and account-gated posts; public posts work anonymously |
| `GELBOORU_USER_ID` / `GELBOORU_API_KEY` | — | Gelbooru `user_id` & `api_key` (required by Gelbooru's API); Gelbooru is disabled when unset |
| `BOT_ADMIN` | — | Comma-separated admin chat IDs for start/stop notices, auth/risk-control alerts, and admin commands |
| `ALLOWED_USERS` / `ALLOWED_CHATS` | — | Optional comma-separated user/chat ID allowlists; open to all when both are unset, and admins are always allowed |
| `EDIT_MESSAGE_TTL_SECONDS` | `86400` | Edit-before-forward prompt expiry in seconds |
| `LINK_CACHE_TTL_SECONDS` | `604800` | Link cache expiry in seconds (7 days) |
| `CAPTION_QUOTE_TEXT_CHARS` | `200` | Collapse post body into a blockquote at or above this character count (`0` disables) |
| `DEFAULT_LANGUAGE` | `en` | Fallback UI language when neither a per-chat override nor the user's Telegram language matches (`en`, `zh-CN`, `zh-TW`, `ja`) |
| `DATA_DIR` | `data` | Directory for the SQLite database `task_queue.db` |
| `RUST_LOG` | `info,hyper_util=warn,reqwest=warn,h2=warn,rustls=warn` | Log filter (`RUST_LOG=debug` keeps noisy HTTP/TLS crates at `warn` unless overridden, e.g. `debug,reqwest=debug`) |
| `TELOXIDE_PROXY` | — | HTTP proxy (e.g. `http://127.0.0.1:10808`); **never leave blank** (omit when unused); in Docker add it to `docker-compose.yml` using `host.docker.internal` |
| `LOCAL_USER_ID` | `9001` | UID inside the container |
| `WEBHOOK` | `false` | Set `true` to enable webhook mode (polling by default) |
| `WEBHOOK_LISTEN` / `WEBHOOK_PORT` | `0.0.0.0` / `8443` | Listen address and port inside the container |
| `WEBHOOK_URL` | — | Public HTTPS URL (`https://domain/` or `https://IP/`) |
| `WEBHOOK_SECRET_TOKEN` | — | Webhook verification token (required when `WEBHOOK=true`) |
| `WEBHOOK_CERT` | — | Self-signed certificate path (Telegram-side validation only) |
| `VIRTUAL_HOST` / `VIRTUAL_PORT` | — / `8443` | `nginx-proxy` public domain/IP and container target port |
| `ACME_HOST` / `DEFAULT_EMAIL` | — | `acme-companion` certificate domain and notification email |
| `DEFAULT_HOST` | — | Default `nginx-proxy` vhost (needed for IP-only access) |

</details>

## Commands

| Command | Description |
|---|---|
| `/start` | Show introduction and supported sites |
| `/help` | List all commands and usage |
| `/language [code\|auto]` | View or switch chat language (`en`, `zh-CN`, `zh-TW`, `ja`, or `auto` to follow client language) |
| `/set_forward_channel [name] <target> [topic_id]` | Set or add a named forward target (`@channel`, ID, `-100…/topic_id`, or `t.me` topic link) |
| `/remove_forward_channel [name\|all]` | Remove a forward target (omit name when only one is set; `all` removes every target) |
| `/set_route [rule] [target\|-]` | View or set auto-routing rules (`default`/`nsfw`/`site:<site>`, priority: NSFW > site > default; `-` clears a rule) |
| `/original_file [off\|attach\|replace]` | View or set default lossless original image file forwarding mode (`off`, `attach` preview + originals, `replace` originals only) |
| `/max_pages [1-100\|off]` | View or set the per-post page cap (prevents multi-page spam/flooding; append `#p1-4`, `#p2,5-`, etc. after any link to pick specific pages) |
| `/edit_before_forward` | Toggle edit-before-forward: opens a live status card to edit/restore caption, apply paginated templates, switch targets, toggle spoiler/silent/3-state original file mode, then Confirm or Skip |
| `/set_template <name>` | Reply to a message containing `[]` to save a template (`[]` is replaced with the post URL) |
| `/remove_template <name>` | Delete a saved template |
| `/settings` | Show this chat's forwarding, format, and template settings |
| `/set_format <site> <format>` | Customize caption format for a site (`twitter`/`bsky`/`pixiv`/`misskey`/`bilibili`/`danbooru`/`gelbooru`/`yandere`/`konachan`; placeholders: `{url}` `{author}` `{author_url}` `{title}` `{content}` `{tags}`; `-` resets to default) |
| `/test <link>` | Send media without forwarding or opening an edit prompt |
| `/debug <link>` | Parse a link and preview metadata and caption without sending media |
| `/clear_cache [link]` | Clear link cache (admin only; omit link to clear all) |
| `/status` | Show runtime status: uptime, DB/queue/site states, and recent errors (admin only) |
| `/recheck_pixiv` | Re-validate token and re-enable Pixiv (admin only) |
| `/bot_dict` | Dump raw chat state for debugging (admin only) |

> Link processing works in private chats only (groups get a hint to use private chat or inline mode; channels stay silent). Commands work in any chat (modifying settings in groups requires group admin permission).

## Notes

- State is persisted in `data/task_queue.db` (bind-mount `./data:/app/data` in Docker)
- Tests: `cargo test --workspace`
