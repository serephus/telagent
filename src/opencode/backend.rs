use std::{
    collections::{HashMap, HashSet},
    pin::Pin,
};

use async_trait::async_trait;
use futures_util::Stream;

use crate::opencode::types::{
    MessageWithParts, ModelInfo, ModelRef, PermissionReply, PermissionRequest, QuestionRequest,
    RawEvent, SessionContext, SessionInfo, SessionStatus,
};

pub type EventStream = Pin<Box<dyn Stream<Item = anyhow::Result<RawEvent>> + Send>>;

#[async_trait]
pub trait OpenCodeBackend: Send + Sync {
    fn name(&self) -> &'static str;

    async fn health(&self) -> anyhow::Result<()>;

    async fn list_sessions(&self) -> anyhow::Result<Vec<SessionInfo>>;

    async fn get_session(&self, session_id: &str) -> anyhow::Result<Option<SessionInfo>>;

    async fn create_session(&self, directory: &str) -> anyhow::Result<SessionInfo>;

    async fn compact_session(&self, session_id: &str, directory: &str) -> anyhow::Result<()>;

    async fn list_models(&self, directory: &str) -> anyhow::Result<Vec<ModelInfo>>;

    async fn switch_model(
        &self,
        session_id: &str,
        directory: &str,
        model: &ModelRef,
    ) -> anyhow::Result<()>;

    async fn session_context(
        &self,
        session_id: &str,
        directory: &str,
    ) -> anyhow::Result<Option<SessionContext>>;

    async fn session_statuses(&self) -> anyhow::Result<HashMap<String, SessionStatus>>;

