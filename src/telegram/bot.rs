use std::{path::PathBuf, sync::Arc};

use anyhow::Result;
use teloxide::{
    Bot,
    payloads::{EditMessageTextSetters, SendMessageSetters},
    prelude::*,
    types::{
        CallbackQuery, Chat, ChatId, ChatKind, InlineKeyboardButton, InlineKeyboardMarkup,
        LinkPreviewOptions, MaybeInaccessibleMessage, Message, MessageId, PublicChatKind, ThreadId,
        Update, UpdateKind,
    },
};

use crate::{
    app::AppState,
    opencode::types::{ModelInfo, ModelRef, PermissionReply, PermissionRequest, QuestionRequest},
    pairing, render,
    state::{Conversation, PendingRequest, SessionRecord},
};

pub type HandlerResult = ResponseResult<()>;

const LIST_PAGE_SIZE: usize = 5;
const MODEL_PAGE_SIZE: usize = 8;
const TOPIC_LINK_TTL_SECS: u64 = 60;
const SIDE_QUESTION_INSTRUCTIONS: &str = "The user is asking a quick side question about the conversation so far. Answer directly and concisely in markdown from what you already know. Do not call any tools and do not take any actions.";

#[derive(Clone, Copy)]
struct ChatTarget {
    chat_id: ChatId,
    thread_id: Option<i32>,
    is_forum: bool,
    is_topic: bool,
}

impl ChatTarget {
    fn from_message(message: &Message) -> Self {
        let is_topic = message.is_topic_message;
        Self {
            chat_id: message.chat.id,
            thread_id: is_topic
                .then(|| message.thread_id.map(|thread| thread.0.0))
                .flatten(),
            is_forum: chat_is_forum(&message.chat),
            is_topic,
        }
    }

    fn from_callback(callback: &CallbackQuery) -> Self {
        match &callback.message {
            Some(MaybeInaccessibleMessage::Regular(message)) => Self::from_message(message),
            _ => Self {
                chat_id: ChatId(callback.from.id.0 as i64),
                thread_id: None,
                is_forum: false,
                is_topic: false,
            },
        }
    }

    fn conversation(self) -> Conversation {
        Conversation {
            chat_id: self.chat_id.0,
            thread_id: self.thread_id,
        }
    }

    fn is_management(self) -> bool {
        !self.is_forum || !self.is_topic
    }
}

fn chat_is_forum(chat: &Chat) -> bool {
    match &chat.kind {
        ChatKind::Public(public) => match &public.kind {
            PublicChatKind::Supergroup(supergroup) => supergroup.is_forum,
            _ => false,
        },
        ChatKind::Private(_) => false,
    }
}

fn topic_root_reply(message: &Message) -> Option<&Message> {
    let reply = message.reply_to_message()?;
    // Telegram synthesizes a reply to the topic's root service message for
    // every message posted in a forum topic. That is not a user reply.
    message
        .thread_id
        .is_some_and(|thread| thread.0 == reply.id)
        .then_some(reply)
}

fn is_effective_reply(message: &Message, reply_session_id: Option<&str>) -> bool {
    message.reply_to_message().is_some()
        && (topic_root_reply(message).is_none() || reply_session_id.is_some())
}

struct ParsedCommand<'a> {
    command: &'a str,
    args: Vec<&'a str>,
    raw_args: &'a str,
}

pub async fn handle_update(bot: Bot, update: Update, state: Arc<AppState>) -> HandlerResult {
    let update_id = update.id.0 as i64;
    if state
        .db
        .is_processed_update(update_id)
        .await
        .map_err(response_error)?
    {
        return Ok(());
    }
    state
        .db
        .mark_update(update_id)
        .await
        .map_err(response_error)?;

    match &update.kind {
        UpdateKind::Message(message) => {
            handle_message(&bot, &state, message)
                .await
                .map_err(response_error)?;
        }
        UpdateKind::CallbackQuery(callback) => {
            handle_callback(&bot, &state, callback)
                .await
                .map_err(response_error)?;
        }
        _ => {}
    }
    Ok(())
}

fn response_error(error: anyhow::Error) -> teloxide::RequestError {
    teloxide::RequestError::Io(std::sync::Arc::new(std::io::Error::other(
        error.to_string(),
    )))
}

async fn handle_message(bot: &Bot, state: &AppState, message: &Message) -> Result<()> {
    let target = ChatTarget::from_message(message);
    let conversation = target.conversation();
    let chat_id = target.chat_id;
    let user_id = message.from.as_ref().map(|user| user.id.0).unwrap_or(0);

    let bound = state.db.is_bound(chat_id.0).await?;

    let service_conversation = Conversation {
        chat_id: chat_id.0,
        thread_id: message.thread_id.map(|thread| thread.0.0),
    };
    if bound && message.forum_topic_closed().is_some() {
        if let Some(session_id) = state.db.conversation_session(service_conversation).await? {
            state.db.set_topic_closed(&session_id, true).await?;
            state.db.remove_session_notifications(&session_id).await?;
        }
        return Ok(());
    }
    if bound && message.forum_topic_reopened().is_some() {
        if let Some(session_id) = state.db.conversation_session(service_conversation).await? {
            state.db.set_topic_closed(&session_id, false).await?;
        }
        return Ok(());
    }

    if !state.is_allowed_user(user_id) {
        send(bot, target, "Not authorized.").await?;
        return Ok(());
    }

    if let Some(text) = message.text()
        && let Some(parsed) = parse_command(text)
    {
        let reply = message.reply_to_message();
        let reply_session_id = match reply {
            Some(reply) => {
                state
                    .db
                    .session_for_telegram_message(chat_id.0, reply.id.0)
                    .await?
            }
            None => None,
        };
        let is_reply = is_effective_reply(message, reply_session_id.as_deref());
        handle_command(
            bot,
            state,
            message,
            &parsed,
            bound,
            reply_session_id.as_deref(),
            is_reply,
            target,
            conversation,
        )
        .await?;
        delete_command_message(state, message).await;
        return Ok(());
    }

    if state.config.security.require_bind && !bound {
        send(
            bot,
            target,
            "This chat is not bound. Run `telagent pair` and send /bind CODE.",
        )
        .await?;
        return Ok(());
    }

    let text = message.text().unwrap_or("").trim();
    if text.is_empty() {
        return Ok(());
    }

    if target.is_management()
        && let Some(session_id) = state.db.conversation_session(conversation).await?
    {
        state.db.clear_session_conversation(&session_id).await?;
    }

    if let Some(reply) = message.reply_to_message() {
        let replied_message_id = reply.id.0;

        if let Some(pending) = state
            .db
            .pending_request_for_message(conversation, replied_message_id)
            .await?
            && pending.kind == "question"
        {
            answer_pending_question(bot, state, target, &pending, text).await?;
            return Ok(());
        }

        if let Some(session_id) = state
            .db
            .session_for_telegram_message(chat_id.0, replied_message_id)
            .await?
        {
            send_feedback(bot, state, target, &session_id, text).await?;
            return Ok(());
        }

        if topic_root_reply(message).is_none() {
            send(
                bot,
                target,
                "That message isn't linked to a session. Reply to a session message, or use /list and /topic.",
            )
            .await?;
            return Ok(());
        }
    }

    if target.is_management() {
        send(
            bot,
            target,
            "This is the management area. Use /new to start a session, /list to find one, /topic to open a topic, or reply to a session message.",
        )
        .await?;
        return Ok(());
    }

    let session_id = match state.db.conversation_session(conversation).await? {
        Some(session_id) => Some(session_id),
        None => create_conversation_session(bot, state, target, conversation).await?,
    };
    let Some(session_id) = session_id else {
        return Ok(());
    };
    send_feedback(bot, state, target, &session_id, text).await?;

    Ok(())
}

async fn create_conversation_session(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    conversation: Conversation,
) -> Result<Option<String>> {
    let directory = default_session_directory(state, conversation).await?;
    match state.backend.create_session(&directory).await {
        Ok(info) => {
            let session = state.sync_session(&info, "idle").await?;
            state
                .db
                .set_conversation_session(conversation, &session.session_id)
                .await?;
            Ok(Some(session.session_id))
        }
        Err(error) => {
            tracing::warn!(directory = %directory, %error, "failed to create conversation session");
            let location = if directory.is_empty() {
                "the default directory".to_string()
            } else {
                directory
            };
            send(
                bot,
                target,
                format!("Failed to start a session in {location}: {error}"),
            )
            .await?;
            Ok(None)
        }
    }
}

async fn default_session_directory(state: &AppState, conversation: Conversation) -> Result<String> {
    if let Some(session_id) = state.db.conversation_session(conversation).await? {
        let directory = state.session_directory(&session_id).await?;
        if !directory.is_empty() {
            return Ok(directory);
        }
    }
    Ok(configured_directory(state))
}

fn configured_directory(state: &AppState) -> String {
    state
        .config
        .opencode
        .directory
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default()
}

