use std::sync::Arc;

use anyhow::{Result, bail};
use async_trait::async_trait;
use teloxide::{
    Bot,
    payloads::SendMessageSetters,
    prelude::Requester,
    types::{
        ChatId, InlineKeyboardButton, InlineKeyboardMarkup, LinkPreviewOptions, MessageId, ThreadId,
    },
};

use crate::{
    config::Config,
    metrics::RuntimeStatus,
    opencode::{
        OpenCodeBackend,
        types::{PermissionRequest, QuestionRequest, SessionContext},
    },
    paste::PasteClient,
    render,
    state::{Conversation, Db, NewNotification, NotificationOutboxItem, SessionRecord},
};

const MAX_NOTIFICATION_ATTEMPTS: i64 = 50;
const MAX_HISTORY_REPLAY_PARTS: usize = 20;

#[async_trait]
trait TelegramTransport: Send + Sync {
    async fn send_message(
        &self,
        conversation: Conversation,
        text: &str,
        markup: Option<&NotificationMarkup>,
    ) -> Result<i32>;

    async fn delete_message(&self, chat_id: i64, message_id: i32) -> Result<()>;

    async fn create_forum_topic(&self, chat_id: i64, name: &str) -> Result<i32>;

    async fn reopen_forum_topic(&self, chat_id: i64, thread_id: i32) -> Result<()>;

    async fn close_forum_topic(&self, chat_id: i64, thread_id: i32) -> Result<()>;
}

struct BotTransport {
    bot: Bot,
}

#[async_trait]
impl TelegramTransport for BotTransport {
    async fn send_message(
        &self,
        conversation: Conversation,
        text: &str,
        markup: Option<&NotificationMarkup>,
    ) -> Result<i32> {
        let mut request = self
            .bot
            .send_message(ChatId(conversation.chat_id), text.to_string())
            .link_preview_options(LinkPreviewOptions {
                is_disabled: true,
                url: None,
                prefer_small_media: false,
                prefer_large_media: false,
                show_above_text: false,
            });
        if let Some(thread_id) = conversation.thread_id {
            request = request.message_thread_id(ThreadId(MessageId(thread_id)));
        }
        if let Some(markup) = markup {
            request = request.reply_markup(inline_markup(markup));
        }
        Ok(request.await?.id.0)
    }

    async fn delete_message(&self, chat_id: i64, message_id: i32) -> Result<()> {
        self.bot
            .delete_message(ChatId(chat_id), MessageId(message_id))
            .await?;
        Ok(())
    }

    async fn create_forum_topic(&self, chat_id: i64, name: &str) -> Result<i32> {
        let topic = self
            .bot
            .create_forum_topic(ChatId(chat_id), name.to_string())
            .await?;
        Ok(topic.thread_id.0.0)
    }

    async fn reopen_forum_topic(&self, chat_id: i64, thread_id: i32) -> Result<()> {
        self.bot
            .reopen_forum_topic(ChatId(chat_id), ThreadId(MessageId(thread_id)))
            .await?;
        Ok(())
    }

    async fn close_forum_topic(&self, chat_id: i64, thread_id: i32) -> Result<()> {
        self.bot
            .close_forum_topic(ChatId(chat_id), ThreadId(MessageId(thread_id)))
            .await?;
        Ok(())
    }
}

#[derive(Clone)]
pub struct Notifier {
    transport: Arc<dyn TelegramTransport>,
    config: Config,
    db: Db,
    backend: Arc<dyn OpenCodeBackend>,
    paste: PasteClient,
    instance_id: String,
    runtime: Arc<RuntimeStatus>,
}

impl Notifier {
    pub fn new(
        bot: Bot,
        config: Config,
        db: Db,
        backend: Arc<dyn OpenCodeBackend>,
        paste: PasteClient,
        instance_id: String,
        runtime: Arc<RuntimeStatus>,
    ) -> Self {
        Self {
            transport: Arc::new(BotTransport { bot }),
            config,
            db,
            backend,
            paste,
            instance_id,
            runtime,
        }
    }

    pub async fn notify_completion(
        &self,
        session: &SessionRecord,
        message_id: &str,
        body: Option<&str>,
        context: Option<&SessionContext>,
    ) -> Result<(String, Vec<(i64, i32)>)> {
        let text = self
            .prepare_text(
                &render::completion_message(body, context),
                "completion",
                session,
            )
            .await;
        let markup = completion_markup(&session.session_id);
        let sent = self
            .notify_chats(
                &session.session_id,
                message_id,
                "completion",
                &text,
                Some(markup),
                None,
            )
            .await?;
        Ok((text, sent))
    }

