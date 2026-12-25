//! Test support: a scripted [`MediaSender`] mock (no Telegram API involved)
//! and the stand-in Telegram API the real-`Bot` tests talk to.
//!
//! [`MediaSender`]: super::MediaSender

use super::*;
use parking_lot::Mutex;
use teloxide::types::InlineQueryResult;

/// One scripted outcome, consumed front-to-back; the last entry repeats
/// for further calls of the same method kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    GroupOk,
    /// Succeeds like `GroupOk`, returning one typed `Message` per input item
    /// with sequential message ids and per-kind `file_id`s.
    GroupOkTyped,
    GroupErr,
    AnimationOk,
    AnimationErr,
    DocumentOk,
    /// Succeeds like `DocumentOk`, returning a typed document `Message` with a
    /// sequential message id and `doc-fid-<id>` file id.
    DocumentOkTyped,
    DocumentErr,
    CopyOk,
    CopyErr,
    /// An error from `send_message` (replies are fire-and-forget, so an
    /// error is fine for tests).
    MessageErr,
    /// A successful `send_message`, returning message id [`MockSender::SENT_ID`].
    MessageOk,
    EditOk,
    EditErr,
    ChatAdmin(bool),
    ChatAdminErr,
    ChannelCheck(ChannelValidation),
    ChannelCheckErr,
}

/// A stand-in for `api.telegram.org` for the tests that must drive a real
/// `Bot` — its request building, the per-chat limiter, the bot-wide budget
/// — which the scripted mock bypasses entirely. Records every call and
/// answers the smallest result each method needs.
pub(crate) mod fake_api {
    use parking_lot::Mutex;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    pub(crate) struct FakeApi {
        url: url::Url,
        calls: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
        server: tokio::task::JoinHandle<()>,
    }

