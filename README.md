# TelegramXMediaBot

[English](README.en.md)

将 X / Twitter、Pixiv、Bluesky、Misskey (`misskey.io`)、Bilibili 动态以及 Danbooru / Gelbooru / Yande.re / Konachan 链接转换为 Telegram 媒体消息的机器人，附带标题、作者与标签。

## 功能

- **多平台媒体抓取**：支持图片、视频与 GIF；Pixiv ugoira 动图、Bluesky HLS 与 Misskey/Booru WebM 视频自动转码为 MP4；Bilibili 动态支持图片/动图（内嵌视频发送封面）；Danbooru/Gelbooru/Yande.re/Konachan 自动映射原图、降级回退图与分级标签
- **智能排版与处理**：多图按每批 10 张发送，超限图片自动压缩；纯文字帖以 HTML 文本发送，长正文自动收起为可折叠引用块
- **内联模式与缓存**：支持 `@bot <链接>` 内联发送（需 Referer 或本地转码的媒体在未缓存时跳过）；发送成功后缓存 Telegram `file_id`，重复链接直接本地重发
- **多目标转发、路由与交互编辑**：支持绑定多个命名转发频道或超级群组 Forum Topic 话题、按敏感度（NSFW）/站点自动路由；转发前编辑卡片支持原地切换目标、剧透遮罩、静默转发、三态原图文件模式（关闭/附带原图/仅发原图）、一键恢复原案、分页模板套用，以及按站点自定义 caption 格式
- **失败重试**：发送失败自动持久化重试，耗尽后通知失败原因
- **多语言支持**：内置英文、简体中文、繁体中文与日语，默认跟随用户 Telegram 客户端语言自动切换，也支持通过 `/language` 按聊天覆盖或 `DEFAULT_LANGUAGE` 设置全局回退语言

## 快速开始

### Docker（推荐）

```bash
cp .env.example .env   # 填写 TELOXIDE_TOKEN 等配置（文件内含注释）

# 直接运行镜像（轮询模式）
docker run --rm -d --name tgxmb --env-file .env -v ./data:/app/data \
  yoursfunny/telegram-twitter-media-bot:latest

# 或使用仓库自带编排（含 nginx-proxy + acme-companion）
docker compose up -d
```

### 本地运行

```bash
export TELOXIDE_TOKEN=<token>          # 必填
export PIXIV_REFRESH_TOKEN=<token>     # 可选，未设置则禁用 Pixiv
cargo run -p xmedia-bot
```

> 本地运行需安装 `ffmpeg`（Docker 镜像已内置）。

### Webhook 部署

`docker-compose.yml` 内置 `nginx-proxy` + `acme-companion`，实例配置统一写在 `.env` 中，Telegram 仅支持 `443 / 80 / 88 / 8443` 端口，开启 `WEBHOOK=true` 时须设置 `WEBHOOK_SECRET_TOKEN`，并同时暴露 `/health` 健康检查接口。

- **域名部署**：将 DNS A 记录指向服务器；在 `.env` 设置 `VIRTUAL_HOST`、`WEBHOOK_URL` 与 `ACME_HOST`，并取消 `docker-compose.yml` 中 `ACME_HOST` 行注释即可自动签发和续期证书。

<details>
<summary>仅公网 IP 部署（Let's Encrypt shortlived + acme.sh）</summary>

需公网 80 端口可达（`http-01` 验证），证书有效期约 7 天，通过 `acme.sh` 自动续期：

1. 在 `docker-compose.yml` 增加 `acme-ip` 服务：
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
2. 首次签发（替换 `<SERVER_IP>`）：
   ```bash
   docker compose exec acme-ip acme.sh --issue --server letsencrypt \
     -d <SERVER_IP> --cert-profile shortlived --days 3 \
     --webroot /usr/share/nginx/html \
     --install-cert --cert-file /acme.sh/<SERVER_IP>.crt \
     --key-file /acme.sh/<SERVER_IP>.key \
     --reloadcmd "curl --unix-socket /var/run/docker.sock -X POST http://localhost/containers/nginx-proxy/kill?signal=HUP"
   ```
3. `.env` 设置 `VIRTUAL_HOST=<SERVER_IP>`、`DEFAULT_HOST=<SERVER_IP>`、`WEBHOOK_URL=https://<SERVER_IP>/`（无需 `WEBHOOK_CERT`）。

</details>

<details>
<summary>环境变量说明</summary>