    async fn messages(
        &self,
        session_id: &str,
        directory: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<MessageWithParts>>;

    async fn history(
        &self,
        session_id: &str,
        directory: &str,
    ) -> anyhow::Result<Vec<MessageWithParts>>;

    async fn prompt_async(
        &self,
        session_id: &str,
        directory: &str,
        text: &str,
    ) -> anyhow::Result<()>;

    async fn generate(
        &self,
        session_id: &str,
        directory: &str,
        prompt: &str,
    ) -> anyhow::Result<String>;

    async fn abort(&self, session_id: &str, directory: &str) -> anyhow::Result<()>;

    async fn reply_permission(
        &self,
        session_id: &str,
        directory: &str,
        request_id: &str,
        reply: PermissionReply,
    ) -> anyhow::Result<()>;

    async fn pending_permission_ids(
        &self,
        session_id: &str,
        directory: &str,
    ) -> anyhow::Result<Option<HashSet<String>>>;

    async fn pending_question_ids(
        &self,
        session_id: &str,
        directory: &str,
    ) -> anyhow::Result<Option<HashSet<String>>>;

    async fn reply_question(
        &self,
        session_id: &str,
        directory: &str,
        request_id: &str,
        request: &QuestionRequest,
        answers: Vec<Vec<String>>,
    ) -> anyhow::Result<()>;

    async fn event_stream(&self) -> anyhow::Result<EventStream>;

    fn normalize_event(&self, raw: RawEvent) -> AgentEvent;
}

#[derive(Debug, Clone)]
pub enum AgentEvent {
    SessionCreated(SessionInfo),
    SessionUpdated(SessionInfo),
    SessionDeleted(String),
    SessionStatus {
        session_id: String,
        status: SessionStatus,
    },
    SessionIdle(String),
    SessionError {
        session_id: String,
        message: String,
    },
    PermissionAsked(PermissionRequest),
    PermissionReplied {
        session_id: String,
        request_id: String,
        reply: String,
    },
    QuestionAsked(QuestionRequest),
    QuestionReplied {
        session_id: Option<String>,
        request_id: String,
    },
    AssistantText {
        session_id: String,
        message_id: String,
        part_id: String,
        text: String,
    },
    Other(String),
}

impl AgentEvent {
    pub fn kind(&self) -> &str {
        match self {
            Self::SessionCreated(_) => "session.created",
            Self::SessionUpdated(_) => "session.updated",
            Self::SessionDeleted(_) => "session.deleted",
            Self::SessionStatus { .. } => "session.status",
            Self::SessionIdle(_) => "session.idle",
            Self::SessionError { .. } => "session.error",
            Self::PermissionAsked(_) => "permission.asked",
            Self::PermissionReplied { .. } => "permission.replied",
            Self::QuestionAsked(_) => "question.asked",
            Self::QuestionReplied { .. } => "question.replied",
            Self::AssistantText { .. } => "assistant.text",
            Self::Other(kind) => kind,
        }
    }
}

/// V1 emits text parts for both user and assistant messages. The backend keeps
/// a message-id-to-role map so only assistant text is forwarded.
pub fn normalize_v1_event_with_roles(
    raw: RawEvent,
    roles: &mut HashMap<String, String>,
) -> AgentEvent {
    let props = &raw.properties;
    match raw.event_type.as_str() {
        "session.created" | "session.updated" => {
            if let Some(info) = crate::opencode::types::session_event_info(props) {
                if raw.event_type == "session.created" {
                    AgentEvent::SessionCreated(info)
                } else {
                    AgentEvent::SessionUpdated(info)
                }
            } else {
                AgentEvent::Other(raw.event_type)
            }
        }
        "session.deleted" => crate::opencode::types::session_event_id(props)
            .map(AgentEvent::SessionDeleted)
            .unwrap_or(AgentEvent::Other(raw.event_type)),
        "session.status" => {
            let session_id = crate::opencode::types::session_event_id(props);
            let status = props
                .get("status")
                .cloned()
                .and_then(|value| serde_json::from_value(value).ok());
            match (session_id, status) {
                (Some(session_id), Some(status)) => {
                    AgentEvent::SessionStatus { session_id, status }
                }
                _ => AgentEvent::Other(raw.event_type),
            }
        }
        "session.idle" => crate::opencode::types::session_event_id(props)
            .map(AgentEvent::SessionIdle)
            .unwrap_or(AgentEvent::Other(raw.event_type)),
        "session.error" => {
            let session_id = crate::opencode::types::session_event_id(props);
            let message = props
                .get("error")
                .map(error_message)
                .unwrap_or_else(|| "unknown error".to_string());
            session_id
                .map(|session_id| AgentEvent::SessionError {
                    session_id,
                    message,
                })
                .unwrap_or(AgentEvent::Other(raw.event_type))
        }
        "permission.asked" => serde_json::from_value(props.clone())
            .map(AgentEvent::PermissionAsked)
            .unwrap_or(AgentEvent::Other(raw.event_type)),
        "permission.replied" => {
            let session_id = crate::opencode::types::session_event_id(props).unwrap_or_default();
            let request_id = props
                .get("requestID")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let reply = props
                .get("reply")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            AgentEvent::PermissionReplied {
                session_id,
                request_id,
                reply,
            }
        }
        "question.asked" => serde_json::from_value(props.clone())
            .map(AgentEvent::QuestionAsked)
            .unwrap_or(AgentEvent::Other(raw.event_type)),
        "question.replied" | "question.rejected" => {
            let request_id = props
                .get("requestID")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let session_id = crate::opencode::types::session_event_id(props);
            AgentEvent::QuestionReplied {
                session_id,
                request_id,
            }
        }
        "message.updated" => {
            if let Some(info) = props.get("info") {
                let id = info.get("id").and_then(|v| v.as_str());
                let role = info.get("role").and_then(|v| v.as_str());
                if let (Some(id), Some(role)) = (id, role) {
                    roles.insert(id.to_string(), role.to_string());
                }
            }
            AgentEvent::Other(raw.event_type)
        }
        "message.part.updated" => {
            assistant_text_from_v1(props, roles).unwrap_or(AgentEvent::Other(raw.event_type))
        }
        other => AgentEvent::Other(other.to_string()),
    }
}

fn assistant_text_from_v1(
    props: &serde_json::Value,
    roles: &HashMap<String, String>,
) -> Option<AgentEvent> {
    let part = props.get("part")?;
    if part.get("type").and_then(|v| v.as_str())? != "text" {
        return None;
    }
    if part
        .get("synthetic")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || part
            .get("ignored")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    {
        return None;
    }
    let completed = part.get("time").and_then(|time| time.get("end")).is_some();
    if !completed {
        return None;
    }
    let session_id = part
        .get("sessionID")
        .and_then(|v| v.as_str())
        .or_else(|| props.get("sessionID").and_then(|v| v.as_str()))?;
    let message_id = part.get("messageID").and_then(|v| v.as_str())?;
    if roles.get(message_id).map(String::as_str) != Some("assistant") {
        return None;
    }
    let part_id = part
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("text")
        .to_string();
    let text = part.get("text").and_then(|v| v.as_str())?.trim();
    if text.is_empty() {
        return None;
    }
    Some(AgentEvent::AssistantText {
        session_id: session_id.to_string(),
        message_id: message_id.to_string(),
        part_id,
        text: text.to_string(),
    })
}

fn error_message(value: &serde_json::Value) -> String {
    if let Some(message) = value.get("message").and_then(|v| v.as_str()) {
        return message.to_string();
    }
    if let Some(message) = value
        .get("data")
        .and_then(|v| v.get("message"))
        .and_then(|v| v.as_str())
    {
        return message.to_string();
    }
    value.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(value: &str) -> RawEvent {
        serde_json::from_str(value).unwrap()
    }

    #[test]
    fn normalizes_idle_event() {
        let event = normalize_v1_event_with_roles(
            raw(r#"{"type":"session.idle","properties":{"sessionID":"ses_1"}}"#),
            &mut HashMap::new(),
        );
        assert!(matches!(event, AgentEvent::SessionIdle(id) if id == "ses_1"));
    }

    #[test]
    fn normalizes_status_event() {
        let event = normalize_v1_event_with_roles(
            raw(
                r#"{"type":"session.status","properties":{"sessionID":"ses_1","status":{"type":"busy"}}}"#,
            ),
            &mut HashMap::new(),
        );
        match event {
            AgentEvent::SessionStatus { session_id, status } => {
                assert_eq!(session_id, "ses_1");
                assert_eq!(status, SessionStatus::Busy);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn forwards_completed_assistant_text() {
        let mut roles = HashMap::new();
        normalize_v1_event_with_roles(
            raw(
                r#"{"type":"message.updated","properties":{"info":{"id":"msg_1","role":"assistant"}}}"#,
            ),
            &mut roles,
        );
        let event = normalize_v1_event_with_roles(
            raw(
                r#"{"type":"message.part.updated","properties":{"part":{"id":"part_1","sessionID":"ses_1","messageID":"msg_1","type":"text","text":"checking the build","time":{"start":1,"end":2}}}}"#,
            ),
            &mut roles,
        );
        match event {
            AgentEvent::AssistantText {
                session_id,
                message_id,
                part_id,
                text,
            } => {
                assert_eq!(session_id, "ses_1");
                assert_eq!(message_id, "msg_1");
                assert_eq!(part_id, "part_1");
                assert_eq!(text, "checking the build");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn ignores_user_and_incomplete_v1_text() {
        let mut roles = HashMap::new();
        normalize_v1_event_with_roles(
            raw(
                r#"{"type":"message.updated","properties":{"info":{"id":"msg_user","role":"user"}}}"#,
            ),
            &mut roles,
        );
        let user_text = normalize_v1_event_with_roles(
            raw(
                r#"{"type":"message.part.updated","properties":{"part":{"id":"part_1","sessionID":"ses_1","messageID":"msg_user","type":"text","text":"hi","time":{"start":1,"end":2}}}}"#,
            ),
            &mut roles,
        );
        assert!(matches!(user_text, AgentEvent::Other(_)));

        let mut roles = HashMap::new();
        normalize_v1_event_with_roles(
            raw(
                r#"{"type":"message.updated","properties":{"info":{"id":"msg_1","role":"assistant"}}}"#,
            ),
            &mut roles,
        );
        let incomplete = normalize_v1_event_with_roles(
            raw(
                r#"{"type":"message.part.updated","properties":{"part":{"id":"part_1","sessionID":"ses_1","messageID":"msg_1","type":"text","text":"partial","time":{"start":1}}}}"#,
            ),
            &mut roles,
        );
        assert!(matches!(incomplete, AgentEvent::Other(_)));
    }
}