    impl FakeApi {
        /// Binds an ephemeral port and serves until dropped.
        pub(crate) async fn start() -> FakeApi {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let calls = Arc::new(Mutex::new(Vec::new()));
            let recorded = Arc::clone(&calls);
            let server = tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let recorded = Arc::clone(&recorded);
                    tokio::spawn(async move {
                        let Some((method, body)) = read_request(&mut socket).await else {
                            return;
                        };
                        recorded.lock().push((method.clone(), body));
                        let payload = serde_json::json!({
                            "ok": true,
                            "result": canned_result(&method),
                        })
                        .to_string();
                        let response = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                             content-length: {}\r\nconnection: close\r\n\r\n{}",
                            payload.len(),
                            payload
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                        let _ = socket.flush().await;
                    });
                }
            });
            FakeApi {
                // Trailing slash: teloxide appends `bot<token>/<method>`.
                url: url::Url::parse(&format!("http://{addr}/")).unwrap(),
                calls,
                server,
            }
        }

        /// Where to point a `Bot`: `Bot::new(token).set_api_url(api.url())`.
        pub(crate) fn url(&self) -> url::Url {
            self.url.clone()
        }

        /// Method names in call order.
        pub(crate) fn methods(&self) -> Vec<String> {
            self.calls.lock().iter().map(|(m, _)| m.clone()).collect()
        }

        /// The JSON body of the first call to `method` (`Null` for a body
        /// that is not JSON, i.e. a multipart upload).
        pub(crate) fn body(&self, method: &str) -> serde_json::Value {
            self.calls
                .lock()
                .iter()
                .find(|(m, _)| m == method)
                .map(|(_, body)| body.clone())
                .unwrap_or(serde_json::Value::Null)
        }
    }

    impl Drop for FakeApi {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    /// The smallest result teloxide can deserialize for a method. The names
    /// arrive as the payload type's own — `SendMediaGroup`, not
    /// `sendMediaGroup`: teloxide builds the URL from that, and the Bot API
    /// accepts the spelling.
    fn canned_result(method: &str) -> serde_json::Value {
        match method {
            "CopyMessages" => serde_json::json!([{ "message_id": 11 }]),
            "SendMediaGroup" => serde_json::json!([minimal_message()]),
            "SendMessage" | "SendAnimation" | "SendDocument" | "EditMessageCaption"
            | "EditMessageText" => minimal_message(),
            _ => serde_json::Value::Bool(true),
        }
    }

    fn minimal_message() -> serde_json::Value {
        serde_json::json!({
            "message_id": 1,
            "date": 0,
            "chat": { "id": 1, "type": "private" },
        })
    }

    /// One HTTP/1.1 request: the head up to the blank line, then
    /// `content-length` bytes of body — JSON for most methods, multipart
    /// for the media ones (teloxide sends `SendMediaGroup` that way).
    async fn read_request(socket: &mut TcpStream) -> Option<(String, serde_json::Value)> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = socket.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            let Some(headers_end) = find(&buf, b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&buf[..headers_end]).to_string();
            let length: usize = head
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse().ok())
                })
                .unwrap_or(0);
            let body_start = headers_end + 4;
            while buf.len() < body_start + length {
                let n = socket.read(&mut chunk).await.ok()?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            let method = head
                .lines()
                .next()
                // `POST /bot<token>/<method>`
                .and_then(|line| line.split(' ').nth(1))
                .and_then(|path| path.rsplit('/').next())
                .unwrap_or_default()
                .to_string();
            let body = parse_body(&buf[body_start..], &head);
            return Some((method, body));
        }
    }

    /// The request body as JSON: either the JSON body itself, or a
    /// multipart form flattened into an object (each part's value parsed as
    /// JSON when it is one, so `media` comes back as its array).
    fn parse_body(body: &[u8], head: &str) -> serde_json::Value {
        let content_type = head
            .lines()
            .find(|line| line.to_ascii_lowercase().starts_with("content-type:"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let Some(boundary) = content_type
            .split("boundary=")
            .nth(1)
            .map(|b| b.trim().trim_matches('"').to_string())
        else {
            return serde_json::from_slice(body).unwrap_or_default();
        };
        let text = String::from_utf8_lossy(body);
        let mut fields = serde_json::Map::new();
        for part in text.split(&format!("--{boundary}")).skip(1) {
            let Some((part_head, value)) = part.split_once("\r\n\r\n") else {
                continue;
            };
            let Some(name) = part_head
                .split("name=\"")
                .nth(1)
                .and_then(|rest| rest.split('"').next())
            else {
                continue;
            };
            let value = value.trim_end_matches("\r\n");
            fields.insert(
                name.to_string(),
                serde_json::from_str(value).unwrap_or_else(|_| value.into()),
            );
        }
        serde_json::Value::Object(fields)
    }

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }
}

/// Recorded details of one `send_media_group` call: `(chat_id, opts, spoilers, doc_count)`.
pub(crate) type GroupSendRecord = (i64, ForwardOptions, Vec<bool>, usize);