| 变量 | 默认值 | 说明 |
|---|---|---|
| `TELOXIDE_TOKEN` | — | Bot token（必填） |
| `PIXIV_REFRESH_TOKEN` | — | Pixiv 刷新令牌；未设置则禁用 Pixiv |
| `TWITTER_AUTH_TOKEN` | — | x.com 登录态 Cookie `auth_token`，用于获取 NSFW 推文及在匿名访客接口受限时回退至登录态 GraphQL |
| `BILIBILI_COOKIE` | — | B 站完整 Cookie 串（`SESSDATA=…; bili_jct=…`），仅出口 IP 持续风控（`-352`/412）时需要 |
| `DANBOORU_USERNAME` / `DANBOORU_API_KEY` | — | Danbooru 用户名与 API Key（可选，HTTP Basic Auth）；公开帖子可匿名抓取，配置后可提升限流并访问受限帖 |
| `GELBOORU_USER_ID` / `GELBOORU_API_KEY` | — | Gelbooru 账号 `user_id` 与 `api_key`（Gelbooru API 强制要求）；未设置则禁用 Gelbooru |
| `BOT_ADMIN` | — | 管理员聊天 ID（逗号分隔），用于接收启停通知、风控/鉴权告警与管理员命令 |
| `ALLOWED_USERS` / `ALLOWED_CHATS` | — | 允许使用机器人的用户 ID / 聊天 ID 白名单（逗号分隔）；两者均未设置时不限制，管理员始终不受限制 |
| `EDIT_MESSAGE_TTL_SECONDS` | `86400` | 转发前编辑提示的过期时间（秒） |
| `LINK_CACHE_TTL_SECONDS` | `604800` | 链接缓存过期时间（秒，默认 7 天） |
| `CAPTION_QUOTE_TEXT_CHARS` | `200` | 正文达到该字符数时用可折叠引用块展示，`0` 关闭 |
| `DEFAULT_LANGUAGE` | `en` | 未显式设置聊天语言且用户 Telegram 语言不支持时的默认回退语言（可选 `en`、`zh-CN`、`zh-TW`、`ja`） |
| `DATA_DIR` | `data` | SQLite 数据文件 `task_queue.db` 目录 |
| `RUST_LOG` | `info,hyper_util=warn,reqwest=warn,h2=warn,rustls=warn` | 日志级别（排障可直接用 `debug`，底层 HTTP/TLS 库仍默认保持 `warn`，或显式写 `debug,reqwest=debug`） |
| `TELOXIDE_PROXY` | — | HTTP 代理（如 `http://127.0.0.1:10808`）；**不可留空值**，不用请删除该行；容器内需手动加入 `docker-compose.yml` 并改用 `host.docker.internal` |
| `LOCAL_USER_ID` | `9001` | 容器内运行用户 UID |
| `WEBHOOK` | `false` | 设为 `true` 启用 Webhook 模式（默认轮询） |
| `WEBHOOK_LISTEN` / `WEBHOOK_PORT` | `0.0.0.0` / `8443` | Webhook 容器内监听地址与端口 |
| `WEBHOOK_URL` | — | 对外公网 HTTPS 地址（`https://域名/` 或 `https://IP/`） |
| `WEBHOOK_SECRET_TOKEN` | — | Webhook 校验令牌（`WEBHOOK=true` 时必填） |
| `WEBHOOK_CERT` | — | 自签名证书路径（仅用于 Telegram 侧校验） |
| `VIRTUAL_HOST` / `VIRTUAL_PORT` | — / `8443` | `nginx-proxy` 路由域名/IP 与转发端口 |
| `ACME_HOST` / `DEFAULT_EMAIL` | — | `acme-companion` 自动签发域名与通知邮箱 |
| `DEFAULT_HOST` | — | `nginx-proxy` 默认 vhost（纯 IP 访问时需要） |

</details>

## 命令

| 命令 | 说明 |
|---|---|
| `/start` | 显示简介与支持的站点 |
| `/help` | 显示全部命令及用法 |
| `/language [语言码\|auto]` | 查看或切换聊天语言（可选 `en`、`zh-CN`、`zh-TW`、`ja`；`auto` 恢复自动跟随客户端语言） |
| `/set_forward_channel [名称] <目标> [话题ID]` | 设置或添加命名转发目标（支持 `@频道`、频道/群 ID、`-100…/话题ID` 或 `t.me` 话题链接） |
| `/remove_forward_channel [名称\|all]` | 移除指定转发目标（仅 1 个目标时可省略名称；传 `all` 清除全部） |
| `/set_route [规则] [目标\|-]` | 查看或配置自动路由规则（`default`/`nsfw`/`site:<站点>`，优先级：NSFW > 站点 > 默认；`-` 清除规则） |
| `/original_file [off\|attach\|replace]` | 查看或设置聊天默认的原图文件转发模式（`off` 仅预览、`attach` 预览+附带原图文件、`replace` 仅原图文件替代照片） |
| `/max_pages [1-100\|off]` | 查看或设置单帖最大发送页数上限（防多页漫画刷屏与限流；在链接后附带 `#p1-4`、`#p2,5-` 等语法可手动选页并覆盖上限） |
| `/edit_before_forward` | 开关「转发前编辑」：发送后弹出动态状态卡片，可回复改文案、一键恢复原案、套用分页模板、切换目标/剧透/静音/三态原图模式，点确认转发或跳过 |
| `/set_template <名称>` | 回复一条包含 `[]` 的消息保存为模板（转发时 `[]` 替换为原帖链接） |
| `/remove_template <名称>` | 删除指定模板 |
| `/settings` | 查看当前聊天的转发、格式与模板配置 |
| `/set_format <站点> <格式>` | 自定义站点 caption 格式（站点：`twitter`/`bsky`/`pixiv`/`misskey`/`bilibili`/`danbooru`/`gelbooru`/`yandere`/`konachan`；占位符：`{url}` `{author}` `{author_url}` `{title}` `{content}` `{tags}`；填 `-` 恢复默认） |
| `/test <链接>` | 发送媒体但不触发频道转发或编辑提示 |
| `/debug <链接>` | 仅解析链接并返回元数据与 caption 预览，不发送媒体 |
| `/clear_cache [链接]` | 清空链接缓存（仅管理员；省略链接清空全部） |
| `/status` | 查看运行状态：运行时长、DB/队列/站点状态与近期错误（仅管理员） |
| `/recheck_pixiv` | 重新校验令牌并重新启用 Pixiv（仅管理员） |
| `/bot_dict` | 查看当前聊天状态（调试用，仅管理员） |

> 链接解析仅在私聊生效（群聊会提示使用私聊或内联模式，频道静默）；命令在任意聊天可用（群聊中修改配置需群管理员权限）。

## 备注

- 数据持久化于 `data/task_queue.db`（Docker 部署挂载 `./data:/app/data`）
- 测试：`cargo test --workspace`