async fn prepare_session_directory(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    conversation: Option<Conversation>,
    requested: &str,
) -> Result<Option<String>> {
    let default_directory = match conversation {
        Some(conversation) => default_session_directory(state, conversation).await?,
        None => configured_directory(state),
    };
    let directory = if requested.is_empty() {
        PathBuf::from(default_directory)
    } else {
        let base = if !default_directory.is_empty() {
            default_directory
        } else {
            std::env::current_dir()?.to_string_lossy().into_owned()
        };
        resolve_directory(requested, &base)
    };
    let directory = if directory.as_os_str().is_empty() || directory.is_absolute() {
        directory
    } else {
        std::env::current_dir()?.join(directory)
    };
    let directory = directory.to_string_lossy().into_owned();
    if !directory.is_empty()
        && let Err(error) = std::fs::create_dir_all(&directory)
    {
        tracing::warn!(directory = %directory, %error, "failed to create session directory");
        send(
            bot,
            target,
            format!("Failed to create directory {directory}: {error}"),
        )
        .await?;
        return Ok(None);
    }
    if directory.is_empty() {
        return Ok(Some(directory));
    }
    match std::fs::canonicalize(&directory) {
        Ok(path) => Ok(Some(path.to_string_lossy().into_owned())),
        Err(error) => {
            tracing::warn!(directory = %directory, %error, "failed to resolve session directory");
            send(
                bot,
                target,
                format!("Failed to resolve directory {directory}: {error}"),
            )
            .await?;
            Ok(None)
        }
    }
}

