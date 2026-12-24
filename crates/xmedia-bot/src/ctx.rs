//! Runtime context: the collaborators a handler needs, injected as one struct
//! so tests can substitute a scripted sender and tempdir-backed stores.
//!
//! The production context is assembled from the process-wide statics
//! ([`AppContext::from_statics`]); the spawned worker closures hold
//! [`CONTEXT`], which is `'static` for that reason.

use crate::config::Config;
use crate::db::DbPool;
use crate::handlers::{
    CHAT_STORE, CONFIG, DB, INLINE_CACHE_TOKENS, INLINE_DEBOUNCE, InlineCacheTokens,
    InlineDebounce, KEEP_ALIVE, LINK_CACHE, RATE_LIMITERS, SINGLEFLIGHT, SingleFlight, TASK_QUEUE,
    TELEMETRY, URL_WORKERS, UrlWorkerPool,
};
use crate::link_cache::LinkCache;
use crate::media_sender::MediaSender;
use crate::queue::PersistentTaskQueue;
use crate::rate_limit::RateLimiters;
use crate::send::{BOT, KeepAliveRegistry};
use crate::state::ChatStore;
use crate::telemetry::Telemetry;
use std::sync::LazyLock;

pub struct AppContext<'a> {
    pub sender: &'a dyn MediaSender,
    pub db: &'a DbPool,
    pub chat_store: &'a ChatStore,
    pub task_queue: &'a PersistentTaskQueue,
    pub link_cache: &'a LinkCache,
    pub config: &'a Config,
    pub telemetry: &'a Telemetry,
    pub rate_limiters: &'a RateLimiters,
    pub inline_debounce: &'a InlineDebounce,
    pub inline_cache_tokens: &'a InlineCacheTokens,
    pub singleflight: &'a SingleFlight,
    pub keep_alive: &'a KeepAliveRegistry,
    pub url_workers: &'a UrlWorkerPool,
}

impl<'a> AppContext<'a> {
    /// The stores and runtime services are the process-wide statics; `sender`
    /// is whatever the caller was handed (the dispatcher's `Bot` clone for
    /// update handlers, the shared queue `Bot` for the worker loops). Update
    /// handlers build their own context from the `Bot` they received so the
    /// same code path works with an injected mock in tests.
    pub fn from_statics(sender: &'a dyn MediaSender) -> AppContext<'a> {
        AppContext {
            sender,
            db: &DB,
            chat_store: &CHAT_STORE,
            task_queue: &TASK_QUEUE,
            link_cache: &LINK_CACHE,
            config: &CONFIG,
            telemetry: &TELEMETRY,
            rate_limiters: &RATE_LIMITERS,
            inline_debounce: &INLINE_DEBOUNCE,
            inline_cache_tokens: &INLINE_CACHE_TOKENS,
            singleflight: &SINGLEFLIGHT,
            keep_alive: &KEEP_ALIVE,
            url_workers: &URL_WORKERS,
        }
    }

    /// Broadcasts a plain text notification to every configured admin id.
    pub async fn notify_admins(&self, text: &str) {
        for &admin_id in &self.config.admin_ids {
            if let Err(err) = self
                .sender
                .send_message(
                    teloxide::types::ChatId(admin_id),
                    text.to_string(),
                    None,
                    None,
                )
                .await
            {
                log::warn!("failed to send admin notice to {admin_id}: {err}");
            }
        }
    }
}

/// The URL/queue workers' context: `'static` because `tokio::spawn`ed closures
/// and the queue's handler type require it.
pub static CONTEXT: LazyLock<AppContext<'static>> =
    LazyLock::new(|| AppContext::from_statics(&*BOT));

/// Test support: a tempdir-backed set of stores plus the context borrowing
/// them, so a handler test needs one line of setup.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::link_cache::{CachedMedia, CachedMediaKind, CachedPost};
    use crate::send::{MediaItemPayload, MediaRef};
    use crate::state::EditMessage;
    use std::sync::Arc;
    use teloxide::{ApiError, RequestError};

    /// The edit-before-forward prompt's message id, and the message the prompt
    /// refers to (the one whose caption a reply swaps).
    pub(crate) const PROMPT_ID: i64 = 7;
    pub(crate) const FORWARDED_ID: i64 = 9;

    /// Composable builder for minimal `teloxide::types::Message` test fixtures.
    pub(crate) struct MessageBuilder {
        value: serde_json::Value,
    }

    impl MessageBuilder {
        fn new(chat: serde_json::Value, text: &str) -> Self {
            Self {
                value: serde_json::json!({
                    "message_id": 2,
                    "date": 0,
                    "chat": chat,
                    "text": text,
                }),
            }
        }

        pub(crate) fn private(chat_id: i64, text: &str) -> Self {
            Self::new(
                serde_json::json!({ "id": chat_id, "type": "private" }),
                text,
            )
        }

        pub(crate) fn group(chat_id: i64, text: &str) -> Self {
            Self::new(
                serde_json::json!({ "id": chat_id, "type": "group", "title": "g" }),
                text,
            )
        }

