use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::auth::AuthProvider;
use crate::auth::dev::DevAuthProvider;
use crate::auth::entra::{EntraAuthProvider, EntraConfig};
use crate::backup::BackupConfig;
use crate::decision::{DecisionConfig, DecisionProviderKind};
use crate::embeddings::{EmbeddingConfig, EmbeddingProviderKind};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OverseerConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub storage: StorageConfig,
    #[serde(default)]
    pub embedding: EmbeddingConfig,
    #[serde(default)]
    pub decision: DecisionConfig,
    #[serde(default)]
    pub auth: AuthConfig,
    #[serde(default)]
    pub search: SearchConfig,
    #[serde(default)]
    pub seed: SeedConfig,
    #[serde(default)]
    pub backup: BackupConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SearchConfig {
    /// Optional minimum cosine similarity threshold in `[0.0, 1.0]` applied before
    /// vote/applied re-ranking. Omit to use provider-calibrated defaults (`0.30` for
    /// neural embeddings, `0.12` for the offline `local` embedder).
    #[serde(default)]
    pub min_similarity: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_bind")]
    pub bind: String,
    #[serde(default = "default_public_url")]
    pub public_url: String,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: default_bind(),
            public_url: default_public_url(),
        }
    }
}

fn default_bind() -> String {
    "0.0.0.0:8080".to_string()
}

fn default_public_url() -> String {
    "http://localhost:8080".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    /// SurrealDB endpoint:
    /// - `surrealkv://./overseer-data` (embedded single-binary persistent disk storage)
    /// - `mem://` (ephemeral in-memory storage)
    /// - `ws://127.0.0.1:8000` (optional remote SurrealDB)
    #[serde(default = "default_storage_endpoint")]
    pub endpoint: String,
    #[serde(default = "default_namespace")]
    pub namespace: String,
    #[serde(default = "default_database")]
    pub database: String,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            endpoint: default_storage_endpoint(),
            namespace: default_namespace(),
            database: default_database(),
        }
    }
}

fn default_storage_endpoint() -> String {
    "surrealkv://./overseer-data".to_string()
}

fn default_namespace() -> String {
    "overseer".to_string()
}

