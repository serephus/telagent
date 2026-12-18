use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::{Client, RequestBuilder, StatusCode};
use reqwest_eventsource::{Event, EventSource};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::{
    config::OpenCodeConfig,
    opencode::{
        backend::{EventStream, OpenCodeBackend},
        types::{
            MessageWithParts, ModelInfo, ModelRef, PermissionReply, PermissionRequest,
            QuestionRequest, RawEvent, SessionContext, SessionInfo, SessionStatus,
        },
    },
};

#[derive(Clone)]
pub struct V1Http {
    client: Client,
    base_url: String,
    username: String,
    password: Option<String>,
    events_path: String,
    message_roles: Arc<Mutex<HashMap<String, String>>>,
}

impl V1Http {
    pub fn new(config: &OpenCodeConfig) -> Result<Self> {
        let password = match config.password_file.as_deref() {
            Some(path) => Some(
                std::fs::read_to_string(path)
                    .with_context(|| format!("failed to read {}", path.display()))?
                    .trim()
                    .to_string(),
            ),
            None => None,
        };

        Ok(Self {
            client: Client::builder()
                .build()
                .context("failed to create HTTP client")?,
            base_url: config.url.trim_end_matches('/').to_string(),
            username: config.username.clone(),
            password,
            events_path: config.events_path.clone(),
            message_roles: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    fn request(&self, method: reqwest::Method, path: &str) -> RequestBuilder {
        let url = format!("{}{}", self.base_url, path);
        let mut request = self.client.request(method, url);
        if let Some(password) = &self.password {
            request = request.basic_auth(&self.username, Some(password));
        }
        request
    }

    async fn get_json<T: DeserializeOwned>(&self, path: &str, directory: &str) -> Result<T> {
        let response = self
            .request(reqwest::Method::GET, path)
            .query(&directory_query(directory))
            .send()
            .await?;
        decode(response).await
    }

    async fn get_json_optional<T: DeserializeOwned>(
        &self,
        path: &str,
        directory: &str,
    ) -> Result<Option<T>> {
        let response = self
            .request(reqwest::Method::GET, path)
            .query(&directory_query(directory))
            .send()
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        decode(response).await.map(Some)
    }

    async fn post_json<B: Serialize>(&self, path: &str, directory: &str, body: &B) -> Result<()> {
        let response = self
            .request(reqwest::Method::POST, path)
            .query(&directory_query(directory))
            .json(body)
            .send()
            .await?;
        ensure_success(response).await
    }

    async fn post_json_decode<T: DeserializeOwned, B: Serialize>(
        &self,
        path: &str,
        directory: &str,
        body: &B,
    ) -> Result<T> {
        let response = self
            .request(reqwest::Method::POST, path)
            .query(&directory_query(directory))
            .json(body)
            .send()
            .await?;
        decode(response).await
    }

    async fn post_empty(&self, path: &str, directory: &str) -> Result<()> {
        let response = self
            .request(reqwest::Method::POST, path)
            .query(&directory_query(directory))
            .send()
            .await?;
        ensure_success(response).await
    }

    fn event_request(&self) -> RequestBuilder {
        self.request(reqwest::Method::GET, &self.events_path)
    }
}

#[async_trait]
impl OpenCodeBackend for V1Http {
    fn name(&self) -> &'static str {
        "opencode-v1-http"
    }

    async fn health(&self) -> Result<()> {
        let response = self
            .request(reqwest::Method::GET, "/global/health")
            .send()
            .await?;
        ensure_success(response).await
    }

    async fn list_sessions(&self) -> Result<Vec<SessionInfo>> {
        self.get_json("/session", "").await
    }

    async fn get_session(&self, session_id: &str) -> Result<Option<SessionInfo>> {
        self.get_json_optional(&format!("/session/{session_id}"), "")
            .await
    }

    async fn create_session(&self, directory: &str) -> Result<SessionInfo> {
        #[derive(Serialize)]
        struct Body {}

        self.post_json_decode("/session", directory, &Body {}).await
    }

    async fn compact_session(&self, session_id: &str, directory: &str) -> Result<()> {
        let session = self
            .get_session(session_id)
            .await?
            .context("session not found")?;
        let model = session.model.context("session has no model")?;

        #[derive(Serialize)]
        struct Body {
            #[serde(rename = "providerID")]
            provider_id: String,
            #[serde(rename = "modelID")]
            model_id: String,
        }

        self.post_json(
            &format!("/session/{session_id}/summarize"),
            directory,
            &Body {
                provider_id: model.provider_id,
                model_id: model.id,
            },
        )
        .await
    }

    async fn list_models(&self, _directory: &str) -> Result<Vec<ModelInfo>> {
        let response: ProvidersResponse = self.get_json("/config/providers", "").await?;
        let mut models = Vec::new();
        for provider in response.providers {
            let provider_name = if provider.name.trim().is_empty() {
                provider.id.clone()
            } else {
                provider.name
            };
            for (key, model) in provider.models {
                let model_id = model.id.unwrap_or(key);
                let model_name = model
                    .name
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| model_id.clone());
                models.push(ModelInfo {
                    provider_id: provider.id.clone(),
                    provider_name: provider_name.clone(),
                    model_id,
                    model_name,
                    context_limit: model.limit.and_then(|limit| limit.context),
                });
            }
        }
        models.sort_by(|left, right| {
            left.provider_name
                .to_lowercase()
                .cmp(&right.provider_name.to_lowercase())
                .then_with(|| {
                    left.model_name
                        .to_lowercase()
                        .cmp(&right.model_name.to_lowercase())
                })
        });
        Ok(models)
    }

    async fn switch_model(
        &self,
        session_id: &str,
        directory: &str,
        model: &ModelRef,
    ) -> Result<()> {
        #[derive(Serialize)]
        struct TextPart<'a> {
            #[serde(rename = "type")]
            kind: &'static str,
            text: &'a str,
            synthetic: bool,
            ignored: bool,
        }

        #[derive(Serialize)]
        struct ModelBody<'a> {
            #[serde(rename = "providerID")]
            provider_id: &'a str,
            #[serde(rename = "modelID")]
            model_id: &'a str,
        }