async fn start_session_unbound(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    raw_args: &str,
) -> Result<()> {
    let (requested_directory, prompt) = parse_new_args(raw_args);
    let requested = requested_directory.as_deref().unwrap_or("");
    let Some(directory) = prepare_session_directory(bot, state, target, None, requested).await?
    else {
        return Ok(());
    };
    let info = match state.backend.create_session(&directory).await {
        Ok(info) => info,
        Err(error) => {
            tracing::warn!(directory = %directory, %error, "failed to create session");
            send(
                bot,
                target,
                format!("Failed to start session in {directory}: {error}"),
            )
            .await?;
            return Ok(());
        }
    };
    let session = state.sync_session(&info, "idle").await?;
    let session_directory = state.session_directory(&session.session_id).await?;
    state
        .db
        .set_session_home(&session.session_id, target.chat_id.0)
        .await?;

    let mut text = String::from("Session started");
    if let Some(prompt) = prompt {
        match state
            .backend
            .prompt_async(&session.session_id, &session_directory, &prompt)
            .await
        {
            Ok(()) => text.push_str("\nPrompt sent."),
            Err(error) => {
                state
                    .db
                    .enqueue_outbox(&session.session_id, &prompt)
                    .await?;
                text.push_str(&format!("\nPrompt queued: {error}"));
            }
        }
    }
    send_session(bot, state, target, &session.session_id, "command", text).await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_command(
    bot: &Bot,
    state: &AppState,
    message: &Message,
    parsed: &ParsedCommand<'_>,
    bound: bool,
    reply_session_id: Option<&str>,
    is_reply: bool,
    target: ChatTarget,
    conversation: Conversation,
) -> Result<()> {
    let chat_id = target.chat_id;
    let user_id = message.from.as_ref().map(|user| user.id.0).unwrap_or(0);
    let command = parsed.command;
    let args = &parsed.args;

    if target.is_management()
        && let Some(session_id) = state.db.conversation_session(conversation).await?
    {
        state.db.clear_session_conversation(&session_id).await?;
    }

    match command {
        "start" | "help" => {
            send(bot, target, crate::telegram::commands::help_text()).await?;
        }
        "bind" => {
            let Some(code) = args.first() else {
                send(bot, target, "Usage: /bind CODE").await?;
                return Ok(());
            };
            match pairing::consume_pairing_code(&state.db, code).await? {
                Some(instance_id) if instance_id == state.instance_id => {
                    state
                        .db
                        .bind(&state.instance_id, chat_id.0, user_id as i64)
                        .await?;
                    if target.is_forum {
                        let general = Conversation {
                            chat_id: chat_id.0,
                            thread_id: None,
                        };
                        if let Some(session_id) = state.db.conversation_session(general).await? {
                            state.db.clear_session_conversation(&session_id).await?;
                        }
                    }
                    let text = if target.is_forum {
                        "Bound this chat to the local opencode instance. Use #General for /new, /list, and /topic."
                    } else {
                        "Bound this chat to the local opencode instance."
                    };
                    send(bot, target, text).await?;
                }
                Some(_) => {
                    send(bot, target, "That code belongs to a different instance.").await?;
                }
                None => {
                    send(bot, target, "Invalid or expired code.").await?;
                }
            }
        }
        _ if !bound && state.config.security.require_bind => {
            send(
                bot,
                target,
                "This chat is not bound. Run `telagent pair` and send /bind CODE.",
            )
            .await?;
        }
        "unbind" => {
            state.db.unbind(chat_id.0).await?;
            send(bot, target, "Unbound this chat.").await?;
        }
        "new" => {
            if target.is_management() {
                return start_session_unbound(bot, state, target, parsed.raw_args).await;
            }
            if let Some(session_id) = state.db.conversation_session(conversation).await? {
                let existing = state
                    .db
                    .get_session(&state.instance_id, &session_id)
                    .await?;
                if existing
                    .as_ref()
                    .is_some_and(|session| session.state != "deleted")
                {
                    send_session(
                        bot,
                        state,
                        target,
                        &session_id,
                        "command",
                        "This topic is already bound to a session. Create a new topic or keep using that session.",
                    )
                    .await?;
                    return Ok(());
                }
                state.db.clear_session_conversation(&session_id).await?;
            }
            let (requested_directory, prompt) = parse_new_args(parsed.raw_args);
            let requested = requested_directory.as_deref().unwrap_or("");
            let Some(directory) =
                prepare_session_directory(bot, state, target, Some(conversation), requested)
                    .await?
            else {
                return Ok(());
            };
            match state.backend.create_session(&directory).await {
                Ok(info) => {
                    let session = state.sync_session(&info, "idle").await?;
                    let session_directory = state.session_directory(&session.session_id).await?;
                    state
                        .db
                        .set_conversation_session(conversation, &session.session_id)
                        .await?;
                    let mut text = String::from("Session started");
                    if let Some(prompt) = prompt {
                        match state
                            .backend
                            .prompt_async(&session.session_id, &session_directory, &prompt)
                            .await
                        {
                            Ok(()) => {
                                text.push_str("\nPrompt sent.");
                            }
                            Err(error) => {
                                state
                                    .db
                                    .enqueue_outbox(&session.session_id, &prompt)
                                    .await?;
                                text.push_str(&format!("\nPrompt queued: {error}"));
                            }
                        }
                    }
                    send_session(bot, state, target, &session.session_id, "command", text).await?;
                }
                Err(error) => {
                    tracing::warn!(directory = %directory, %error, "failed to create session");
                    send(
                        bot,
                        target,
                        format!("Failed to start session in {directory}: {error}"),
                    )
                    .await?;
                }
            }
        }
        "topic" => {
            let Some(session_id) = require_session_target(
                bot,
                state,
                target,
                conversation,
                args.first().copied(),
                reply_session_id,
                is_reply,
            )
            .await?
            else {
                return Ok(());
            };
            let Some(session) = load_session(state, &session_id).await? else {
                send(bot, target, "Unknown session.").await?;
                return Ok(());
            };
            if !target.is_forum {
                send_session(
                    bot,
                    state,
                    target,
                    &session_id,
                    "topic",
                    "Topics require a forum supergroup; use replies to a session message here.",
                )
                .await?;
                return Ok(());
            }
            open_session_topic(bot, state, target, &session).await?;
        }
        "compact" => {
            let Some(session_id) = require_session_target(
                bot,
                state,
                target,
                conversation,
                args.first().copied(),
                reply_session_id,
                is_reply,
            )
            .await?
            else {
                return Ok(());
            };
            send_session(
                bot,
                state,
                target,
                &session_id,
                "command",
                "Compacting session...",
            )
            .await?;
            match state
                .backend
                .compact_session(&session_id, &state.session_directory(&session_id).await?)
                .await
            {
                Ok(()) => {
                    send_session(
                        bot,
                        state,
                        target,
                        &session_id,
                        "command",
                        "Compacted session.",
                    )
                    .await?;
                }
                Err(error) => {
                    send_session(
                        bot,
                        state,
                        target,
                        &session_id,
                        "command",
                        format!("Compaction failed: {error}"),
                    )
                    .await?;
                }
            }
        }
        "model" => {
            handle_model_command(bot, state, target, reply_session_id, is_reply, conversation)
                .await?;
        }
        "btw" => {
            let (explicit_session_id, question) = parse_btw_args(parsed.raw_args);
            let Some(question) = question else {
                send(bot, target, "Usage: /btw [ID] QUESTION").await?;
                return Ok(());
            };
            let Some(session_id) = require_session_target(
                bot,
                state,
                target,
                conversation,
                explicit_session_id.as_deref(),
                reply_session_id,
                is_reply,
            )
            .await?
            else {
                return Ok(());
            };
            send_side_question(bot, state, target, &session_id, &question).await?;
        }
        "list" => {
            send_session_list(bot, state, target, 0, None).await?;
        }
        "status" => {
            let management = target.is_management();
            let conversation_session = state.db.conversation_session(conversation).await?;
            let pending = state.db.pending_request_count(conversation).await?;
            let mut text = if management {
                "Management area. Use /new, /list, or /topic.".to_string()
            } else {
                match &conversation_session {
                    Some(session_id) => {
                        match state.db.get_session(&state.instance_id, session_id).await? {
                            Some(session) => format!(
                                "Conversation session: {} [{}] {}\n{}",
                                render::session_title(&session),
                                session.state,
                                session.session_id,
                                session.directory
                            ),
                            None => format!("Conversation session: {session_id}"),
                        }
                    }
                    None => {
                        "No session for this conversation. Send a message or use /new.".to_string()
                    }
                }
            };
            if pending > 0 {
                text.push_str(&format!("\nPending requests: {pending}"));
            }
            let outbox = state.db.list_outbox(100).await?;
            if !outbox.is_empty() {
                let attempts = outbox.iter().map(|item| item.attempts).max().unwrap_or(0);
                text.push_str(&format!(
                    "\nOutbox: {} queued, max attempts {attempts}",
                    outbox.len()
                ));
                if let Some(error) = outbox
                    .iter()
                    .rev()
                    .find_map(|item| item.last_error.as_deref())
                {
                    text.push_str(&format!(
                        "\nLast outbox error: {}",
                        render::truncate(error, 300)
                    ));
                }
            }
            let dead = state.db.list_dead_notifications(5).await?;
            if let Some(last) = dead.first() {
                let thread = last
                    .thread_id
                    .map(|thread_id| format!(" thread {thread_id}"))
                    .unwrap_or_default();
                text.push_str(&format!("\nDropped notifications (recent): {}", dead.len()));
                text.push_str(&format!(
                    "\nLast drop: {} {} chat {}{thread} after {} attempts: {}",
                    last.kind,
                    last.session_id,
                    last.chat_id,
                    last.attempts,
                    render::truncate(&last.reason, 200)
                ));
            }

            let health = match state.runtime.backend_health() {
                Some(true) => "healthy",
                Some(false) => "unreachable",
                None => "unknown",
            };
            text.push_str(&format!("\nBackend: {health}"));
            let last_event = state
                .runtime
                .last_event_at()
                .map(|at| format!("{}s ago", crate::state::now().saturating_sub(at)))
                .unwrap_or_else(|| "never".to_string());
            text.push_str(&format!("\nLast event: {last_event}"));
            if let Some(error) = state.runtime.last_health_error() {
                text.push_str(&format!(
                    "\nLast health error: {}",
                    render::truncate(&error, 200)
                ));
            }

            let stale_before =
                crate::state::now() - state.config.opencode.session_stale_secs.max(60) as i64;
            let stale = state
                .db
                .stale_sessions(&state.instance_id, stale_before)
                .await?;
            if !stale.is_empty() {
                text.push_str(&format!("\nStale sessions: {}", stale.len()));
            }
            let notifications = state.db.list_notifications(100).await?;
            if !notifications.is_empty() {
                let attempts = notifications
                    .iter()
                    .map(|item| item.attempts)
                    .max()
                    .unwrap_or(0);
                text.push_str(&format!(
                    "\nNotification retries: {} queued, max attempts {attempts}",
                    notifications.len()
                ));
            }
            text.push_str(&format!(
                "\nMetrics: reconnects {}, resyncs {}, notification retries {}, drops {}",
                state.runtime.event_reconnects(),
                state.runtime.resyncs(),
                state.runtime.notification_retries(),
                state.runtime.notification_drops()
            ));
            send(bot, target, text).await?;
        }
        "mute" | "unmute" => {
            let Some(session_id) = require_session_target(
                bot,
                state,
                target,
                conversation,
                args.first().copied(),
                reply_session_id,
                is_reply,
            )
            .await?
            else {
                return Ok(());
            };
            let muted = command == "mute";
            state.db.set_muted(&session_id, muted).await?;
            send_session(
                bot,
                state,
                target,
                &session_id,
                "command",
                format!(
                    "{} session notifications.",
                    if muted { "Muted" } else { "Unmuted" }
                ),
            )
            .await?;
        }
        "abort" => {
            let Some(session_id) = require_session_target(
                bot,
                state,
                target,
                conversation,
                args.first().copied(),
                reply_session_id,
                is_reply,
            )
            .await?
            else {
                return Ok(());
            };
            match state
                .backend
                .abort(&session_id, &state.session_directory(&session_id).await?)
                .await
            {
                Ok(()) => {
                    send_session(
                        bot,
                        state,
                        target,
                        &session_id,
                        "command",
                        "Session aborted.",
                    )
                    .await?;
                }
                Err(error) => {
                    send_session(
                        bot,
                        state,
                        target,
                        &session_id,
                        "command",
                        format!("Abort failed: {error}"),
                    )
                    .await?;
                }
            }
        }
        "export" => {
            export_history(
                bot,
                state,
                target,
                parsed.raw_args,
                reply_session_id,
                is_reply,
                conversation,
            )
            .await?;
        }
        "retry" => {
            let Some(session_id) = require_session_target(
                bot,
                state,
                target,
                conversation,
                args.first().copied(),
                reply_session_id,
                is_reply,
            )
            .await?
            else {
                return Ok(());
            };
            let retried = state.db.retry_outbox(&session_id).await?;
            if retried == 0 {
                send_session(
                    bot,
                    state,
                    target,
                    &session_id,
                    "command",
                    "No queued feedback.",
                )
                .await?;
            } else {
                send_session(
                    bot,
                    state,
                    target,
                    &session_id,
                    "command",
                    format!("Rescheduled {retried} queued message(s)."),
                )
                .await?;
            }
        }
        other => {
            send(bot, target, format!("Unknown command: /{other}")).await?;
        }
    }

    Ok(())
}

async fn send_side_question(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    session_id: &str,
    question: &str,
) -> Result<()> {
    let directory = state.session_directory(session_id).await?;
    let progress = send_session_message(
        bot,
        state,
        target,
        session_id,
        "command",
        "Asking side question...",
    )
    .await?;
    let result = state
        .backend
        .generate(session_id, &directory, &side_question_prompt(question))
        .await;
    state
        .notifier
        .delete_telegram_message(Some(target.chat_id.0), Some(progress.id.0))
        .await;
    match result {
        Ok(answer) => {
            let answer = answer.trim();
            let answer = if answer.is_empty() {
                "No answer returned."
            } else {
                answer
            };
            send_session(
                bot,
                state,
                target,
                session_id,
                "command",
                format!("/btw {question}\n\n{answer}"),
            )
            .await?;
        }
        Err(error) => {
            send_session(
                bot,
                state,
                target,
                session_id,
                "command",
                format!("Side question failed: {error}"),
            )
            .await?;
        }
    }
    Ok(())
}

async fn export_history(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    raw_args: &str,
    reply_session_id: Option<&str>,
    is_reply: bool,
    conversation: Conversation,
) -> Result<()> {
    let options = match parse_export_args(raw_args) {
        Ok(options) => options,
        Err(error) => {
            send(
                bot,
                target,
                format!("Usage: /export [ID] [--title TITLE] [--reveal TIME]\n{error}"),
            )
            .await?;
            return Ok(());
        }
    };

    let ExportArgs {
        session_id,
        title,
        reveal,
    } = options;
    let Some(session_id) = require_session_target(
        bot,
        state,
        target,
        conversation,
        session_id.as_deref(),
        reply_session_id,
        is_reply,
    )
    .await?
    else {
        return Ok(());
    };

    let progress = send_session_message(
        bot,
        state,
        target,
        &session_id,
        "export",
        "Exporting session history...",
    )
    .await?;
    let result = export_history_upload(bot, state, target, &session_id, title, reveal).await;
    state
        .notifier
        .delete_telegram_message(Some(target.chat_id.0), Some(progress.id.0))
        .await;
    result
}

async fn export_history_upload(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    session_id: &str,
    title: Option<String>,
    reveal: Option<String>,
) -> Result<()> {
    let directory = state.session_directory(session_id).await?;
    let session = state.get_or_placeholder_session(session_id).await?;
    let messages = match state.backend.history(session_id, &directory).await {
        Ok(messages) => messages,
        Err(error) => {
            send_session(
                bot,
                state,
                target,
                session_id,
                "export",
                format!("Export failed: {error}"),
            )
            .await?;
            return Ok(());
        }
    };
    if messages.is_empty() {
        send_session(
            bot,
            state,
            target,
            session_id,
            "export",
            "No history to export.",
        )
        .await?;
        return Ok(());
    }

    let pastes = render::history_pastes(&session, &messages, state.paste.max_bytes());
    if pastes.is_empty() {
        send_session(
            bot,
            state,
            target,
            session_id,
            "export",
            "No history to export.",
        )
        .await?;
        return Ok(());
    }

    let title = title
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| render::session_title(&session).to_string());
    let title = render::truncate(title.trim(), 200);
    let reveal = reveal
        .as_deref()
        .filter(|reveal| !reveal.eq_ignore_ascii_case("now"));

    let total = pastes.len();
    let mut urls = Vec::new();
    for (index, text) in pastes.iter().enumerate() {
        let part_title = if total == 1 {
            title.clone()
        } else {
            format!("{title} (part {}/{})", index + 1, total)
        };
        match state.paste.upload(text, &part_title, reveal).await {
            Ok(url) => urls.push(url),
            Err(error) => {
                let mut message = format!(
                    "Export failed after {} of {total} pastes: {error}",
                    urls.len()
                );
                append_export_urls(&mut message, &urls);
                send_export_message(bot, state, target, session_id, &message).await?;
                return Ok(());
            }
        }
    }

    let message = if urls.len() == 1 {
        format!("Exported session history to {}", urls[0])
    } else {
        let mut message = format!("Exported session history in {} parts:", urls.len());
        append_export_urls(&mut message, &urls);
        message
    };
    send_export_message(bot, state, target, session_id, &message).await?;

    Ok(())
}

fn append_export_urls(message: &mut String, urls: &[String]) {
    if urls.is_empty() {
        return;
    }
    for (index, url) in urls.iter().enumerate() {
        message.push_str(&format!("\n{}. {url}", index + 1));
    }
}

async fn handle_model_command(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    reply_session_id: Option<&str>,
    is_reply: bool,
    conversation: Conversation,
) -> Result<()> {
    let session_id = match resolve_session_target(
        state,
        conversation,
        None,
        reply_session_id,
        is_reply,
    )
    .await?
    {
        SessionTargetResolution::Resolved(session_id) => Some(session_id),
        SessionTargetResolution::Missing => None,
        SessionTargetResolution::UnlinkedReply => {
            send_unlinked_reply(bot, target).await?;
            return Ok(());
        }
        SessionTargetResolution::Conflict(candidates) => {
            send(bot, target, conflict_message(&candidates)).await?;
            return Ok(());
        }
    };
    send_model_list(bot, state, target, 0, session_id.as_deref(), None).await
}