        pub(crate) fn supergroup(chat_id: i64, text: &str) -> Self {
            Self::new(
                serde_json::json!({ "id": chat_id, "type": "supergroup", "title": "g" }),
                text,
            )
        }

        pub(crate) fn channel(chat_id: i64, text: &str) -> Self {
            Self::new(
                serde_json::json!({ "id": chat_id, "type": "channel", "title": "c" }),
                text,
            )
        }

        pub(crate) fn id(mut self, message_id: i64) -> Self {
            self.value["message_id"] = serde_json::json!(message_id);
            self
        }

        pub(crate) fn user(mut self, user_id: i64) -> Self {
            self.value["from"] =
                serde_json::json!({ "id": user_id, "is_bot": false, "first_name": "u" });
            self
        }

        pub(crate) fn user_lang(mut self, user_id: i64, lang: &str) -> Self {
            self.value["from"] = serde_json::json!({
                "id": user_id,
                "is_bot": false,
                "first_name": "u",
                "language_code": lang,
            });
            self
        }

        pub(crate) fn reply_to(mut self, message_id: i64, text: &str) -> Self {
            let chat = self.value["chat"].clone();
            self.value["reply_to_message"] = serde_json::json!({
                "message_id": message_id,
                "date": 0,
                "chat": chat,
                "text": text,
            });
            self
        }

        pub(crate) fn url_entity(mut self, offset: usize, length: usize) -> Self {
            let entity = serde_json::json!({
                "type": "url",
                "offset": offset,
                "length": length,
            });
            match self
                .value
                .get_mut("entities")
                .and_then(|v| v.as_array_mut())
            {
                Some(arr) => arr.push(entity),
                None => self.value["entities"] = serde_json::json!([entity]),
            }
            self
        }

        pub(crate) fn build(self) -> teloxide::types::Message {
            serde_json::from_value(self.value).expect("minimal test message deserializes")
        }
    }

    /// A private message in chat 1 from `user_id`, as the dispatcher hands it over.
    pub(crate) fn message_from(user_id: i64, text: &str) -> teloxide::types::Message {
        MessageBuilder::private(1, text).user(user_id).build()
    }

    /// A supergroup message in `chat_id` optionally attributed to `user_id`.
    pub(crate) fn group_message(
        chat_id: i64,
        user_id: Option<i64>,
        text: &str,
    ) -> teloxide::types::Message {
        let mut builder = MessageBuilder::supergroup(chat_id, text);
        if let Some(uid) = user_id {
            builder = builder.user(uid);
        }
        builder.build()
    }

    /// A minimal `InlineQuery` from user 5 with `query`.
    pub(crate) fn inline_query(query: &str) -> teloxide::types::InlineQuery {
        serde_json::from_value(serde_json::json!({
            "id": "42",
            "from": { "id": 5, "is_bot": false, "first_name": "u" },
            "query": query,
            "offset": "",
        }))
        .expect("minimal test inline query deserializes")
    }

    /// A Telegram API error, for the tests that script a failure.
    pub(crate) fn api_error(message: &str) -> RequestError {
        RequestError::Api(ApiError::Unknown(message.to_string()))
    }

    /// The API error a caption edit that changes nothing answers with — what
    /// the mocks script for a permanent send failure. A `fn` pointer, so it can
    /// be handed to `MockSender::scripted` as-is.
    pub(crate) fn permanent_error() -> RequestError {
        api_error("Bad Request: message is not modified")
    }

    /// One photo payload item: `media` in the two flags the tests vary (no
    /// smaller variant, since that is the field most tests leave alone —
    /// `send`'s own tests build that case directly).
    pub(crate) fn photo_item(media: &str, has_spoiler: bool, file_id: bool) -> MediaItemPayload {
        MediaItemPayload::Photo {
            media: if file_id {
                MediaRef::FileId(media.to_string())
            } else {
                MediaRef::Source(media.to_string())
            },
            has_spoiler,
            fallback_url: None,
        }
    }

    /// The cached post every test that touches the link cache starts from: one
    /// photo with a Telegram file id at the canonical URL (key `twitter:1`).
    /// Tests that need another field mutate the returned value.
    pub(crate) fn cached_photo() -> CachedPost {
        CachedPost {
            url: "https://x.com/u/status/1".into(),
            caption: "cap".into(),
            title: "t".into(),
            content: "c".into(),
            author: "a".into(),
            author_url: "au".into(),
            tags: String::new(),
            sensitive: false,
            media: vec![CachedMedia::new(
                CachedMediaKind::Photo,
                "AgAC-file-id",
                "https://pbs.twimg.com/media/photo.jpg",
            )],
            alias_keys: Vec::new(),
            pre_escaped: false,
        }
    }

