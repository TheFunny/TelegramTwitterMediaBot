//! Per-chat durable settings (`chat_state`) and ephemeral edit-before-forward
//! prompt records (`edit_messages`), both persisted in `data/task_queue.db`
//! and coordinated behind per-chat async locks.

use crate::db::unix_now;
use crate::i18n::Locale;
use crate::link_cache::CachedMediaKind;
use parking_lot::Mutex;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// Default alias assigned when a chat configures a single unnamed forward
/// target or migrates from legacy `forward_channel_id`.
pub const DEFAULT_TARGET_NAME: &str = "default";

/// How lossless original image files are delivered when forwarding.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OriginalFileMode {
    /// Send standard compressed media previews only (default).
    #[default]
    Off,
    /// Send standard previews followed by lossless original files as documents.
    Attach,
    /// Send lossless original files as documents in place of photo previews.
    Replace,
}

impl OriginalFileMode {
    /// Cycles through the three edit-card states: Off → Attach → Replace → Off.
    pub const fn next(self) -> Self {
        match self {
            Self::Off => Self::Attach,
            Self::Attach => Self::Replace,
            Self::Replace => Self::Off,
        }
    }

    pub fn parse_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "false" | "0" => Some(Self::Off),
            "attach" | "both" => Some(Self::Attach),
            "replace" | "only" | "document" | "doc" => Some(Self::Replace),
            _ => None,
        }
    }
}

/// A named forwarding destination: either a Telegram channel or a supergroup
/// Forum Topic (`thread_id`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ForwardTarget {
    pub chat_id: i64,
    /// Supergroup forum topic id (`None` for channels or the General topic).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<i32>,
    /// Cached display title of the channel/group for UI rendering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl ForwardTarget {
    /// Human-readable label: cached title if present, otherwise numeric chat
    /// id, with `#<thread_id>` appended for non-General forum topics.
    pub fn display_label(&self) -> String {
        let base = self
            .title
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.chat_id.to_string());
        match self.thread_id {
            Some(tid) => format!("{base} #{tid}"),
            None => base,
        }
    }
}

/// Auto-routing rules mapping posts to named [`ForwardTarget`]s.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct ForwardRouting {
    /// Fallback target alias when no specific rule matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_target: Option<String>,
    /// Target alias for posts marked sensitive / NSFW.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nsfw_target: Option<String>,
    /// Per-site target alias overrides (`site_id` -> target alias).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub site_targets: HashMap<String, String>,
}

/// Which routing rule selected a forward target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouteMatch {
    Nsfw,
    Site(String),
    Default,
}

impl RouteMatch {
    pub fn code(&self) -> String {
        match self {
            Self::Nsfw => "nsfw".to_string(),
            Self::Site(site) => format!("site:{site}"),
            Self::Default => "default".to_string(),
        }
    }
}

/// Durable per-chat configuration persisted in `chat_state.payload`.
/// Ephemeral edit-before-forward prompts live separately in `edit_messages`
/// and are managed through dedicated [`ChatStore`] methods so ordinary
/// settings reads/writes never clone or diff prompt maps.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct ChatData {
    /// Legacy single forward channel id; kept in sync with the default target's
    /// `chat_id` for seamless backward compatibility with older rows and tests.
    #[serde(default)]
    pub forward_channel_id: Option<i64>,
    /// Named forward targets (channels and supergroup forum topics).
    #[serde(default)]
    pub forward_targets: HashMap<String, ForwardTarget>,
    /// Routing rules selecting a named target by sensitivity, site, or default.
    #[serde(default)]
    pub routing: ForwardRouting,
    pub edit_before_forward: bool,
    /// Chat-wide default for silent forwarding (`disable_notification`).
    #[serde(default)]
    pub silent_forward: bool,
    /// Chat-wide default for lossless original file forwarding.
    #[serde(default)]
    pub original_file_mode: OriginalFileMode,
    /// Optional cap on how many pages/items are sent per multi-media post
    /// (`None` = unlimited; explicit `#p...` selectors override this cap).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_pages: Option<u16>,
    /// name -> HTML template containing "[]"
    pub template: HashMap<String, String>,
    /// site name (twitter/bsky/misskey/pixiv/bilibili) -> user-supplied caption format
    /// with {url} {author} {author_url} {title} {content} {tags} placeholders.
    pub message_format: HashMap<String, String>,
    /// Explicit chat language override set via `/language`; `None` auto-detects
    /// from the sender's Telegram `language_code` and falls back to
    /// `DEFAULT_LANGUAGE`.
    #[serde(default)]
    pub language: Option<Locale>,
}

impl ChatData {
    /// The chat's caption format for `site`, empty when it has none — the
    /// built-in caption then applies (`caption_from_fields`).
    pub fn format_for(&self, site: &str) -> String {
        self.message_format.get(site).cloned().unwrap_or_default()
    }

    /// True when at least one forwarding target is configured (including legacy
    /// `forward_channel_id`).
    pub fn has_forward_targets(&self) -> bool {
        !self.forward_targets.is_empty() || self.forward_channel_id.is_some()
    }

    /// Migrates a legacy `forward_channel_id` into `forward_targets["default"]`
    /// before performing target/routing mutations.
    pub fn normalize_legacy_forward(&mut self) {
        if self.forward_targets.is_empty()
            && let Some(channel_id) = self.forward_channel_id
        {
            self.forward_targets.insert(
                DEFAULT_TARGET_NAME.to_string(),
                ForwardTarget {
                    chat_id: channel_id,
                    thread_id: None,
                    title: None,
                },
            );
            if self.routing.default_target.is_none() {
                self.routing.default_target = Some(DEFAULT_TARGET_NAME.to_string());
            }
        }
        self.sync_legacy_forward_id();
    }

    fn sync_legacy_forward_id(&mut self) {
        self.forward_channel_id = self
            .default_target_name()
            .and_then(|name| self.forward_targets.get(&name))
            .map(|t| t.chat_id);
    }

    /// All configured forward targets, sorted alphabetically by alias,
    /// transparently including a legacy `forward_channel_id` as `"default"`.
    pub fn resolved_targets(&self) -> Vec<(String, ForwardTarget)> {
        if self.forward_targets.is_empty() {
            return match self.forward_channel_id {
                Some(chat_id) => vec![(
                    DEFAULT_TARGET_NAME.to_string(),
                    ForwardTarget {
                        chat_id,
                        thread_id: None,
                        title: None,
                    },
                )],
                None => Vec::new(),
            };
        }
        let mut entries: Vec<(String, ForwardTarget)> = self
            .forward_targets
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        entries.sort_by(|(a, _), (b, _)| a.cmp(b));
        entries
    }