async fn send_model_list(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    page: usize,
    session_id: Option<&str>,
    edit: Option<MessageId>,
) -> Result<()> {
    let directory = model_directory(state, session_id).await?;
    let models = match state.backend.list_models(&directory).await {
        Ok(models) => models,
        Err(error) => {
            let text = format!("Failed to list models: {error}");
            if let Some(message_id) = edit {
                let text = match session_id {
                    Some(session_id) => session_text(state, target, session_id, text).await?,
                    None => text,
                };
                bot.edit_message_text(target.chat_id, message_id, text)
                    .link_preview_options(no_preview())
                    .await?;
            } else if let Some(session_id) = session_id {
                send_session(bot, state, target, session_id, "model", text).await?;
            } else {
                send(bot, target, text).await?;
            }
            return Ok(());
        }
    };
    let current = match session_id {
        Some(session_id) => state
            .backend
            .get_session(session_id)
            .await?
            .and_then(|session| session.model)
            .map(|model| format!("{}/{}", model.provider_id, model.id)),
        None => None,
    };

    let page_count = models.len().div_ceil(MODEL_PAGE_SIZE).max(1);
    let page = page.min(page_count - 1);
    let start = page * MODEL_PAGE_SIZE;
    let end = (start + MODEL_PAGE_SIZE).min(models.len());
    let session_arg = session_id.unwrap_or("-");

    let mut rows = Vec::new();
    for (offset, model) in models[start..end].iter().enumerate() {
        let index = start + offset;
        rows.push(vec![InlineKeyboardButton::callback(
            model_button_label(model, current.as_deref()),
            format!("ms:{page}:{index}:{session_arg}"),
        )]);
    }
    if page > 0 || end < models.len() {
        let mut row = Vec::new();
        if page > 0 {
            row.push(InlineKeyboardButton::callback(
                "◀ Prev",
                format!("mo:{}:{session_arg}", page - 1),
            ));
        }
        if end < models.len() {
            row.push(InlineKeyboardButton::callback(
                "Next ▶",
                format!("mo:{}:{session_arg}", page + 1),
            ));
        }
        rows.push(row);
    }

    let mut text = String::from("Models");
    text.push_str(&format!(
        "\nCurrent model: {}",
        current.as_deref().unwrap_or("unknown")
    ));
    if models.is_empty() {
        text.push_str("\n\nNo models reported by the backend.");
    } else {
        text.push_str(&format!("\nPage {} of {}", page + 1, page_count));
        text.push_str("\nTap a model to switch.");
    }

    let markup = InlineKeyboardMarkup::new(rows);
    if let Some(message_id) = edit {
        let text = match session_id {
            Some(session_id) => session_text(state, target, session_id, text).await?,
            None => text,
        };
        bot.edit_message_text(target.chat_id, message_id, text)
            .reply_markup(markup)
            .link_preview_options(no_preview())
            .await?;
    } else if let Some(session_id) = session_id {
        send_session_markup(bot, state, target, session_id, "model", text, markup).await?;
    } else {
        send_markup(bot, target, text, markup).await?;
    }
    Ok(())
}

fn model_button_label(model: &ModelInfo, current: Option<&str>) -> String {
    let reference = model.reference();
    let marker = if current == Some(reference.as_str()) {
        "✓ "
    } else {
        ""
    };
    render::truncate(&format!("{marker}{reference}"), 60)
}

fn callback_session(raw: &str) -> Option<&str> {
    (raw != "-").then_some(raw)
}

async fn switch_model_from_callback(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    index: usize,
    session_id: Option<&str>,
) -> Result<()> {
    let Some(session_id) = session_id else {
        send(
            bot,
            target,
            "No session target. Reply to a session message or run /model in a session topic.",
        )
        .await?;
        return Ok(());
    };
    let directory = model_directory(state, Some(session_id)).await?;
    let models = match state.backend.list_models(&directory).await {
        Ok(models) => models,
        Err(error) => {
            send_session(
                bot,
                state,
                target,
                session_id,
                "model",
                format!("Failed to list models: {error}"),
            )
            .await?;
            return Ok(());
        }
    };
    let Some(model) = models.get(index) else {
        send_session(
            bot,
            state,
            target,
            session_id,
            "model",
            "That model is no longer available. Use /model to list models again.",
        )
        .await?;
        return Ok(());
    };
    let model_ref = ModelRef {
        provider_id: model.provider_id.clone(),
        model_id: model.model_id.clone(),
    };
    let reference = model.reference();
    match state
        .backend
        .switch_model(session_id, &directory, &model_ref)
        .await
    {
        Ok(()) => {
            send_session(
                bot,
                state,
                target,
                session_id,
                "model",
                format!("Model switched to {reference}."),
            )
            .await?;
        }
        Err(error) => {
            send_session(
                bot,
                state,
                target,
                session_id,
                "model",
                format!("Model switch failed: {error}"),
            )
            .await?;
        }
    }
    Ok(())
}

async fn model_directory(state: &AppState, session_id: Option<&str>) -> Result<String> {
    if let Some(session_id) = session_id {
        let directory = state.session_directory(session_id).await?;
        if !directory.is_empty() {
            return Ok(directory);
        }
    }
    Ok(state
        .config
        .opencode
        .directory
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default())
}

async fn send_export_message(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    session_id: &str,
    text: &str,
) -> Result<()> {
    send_session(bot, state, target, session_id, "export", text).await
}

async fn load_session(state: &AppState, session_id: &str) -> Result<Option<SessionRecord>> {
    match state.db.get_session(&state.instance_id, session_id).await? {
        Some(session) if session.state != "deleted" => Ok(Some(session)),
        Some(_) => Ok(None),
        None => match state.backend.get_session(session_id).await? {
            Some(info) => Ok(Some(state.sync_session(&info, "idle").await?)),
            None => Ok(None),
        },
    }
}

async fn open_session_topic(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    session: &SessionRecord,
) -> Result<()> {
    if let Some(conversation) = state
        .db
        .conversation_for_session(&session.session_id)
        .await?
        && conversation.thread_id.is_some()
    {
        if session.topic_closed {
            match state.notifier.reopen_topic(conversation).await {
                Ok(()) => {
                    state
                        .db
                        .set_topic_closed(&session.session_id, false)
                        .await?;
                    return send_topic_link(bot, state, target, &session.session_id, conversation)
                        .await;
                }
                Err(error) if crate::notifier::topic_not_modified(&error) => {
                    state
                        .db
                        .set_topic_closed(&session.session_id, false)
                        .await?;
                    return send_topic_link(bot, state, target, &session.session_id, conversation)
                        .await;
                }
                Err(error) if crate::notifier::topic_missing(&error) => {
                    tracing::warn!(
                        chat_id = conversation.chat_id,
                        thread_id = ?conversation.thread_id,
                        session_id = %session.session_id,
                        %error,
                        "stored session topic is missing; clearing the binding"
                    );
                    state
                        .db
                        .clear_session_conversation(&session.session_id)
                        .await?;
                    state
                        .db
                        .set_topic_closed(&session.session_id, false)
                        .await?;
                }
                Err(error) => {
                    tracing::warn!(
                        chat_id = conversation.chat_id,
                        thread_id = ?conversation.thread_id,
                        session_id = %session.session_id,
                        %error,
                        "failed to reopen session topic"
                    );
                    send_session(
                        bot,
                        state,
                        target,
                        &session.session_id,
                        "topic",
                        format!("Could not reopen the session topic: {error}"),
                    )
                    .await?;
                    return Ok(());
                }
            }
        } else {
            return send_topic_link(bot, state, target, &session.session_id, conversation).await;
        }
    }
    if !target.is_forum {
        send_session(
            bot,
            state,
            target,
            &session.session_id,
            "topic",
            "Topics require a forum supergroup; use replies to a session message here.",
        )
        .await?;
        return Ok(());
    }

    if let Some(thread_id) = target.thread_id {
        let conversation = Conversation {
            chat_id: target.chat_id.0,
            thread_id: Some(thread_id),
        };
        match state.db.conversation_session(conversation).await? {
            Some(bound) if bound == session.session_id => {
                state
                    .db
                    .set_topic_closed(&session.session_id, false)
                    .await?;
                return send_topic_link(bot, state, target, &session.session_id, conversation)
                    .await;
            }
            Some(_) => {}
            None => {
                state
                    .notifier
                    .attach_session_topic(conversation, session, "Attached")
                    .await?;
                if let Err(error) = state.notifier.replay_history(conversation, session).await {
                    tracing::warn!(
                        chat_id = conversation.chat_id,
                        thread_id = ?conversation.thread_id,
                        session_id = %session.session_id,
                        %error,
                        "failed to replay session history into its topic"
                    );
                }
                return Ok(());
            }
        }
    }

    match state
        .notifier
        .create_session_topic(target.chat_id.0, session, "Started")
        .await
    {
        Ok(conversation) => {
            send_topic_link(bot, state, target, &session.session_id, conversation).await?;
            if let Err(error) = state.notifier.replay_history(conversation, session).await {
                tracing::warn!(
                    chat_id = conversation.chat_id,
                    thread_id = ?conversation.thread_id,
                    session_id = %session.session_id,
                    %error,
                    "failed to replay session history into its topic"
                );
                let topic_target = ChatTarget {
                    chat_id: target.chat_id,
                    thread_id: conversation.thread_id,
                    is_forum: target.is_forum,
                    is_topic: conversation.thread_id.is_some(),
                };
                let _ = send_session(
                    bot,
                    state,
                    topic_target,
                    &session.session_id,
                    "topic",
                    format!("Could not replay session history: {error}"),
                )
                .await;
            }
            Ok(())
        }
        Err(error) => {
            send_session(
                bot,
                state,
                target,
                &session.session_id,
                "topic",
                format!("Could not create a topic: {error}"),
            )
            .await?;
            Ok(())
        }
    }
}