        #[derive(Serialize)]
        struct Body<'a> {
            parts: Vec<TextPart<'a>>,
            model: ModelBody<'a>,
            #[serde(rename = "noReply")]
            no_reply: bool,
        }

        self.post_json(
            &format!("/session/{session_id}/prompt_async"),
            directory,
            &Body {
                parts: vec![TextPart {
                    kind: "text",
                    text: "",
                    synthetic: true,
                    ignored: true,
                }],
                model: ModelBody {
                    provider_id: &model.provider_id,
                    model_id: &model.model_id,
                },
                no_reply: true,
            },
        )
        .await
    }

    async fn session_context(
        &self,
        session_id: &str,
        directory: &str,
    ) -> Result<Option<SessionContext>> {
        let Some(session) = self.get_session(session_id).await? else {
            return Ok(None);
        };

        let messages = self.messages(session_id, directory, 10).await?;
        let used_tokens = messages
            .iter()
            .filter(|message| message.is_assistant())
            .max_by_key(|message| message.info.time.created)
            .map(|message| message.info.tokens.total())
            .filter(|tokens| *tokens > 0);

        let model = session.model;
        let context_limit = match &model {
            Some(model) => {
                let providers: Value = self.get_json("/config/providers", "").await?;
                providers
                    .get("providers")
                    .and_then(Value::as_array)
                    .and_then(|providers| {
                        providers
                            .iter()
                            .find(|provider| {
                                provider.get("id").and_then(Value::as_str)
                                    == Some(model.provider_id.as_str())
                            })
                            .and_then(|provider| provider.get("models"))
                            .and_then(|models| models.get(&model.id))
                            .and_then(|model| model.get("limit"))
                            .and_then(|limit| limit.get("context"))
                            .and_then(Value::as_u64)
                    })
            }
            None => None,
        };

        Ok(Some(SessionContext {
            model: model.map(|model| model.id),
            used_tokens,
            context_limit,
        }))
    }

    async fn session_statuses(&self) -> Result<HashMap<String, SessionStatus>> {
        self.get_json("/session/status", "").await
    }

    async fn messages(
        &self,
        session_id: &str,
        directory: &str,
        limit: usize,
    ) -> Result<Vec<MessageWithParts>> {
        self.get_json(
            &format!("/session/{session_id}/message?limit={limit}"),
            directory,
        )
        .await
    }

    async fn history(&self, session_id: &str, directory: &str) -> Result<Vec<MessageWithParts>> {
        self.get_json(&format!("/session/{session_id}/message"), directory)
            .await
    }

    async fn prompt_async(&self, session_id: &str, directory: &str, text: &str) -> Result<()> {
        #[derive(Serialize)]
        struct TextPart<'a> {
            #[serde(rename = "type")]
            kind: &'static str,
            text: &'a str,
        }

        #[derive(Serialize)]
        struct ModelBody {
            #[serde(rename = "providerID")]
            provider_id: String,
            #[serde(rename = "modelID")]
            model_id: String,
        }

        #[derive(Serialize)]
        struct Body<'a> {
            parts: Vec<TextPart<'a>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            model: Option<ModelBody>,
        }

        let model = self
            .get_session(session_id)
            .await
            .ok()
            .flatten()
            .and_then(|session| session.model)
            .map(|model| ModelBody {
                provider_id: model.provider_id,
                model_id: model.id,
            });
        let body = Body {
            parts: vec![TextPart { kind: "text", text }],
            model,
        };
        self.post_json(
            &format!("/session/{session_id}/prompt_async"),
            directory,
            &body,
        )
        .await
    }

    async fn generate(&self, _session_id: &str, _directory: &str, _prompt: &str) -> Result<String> {
        bail!("side questions require the opencode V2 backend")
    }

    async fn abort(&self, session_id: &str, directory: &str) -> Result<()> {
        self.post_empty(&format!("/session/{session_id}/abort"), directory)
            .await
    }

    async fn reply_permission(
        &self,
        _session_id: &str,
        directory: &str,
        request_id: &str,
        reply: PermissionReply,
    ) -> Result<()> {
        #[derive(Serialize)]
        struct Body<'a> {
            reply: &'a str,
        }
        self.post_json(
            &format!("/permission/{request_id}/reply"),
            directory,
            &Body {
                reply: reply.as_str(),
            },
        )
        .await
    }

    async fn pending_permission_ids(
        &self,
        _session_id: &str,
        directory: &str,
    ) -> Result<Option<HashSet<String>>> {
        let permissions: Vec<PermissionRequest> = self.get_json("/permission", directory).await?;
        Ok(Some(
            permissions
                .into_iter()
                .map(|permission| permission.id)
                .collect(),
        ))
    }

    async fn pending_question_ids(
        &self,
        _session_id: &str,
        directory: &str,
    ) -> Result<Option<HashSet<String>>> {
        let questions: Vec<QuestionRequest> = self.get_json("/question", directory).await?;
        Ok(Some(
            questions.into_iter().map(|question| question.id).collect(),
        ))
    }

    async fn reply_question(
        &self,
        _session_id: &str,
        directory: &str,
        request_id: &str,
        _request: &crate::opencode::types::QuestionRequest,
        answers: Vec<Vec<String>>,
    ) -> Result<()> {
        #[derive(Serialize)]
        struct Body {
            answers: Vec<Vec<String>>,
        }
        self.post_json(
            &format!("/question/{request_id}/reply"),
            directory,
            &Body { answers },
        )
        .await
    }

    async fn event_stream(&self) -> Result<EventStream> {
        let request = self.event_request();
        let mut source = EventSource::new(request).context("failed to create SSE request")?;

        let stream = async_stream::try_stream! {
            while let Some(event) = source.next().await {
                match event {
                    Ok(Event::Open) => {
                        tracing::debug!("opencode event stream opened");
                    }
                    Ok(Event::Message(message)) => {
                        if message.data.trim().is_empty() {
                            continue;
                        }
                        let value: serde_json::Value = serde_json::from_str(&message.data)
                            .with_context(|| format!("invalid opencode event: {}", message.data))?;
                        let value = value.get("payload").cloned().unwrap_or(value);
                        let raw: RawEvent = serde_json::from_value(value)
                            .with_context(|| format!("invalid opencode event: {}", message.data))?;
                        yield raw;
                    }
                    Err(error) => {
                        Err(anyhow::anyhow!("opencode event stream error: {error}"))?;
                    }
                }
            }
        };

        Ok(Box::pin(stream))
    }

    fn normalize_event(&self, raw: RawEvent) -> crate::opencode::backend::AgentEvent {
        let mut roles = self
            .message_roles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        crate::opencode::backend::normalize_v1_event_with_roles(raw, &mut roles)
    }
}