    /// Looks up a target by alias, including the legacy `"default"` fallback.
    pub fn get_target(&self, name: &str) -> Option<ForwardTarget> {
        if let Some(target) = self.forward_targets.get(name) {
            return Some(target.clone());
        }
        if self.forward_targets.is_empty() && name == DEFAULT_TARGET_NAME {
            return self.forward_channel_id.map(|chat_id| ForwardTarget {
                chat_id,
                thread_id: None,
                title: None,
            });
        }
        None
    }

    /// Effective default target alias: `routing.default_target` if valid, else
    /// `"default"` if present, else the first target alphabetically.
    pub fn default_target_name(&self) -> Option<String> {
        if self.forward_targets.is_empty() {
            return self
                .forward_channel_id
                .map(|_| DEFAULT_TARGET_NAME.to_string());
        }
        if let Some(name) = &self.routing.default_target
            && self.forward_targets.contains_key(name)
        {
            return Some(name.clone());
        }
        if self.forward_targets.contains_key(DEFAULT_TARGET_NAME) {
            return Some(DEFAULT_TARGET_NAME.to_string());
        }
        self.forward_targets.keys().min().cloned()
    }

    /// Resolves the forwarding target for a post according to routing priority:
    /// `nsfw_target` (when `sensitive`) > `site_targets[site_id]` > `default_target`.
    pub fn resolve_route(
        &self,
        site_id: &str,
        sensitive: bool,
    ) -> Option<(String, ForwardTarget, RouteMatch)> {
        if sensitive
            && let Some(name) = &self.routing.nsfw_target
            && let Some(target) = self.get_target(name)
        {
            return Some((name.clone(), target, RouteMatch::Nsfw));
        }
        if !site_id.is_empty()
            && let Some(name) = self.routing.site_targets.get(site_id)
            && let Some(target) = self.get_target(name)
        {
            return Some((name.clone(), target, RouteMatch::Site(site_id.to_string())));
        }
        let name = self.default_target_name()?;
        let target = self.get_target(&name)?;
        Some((name, target, RouteMatch::Default))
    }

    /// Inserts or updates a named forward target. Sets it as default if no
    /// valid default exists yet.
    pub fn upsert_target(&mut self, name: String, target: ForwardTarget) {
        self.normalize_legacy_forward();
        self.forward_targets.insert(name.clone(), target);
        let default_missing = self
            .routing
            .default_target
            .as_ref()
            .is_none_or(|d| !self.forward_targets.contains_key(d));
        if default_missing {
            self.routing.default_target = Some(name);
        }
        self.sync_legacy_forward_id();
    }

    /// Removes one named forward target and cleans up any routing rules
    /// referencing it. Returns true if the target existed.
    pub fn remove_target(&mut self, name: &str) -> bool {
        self.normalize_legacy_forward();
        if self.forward_targets.remove(name).is_none() {
            return false;
        }
        if self.forward_targets.is_empty() {
            self.forward_channel_id = None;
            self.edit_before_forward = false;
        }
        if self.routing.default_target.as_deref() == Some(name) {
            self.routing.default_target = self.default_target_name();
        }
        if self.routing.nsfw_target.as_deref() == Some(name) {
            self.routing.nsfw_target = None;
        }
        self.routing.site_targets.retain(|_, target| target != name);
        self.sync_legacy_forward_id();
        true
    }

    /// Removes all forward targets and routing rules, disabling
    /// `edit_before_forward`.
    pub fn clear_all_targets(&mut self) {
        self.forward_targets.clear();
        self.routing = ForwardRouting::default();
        self.forward_channel_id = None;
        self.edit_before_forward = false;
    }

    fn serialize(&self) -> String {
        serde_json::to_string(self).expect("chat state serializes")
    }
}

/// Snapshot of a single media message delivered to the private chat, stored on
/// [`EditMessage`] so spoiler-override forwarding can re-send by Telegram
/// `file_id` and original-file forwarding can stream source originals.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SentMediaItem {
    pub message_id: i64,
    pub kind: CachedMediaKind,
    pub file_id: String,
    #[serde(default)]
    pub source_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_url: Option<String>,
    /// True when this item was sent via `sendDocument` (e.g. >20:1 tall photo),
    /// which Telegram does not support `has_spoiler` on.
    #[serde(default)]
    pub is_document: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct EditMessage {
    pub url: String,
    pub chat_id: i64,
    pub forward_message_ids: Vec<i64>,
    pub template: String,
    /// Unix seconds at registration; expiry = created_at + ttl.
    pub created_at: i64,
    /// Locale active when the prompt was created, used by the periodic sweep
    /// when rewriting the expired prompt text.
    #[serde(default)]
    pub locale: Option<Locale>,
    /// Site identifier (`twitter` / `pixiv` / …) for route display.
    #[serde(default)]
    pub site_id: String,
    /// Currently selected named forward target alias on the edit card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_name: Option<String>,
    /// Auto-routing match code (`"default"` / `"nsfw"` / `"site:pixiv"`),
    /// cleared once the user manually switches targets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_reason: Option<String>,
    /// Final rendered HTML caption originally attached to the first message.
    #[serde(default)]
    pub original_caption: String,
    /// Current HTML caption after any template application or reply edit.
    #[serde(default)]
    pub current_caption: String,
    /// Spoiler flag originally sent to the private chat.
    #[serde(default)]
    pub original_sensitive: bool,
    /// Optional user toggle overriding `original_sensitive` when forwarding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spoiler_override: Option<bool>,
    /// Whether to forward silently (`disable_notification`).
    #[serde(default)]
    pub silent: bool,
    /// Per-post lossless original file forwarding mode (3-state toggle).
    #[serde(default)]
    pub original_file_mode: OriginalFileMode,
    /// Captured media items from the initial send (for spoiler override resend
    /// and original document downloads).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sent_items: Vec<SentMediaItem>,
    /// Current template keyboard page (0-indexed).
    #[serde(default)]
    pub template_page: usize,
}

impl EditMessage {
    /// True when this prompt has passed its TTL at `now` (unix seconds).
    pub fn is_expired(&self, now: i64, ttl: Duration) -> bool {
        self.created_at + ttl.as_secs() as i64 <= now
    }