async fn send_topic_link(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    session_id: &str,
    conversation: Conversation,
) -> Result<()> {
    let Some(thread_id) = conversation.thread_id else {
        return Ok(());
    };
    let url = reqwest::Url::parse(&topic_url(conversation.chat_id, thread_id))?;
    let markup =
        InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::url("Open topic", url)]]);
    let message = send_session_markup(
        bot,
        state,
        target,
        session_id,
        "topic",
        format!("Topic: {thread_id}"),
        markup,
    )
    .await?;
    schedule_button_removal(bot.clone(), target.chat_id, message.id);
    Ok(())
}

fn schedule_button_removal(bot: Bot, chat_id: ChatId, message_id: MessageId) {
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(TOPIC_LINK_TTL_SECS)).await;
        if let Err(error) = bot.edit_message_reply_markup(chat_id, message_id).await {
            tracing::debug!(
                chat_id = chat_id.0,
                message_id = message_id.0,
                %error,
                "failed to remove scheduled inline keyboard"
            );
        }
    });
}

fn topic_url(chat_id: i64, thread_id: i32) -> String {
    let chat_id = chat_id.to_string();
    let chat_id = chat_id.strip_prefix("-100").unwrap_or(&chat_id);
    format!("https://t.me/c/{chat_id}/{thread_id}")
}

fn callback_message_id(callback: &CallbackQuery) -> Option<MessageId> {
    match &callback.message {
        Some(MaybeInaccessibleMessage::Regular(message)) => Some(message.id),
        _ => None,
    }
}

async fn delete_command_message(state: &AppState, message: &Message) {
    state
        .notifier
        .delete_telegram_message(Some(message.chat.id.0), Some(message.id.0))
        .await;
}

async fn delete_callback_message(state: &AppState, callback: &CallbackQuery) {
    if let Some(MaybeInaccessibleMessage::Regular(message)) = &callback.message {
        state
            .notifier
            .delete_telegram_message(Some(message.chat.id.0), Some(message.id.0))
            .await;
    }
}

async fn send_session_list(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    page: usize,
    edit: Option<MessageId>,
) -> Result<()> {
    let mut page = page;
    let mut sessions = state
        .db
        .list_sessions_page(
            &state.instance_id,
            page * LIST_PAGE_SIZE,
            LIST_PAGE_SIZE + 1,
        )
        .await?;
    if sessions.is_empty() && page > 0 {
        page = 0;
        sessions = state
            .db
            .list_sessions_page(&state.instance_id, 0, LIST_PAGE_SIZE + 1)
            .await?;
    }
    let has_next = sessions.len() > LIST_PAGE_SIZE;
    sessions.truncate(LIST_PAGE_SIZE);

    let mut rows = Vec::new();
    for session in &sessions {
        rows.push(vec![InlineKeyboardButton::callback(
            render::truncate(render::session_title(session), 40),
            format!("s:{}", session.session_id),
        )]);
    }
    if page > 0 || has_next {
        let mut row = Vec::new();
        if page > 0 {
            row.push(InlineKeyboardButton::callback(
                "◀ Newer",
                format!("l:{}", page - 1),
            ));
        }
        if has_next {
            row.push(InlineKeyboardButton::callback(
                "Older ▶",
                format!("l:{}", page + 1),
            ));
        }
        rows.push(row);
    }

    let text = if sessions.is_empty() {
        "No sessions.".to_string()
    } else {
        format!("Sessions (page {}). Tap one to open its topic.", page + 1)
    };
    let markup = InlineKeyboardMarkup::new(rows);
    if let Some(message_id) = edit {
        bot.edit_message_text(target.chat_id, message_id, text)
            .reply_markup(markup)
            .link_preview_options(no_preview())
            .await?;
    } else {
        send_markup(bot, target, text, markup).await?;
    }
    Ok(())
}

fn no_preview() -> LinkPreviewOptions {
    LinkPreviewOptions {
        is_disabled: true,
        url: None,
        prefer_small_media: false,
        prefer_large_media: false,
        show_above_text: false,
    }
}

async fn send_markup(
    bot: &Bot,
    target: ChatTarget,
    text: impl Into<String>,
    markup: InlineKeyboardMarkup,
) -> Result<Message> {
    let mut request = bot
        .send_message(target.chat_id, text.into())
        .reply_markup(markup)
        .link_preview_options(no_preview());
    if let Some(thread_id) = target.thread_id {
        request = request.message_thread_id(ThreadId(MessageId(thread_id)));
    }
    Ok(request.await?)
}

async fn handle_callback(bot: &Bot, state: &AppState, callback: &CallbackQuery) -> Result<()> {
    let user_id = callback.from.id.0;
    let target = ChatTarget::from_callback(callback);
    let conversation = target.conversation();
    let chat_id = target.chat_id.0;
    let _ = bot.answer_callback_query(callback.id.clone()).await;

    if !state.is_allowed_user(user_id) {
        send(bot, target, "Not authorized.").await?;
        return Ok(());
    }
    if state.config.security.require_bind && !state.db.is_bound(chat_id).await? {
        send(bot, target, "This chat is not bound.").await?;
        return Ok(());
    }

    let data = callback.data.as_deref().unwrap_or("");
    if let Some((action, request_id)) = render::parse_question_action(data) {
        handle_question_action(bot, state, target, chat_id, request_id, action).await?;
        return Ok(());
    }
    let parts: Vec<&str> = data.split(':').collect();
    match parts.as_slice() {
        ["l", page] => {
            let page = page.parse().unwrap_or(0);
            send_session_list(bot, state, target, page, callback_message_id(callback)).await?;
        }
        ["s", session_id] => {
            delete_callback_message(state, callback).await;
            if let Some(session) = load_session(state, session_id).await? {
                open_session_topic(bot, state, target, &session).await?;
            } else {
                send(bot, target, "Unknown session.").await?;
            }
        }
        ["s"] => {
            send_session_list(bot, state, target, 0, None).await?;
        }
        ["mo", page, session] => {
            send_model_list(
                bot,
                state,
                target,
                page.parse().unwrap_or(0),
                callback_session(session),
                callback_message_id(callback),
            )
            .await?;
        }
        ["ms", _page, index, session] => {
            delete_callback_message(state, callback).await;
            switch_model_from_callback(
                bot,
                state,
                target,
                index.parse().unwrap_or(0),
                callback_session(session),
            )
            .await?;
        }
        ["r", _] | ["u", _] => {
            send(bot, target, "Use /list and /topic.").await?;
        }
        ["m", session_id] => {
            state.db.set_muted(session_id, true).await?;
            send_session(
                bot,
                state,
                target,
                session_id,
                "command",
                "Muted session notifications.",
            )
            .await?;
        }
        ["p", action, request_id] => {
            let reply = match *action {
                "o" => PermissionReply::Once,
                "a" => PermissionReply::Always,
                "r" => PermissionReply::Reject,
                _ => {
                    send(bot, target, "Unknown permission action.").await?;
                    return Ok(());
                }
            };
            let Some(pending) = state
                .db
                .get_pending_request(conversation, request_id)
                .await?
            else {
                send(bot, target, "That request has expired.").await?;
                return Ok(());
            };
            if let Some(expected_chat) = pending.chat_id
                && expected_chat != chat_id
            {
                send_session(
                    bot,
                    state,
                    target,
                    &pending.session_id,
                    "permission",
                    "This request belongs to another chat.",
                )
                .await?;
                return Ok(());
            }
            if callback_expired(pending.created_at, state.config.security.callback_ttl_secs) {
                let _ = state.forget_pending_request(request_id).await;
                send_session(
                    bot,
                    state,
                    target,
                    &pending.session_id,
                    "permission",
                    "That request has expired.",
                )
                .await?;
                return Ok(());
            }
            match state
                .backend
                .reply_permission(
                    &pending.session_id,
                    &state.session_directory(&pending.session_id).await?,
                    request_id,
                    reply,
                )
                .await
            {
                Ok(()) => {
                    let request = pending.payload.as_deref().and_then(|payload| {
                        serde_json::from_str::<PermissionRequest>(payload).ok()
                    });
                    let mut text = format!("Permission response sent: {}", reply.as_str());
                    if let Some(request) = request {
                        text.push_str(&format!("\nPermission: {}", request.permission));
                        if !request.patterns.is_empty() {
                            text.push_str(&format!(
                                "\nPatterns: {}",
                                render::truncate(&request.patterns.join(", "), 1500)
                            ));
                        }
                    }
                    send_session(bot, state, target, &pending.session_id, "permission", text)
                        .await?;
                    if let Err(error) = state.forget_pending_request(request_id).await {
                        tracing::warn!(%error, request_id, "failed to remove permission request");
                    }
                }
                Err(error) => {
                    send_session(
                        bot,
                        state,
                        target,
                        &pending.session_id,
                        "permission",
                        format!("Permission failed: {error}"),
                    )
                    .await?;
                }
            }
        }
        _ => {
            send(bot, target, "Unknown action.").await?;
        }
    }

    Ok(())
}

struct PendingQuestion {
    pending: PendingRequest,
    request: QuestionRequest,
}