#[derive(Debug, Deserialize)]
struct ProvidersResponse {
    #[serde(default)]
    providers: Vec<ProviderInfo>,
}

#[derive(Debug, Deserialize)]
struct ProviderInfo {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    models: HashMap<String, ProviderModel>,
}

#[derive(Debug, Deserialize)]
struct ProviderModel {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    limit: Option<ProviderModelLimit>,
}

#[derive(Debug, Deserialize)]
struct ProviderModelLimit {
    #[serde(default)]
    context: Option<u64>,
}

fn directory_query(directory: &str) -> Vec<(&str, &str)> {
    if directory.is_empty() {
        Vec::new()
    } else {
        vec![("directory", directory)]
    }
}

async fn decode<T: DeserializeOwned>(response: reqwest::Response) -> Result<T> {
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        bail!("opencode request failed with {status}: {body}");
    }
    response.json::<T>().await.map_err(Into::into)
}

async fn ensure_success(response: reqwest::Response) -> Result<()> {
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    if status == StatusCode::NO_CONTENT {
        return Ok(());
    }
    let body = response.text().await.unwrap_or_default();
    bail!("opencode request failed with {status}: {body}");
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{
        Json, Router,
        extract::Path,
        http::{StatusCode as AxumStatus, header},
        routing::{get, post},
    };
    use serde_json::{Value, json};

    use super::*;
    use crate::{config::OpenCodeConfig, opencode::types::QuestionRequest};

    fn app() -> (Router, Arc<Mutex<Option<Value>>>) {
        let captured = Arc::new(Mutex::new(None));

        let prompt_captured = captured.clone();
        let prompt = post(move |Json(body): Json<Value>| {
            let captured = prompt_captured.clone();
            async move {
                *captured.lock().unwrap() = Some(body);
                AxumStatus::NO_CONTENT
            }
        });

        let router = Router::new()
            .route(
                "/global/health",
                get(|| async { Json(json!({"healthy": true, "version": "test"})) }),
            )
            .route(
                "/global/event",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        "data: {\"payload\":{\"type\":\"session.idle\",\"properties\":{\"sessionID\":\"ses_1\"}}}\n\n",
                    )
                }),
            )
            .route(
                "/session",
                get(|| async {
                    Json(json!([{
                        "id": "ses_1",
                        "title": "Test session",
                        "directory": "/tmp",
                        "projectID": "prj_1"
                    }]))
                })
                .post(|| async {
                    Json(json!({
                        "id": "ses_2",
                        "title": "New session",
                        "directory": "/tmp/project",
                        "projectID": "prj_1"
                    }))
                }),
            )
            .route(
                "/session/status",
                get(|| async { Json(json!({"ses_1": {"type": "busy"}})) }),
            )
            .route(
                "/session/{session_id}",
                get(|| async {
                    Json(json!({
                        "id": "ses_1",
                        "title": "Test session",
                        "directory": "/tmp",
                        "model": {"id": "gpt-5", "providerID": "openai"}
                    }))
                }),
            )
            .route(
                "/config/providers",
                get(|| async {
                    Json(json!({
                        "providers": [{
                            "id": "openai",
                            "name": "OpenAI",
                            "models": {
                                "gpt-5": {
                                    "id": "gpt-5",
                                    "name": "GPT-5",
                                    "limit": {"context": 1000000}
                                }
                            }
                        }],
                        "default": {"openai": "gpt-5"}
                    }))
                }),
            )
            .route(
                "/session/{session_id}/message",
                get(|| async {
                    Json(json!([{
                        "info": {
                            "id": "msg_1",
                            "role": "assistant",
                            "time": {"created": 1, "completed": 2}
                        },
                        "parts": [{"type": "text", "text": "done"}]
                    }]))
                }),
            )
            .route("/session/{session_id}/prompt_async", prompt)
            .route(
                "/session/{session_id}/abort",
                post(|| async { AxumStatus::NO_CONTENT }),
            )
            .route(
                "/permission/{request_id}/reply",
                post(|Path(_): Path<String>| async { AxumStatus::OK }),
            )
            .route(
                "/question/{request_id}/reply",
                post(|Path(_): Path<String>| async { AxumStatus::OK }),
            );

        (router, captured)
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
    fn trims_base_url() {
        let config = OpenCodeConfig {
            url: "http://127.0.0.1:4096/".to_string(),
            ..Default::default()
        };
        let client = V1Http::new(&config).unwrap();
        assert_eq!(client.base_url, "http://127.0.0.1:4096");
    }

    #[tokio::test]
    async fn forwards_directory_to_permission_reply() {
        use std::collections::HashMap;

        use axum::{extract::Query, routing::post};

        let captured = Arc::new(Mutex::new(None));
        let handler_state = captured.clone();
        let router = Router::new().route(
            "/permission/{request_id}/reply",
            post(move |Query(query): Query<HashMap<String, String>>| {
                let captured = handler_state.clone();
                async move {
                    *captured.lock().unwrap() = Some(query);
                    AxumStatus::OK
                }
            }),
        );
        let url = spawn(router).await;
        let config = OpenCodeConfig {
            url,
            ..Default::default()
        };
        let client = V1Http::new(&config).unwrap();

        client
            .reply_permission("ses_1", "/tmp/project", "per_1", PermissionReply::Once)
            .await
            .unwrap();

        assert_eq!(
            captured
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .get("directory")
                .map(String::as_str),
            Some("/tmp/project")
        );
    }

    #[tokio::test]
    async fn fetches_session_by_id() {
        let router = Router::new().route(
            "/session/{session_id}",
            get(|| async {
                Json(json!({
                    "id": "ses_1",
                    "title": "Test session",
                    "directory": "/tmp/project"
                }))
            }),
        );
        let url = spawn(router).await;
        let config = OpenCodeConfig {
            url,
            ..Default::default()
        };
        let client = V1Http::new(&config).unwrap();

        let session = client.get_session("ses_1").await.unwrap().unwrap();
        assert_eq!(session.id, "ses_1");
        assert_eq!(session.directory, "/tmp/project");
    }

    #[tokio::test]
    async fn compacts_session() {
        let captured = Arc::new(Mutex::new(None));
        let handler_state = captured.clone();
        let summarize = post(move |Json(body): Json<Value>| {
            let captured = handler_state.clone();
            async move {
                *captured.lock().unwrap() = Some(body);
                AxumStatus::OK
            }
        });
        let router = Router::new()
            .route(
                "/session/{session_id}",
                get(|| async {
                    Json(json!({
                        "id": "ses_1",
                        "title": "Test session",
                        "directory": "/tmp/project",
                        "model": {"id": "gpt-5", "providerID": "openai"}
                    }))
                }),
            )
            .route("/session/{session_id}/summarize", summarize);
        let url = spawn(router).await;
        let config = OpenCodeConfig {
            url,
            ..Default::default()
        };
        let client = V1Http::new(&config).unwrap();

        client
            .compact_session("ses_1", "/tmp/project")
            .await
            .unwrap();
        let body = captured.lock().unwrap();
        let body = body.as_ref().unwrap();
        assert_eq!(body["providerID"], "openai");
        assert_eq!(body["modelID"], "gpt-5");
    }

    #[tokio::test]
    async fn reads_session_context_usage() {
        let router = Router::new()
            .route(
                "/session/{session_id}",
                get(|| async {
                    Json(json!({
                        "id": "ses_1",
                        "title": "Test session",
                        "directory": "/tmp/project",
                        "model": {"id": "gpt-5", "providerID": "openai"}
                    }))
                }),
            )
            .route(
                "/session/{session_id}/message",
                get(|| async {
                    Json(json!([{
                        "info": {
                            "id": "msg_1",
                            "role": "assistant",
                            "time": {"created": 1, "completed": 2},
                            "tokens": {
                                "total": 750000,
                                "input": 750000,
                                "output": 0,
                                "reasoning": 0,
                                "cache": {"read": 0, "write": 0}
                            }
                        },
                        "parts": [{"type": "text", "text": "done"}]
                    }]))
                }),
            )
            .route(
                "/config/providers",
                get(|| async {
                    Json(json!({
                        "providers": [{
                            "id": "openai",
                            "models": {
                                "gpt-5": {"limit": {"context": 1000000}}
                            }
                        }]
                    }))
                }),
            );
        let url = spawn(router).await;
        let config = OpenCodeConfig {
            url,
            ..Default::default()
        };
        let client = V1Http::new(&config).unwrap();

        let context = client
            .session_context("ses_1", "/tmp/project")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(context.model.as_deref(), Some("gpt-5"));
        assert_eq!(context.used_tokens, Some(750_000));
        assert_eq!(context.context_limit, Some(1_000_000));
    }

    #[tokio::test]
    async fn lists_pending_permission_ids() {
        let router = Router::new()
            .route(
                "/permission",
                get(|| async {
                    Json(json!([{
                        "id": "per_1",
                        "sessionID": "ses_1",
                        "permission": "read",
                        "patterns": ["/tmp/.env"],
                        "metadata": {},
                        "always": []
                    }]))
                }),
            )
            .route(
                "/question",
                get(|| async {
                    Json(json!([{
                        "id": "que_1",
                        "sessionID": "ses_1",
                        "questions": []
                    }]))
                }),
            );
        let url = spawn(router).await;
        let config = OpenCodeConfig {
            url,
            ..Default::default()
        };
        let client = V1Http::new(&config).unwrap();

        let ids = client
            .pending_permission_ids("ses_1", "/tmp")
            .await
            .unwrap()
            .unwrap();
        assert!(ids.contains("per_1"));

        let ids = client
            .pending_question_ids("ses_1", "/tmp")
            .await
            .unwrap()
            .unwrap();
        assert!(ids.contains("que_1"));
    }

    #[tokio::test]
    async fn talks_to_v1_api() {
        let (router, captured) = app();
        let url = spawn(router).await;
        let config = OpenCodeConfig {
            url,
            ..Default::default()
        };
        let client = V1Http::new(&config).unwrap();

        client.health().await.unwrap();
        let sessions = client.list_sessions().await.unwrap();
        assert_eq!(sessions[0].id, "ses_1");
        assert_eq!(sessions[0].title, "Test session");

        let created = client.create_session("/tmp/project").await.unwrap();
        assert_eq!(created.id, "ses_2");
        assert_eq!(created.directory, "/tmp/project");

        let statuses = client.session_statuses().await.unwrap();
        assert_eq!(statuses.get("ses_1"), Some(&SessionStatus::Busy));

        let models = client.list_models("").await.unwrap();
        assert_eq!(models[0].reference(), "openai/gpt-5");
        assert_eq!(models[0].context_limit, Some(1_000_000));

        let messages = client.messages("ses_1", "", 10).await.unwrap();
        assert_eq!(messages[0].text(), "done");

        client.prompt_async("ses_1", "", "hello").await.unwrap();
        assert_eq!(
            captured.lock().unwrap().as_ref().unwrap()["parts"][0]["text"],
            "hello"
        );
        assert_eq!(
            captured.lock().unwrap().as_ref().unwrap()["model"]["providerID"],
            "openai"
        );

        client
            .reply_permission("ses_1", "", "per_1", PermissionReply::Once)
            .await
            .unwrap();
        client
            .reply_question(
                "ses_1",
                "",
                "que_1",
                &QuestionRequest {
                    id: "que_1".to_string(),
                    session_id: "ses_1".to_string(),
                    questions: Vec::new(),
                },
                vec![vec!["yes".to_string()]],
            )
            .await
            .unwrap();

        let mut stream = client.event_stream().await.unwrap();
        let raw = stream.next().await.unwrap().unwrap();
        assert_eq!(raw.event_type, "session.idle");
    }

    #[tokio::test]
    async fn switches_model_with_no_reply_prompt() {
        let (router, captured) = app();
        let url = spawn(router).await;
        let config = OpenCodeConfig {
            url,
            ..Default::default()
        };
        let client = V1Http::new(&config).unwrap();

        client
            .switch_model(
                "ses_1",
                "/tmp/project",
                &ModelRef {
                    provider_id: "openai".to_string(),
                    model_id: "gpt-5".to_string(),
                },
            )
            .await
            .unwrap();

        let body = captured.lock().unwrap();
        let body = body.as_ref().unwrap();
        assert_eq!(body["model"]["providerID"], "openai");
        assert_eq!(body["model"]["modelID"], "gpt-5");
        assert_eq!(body["noReply"], true);
        assert_eq!(body["parts"][0]["ignored"], true);
        assert_eq!(body["parts"][0]["synthetic"], true);
    }
}