/// Replays a script and records what was sent, so tests can assert the
/// user-visible text a path produced.
pub(crate) struct MockSender {
    script: Mutex<Vec<Outcome>>,
    cursor: Mutex<usize>,
    calls: Mutex<Vec<&'static str>>,
    messages: Mutex<Vec<String>>,
    /// The reply target of every `send_message`, in order.
    message_replies: Mutex<Vec<Option<i64>>>,
    /// Captions passed to `send_media_group`/`send_document`/`edit_message_caption`, in order.
    captions: Mutex<Vec<String>>,
    /// Number of items passed to each `send_media_group` call, in order.
    group_sizes: Mutex<Vec<usize>>,
    /// Message ID batches passed to each `copy_messages` call, in order.
    copied_batches: Mutex<Vec<Vec<i64>>>,
    /// `(to_chat_id, ForwardOptions)` passed to each `copy_messages` call.
    copied_targets: Mutex<Vec<(i64, ForwardOptions)>>,
    /// `(chat_id, ForwardOptions, has_spoiler_flags, doc_count)` per `send_media_group`.
    group_sends: Mutex<Vec<GroupSendRecord>>,
    /// Serialized `media` strings (`file_id`, URL, or `attach://...`) passed to
    /// each `send_media_group` call, in order.
    group_media: Mutex<Vec<Vec<String>>>,
    /// `(chat_id, ForwardOptions)` per `send_document`.
    doc_sends: Mutex<Vec<(i64, ForwardOptions)>>,
    /// Serialized `InputFile` strings passed to each `send_document` call.
    doc_files: Mutex<Vec<String>>,
    /// Monotonic message id counter used by `GroupOkTyped` and `DocumentOkTyped`.
    next_message_id: Mutex<i64>,
    /// Inline keyboards passed to `send_message` / `edit_message_text`.
    markups: Mutex<Vec<Option<InlineKeyboardMarkup>>>,
    answers: Mutex<Vec<Option<String>>>,
    /// `(chat, message, text)` of every text rewrite, in order.
    edited_texts: Mutex<Vec<(i64, i64, String)>>,
    /// What each `send_animation` handed Telegram: a URL or a file id as that
    /// string, an upload as `attach://<id>`.
    animation_files: Mutex<Vec<String>>,
    /// What every `answer_inline_query` answered with, one entry per result:
    /// `cached_photo:<file id>`, `photo:<url>`, `article:<title>`, and so on.
    /// An answer with no results is recorded as an empty inner vec.
    inline_answers: Mutex<Vec<Vec<String>>>,
    /// Rendered captions / article bodies of each `answer_inline_query`, in order.
    inline_captions: Mutex<Vec<Vec<String>>>,
    /// `InlineAnswerOptions` passed to every `answer_inline_query`, in order.
    inline_options: Mutex<Vec<InlineAnswerOptions>>,
    /// `ChatAction` variants passed to `send_chat_action`, in order.
    chat_actions: Mutex<Vec<ChatAction>>,
    /// Artificial delay applied before `send_chat_action` finishes.
    chat_action_delay: std::time::Duration,
    /// When true, `send_chat_action` returns `self.error()`.
    chat_action_fail: bool,
    /// Artificial delay applied before `copy_messages` finishes, for testing
    /// early callback acknowledgement and concurrency.
    copy_delay: std::time::Duration,
    /// Signaled as soon as `copy_messages` begins waiting on `copy_delay`.
    copy_started: Option<std::sync::Arc<tokio::sync::Notify>>,
    /// Builds the error every `*Err` outcome returns (RequestError is not
    /// cloneable, so the factory recreates it per call).
    error: Box<dyn Fn() -> RequestError + Send + Sync>,
}

/// A one-string description of an inline result: the kind plus the file id it
/// is served from, or the URL it points Telegram at.
fn inline_result_tag(result: &InlineQueryResult) -> String {
    match result {
        InlineQueryResult::CachedPhoto(r) => format!("cached_photo:{}", r.photo_file_id.0),
        InlineQueryResult::CachedVideo(r) => format!("cached_video:{}", r.video_file_id.0),
        InlineQueryResult::CachedMpeg4Gif(r) => format!("cached_gif:{}", r.mpeg4_file_id.0),
        InlineQueryResult::Photo(r) => format!("photo:{}", r.photo_url),
        InlineQueryResult::Video(r) => format!("video:{}", r.video_url),
        InlineQueryResult::Mpeg4Gif(r) => format!("gif:{}", r.mpeg4_url),
        InlineQueryResult::Gif(r) => format!("raw_gif:{}", r.gif_url),
        InlineQueryResult::Article(r) => format!("article:{}", r.title),
        other => format!("{other:?}"),
    }
}