fn default_database() -> String {
    "memory".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    #[default]
    Entra,
    Dev,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AuthConfig {
    #[serde(default)]
    pub mode: AuthMode,
    #[serde(default)]
    pub entra: Option<EntraConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeedConfig {
    /// Automatically seed these pre-approved project hashtags on startup.
    #[serde(default = "default_seed_tags")]
    pub default_tags: Vec<String>,
}

impl Default for SeedConfig {
    fn default() -> Self {
        Self {
            default_tags: default_seed_tags(),
        }
    }
}

fn default_seed_tags() -> Vec<String> {
    vec![
        "architecture",
        "security",
        "database",
        "api-design",
        "testing",
        "performance",
        "error-handling",
        "deployment",
        "gotcha",
        "conventions",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

impl OverseerConfig {
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let mut cfg = match path {
            Some(p) => {
                let raw = std::fs::read_to_string(p)
                    .with_context(|| format!("failed to read config file {}", p.display()))?;
                toml::from_str(&raw)
                    .with_context(|| format!("failed to parse TOML config {}", p.display()))?
            }
            None => Self::default(),
        };

        if let Ok(bind) = std::env::var("OVERSEER_BIND") {
            cfg.server.bind = bind;
        }
        if let Ok(url) = std::env::var("OVERSEER_PUBLIC_URL") {
            cfg.server.public_url = url;
        }
        if let Ok(ep) = std::env::var("OVERSEER_STORAGE_ENDPOINT") {
            cfg.storage.endpoint = ep;
        }
        if let Ok(ns) = std::env::var("OVERSEER_STORAGE_NAMESPACE") {
            cfg.storage.namespace = ns;
        }
        if let Ok(db) = std::env::var("OVERSEER_STORAGE_DATABASE") {
            cfg.storage.database = db;
        }
        if let Ok(provider) = std::env::var("OVERSEER_EMBEDDING_PROVIDER") {
            cfg.embedding.provider = match provider.to_ascii_lowercase().as_str() {
                "openai" => EmbeddingProviderKind::Openai,
                "anthropic" | "voyage" => EmbeddingProviderKind::Anthropic,
                "local" => EmbeddingProviderKind::Local,
                other => anyhow::bail!("unsupported OVERSEER_EMBEDDING_PROVIDER '{other}'"),
            };
        }
        if let Ok(model) = std::env::var("OVERSEER_EMBEDDING_MODEL") {
            cfg.embedding.model = Some(model);
        }
        if let Ok(base_url) = std::env::var("OVERSEER_EMBEDDING_BASE_URL") {
            cfg.embedding.base_url = Some(base_url);
        }
        if let Ok(dims) = std::env::var("OVERSEER_EMBEDDING_DIMENSIONS") {
            let parsed: usize = dims
                .parse()
                .with_context(|| format!("invalid OVERSEER_EMBEDDING_DIMENSIONS '{dims}'"))?;
            cfg.embedding.dimensions = Some(parsed);
        }
        if let Ok(provider) = std::env::var("OVERSEER_DECISION_PROVIDER") {
            cfg.decision.provider = match provider.to_ascii_lowercase().as_str() {
                "openai" => DecisionProviderKind::Openai,
                "local" => DecisionProviderKind::Local,
                other => anyhow::bail!("unsupported OVERSEER_DECISION_PROVIDER '{other}'"),
            };
        }
        if let Ok(model) = std::env::var("OVERSEER_DECISION_MODEL") {
            cfg.decision.model = Some(model);
        }
        if let Ok(base_url) = std::env::var("OVERSEER_DECISION_BASE_URL") {
            cfg.decision.base_url = Some(base_url);
        }
        if let Ok(timeout_ms) = std::env::var("OVERSEER_DECISION_TIMEOUT_MS") {
            cfg.decision.timeout_ms = timeout_ms
                .parse()
                .with_context(|| format!("invalid OVERSEER_DECISION_TIMEOUT_MS '{timeout_ms}'"))?;
        }
        if let Ok(min_sim) = std::env::var("OVERSEER_MIN_SIMILARITY") {
            let parsed: f64 = min_sim
                .parse()
                .with_context(|| format!("invalid OVERSEER_MIN_SIMILARITY '{min_sim}'"))?;
            if !(0.0..=1.0).contains(&parsed) {
                anyhow::bail!("OVERSEER_MIN_SIMILARITY must be between 0.0 and 1.0, got {parsed}");
            }
            cfg.search.min_similarity = Some(parsed);
        }
        if let Some(tags) = env_csv("OVERSEER_SEED_TAGS") {
            cfg.seed.default_tags = tags;
        }
        if let Ok(mode) = std::env::var("OVERSEER_AUTH_MODE") {
            cfg.auth.mode = match mode.to_ascii_lowercase().as_str() {
                "entra" => AuthMode::Entra,
                "dev" => AuthMode::Dev,
                other => anyhow::bail!("unsupported OVERSEER_AUTH_MODE '{other}'"),
            };
        }

        if cfg.auth.mode == AuthMode::Entra {
            let mut entra = cfg.auth.entra.take().or_else(|| {
                let tenant_id = std::env::var("ENTRA_TENANT_ID").ok()?;
                let client_id = std::env::var("ENTRA_CLIENT_ID").ok()?;
                Some(EntraConfig {
                    tenant_id,
                    client_id,
                    audience: None,
                    authority_host: "https://login.microsoftonline.com".to_string(),
                    jwks_uri: None,
                    admin_roles: vec!["Overseer.Admin".into()],
                    authoritative_roles: vec!["Overseer.Authoritative".into()],
                    admin_groups: vec![],
                    authoritative_groups: vec![],
                    authoritative_users: vec![],
                    admin_users: vec![],
                    scopes: vec![],
                    jwks_cache_ttl_secs: 3600,
                })
            });

            if let Some(ref mut e) = entra {
                if let Ok(v) = std::env::var("ENTRA_TENANT_ID") {
                    e.tenant_id = v;
                }
                if let Ok(v) = std::env::var("ENTRA_CLIENT_ID") {
                    e.client_id = v;
                }
                if let Ok(v) = std::env::var("ENTRA_AUDIENCE") {
                    e.audience = Some(v);
                }
                if let Ok(v) = std::env::var("ENTRA_AUTHORITY_HOST") {
                    e.authority_host = v;
                }
                if let Ok(v) = std::env::var("ENTRA_JWKS_URI") {
                    e.jwks_uri = Some(v);
                }
                if let Some(v) = env_csv("ENTRA_ADMIN_ROLES") {
                    e.admin_roles = v;
                }
                if let Some(v) = env_csv("ENTRA_AUTHORITATIVE_ROLES") {
                    e.authoritative_roles = v;
                }
                if let Some(v) = env_csv("ENTRA_ADMIN_GROUPS") {
                    e.admin_groups = v;
                }
                if let Some(v) = env_csv("ENTRA_AUTHORITATIVE_GROUPS") {
                    e.authoritative_groups = v;
                }
                if let Some(v) = env_csv("ENTRA_AUTHORITATIVE_USERS") {
                    e.authoritative_users = v;
                }
                if let Some(v) = env_csv("ENTRA_ADMIN_USERS") {
                    e.admin_users = v;
                }
                if let Some(v) = env_csv("ENTRA_SCOPES") {
                    e.scopes = v;
                }
                if let Ok(v) = std::env::var("ENTRA_JWKS_CACHE_TTL_SECS") {
                    e.jwks_cache_ttl_secs = v.parse().with_context(|| {
                        format!("invalid ENTRA_JWKS_CACHE_TTL_SECS '{v}'")
                    })?;
                }
            }

            cfg.auth.entra = entra;
        }

        if let Some(v) = env_bool("OVERSEER_BACKUP_ENABLED")? {
            cfg.backup.enabled = v;
        }
        if let Ok(v) = std::env::var("OVERSEER_BACKUP_INTERVAL_SECS") {
            cfg.backup.interval_secs = v
                .parse()
                .with_context(|| format!("invalid OVERSEER_BACKUP_INTERVAL_SECS '{v}'"))?;
        }
        if let Ok(v) = std::env::var("OVERSEER_BACKUP_RETENTION_COUNT") {
            cfg.backup.retention_count = v
                .parse()
                .with_context(|| format!("invalid OVERSEER_BACKUP_RETENTION_COUNT '{v}'"))?;
        }
        if let Ok(v) = std::env::var("OVERSEER_BACKUP_RETENTION_MAX_AGE_HOURS") {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                cfg.backup.retention_max_age_hours = None;
            } else {
                cfg.backup.retention_max_age_hours = Some(trimmed.parse().with_context(|| {
                    format!("invalid OVERSEER_BACKUP_RETENTION_MAX_AGE_HOURS '{v}'")
                })?);
            }
        }
        if let Some(v) = env_bool("OVERSEER_BACKUP_ON_STARTUP")? {
            cfg.backup.on_startup = v;
        }
        if let Some(v) = env_bool("OVERSEER_BACKUP_ON_SHUTDOWN")? {
            cfg.backup.on_shutdown = v;
        }
        if let Some(v) = env_bool("OVERSEER_BACKUP_SKIP_IF_UNCHANGED")? {
            cfg.backup.skip_if_unchanged = v;
        }
        if let Some(v) = env_bool("OVERSEER_BACKUP_RESTORE_ON_EMPTY")? {
            cfg.backup.restore_on_empty = v;
        }
        if let Ok(v) = std::env::var("OVERSEER_BACKUP_TIMEOUT_SECS") {
            cfg.backup.timeout_secs = v
                .parse()
                .with_context(|| format!("invalid OVERSEER_BACKUP_TIMEOUT_SECS '{v}'"))?;
        }
        if let Some(v) = first_non_empty_env(&[
            "OVERSEER_BACKUP_AZURE_ACCOUNT_NAME",
            "AZURE_STORAGE_ACCOUNT_NAME",
        ]) {
            cfg.backup.azure.account_name = Some(v);
        }
        if let Some(v) = first_non_empty_env(&[
            "OVERSEER_BACKUP_AZURE_CONTAINER",
            "AZURE_STORAGE_CONTAINER_NAME",
            "AZURE_CONTAINER_NAME",
        ]) {
            cfg.backup.azure.container = Some(v);
        }
        if let Ok(v) = std::env::var("OVERSEER_BACKUP_AZURE_PREFIX") {
            cfg.backup.azure.prefix = v;
        }
        if let Some(v) = first_non_empty_env(&[
            "OVERSEER_BACKUP_AZURE_ENDPOINT",
            "AZURE_STORAGE_ENDPOINT",
        ]) {
            cfg.backup.azure.endpoint = Some(v);
        }
        if let Some(v) = env_bool("OVERSEER_BACKUP_AZURE_ALLOW_HTTP")? {
            cfg.backup.azure.allow_http = v;
        }
        if let Some(v) = env_bool("OVERSEER_BACKUP_AZURE_USE_EMULATOR")? {
            cfg.backup.azure.use_emulator = v;
        }
        if let Some(v) = env_bool("OVERSEER_BACKUP_AZURE_USE_AZURE_CLI")? {
            cfg.backup.azure.use_azure_cli = v;
        }

        Ok(cfg)
    }

    pub fn build_auth_provider(&self) -> Result<Arc<dyn AuthProvider>> {
        match self.auth.mode {
            AuthMode::Entra => {
                let entra_cfg = self.auth.entra.clone().context(
                    "auth.mode = 'entra' requires [auth.entra] in config or ENTRA_TENANT_ID + ENTRA_CLIENT_ID env vars",
                )?;
                Ok(Arc::new(EntraAuthProvider::new(entra_cfg)?))
            }
            AuthMode::Dev => {
                tracing::warn!(
                    "Running with DEV auth provider (dev:<user>:<role>[:agent]); do NOT use in production!"
                );
                Ok(Arc::new(DevAuthProvider))
            }
        }
    }
}

fn env_csv(key: &str) -> Option<Vec<String>> {
    let raw = std::env::var(key).ok()?;
    let items: Vec<String> = raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if items.is_empty() { None } else { Some(items) }
}

fn env_bool(key: &str) -> Result<Option<bool>> {
    let Ok(raw) = std::env::var(key) else {
        return Ok(None);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => Ok(None),
        "1" | "true" | "yes" | "on" => Ok(Some(true)),
        "0" | "false" | "no" | "off" => Ok(Some(false)),
        other => anyhow::bail!("invalid boolean for {key}: '{other}' (expected true or false)"),
    }
}

fn first_non_empty_env(keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        std::env::var(key)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    })
}