async fn load_pending_question(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    chat_id: i64,
    request_id: &str,
) -> Result<Option<PendingQuestion>> {
    let conversation = target.conversation();
    let Some(pending) = state
        .db
        .get_pending_request(conversation, request_id)
        .await?
    else {
        send(bot, target, "That question has expired.").await?;
        return Ok(None);
    };
    if let Some(expected_chat) = pending.chat_id
        && expected_chat != chat_id
    {
        send_session(
            bot,
            state,
            target,
            &pending.session_id,
            "question",
            "This request belongs to another chat.",
        )
        .await?;
        return Ok(None);
    }
    if callback_expired(pending.created_at, state.config.security.callback_ttl_secs) {
        let _ = state.forget_pending_request(request_id).await;
        send_session(
            bot,
            state,
            target,
            &pending.session_id,
            "question",
            "That request has expired.",
        )
        .await?;
        return Ok(None);
    }
    let Some(payload) = pending.payload.as_deref() else {
        send_session(
            bot,
            state,
            target,
            &pending.session_id,
            "question",
            "Question payload is missing.",
        )
        .await?;
        return Ok(None);
    };
    let request: QuestionRequest = serde_json::from_str(payload)?;
    Ok(Some(PendingQuestion { pending, request }))
}

fn question_step(pending: &PendingRequest, request: &QuestionRequest) -> usize {
    pending.step.min(request.questions.len().saturating_sub(1))
}

fn question_answers(pending: &PendingRequest, request: &QuestionRequest) -> Vec<Vec<String>> {
    let mut answers = pending.answers.clone();
    answers.resize(request.questions.len(), Vec::new());
    answers
}

fn rows_to_markup(rows: Vec<Vec<(String, String)>>) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(
        rows.into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|(text, data)| InlineKeyboardButton::callback(text, data))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>(),
    )
}

async fn handle_question_action(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    chat_id: i64,
    request_id: &str,
    action: render::QuestionAction,
) -> Result<()> {
    let Some(question) = load_pending_question(bot, state, target, chat_id, request_id).await?
    else {
        return Ok(());
    };
    let request = &question.request;
    let step = question_step(&question.pending, request);

    match action {
        render::QuestionAction::Select {
            question: index,
            option,
        } => {
            if index != step {
                send(
                    bot,
                    target,
                    "That button is from an older step. Use the latest message.",
                )
                .await?;
                return Ok(());
            }
            let Some(info) = request.questions.get(index) else {
                send_session(
                    bot,
                    state,
                    target,
                    &question.pending.session_id,
                    "question",
                    "Question index is invalid.",
                )
                .await?;
                return Ok(());
            };
            let Some(option) = info.options.get(option) else {
                send_session(
                    bot,
                    state,
                    target,
                    &question.pending.session_id,
                    "question",
                    "Option index is invalid.",
                )
                .await?;
                return Ok(());
            };

            let mut answers = question_answers(&question.pending, request);
            let value = option.resolved_value();
            let next_step = if info.multiple {
                let selected = &mut answers[index];
                match selected.iter().position(|answer| answer == &value) {
                    Some(position) => {
                        selected.remove(position);
                    }
                    None => selected.push(value),
                }
                step
            } else {
                answers[index] = vec![value];
                if step + 1 < request.questions.len() {
                    step + 1
                } else {
                    step
                }
            };
            save_and_show_question(
                bot,
                state,
                target,
                &question.pending,
                request,
                answers,
                next_step,
            )
            .await?;
        }
        render::QuestionAction::Back | render::QuestionAction::Next => {
            if request.questions.is_empty() {
                send_session(
                    bot,
                    state,
                    target,
                    &question.pending.session_id,
                    "question",
                    "This request has no questions.",
                )
                .await?;
                return Ok(());
            }
            let next_step = if matches!(action, render::QuestionAction::Next) {
                (step + 1).min(request.questions.len() - 1)
            } else {
                step.saturating_sub(1)
            };
            let answers = question_answers(&question.pending, request);
            save_and_show_question(
                bot,
                state,
                target,
                &question.pending,
                request,
                answers,
                next_step,
            )
            .await?;
        }
        render::QuestionAction::Submit => {
            let answers = question_answers(&question.pending, request);
            if !render::question_all_answered(request, &answers) {
                send(bot, target, "Answer every question before submitting.").await?;
                return Ok(());
            }
            submit_question(bot, state, target, &question.pending, request, answers).await?;
        }
    }
    Ok(())
}

async fn save_and_show_question(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    pending: &PendingRequest,
    request: &QuestionRequest,
    answers: Vec<Vec<String>>,
    step: usize,
) -> Result<()> {
    state
        .db
        .set_pending_progress(
            target.conversation(),
            &pending.request_id,
            answers.clone(),
            step,
            None,
        )
        .await?;
    show_question_step(bot, state, target, pending, request, &answers, step).await
}

async fn show_question_step(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    pending: &PendingRequest,
    request: &QuestionRequest,
    answers: &[Vec<String>],
    step: usize,
) -> Result<()> {
    let text = render::question_step_text(request, answers, step);
    let text = session_text(state, target, &pending.session_id, text).await?;
    let markup = rows_to_markup(render::question_step_rows(request, answers, step));

    if let Some(message_id) = pending.message_id {
        let edit = bot
            .edit_message_text(target.chat_id, MessageId(message_id), text.clone())
            .reply_markup(markup.clone())
            .link_preview_options(no_preview())
            .await;
        match edit {
            Ok(_) => return Ok(()),
            Err(teloxide::RequestError::Api(teloxide::ApiError::MessageNotModified)) => {
                return Ok(());
            }
            Err(error) => {
                tracing::warn!(
                    request_id = %pending.request_id,
                    message_id,
                    %error,
                    "failed to edit question message"
                );
            }
        }
    }

    let message = send_markup(bot, target, text, markup).await?;
    link_session_message(state, target, message.id, &pending.session_id, "question").await;
    state
        .db
        .set_pending_progress(
            target.conversation(),
            &pending.request_id,
            answers.to_vec(),
            step,
            Some(message.id.0),
        )
        .await?;
    Ok(())
}

async fn submit_question(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    pending: &PendingRequest,
    request: &QuestionRequest,
    answers: Vec<Vec<String>>,
) -> Result<()> {
    let session_id = pending.session_id.clone();
    match state
        .backend
        .reply_question(
            &session_id,
            &state.session_directory(&session_id).await?,
            &pending.request_id,
            request,
            answers.clone(),
        )
        .await
    {
        Ok(()) => {
            let _ = state.db.remove_pending_request(&pending.request_id).await;
            let summary = render::question_answer_summary(request, &answers);
            let text = session_text(state, target, &session_id, &summary).await?;
            if let Some(message_id) = pending.message_id {
                let edit = bot
                    .edit_message_text(target.chat_id, MessageId(message_id), text)
                    .reply_markup(InlineKeyboardMarkup::new(
                        Vec::<Vec<InlineKeyboardButton>>::new(),
                    ))
                    .link_preview_options(no_preview())
                    .await;
                match edit {
                    Ok(_) => return Ok(()),
                    Err(teloxide::RequestError::Api(teloxide::ApiError::MessageNotModified)) => {
                        return Ok(());
                    }
                    Err(error) => {
                        tracing::warn!(
                            request_id = %pending.request_id,
                            message_id,
                            %error,
                            "failed to edit answered question message"
                        );
                    }
                }
            }
            send_session(bot, state, target, &session_id, "question", summary).await?;
        }
        Err(error) => {
            send_session(
                bot,
                state,
                target,
                &session_id,
                "question",
                format!("Question reply failed: {error}"),
            )
            .await?;
        }
    }
    Ok(())
}

async fn send_feedback(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    session_id: &str,
    text: &str,
) -> Result<()> {
    let directory = state.session_directory(session_id).await?;
    match state
        .backend
        .prompt_async(session_id, &directory, text)
        .await
    {
        Ok(()) => {
            send_session(bot, state, target, session_id, "feedback", "Feedback sent.").await?;
        }
        Err(error) => {
            state.db.enqueue_outbox(session_id, text).await?;
            send_session(
                bot,
                state,
                target,
                session_id,
                "feedback",
                format!(
                    "Could not deliver immediately ({error}). Queued and will retry when the session is available."
                ),
            )
            .await?;
        }
    }
    Ok(())
}

