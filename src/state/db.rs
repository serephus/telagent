use std::{
    fs,
    path::Path,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use redb::{ConcurrencyMode, Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

const KV: TableDefinition<&str, &[u8]> = TableDefinition::new("kv");
const BINDINGS: TableDefinition<&str, &[u8]> = TableDefinition::new("bindings");
const PAIRING: TableDefinition<&str, &[u8]> = TableDefinition::new("pairing_codes");
const SESSIONS: TableDefinition<&str, &[u8]> = TableDefinition::new("sessions");
const CONVERSATIONS: TableDefinition<&str, &[u8]> = TableDefinition::new("conversations");
const SESSION_CONVERSATIONS: TableDefinition<&str, &[u8]> =
    TableDefinition::new("session_conversations");
const SESSION_HOMES: TableDefinition<&str, i64> = TableDefinition::new("session_homes");
const TELEGRAM_MESSAGES: TableDefinition<&str, &[u8]> = TableDefinition::new("telegram_messages");
const PENDING: TableDefinition<&str, &[u8]> = TableDefinition::new("pending_requests");
const PROCESSED: TableDefinition<i64, ()> = TableDefinition::new("processed_updates");
const OUTBOX: TableDefinition<i64, &[u8]> = TableDefinition::new("outbox");
const NOTIFICATION_OUTBOX: TableDefinition<&str, &[u8]> =
    TableDefinition::new("notification_outbox");
const NOTIFICATION_DEAD: TableDefinition<i64, &[u8]> = TableDefinition::new("notification_dead");
const MAX_DEAD_NOTIFICATIONS: usize = 20;

const SEPARATOR: char = '\u{1f}';

#[derive(Clone)]
pub struct Db {
    db: Arc<Database>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conversation {
    pub chat_id: i64,
    #[serde(default)]
    pub thread_id: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub instance_id: String,
    pub session_id: String,
    pub title: String,
    pub directory: String,
    pub project_id: Option<String>,
    pub parent_id: Option<String>,
    pub state: String,
    pub last_assistant_message_id: Option<String>,
    pub last_notified_message_id: Option<String>,
    #[serde(default)]
    pub notification_pending: bool,
    pub muted: bool,
    #[serde(default)]
    pub topic_closed: bool,
    #[serde(default)]
    pub last_active_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingRequest {
    pub request_id: String,
    pub kind: String,
    pub session_id: String,
    pub chat_id: Option<i64>,
    #[serde(default)]
    pub thread_id: Option<i32>,
    pub message_id: Option<i32>,
    pub payload: Option<String>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub answers: Vec<Vec<String>>,
    #[serde(default)]
    pub step: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboxItem {
    pub id: i64,
    pub session_id: String,
    pub text: String,
    pub attempts: i64,
    #[serde(default)]
    pub next_attempt_at: i64,
    #[serde(default)]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationOutboxItem {
    pub key: String,
    pub chat_id: i64,
    #[serde(default)]
    pub thread_id: Option<i32>,
    pub session_id: String,
    pub message_id: String,
    pub kind: String,
    pub text: String,
    #[serde(default)]
    pub markup: Option<String>,
    #[serde(default)]
    pub payload: Option<String>,
    pub attempts: i64,
    #[serde(default)]
    pub next_attempt_at: i64,
    #[serde(default)]
    pub created_at: i64,
}

pub struct NewNotification<'a> {
    pub chat_id: i64,
    pub thread_id: Option<i32>,
    pub session_id: &'a str,
    pub message_id: &'a str,
    pub kind: &'a str,
    pub text: &'a str,
    pub markup: Option<&'a str>,
    pub payload: Option<&'a str>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeadNotification {
    pub chat_id: i64,
    #[serde(default)]
    pub thread_id: Option<i32>,
    pub session_id: String,
    pub message_id: String,
    pub kind: String,
    pub attempts: i64,
    pub reason: String,
    pub created_at: i64,
    pub dropped_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BindingRecord {
    chat_id: i64,
    user_id: i64,
    created_at: i64,
    revoked_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PairingRecord {
    instance_id: String,
    expires_at: i64,
    used_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TelegramMessageRecord {
    session_id: String,
    kind: String,
    created_at: i64,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create state directory {}", parent.display())
            })?;
        }

        let mut builder = Database::builder();
        builder.set_concurrency_mode(ConcurrencyMode::MultiWriter);
        let db = builder
            .create(path)
            .with_context(|| format!("failed to open redb database {}", path.display()))?;
        initialize(&db)?;

        Ok(Self { db: Arc::new(db) })
    }

    async fn run<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Database) -> Result<T> + Send + 'static,
    {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || f(&db))
            .await
            .context("redb task panicked")?
    }

    pub async fn get_or_create_instance_id(&self, configured: Option<&str>) -> Result<String> {
        if let Some(value) = configured {
            return Ok(value.to_string());
        }

        self.run(move |db| {
            let write = db.begin_write()?;
            let mut table = write.open_table(KV)?;
            let existing = table
                .get("instance_id")?
                .map(|value| value.value().to_vec());

            let id = match existing {
                Some(bytes) => {
                    String::from_utf8(bytes).context("instance_id is not valid UTF-8")?
                }
                None => {
                    let id = uuid::Uuid::new_v4().to_string();
                    table.insert("instance_id", id.as_bytes())?;
                    id
                }
            };

            drop(table);
            write.commit()?;
            Ok(id)
        })
        .await
    }

    pub async fn is_bound(&self, chat_id: i64) -> Result<bool> {
        self.run(move |db| {
            let read = db.begin_read()?;
            let table = read.open_table(BINDINGS)?;
            for entry in table.iter()? {
                let (_, value) = entry?;
                let record: BindingRecord = decode(value.value())?;
                if record.chat_id == chat_id && record.revoked_at.is_none() {
                    return Ok(true);
                }
            }
            Ok(false)
        })
        .await
    }

    pub async fn bind(&self, instance_id: &str, chat_id: i64, user_id: i64) -> Result<()> {
        let instance_id = instance_id.to_string();
        self.run(move |db| {
            let write = db.begin_write()?;
            {
                let mut table = write.open_table(BINDINGS)?;
                let record = BindingRecord {
                    chat_id,
                    user_id,
                    created_at: now(),
                    revoked_at: None,
                };
                let key = binding_key(&instance_id, chat_id);
                let bytes = encode(&record)?;
                table.insert(key.as_str(), bytes.as_slice())?;
            }
            write.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn unbind(&self, chat_id: i64) -> Result<()> {
        self.run(move |db| {
            let write = db.begin_write()?;
            {
                let mut table = write.open_table(BINDINGS)?;
                let keys = table
                    .iter()?
                    .filter_map(|entry| entry.ok().map(|(key, _)| key.value().to_string()))
                    .collect::<Vec<_>>();
                for key in keys {
                    let record = table
                        .get(key.as_str())?
                        .map(|value| decode::<BindingRecord>(value.value()))
                        .transpose()?;
                    let Some(mut record) = record else {
                        continue;
                    };
                    if record.chat_id == chat_id && record.revoked_at.is_none() {
                        record.revoked_at = Some(now());
                        let bytes = encode(&record)?;
                        table.insert(key.as_str(), bytes.as_slice())?;
                    }
                }
            }
            write.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn bound_chats(&self, instance_id: &str) -> Result<Vec<i64>> {
        let instance_id = instance_id.to_string();
        self.run(move |db| {
            let read = db.begin_read()?;
            let table = read.open_table(BINDINGS)?;
            let prefix = format!("{instance_id}{SEPARATOR}");
            let mut chats = Vec::new();
            for entry in table.iter()? {
                let (key, value) = entry?;
                if !key.value().starts_with(&prefix) {
                    continue;
                }
                let record: BindingRecord = decode(value.value())?;
                if record.revoked_at.is_none() {
                    chats.push(record.chat_id);
                }
            }
            Ok(chats)
        })
        .await
    }

    pub async fn create_pairing_code(
        &self,
        instance_id: &str,
        code_hash: &str,
        expires_at: i64,
    ) -> Result<()> {
        let instance_id = instance_id.to_string();
        let code_hash = code_hash.to_string();
        self.run(move |db| {
            let write = db.begin_write()?;
            {
                let mut table = write.open_table(PAIRING)?;
                let record = PairingRecord {
                    instance_id,
                    expires_at,
                    used_at: None,
                };
                let bytes = encode(&record)?;
                table.insert(code_hash.as_str(), bytes.as_slice())?;
            }
            write.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn consume_pairing_code(&self, code_hash: &str) -> Result<Option<String>> {
        let code_hash = code_hash.to_string();
        self.run(move |db| {
            let now = now();
            let write = db.begin_write()?;
            let mut table = write.open_table(PAIRING)?;
            let Some(value) = table.get(code_hash.as_str())? else {
                drop(table);
                write.commit()?;
                return Ok(None);
            };
            let mut record: PairingRecord = decode(value.value())?;
            drop(value);

            if record.used_at.is_some() || record.expires_at <= now {
                drop(table);
                write.commit()?;
                return Ok(None);
            }

            record.used_at = Some(now);
            let instance_id = record.instance_id.clone();
            let bytes = encode(&record)?;
            table.insert(code_hash.as_str(), bytes.as_slice())?;
            drop(table);
            write.commit()?;
            Ok(Some(instance_id))
        })
        .await
    }

    pub async fn upsert_session(&self, session: &SessionRecord) -> Result<()> {
        let mut session = session.clone();
        session.updated_at = now();
        self.run(move |db| {
            let write = db.begin_write()?;
            {
                let mut table = write.open_table(SESSIONS)?;
                let key = session_key(&session.instance_id, &session.session_id);
                let bytes = encode(&session)?;
                table.insert(key.as_str(), bytes.as_slice())?;
            }
            write.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn get_session(
        &self,
        instance_id: &str,
        session_id: &str,
    ) -> Result<Option<SessionRecord>> {
        let key = session_key(instance_id, session_id);
        self.run(move |db| {
            let read = db.begin_read()?;
            let table = read.open_table(SESSIONS)?;
            match table.get(key.as_str())? {
                Some(value) => Ok(Some(decode(value.value())?)),
                None => Ok(None),
            }
        })
        .await
    }

    pub async fn list_sessions(
        &self,
        instance_id: &str,
        limit: usize,
    ) -> Result<Vec<SessionRecord>> {
        let instance_id = instance_id.to_string();
        self.run(move |db| {
            let read = db.begin_read()?;
            let table = read.open_table(SESSIONS)?;
            let prefix = format!("{instance_id}{SEPARATOR}");
            let mut sessions = Vec::new();
            for entry in table.iter()? {
                let (key, value) = entry?;
                if key.value().starts_with(&prefix) {
                    sessions.push(decode::<SessionRecord>(value.value())?);
                }
            }
            sessions.sort_by(|left, right| {
                session_activity_at(right)
                    .cmp(&session_activity_at(left))
                    .then_with(|| right.updated_at.cmp(&left.updated_at))
            });
            sessions.truncate(limit);
            Ok(sessions)
        })
        .await
    }

    pub async fn list_sessions_page(
        &self,
        instance_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<SessionRecord>> {
        let instance_id = instance_id.to_string();
        self.run(move |db| {
            let read = db.begin_read()?;
            let table = read.open_table(SESSIONS)?;
            let prefix = format!("{instance_id}{SEPARATOR}");
            let mut sessions = Vec::new();
            for entry in table.iter()? {
                let (key, value) = entry?;
                if !key.value().starts_with(&prefix) {
                    continue;
                }
                let session: SessionRecord = decode(value.value())?;
                if session.state != "deleted" {
                    sessions.push(session);
                }
            }
            sessions.sort_by(|left, right| {
                session_activity_at(right)
                    .cmp(&session_activity_at(left))
                    .then_with(|| right.updated_at.cmp(&left.updated_at))
            });
            Ok(sessions.into_iter().skip(offset).take(limit).collect())
        })
        .await
    }

    pub async fn stale_sessions(
        &self,
        instance_id: &str,
        before: i64,
    ) -> Result<Vec<SessionRecord>> {
        let instance_id = instance_id.to_string();
        self.run(move |db| {
            let read = db.begin_read()?;
            let table = read.open_table(SESSIONS)?;
            let prefix = format!("{instance_id}{SEPARATOR}");
            let mut sessions = Vec::new();
            for entry in table.iter()? {
                let (key, value) = entry?;
                if !key.value().starts_with(&prefix) {
                    continue;
                }
                let session: SessionRecord = decode(value.value())?;
                if matches!(session.state.as_str(), "busy" | "retry")
                    && session.updated_at <= before
                {
                    sessions.push(session);
                }
            }
            sessions.sort_by_key(|session| session.updated_at);
            Ok(sessions)
        })
        .await
    }

    pub async fn update_state(&self, session_id: &str, state: &str) -> Result<()> {
        let session_id = session_id.to_string();
        let state = state.to_string();
        self.run(move |db| {
            self::update_session(db, &session_id, |session| {
                session.state = state.clone();
            })
        })
        .await
    }

    pub async fn set_last_assistant_message(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<()> {
        let session_id = session_id.to_string();
        let message_id = message_id.to_string();
        self.run(move |db| {
            self::update_session(db, &session_id, |session| {
                session.last_assistant_message_id = Some(message_id.clone());
            })
        })
        .await
    }

    pub async fn set_last_notified_message(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<()> {
        let session_id = session_id.to_string();
        let message_id = message_id.to_string();
        self.run(move |db| {
            self::update_session(db, &session_id, |session| {
                session.last_notified_message_id = Some(message_id.clone());
            })
        })
        .await
    }

    pub async fn set_muted(&self, session_id: &str, muted: bool) -> Result<()> {
        let session_id = session_id.to_string();
        self.run(move |db| {
            self::update_session(db, &session_id, |session| {
                session.muted = muted;
            })
        })
        .await
    }

    pub async fn set_notification_pending(&self, session_id: &str, pending: bool) -> Result<()> {
        let session_id = session_id.to_string();
        self.run(move |db| {
            self::update_session(db, &session_id, |session| {
                session.notification_pending = pending;
            })
        })
        .await
    }

    pub async fn pending_notification_sessions(&self) -> Result<Vec<SessionRecord>> {
        self.run(move |db| {
            let read = db.begin_read()?;
            let table = read.open_table(SESSIONS)?;
            let mut sessions = Vec::new();
            for entry in table.iter()? {
                let (_, value) = entry?;
                let session: SessionRecord = decode(value.value())?;
                if session.notification_pending {
                    sessions.push(session);
                }
            }
            sessions.sort_by_key(|session| session.updated_at);
            Ok(sessions)
        })
        .await
    }

    pub async fn set_conversation_session(
        &self,
        conversation: Conversation,
        session_id: &str,
    ) -> Result<()> {
        let conversation_key = conversation_key(conversation.chat_id, conversation.thread_id);
        let session_id = session_id.to_string();
        self.run(move |db| {
            let write = db.begin_write()?;
            {
                let mut conversations = write.open_table(CONVERSATIONS)?;
                let mut sessions = write.open_table(SESSION_CONVERSATIONS)?;
                let mut homes = write.open_table(SESSION_HOMES)?;
                let mut messages = write.open_table(TELEGRAM_MESSAGES)?;
                if let Some(value) = conversations.get(conversation_key.as_str())? {
                    let previous = String::from_utf8(value.value().to_vec())
                        .context("conversation session is not valid UTF-8")?;
                    sessions.remove(previous.as_str())?;
                }
                conversations.insert(conversation_key.as_str(), session_id.as_bytes())?;
                let bytes = encode(&conversation)?;
                sessions.insert(session_id.as_str(), bytes.as_slice())?;
                homes.insert(session_id.as_str(), conversation.chat_id)?;
                if let Some(thread_id) = conversation.thread_id {
                    let root_key = telegram_message_key(conversation.chat_id, thread_id);
                    let root = TelegramMessageRecord {
                        session_id: session_id.clone(),
                        kind: "topic".to_string(),
                        created_at: now(),
                    };
                    let bytes = encode(&root)?;
                    messages.insert(root_key.as_str(), bytes.as_slice())?;
                }
            }
            write.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn conversation_session(&self, conversation: Conversation) -> Result<Option<String>> {
        let conversation_key = conversation_key(conversation.chat_id, conversation.thread_id);
        self.run(move |db| {
            let read = db.begin_read()?;
            let table = read.open_table(CONVERSATIONS)?;
            match table.get(conversation_key.as_str())? {
                Some(value) => Ok(Some(
                    String::from_utf8(value.value().to_vec())
                        .context("conversation session is not valid UTF-8")?,
                )),
                None => Ok(None),
            }
        })
        .await
    }

    pub async fn session_home(&self, session_id: &str) -> Result<Option<i64>> {
        let session_id = session_id.to_string();
        self.run(move |db| {
            let read = db.begin_read()?;
            let table = read.open_table(SESSION_HOMES)?;
            Ok(table.get(session_id.as_str())?.map(|value| value.value()))
        })
        .await
    }

    pub async fn set_session_home(&self, session_id: &str, chat_id: i64) -> Result<()> {
        let session_id = session_id.to_string();
        self.run(move |db| {
            let write = db.begin_write()?;
            {
                let mut table = write.open_table(SESSION_HOMES)?;
                table.insert(session_id.as_str(), chat_id)?;
            }
            write.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn set_topic_closed(&self, session_id: &str, closed: bool) -> Result<()> {
        let session_id = session_id.to_string();
        self.run(move |db| update_session(db, &session_id, |session| session.topic_closed = closed))
            .await
    }

    pub async fn remove_session_notifications(&self, session_id: &str) -> Result<()> {
        let session_id = session_id.to_string();
        self.run(move |db| {
            let write = db.begin_write()?;
            {
                let mut table = write.open_table(NOTIFICATION_OUTBOX)?;
                let keys = table
                    .iter()?
                    .filter_map(|entry| {
                        entry
                            .ok()
                            .map(|(key, value)| (key.value().to_string(), value.value().to_vec()))
                    })
                    .filter(|(_, value)| {
                        decode::<NotificationOutboxItem>(value)
                            .map(|item| item.session_id == session_id)
                            .unwrap_or(false)
                    })
                    .map(|(key, _)| key)
                    .collect::<Vec<_>>();
                for key in keys {
                    table.remove(key.as_str())?;
                }
            }
            write.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn conversation_for_session(&self, session_id: &str) -> Result<Option<Conversation>> {
        let session_id = session_id.to_string();
        self.run(move |db| {
            let read = db.begin_read()?;
            let table = read.open_table(SESSION_CONVERSATIONS)?;
            match table.get(session_id.as_str())? {
                Some(value) => Ok(Some(decode(value.value())?)),
                None => Ok(None),
            }
        })
        .await
    }

    pub async fn clear_session_conversation(&self, session_id: &str) -> Result<()> {
        let session_id = session_id.to_string();
        self.run(move |db| {
            let write = db.begin_write()?;
            {
                let mut sessions = write.open_table(SESSION_CONVERSATIONS)?;
                let conversation = sessions
                    .get(session_id.as_str())?
                    .map(|value| decode::<Conversation>(value.value()))
                    .transpose()?;
                sessions.remove(session_id.as_str())?;
                if let Some(conversation) = conversation {
                    let key = conversation_key(conversation.chat_id, conversation.thread_id);
                    let mut conversations = write.open_table(CONVERSATIONS)?;
                    let matches = match conversations.get(key.as_str())? {
                        Some(value) => {
                            std::str::from_utf8(value.value())
                                .context("conversation session is not valid UTF-8")?
                                == session_id
                        }
                        None => false,
                    };
                    if matches {
                        conversations.remove(key.as_str())?;
                    }
                    if let Some(thread_id) = conversation.thread_id {
                        let root_key = telegram_message_key(conversation.chat_id, thread_id);
                        let mut messages = write.open_table(TELEGRAM_MESSAGES)?;
                        let matches = match messages.get(root_key.as_str())? {
                            Some(value) => {
                                decode::<TelegramMessageRecord>(value.value())?.session_id
                                    == session_id
                            }
                            None => false,
                        };
                        if matches {
                            messages.remove(root_key.as_str())?;
                        }
                    }
                }
            }
            write.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn pending_request_count(&self, conversation: Conversation) -> Result<usize> {
        self.run(move |db| {
            let read = db.begin_read()?;
            let table = read.open_table(PENDING)?;
            let mut count = 0;
            for entry in table.iter()? {
                let (_, value) = entry?;
                let record: PendingRequest = decode(value.value())?;
                if record.chat_id == Some(conversation.chat_id)
                    && record.thread_id == conversation.thread_id
                {
                    count += 1;
                }
            }
            Ok(count)
        })
        .await
    }

    pub async fn store_telegram_message(
        &self,
        chat_id: i64,
        message_id: i32,
        session_id: &str,
        kind: &str,
    ) -> Result<()> {
        let key = telegram_message_key(chat_id, message_id);
        let session_id = session_id.to_string();
        let kind = kind.to_string();
        self.run(move |db| {
            let write = db.begin_write()?;
            {
                let mut table = write.open_table(TELEGRAM_MESSAGES)?;
                let record = TelegramMessageRecord {
                    session_id,
                    kind,
                    created_at: now(),
                };
                let bytes = encode(&record)?;
                table.insert(key.as_str(), bytes.as_slice())?;
            }
            write.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn session_for_telegram_message(
        &self,
        chat_id: i64,
        message_id: i32,
    ) -> Result<Option<String>> {
        let key = telegram_message_key(chat_id, message_id);
        self.run(move |db| {
            let read = db.begin_read()?;
            let table = read.open_table(TELEGRAM_MESSAGES)?;
            match table.get(key.as_str())? {
                Some(value) => {
                    let record: TelegramMessageRecord = decode(value.value())?;
                    Ok(Some(record.session_id))
                }
                None => Ok(None),
            }
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn add_pending_request(
        &self,
        request_id: &str,
        kind: &str,
        session_id: &str,
        chat_id: Option<i64>,
        thread_id: Option<i32>,
        message_id: Option<i32>,
        payload: Option<&str>,
    ) -> Result<()> {
        let request_id = request_id.to_string();
        let kind = kind.to_string();
        let session_id = session_id.to_string();
        let payload = payload.map(ToString::to_string);
        self.run(move |db| {
            let chat_id = chat_id.unwrap_or(0);
            let write = db.begin_write()?;
            {
                let mut table = write.open_table(PENDING)?;
                let record = PendingRequest {
                    request_id: request_id.clone(),
                    kind,
                    session_id,
                    chat_id: Some(chat_id),
                    thread_id,
                    message_id,
                    payload,
                    created_at: now(),
                    answers: Vec::new(),
                    step: 0,
                };
                let key = pending_key(&request_id, chat_id, thread_id);
                let bytes = encode(&record)?;
                table.insert(key.as_str(), bytes.as_slice())?;
            }
            write.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn list_pending_requests(&self) -> Result<Vec<PendingRequest>> {
        self.run(move |db| {
            let read = db.begin_read()?;
            let table = read.open_table(PENDING)?;
            let mut requests = Vec::new();
            for entry in table.iter()? {
                let (_, value) = entry?;
                requests.push(decode::<PendingRequest>(value.value())?);
            }
            Ok(requests)
        })
        .await
    }

    pub async fn get_pending_request(
        &self,
        conversation: Conversation,
        request_id: &str,
    ) -> Result<Option<PendingRequest>> {
        let key = pending_key(request_id, conversation.chat_id, conversation.thread_id);
        self.run(move |db| {
            let read = db.begin_read()?;
            let table = read.open_table(PENDING)?;
            match table.get(key.as_str())? {
                Some(value) => Ok(Some(decode(value.value())?)),
                None => Ok(None),
            }
        })
        .await
    }

    pub async fn pending_request_for_message(
        &self,
        conversation: Conversation,
        message_id: i32,
    ) -> Result<Option<PendingRequest>> {
        self.run(move |db| {
            let read = db.begin_read()?;
            let table = read.open_table(PENDING)?;
            let mut found: Option<PendingRequest> = None;
            for entry in table.iter()? {
                let (_, value) = entry?;
                let record: PendingRequest = decode(value.value())?;
                if record.chat_id == Some(conversation.chat_id)
                    && record.thread_id == conversation.thread_id
                    && record.message_id == Some(message_id)
                    && found
                        .as_ref()
                        .map(|current| record.created_at > current.created_at)
                        .unwrap_or(true)
                {
                    found = Some(record);
                }
            }
            Ok(found)
        })
        .await
    }

    pub async fn set_pending_progress(
        &self,
        conversation: Conversation,
        request_id: &str,
        answers: Vec<Vec<String>>,
        step: usize,
        message_id: Option<i32>,
    ) -> Result<()> {
        let key = pending_key(request_id, conversation.chat_id, conversation.thread_id);
        self.run(move |db| {
            let write = db.begin_write()?;
            {
                let mut table = write.open_table(PENDING)?;
                let mut record = {
                    let Some(value) = table.get(key.as_str())? else {
                        return Ok(());
                    };
                    decode::<PendingRequest>(value.value())?
                };
                record.answers = answers;
                record.step = step;
                if message_id.is_some() {
                    record.message_id = message_id;
                }
                record.created_at = now();
                let bytes = encode(&record)?;
                table.insert(key.as_str(), bytes.as_slice())?;
            }
            write.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn remove_pending_request(&self, request_id: &str) -> Result<()> {
        let request_id = request_id.to_string();
        self.run(move |db| {
            let prefix = format!("{request_id}{SEPARATOR}");
            let write = db.begin_write()?;
            {
                let mut table = write.open_table(PENDING)?;
                let keys = table
                    .iter()?
                    .filter_map(|entry| entry.ok().map(|(key, _)| key.value().to_string()))
                    .filter(|key| key.starts_with(&prefix))
                    .collect::<Vec<_>>();
                for key in keys {
                    table.remove(key.as_str())?;
                }
            }
            write.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn is_processed_update(&self, update_id: i64) -> Result<bool> {
        self.run(move |db| {
            let read = db.begin_read()?;
            let table = read.open_table(PROCESSED)?;
            Ok(table.get(update_id)?.is_some())
        })
        .await
    }

    pub async fn mark_update(&self, update_id: i64) -> Result<()> {
        self.run(move |db| {
            let write = db.begin_write()?;
            {
                let mut table = write.open_table(PROCESSED)?;
                table.insert(update_id, ())?;
            }
            write.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn enqueue_outbox(&self, session_id: &str, text: &str) -> Result<()> {
        let session_id = session_id.to_string();
        let text = text.to_string();
        self.run(move |db| {
            let write = db.begin_write()?;
            let id;
            {
                let mut kv = write.open_table(KV)?;
                let next = kv
                    .get("outbox_seq")?
                    .and_then(|value| {
                        std::str::from_utf8(value.value())
                            .ok()
                            .and_then(|value| value.parse::<u64>().ok())
                    })
                    .unwrap_or(0)
                    + 1;
                let next_bytes = next.to_string();
                kv.insert("outbox_seq", next_bytes.as_bytes())?;
                id = next as i64;
            }
            {
                let mut table = write.open_table(OUTBOX)?;
                let item = OutboxItem {
                    id,
                    session_id,
                    text,
                    attempts: 0,
                    next_attempt_at: 0,
                    last_error: None,
                };
                let bytes = encode(&item)?;
                table.insert(id, bytes.as_slice())?;
            }
            write.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn list_outbox(&self, limit: usize) -> Result<Vec<OutboxItem>> {
        self.run(move |db| {
            let read = db.begin_read()?;
            let table = read.open_table(OUTBOX)?;
            let mut items = Vec::new();
            for entry in table.iter()? {
                let (_, value) = entry?;
                items.push(decode::<OutboxItem>(value.value())?);
            }
            items.sort_by_key(|item| item.id);
            items.truncate(limit);
            Ok(items)
        })
        .await
    }

    pub async fn list_due_outbox(&self, limit: usize) -> Result<Vec<OutboxItem>> {
        let now = now();
        self.run(move |db| {
            let read = db.begin_read()?;
            let table = read.open_table(OUTBOX)?;
            let mut items = Vec::new();
            for entry in table.iter()? {
                let (_, value) = entry?;
                let item: OutboxItem = decode(value.value())?;
                if item.next_attempt_at <= now {
                    items.push(item);
                }
            }
            items.sort_by_key(|item| item.id);
            items.truncate(limit);
            Ok(items)
        })
        .await
    }

    pub async fn remove_outbox(&self, id: i64) -> Result<()> {
        self.run(move |db| {
            let write = db.begin_write()?;
            {
                let mut table = write.open_table(OUTBOX)?;
                table.remove(id)?;
            }
            write.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn increment_outbox_attempts(&self, id: i64, error: &str) -> Result<()> {
        let error = error.to_string();
        self.run(move |db| {
            let write = db.begin_write()?;
            {
                let mut table = write.open_table(OUTBOX)?;
                let item = table
                    .get(id)?
                    .map(|value| decode::<OutboxItem>(value.value()))
                    .transpose()?;
                if let Some(mut item) = item {
                    item.attempts += 1;
                    let delay = (5 * 2_i64.pow(item.attempts.min(6) as u32)).min(300);
                    item.next_attempt_at = now() + delay;
                    item.last_error = Some(error.clone());
                    let bytes = encode(&item)?;
                    table.insert(id, bytes.as_slice())?;
                }
            }
            write.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn retry_outbox(&self, session_id: &str) -> Result<usize> {
        let session_id = session_id.to_string();
        self.run(move |db| {
            let write = db.begin_write()?;
            let retried = {
                let mut table = write.open_table(OUTBOX)?;
                let ids = table
                    .iter()?
                    .filter_map(|entry| entry.ok().map(|(key, _)| key.value()))
                    .collect::<Vec<_>>();
                let mut retried = 0;
                for id in ids {
                    let item = table
                        .get(id)?
                        .map(|value| decode::<OutboxItem>(value.value()))
                        .transpose()?;
                    let Some(mut item) = item else {
                        continue;
                    };
                    if item.session_id != session_id {
                        continue;
                    }
                    item.attempts = 0;
                    item.next_attempt_at = 0;
                    item.last_error = None;
                    let bytes = encode(&item)?;
                    table.insert(id, bytes.as_slice())?;
                    retried += 1;
                }
                retried
            };
            write.commit()?;
            Ok(retried)
        })
        .await
    }

    pub async fn enqueue_notification(
        &self,
        notification: NewNotification<'_>,
    ) -> Result<(String, bool)> {
        let NewNotification {
            chat_id,
            thread_id,
            session_id,
            message_id,
            kind,
            text,
            markup,
            payload,
        } = notification;
        let key = notification_key(chat_id, thread_id, session_id, message_id);
        let item = NotificationOutboxItem {
            key: key.clone(),
            chat_id,
            thread_id,
            session_id: session_id.to_string(),
            message_id: message_id.to_string(),
            kind: kind.to_string(),
            text: text.to_string(),
            markup: markup.map(ToString::to_string),
            payload: payload.map(ToString::to_string),
            attempts: 0,
            next_attempt_at: now() + 30,
            created_at: now(),
        };
        let created = self
            .run(move |db| {
                let write = db.begin_write()?;
                let created = {
                    let mut table = write.open_table(NOTIFICATION_OUTBOX)?;
                    if table.get(item.key.as_str())?.is_some() {
                        false
                    } else {
                        let bytes = encode(&item)?;
                        table.insert(item.key.as_str(), bytes.as_slice())?;
                        true
                    }
                };
                write.commit()?;
                Ok(created)
            })
            .await?;
        Ok((key, created))
    }

    pub async fn list_notifications(&self, limit: usize) -> Result<Vec<NotificationOutboxItem>> {
        self.run(move |db| {
            let read = db.begin_read()?;
            let table = read.open_table(NOTIFICATION_OUTBOX)?;
            let mut items = Vec::new();
            for entry in table.iter()? {
                let (_, value) = entry?;
                items.push(decode::<NotificationOutboxItem>(value.value())?);
            }
            items.sort_by_key(|item| (item.next_attempt_at, item.created_at));
            items.truncate(limit);
            Ok(items)
        })
        .await
    }

    pub async fn remove_notification(&self, key: &str) -> Result<()> {
        let key = key.to_string();
        self.run(move |db| {
            let write = db.begin_write()?;
            {
                let mut table = write.open_table(NOTIFICATION_OUTBOX)?;
                table.remove(key.as_str())?;
            }
            write.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn remove_notifications_by_kind(&self, kind: &str) -> Result<()> {
        let kind = kind.to_string();
        self.run(move |db| {
            let write = db.begin_write()?;
            {
                let mut table = write.open_table(NOTIFICATION_OUTBOX)?;
                let keys = table
                    .iter()?
                    .filter_map(|entry| {
                        entry
                            .ok()
                            .map(|(key, value)| (key.value().to_string(), value.value().to_vec()))
                    })
                    .filter(|(_, value)| {
                        decode::<NotificationOutboxItem>(value)
                            .map(|item| item.kind == kind)
                            .unwrap_or(false)
                    })
                    .map(|(key, _)| key)
                    .collect::<Vec<_>>();
                for key in keys {
                    table.remove(key.as_str())?;
                }
            }
            write.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn increment_notification_attempts(&self, key: &str) -> Result<i64> {
        let key = key.to_string();
        self.run(move |db| {
            let write = db.begin_write()?;
            let attempts = {
                let mut table = write.open_table(NOTIFICATION_OUTBOX)?;
                let item = table
                    .get(key.as_str())?
                    .map(|value| decode::<NotificationOutboxItem>(value.value()))
                    .transpose()?;
                match item {
                    Some(mut item) => {
                        item.attempts += 1;
                        let delay = (5 * 2_i64.pow(item.attempts.min(6) as u32)).min(300);
                        item.next_attempt_at = now() + delay;
                        let attempts = item.attempts;
                        let bytes = encode(&item)?;
                        table.insert(key.as_str(), bytes.as_slice())?;
                        attempts
                    }
                    None => 0,
                }
            };
            write.commit()?;
            Ok(attempts)
        })
        .await
    }

    #[cfg(test)]
    pub async fn force_notification_due(&self, key: &str) -> Result<()> {
        let key = key.to_string();
        self.run(move |db| {
            let write = db.begin_write()?;
            {
                let mut table = write.open_table(NOTIFICATION_OUTBOX)?;
                let item = table
                    .get(key.as_str())?
                    .map(|value| decode::<NotificationOutboxItem>(value.value()))
                    .transpose()?;
                if let Some(mut item) = item {
                    item.next_attempt_at = 0;
                    let bytes = encode(&item)?;
                    table.insert(key.as_str(), bytes.as_slice())?;
                }
            }
            write.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn record_dead_notification(
        &self,
        item: &NotificationOutboxItem,
        reason: &str,
    ) -> Result<()> {
        let record = DeadNotification {
            chat_id: item.chat_id,
            thread_id: item.thread_id,
            session_id: item.session_id.clone(),
            message_id: item.message_id.clone(),
            kind: item.kind.clone(),
            attempts: item.attempts,
            reason: reason.to_string(),
            created_at: item.created_at,
            dropped_at: now(),
        };
        self.run(move |db| {
            let write = db.begin_write()?;
            let id = {
                let mut kv = write.open_table(KV)?;
                let next = kv
                    .get("notification_dead_seq")?
                    .and_then(|value| {
                        std::str::from_utf8(value.value())
                            .ok()
                            .and_then(|value| value.parse::<u64>().ok())
                    })
                    .unwrap_or(0)
                    + 1;
                let next_bytes = next.to_string();
                kv.insert("notification_dead_seq", next_bytes.as_bytes())?;
                next as i64
            };
            {
                let mut table = write.open_table(NOTIFICATION_DEAD)?;
                let bytes = encode(&record)?;
                table.insert(id, bytes.as_slice())?;
                let mut keys = table
                    .iter()?
                    .filter_map(|entry| entry.ok().map(|(key, _)| key.value()))
                    .collect::<Vec<_>>();
                keys.sort_unstable();
                let excess = keys.len().saturating_sub(MAX_DEAD_NOTIFICATIONS);
                for key in keys.into_iter().take(excess) {
                    table.remove(key)?;
                }
            }
            write.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn list_dead_notifications(&self, limit: usize) -> Result<Vec<DeadNotification>> {
        self.run(move |db| {
            let read = db.begin_read()?;
            let table = read.open_table(NOTIFICATION_DEAD)?;
            let mut items = Vec::new();
            for entry in table.iter()? {
                let (_, value) = entry?;
                items.push(decode::<DeadNotification>(value.value())?);
            }
            items.sort_by_key(|item| std::cmp::Reverse(item.dropped_at));
            items.truncate(limit);
            Ok(items)
        })
        .await
    }
}

fn notification_key(
    chat_id: i64,
    thread_id: Option<i32>,
    session_id: &str,
    message_id: &str,
) -> String {
    let thread_id = thread_id
        .map(|thread_id| thread_id.to_string())
        .unwrap_or_default();
    format!("{chat_id}{SEPARATOR}{thread_id}{SEPARATOR}{session_id}{SEPARATOR}{message_id}")
}

fn initialize(db: &Database) -> Result<()> {
    let write = db.begin_write()?;
    {
        let _ = write.open_table(KV)?;
        let _ = write.open_table(BINDINGS)?;
        let _ = write.open_table(PAIRING)?;
        let _ = write.open_table(SESSIONS)?;
        let _ = write.open_table(CONVERSATIONS)?;
        let _ = write.open_table(SESSION_CONVERSATIONS)?;
        let _ = write.open_table(SESSION_HOMES)?;
        let _ = write.open_table(TELEGRAM_MESSAGES)?;
        let _ = write.open_table(PENDING)?;
        let _ = write.open_table(PROCESSED)?;
        let _ = write.open_table(OUTBOX)?;
        let _ = write.open_table(NOTIFICATION_OUTBOX)?;
        let _ = write.open_table(NOTIFICATION_DEAD)?;
    }
    migrate_active_sessions(&write)?;
    migrate_pending_requests(&write)?;
    migrate_session_homes(&write)?;
    migrate_conversation_roots(&write)?;
    write.commit()?;
    Ok(())
}

fn migrate_conversation_roots(write: &redb::WriteTransaction) -> Result<()> {
    let mut roots = Vec::new();
    {
        let conversations = write.open_table(CONVERSATIONS)?;
        let sessions = write.open_table(SESSION_CONVERSATIONS)?;
        for entry in sessions.iter()? {
            let (session_id, value) = entry?;
            let session_id = session_id.value().to_string();
            let conversation: Conversation = decode(value.value())?;
            let Some(thread_id) = conversation.thread_id else {
                continue;
            };
            let key = conversation_key(conversation.chat_id, Some(thread_id));
            let matches = match conversations.get(key.as_str())? {
                Some(value) => {
                    std::str::from_utf8(value.value())
                        .context("conversation session is not valid UTF-8")?
                        == session_id
                }
                None => false,
            };
            if matches {
                roots.push((conversation.chat_id, thread_id, session_id));
            }
        }
    }
    if roots.is_empty() {
        return Ok(());
    }

    let mut messages = write.open_table(TELEGRAM_MESSAGES)?;
    for (chat_id, thread_id, session_id) in roots {
        let root_key = telegram_message_key(chat_id, thread_id);
        let root = TelegramMessageRecord {
            session_id,
            kind: "topic".to_string(),
            created_at: now(),
        };
        let bytes = encode(&root)?;
        messages.insert(root_key.as_str(), bytes.as_slice())?;
    }
    Ok(())
}

fn migrate_session_homes(write: &redb::WriteTransaction) -> Result<()> {
    let mut homes = Vec::new();
    {
        let sessions = write.open_table(SESSION_CONVERSATIONS)?;
        for entry in sessions.iter()? {
            let (key, value) = entry?;
            let conversation: Conversation = decode(value.value())?;
            homes.push((key.value().to_string(), conversation.chat_id));
        }
    }
    if homes.is_empty() {
        return Ok(());
    }
    let mut table = write.open_table(SESSION_HOMES)?;
    for (session_id, chat_id) in homes {
        table.insert(session_id.as_str(), chat_id)?;
    }
    Ok(())
}

fn migrate_pending_requests(write: &redb::WriteTransaction) -> Result<()> {
    let mut updates = Vec::new();
    {
        let table = write.open_table(PENDING)?;
        for entry in table.iter()? {
            let (key, value) = entry?;
            let key = key.value().to_string();
            let record: PendingRequest = decode(value.value())?;
            let new_key = pending_key(
                &record.request_id,
                record.chat_id.unwrap_or(0),
                record.thread_id,
            );
            if key != new_key {
                updates.push((key, new_key, value.value().to_vec()));
            }
        }
    }
    if updates.is_empty() {
        return Ok(());
    }

    let mut table = write.open_table(PENDING)?;
    for (old_key, new_key, bytes) in updates {
        table.remove(old_key.as_str())?;
        table.insert(new_key.as_str(), bytes.as_slice())?;
    }
    Ok(())
}

fn migrate_active_sessions(write: &redb::WriteTransaction) -> Result<()> {
    let mut active = Vec::new();
    {
        let kv = write.open_table(KV)?;
        for entry in kv.iter()? {
            let (key, value) = entry?;
            let key = key.value().to_string();
            let Some(chat_id) = key.strip_prefix("active_session:") else {
                continue;
            };
            let Ok(chat_id) = chat_id.parse::<i64>() else {
                continue;
            };
            let Ok(session_id) = std::str::from_utf8(value.value()) else {
                continue;
            };
            active.push((key, chat_id, session_id.to_string()));
        }
    }
    if active.is_empty() {
        return Ok(());
    }

    let mut kv = write.open_table(KV)?;
    let mut conversations = write.open_table(CONVERSATIONS)?;
    let mut sessions = write.open_table(SESSION_CONVERSATIONS)?;
    for (key, chat_id, session_id) in active {
        let conversation = Conversation {
            chat_id,
            thread_id: None,
        };
        conversations.insert(
            conversation_key(chat_id, None).as_str(),
            session_id.as_bytes(),
        )?;
        let bytes = encode(&conversation)?;
        sessions.insert(session_id.as_str(), bytes.as_slice())?;
        kv.remove(key.as_str())?;
    }
    Ok(())
}

fn update_session<F>(db: &Database, session_id: &str, mut update: F) -> Result<()>
where
    F: FnMut(&mut SessionRecord),
{
    let write = db.begin_write()?;
    {
        let mut table = write.open_table(SESSIONS)?;
        let keys = table
            .iter()?
            .filter_map(|entry| entry.ok().map(|(key, _)| key.value().to_string()))
            .filter(|key| key.ends_with(&format!("{SEPARATOR}{session_id}")))
            .collect::<Vec<_>>();
        for key in keys {
            let Some(value) = table.get(key.as_str())? else {
                continue;
            };
            let mut session: SessionRecord = decode(value.value())?;
            drop(value);
            update(&mut session);
            session.updated_at = now();
            let bytes = encode(&session)?;
            table.insert(key.as_str(), bytes.as_slice())?;
        }
    }
    write.commit()?;
    Ok(())
}

fn session_activity_at(session: &SessionRecord) -> i64 {
    // `last_active_at` comes from opencode and is in milliseconds, while
    // `updated_at` is written by `now()` in seconds. Normalize the fallback so
    // legacy rows without an activity timestamp are not pushed to the bottom of
    // the list just because the units differ.
    if session.last_active_at > 0 {
        session.last_active_at
    } else {
        session.updated_at.saturating_mul(1000)
    }
}

fn binding_key(instance_id: &str, chat_id: i64) -> String {
    format!("{instance_id}{SEPARATOR}{chat_id}")
}

fn session_key(instance_id: &str, session_id: &str) -> String {
    format!("{instance_id}{SEPARATOR}{session_id}")
}

fn telegram_message_key(chat_id: i64, message_id: i32) -> String {
    format!("{chat_id}{SEPARATOR}{message_id}")
}

fn pending_key(request_id: &str, chat_id: i64, thread_id: Option<i32>) -> String {
    let thread_id = thread_id
        .map(|thread_id| thread_id.to_string())
        .unwrap_or_default();
    format!("{request_id}{SEPARATOR}{chat_id}{SEPARATOR}{thread_id}")
}

fn conversation_key(chat_id: i64, thread_id: Option<i32>) -> String {
    match thread_id {
        Some(thread_id) => format!("conversation:{chat_id}:{thread_id}"),
        None => format!("conversation:{chat_id}"),
    }
}

fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(value)?)
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    Ok(serde_json::from_slice(bytes)?)
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn temp_db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("state.redb")).unwrap();
        (dir, db)
    }

    fn session(instance_id: &str, session_id: &str) -> SessionRecord {
        SessionRecord {
            instance_id: instance_id.to_string(),
            session_id: session_id.to_string(),
            title: "Title".to_string(),
            directory: "/tmp".to_string(),
            project_id: None,
            parent_id: None,
            state: "busy".to_string(),
            last_assistant_message_id: None,
            last_notified_message_id: None,
            notification_pending: false,
            muted: false,
            topic_closed: false,
            last_active_at: 0,
            updated_at: 0,
        }
    }

    #[tokio::test]
    async fn binds_and_consumes_pairing_codes() {
        let (_dir, db) = temp_db().await;
        let instance = db.get_or_create_instance_id(None).await.unwrap();
        db.create_pairing_code(&instance, "hash", now() + 60)
            .await
            .unwrap();

        let consumed = db.consume_pairing_code("hash").await.unwrap();
        assert_eq!(consumed.as_deref(), Some(instance.as_str()));
        assert!(db.consume_pairing_code("hash").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn session_roundtrip() {
        let (_dir, db) = temp_db().await;
        db.upsert_session(&session("i", "ses_1")).await.unwrap();
        let loaded = db.get_session("i", "ses_1").await.unwrap().unwrap();
        assert_eq!(loaded.title, "Title");
        assert_eq!(loaded.state, "busy");
    }

    #[tokio::test]
    async fn conversation_binding_roundtrip() {
        let (_dir, db) = temp_db().await;
        let conversation = Conversation {
            chat_id: 7,
            thread_id: Some(42),
        };
        assert_eq!(db.conversation_session(conversation).await.unwrap(), None);
        db.set_conversation_session(conversation, "ses_1")
            .await
            .unwrap();
        assert_eq!(
            db.conversation_session(conversation).await.unwrap(),
            Some("ses_1".to_string())
        );
        assert_eq!(
            db.conversation_for_session("ses_1").await.unwrap(),
            Some(conversation)
        );
        assert_eq!(
            db.session_for_telegram_message(7, 42).await.unwrap(),
            Some("ses_1".to_string())
        );

        db.clear_session_conversation("ses_1").await.unwrap();
        assert_eq!(db.conversation_session(conversation).await.unwrap(), None);
        assert_eq!(db.session_for_telegram_message(7, 42).await.unwrap(), None);
    }

    #[tokio::test]
    async fn rebinding_a_topic_updates_the_root_message_link() {
        let (_dir, db) = temp_db().await;
        let conversation = Conversation {
            chat_id: 7,
            thread_id: Some(42),
        };
        db.set_conversation_session(conversation, "ses_1")
            .await
            .unwrap();
        db.set_conversation_session(conversation, "ses_2")
            .await
            .unwrap();
        assert_eq!(
            db.session_for_telegram_message(7, 42).await.unwrap(),
            Some("ses_2".to_string())
        );

        db.clear_session_conversation("ses_2").await.unwrap();
        assert_eq!(db.session_for_telegram_message(7, 42).await.unwrap(), None);
    }

    #[tokio::test]
    async fn rebinding_conversation_replaces_session_reverse_mapping() {
        let (_dir, db) = temp_db().await;
        let conversation = Conversation {
            chat_id: 7,
            thread_id: None,
        };
        db.set_conversation_session(conversation, "ses_1")
            .await
            .unwrap();
        db.set_conversation_session(conversation, "ses_2")
            .await
            .unwrap();
        assert_eq!(
            db.conversation_session(conversation).await.unwrap(),
            Some("ses_2".to_string())
        );
        assert_eq!(db.conversation_for_session("ses_1").await.unwrap(), None);
        assert_eq!(
            db.conversation_for_session("ses_2").await.unwrap(),
            Some(conversation)
        );

        db.clear_session_conversation("ses_2").await.unwrap();
        assert_eq!(db.conversation_session(conversation).await.unwrap(), None);
        assert_eq!(db.conversation_for_session("ses_2").await.unwrap(), None);
    }

    #[tokio::test]
    async fn conversation_binding_sets_the_session_home() {
        let (_dir, db) = temp_db().await;
        let conversation = Conversation {
            chat_id: 1,
            thread_id: Some(5),
        };
        db.set_conversation_session(conversation, "ses_1")
            .await
            .unwrap();
        assert_eq!(db.session_home("ses_1").await.unwrap(), Some(1));

        let other_chat = Conversation {
            chat_id: 2,
            thread_id: Some(7),
        };
        db.set_conversation_session(other_chat, "ses_1")
            .await
            .unwrap();
        assert_eq!(db.session_home("ses_1").await.unwrap(), Some(2));
    }

    #[tokio::test]
    async fn topic_closed_and_notification_cleanup() {
        let (_dir, db) = temp_db().await;
        db.upsert_session(&session("i", "ses_1")).await.unwrap();
        db.set_topic_closed("ses_1", true).await.unwrap();
        assert!(
            db.get_session("i", "ses_1")
                .await
                .unwrap()
                .unwrap()
                .topic_closed
        );

        for session_id in ["ses_1", "ses_2"] {
            db.enqueue_notification(NewNotification {
                chat_id: 1,
                thread_id: Some(5),
                session_id,
                message_id: "msg_1",
                kind: "completion",
                text: "done",
                markup: None,
                payload: None,
            })
            .await
            .unwrap();
        }
        db.remove_session_notifications("ses_1").await.unwrap();
        let items = db.list_notifications(10).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].session_id, "ses_2");
    }

    #[tokio::test]
    async fn list_sessions_page_orders_and_skips_deleted() {
        let (_dir, db) = temp_db().await;
        db.run(|db| {
            let write = db.begin_write()?;
            {
                let mut table = write.open_table(SESSIONS)?;
                for (index, session_id) in ["ses_1", "ses_2", "ses_3"].iter().enumerate() {
                    let mut record = session("i", session_id);
                    record.updated_at = index as i64;
                    let key = session_key("i", session_id);
                    let bytes = encode(&record)?;
                    table.insert(key.as_str(), bytes.as_slice())?;
                }
            }
            write.commit()?;
            Ok(())
        })
        .await
        .unwrap();
        db.update_state("ses_2", "deleted").await.unwrap();

        let page = db.list_sessions_page("i", 0, 2).await.unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].session_id, "ses_3");
        assert_eq!(page[1].session_id, "ses_1");

        let next = db.list_sessions_page("i", 2, 2).await.unwrap();
        assert!(next.is_empty());
    }

    #[tokio::test]
    async fn list_sessions_page_orders_missing_activity_with_updated_at() {
        let (_dir, db) = temp_db().await;
        // `last_active_at` is in milliseconds, `updated_at` is in seconds.
        // A record without opencode activity must not rank below every record
        // that has one just because the units differ.
        let mut active = session("i", "ses_active");
        active.last_active_at = 1_700_000_000_000;
        active.updated_at = 1_600_000_000;

        let mut legacy = session("i", "ses_legacy");
        legacy.last_active_at = 0;
        legacy.updated_at = 1_800_000_000;

        db.upsert_session(&active).await.unwrap();
        db.upsert_session(&legacy).await.unwrap();

        let page = db.list_sessions_page("i", 0, 2).await.unwrap();
        let ids = page
            .into_iter()
            .map(|session| session.session_id)
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["ses_legacy", "ses_active"]);
    }

    #[tokio::test]
    async fn list_sessions_page_orders_by_last_activity() {
        let (_dir, db) = temp_db().await;
        db.run(|db| {
            let write = db.begin_write()?;
            {
                let mut table = write.open_table(SESSIONS)?;
                for (index, session_id) in ["ses_1", "ses_2", "ses_3"].iter().enumerate() {
                    let mut record = session("i", session_id);
                    record.updated_at = 100 - index as i64;
                    record.last_active_at = index as i64 + 1;
                    let key = session_key("i", session_id);
                    let bytes = encode(&record)?;
                    table.insert(key.as_str(), bytes.as_slice())?;
                }
            }
            write.commit()?;
            Ok(())
        })
        .await
        .unwrap();

        let page = db.list_sessions_page("i", 0, 3).await.unwrap();
        let ids = page
            .into_iter()
            .map(|session| session.session_id)
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["ses_3", "ses_2", "ses_1"]);
    }

    #[tokio::test]
    async fn migrates_active_session_to_conversation_binding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.redb");
        {
            let db = Db::open(&path).unwrap();
            db.run(|db| {
                let write = db.begin_write()?;
                {
                    let mut kv = write.open_table(KV)?;
                    kv.insert("active_session:7", b"ses_1".as_slice())?;
                }
                write.commit()?;
                Ok(())
            })
            .await
            .unwrap();
        }

        let db = Db::open(&path).unwrap();
        let conversation = Conversation {
            chat_id: 7,
            thread_id: None,
        };
        assert_eq!(
            db.conversation_session(conversation).await.unwrap(),
            Some("ses_1".to_string())
        );
        assert_eq!(
            db.conversation_for_session("ses_1").await.unwrap(),
            Some(conversation)
        );
    }

    #[tokio::test]
    async fn migrates_topic_root_message_links() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.redb");
        {
            let db = Db::open(&path).unwrap();
            db.run(|db| {
                let write = db.begin_write()?;
                {
                    let conversation = Conversation {
                        chat_id: 7,
                        thread_id: Some(42),
                    };
                    let mut conversations = write.open_table(CONVERSATIONS)?;
                    conversations.insert(
                        conversation_key(conversation.chat_id, conversation.thread_id).as_str(),
                        b"ses_1".as_slice(),
                    )?;
                    let mut sessions = write.open_table(SESSION_CONVERSATIONS)?;
                    let bytes = encode(&conversation)?;
                    sessions.insert("ses_1", bytes.as_slice())?;
                }
                write.commit()?;
                Ok(())
            })
            .await
            .unwrap();
        }

        let db = Db::open(&path).unwrap();
        assert_eq!(
            db.session_for_telegram_message(7, 42).await.unwrap(),
            Some("ses_1".to_string())
        );
    }

    #[tokio::test]
    async fn migrates_pending_request_keys_to_conversations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.redb");
        {
            let db = Db::open(&path).unwrap();
            db.run(|db| {
                let write = db.begin_write()?;
                {
                    let mut table = write.open_table(PENDING)?;
                    let record = PendingRequest {
                        request_id: "per_1".to_string(),
                        kind: "permission".to_string(),
                        session_id: "ses_1".to_string(),
                        chat_id: Some(1),
                        thread_id: None,
                        message_id: Some(10),
                        payload: None,
                        created_at: 0,
                        answers: Vec::new(),
                        step: 0,
                    };
                    let key = format!("per_1{SEPARATOR}1");
                    let bytes = encode(&record)?;
                    table.insert(key.as_str(), bytes.as_slice())?;
                }
                write.commit()?;
                Ok(())
            })
            .await
            .unwrap();
        }

        let db = Db::open(&path).unwrap();
        assert!(
            db.get_pending_request(
                Conversation {
                    chat_id: 1,
                    thread_id: None,
                },
                "per_1",
            )
            .await
            .unwrap()
            .is_some()
        );
    }

    #[tokio::test]
    async fn updates_session_by_id() {
        let (_dir, db) = temp_db().await;
        db.upsert_session(&session("i", "ses_1")).await.unwrap();
        db.update_state("ses_1", "idle").await.unwrap();
        db.set_muted("ses_1", true).await.unwrap();
        let loaded = db.get_session("i", "ses_1").await.unwrap().unwrap();
        assert_eq!(loaded.state, "idle");
        assert!(loaded.muted);
    }

    #[tokio::test]
    async fn finds_stale_busy_sessions() {
        let (_dir, db) = temp_db().await;
        db.upsert_session(&session("i", "ses_1")).await.unwrap();
        let stale = db.stale_sessions("i", now() + 1).await.unwrap();
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].session_id, "ses_1");

        db.update_state("ses_1", "idle").await.unwrap();
        assert!(db.stale_sessions("i", now() + 1).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn outbox_is_processed_in_order() {
        let (_dir, db) = temp_db().await;
        db.enqueue_outbox("ses_1", "one").await.unwrap();
        db.enqueue_outbox("ses_1", "two").await.unwrap();
        let items = db.list_outbox(10).await.unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].text, "one");
        assert_eq!(items[1].text, "two");
        db.increment_outbox_attempts(items[0].id, "network down")
            .await
            .unwrap();
        let items = db.list_outbox(10).await.unwrap();
        assert_eq!(items[0].attempts, 1);
        assert!(items[0].next_attempt_at > now());
        assert_eq!(items[0].last_error.as_deref(), Some("network down"));
        assert_eq!(db.list_due_outbox(10).await.unwrap().len(), 1);

        assert_eq!(db.retry_outbox("ses_1").await.unwrap(), 2);
        let items = db.list_outbox(10).await.unwrap();
        assert_eq!(items[0].attempts, 0);
        assert!(items[0].last_error.is_none());
        assert_eq!(db.list_due_outbox(10).await.unwrap().len(), 2);

        db.remove_outbox(items[0].id).await.unwrap();
        assert_eq!(db.list_outbox(10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn notification_outbox_dedupes_and_reschedules() {
        let (_dir, db) = temp_db().await;
        let (key, created) = db
            .enqueue_notification(NewNotification {
                chat_id: 1,
                thread_id: None,
                session_id: "ses_1",
                message_id: "msg_1",
                kind: "completion",
                text: "hello",
                markup: Some("[]"),
                payload: None,
            })
            .await
            .unwrap();
        assert!(created);
        let (same_key, created) = db
            .enqueue_notification(NewNotification {
                chat_id: 1,
                thread_id: None,
                session_id: "ses_1",
                message_id: "msg_1",
                kind: "completion",
                text: "hello",
                markup: Some("[]"),
                payload: None,
            })
            .await
            .unwrap();
        assert!(!created);
        assert_eq!(key, same_key);

        let items = db.list_notifications(10).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].text, "hello");
        assert_eq!(items[0].markup.as_deref(), Some("[]"));
        assert_eq!(items[0].attempts, 0);

        let attempts = db.increment_notification_attempts(&key).await.unwrap();
        assert_eq!(attempts, 1);
        let items = db.list_notifications(10).await.unwrap();
        assert_eq!(items[0].attempts, 1);
        assert!(items[0].next_attempt_at > now());

        db.remove_notification(&key).await.unwrap();
        assert!(db.list_notifications(10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn removes_notifications_by_kind() {
        let (_dir, db) = temp_db().await;
        db.enqueue_notification(NewNotification {
            chat_id: 1,
            thread_id: None,
            session_id: "",
            message_id: "system:1",
            kind: "system",
            text: "offline",
            markup: None,
            payload: None,
        })
        .await
        .unwrap();
        db.enqueue_notification(NewNotification {
            chat_id: 1,
            thread_id: None,
            session_id: "ses_1",
            message_id: "msg_1",
            kind: "completion",
            text: "done",
            markup: None,
            payload: None,
        })
        .await
        .unwrap();

        db.remove_notifications_by_kind("system").await.unwrap();
        let items = db.list_notifications(10).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, "completion");
    }

    #[tokio::test]
    async fn keeps_recent_dead_notifications() {
        let (_dir, db) = temp_db().await;
        let item = NotificationOutboxItem {
            key: "key".to_string(),
            chat_id: 1,
            thread_id: None,
            session_id: "ses_1".to_string(),
            message_id: "msg_1".to_string(),
            kind: "completion".to_string(),
            text: "done".to_string(),
            markup: None,
            payload: None,
            attempts: 50,
            next_attempt_at: 0,
            created_at: 0,
        };
        for index in 0..25 {
            let mut item = item.clone();
            item.message_id = format!("msg_{index}");
            db.record_dead_notification(&item, "network down")
                .await
                .unwrap();
        }

        let dead = db.list_dead_notifications(100).await.unwrap();
        assert_eq!(dead.len(), MAX_DEAD_NOTIFICATIONS);
        assert_eq!(dead[0].reason, "network down");
    }

    #[tokio::test]
    async fn tracks_pending_session_notifications() {
        let (_dir, db) = temp_db().await;
        db.upsert_session(&session("i", "ses_1")).await.unwrap();
        assert!(db.pending_notification_sessions().await.unwrap().is_empty());

        db.set_notification_pending("ses_1", true).await.unwrap();
        let pending = db.pending_notification_sessions().await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].session_id, "ses_1");

        db.set_notification_pending("ses_1", false).await.unwrap();
        assert!(db.pending_notification_sessions().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn pending_requests_are_scoped_per_conversation() {
        let (_dir, db) = temp_db().await;
        db.add_pending_request(
            "per_1",
            "permission",
            "ses_1",
            Some(1),
            None,
            Some(10),
            None,
        )
        .await
        .unwrap();
        db.add_pending_request(
            "per_1",
            "permission",
            "ses_1",
            Some(2),
            None,
            Some(20),
            None,
        )
        .await
        .unwrap();
        db.add_pending_request(
            "per_2",
            "question",
            "ses_2",
            Some(1),
            Some(5),
            Some(30),
            None,
        )
        .await
        .unwrap();
        assert_eq!(db.list_pending_requests().await.unwrap().len(), 3);
        assert_eq!(
            db.pending_request_count(Conversation {
                chat_id: 1,
                thread_id: None,
            })
            .await
            .unwrap(),
            1
        );
        assert_eq!(
            db.pending_request_count(Conversation {
                chat_id: 1,
                thread_id: Some(5),
            })
            .await
            .unwrap(),
            1
        );
        assert!(
            db.get_pending_request(
                Conversation {
                    chat_id: 1,
                    thread_id: Some(5),
                },
                "per_1",
            )
            .await
            .unwrap()
            .is_none()
        );
        assert!(
            db.get_pending_request(
                Conversation {
                    chat_id: 1,
                    thread_id: Some(5),
                },
                "per_2",
            )
            .await
            .unwrap()
            .is_some()
        );

        assert!(
            db.get_pending_request(
                Conversation {
                    chat_id: 1,
                    thread_id: None,
                },
                "per_1",
            )
            .await
            .unwrap()
            .is_some()
        );
        assert!(
            db.get_pending_request(
                Conversation {
                    chat_id: 2,
                    thread_id: None,
                },
                "per_1",
            )
            .await
            .unwrap()
            .is_some()
        );
        assert!(
            db.get_pending_request(
                Conversation {
                    chat_id: 3,
                    thread_id: None,
                },
                "per_1",
            )
            .await
            .unwrap()
            .is_none()
        );
        assert!(
            db.get_pending_request(
                Conversation {
                    chat_id: 1,
                    thread_id: Some(5),
                },
                "per_1",
            )
            .await
            .unwrap()
            .is_none()
        );

        let by_message = db
            .pending_request_for_message(
                Conversation {
                    chat_id: 2,
                    thread_id: None,
                },
                20,
            )
            .await
            .unwrap();
        assert_eq!(by_message.unwrap().request_id, "per_1");

        db.remove_pending_request("per_1").await.unwrap();
        assert_eq!(db.list_pending_requests().await.unwrap().len(), 1);
        assert!(
            db.get_pending_request(
                Conversation {
                    chat_id: 1,
                    thread_id: Some(5),
                },
                "per_2",
            )
            .await
            .unwrap()
            .is_some()
        );
        db.remove_pending_request("per_2").await.unwrap();
        assert!(db.list_pending_requests().await.unwrap().is_empty());
        assert!(
            db.get_pending_request(
                Conversation {
                    chat_id: 1,
                    thread_id: None,
                },
                "per_1",
            )
            .await
            .unwrap()
            .is_none()
        );
        assert!(
            db.get_pending_request(
                Conversation {
                    chat_id: 2,
                    thread_id: None,
                },
                "per_1",
            )
            .await
            .unwrap()
            .is_none()
        );
    }

    #[tokio::test]
    async fn pending_question_progress_round_trips() {
        let (_dir, db) = temp_db().await;
        let conversation = Conversation {
            chat_id: 1,
            thread_id: None,
        };
        db.add_pending_request(
            "que_1",
            "question",
            "ses_1",
            Some(1),
            None,
            Some(10),
            Some("{}"),
        )
        .await
        .unwrap();

        db.set_pending_progress(
            conversation,
            "que_1",
            vec![vec!["fast".to_string()]],
            1,
            Some(11),
        )
        .await
        .unwrap();

        let pending = db
            .get_pending_request(conversation, "que_1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pending.answers, vec![vec!["fast".to_string()]]);
        assert_eq!(pending.step, 1);
        assert_eq!(pending.message_id, Some(11));
    }

    #[tokio::test]
    async fn multiple_handles_can_open_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.redb");
        let first = Db::open(&path).unwrap();
        let second = Db::open(&path).unwrap();

        first.bind("i", 42, 7).await.unwrap();
        assert!(second.is_bound(42).await.unwrap());

        second.unbind(42).await.unwrap();
        assert!(!first.is_bound(42).await.unwrap());
    }
}