    pub fn effective_spoiler(&self) -> bool {
        self.spoiler_override.unwrap_or(self.original_sensitive)
    }

    pub fn spoiler_changed(&self) -> bool {
        self.effective_spoiler() != self.original_sensitive
    }

    /// True when at least one sent item can carry a spoiler toggle via
    /// `file_id` resend.
    pub fn has_spoilerable_media(&self) -> bool {
        self.sent_items
            .iter()
            .any(|item| !item.is_document && !item.file_id.is_empty())
    }

    /// True when at least one sent item is a remote photo with an original URL
    /// suitable for lossless document forwarding.
    pub fn has_original_photos(&self) -> bool {
        self.sent_items.iter().any(|item| {
            item.kind == CachedMediaKind::Photo && crate::send::is_http_url(&item.source_url)
        })
    }
}

/// Cached per-chat entry combining durable settings and live prompts.
#[derive(Clone, Debug, Default)]
struct ChatEntry {
    settings: ChatData,
    edit_messages: HashMap<i64, EditMessage>,
}

pub struct ChatStore {
    /// In-memory cache; the DB is the source of truth on first access.
    cache: Mutex<HashMap<i64, ChatEntry>>,
    /// Per-chat async locks serializing get→mutate→set so concurrent handler
    /// tasks (batch-forwards, callbacks) cannot clobber each other's writes.
    locks: Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>,
    pool: Arc<crate::db::DbPool>,
}

impl ChatStore {
    /// Wraps the shared DB pool (schema initialized once by
    /// [`crate::db::open_store`]; `chat_state` and `edit_messages` live in the
    /// merged schema alongside `tasks` and `link_cache`).
    pub fn new(pool: Arc<crate::db::DbPool>) -> Self {
        ChatStore {
            cache: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
            pool,
        }
    }