    /// Seeds the live prompt a post-send leaves behind in chat 1: the chat's
    /// template, a bound forward channel (the prompt's "forward" button
    /// branches on it) and the record for [`PROMPT_ID`] pointing at
    /// [`FORWARDED_ID`]. `template` is the record's template — what a reply
    /// swaps the caption through, `""` for none — and `created_at` backdates
    /// the record for the expiry cases.
    pub(crate) async fn seed_prompt(ctx: &AppContext<'_>, template: &str, created_at: i64) {
        ctx.chat_store
            .update_with_edits(1, |data, edits| {
                data.forward_channel_id = Some(2);
                data.edit_before_forward = true;
                data.template
                    .insert("tpl".to_string(), "<b>[]</b>".to_string());
                edits.insert(
                    PROMPT_ID,
                    EditMessage {
                        url: "https://x.com/u/status/1".into(),
                        chat_id: 1,
                        forward_message_ids: vec![FORWARDED_ID],
                        template: template.to_string(),
                        created_at,
                        locale: None,
                        ..EditMessage::default()
                    },
                );
            })
            .await
            .expect("seed prompt state");
    }

    pub(crate) struct TestStores {
        _dir: tempfile::TempDir,
        pool: Arc<crate::db::DbPool>,
        chat_store: ChatStore,
        task_queue: PersistentTaskQueue,
        link_cache: LinkCache,
        config: Config,
        telemetry: Telemetry,
        rate_limiters: RateLimiters,
        inline_debounce: InlineDebounce,
        inline_cache_tokens: InlineCacheTokens,
        singleflight: SingleFlight,
        keep_alive: KeepAliveRegistry,
        url_workers: UrlWorkerPool,
    }

    impl TestStores {
        pub(crate) fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let pool = crate::db::open_store(dir.path().join("ctx.db").to_str().unwrap()).unwrap();
            TestStores {
                _dir: dir,
                chat_store: ChatStore::new(Arc::clone(&pool)),
                task_queue: PersistentTaskQueue::new(Arc::clone(&pool)),
                link_cache: LinkCache::new(Arc::clone(&pool)),
                config: Config::default(),
                telemetry: Telemetry::new(),
                rate_limiters: RateLimiters::new(),
                inline_debounce: InlineDebounce::new(),
                inline_cache_tokens: InlineCacheTokens::new(),
                singleflight: SingleFlight::new(),
                keep_alive: KeepAliveRegistry::new(),
                url_workers: UrlWorkerPool::new(),
                pool,
            }
        }

        pub(crate) fn ctx<'a>(&'a self, sender: &'a dyn MediaSender) -> AppContext<'a> {
            AppContext {
                sender,
                db: &self.pool,
                chat_store: &self.chat_store,
                task_queue: &self.task_queue,
                link_cache: &self.link_cache,
                config: &self.config,
                telemetry: &self.telemetry,
                rate_limiters: &self.rate_limiters,
                inline_debounce: &self.inline_debounce,
                inline_cache_tokens: &self.inline_cache_tokens,
                singleflight: &self.singleflight,
                keep_alive: &self.keep_alive,
                url_workers: &self.url_workers,
            }
        }

        pub(crate) fn chat_store(&self) -> &ChatStore {
            &self.chat_store
        }

        /// The parsed config, mutable so a test can pin a knob (e.g. the
        /// caption-quote threshold) instead of depending on the environment.
        pub(crate) fn config_mut(&mut self) -> &mut Config {
            &mut self.config
        }

        pub(crate) fn link_cache(&self) -> &LinkCache {
            &self.link_cache
        }

        pub(crate) fn task_queue(&self) -> &PersistentTaskQueue {
            &self.task_queue
        }

        /// Path to the shared test database, for tests that need to corrupt or
        /// inspect schema through a separate connection.
        pub(crate) fn db_path(&self) -> &str {
            self.pool.path()
        }

        /// Rows persisted in the task queue: what "queued for retry" looks like
        /// from the outside.
        pub(crate) async fn queued_tasks(&self) -> i64 {
            let pool = Arc::clone(&self.pool);
            pool.with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM tasks", [], |row| row.get(0))
            })
            .await
            .unwrap()
        }

        /// The single queued task payload, for asserting what was rescheduled.
        pub(crate) async fn queued_payload(&self) -> serde_json::Value {
            let pool = Arc::clone(&self.pool);
            let payload: String = pool
                .with_conn(|conn| {
                    conn.query_row("SELECT payload FROM tasks LIMIT 1", [], |row| row.get(0))
                })
                .await
                .unwrap();
            serde_json::from_str(&payload).unwrap()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::TestStores;
    use crate::media_sender::test_support::{MockSender, Outcome};

    #[tokio::test]
    async fn notify_admins_broadcasts_to_every_configured_admin() {
        let mut stores = TestStores::new();
        stores.config_mut().admin_ids = vec![1001, 1002];
        let sender = MockSender::ok(vec![Outcome::MessageOk, Outcome::MessageOk]);
        let ctx = stores.ctx(&sender);

        ctx.notify_admins("alert message").await;

        assert_eq!(sender.messages(), vec!["alert message", "alert message"]);
    }
}
