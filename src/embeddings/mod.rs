pub mod anthropic;
pub mod local;
pub mod openai;

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum EmbeddingError {
    #[error("embedding provider configuration error: {0}")]
    Configuration(String),

    #[error("embedding HTTP request failed: {0}")]
    Http(String),

    #[error("embedding provider returned unexpected response: {0}")]
    InvalidResponse(String),

    #[error("embedding dimension mismatch: expected {expected}, got {actual}")]
    DimensionMismatch { expected: usize, actual: usize },
}

/// Hint passed to embedding models that distinguish indexing documents vs. search queries
/// (notably Anthropic/Voyage AI models which optimize asymmetric retrieval with `input_type`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedInputType {
    Document,
    Query,
}

#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
    fn provider_name(&self) -> &'static str;
    fn model_name(&self) -> &str;
    fn dimensions(&self) -> usize;

    async fn embed(
        &self,
        text: &str,
        input_type: EmbedInputType,
    ) -> Result<Vec<f32>, EmbeddingError>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmbeddingProviderKind {
    Openai,
    /// Anthropic's recommended embedding ecosystem (Voyage AI `/v1/embeddings`).
    Anthropic,
    /// Deterministic offline feature-hashing embedder for local testing without API keys.
    Local,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbeddingConfig {
    pub provider: EmbeddingProviderKind,
    /// Model identifier (e.g. `text-embedding-3-small`, `voyage-4`, `voyage-code-4`).
    #[serde(default)]
    pub model: Option<String>,
    /// API key (falls back to `OPENAI_API_KEY`, `VOYAGE_API_KEY` / `ANTHROPIC_API_KEY`).
    #[serde(default)]
    pub api_key: Option<String>,
    /// Optional base URL override for enterprise gateways / proxies.
    #[serde(default)]
    pub base_url: Option<String>,
    /// Optional explicit output dimension override (supported by OpenAI v3 & Voyage 4 models).
    #[serde(default)]
    pub dimensions: Option<usize>,
}

impl Default for EmbeddingConfig {
    fn default() -> Self {
        Self {
            provider: EmbeddingProviderKind::Openai,
            model: None,
            api_key: None,
            base_url: None,
            dimensions: None,
        }
    }
}

pub fn build_embedder(
    config: &EmbeddingConfig,
) -> Result<Arc<dyn EmbeddingProvider>, EmbeddingError> {
    match config.provider {
        EmbeddingProviderKind::Openai => {
            let api_key = config
                .api_key
                .clone()
                .or_else(|| std::env::var("OPENAI_API_KEY").ok())
                .ok_or_else(|| {
                    EmbeddingError::Configuration(
                        "OpenAI API key missing; set embedding.api_key or OPENAI_API_KEY".into(),
                    )
                })?;
            let model = config
                .model
                .clone()
                .unwrap_or_else(|| "text-embedding-3-small".to_string());
            let embedder = openai::OpenAiEmbedder::new(
                api_key,
                model,
                config.base_url.clone(),
                config.dimensions,
            )?;
            Ok(Arc::new(embedder))
        }
        EmbeddingProviderKind::Anthropic => {
            let api_key = config
                .api_key
                .clone()
                .or_else(|| std::env::var("VOYAGE_API_KEY").ok())
                .or_else(|| std::env::var("ANTHROPIC_EMBEDDING_API_KEY").ok())
                .or_else(|| std::env::var("ANTHROPIC_API_KEY").ok())
                .ok_or_else(|| {
                    EmbeddingError::Configuration(
                        "Anthropic/Voyage embedding API key missing; set embedding.api_key, VOYAGE_API_KEY, or ANTHROPIC_EMBEDDING_API_KEY".into(),
                    )
                })?;
            let model = config
                .model
                .clone()
                .unwrap_or_else(|| "voyage-4".to_string());
            let embedder = anthropic::AnthropicEmbedder::new(
                api_key,
                model,
                config.base_url.clone(),
                config.dimensions,
            )?;
            Ok(Arc::new(embedder))
        }
        EmbeddingProviderKind::Local => {
            let dims = config.dimensions.unwrap_or(256);
            Ok(Arc::new(local::LocalHashEmbedder::new(dims)))
        }
    }
}