    /// Loads persisted state while the caller already holds `lock_for(chat_id)`,
    /// distinguishing a missing row and a failed read from valid default
    /// settings. Only the ordinary read-only `get` path is allowed to degrade
    /// to defaults; mutations must not write those defaults back over a real
    /// row.
    async fn load_locked(&self, chat_id: i64) -> Result<ChatEntry, ()> {
        if let Some(entry) = self.cache.lock().get(&chat_id) {
            return Ok(entry.clone());
        }
        let chat_key = chat_id.to_string();
        let (payload, edit_rows) = self
            .pool
            .with_conn(move |conn| {
                // Concurrent handler tasks (batch-forwards) may write
                // chat_state while this read runs; the shared busy timeout
                // handles the write-lock collision instead of failing the
                // query.
                let payload = conn
                    .prepare_cached("SELECT payload FROM chat_state WHERE chat_id = ?1")?
                    .query_row(params![chat_key], |row| row.get::<_, String>(0))
                    .optional()?;
                let mut stmt = conn.prepare_cached(
                    "SELECT prompt_message_id, payload FROM edit_messages WHERE chat_id = ?1",
                )?;
                let rows = stmt.query_map(params![chat_id], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })?;
                let edit_rows = rows.collect::<rusqlite::Result<Vec<_>>>()?;
                Ok((payload, edit_rows))
            })
            .await
            .map_err(|e| {
                log::warn!("chat_state read failed chat={chat_id}: {e}");
            })?;
        let payload = payload.unwrap_or_default();
        let settings = if payload.is_empty() {
            ChatData::default()
        } else {
            serde_json::from_str(&payload).map_err(|e| {
                log::warn!("chat_state payload is invalid chat={chat_id}: {e}");
            })?
        };
        let mut edit_messages = HashMap::with_capacity(edit_rows.len());
        for (prompt_id, entry_json) in edit_rows {
            match serde_json::from_str::<EditMessage>(&entry_json) {
                Ok(entry) => {
                    edit_messages.insert(prompt_id, entry);
                }
                Err(e) => {
                    log::warn!("edit_messages row invalid chat={chat_id} prompt={prompt_id}: {e}")
                }
            }
        }
        let entry = ChatEntry {
            settings,
            edit_messages,
        };
        // Safe to insert unconditionally: the caller holds `lock_for(chat_id)`,
        // serializing cache fills against concurrent `update` and `prune_expired`.
        self.cache.lock().insert(chat_id, entry.clone());
        Ok(entry)
    }

    /// Reads from the in-memory cache on hit, or serializes a cache-miss fill
    /// behind the per-chat lock so a stale DB read can never repopulate an
    /// entry after a concurrent `update` + `prune_expired` eviction.
    async fn load_with<R>(&self, chat_id: i64, extract: impl Fn(&ChatEntry) -> R) -> Result<R, ()> {
        if let Some(entry) = self.cache.lock().get(&chat_id) {
            return Ok(extract(entry));
        }
        let lock = self.lock_for(chat_id);
        let _guard = lock.lock().await;
        let entry = self.load_locked(chat_id).await?;
        Ok(extract(&entry))
    }

    /// Read-only access to durable chat settings; degrades to defaults for
    /// display and control flow. Mutating callers use [`Self::update`], which
    /// refuses a failed load.
    pub async fn get(&self, chat_id: i64) -> ChatData {
        self.load_with(chat_id, |entry| entry.settings.clone())
            .await
            .unwrap_or_default()
    }

    /// Strict read for callers whose *behavior* depends on the settings. A
    /// send that reads them via [`Self::get`] would silently use the defaults
    /// on a failed read — no channel forward, no edit prompt — and persist
    /// those defaults into the retry payload it builds.
    pub async fn try_get(&self, chat_id: i64) -> Result<ChatData, ()> {
        self.load_with(chat_id, |entry| entry.settings.clone())
            .await
    }

    /// Reads both durable settings and a single live edit prompt record without
    /// cloning unrelated prompts.
    pub async fn get_with_edit_message(
        &self,
        chat_id: i64,
        prompt_id: i64,
    ) -> (ChatData, Option<EditMessage>) {
        self.load_with(chat_id, |entry| {
            (
                entry.settings.clone(),
                entry.edit_messages.get(&prompt_id).cloned(),
            )
        })
        .await
        .unwrap_or_default()
    }

    /// Reads a single edit-before-forward prompt record.
    #[cfg(test)]
    pub async fn get_edit_message(&self, chat_id: i64, prompt_id: i64) -> Option<EditMessage> {
        self.load_with(chat_id, |entry| {
            entry.edit_messages.get(&prompt_id).cloned()
        })
        .await
        .ok()
        .flatten()
    }

    /// Reads the full snapshot (durable settings + all live prompts) for
    /// diagnostics (`/bot_dict`) and tests.
    pub async fn debug_snapshot(&self, chat_id: i64) -> (ChatData, HashMap<i64, EditMessage>) {
        self.load_with(chat_id, |entry| {
            (entry.settings.clone(), entry.edit_messages.clone())
        })
        .await
        .unwrap_or_default()
    }

    /// Persists only the diff between a prior and updated snapshot:
    /// `chat_state` is written only when settings changed, and `edit_messages`
    /// only touches the individual prompt rows that were inserted, modified, or
    /// removed (avoiding O(N²) full-table rewrites during batch forwards).
    async fn persist_diff(
        &self,
        chat_id: i64,
        settings_payload: Option<String>,
        upserts: Vec<(i64, String, i64)>,
        removes: Vec<i64>,
    ) -> bool {
        let total_ops = usize::from(settings_payload.is_some()) + upserts.len() + removes.len();
        if total_ops == 0 {
            return true;
        }
        let chat_key = settings_payload.as_ref().map(|_| chat_id.to_string());
        self.pool
            .with_conn_or(
                log::Level::Warn,
                "chat_state write failed",
                false,
                move |conn| {
                    let apply = |conn: &rusqlite::Connection| -> rusqlite::Result<()> {
                        if let (Some(chat_key), Some(payload)) =
                            (chat_key.as_deref(), settings_payload.as_deref())
                        {
                            conn.prepare_cached(
                                "INSERT OR REPLACE INTO chat_state (chat_id, payload) VALUES (?1, ?2)",
                            )?
                            .execute(params![chat_key, payload])?;
                        }
                        if !removes.is_empty() {
                            let mut stmt = conn.prepare_cached(
                                "DELETE FROM edit_messages WHERE chat_id = ?1 AND prompt_message_id = ?2",
                            )?;
                            for prompt_id in &removes {
                                stmt.execute(params![chat_id, prompt_id])?;
                            }
                        }
                        if !upserts.is_empty() {
                            let mut stmt = conn.prepare_cached(
                                "INSERT OR REPLACE INTO edit_messages \
                                 (chat_id, prompt_message_id, payload, created_at) \
                                 VALUES (?1, ?2, ?3, ?4)",
                            )?;
                            for (prompt_id, entry_json, created_at) in &upserts {
                                stmt.execute(params![chat_id, prompt_id, entry_json, created_at])?;
                            }
                        }
                        Ok(())
                    };
                    if total_ops == 1 {
                        apply(conn)?;
                    } else {
                        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        apply(&tx)?;
                        tx.commit()?;
                    }
                    Ok(true)
                },
            )
            .await
    }

    /// The per-chat async lock serializing get→mutate→set cycles.
    fn lock_for(&self, chat_id: i64) -> Arc<tokio::sync::Mutex<()>> {
        self.locks
            .lock()
            .entry(chat_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Serializes a durable-settings get→mutate→persist cycle per chat.
    /// Never clones or touches `edit_messages`. Unchanged snapshots skip SQLite
    /// completely. Returns the closure's result plus whether the DB write
    /// landed; callers that do not care ignore the flag.
    pub async fn update<R>(
        &self,
        chat_id: i64,
        f: impl FnOnce(&mut ChatData) -> R,
    ) -> Result<(R, bool), ()> {
        let lock = self.lock_for(chat_id);
        let _guard = lock.lock().await;
        let before = self.load_locked(chat_id).await?;
        let mut after_settings = before.settings.clone();
        let r = f(&mut after_settings);
        if before.settings == after_settings {
            return Ok((r, true));
        }
        let payload = after_settings.serialize();
        // Persist before updating the in-memory cache so a failed SQLite write
        // never exposes unpersisted mutations to concurrent readers.
        let saved = self
            .persist_diff(chat_id, Some(payload), Vec::new(), Vec::new())
            .await;
        if saved {
            self.cache.lock().insert(
                chat_id,
                ChatEntry {
                    settings: after_settings,
                    edit_messages: before.edit_messages,
                },
            );
        }
        Ok((r, saved))
    }

    /// Serializes an atomic mutation touching both durable settings and
    /// ephemeral edit-before-forward records (e.g. claiming a prompt while
    /// checking `forward_channel_id`, or clearing prompts when disabling
    /// edit-before-forward). Writes only changed settings and individual
    /// inserted/modified/removed `edit_messages` rows.
    pub async fn update_with_edits<R>(
        &self,
        chat_id: i64,
        f: impl FnOnce(&mut ChatData, &mut HashMap<i64, EditMessage>) -> R,
    ) -> Result<(R, bool), ()> {
        let lock = self.lock_for(chat_id);
        let _guard = lock.lock().await;
        let before = self.load_locked(chat_id).await?;
        let mut after = before.clone();
        let r = f(&mut after.settings, &mut after.edit_messages);
        let settings_payload =
            (before.settings != after.settings).then(|| after.settings.serialize());
        let upserts: Vec<(i64, String, i64)> = after
            .edit_messages
            .iter()
            .filter(|(prompt_id, entry)| before.edit_messages.get(prompt_id) != Some(*entry))
            .map(|(prompt_id, entry)| {
                (
                    *prompt_id,
                    serde_json::to_string(entry).expect("edit entry serializes"),
                    entry.created_at,
                )
            })
            .collect();
        let removes: Vec<i64> = before
            .edit_messages
            .keys()
            .filter(|prompt_id| !after.edit_messages.contains_key(prompt_id))
            .copied()
            .collect();
        if settings_payload.is_none() && upserts.is_empty() && removes.is_empty() {
            return Ok((r, true));
        }
        let saved = self
            .persist_diff(chat_id, settings_payload, upserts, removes)
            .await;
        if saved {
            self.cache.lock().insert(chat_id, after);
        }
        Ok((r, saved))
    }

    /// Inserts or replaces a single edit-before-forward prompt row in O(1)
    /// without cloning or diffing sibling prompts.
    pub async fn insert_edit_message(
        &self,
        chat_id: i64,
        prompt_id: i64,
        edit: EditMessage,
    ) -> Result<bool, ()> {
        let lock = self.lock_for(chat_id);
        let _guard = lock.lock().await;
        let mut entry = self.load_locked(chat_id).await?;
        if entry.edit_messages.get(&prompt_id) == Some(&edit) {
            return Ok(true);
        }
        let json = serde_json::to_string(&edit).expect("edit entry serializes");
        let saved = self
            .persist_diff(
                chat_id,
                None,
                vec![(prompt_id, json, edit.created_at)],
                Vec::new(),
            )
            .await;
        if saved {
            entry.edit_messages.insert(prompt_id, edit);
            self.cache.lock().insert(chat_id, entry);
        }
        Ok(saved)
    }

    /// Removes a single edit-before-forward prompt row in O(1).
    pub async fn remove_edit_message(&self, chat_id: i64, prompt_id: i64) -> Result<bool, ()> {
        let lock = self.lock_for(chat_id);
        let _guard = lock.lock().await;
        let mut entry = self.load_locked(chat_id).await?;
        if !entry.edit_messages.contains_key(&prompt_id) {
            return Ok(true);
        }
        let saved = self
            .persist_diff(chat_id, None, Vec::new(), vec![prompt_id])
            .await;
        if saved {
            entry.edit_messages.remove(&prompt_id);
            self.cache.lock().insert(chat_id, entry);
        }
        Ok(saved)
    }

    /// Updates a single edit prompt's selected template name in O(1).
    #[cfg(test)]
    pub async fn set_edit_message_template(
        &self,
        chat_id: i64,
        prompt_id: i64,
        template: String,
    ) -> Result<bool, ()> {
        let (_, _, saved) = self
            .update_edit_message(chat_id, prompt_id, |_, edit| {
                edit.template = template;
            })
            .await?;
        Ok(saved)
    }

    /// Atomically mutates one live edit-before-forward prompt row in O(1)
    /// without cloning or rewriting `chat_state` or sibling prompts. Returns
    /// `(settings, Option<(updated_edit, closure_result)>, persisted)`.
    pub async fn update_edit_message<R>(
        &self,
        chat_id: i64,
        prompt_id: i64,
        f: impl FnOnce(&ChatData, &mut EditMessage) -> R,
    ) -> Result<(ChatData, Option<(EditMessage, R)>, bool), ()> {
        let lock = self.lock_for(chat_id);
        let _guard = lock.lock().await;
        let mut entry = self.load_locked(chat_id).await?;
        let Some(existing) = entry.edit_messages.get(&prompt_id) else {
            return Ok((entry.settings, None, true));
        };
        let mut updated = existing.clone();
        let result = f(&entry.settings, &mut updated);
        if &updated == existing {
            return Ok((entry.settings, Some((updated, result)), true));
        }
        let json = serde_json::to_string(&updated).expect("edit entry serializes");
        let saved = self
            .persist_diff(
                chat_id,
                None,
                vec![(prompt_id, json, updated.created_at)],
                Vec::new(),
            )
            .await;
        let settings = entry.settings.clone();
        if saved {
            entry.edit_messages.insert(prompt_id, updated.clone());
            self.cache.lock().insert(chat_id, entry);
        }
        Ok((settings, Some((updated, result)), saved))
    }

    /// Removes edit-before-forward records whose `created_at + ttl` is in the
    /// past. Returns the removed `(chat_id, prompt_message_id, locale)` tuples
    /// so the caller can clear the prompt's buttons in the right language.
    pub async fn prune_expired(&self, ttl: Duration) -> Vec<(i64, i64, Option<Locale>)> {
        let now = unix_now();
        let ttl_secs = ttl.as_secs() as i64;
        // Chats worth looking at, from a cache snapshot: the ones with an
        // expired record, plus the ones holding no record at all. The latter
        // used to be left alone for the process lifetime — every chat that ever
        // sent a message or ran a command stayed in the cache and in the
        // per-chat lock map — even though a chat with no live prompt is exactly
        // what the eviction below is for. The pruning itself re-reads and
        // writes under the per-chat lock below; taking no lock here means a
        // chat appearing later is simply picked up by the next sweep.
        let mut candidates: Vec<i64> = {
            let cache = self.cache.lock();
            cache
                .iter()
                .filter(|(_, entry)| {
                    entry.edit_messages.is_empty()
                        || entry
                            .edit_messages
                            .values()
                            .any(|edit| edit.is_expired(now, ttl))
                })
                .map(|(chat_id, _)| *chat_id)
                .collect()
        };
        let cutoff = now - ttl_secs;
        let persisted = self
            .pool
            .with_conn_or(
                log::Level::Warn,
                "expired prompt scan failed",
                Vec::<i64>::new(),
                move |conn| {
                    let mut stmt = conn.prepare_cached(
                        "SELECT DISTINCT chat_id FROM edit_messages WHERE created_at <= ?1",
                    )?;
                    let rows = stmt.query_map(params![cutoff], |row| row.get::<_, i64>(0))?;
                    Ok(rows.filter_map(Result::ok).collect())
                },
            )
            .await;
        candidates.extend(persisted);
        candidates.sort_unstable();
        candidates.dedup();
        let mut removed = Vec::new();
        for chat_id in candidates {
            let lock = self.lock_for(chat_id);
            let _guard = lock.lock().await;
            let Ok(mut entry) = self.load_locked(chat_id).await else {
                continue;
            };
            let chat_lang = entry.settings.language;
            let mut expired_ids = Vec::new();
            let mut chat_removed = Vec::new();
            entry.edit_messages.retain(|key, edit| {
                if !edit.is_expired(now, ttl) {
                    return true;
                }
                chat_removed.push((chat_id, *key, edit.locale.or(chat_lang)));
                expired_ids.push(*key);
                false
            });
            let remaining_empty = entry.edit_messages.is_empty();
            if !expired_ids.is_empty() {
                if !self
                    .persist_diff(chat_id, None, Vec::new(), expired_ids)
                    .await
                {
                    continue;
                }
                removed.extend(chat_removed);
                if !remaining_empty {
                    self.cache.lock().insert(chat_id, entry);
                }
            }
            // Chats with no live edit records: evicted from the cache while
            // still holding the per-chat lock so a concurrent update cannot be
            // dropped between releasing the lock and removing from the cache.
            if remaining_empty {
                self.cache.lock().remove(&chat_id);
            }
        }
        // Per-chat locks go only while uncontended (the same rule as
        // rate_limit's prune): pulling a lock out from under an in-flight
        // update — between its `lock_for` clone and its `lock().await` —
        // would let a second writer `lock_for` a fresh one and enter the
        // critical section concurrently. A contended lock stays until a later
        // sweep, and dropping the uncontended ones also catches chats an
        // earlier sweep had to skip, so the map stays bounded.
        self.locks
            .lock()
            .retain(|_, lock| Arc::strong_count(lock) > 1);
        if !removed.is_empty() {
            log::info!(
                "pruned {} expired edit-before-forward record(s)",
                removed.len()
            );
        }
        removed
    }

    pub fn cache_stats(&self) -> (usize, usize) {
        (self.cache.lock().len(), self.locks.lock().len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_store() -> (ChatStore, std::path::PathBuf, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let pool = crate::db::open_store(path.to_str().unwrap()).unwrap();
        (ChatStore::new(pool), path, dir)
    }

    fn forbid_table_writes(path: &std::path::Path, table: &str, ops: &[&str]) {
        let raw = rusqlite::Connection::open(path).unwrap();
        let mut sql = String::new();
        for op in ops {
            let name = format!("forbid_{table}_{}", op.to_ascii_lowercase());
            sql.push_str(&format!(
                "CREATE TRIGGER {name} BEFORE {op} ON {table} \
                 BEGIN SELECT RAISE(ABORT, 'forbidden {op} on {table}'); END;\n"
            ));
        }
        raw.execute_batch(&sql).unwrap();
    }

    #[tokio::test]
    async fn concurrent_updates_do_not_lose_edit_records() {
        let (store, _path, _dir) = new_store();
        let store = Arc::new(store);
        let mut handles = Vec::new();
        for i in 0..4 {
            let store = Arc::clone(&store);
            handles.push(tokio::spawn(async move {
                store
                    .insert_edit_message(
                        1001,
                        i,
                        EditMessage {
                            url: format!("https://x.com/u/status/{i}"),
                            chat_id: 1001,
                            forward_message_ids: vec![i],
                            ..EditMessage::default()
                        },
                    )
                    .await
                    .unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        let (_, edits) = store.debug_snapshot(1001).await;
        assert_eq!(
            edits.len(),
            4,
            "concurrent edit inserts must not drop records"
        );
    }

    fn edit_entry(chat_id: i64, created_at: i64) -> EditMessage {
        EditMessage {
            url: "https://x.com/u/status/1".into(),
            chat_id,
            forward_message_ids: vec![9],
            created_at,
            ..EditMessage::default()
        }
    }

    #[tokio::test]
    async fn prune_removes_only_expired_records() {
        let (store, _path, _dir) = new_store();
        let now = unix_now();
        store
            .update_with_edits(7, |data, edits| {
                data.template.insert("t".into(), "[]".into());
                edits.insert(1, edit_entry(7, now - 3600));
                edits.insert(2, edit_entry(7, now));
            })
            .await
            .unwrap();

        let removed = store.prune_expired(Duration::from_secs(60)).await;

        assert_eq!(removed, vec![(7, 1, None)]);
        let (data, edits) = store.debug_snapshot(7).await;
        assert!(edits.contains_key(&2), "live record pruned");
        assert_eq!(
            data.template.get("t").map(String::as_str),
            Some("[]"),
            "unrelated state lost by the prune"
        );
    }

    #[tokio::test]
    async fn persisted_expired_prompts_are_pruned_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cold.db");
        let pool = crate::db::open_store(path.to_str().unwrap()).unwrap();
        {
            let first = ChatStore::new(Arc::clone(&pool));
            first
                .insert_edit_message(7, 1, edit_entry(7, unix_now() - 3600))
                .await
                .unwrap();
        }
        let store = ChatStore::new(pool);
        assert!(store.cache.lock().get(&7).is_none());
        assert_eq!(
            store.prune_expired(Duration::from_secs(60)).await,
            vec![(7, 1, None)]
        );
    }

    #[tokio::test]
    async fn an_idle_chat_is_evicted_and_its_state_reloads() {
        let (store, _path, _dir) = new_store();
        // Durable settings and no prompt at all: this chat used to sit in the
        // cache (and in the per-chat lock map) for the process lifetime,
        // because the sweep only ever looked at chats with an *expired* record.
        store
            .update(9, |data| {
                data.forward_channel_id = Some(-100);
                data.message_format.insert("twitter".into(), "{url}".into());
            })
            .await
            .unwrap();
        assert!(store.cache.lock().contains_key(&9));

        let removed = store.prune_expired(Duration::from_secs(60)).await;

        assert!(removed.is_empty(), "nothing had expired");
        assert!(
            !store.cache.lock().contains_key(&9),
            "a chat with no live prompt must leave the cache"
        );
        assert!(!store.locks.lock().contains_key(&9), "…and its lock");
        // The DB kept the row, so the next use reloads everything it held.
        let data = store.get(9).await;
        assert_eq!(data.forward_channel_id, Some(-100));
        assert_eq!(
            data.message_format.get("twitter").map(String::as_str),
            Some("{url}")
        );
    }

    #[tokio::test]
    async fn a_live_prompt_keeps_its_chat_cached() {
        let (store, _path, _dir) = new_store();
        store
            .insert_edit_message(10, 1, edit_entry(10, unix_now()))
            .await
            .unwrap();

        store.prune_expired(Duration::from_secs(3600)).await;

        assert!(
            store.cache.lock().contains_key(&10),
            "a live prompt holds its chat in the cache"
        );
    }

    #[tokio::test]
    async fn prune_eviction_keeps_the_persisted_state() {
        // Every record expires → the chat is evicted from the cache; the
        // pruned state must already be in the DB when that happens.
        let (store, _path, _dir) = new_store();
        store
            .update_with_edits(8, |data, edits| {
                data.template.insert("keep".into(), "[]".into());
                edits.insert(1, edit_entry(8, 0));
            })
            .await
            .unwrap();

        let removed = store.prune_expired(Duration::from_secs(60)).await;

        assert_eq!(removed, vec![(8, 1, None)]);
        let (data, edits) = store.debug_snapshot(8).await;
        assert!(edits.is_empty());
        assert_eq!(
            data.template.get("keep").map(String::as_str),
            Some("[]"),
            "eviction dropped state the DB never received"
        );
    }

    #[tokio::test]
    async fn a_failed_read_is_not_cached() {
        // A read that errors (busy, IO, a missing table) answers the default;
        // caching that answer would make the next get return it blind and the
        // next update write it back over the chat's real settings.
        let (store, path, _dir) = new_store();
        let raw = rusqlite::Connection::open(&path).unwrap();
        raw.execute_batch("DROP TABLE chat_state").unwrap();

        let first = store.get(7).await;
        assert!(first.forward_channel_id.is_none());
        assert!(
            !store.cache.lock().contains_key(&7),
            "a failed read must not poison the cache"
        );

        // The next get retries the DB and sees the real row.
        raw.execute_batch(
            "CREATE TABLE chat_state (chat_id TEXT PRIMARY KEY, payload TEXT NOT NULL)",
        )
        .unwrap();
        let real = ChatData {
            forward_channel_id: Some(42),
            ..ChatData::default()
        };
        raw.execute(
            "INSERT INTO chat_state (chat_id, payload) VALUES ('7', ?1)",
            rusqlite::params![serde_json::to_string(&real).unwrap()],
        )
        .unwrap();
        assert_eq!(store.get(7).await.forward_channel_id, Some(42));
    }

    #[tokio::test]
    async fn a_failed_read_does_not_overwrite_existing_state() {
        let (store, path, _dir) = new_store();
        let raw = rusqlite::Connection::open(&path).unwrap();
        let stored = "{\"forward_channel_id\":";
        raw.execute(
            "INSERT INTO chat_state (chat_id, payload) VALUES ('7', ?1)",
            rusqlite::params![stored],
        )
        .unwrap();
        let mut called = false;
        let result = store
            .update(7, |data| {
                called = true;
                data.message_format.insert("twitter".into(), "{url}".into());
            })
            .await;

        assert!(result.is_err());
        assert!(!called, "a failed load must not run a destructive mutation");
        assert!(!store.cache.lock().contains_key(&7));
        let payload: String = raw
            .query_row(
                "SELECT payload FROM chat_state WHERE chat_id='7'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(payload, stored, "the original row must remain unchanged");
    }

    #[tokio::test]
    async fn prune_spares_a_lock_someone_still_holds() {
        // The sweep evicts uncontended locks only: removing one an update
        // still holds (its `lock_for` clone alive) would let a second writer
        // create a fresh lock and enter the critical section concurrently.
        let (store, _path, _dir) = new_store();
        store
            .update(1, |data| {
                data.forward_channel_id = Some(-1);
            })
            .await
            .unwrap();

        let held = store.lock_for(1); // an update between lock_for and lock().await
        store.prune_expired(Duration::from_secs(60)).await;
        assert!(
            store.locks.lock().contains_key(&1),
            "a contended lock must survive the sweep"
        );

        drop(held);
        store.prune_expired(Duration::from_secs(60)).await;
        assert!(
            !store.locks.lock().contains_key(&1),
            "the next sweep drops it once uncontended"
        );
    }

    #[tokio::test]
    async fn failed_update_leaves_cache_unchanged() {
        let (store, path, _dir) = new_store();

        let (_, saved) = store
            .update(1, |data| {
                data.forward_channel_id = Some(42);
            })
            .await
            .unwrap();
        assert!(saved);

        forbid_table_writes(&path, "chat_state", &["INSERT", "UPDATE"]);

        let (_, saved) = store
            .update(1, |data| {
                data.forward_channel_id = Some(99);
            })
            .await
            .unwrap();
        assert!(!saved, "SQLite trigger must fail persistence");
        assert_eq!(
            store.get(1).await.forward_channel_id,
            Some(42),
            "a failed DB write must not pollute the in-memory cache"
        );
    }

    #[tokio::test]
    async fn failed_prune_does_not_return_removed_or_evict_prompt() {
        let (store, path, _dir) = new_store();
        let stale = unix_now() - 3600;
        store
            .insert_edit_message(1, 10, edit_entry(1, stale))
            .await
            .unwrap();

        forbid_table_writes(&path, "edit_messages", &["DELETE"]);

        let removed = store.prune_expired(Duration::from_secs(60)).await;
        assert!(
            removed.is_empty(),
            "failed DB delete must not report prompts as removed"
        );
        assert!(
            store.get_edit_message(1, 10).await.is_some(),
            "cache must remain consistent with DB when prune persistence fails"
        );
    }

    #[tokio::test]
    async fn noop_update_skips_database_write() {
        let (store, path, _dir) = new_store();
        store
            .update(1, |data| {
                data.forward_channel_id = Some(-100);
            })
            .await
            .unwrap();

        forbid_table_writes(&path, "chat_state", &["INSERT", "UPDATE"]);
        forbid_table_writes(&path, "edit_messages", &["INSERT", "DELETE"]);

        let (val, saved) = store.update(1, |_data| 7u32).await.unwrap();
        assert_eq!(val, 7);
        assert!(saved, "no-op update must skip SQLite writes cleanly");
    }

    #[tokio::test]
    async fn fine_grained_updates_isolate_chat_state_and_sibling_edit_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("granular.db");
        let pool = crate::db::open_store(path.to_str().unwrap()).unwrap();
        let store = ChatStore::new(Arc::clone(&pool));
        let now = unix_now();
        store
            .update_with_edits(5, |data, edits| {
                data.forward_channel_id = Some(-200);
                edits.insert(10, edit_entry(5, now));
                edits.insert(20, edit_entry(5, now - 3600));
            })
            .await
            .unwrap();

        // Forbid any write to chat_state and any write/delete touching sibling
        // prompt 10 while mutating prompt 30 and pruning expired prompt 20.
        let raw = rusqlite::Connection::open(&path).unwrap();
        raw.execute_batch(
            "CREATE TRIGGER forbid_state_ins BEFORE INSERT ON chat_state \
               BEGIN SELECT RAISE(ABORT, 'chat_state should not be rewritten'); END;
             CREATE TRIGGER forbid_state_upd BEFORE UPDATE ON chat_state \
               BEGIN SELECT RAISE(ABORT, 'chat_state should not be updated'); END;
             CREATE TRIGGER forbid_sibling_del BEFORE DELETE ON edit_messages \
               WHEN OLD.prompt_message_id = 10 \
               BEGIN SELECT RAISE(ABORT, 'sibling edit row must not be deleted'); END;
             CREATE TRIGGER forbid_sibling_ins BEFORE INSERT ON edit_messages \
               WHEN NEW.prompt_message_id = 10 \
               BEGIN SELECT RAISE(ABORT, 'sibling edit row must not be reinserted'); END;",
        )
        .unwrap();

        let saved = store
            .insert_edit_message(5, 30, edit_entry(5, now))
            .await
            .unwrap();
        assert!(saved);

        let saved = store
            .set_edit_message_template(5, 30, "tpl".into())
            .await
            .unwrap();
        assert!(saved);

        let pruned = store.prune_expired(Duration::from_secs(60)).await;
        assert_eq!(pruned, vec![(5, 20, None)]);

        // Now test the reverse: settings-only mutation must not touch edit_messages.
        raw.execute_batch(
            "DROP TRIGGER forbid_state_ins;
             DROP TRIGGER forbid_state_upd;
             CREATE TRIGGER forbid_any_edit_ins BEFORE INSERT ON edit_messages \
               BEGIN SELECT RAISE(ABORT, 'edit_messages should not be inserted'); END;
             CREATE TRIGGER forbid_any_edit_del BEFORE DELETE ON edit_messages \
               BEGIN SELECT RAISE(ABORT, 'edit_messages should not be deleted'); END;",
        )
        .unwrap();

        let (_, saved) = store
            .update(5, |data| {
                data.message_format.insert("twitter".into(), "{url}".into());
            })
            .await
            .unwrap();
        assert!(saved);

        // Fresh store reloads the exact persisted state from SQLite.
        let (reloaded, reloaded_edits) = ChatStore::new(pool).debug_snapshot(5).await;
        assert_eq!(reloaded.forward_channel_id, Some(-200));
        assert_eq!(reloaded.format_for("twitter"), "{url}");
        assert!(reloaded_edits.contains_key(&10));
        assert!(!reloaded_edits.contains_key(&20));
        assert_eq!(reloaded_edits[&30].template, "tpl");
    }

    #[tokio::test]
    async fn remove_edit_message_try_get_error_and_corrupt_edit_row_tolerance() {
        let (store, path, _dir) = new_store();
        let now = unix_now();
        assert!(
            store
                .insert_edit_message(1, 10, edit_entry(1, now))
                .await
                .unwrap()
        );
        assert!(store.remove_edit_message(1, 10).await.unwrap());
        assert!(store.get_edit_message(1, 10).await.is_none());
        // Removing a non-existent prompt is a clean Ok(true) no-op.
        assert!(store.remove_edit_message(1, 999).await.unwrap());

        // Corrupt edit_messages row is skipped during load without breaking valid siblings.
        let raw = rusqlite::Connection::open(&path).unwrap();
        raw.execute(
            "INSERT INTO edit_messages (chat_id, prompt_message_id, payload, created_at) \
             VALUES (2, 1, '{bad-json', ?1)",
            params![now],
        )
        .unwrap();
        let (store2, _, _) = (
            ChatStore::new(crate::db::open_store(path.to_str().unwrap()).unwrap()),
            (),
            (),
        );
        assert!(store2.get_edit_message(2, 1).await.is_none());

        // Dropped chat_state table makes try_get return Err(()).
        raw.execute_batch("DROP TABLE chat_state").unwrap();
        assert!(store2.try_get(99).await.is_err());
    }

    #[test]
    fn legacy_forward_channel_migrates_and_routes_by_priority() {
        let legacy: ChatData = serde_json::from_str(
            r#"{"forward_channel_id":-1001,"edit_before_forward":true,"template":{},"message_format":{}}"#,
        )
        .unwrap();
        assert!(legacy.has_forward_targets());
        assert_eq!(legacy.default_target_name().as_deref(), Some("default"));
        assert_eq!(
            legacy.resolve_route("twitter", false),
            Some((
                "default".into(),
                ForwardTarget {
                    chat_id: -1001,
                    thread_id: None,
                    title: None
                },
                RouteMatch::Default
            ))
        );

        let mut data = legacy;
        data.upsert_target(
            "r18".into(),
            ForwardTarget {
                chat_id: -1002,
                thread_id: None,
                title: Some("NSFW".into()),
            },
        );
        data.upsert_target(
            "art".into(),
            ForwardTarget {
                chat_id: -1003,
                thread_id: Some(42),
                title: Some("Art Group".into()),
            },
        );
        data.routing.nsfw_target = Some("r18".into());
        data.routing
            .site_targets
            .insert("pixiv".into(), "art".into());

        // Priority: NSFW > site > default.
        assert_eq!(
            data.resolve_route("pixiv", true).map(|(n, _, m)| (n, m)),
            Some(("r18".into(), RouteMatch::Nsfw))
        );
        assert_eq!(
            data.resolve_route("pixiv", false)
                .map(|(n, t, m)| (n, t.thread_id, m)),
            Some(("art".into(), Some(42), RouteMatch::Site("pixiv".into())))
        );
        assert_eq!(
            data.resolve_route("twitter", false).map(|(n, _, m)| (n, m)),
            Some(("default".into(), RouteMatch::Default))
        );

        // Removing a referenced target cleans up routing rules and falls back cleanly.
        assert!(data.remove_target("r18"));
        assert_eq!(data.routing.nsfw_target, None);
        assert_eq!(
            data.resolve_route("pixiv", true).map(|(n, _, m)| (n, m)),
            Some(("art".into(), RouteMatch::Site("pixiv".into())))
        );
        assert!(data.remove_target("default"));
        assert_eq!(data.default_target_name().as_deref(), Some("art"));
        assert_eq!(data.forward_channel_id, Some(-1003));
        assert!(data.remove_target("art"));
        assert!(!data.has_forward_targets());
        assert!(!data.edit_before_forward);
        assert_eq!(data.forward_channel_id, None);
        assert_eq!(data.routing.default_target, None);
    }

    #[test]
    fn original_file_mode_cycles_and_parses() {
        assert_eq!(OriginalFileMode::Off.next(), OriginalFileMode::Attach);
        assert_eq!(OriginalFileMode::Attach.next(), OriginalFileMode::Replace);
        assert_eq!(OriginalFileMode::Replace.next(), OriginalFileMode::Off);
        assert_eq!(
            OriginalFileMode::parse_code("off"),
            Some(OriginalFileMode::Off)
        );
        assert_eq!(
            OriginalFileMode::parse_code("attach"),
            Some(OriginalFileMode::Attach)
        );
        assert_eq!(
            OriginalFileMode::parse_code("replace"),
            Some(OriginalFileMode::Replace)
        );
        assert_eq!(OriginalFileMode::parse_code("invalid"), None);
    }
}