async fn answer_pending_question(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    pending: &PendingRequest,
    text: &str,
) -> Result<()> {
    let Some(payload) = &pending.payload else {
        send_session(
            bot,
            state,
            target,
            &pending.session_id,
            "question",
            "Question payload is missing.",
        )
        .await?;
        return Ok(());
    };
    let request: QuestionRequest = serde_json::from_str(payload)?;
    if request.questions.is_empty() {
        send_session(
            bot,
            state,
            target,
            &pending.session_id,
            "question",
            "This request has no questions.",
        )
        .await?;
        return Ok(());
    }

    let lines: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToString::to_string)
        .collect();

    let step = question_step(pending, &request);
    let mut answers = question_answers(pending, &request);
    if request.questions.len() == 1 {
        let question = &request.questions[0];
        answers[0] = if question.multiple {
            text.split(['\n', ','])
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string)
                .collect()
        } else {
            vec![text.trim().to_string()]
        };
    } else if lines.len() >= request.questions.len() {
        answers = lines
            .iter()
            .take(request.questions.len())
            .map(|line| vec![line.clone()])
            .collect();
    } else {
        for (offset, line) in lines.iter().enumerate() {
            let Some(index) = step.checked_add(offset) else {
                break;
            };
            let Some(question) = request.questions.get(index) else {
                break;
            };
            answers[index] = if question.multiple {
                line.split(',')
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(ToString::to_string)
                    .collect()
            } else {
                vec![line.clone()]
            };
        }
    }

    if render::question_all_answered(&request, &answers) {
        return submit_question(bot, state, target, pending, &request, answers).await;
    }

    let next = (step..request.questions.len())
        .chain(0..step)
        .find(|index| answers[*index].is_empty())
        .unwrap_or(step);
    save_and_show_question(bot, state, target, pending, &request, answers, next).await?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum SessionTargetResolution {
    Resolved(String),
    Missing,
    UnlinkedReply,
    Conflict(Vec<(&'static str, String)>),
}

fn resolve_targets(
    topic: Option<&str>,
    explicit: Option<&str>,
    reply: Option<&str>,
    is_reply: bool,
) -> SessionTargetResolution {
    if is_reply && reply.is_none() {
        return SessionTargetResolution::UnlinkedReply;
    }
    let mut candidates = Vec::new();
    if let Some(session_id) = topic {
        candidates.push(("topic", session_id));
    }
    if let Some(session_id) = explicit {
        candidates.push(("explicit", session_id));
    }
    if let Some(session_id) = reply {
        candidates.push(("reply", session_id));
    }
    let Some(first) = candidates.first() else {
        return SessionTargetResolution::Missing;
    };
    if candidates
        .iter()
        .all(|(_, session_id)| *session_id == first.1)
    {
        return SessionTargetResolution::Resolved(first.1.to_string());
    }
    SessionTargetResolution::Conflict(
        candidates
            .into_iter()
            .map(|(source, session_id)| (source, session_id.to_string()))
            .collect(),
    )
}

async fn resolve_session_target(
    state: &AppState,
    conversation: Conversation,
    explicit: Option<&str>,
    reply: Option<&str>,
    is_reply: bool,
) -> Result<SessionTargetResolution> {
    let topic = state.db.conversation_session(conversation).await?;
    Ok(resolve_targets(topic.as_deref(), explicit, reply, is_reply))
}

async fn require_session_target(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    conversation: Conversation,
    explicit: Option<&str>,
    reply: Option<&str>,
    is_reply: bool,
) -> Result<Option<String>> {
    match resolve_session_target(state, conversation, explicit, reply, is_reply).await? {
        SessionTargetResolution::Resolved(session_id) => Ok(Some(session_id)),
        SessionTargetResolution::Missing => {
            send(
                bot,
                target,
                "No session target. Pass a session ID, reply to a session message, or run this in a bound topic.",
            )
            .await?;
            Ok(None)
        }
        SessionTargetResolution::UnlinkedReply => {
            send_unlinked_reply(bot, target).await?;
            Ok(None)
        }
        SessionTargetResolution::Conflict(candidates) => {
            send(bot, target, conflict_message(&candidates)).await?;
            Ok(None)
        }
    }
}

fn conflict_message(candidates: &[(&'static str, String)]) -> String {
    let mut message = String::from("Conflicting session targets; refusing to choose:");
    for (source, session_id) in candidates {
        message.push_str(&format!("\n- {source}: {session_id}"));
    }
    message
}

async fn send_unlinked_reply(bot: &Bot, target: ChatTarget) -> Result<()> {
    send(
        bot,
        target,
        "This reply isn't linked to a session. Reply to a session message or pass a session ID.",
    )
    .await
}

fn resolve_directory(requested: &str, base: &str) -> PathBuf {
    let expanded = if requested == "~" {
        dirs::home_dir().unwrap_or_else(|| PathBuf::from(requested))
    } else if let Some(rest) = requested.strip_prefix("~/") {
        dirs::home_dir()
            .map(|home| home.join(rest))
            .unwrap_or_else(|| PathBuf::from(requested))
    } else {
        PathBuf::from(requested)
    };
    if expanded.is_absolute() {
        expanded
    } else {
        PathBuf::from(base).join(expanded)
    }
}

async fn session_text(
    state: &AppState,
    target: ChatTarget,
    session_id: &str,
    text: impl Into<String>,
) -> Result<String> {
    let text = text.into();
    if target.thread_id.is_some() || session_id.is_empty() {
        return Ok(text);
    }
    let session = state.get_or_placeholder_session(session_id).await?;
    Ok(render::with_session_identity(&session, &text))
}

async fn send_session(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    session_id: &str,
    kind: &str,
    text: impl Into<String>,
) -> Result<()> {
    let text = text.into();
    let max_chars = state.config.notify.max_telegram_chars;
    let chunks = if target.thread_id.is_none() && !session_id.is_empty() {
        let session = state.get_or_placeholder_session(session_id).await?;
        render::chunk_with_prefix(&text, max_chars, &render::session_identity(&session))
    } else {
        render::chunk_text(&text, max_chars)
    };
    for chunk in chunks {
        send_linked(bot, state, target, session_id, kind, chunk).await?;
    }
    Ok(())
}

async fn send_session_message(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    session_id: &str,
    kind: &str,
    text: impl Into<String>,
) -> Result<Message> {
    let text = session_text(state, target, session_id, text).await?;
    let message = send_message(bot, target, text).await?;
    link_session_message(state, target, message.id, session_id, kind).await;
    Ok(message)
}

async fn send_session_markup(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    session_id: &str,
    kind: &str,
    text: impl Into<String>,
    markup: InlineKeyboardMarkup,
) -> Result<Message> {
    let text = session_text(state, target, session_id, text).await?;
    let message = send_markup(bot, target, text, markup).await?;
    link_session_message(state, target, message.id, session_id, kind).await;
    Ok(message)
}

async fn link_session_message(
    state: &AppState,
    target: ChatTarget,
    message_id: MessageId,
    session_id: &str,
    kind: &str,
) {
    if let Err(error) = state
        .db
        .store_telegram_message(target.chat_id.0, message_id.0, session_id, kind)
        .await
    {
        tracing::warn!(
            chat_id = target.chat_id.0,
            message_id = message_id.0,
            session_id,
            %error,
            "failed to link telegram message to session"
        );
    }
}

async fn send_message(bot: &Bot, target: ChatTarget, text: impl Into<String>) -> Result<Message> {
    let mut request = bot
        .send_message(target.chat_id, text.into())
        .link_preview_options(LinkPreviewOptions {
            is_disabled: true,
            url: None,
            prefer_small_media: false,
            prefer_large_media: false,
            show_above_text: false,
        });
    if let Some(thread_id) = target.thread_id {
        request = request.message_thread_id(ThreadId(MessageId(thread_id)));
    }
    Ok(request.await?)
}

async fn send(bot: &Bot, target: ChatTarget, text: impl Into<String>) -> Result<()> {
    send_message(bot, target, text).await?;
    Ok(())
}

async fn send_linked(
    bot: &Bot,
    state: &AppState,
    target: ChatTarget,
    session_id: &str,
    kind: &str,
    text: impl Into<String>,
) -> Result<()> {
    let message = send_message(bot, target, text).await?;
    link_session_message(state, target, message.id, session_id, kind).await;
    Ok(())
}

fn callback_expired(created_at: i64, ttl_secs: u64) -> bool {
    ttl_secs > 0 && crate::state::now().saturating_sub(created_at) > ttl_secs as i64
}

fn parse_command(text: &str) -> Option<ParsedCommand<'_>> {
    let rest = text.trim().strip_prefix('/')?;
    let (head, raw_args) = rest
        .split_once(|ch: char| ch.is_whitespace())
        .unwrap_or((rest, ""));
    let command = head.split('@').next().unwrap_or("");
    let raw_args = raw_args.trim();
    Some(ParsedCommand {
        command,
        args: raw_args.split_whitespace().collect(),
        raw_args,
    })
}

fn parse_btw_args(input: &str) -> (Option<String>, Option<String>) {
    let input = input.trim();
    if input.is_empty() {
        return (None, None);
    }
    if let Some((first, rest)) = input.split_once(char::is_whitespace)
        && first.starts_with("ses_")
        && !rest.trim().is_empty()
    {
        return (Some(first.to_string()), Some(rest.trim().to_string()));
    }
    (None, Some(input.to_string()))
}

fn side_question_prompt(question: &str) -> String {
    format!("{SIDE_QUESTION_INSTRUCTIONS}\n\n{question}")
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ExportArgs {
    session_id: Option<String>,
    title: Option<String>,
    reveal: Option<String>,
}

fn parse_export_args(input: &str) -> std::result::Result<ExportArgs, String> {
    let mut options = ExportArgs::default();
    let mut tokens = split_args(input).into_iter();
    while let Some(token) = tokens.next() {
        match token.as_str() {
            "--title" => match tokens.next() {
                Some(value) => options.title = Some(value),
                None => return Err("--title requires a value".to_string()),
            },
            "--reveal" => match tokens.next() {
                Some(value) => options.reveal = Some(value),
                None => return Err("--reveal requires a value".to_string()),
            },
            value if value.starts_with("--") => {
                return Err(format!("unknown option {value}"));
            }
            value if options.session_id.is_none() => {
                options.session_id = Some(value.to_string());
            }
            value => return Err(format!("unexpected argument {value}")),
        }
    }
    Ok(options)
}

fn split_args(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut started = false;

    for ch in input.chars() {
        match quote {
            Some(expected) => {
                if ch == expected {
                    quote = None;
                } else {
                    current.push(ch);
                }
                started = true;
            }
            None => match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    started = true;
                }
                ch if ch.is_whitespace() => {
                    if started {
                        args.push(std::mem::take(&mut current));
                        started = false;
                    }
                }
                ch => {
                    current.push(ch);
                    started = true;
                }
            },
        }
    }
    if started {
        args.push(current);
    }
    args
}

fn parse_new_args(input: &str) -> (Option<String>, Option<String>) {
    let input = input.trim();
    if input.is_empty() {
        return (None, None);
    }
    if let Some(prompt) = input.strip_prefix("--") {
        let prompt = prompt.trim();
        return (None, (!prompt.is_empty()).then(|| prompt.to_string()));
    }
    let (directory, rest) = parse_first_argument(input);
    let rest = rest.trim();
    let rest = rest.strip_prefix("--").map(str::trim).unwrap_or(rest);
    let prompt = (!rest.is_empty()).then(|| rest.to_string());
    (Some(directory), prompt)
}

fn parse_first_argument(input: &str) -> (String, &str) {
    if let Some(rest) = input.strip_prefix('"') {
        return match rest.split_once('"') {
            Some((directory, rest)) => (directory.to_string(), rest),
            None => (rest.to_string(), ""),
        };
    }
    if let Some(rest) = input.strip_prefix('\'') {
        return match rest.split_once('\'') {
            Some((directory, rest)) => (directory.to_string(), rest),
            None => (rest.to_string(), ""),
        };
    }
    match input.split_once(|ch: char| ch.is_whitespace()) {
        Some((directory, rest)) => (directory.to_string(), rest),
        None => (input.to_string(), ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_the_synthetic_topic_root_reply() {
        let json = r#"{
            "chat":{"id":-1001847508954,"is_forum":true,"title":"twest","type":"supergroup"},
            "date":1675229140,
            "from":{"first_name":"u","id":1,"is_bot":false},
            "is_topic_message":true,
            "message_id":5,
            "message_thread_id":4,
            "reply_to_message":{
                "chat":{"id":-1001847508954,"is_forum":true,"title":"twest","type":"supergroup"},
                "date":1675229139,
                "forum_topic_created":{"icon_color":9367192,"name":"topic"},
                "from":{"first_name":"u","id":1,"is_bot":false},
                "is_topic_message":true,
                "message_id":4,
                "message_thread_id":4
            },
            "text":"hello"
        }"#;
        let message: Message = serde_json::from_str(json).unwrap();
        assert!(topic_root_reply(&message).is_some());
        assert!(!is_effective_reply(&message, None));
        assert!(is_effective_reply(&message, Some("ses_1")));
    }

    #[test]
    fn keeps_real_replies_to_topic_messages() {
        let json = r#"{
            "chat":{"id":-1001847508954,"is_forum":true,"title":"twest","type":"supergroup"},
            "date":1675229140,
            "from":{"first_name":"u","id":1,"is_bot":false},
            "is_topic_message":true,
            "message_id":5,
            "message_thread_id":4,
            "reply_to_message":{
                "chat":{"id":-1001847508954,"is_forum":true,"title":"twest","type":"supergroup"},
                "date":1675229139,
                "from":{"first_name":"u","id":1,"is_bot":false},
                "is_topic_message":true,
                "message_id":3,
                "message_thread_id":4,
                "text":"earlier"
            },
            "text":"hello"
        }"#;
        let message: Message = serde_json::from_str(json).unwrap();
        assert!(topic_root_reply(&message).is_none());
        assert_eq!(message.reply_to_message().map(|reply| reply.id.0), Some(3));
        assert!(is_effective_reply(&message, None));
    }

    #[test]
    fn resolves_a_single_session_target() {
        assert_eq!(
            resolve_targets(Some("ses_topic"), None, None, false),
            SessionTargetResolution::Resolved("ses_topic".to_string())
        );
        assert_eq!(
            resolve_targets(None, Some("ses_explicit"), None, false),
            SessionTargetResolution::Resolved("ses_explicit".to_string())
        );
        assert_eq!(
            resolve_targets(None, None, Some("ses_reply"), true),
            SessionTargetResolution::Resolved("ses_reply".to_string())
        );
        assert_eq!(
            resolve_targets(Some("ses_1"), Some("ses_1"), Some("ses_1"), true),
            SessionTargetResolution::Resolved("ses_1".to_string())
        );
    }

    #[test]
    fn unlinked_replies_never_fall_back_to_the_topic() {
        assert_eq!(
            resolve_targets(Some("ses_topic"), None, None, true),
            SessionTargetResolution::UnlinkedReply
        );
        assert_eq!(
            resolve_targets(Some("ses_topic"), Some("ses_explicit"), None, true),
            SessionTargetResolution::UnlinkedReply
        );
    }

    #[test]
    fn errors_when_no_session_target_exists() {
        assert_eq!(
            resolve_targets(None, None, None, false),
            SessionTargetResolution::Missing
        );
    }

    #[test]
    fn errors_when_session_targets_conflict() {
        assert!(matches!(
            resolve_targets(Some("ses_topic"), Some("ses_explicit"), None, false),
            SessionTargetResolution::Conflict(_)
        ));
        assert!(matches!(
            resolve_targets(Some("ses_topic"), None, Some("ses_reply"), true),
            SessionTargetResolution::Conflict(_)
        ));
        assert!(matches!(
            resolve_targets(None, Some("ses_explicit"), Some("ses_reply"), true),
            SessionTargetResolution::Conflict(_)
        ));
    }

    #[test]
    fn resolves_relative_directory_under_base() {
        assert_eq!(
            resolve_directory("project", "/tmp/base"),
            PathBuf::from("/tmp/base/project")
        );
    }

    #[test]
    fn resolves_absolute_directory_as_is() {
        assert_eq!(
            resolve_directory("/tmp/project", "/tmp/base"),
            PathBuf::from("/tmp/project")
        );
    }

    #[test]
    fn parses_new_directory_only() {
        assert_eq!(
            parse_new_args("/tmp/project"),
            (Some("/tmp/project".to_string()), None)
        );
    }

    #[test]
    fn parses_new_directory_and_prompt() {
        assert_eq!(
            parse_new_args("/tmp/project fix the build"),
            (
                Some("/tmp/project".to_string()),
                Some("fix the build".to_string())
            )
        );
    }

    #[test]
    fn parses_quoted_new_directory() {
        assert_eq!(
            parse_new_args("\"/tmp/my project\" fix the build"),
            (
                Some("/tmp/my project".to_string()),
                Some("fix the build".to_string())
            )
        );
    }

    #[test]
    fn parses_new_prompt_without_directory() {
        assert_eq!(
            parse_new_args("-- fix the build"),
            (None, Some("fix the build".to_string()))
        );
    }

    #[test]
    fn parses_new_directory_separator() {
        assert_eq!(
            parse_new_args("/tmp/project -- fix the build"),
            (
                Some("/tmp/project".to_string()),
                Some("fix the build".to_string())
            )
        );
    }

    #[test]
    fn parses_btw_question_and_optional_session_id() {
        assert_eq!(
            parse_btw_args("why did the test fail?"),
            (None, Some("why did the test fail?".to_string()))
        );
        assert_eq!(
            parse_btw_args("ses_1 why did the test fail?"),
            (
                Some("ses_1".to_string()),
                Some("why did the test fail?".to_string())
            )
        );
        assert_eq!(parse_btw_args("ses_1"), (None, Some("ses_1".to_string())));
        assert_eq!(parse_btw_args("  "), (None, None));
    }

    #[test]
    fn formats_side_question_prompt() {
        let prompt = side_question_prompt("why did the test fail?");
        assert!(prompt.starts_with(SIDE_QUESTION_INSTRUCTIONS));
        assert!(prompt.ends_with("\n\nwhy did the test fail?"));
    }

    #[test]
    fn parses_export_options() {
        assert_eq!(
            parse_export_args("ses_1 --title \"Release notes\" --reveal '2030-01-01 00:00'"),
            Ok(ExportArgs {
                session_id: Some("ses_1".to_string()),
                title: Some("Release notes".to_string()),
                reveal: Some("2030-01-01 00:00".to_string()),
            })
        );
    }

    #[test]
    fn rejects_export_options_without_values() {
        assert_eq!(
            parse_export_args("--title"),
            Err("--title requires a value".to_string())
        );
        assert_eq!(
            parse_export_args("--reveal"),
            Err("--reveal requires a value".to_string())
        );
    }

    #[test]
    fn callback_expiry_uses_configured_ttl() {
        let now = crate::state::now();
        assert!(!callback_expired(now, 3600));
        assert!(callback_expired(now - 3601, 3600));
        assert!(!callback_expired(now - 10_000, 0));
    }

    fn model(
        provider_id: &str,
        provider_name: &str,
        model_id: &str,
        model_name: &str,
    ) -> ModelInfo {
        ModelInfo {
            provider_id: provider_id.to_string(),
            provider_name: provider_name.to_string(),
            model_id: model_id.to_string(),
            model_name: model_name.to_string(),
            context_limit: Some(200_000),
        }
    }

    #[test]
    fn model_buttons_mark_the_current_model() {
        let model = model("openai", "OpenAI", "gpt-5", "GPT-5");
        assert_eq!(model_button_label(&model, None), "openai/gpt-5");
        assert_eq!(
            model_button_label(&model, Some("openai/gpt-5")),
            "✓ openai/gpt-5"
        );
        assert_eq!(
            model_button_label(&model, Some("anthropic/claude")),
            "openai/gpt-5"
        );
    }

    #[test]
    fn model_callback_session_supports_missing_session() {
        assert_eq!(callback_session("-"), None);
        assert_eq!(callback_session("ses_1"), Some("ses_1"));
    }

    #[test]
    fn model_callback_data_fits_telegram_limit() {
        let session = "ses_0123456789abcdef0123456789abcdef";
        let data = format!("ms:999:9999:{session}");
        assert!(data.len() <= 64);
    }
}
