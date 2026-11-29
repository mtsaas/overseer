use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::embeddings::{EmbedInputType, EmbeddingError, EmbeddingProvider};

const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";

pub struct OpenAiEmbedder {
    http: reqwest::Client,
    api_key: String,
    model: String,
    base_url: String,
    dimensions: usize,
    send_dimensions_param: bool,
}

#[derive(Serialize)]
struct OpenAiEmbedRequest<'a> {
    model: &'a str,
    input: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    dimensions: Option<usize>,
}

#[derive(Deserialize)]
struct OpenAiEmbedResponse {
    data: Vec<OpenAiEmbedItem>,
}

#[derive(Deserialize)]
struct OpenAiEmbedItem {
    embedding: Vec<f32>,
}

impl OpenAiEmbedder {
    pub fn new(
        api_key: String,
        model: String,
        base_url: Option<String>,
        dimensions_override: Option<usize>,
    ) -> Result<Self, EmbeddingError> {
        let api_key = api_key.trim().to_string();
        if api_key.is_empty() {
            return Err(EmbeddingError::Configuration(
                "OpenAI API key must not be empty".into(),
            ));
        }

        let default_dims = match model.as_str() {
            "text-embedding-3-large" => 3072,
            "text-embedding-3-small" | "text-embedding-ada-002" => 1536,
            _ => 1536,
        };

        let dimensions = dimensions_override.unwrap_or(default_dims);
        let supports_dim_param = model.starts_with("text-embedding-3-");
        let send_dimensions_param = dimensions_override.is_some() && supports_dim_param;

        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| {
                EmbeddingError::Configuration(format!(
                    "failed to build HTTP client: {}",
                    crate::format_error_chain(&e)
                ))
            })?;

        Ok(Self {
            http,
            api_key,
            model,
            base_url: base_url
                .unwrap_or_else(|| DEFAULT_OPENAI_BASE_URL.to_string())
                .trim_end_matches('/')
                .to_string(),
            dimensions,
            send_dimensions_param,
        })
    }
}

#[async_trait]
impl EmbeddingProvider for OpenAiEmbedder {
    fn provider_name(&self) -> &'static str {
        "openai"
    }

    fn model_name(&self) -> &str {
        &self.model
    }

    fn dimensions(&self) -> usize {
        self.dimensions
    }

    async fn embed(
        &self,
        text: &str,
        _input_type: EmbedInputType,
    ) -> Result<Vec<f32>, EmbeddingError> {
        let url = format!("{}/embeddings", self.base_url);
        let payload = OpenAiEmbedRequest {
            model: &self.model,
            input: text,
            dimensions: self.send_dimensions_param.then_some(self.dimensions),
        };

        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.api_key)
            .json(&payload)
            .send()
            .await
            .map_err(|e| {
                let detail = crate::format_error_chain(&e);
                tracing::error!(
                    url = %url,
                    model = %self.model,
                    is_connect = e.is_connect(),
                    is_timeout = e.is_timeout(),
                    is_request = e.is_request(),
                    error = %detail,
                    "OpenAI embedding HTTP request failed"
                );
                EmbeddingError::Http(format!("OpenAI request error: {detail}"))
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            tracing::error!(
                url = %url,
                model = %self.model,
                status = %status,
                body = %body,
                "OpenAI embedding API returned non-success status"
            );
            return Err(EmbeddingError::Http(format!(
                "OpenAI returned HTTP {status}: {body}"
            )));
        }

        let parsed: OpenAiEmbedResponse = resp.json().await.map_err(|e| {
            EmbeddingError::InvalidResponse(format!(
                "invalid JSON: {}",
                crate::format_error_chain(&e)
            ))
        })?;

        let vec = parsed
            .data
            .into_iter()
            .next()
            .map(|item| item.embedding)
            .ok_or_else(|| {
                EmbeddingError::InvalidResponse("OpenAI returned empty data array".into())
            })?;

        if vec.len() != self.dimensions {
            return Err(EmbeddingError::DimensionMismatch {
                expected: self.dimensions,
                actual: vec.len(),
            });
        }

        Ok(vec)
    }
}