fn inline_result_caption(result: &InlineQueryResult) -> String {
    match result {
        InlineQueryResult::CachedPhoto(r) => r.caption.clone().unwrap_or_default(),
        InlineQueryResult::CachedVideo(r) => r.caption.clone().unwrap_or_default(),
        InlineQueryResult::CachedMpeg4Gif(r) => r.caption.clone().unwrap_or_default(),
        InlineQueryResult::Photo(r) => r.caption.clone().unwrap_or_default(),
        InlineQueryResult::Video(r) => r.caption.clone().unwrap_or_default(),
        InlineQueryResult::Mpeg4Gif(r) => r.caption.clone().unwrap_or_default(),
        InlineQueryResult::Gif(r) => r.caption.clone().unwrap_or_default(),
        InlineQueryResult::Article(r) => match &r.input_message_content {
            teloxide::types::InputMessageContent::Text(t) => t.message_text.clone(),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

/// The smallest `Message` the send paths accept, for the outcomes that must
/// report one (`send_animation` reads its id, and its media for the cache).
pub(crate) fn mock_message(id: i64) -> Message {
    serde_json::from_value(serde_json::json!({
        "message_id": id,
        "date": 0,
        "chat": { "id": 1, "type": "private" },
    }))
    .expect("a minimal message deserializes")
}

/// Builds a typed document `Message` with `file_id = "doc-fid-<id>"`.
fn mock_document_message(id: i64) -> Message {
    serde_json::from_value(serde_json::json!({
        "message_id": id,
        "date": 0,
        "chat": { "id": 1, "type": "private" },
        "document": {
            "file_id": format!("doc-fid-{id}"),
            "file_unique_id": format!("u-{id}"),
        }
    }))
    .expect("a document message deserializes")
}

/// Builds a typed `Message` matching `item`'s media kind with deterministic
/// `file_id` (`photo-fid-<id>`, `video-fid-<id>`, `anim-fid-<id>`, `doc-fid-<id>`).
fn mock_typed_message_for_media(id: i64, item: &InputMedia) -> Message {
    let payload = match item {
        InputMedia::Photo(_) => serde_json::json!({
            "message_id": id,
            "date": 0,
            "chat": { "id": 1, "type": "private" },
            "photo": [{
                "file_id": format!("photo-fid-{id}"),
                "file_unique_id": format!("u-{id}"),
                "width": 100,
                "height": 100,
            }]
        }),
        InputMedia::Video(_) => serde_json::json!({
            "message_id": id,
            "date": 0,
            "chat": { "id": 1, "type": "private" },
            "video": {
                "file_id": format!("video-fid-{id}"),
                "file_unique_id": format!("u-{id}"),
                "width": 640,
                "height": 360,
                "duration": 5,
                "mime_type": "video/mp4",
            }
        }),
        InputMedia::Animation(_) => serde_json::json!({
            "message_id": id,
            "date": 0,
            "chat": { "id": 1, "type": "private" },
            "animation": {
                "file_id": format!("anim-fid-{id}"),
                "file_unique_id": format!("u-{id}"),
                "width": 320,
                "height": 240,
                "duration": 2,
                "mime_type": "video/mp4",
            }
        }),
        InputMedia::Document(_) => return mock_document_message(id),
        _ => return mock_message(id),
    };
    serde_json::from_value(payload).expect("a typed media message deserializes")
}

impl MockSender {
    /// The message id a successful `send_message` reports.
    pub(crate) const SENT_ID: i64 = 1;

    /// A mock whose scripted outcomes never trigger `*Err` variants.
    pub(crate) fn ok(script: Vec<Outcome>) -> Self {
        Self::scripted(script, crate::ctx::test_support::permanent_error)
    }

    /// A mock expecting no scripted outcomes (useful for fire-and-forget
    /// calls like `answer_inline_query`, `send_chat_action`, or asserting zero
    /// calls).
    pub(crate) fn empty() -> Self {
        Self::ok(Vec::new())
    }

    pub(crate) fn scripted(
        script: Vec<Outcome>,
        error: impl Fn() -> RequestError + Send + Sync + 'static,
    ) -> Self {
        MockSender {
            script: Mutex::new(script),
            cursor: Mutex::new(0),
            calls: Mutex::new(Vec::new()),
            messages: Mutex::new(Vec::new()),
            message_replies: Mutex::new(Vec::new()),
            captions: Mutex::new(Vec::new()),
            group_sizes: Mutex::new(Vec::new()),
            copied_batches: Mutex::new(Vec::new()),
            copied_targets: Mutex::new(Vec::new()),
            group_sends: Mutex::new(Vec::new()),
            group_media: Mutex::new(Vec::new()),
            doc_sends: Mutex::new(Vec::new()),
            doc_files: Mutex::new(Vec::new()),
            next_message_id: Mutex::new(100),
            markups: Mutex::new(Vec::new()),
            answers: Mutex::new(Vec::new()),
            edited_texts: Mutex::new(Vec::new()),
            animation_files: Mutex::new(Vec::new()),
            inline_answers: Mutex::new(Vec::new()),
            inline_captions: Mutex::new(Vec::new()),
            inline_options: Mutex::new(Vec::new()),
            chat_actions: Mutex::new(Vec::new()),
            chat_action_delay: std::time::Duration::ZERO,
            chat_action_fail: false,
            copy_delay: std::time::Duration::ZERO,
            copy_started: None,
            error: Box::new(error),
        }
    }

    pub(crate) fn with_copy_delay(mut self, delay: std::time::Duration) -> Self {
        self.copy_delay = delay;
        self
    }

    pub(crate) fn with_copy_started_notify(
        mut self,
        notify: std::sync::Arc<tokio::sync::Notify>,
    ) -> Self {
        self.copy_started = Some(notify);
        self
    }

    pub(crate) fn with_chat_action_delay(mut self, delay: std::time::Duration) -> Self {
        self.chat_action_delay = delay;
        self
    }

    pub(crate) fn with_chat_action_fail(mut self) -> Self {
        self.chat_action_fail = true;
        self
    }

    pub(crate) fn chat_actions(&self) -> Vec<ChatAction> {
        self.chat_actions.lock().clone()
    }

    /// Method names in call order (e.g. `["send_media_group",
    /// "send_media_group"]` proves the fallback re-sent).
    pub(crate) fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().clone()
    }

    /// Texts of the plain messages sent, in order.
    pub(crate) fn messages(&self) -> Vec<String> {
        self.messages.lock().clone()
    }

    /// The reply target of every plain message sent, in order (`None` = no
    /// reply).
    pub(crate) fn message_replies(&self) -> Vec<Option<i64>> {
        self.message_replies.lock().clone()
    }

    /// Captions passed to `edit_message_caption`, in order.
    pub(crate) fn captions(&self) -> Vec<String> {
        self.captions.lock().clone()
    }

    /// Item counts passed to each `send_media_group` call, in order.
    pub(crate) fn group_sizes(&self) -> Vec<usize> {
        self.group_sizes.lock().clone()
    }

    /// Message ID batches passed to each `copy_messages` call, in order.
    pub(crate) fn copied_batches(&self) -> Vec<Vec<i64>> {
        self.copied_batches.lock().clone()
    }

    /// `(to_chat_id, ForwardOptions)` for each `copy_messages` call.
    pub(crate) fn copied_targets(&self) -> Vec<(i64, ForwardOptions)> {
        self.copied_targets.lock().clone()
    }

    /// `(chat_id, ForwardOptions, spoiler_flags, doc_count)` for each `send_media_group`.
    pub(crate) fn group_sends(&self) -> Vec<GroupSendRecord> {
        self.group_sends.lock().clone()
    }

    /// Serialized `media` strings passed to each `send_media_group` call, in order.
    pub(crate) fn group_media(&self) -> Vec<Vec<String>> {
        self.group_media.lock().clone()
    }

    /// `(chat_id, ForwardOptions)` for each `send_document`.
    #[allow(dead_code)]
    pub(crate) fn doc_sends(&self) -> Vec<(i64, ForwardOptions)> {
        self.doc_sends.lock().clone()
    }

    /// Serialized `InputFile` strings passed to each `send_document` call, in order.
    #[allow(dead_code)]
    pub(crate) fn doc_files(&self) -> Vec<String> {
        self.doc_files.lock().clone()
    }

    fn alloc_message_id(&self) -> i64 {
        let mut next = self.next_message_id.lock();
        let id = *next;
        *next += 1;
        id
    }

    /// Inline keyboards passed to `send_message` and `edit_message_text`.
    pub(crate) fn markups(&self) -> Vec<Option<InlineKeyboardMarkup>> {
        self.markups.lock().clone()
    }

    /// Toast texts of the answered callback queries, in order.
    pub(crate) fn answers(&self) -> Vec<Option<String>> {
        self.answers.lock().clone()
    }

    /// `(chat, message, text)` of every `edit_message_text`, in order.
    pub(crate) fn edited_texts(&self) -> Vec<(i64, i64, String)> {
        self.edited_texts.lock().clone()
    }

    /// What every `send_animation` handed Telegram, in order.
    pub(crate) fn animation_files(&self) -> Vec<String> {
        self.animation_files.lock().clone()
    }

    /// What every `answer_inline_query` answered with, in call order.
    pub(crate) fn inline_answers(&self) -> Vec<Vec<String>> {
        self.inline_answers.lock().clone()
    }

    /// Rendered captions / article message texts of each `answer_inline_query`,
    /// in call order.
    pub(crate) fn inline_captions(&self) -> Vec<Vec<String>> {
        self.inline_captions.lock().clone()
    }

    /// `InlineAnswerOptions` passed to every `answer_inline_query`, in call order.
    pub(crate) fn inline_options(&self) -> Vec<InlineAnswerOptions> {
        self.inline_options.lock().clone()
    }

    /// `cache_time` passed to every `answer_inline_query`, in call order.
    pub(crate) fn inline_cache_times(&self) -> Vec<u32> {
        self.inline_options
            .lock()
            .iter()
            .map(|o| o.cache_time)
            .collect()
    }

    fn next(&self, kind: &'static str) -> Outcome {
        self.calls.lock().push(kind);
        let script = self.script.lock();
        let mut cursor = self.cursor.lock();
        if script.is_empty() {
            panic!("mock script exhausted: {kind}");
        }
        let idx = (*cursor).min(script.len() - 1);
        *cursor = idx + 1;
        script[idx].clone()
    }

    fn error(&self) -> RequestError {
        (self.error)()
    }
}

impl MediaSender for MockSender {
    fn send_media_group(
        &self,
        chat_id: ChatId,
        _reply_to: Option<MessageId>,
        opts: ForwardOptions,
        items: Vec<InputMedia>,
    ) -> BoxFuture<'_, Result<Vec<Message>, RequestError>> {
        Box::pin(async move {
            self.group_sizes.lock().push(items.len());
            let mut spoilers = Vec::new();
            let mut docs = 0usize;
            for item in &items {
                match item {
                    InputMedia::Photo(photo) => spoilers.push(photo.has_spoiler),
                    InputMedia::Video(video) => spoilers.push(video.has_spoiler),
                    InputMedia::Animation(animation) => spoilers.push(animation.has_spoiler),
                    InputMedia::Document(_) => docs += 1,
                    _ => {}
                }
            }
            self.group_sends
                .lock()
                .push((chat_id.0, opts, spoilers, docs));
            self.group_media.lock().push(
                items
                    .iter()
                    .map(|item| {
                        serde_json::to_value(item)
                            .ok()
                            .and_then(|v| v["media"].as_str().map(str::to_string))
                            .unwrap_or_default()
                    })
                    .collect(),
            );
            // Record the captions exactly as Telegram receives them (only
            // the first item of a group carries one, or the last document), so
            // tests can assert what a recipient sees.
            self.captions
                .lock()
                .extend(items.iter().filter_map(|item| match item {
                    InputMedia::Photo(photo) => photo.caption.clone(),
                    InputMedia::Video(video) => video.caption.clone(),
                    InputMedia::Animation(animation) => animation.caption.clone(),
                    InputMedia::Document(doc) => doc.caption.clone(),
                    _ => None,
                }));
            match self.next("send_media_group") {
                Outcome::GroupOk => Ok(Vec::new()),
                Outcome::GroupOkTyped => Ok(items
                    .iter()
                    .map(|item| mock_typed_message_for_media(self.alloc_message_id(), item))
                    .collect()),
                Outcome::GroupErr => Err(self.error()),
                other => panic!("unexpected outcome {other:?} for send_media_group"),
            }
        })
    }

    fn send_animation<'a>(
        &'a self,
        _chat_id: ChatId,
        _reply_to: Option<MessageId>,
        _opts: ForwardOptions,
        caption: &'a str,
        _spoiler: bool,
        file: InputFile,
    ) -> BoxFuture<'a, Result<Message, RequestError>> {
        // Record what Telegram was handed: a URL or a file id serializes as
        // that string, an upload as `attach://<id>`. Enough to tell a cached
        // send (which must not re-upload) from a fresh one.
        if !caption.is_empty() {
            self.captions.lock().push(caption.to_string());
        }
        self.animation_files.lock().push(
            serde_json::to_value(&file)
                .ok()
                .and_then(|value| value.as_str().map(str::to_string))
                .unwrap_or_default(),
        );
        Box::pin(async move {
            match self.next("send_animation") {
                Outcome::AnimationOk => Ok(mock_message(MockSender::SENT_ID)),
                Outcome::AnimationErr => Err(self.error()),
                other => panic!("unexpected outcome {other:?} for send_animation"),
            }
        })
    }

    fn send_document<'a>(
        &'a self,
        chat_id: ChatId,
        _reply_to: Option<MessageId>,
        opts: ForwardOptions,
        caption: Option<&'a str>,
        file: InputFile,
    ) -> BoxFuture<'a, Result<Message, RequestError>> {
        self.doc_files.lock().push(
            serde_json::to_value(&file)
                .ok()
                .and_then(|value| value.as_str().map(str::to_string))
                .unwrap_or_default(),
        );
        Box::pin(async move {
            self.doc_sends.lock().push((chat_id.0, opts));
            if let Some(caption) = caption {
                self.captions.lock().push(caption.to_string());
            }
            match self.next("send_document") {
                Outcome::DocumentOk => Ok(mock_message(MockSender::SENT_ID)),
                Outcome::DocumentOkTyped => Ok(mock_document_message(self.alloc_message_id())),
                Outcome::DocumentErr => Err(self.error()),
                other => panic!("unexpected outcome {other:?} for send_document"),
            }
        })
    }

    fn copy_messages(
        &self,
        to: ChatId,
        _from: ChatId,
        ids: Vec<MessageId>,
        opts: ForwardOptions,
    ) -> BoxFuture<'_, Result<Vec<MessageId>, RequestError>> {
        Box::pin(async move {
            self.copied_batches
                .lock()
                .push(ids.iter().map(|id| id.0 as i64).collect());
            self.copied_targets.lock().push((to.0, opts));
            if let Some(notify) = &self.copy_started {
                notify.notify_one();
            }
            if !self.copy_delay.is_zero() {
                tokio::time::sleep(self.copy_delay).await;
            }
            match self.next("copy_messages") {
                Outcome::CopyOk => Ok(vec![MessageId(1)]),
                Outcome::CopyErr => Err(self.error()),
                other => panic!("unexpected outcome {other:?} for copy_messages"),
            }
        })
    }

    fn send_message(
        &self,
        _chat_id: ChatId,
        text: String,
        reply_to: Option<MessageId>,
        reply_markup: Option<InlineKeyboardMarkup>,
    ) -> BoxFuture<'_, Result<i64, RequestError>> {
        Box::pin(async move {
            self.messages.lock().push(text);
            self.message_replies
                .lock()
                .push(reply_to.map(|id| id.0 as i64));
            self.markups.lock().push(reply_markup);
            match self.next("send_message") {
                Outcome::MessageOk => Ok(MockSender::SENT_ID),
                Outcome::MessageErr => Err(self.error()),
                other => panic!("unexpected outcome {other:?} for send_message"),
            }
        })
    }

    fn send_html_message(
        &self,
        _chat_id: ChatId,
        text: String,
        _reply_to: Option<MessageId>,
    ) -> BoxFuture<'_, Result<i64, RequestError>> {
        Box::pin(async move {
            self.messages.lock().push(text);
            match self.next("send_html_message") {
                Outcome::MessageOk => Ok(MockSender::SENT_ID),
                Outcome::MessageErr => Err(self.error()),
                other => panic!("unexpected outcome {other:?} for send_html_message"),
            }
        })
    }

    fn answer_inline_query(
        &self,
        _id: InlineQueryId,
        results: Vec<InlineQueryResult>,
        opts: InlineAnswerOptions,
    ) -> BoxFuture<'_, Result<(), RequestError>> {
        // Records what the answer was made of and its options, so a test can
        // tell a cached (file-id) result from a URL/article one and verify
        // empty answers are never cached for 300s. Always succeeds: the
        // debounce's release path is covered by `DebounceStates` directly.
        let expected_cache_time = if results.is_empty() { 0 } else { 300 };
        assert_eq!(
            opts.cache_time, expected_cache_time,
            "empty inline answers must use cache_time=0; non-empty must use 300"
        );
        self.calls.lock().push("answer_inline_query");
        self.inline_answers
            .lock()
            .push(results.iter().map(inline_result_tag).collect());
        self.inline_captions
            .lock()
            .push(results.iter().map(inline_result_caption).collect());
        self.inline_options.lock().push(opts);
        Box::pin(async move { Ok(()) })
    }

    fn answer_callback_query(
        &self,
        _id: CallbackQueryId,
        text: Option<String>,
    ) -> BoxFuture<'_, Result<(), RequestError>> {
        // Always succeeds: the toast is cosmetic, so the script stays
        // focused on the outcomes a test cares about.
        Box::pin(async move {
            self.calls.lock().push("answer_callback_query");
            self.answers.lock().push(text);
            Ok(())
        })
    }

    fn edit_message_text(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
        text: String,
        reply_markup: Option<InlineKeyboardMarkup>,
    ) -> BoxFuture<'_, Result<(), RequestError>> {
        // Always succeeds: used by the expiry sweep and live edit-card refreshes.
        Box::pin(async move {
            self.calls.lock().push("edit_message_text");
            self.edited_texts
                .lock()
                .push((chat_id.0, message_id.0 as i64, text));
            self.markups.lock().push(reply_markup);
            Ok(())
        })
    }

    fn edit_message_caption(
        &self,
        _chat_id: ChatId,
        _message_id: MessageId,
        caption: String,
    ) -> BoxFuture<'_, Result<(), RequestError>> {
        Box::pin(async move {
            self.captions.lock().push(caption);
            match self.next("edit_message_caption") {
                Outcome::EditOk => Ok(()),
                Outcome::EditErr => Err(self.error()),
                other => panic!("unexpected outcome {other:?} for edit_message_caption"),
            }
        })
    }

    fn delete_message(
        &self,
        _chat_id: ChatId,
        _message_id: MessageId,
    ) -> BoxFuture<'_, Result<(), RequestError>> {
        // Deletion is fire-and-forget in every caller; always succeeds.
        Box::pin(async move {
            self.calls.lock().push("delete_message");
            Ok(())
        })
    }

    fn send_chat_action(
        &self,
        _chat_id: ChatId,
        action: ChatAction,
    ) -> BoxFuture<'_, Result<(), RequestError>> {
        Box::pin(async move {
            self.calls.lock().push("send_chat_action");
            self.chat_actions.lock().push(action);
            if !self.chat_action_delay.is_zero() {
                tokio::time::sleep(self.chat_action_delay).await;
            }
            if self.chat_action_fail {
                Err(self.error())
            } else {
                Ok(())
            }
        })
    }

    fn is_chat_admin(
        &self,
        _chat_id: ChatId,
        _user_id: UserId,
    ) -> BoxFuture<'_, Result<bool, RequestError>> {
        Box::pin(async move {
            match self.next("is_chat_admin") {
                Outcome::ChatAdmin(is_admin) => Ok(is_admin),
                Outcome::ChatAdminErr => Err(self.error()),
                other => panic!("unexpected outcome {other:?} for is_chat_admin"),
            }
        })
    }

    fn validate_forward_channel(
        &self,
        _channel: Recipient,
        _require_forum: bool,
        _sender_id: UserId,
    ) -> BoxFuture<'_, Result<ChannelValidation, RequestError>> {
        Box::pin(async move {
            match self.next("validate_forward_channel") {
                Outcome::ChannelCheck(result) => Ok(result),
                Outcome::ChannelCheckErr => Err(self.error()),
                other => panic!("unexpected outcome {other:?} for validate_forward_channel"),
            }
        })
    }
}