    pub async fn retry_notifications(&self, limit: usize) -> Result<()> {
        let items = self.db.list_notifications(limit).await?;
        let now = crate::state::now();
        for item in items {
            if item.next_attempt_at > now {
                continue;
            }
            let conversation = Conversation {
                chat_id: item.chat_id,
                thread_id: item.thread_id,
            };
            if !self.db.is_bound(conversation.chat_id).await? {
                let _ = self.db.remove_notification(&item.key).await;
                continue;
            }
            if !item.session_id.is_empty() {
                let session = self
                    .db
                    .get_session(&self.instance_id, &item.session_id)
                    .await?;
                if session.as_ref().is_some_and(|session| session.topic_closed) {
                    let _ = self.db.remove_notification(&item.key).await;
                    continue;
                }
                let expected = self.notification_targets(&item.session_id).await?;
                if !expected.contains(&conversation) {
                    let _ = self.db.remove_notification(&item.key).await;
                    continue;
                }
            }

            self.runtime.inc_notification_retry();
            if matches!(item.kind.as_str(), "permission" | "question") {
                match self.request_still_pending(&item).await {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::info!(
                            session_id = %item.session_id,
                            request_id = %item.message_id,
                            kind = %item.kind,
                            "dropping notification for a resolved request"
                        );
                        self.db.remove_notification(&item.key).await?;
                        continue;
                    }
                    Err(error) => {
                        let reason = error.to_string();
                        tracing::warn!(
                            session_id = %item.session_id,
                            request_id = %item.message_id,
                            %error,
                            "failed to validate pending request"
                        );
                        let attempts = self.db.increment_notification_attempts(&item.key).await?;
                        if attempts >= MAX_NOTIFICATION_ATTEMPTS {
                            tracing::error!(
                                session_id = %item.session_id,
                                request_id = %item.message_id,
                                %error,
                                "dropping unvalidated notification"
                            );
                            if let Err(error) =
                                self.db.record_dead_notification(&item, &reason).await
                            {
                                tracing::warn!(%error, "failed to record dead notification");
                            }
                            self.runtime.inc_notification_drop();
                            self.db.remove_notification(&item.key).await?;
                        }
                        continue;
                    }
                }
            }

            let markup = item
                .markup
                .as_deref()
                .and_then(|markup| serde_json::from_str::<NotificationMarkup>(markup).ok());
            match self
                .send_chat_text(
                    conversation,
                    &item.session_id,
                    &item.kind,
                    &item.text,
                    markup.as_ref(),
                )
                .await
            {
                Ok(messages) => {
                    if let Err(error) = self
                        .record_delivery(
                            conversation,
                            &item.session_id,
                            &item.message_id,
                            &item.kind,
                            item.payload.as_deref(),
                            &messages,
                        )
                        .await
                    {
                        tracing::warn!(%error, "failed to record retried notification");
                    }
                    let _ = self.db.remove_notification(&item.key).await;
                }
                Err(error) => {
                    let reason = error.to_string();
                    if !item.session_id.is_empty()
                        && item.thread_id.is_some()
                        && topic_missing(&error)
                    {
                        let home = self
                            .db
                            .session_home(&item.session_id)
                            .await?
                            .unwrap_or(item.chat_id);
                        tracing::warn!(
                            chat_id = item.chat_id,
                            thread_id = item.thread_id,
                            session_id = %item.session_id,
                            %error,
                            "session topic is missing during retry; falling back to General"
                        );
                        self.db.set_session_home(&item.session_id, home).await?;
                        self.db.clear_session_conversation(&item.session_id).await?;
                        self.db.set_topic_closed(&item.session_id, false).await?;
                        let _ = self.db.remove_notification(&item.key).await;
                        self.notify_chats(
                            &item.session_id,
                            &item.message_id,
                            &item.kind,
                            &item.text,
                            markup,
                            item.payload.clone(),
                        )
                        .await?;
                        continue;
                    }
                    tracing::warn!(
                        chat_id = item.chat_id,
                        thread_id = item.thread_id,
                        session_id = %item.session_id,
                        attempts = item.attempts + 1,
                        %error,
                        "notification retry failed"
                    );
                    let attempts = self.db.increment_notification_attempts(&item.key).await?;
                    if attempts >= MAX_NOTIFICATION_ATTEMPTS {
                        tracing::error!(
                            chat_id = item.chat_id,
                            thread_id = item.thread_id,
                            session_id = %item.session_id,
                            "dropping notification after repeated failures"
                        );
                        if let Err(error) = self.db.record_dead_notification(&item, &reason).await {
                            tracing::warn!(%error, "failed to record dead notification");
                        }
                        self.runtime.inc_notification_drop();
                        self.db.remove_notification(&item.key).await?;
                    }
                }
            }
        }
        Ok(())
    }

    async fn request_still_pending(&self, item: &NotificationOutboxItem) -> Result<bool> {
        let Some(session) = self
            .db
            .get_session(&self.instance_id, &item.session_id)
            .await?
        else {
            return Ok(false);
        };
        let mut directory = session.directory;
        if directory.is_empty()
            && let Some(info) = self.backend.get_session(&item.session_id).await?
        {
            directory = info.directory;
        }

        let pending = match item.kind.as_str() {
            "permission" => {
                self.backend
                    .pending_permission_ids(&item.session_id, &directory)
                    .await?
            }
            "question" => {
                self.backend
                    .pending_question_ids(&item.session_id, &directory)
                    .await?
            }
            _ => return Ok(true),
        };
        Ok(request_is_pending(pending, &item.message_id))
    }

    pub async fn notify_error(
        &self,
        session: &SessionRecord,
        error: &str,
    ) -> Result<Vec<(i64, i32)>> {
        let text = self
            .prepare_text(&render::error_message(error), "error", session)
            .await;
        let dedupe_id = unique_notification_id("error");
        self.notify_chats(
            &session.session_id,
            &dedupe_id,
            "error",
            &text,
            Some(completion_markup(&session.session_id)),
            None,
        )
        .await
    }

    pub async fn notify_permission(
        &self,
        session: &SessionRecord,
        request: &PermissionRequest,
    ) -> Result<Vec<(i64, i32)>> {
        let text = self
            .prepare_text(&render::permission_message(request), "permission", session)
            .await;
        let payload = serde_json::to_string(request)?;
        self.notify_chats(
            &session.session_id,
            &request.id,
            "permission",
            &text,
            Some(permission_markup(&request.id)),
            Some(payload),
        )
        .await
    }

    pub async fn notify_question(
        &self,
        session: &SessionRecord,
        request: &QuestionRequest,
    ) -> Result<Vec<(i64, i32)>> {
        let text = self
            .prepare_text(&render::question_message(request), "question", session)
            .await;
        let payload = serde_json::to_string(request)?;
        self.notify_chats(
            &session.session_id,
            &request.id,
            "question",
            &text,
            question_markup(request),
            Some(payload),
        )
        .await
    }

    pub async fn delete_telegram_message(&self, chat_id: Option<i64>, message_id: Option<i32>) {
        let (Some(chat_id), Some(message_id)) = (chat_id, message_id) else {
            return;
        };
        if let Err(error) = self.transport.delete_message(chat_id, message_id).await {
            tracing::warn!(chat_id, message_id, %error, "failed to delete telegram message");
        }
    }

    pub async fn create_session_topic(
        &self,
        chat_id: i64,
        session: &SessionRecord,
        verb: &str,
    ) -> Result<Conversation> {
        if !self.db.is_bound(chat_id).await? {
            bail!("chat is not bound");
        }

        let name = topic_name(session);
        let thread_id = self.transport.create_forum_topic(chat_id, &name).await?;
        let conversation = Conversation {
            chat_id,
            thread_id: Some(thread_id),
        };
        self.attach_session_topic(conversation, session, verb)
            .await?;
        Ok(conversation)
    }

    pub async fn attach_session_topic(
        &self,
        conversation: Conversation,
        session: &SessionRecord,
        verb: &str,
    ) -> Result<()> {
        let Some(thread_id) = conversation.thread_id else {
            bail!("conversation has no topic");
        };
        self.db
            .clear_session_conversation(&session.session_id)
            .await?;
        self.db
            .set_conversation_session(conversation, &session.session_id)
            .await?;
        self.db.set_topic_closed(&session.session_id, false).await?;

        let text = format!(
            "{verb} session\nTitle: {}\nDirectory: {}\nSession: {}",
            render::session_title(session),
            session.directory,
            session.session_id
        );
        if let Err(error) = self
            .send_chat_text(conversation, &session.session_id, "attached", &text, None)
            .await
        {
            tracing::warn!(
                chat_id = conversation.chat_id,
                thread_id,
                session_id = %session.session_id,
                %error,
                "failed to send session topic starter"
            );
        }
        Ok(())
    }

    pub async fn replay_history(
        &self,
        conversation: Conversation,
        session: &SessionRecord,
    ) -> Result<usize> {
        let messages = self
            .backend
            .history(&session.session_id, &session.directory)
            .await?;
        let parts = render::history_replay(
            session,
            &messages,
            self.config.notify.max_telegram_chars,
            MAX_HISTORY_REPLAY_PARTS,
        );
        let mut sent = 0;
        for part in parts {
            sent += self
                .send_chat_text(conversation, &session.session_id, "history", &part, None)
                .await?
                .len();
        }
        Ok(sent)
    }

    pub async fn reopen_topic(&self, conversation: Conversation) -> Result<()> {
        let Some(thread_id) = conversation.thread_id else {
            return Ok(());
        };
        self.transport
            .reopen_forum_topic(conversation.chat_id, thread_id)
            .await
    }

    pub async fn close_topic(&self, conversation: Conversation) -> Result<()> {
        let Some(thread_id) = conversation.thread_id else {
            return Ok(());
        };
        self.transport
            .close_forum_topic(conversation.chat_id, thread_id)
            .await
    }

    pub async fn notify_created(&self, session: &SessionRecord) -> Result<Vec<(i64, i32)>> {
        let text = self
            .prepare_text("Session started", "created", session)
            .await;
        let dedupe_id = unique_notification_id("created");
        self.notify_chats(
            &session.session_id,
            &dedupe_id,
            "created",
            &text,
            Some(completion_markup(&session.session_id)),
            None,
        )
        .await
    }

    pub async fn notify_step(
        &self,
        session: &SessionRecord,
        message_id: &str,
        part_id: &str,
        text: &str,
    ) -> Result<Vec<(i64, i32)>> {
        let text = self.prepare_text(text, "step", session).await;
        let dedupe_id = format!("{message_id}:{part_id}");
        self.notify_chats(&session.session_id, &dedupe_id, "step", &text, None, None)
            .await
    }

    pub async fn notify_system(&self, text: &str) -> Result<()> {
        self.db.remove_notifications_by_kind("system").await?;
        let dedupe_id = unique_notification_id("system");
        self.notify_chats("", &dedupe_id, "system", text, None, None)
            .await?;
        Ok(())
    }

    async fn notification_targets(&self, session_id: &str) -> Result<Vec<Conversation>> {
        if session_id.is_empty() {
            return self.bound_conversations().await;
        }
        if let Some(conversation) = self.db.conversation_for_session(session_id).await? {
            return Ok(vec![conversation]);
        }
        if let Some(chat_id) = self.db.session_home(session_id).await? {
            return Ok(vec![Conversation {
                chat_id,
                thread_id: None,
            }]);
        }
        // Sessions without a topic or home belong to General.
        self.bound_conversations().await
    }

    async fn bound_conversations(&self) -> Result<Vec<Conversation>> {
        Ok(self
            .db
            .bound_chats(&self.instance_id)
            .await?
            .into_iter()
            .map(|chat_id| Conversation {
                chat_id,
                thread_id: None,
            })
            .collect())
    }

    async fn notify_chats(
        &self,
        session_id: &str,
        dedupe_id: &str,
        kind: &str,
        text: &str,
        markup: Option<NotificationMarkup>,
        payload: Option<String>,
    ) -> Result<Vec<(i64, i32)>> {
        let mut sent = Vec::new();
        if !session_id.is_empty() {
            let session = self.db.get_session(&self.instance_id, session_id).await?;
            if session.as_ref().is_some_and(|session| session.topic_closed) {
                tracing::debug!(session_id, "session topic is closed; notification dropped");
                return Ok(sent);
            }
        }
        let mut conversations = self.notification_targets(session_id).await?;
        if conversations.is_empty() {
            tracing::debug!(
                session_id,
                "no bound telegram conversations; notification dropped"
            );
            return Ok(sent);
        }

        let markup_json = markup.as_ref().map(serde_json::to_string).transpose()?;
        while let Some(conversation) = conversations.pop() {
            if !self.db.is_bound(conversation.chat_id).await? {
                continue;
            }
            let (key, created) = self
                .db
                .enqueue_notification(NewNotification {
                    chat_id: conversation.chat_id,
                    thread_id: conversation.thread_id,
                    session_id,
                    message_id: dedupe_id,
                    kind,
                    text,
                    markup: markup_json.as_deref(),
                    payload: payload.as_deref(),
                })
                .await?;
            if !created {
                continue;
            }
            match self
                .send_chat_text(conversation, session_id, kind, text, markup.as_ref())
                .await
            {
                Ok(mut messages) => {
                    if let Err(error) = self
                        .record_delivery(
                            conversation,
                            session_id,
                            dedupe_id,
                            kind,
                            payload.as_deref(),
                            &messages,
                        )
                        .await
                    {
                        tracing::warn!(%error, chat_id = conversation.chat_id, "failed to record delivery");
                    }
                    sent.append(&mut messages);
                    if let Err(error) = self.db.remove_notification(&key).await {
                        tracing::warn!(%error, chat_id = conversation.chat_id, "failed to clear notification");
                    }
                }
                Err(error) => {
                    if !session_id.is_empty()
                        && conversation.thread_id.is_some()
                        && topic_missing(&error)
                    {
                        let home = self
                            .db
                            .session_home(session_id)
                            .await?
                            .unwrap_or(conversation.chat_id);
                        tracing::warn!(
                            chat_id = conversation.chat_id,
                            thread_id = conversation.thread_id,
                            session_id,
                            %error,
                            "session topic is missing; falling back to General"
                        );
                        self.db.set_session_home(session_id, home).await?;
                        self.db.clear_session_conversation(session_id).await?;
                        self.db.set_topic_closed(session_id, false).await?;
                        let _ = self.db.remove_notification(&key).await;
                        conversations.push(Conversation {
                            chat_id: home,
                            thread_id: None,
                        });
                        continue;
                    }
                    tracing::warn!(
                        chat_id = conversation.chat_id,
                        thread_id = conversation.thread_id,
                        session_id,
                        %error,
                        "notification queued for retry"
                    );
                    if let Err(error) = self.db.increment_notification_attempts(&key).await {
                        tracing::warn!(%error, chat_id = conversation.chat_id, "failed to reschedule notification");
                    }
                }
            }
        }

        Ok(sent)
    }

    async fn record_delivery(
        &self,
        conversation: Conversation,
        session_id: &str,
        dedupe_id: &str,
        kind: &str,
        payload: Option<&str>,
        messages: &[(i64, i32)],
    ) -> Result<()> {
        match kind {
            "completion" => {
                self.db
                    .set_last_notified_message(session_id, dedupe_id)
                    .await?;
            }
            "permission" | "question" => {
                for (chat_id, message_id) in messages {
                    self.db
                        .add_pending_request(
                            dedupe_id,
                            kind,
                            session_id,
                            Some(*chat_id),
                            conversation.thread_id,
                            Some(*message_id),
                            payload,
                        )
                        .await?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn prepare_text(&self, text: &str, kind: &str, session: &SessionRecord) -> String {
        if self.paste.should_paste(text) {
            let title = format!("telagent {kind} {}", session.session_id);
            match self.paste.upload(text, &title, None).await {
                Ok(url) => {
                    return format!(
                        "{}\n\nFull message is too long for Telegram:\n{url}",
                        render::notification_kind_label(kind)
                    );
                }
                Err(error) => {
                    tracing::warn!(%error, "paste upload failed; falling back to chunks");
                }
            }
        }
        text.to_string()
    }

    async fn send_chat_text(
        &self,
        conversation: Conversation,
        session_id: &str,
        kind: &str,
        text: &str,
        markup: Option<&NotificationMarkup>,
    ) -> Result<Vec<(i64, i32)>> {
        let max_chars = self.config.notify.max_telegram_chars;
        let chunks = if conversation.thread_id.is_none() && !session_id.is_empty() {
            match self.db.get_session(&self.instance_id, session_id).await? {
                Some(session) => {
                    render::chunk_with_prefix(text, max_chars, &render::session_identity(&session))
                }
                None => {
                    render::chunk_with_prefix(text, max_chars, &format!("Session: {session_id}"))
                }
            }
        } else {
            render::chunk_text(text, max_chars)
        };
        let last_index = chunks.len().saturating_sub(1);
        let mut sent = Vec::new();

        for (index, chunk) in chunks.iter().enumerate() {
            let markup = (index == last_index).then_some(markup).flatten();
            match self
                .transport
                .send_message(conversation, chunk, markup)
                .await
            {
                Ok(message_id) => {
                    sent.push((conversation.chat_id, message_id));
                    if !session_id.is_empty() {
                        let _ = self
                            .db
                            .store_telegram_message(
                                conversation.chat_id,
                                message_id,
                                session_id,
                                kind,
                            )
                            .await;
                    }
                }
                Err(error) => return Err(error),
            }
        }

        Ok(sent)
    }
}

fn unique_notification_id(kind: &str) -> String {
    format!("{kind}:{}", uuid::Uuid::new_v4())
}

fn request_is_pending(
    pending: Option<std::collections::HashSet<String>>,
    request_id: &str,
) -> bool {
    pending
        .map(|pending| pending.contains(request_id))
        .unwrap_or(true)
}

type NotificationMarkup = Vec<Vec<(String, String)>>;

pub(crate) fn topic_missing(error: &anyhow::Error) -> bool {
    let message = error.to_string().to_lowercase();
    message.contains("message thread not found")
        || message.contains("thread not found")
        || message.contains("topic deleted")
        || message.contains("topic_deleted")
        || message.contains("topic not found")
        || message.contains("topic_id_invalid")
}

pub(crate) fn topic_not_modified(error: &anyhow::Error) -> bool {
    error
        .to_string()
        .to_lowercase()
        .contains("topic_not_modified")
}

fn topic_name(session: &SessionRecord) -> String {
    let title = session.title.trim();
    let base = if !title.is_empty() {
        title.to_string()
    } else {
        let directory = std::path::Path::new(&session.directory)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .trim();
        if directory.is_empty() {
            format!(
                "Session {}",
                session.session_id.chars().take(8).collect::<String>()
            )
        } else {
            directory.to_string()
        }
    };
    let single_line = base.replace(['\n', '\r'], " ");
    let name: String = single_line.trim().chars().take(128).collect();
    if name.is_empty() {
        "Session".to_string()
    } else {
        name
    }
}

fn completion_markup(session_id: &str) -> NotificationMarkup {
    vec![vec![("Mute".to_string(), format!("m:{session_id}"))]]
}

fn permission_markup(request_id: &str) -> NotificationMarkup {
    vec![vec![
        ("Allow once".to_string(), format!("p:o:{request_id}")),
        ("Always".to_string(), format!("p:a:{request_id}")),
        ("Deny".to_string(), format!("p:r:{request_id}")),
    ]]
}

fn question_markup(request: &QuestionRequest) -> Option<NotificationMarkup> {
    if request.questions.len() != 1 {
        return None;
    }
    let question = &request.questions[0];
    if question.options.is_empty() {
        return None;
    }

    let mut rows = Vec::new();
    let mut current = Vec::new();
    for (index, option) in question.options.iter().enumerate() {
        current.push((
            render::truncate(&option.label, 40),
            format!("q:0:{index}:{}", request.id),
        ));
        if current.len() == 2 {
            rows.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        rows.push(current);
    }
    Some(rows)
}

fn inline_markup(markup: &NotificationMarkup) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(
        markup
            .iter()
            .map(|row| {
                row.iter()
                    .map(|(text, callback_data)| {
                        InlineKeyboardButton::callback(text.clone(), callback_data.clone())
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>(),
    )
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashSet,
        sync::{Arc, Mutex},
    };

    use anyhow::anyhow;
    use axum::{Json, Router, routing::get};
    use serde_json::json;

    use super::*;
    use crate::{
        config::{Config, OpenCodeConfig, PasteConfig},
        metrics::RuntimeStatus,
        opencode::v1_http::V1Http,
        state::{NewNotification, SessionRecord},
    };

    #[derive(Clone, Debug)]
    struct SentMessage {
        chat_id: i64,
        thread_id: Option<i32>,
        text: String,
        markup: Option<NotificationMarkup>,
    }

    struct FakeState {
        fail_next: bool,
        sends: Vec<SentMessage>,
        deleted: Vec<(i64, i32)>,
        topics: Vec<(i64, String)>,
        reopened_topics: Vec<(i64, i32)>,
        closed_topics: Vec<(i64, i32)>,
    }

    struct FakeTransport {
        state: Mutex<FakeState>,
    }

    impl FakeTransport {
        fn new(fail_next: bool) -> Self {
            Self {
                state: Mutex::new(FakeState {
                    fail_next,
                    sends: Vec::new(),
                    deleted: Vec::new(),
                    topics: Vec::new(),
                    reopened_topics: Vec::new(),
                    closed_topics: Vec::new(),
                }),
            }
        }

        fn sends(&self) -> Vec<SentMessage> {
            self.state.lock().unwrap().sends.clone()
        }

        fn topics(&self) -> Vec<(i64, String)> {
            self.state.lock().unwrap().topics.clone()
        }

        fn reopened_topics(&self) -> Vec<(i64, i32)> {
            self.state.lock().unwrap().reopened_topics.clone()
        }

        fn closed_topics(&self) -> Vec<(i64, i32)> {
            self.state.lock().unwrap().closed_topics.clone()
        }
    }

    #[async_trait::async_trait]
    impl TelegramTransport for FakeTransport {
        async fn send_message(
            &self,
            conversation: Conversation,
            text: &str,
            markup: Option<&NotificationMarkup>,
        ) -> Result<i32> {
            let mut state = self.state.lock().unwrap();
            if state.fail_next {
                state.fail_next = false;
                return Err(anyhow!("network down"));
            }
            state.sends.push(SentMessage {
                chat_id: conversation.chat_id,
                thread_id: conversation.thread_id,
                text: text.to_string(),
                markup: markup.cloned(),
            });
            Ok(1000 + state.sends.len() as i32)
        }

        async fn delete_message(&self, chat_id: i64, message_id: i32) -> Result<()> {
            self.state
                .lock()
                .unwrap()
                .deleted
                .push((chat_id, message_id));
            Ok(())
        }

        async fn create_forum_topic(&self, chat_id: i64, name: &str) -> Result<i32> {
            let mut state = self.state.lock().unwrap();
            state.topics.push((chat_id, name.to_string()));
            Ok(500 + state.topics.len() as i32)
        }

        async fn reopen_forum_topic(&self, chat_id: i64, thread_id: i32) -> Result<()> {
            self.state
                .lock()
                .unwrap()
                .reopened_topics
                .push((chat_id, thread_id));
            Ok(())
        }

        async fn close_forum_topic(&self, chat_id: i64, thread_id: i32) -> Result<()> {
            self.state
                .lock()
                .unwrap()
                .closed_topics
                .push((chat_id, thread_id));
            Ok(())
        }
    }

    async fn test_db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("state.redb")).unwrap();
        db.bind("i", 1, 1).await.unwrap();
        (dir, db)
    }

    fn v1_backend(url: String) -> Arc<dyn OpenCodeBackend> {
        Arc::new(
            V1Http::new(&OpenCodeConfig {
                url,
                ..Default::default()
            })
            .unwrap(),
        )
    }

    fn notifier(
        db: Db,
        transport: Arc<FakeTransport>,
        backend: Arc<dyn OpenCodeBackend>,
    ) -> Notifier {
        Notifier {
            transport,
            config: Config::default(),
            db,
            backend,
            paste: PasteClient::new(&PasteConfig::default()).unwrap(),
            instance_id: "i".to_string(),
            runtime: Arc::new(RuntimeStatus::default()),
        }
    }

    async fn spawn(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        format!("http://{address}")
    }

    #[test]
    fn topic_names_use_title_then_directory_then_session_id() {
        let mut session = SessionRecord {
            instance_id: "i".to_string(),
            session_id: "ses_1234567890".to_string(),
            title: "Demo\nsession".to_string(),
            directory: "/tmp/project".to_string(),
            project_id: None,
            parent_id: None,
            state: "idle".to_string(),
            last_assistant_message_id: None,
            last_notified_message_id: None,
            notification_pending: false,
            muted: false,
            topic_closed: false,
            last_active_at: 0,
            updated_at: 0,
        };
        assert_eq!(topic_name(&session), "Demo session");

        session.title.clear();
        assert_eq!(topic_name(&session), "project");

        session.directory.clear();
        assert_eq!(topic_name(&session), "Session ses_1234");
    }

    #[test]
    fn pending_request_check_handles_unknown_and_resolved_requests() {
        assert!(request_is_pending(None, "req_1"));
        assert!(request_is_pending(
            Some(HashSet::from(["req_1".to_string()])),
            "req_1"
        ));
        assert!(!request_is_pending(
            Some(HashSet::from(["req_2".to_string()])),
            "req_1"
        ));
    }

    #[tokio::test]
    async fn retries_completion_and_restores_markup() {
        let (_dir, db) = test_db().await;
        db.set_conversation_session(
            Conversation {
                chat_id: 1,
                thread_id: None,
            },
            "ses_1",
        )
        .await
        .unwrap();
        let markup = serde_json::to_string(&completion_markup("ses_1")).unwrap();
        let (key, _) = db
            .enqueue_notification(NewNotification {
                chat_id: 1,
                thread_id: None,
                session_id: "ses_1",
                message_id: "msg_1",
                kind: "completion",
                text: "done",
                markup: Some(&markup),
                payload: None,
            })
            .await
            .unwrap();
        db.force_notification_due(&key).await.unwrap();

        let transport = Arc::new(FakeTransport::new(true));
        let notifier = notifier(
            db.clone(),
            transport.clone(),
            v1_backend("http://127.0.0.1:1".to_string()),
        );
        notifier.retry_notifications(10).await.unwrap();
        assert_eq!(db.list_notifications(10).await.unwrap().len(), 1);

        db.force_notification_due(&key).await.unwrap();
        notifier.retry_notifications(10).await.unwrap();
        assert!(db.list_notifications(10).await.unwrap().is_empty());
        let sends = transport.sends();
        assert_eq!(sends.len(), 1);
        assert!(sends[0].text.contains("Session: ses_1"));
        assert!(sends[0].text.ends_with("done"));
        assert_eq!(sends[0].markup, Some(completion_markup("ses_1")));
    }

    #[tokio::test]
    async fn retry_falls_back_to_general_after_conversation_rebind() {
        let (_dir, db) = test_db().await;
        let conversation = Conversation {
            chat_id: 1,
            thread_id: None,
        };
        db.set_conversation_session(conversation, "ses_1")
            .await
            .unwrap();
        let (key, _) = db
            .enqueue_notification(NewNotification {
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
        db.force_notification_due(&key).await.unwrap();
        db.set_conversation_session(conversation, "ses_2")
            .await
            .unwrap();

        let transport = Arc::new(FakeTransport::new(false));
        let notifier = notifier(
            db.clone(),
            transport.clone(),
            v1_backend("http://127.0.0.1:1".to_string()),
        );
        notifier.retry_notifications(10).await.unwrap();
        assert!(db.list_notifications(10).await.unwrap().is_empty());
        let sends = transport.sends();
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].chat_id, 1);
        assert_eq!(sends[0].thread_id, None);
    }

    #[test]
    fn detects_missing_topic_errors() {
        assert!(topic_missing(&anyhow!(
            "opencode v2 request failed with 400 Bad Request: message thread not found"
        )));
        assert!(topic_missing(&anyhow!("Bad Request: TOPIC_DELETED")));
        assert!(topic_missing(&anyhow!("Bad Request: TOPIC_ID_INVALID")));
        assert!(topic_not_modified(&anyhow!(
            "Bad Request: TOPIC_NOT_MODIFIED"
        )));
        assert!(!topic_missing(&anyhow!("network down")));
        assert!(!topic_not_modified(&anyhow!("network down")));
    }

    #[tokio::test]
    async fn closed_topic_drops_notifications() {
        let (_dir, db) = test_db().await;
        let conversation = Conversation {
            chat_id: 1,
            thread_id: Some(5),
        };
        db.set_conversation_session(conversation, "ses_1")
            .await
            .unwrap();
        db.upsert_session(&SessionRecord {
            instance_id: "i".to_string(),
            session_id: "ses_1".to_string(),
            title: "Closed".to_string(),
            directory: "/tmp".to_string(),
            project_id: None,
            parent_id: None,
            state: "idle".to_string(),
            last_assistant_message_id: None,
            last_notified_message_id: None,
            notification_pending: false,
            muted: false,
            topic_closed: true,
            last_active_at: 0,
            updated_at: 0,
        })
        .await
        .unwrap();
        let transport = Arc::new(FakeTransport::new(false));
        let notifier = notifier(
            db,
            transport.clone(),
            v1_backend("http://127.0.0.1:1".to_string()),
        );
        notifier.notify_system("system notice").await.unwrap();
        // System notices are chat-level and still delivered.
        assert_eq!(transport.sends().len(), 1);

        let session = SessionRecord {
            instance_id: "i".to_string(),
            session_id: "ses_1".to_string(),
            title: "Closed".to_string(),
            directory: "/tmp".to_string(),
            project_id: None,
            parent_id: None,
            state: "idle".to_string(),
            last_assistant_message_id: None,
            last_notified_message_id: None,
            notification_pending: false,
            muted: false,
            topic_closed: true,
            last_active_at: 0,
            updated_at: 0,
        };
        notifier
            .notify_completion(&session, "msg_1", Some("done"), None)
            .await
            .unwrap();
        assert_eq!(transport.sends().len(), 1);
    }

    #[tokio::test]
    async fn forwards_step_text_and_links_it_to_the_session() {
        let (_dir, db) = test_db().await;
        let conversation = Conversation {
            chat_id: 1,
            thread_id: None,
        };
        db.set_conversation_session(conversation, "ses_1")
            .await
            .unwrap();
        let session = SessionRecord {
            instance_id: "i".to_string(),
            session_id: "ses_1".to_string(),
            title: "Demo".to_string(),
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
        };
        let transport = Arc::new(FakeTransport::new(false));
        let notifier = notifier(
            db.clone(),
            transport.clone(),
            v1_backend("http://127.0.0.1:1".to_string()),
        );

        let sent = notifier
            .notify_step(&session, "msg_1", "0", "checking the build")
            .await
            .unwrap();
        assert_eq!(sent.len(), 1);
        let sends = transport.sends();
        assert_eq!(sends.len(), 1);
        assert!(sends[0].text.contains("Session: ses_1"));
        assert!(sends[0].text.ends_with("checking the build"));
        let (chat_id, message_id) = sent[0];
        assert_eq!(
            db.session_for_telegram_message(chat_id, message_id)
                .await
                .unwrap()
                .as_deref(),
            Some("ses_1")
        );
    }

    #[tokio::test]
    async fn creates_session_topic_and_maps_its_starter_message() {
        let (_dir, db) = test_db().await;
        let session = SessionRecord {
            instance_id: "i".to_string(),
            session_id: "ses_1".to_string(),
            title: "Demo".to_string(),
            directory: "/tmp/demo".to_string(),
            project_id: None,
            parent_id: None,
            state: "idle".to_string(),
            last_assistant_message_id: None,
            last_notified_message_id: None,
            notification_pending: false,
            muted: false,
            topic_closed: true,
            last_active_at: 0,
            updated_at: 0,
        };
        db.upsert_session(&session).await.unwrap();
        let transport = Arc::new(FakeTransport::new(false));
        let notifier = notifier(
            db.clone(),
            transport.clone(),
            v1_backend("http://127.0.0.1:1".to_string()),
        );

        let conversation = notifier
            .create_session_topic(1, &session, "Attached")
            .await
            .unwrap();
        assert_eq!(conversation.thread_id, Some(501));
        assert!(
            !db.get_session("i", "ses_1")
                .await
                .unwrap()
                .unwrap()
                .topic_closed
        );
        assert_eq!(transport.topics(), vec![(1, "Demo".to_string())]);
        assert_eq!(
            db.conversation_session(conversation).await.unwrap(),
            Some("ses_1".to_string())
        );
        let sends = transport.sends();
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].thread_id, Some(501));
        assert!(
            db.session_for_telegram_message(1, 1001)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn replays_history_into_the_topic() {
        let (_dir, db) = test_db().await;
        let conversation = Conversation {
            chat_id: 1,
            thread_id: Some(501),
        };
        db.set_conversation_session(conversation, "ses_1")
            .await
            .unwrap();
        let session = SessionRecord {
            instance_id: "i".to_string(),
            session_id: "ses_1".to_string(),
            title: "Demo".to_string(),
            directory: "/tmp/demo".to_string(),
            project_id: None,
            parent_id: None,
            state: "idle".to_string(),
            last_assistant_message_id: None,
            last_notified_message_id: None,
            notification_pending: false,
            muted: false,
            topic_closed: false,
            last_active_at: 0,
            updated_at: 0,
        };
        let router = Router::new().route(
            "/session/{session_id}/message",
            get(|| async {
                Json(json!([
                    {
                        "info": {"id": "msg_1", "role": "user", "time": {"created": 1}},
                        "parts": [{"type": "text", "text": "hello"}]
                    },
                    {
                        "info": {
                            "id": "msg_2",
                            "role": "assistant",
                            "time": {"created": 2, "completed": 3}
                        },
                        "parts": [{"type": "text", "text": "hi there"}]
                    }
                ]))
            }),
        );
        let url = spawn(router).await;
        let transport = Arc::new(FakeTransport::new(false));
        let notifier = notifier(db.clone(), transport.clone(), v1_backend(url));

        let sent = notifier
            .replay_history(conversation, &session)
            .await
            .unwrap();
        assert_eq!(sent, 2);
        let sends = transport.sends();
        assert_eq!(sends.len(), 2);
        assert_eq!(sends[0].chat_id, 1);
        assert_eq!(sends[0].thread_id, Some(501));
        assert_eq!(sends[0].text, "User\n\nhello");
        assert_eq!(sends[1].text, "Assistant\n\nhi there");
        for message_id in [1001, 1002] {
            assert_eq!(
                db.session_for_telegram_message(1, message_id)
                    .await
                    .unwrap()
                    .as_deref(),
                Some("ses_1")
            );
        }
    }

    #[tokio::test]
    async fn attaching_a_topic_replaces_a_stale_binding() {
        let (_dir, db) = test_db().await;
        let session = SessionRecord {
            instance_id: "i".to_string(),
            session_id: "ses_1".to_string(),
            title: "Demo".to_string(),
            directory: "/tmp/demo".to_string(),
            project_id: None,
            parent_id: None,
            state: "idle".to_string(),
            last_assistant_message_id: None,
            last_notified_message_id: None,
            notification_pending: false,
            muted: false,
            topic_closed: true,
            last_active_at: 0,
            updated_at: 0,
        };
        db.upsert_session(&session).await.unwrap();
        let old = Conversation {
            chat_id: 1,
            thread_id: Some(7),
        };
        let new = Conversation {
            chat_id: 1,
            thread_id: Some(8),
        };
        db.set_conversation_session(old, "ses_1").await.unwrap();

        let transport = Arc::new(FakeTransport::new(false));
        let notifier = notifier(
            db.clone(),
            transport,
            v1_backend("http://127.0.0.1:1".to_string()),
        );
        notifier
            .attach_session_topic(new, &session, "Attached")
            .await
            .unwrap();

        assert_eq!(
            db.conversation_for_session("ses_1").await.unwrap(),
            Some(new)
        );
        assert_eq!(db.conversation_session(old).await.unwrap(), None);
        assert!(
            !db.get_session("i", "ses_1")
                .await
                .unwrap()
                .unwrap()
                .topic_closed
        );
    }

    #[tokio::test]
    async fn closes_and_reopens_bound_topics_only() {
        let (_dir, db) = test_db().await;
        let transport = Arc::new(FakeTransport::new(false));
        let notifier = notifier(
            db,
            transport.clone(),
            v1_backend("http://127.0.0.1:1".to_string()),
        );

        notifier
            .close_topic(Conversation {
                chat_id: 1,
                thread_id: Some(7),
            })
            .await
            .unwrap();
        notifier
            .close_topic(Conversation {
                chat_id: 1,
                thread_id: None,
            })
            .await
            .unwrap();
        notifier
            .reopen_topic(Conversation {
                chat_id: 1,
                thread_id: Some(7),
            })
            .await
            .unwrap();
        notifier
            .reopen_topic(Conversation {
                chat_id: 1,
                thread_id: None,
            })
            .await
            .unwrap();
        assert_eq!(transport.closed_topics(), vec![(1, 7)]);
        assert_eq!(transport.reopened_topics(), vec![(1, 7)]);
    }

    #[tokio::test]
    async fn routes_session_notifications_to_their_conversation_topic() {
        let (_dir, db) = test_db().await;
        db.bind("i", 2, 2).await.unwrap();
        db.set_conversation_session(
            Conversation {
                chat_id: 2,
                thread_id: Some(10),
            },
            "ses_a",
        )
        .await
        .unwrap();
        db.set_conversation_session(
            Conversation {
                chat_id: 1,
                thread_id: None,
            },
            "ses_b",
        )
        .await
        .unwrap();
        let session = SessionRecord {
            instance_id: "i".to_string(),
            session_id: "ses_a".to_string(),
            title: "A".to_string(),
            directory: "/tmp".to_string(),
            project_id: None,
            parent_id: None,
            state: "idle".to_string(),
            last_assistant_message_id: None,
            last_notified_message_id: None,
            notification_pending: false,
            muted: false,
            topic_closed: false,
            last_active_at: 0,
            updated_at: 0,
        };

        let transport = Arc::new(FakeTransport::new(false));
        let notifier = notifier(
            db.clone(),
            transport.clone(),
            v1_backend("http://127.0.0.1:1".to_string()),
        );
        notifier
            .notify_completion(&session, "msg_a", Some("done"), None)
            .await
            .unwrap();
        let sends = transport.sends();
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].chat_id, 2);
        assert_eq!(sends[0].thread_id, Some(10));

        let mut unbound = session.clone();
        unbound.session_id = "ses_unbound".to_string();
        notifier
            .notify_completion(&unbound, "msg_b", Some("done"), None)
            .await
            .unwrap();
        let sends = transport.sends();
        assert_eq!(sends.len(), 3);
        assert!(sends[1..].iter().all(|send| send.thread_id.is_none()));
        let mut chats = sends[1..]
            .iter()
            .map(|send| send.chat_id)
            .collect::<Vec<_>>();
        chats.sort_unstable();
        assert_eq!(chats, vec![1, 2]);
    }

    #[tokio::test]
    async fn general_notifications_include_session_identity_but_topics_do_not() {
        let (_dir, db) = test_db().await;
        let session = SessionRecord {
            instance_id: "i".to_string(),
            session_id: "ses_1".to_string(),
            title: "Demo".to_string(),
            directory: "/tmp/demo".to_string(),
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
        };
        db.upsert_session(&session).await.unwrap();
        db.set_conversation_session(
            Conversation {
                chat_id: 1,
                thread_id: Some(10),
            },
            "ses_1",
        )
        .await
        .unwrap();

        let transport = Arc::new(FakeTransport::new(false));
        let notifier = notifier(
            db.clone(),
            transport.clone(),
            v1_backend("http://127.0.0.1:1".to_string()),
        );

        notifier
            .notify_step(&session, "msg_1", "0", "topic step")
            .await
            .unwrap();
        let sends = transport.sends();
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].thread_id, Some(10));
        assert_eq!(sends[0].text, "topic step");

        db.clear_session_conversation("ses_1").await.unwrap();
        db.set_session_home("ses_1", 1).await.unwrap();
        notifier
            .notify_step(&session, "msg_2", "0", "general step")
            .await
            .unwrap();

        let sends = transport.sends();
        assert_eq!(sends.len(), 2);
        assert_eq!(sends[1].thread_id, None);
        assert_eq!(
            sends[1].text,
            "Session: ses_1\nTitle: Demo\nDirectory: /tmp/demo\n\ngeneral step"
        );
    }

    #[tokio::test]
    async fn retries_unbound_notifications_to_general() {
        let (_dir, db) = test_db().await;
        let (key, _) = db
            .enqueue_notification(NewNotification {
                chat_id: 1,
                thread_id: None,
                session_id: "ses_unbound",
                message_id: "msg_1",
                kind: "completion",
                text: "done",
                markup: None,
                payload: None,
            })
            .await
            .unwrap();
        db.force_notification_due(&key).await.unwrap();

        let transport = Arc::new(FakeTransport::new(false));
        let notifier = notifier(
            db.clone(),
            transport.clone(),
            v1_backend("http://127.0.0.1:1".to_string()),
        );
        notifier.retry_notifications(10).await.unwrap();

        assert!(db.list_notifications(10).await.unwrap().is_empty());
        let sends = transport.sends();
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].chat_id, 1);
        assert_eq!(sends[0].thread_id, None);
    }

    #[tokio::test]
    async fn recreates_pending_request_and_drops_resolved_one() {
        let router = Router::new().route(
            "/permission",
            get(|| async {
                Json(json!([{
                    "id": "per_1",
                    "sessionID": "ses_1",
                    "permission": "read"
                }]))
            }),
        );
        let backend = v1_backend(spawn(router).await);
        let (_dir, db) = test_db().await;
        db.set_conversation_session(
            Conversation {
                chat_id: 1,
                thread_id: None,
            },
            "ses_1",
        )
        .await
        .unwrap();
        db.upsert_session(&SessionRecord {
            instance_id: "i".to_string(),
            session_id: "ses_1".to_string(),
            title: "Test".to_string(),
            directory: "/tmp".to_string(),
            project_id: None,
            parent_id: None,
            state: "idle".to_string(),
            last_assistant_message_id: None,
            last_notified_message_id: None,
            notification_pending: false,
            muted: false,
            topic_closed: false,
            last_active_at: 0,
            updated_at: 0,
        })
        .await
        .unwrap();
        let payload = serde_json::to_string(&PermissionRequest {
            id: "per_1".to_string(),
            session_id: "ses_1".to_string(),
            permission: "read".to_string(),
            patterns: Vec::new(),
            metadata: serde_json::Value::Null,
            always: Vec::new(),
        })
        .unwrap();
        let markup = serde_json::to_string(&permission_markup("per_1")).unwrap();
        let (key, _) = db
            .enqueue_notification(NewNotification {
                chat_id: 1,
                thread_id: None,
                session_id: "ses_1",
                message_id: "per_1",
                kind: "permission",
                text: "permission",
                markup: Some(&markup),
                payload: Some(&payload),
            })
            .await
            .unwrap();
        db.force_notification_due(&key).await.unwrap();

        let transport = Arc::new(FakeTransport::new(false));
        let notifier = notifier(db.clone(), transport.clone(), backend);
        notifier.retry_notifications(10).await.unwrap();
        assert!(db.list_notifications(10).await.unwrap().is_empty());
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
        assert_eq!(transport.sends().len(), 1);

        let (key, _) = db
            .enqueue_notification(NewNotification {
                chat_id: 1,
                thread_id: None,
                session_id: "ses_1",
                message_id: "per_2",
                kind: "permission",
                text: "stale",
                markup: None,
                payload: Some(&payload),
            })
            .await
            .unwrap();
        db.force_notification_due(&key).await.unwrap();
        notifier.retry_notifications(10).await.unwrap();
        assert!(db.list_notifications(10).await.unwrap().is_empty());
        assert_eq!(transport.sends().len(), 1);
    }

    #[tokio::test]
    async fn system_notice_uses_transport() {
        let (_dir, db) = test_db().await;
        let transport = Arc::new(FakeTransport::new(false));
        let notifier = notifier(
            db.clone(),
            transport.clone(),
            v1_backend("http://127.0.0.1:1".to_string()),
        );
        notifier
            .notify_system("opencode is unreachable.")
            .await
            .unwrap();
        assert!(db.list_notifications(10).await.unwrap().is_empty());
        let sends = transport.sends();
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].text, "opencode is unreachable.");
        assert_eq!(sends[0].thread_id, None);
    }
}
