use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::embeddings::{EmbedInputType, EmbeddingError, EmbeddingProvider};

/// Anthropic does not expose a native `/v1/embeddings` API; Anthropic's official
/// documentation recommends Voyage AI (`https://api.voyageai.com/v1/embeddings`).
/// `base_url` can be overridden if routing through an enterprise proxy or gateway.
const DEFAULT_ANTHROPIC_VOYAGE_BASE_URL: &str = "https://api.voyageai.com/v1";

pub struct AnthropicEmbedder {
    http: reqwest::Client,
    api_key: String,
    model: String,
    base_url: String,
    dimensions: usize,
    send_output_dimension: bool,
}

#[derive(Serialize)]
struct VoyageEmbedRequest<'a> {
    model: &'a str,
    input: [&'a str; 1],
    input_type: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_dimension: Option<usize>,
}

#[derive(Deserialize)]
struct VoyageEmbedResponse {
    data: Vec<VoyageEmbedItem>,
}

#[derive(Deserialize)]
struct VoyageEmbedItem {
    embedding: Vec<f32>,
}

impl AnthropicEmbedder {
    pub fn new(
        api_key: String,
        model: String,
        base_url: Option<String>,
        dimensions_override: Option<usize>,
    ) -> Result<Self, EmbeddingError> {
        let api_key = api_key.trim().to_string();
        if api_key.is_empty() {
            return Err(EmbeddingError::Configuration(
                "Anthropic/Voyage embedding API key must not be empty".into(),
            ));
        }

        let default_dims = match model.as_str() {
            "voyage-3-lite" => 512,
            "voyage-4"
            | "voyage-4-large"
            | "voyage-4-lite"
            | "voyage-code-4"
            | "voyage-3.5"
            | "voyage-3.5-lite"
            | "voyage-3-large"
            | "voyage-code-3"
            | "voyage-3" => 1024,
            _ => 1024,
        };

        let dimensions = dimensions_override.unwrap_or(default_dims);
        let supports_flex_dims = model.starts_with("voyage-4")
            || model.starts_with("voyage-3.5")
            || model == "voyage-3-large"
            || model == "voyage-code-3";
        let send_output_dimension = dimensions_override.is_some() && supports_flex_dims;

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
                .unwrap_or_else(|| DEFAULT_ANTHROPIC_VOYAGE_BASE_URL.to_string())
                .trim_end_matches('/')
                .to_string(),
            dimensions,
            send_output_dimension,
        })
    }
}

#[async_trait]
impl EmbeddingProvider for AnthropicEmbedder {
    fn provider_name(&self) -> &'static str {
        "anthropic"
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
        input_type: EmbedInputType,
    ) -> Result<Vec<f32>, EmbeddingError> {
        let url = format!("{}/embeddings", self.base_url);
        let input_type_str = match input_type {
            EmbedInputType::Document => "document",
            EmbedInputType::Query => "query",
        };

        let payload = VoyageEmbedRequest {
            model: &self.model,
            input: [text],
            input_type: input_type_str,
            output_dimension: self.send_output_dimension.then_some(self.dimensions),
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
                    "Anthropic/Voyage embedding HTTP request failed"
                );
                EmbeddingError::Http(format!("Anthropic/Voyage request error: {detail}"))
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            tracing::error!(
                url = %url,
                model = %self.model,
                status = %status,
                body = %body,
                "Anthropic/Voyage embedding API returned non-success status"
            );
            return Err(EmbeddingError::Http(format!(
                "Anthropic/Voyage returned HTTP {status}: {body}"
            )));
        }

        let parsed: VoyageEmbedResponse = resp.json().await.map_err(|e| {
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
                EmbeddingError::InvalidResponse("Anthropic/Voyage returned empty data array".into())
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
