use std::io::Write;

use anyhow::{Context, Result, bail};
use flate2::{Compression, write::GzEncoder};
use reqwest::Client;
use reqwest::header::{CONTENT_ENCODING, CONTENT_TYPE};
use serde::{Deserialize, Serialize};

use crate::config::PasteConfig;

#[derive(Clone)]
pub struct PasteClient {
    client: Client,
    config: PasteConfig,
}

impl PasteClient {
    pub fn new(config: &PasteConfig) -> Result<Self> {
        Ok(Self {
            client: Client::builder()
                .build()
                .context("failed to create paste HTTP client")?,
            config: config.clone(),
        })
    }

    pub fn should_paste(&self, text: &str) -> bool {
        self.enabled() && text.chars().count() >= self.config.threshold_chars
    }

    pub fn enabled(&self) -> bool {
        self.config.enabled && !self.config.url.trim().is_empty()
    }

    pub fn max_bytes(&self) -> usize {
        self.config.max_bytes
    }

    pub async fn upload(
        &self,
        text: &str,
        title: &str,
        publish_at: Option<&str>,
    ) -> Result<String> {
        if !self.config.enabled {
            bail!("paste is disabled; set paste.enabled = true");
        }
        let url = self.config.url.trim();
        if url.is_empty() {
            bail!("paste.url is not configured");
        }
        if text.len() > self.config.max_bytes {
            bail!(
                "paste content is {} bytes, exceeding the cocoon limit of {} bytes",
                text.len(),
                self.config.max_bytes
            );
        }

        #[derive(Serialize)]
        struct Body<'a> {
            content: &'a str,
            title: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            publish_at: Option<&'a str>,
            private: bool,
        }

        let body = Body {
            content: text,
            title,
            publish_at: publish_at.filter(|value| !value.trim().is_empty()),
            private: true,
        };
        let json = serde_json::to_vec(&body).context("failed to encode cocoon paste request")?;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(&json)
            .context("failed to gzip cocoon paste request")?;
        let compressed = encoder
            .finish()
            .context("failed to gzip cocoon paste request")?;

        let response = self
            .client
            .post(format!("{}/api/paste", url.trim_end_matches('/')))
            .header(CONTENT_TYPE, "application/json")
            .header(CONTENT_ENCODING, "gzip")
            .body(compressed)
            .send()
            .await?
            .error_for_status()
            .context("cocoon paste upload failed")?;

        let paste: PasteResponse = response
            .json()
            .await
            .context("failed to decode cocoon paste response")?;
        if paste.url.trim().is_empty() {
            bail!("cocoon paste response did not include a url");
        }
        Ok(paste.url)
    }
}

#[derive(Deserialize)]
struct PasteResponse {
    url: String,
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::sync::{Arc, Mutex};

    use axum::{Json, Router, body::Bytes, extract::State, http::HeaderMap, routing::post};
    use serde_json::{Value, json};

    use super::*;

    #[tokio::test]
    async fn uploads_gzipped_content_title_and_reveal_time() {
        let captured = Arc::new(Mutex::new(None));
        let state = captured.clone();
        let router = Router::new()
            .route(
                "/api/paste",
                post(
                    |State(captured): State<Arc<Mutex<Option<Value>>>>,
                     headers: HeaderMap,
                     body: Bytes| async move {
                        assert_eq!(
                            headers
                                .get(CONTENT_ENCODING)
                                .and_then(|value| value.to_str().ok()),
                            Some("gzip")
                        );
                        let mut decoder = flate2::read::GzDecoder::new(body.as_ref());
                        let mut json = String::new();
                        decoder.read_to_string(&mut json).unwrap();
                        assert!(body.len() < json.len());
                        let body: Value = serde_json::from_str(&json).unwrap();
                        *captured.lock().unwrap() = Some(body);
                        Json(json!({"url": "https://paste.example.com/p/abc123"}))
                    },
                ),
            )
            .with_state(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let client = PasteClient::new(&PasteConfig {
            enabled: true,
            url: format!("http://{address}/"),
            ..Default::default()
        })
        .unwrap();
        let history = "history line\n".repeat(500);
        let url = client
            .upload(&history, "Session title", Some("2030-01-01T00:00:00Z"))
            .await
            .unwrap();

        assert_eq!(url, "https://paste.example.com/p/abc123");
        let body = captured.lock().unwrap().clone().unwrap();
        assert_eq!(body["content"].as_str(), Some(history.as_str()));
        assert_eq!(body["title"], "Session title");
        assert_eq!(body["publish_at"], "2030-01-01T00:00:00Z");
        assert_eq!(body["private"], true);
    }
}
