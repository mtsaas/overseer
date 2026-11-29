use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use overseer::api::{AppState, build_router};
use overseer::auth::{AuthorityLevel, Principal};
use overseer::backup::{
    BackupReplicator, BackupRunOutcome, list_azure_snapshots, surrealkv_restore_temp_dir,
};
use overseer::config::{AuthMode, OverseerConfig};
use overseer::decision::{DecisionProviderKind, build_decision_provider};
use overseer::embeddings::{EmbeddingProviderKind, build_embedder};
use overseer::mcp::stdio::run_stdio_server;
use overseer::service::OverseerService;
use overseer::storage::SurrealStore;

#[derive(Debug, Parser)]
#[command(
    name = "overseer",
    version,
    about = "Single-binary collective engineering memory (SurrealDB + MCP + OpenAI Decisions + Embedded /review Inbox)"
)]
struct Cli {
    /// Path to TOML configuration file.
    #[arg(short, long, global = true, env = "OVERSEER_CONFIG")]
    config: Option<PathBuf>,

    /// Override SurrealDB endpoint (e.g. 'surrealkv://./overseer-data', 'mem://', 'ws://127.0.0.1:8000').
    #[arg(long, global = true)]
    storage: Option<String>,

    /// Override auth mode ('entra' or 'dev').
    #[arg(long, global = true)]
    auth_mode: Option<String>,

    /// Override embedding provider ('openai', 'anthropic', or 'local').
    #[arg(long, global = true)]
    embedding_provider: Option<String>,

    /// Override embedding model (e.g. 'text-embedding-3-small', 'voyage-4').
    #[arg(long, global = true)]
    embedding_model: Option<String>,

    /// Override decision model provider ('openai' or 'local').
    #[arg(long, global = true)]
    decision_provider: Option<String>,

    /// Override decision model (default: 'gpt-6-luna').
    #[arg(long, global = true)]
    decision_model: Option<String>,

    /// Override minimum cosine similarity threshold (0.0..=1.0) applied before vote/applied re-ranking.
    #[arg(long, global = true)]
    min_similarity: Option<f64>,

    /// Re-embed all stored posts with the active embedding model and rebuild the HNSW index on startup.
    #[arg(long, global = true, env = "OVERSEER_REINDEX")]
    reindex: bool,

    /// Automatically re-embed posts and rebuild the HNSW index on startup ONLY when stored posts
    /// have a mismatched provider/model/dimensions (idempotent; ideal for GitOps / Argo CD).
    #[arg(long, global = true, env = "OVERSEER_AUTO_REINDEX")]
    auto_reindex: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the single-binary server (Streamable HTTP MCP + embedded /review mosaic inbox + OAuth proxy + K8s probes).
    Serve {
        /// Address to bind to (default: 0.0.0.0:8080).
        #[arg(long)]
        bind: Option<String>,

        /// Public base URL advertised in RFC 9728 OAuth metadata.
        #[arg(long)]
        public_url: Option<String>,
    },

    /// Run Overseer as a stdio MCP server (for local agent spawning).
    Mcp {
        /// Bearer token validated by the configured AuthProvider (Entra JWT or dev token).
        #[arg(long, env = "OVERSEER_BEARER_TOKEN")]
        token: String,
    },

    /// Manage SurrealDB snapshots replicated to Azure Blob Storage.
    Backup {
        #[command(subcommand)]
        action: BackupAction,
    },

    /// Print a ready-to-edit example overseer.toml configuration to stdout.
    InitConfig,
}

#[derive(Debug, Subcommand)]
enum BackupAction {
    /// Capture an immediate gzipped SurrealQL snapshot and upload it to Azure Blob Storage.
    Now,

    /// List available backup snapshots stored in Azure Blob Storage (does not lock local SurrealKV).
    List,

    /// Restore the latest (or a specific) snapshot from Azure Blob Storage into the configured SurrealDB endpoint.
    Restore {
        /// Optional explicit blob path inside the Azure container (defaults to `<prefix>/latest.json`).
        #[arg(long)]
        blob: Option<String>,

        /// Overwrite an existing non-empty local database.
        #[arg(long)]
        force: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    // Send logs to stderr so stdout remains clean for `overseer mcp` stdio JSON-RPC.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("overseer=info,info")),
        )
        .init();

    if matches!(cli.command, Commands::InitConfig) {
        print!("{}", include_str!("../overseer.example.toml"));
        return Ok(());
    }

    let mut cfg = OverseerConfig::load(cli.config.as_deref())?;
    apply_cli_overrides(&mut cfg, &cli)?;

    if let Commands::Backup { action } = cli.command {
        return run_backup_command(&cfg, action).await;
    }

    let embedder = build_embedder(&cfg.embedding)?;
    let decision = build_decision_provider(&cfg.decision)?;
    let auth = cfg.build_auth_provider()?;
    let defer_embedding_index = cli.reindex || cli.auto_reindex;
    let store = SurrealStore::connect_with_options(
        &cfg.storage.endpoint,
        &cfg.storage.namespace,
        &cfg.storage.database,
        embedder.dimensions(),
        defer_embedding_index,
    )
    .await?;

    let backup_replicator = if cfg.backup.enabled && matches!(cli.command, Commands::Serve { .. }) {
        let replicator = Arc::new(BackupReplicator::from_azure_config(
            store.clone(),
            cfg.backup.clone(),
        )?);
        if cfg.backup.restore_on_empty {
            let temp_dir = surrealkv_restore_temp_dir(&cfg.storage.endpoint);
            if let Some(restored) = replicator
                .restore_latest_if_empty(temp_dir.as_deref())
                .await?
            {
                tracing::info!(
                    blob = %restored.blob_path,
                    created_at = %restored.created_at,
                    uncompressed_bytes = restored.uncompressed_bytes,
                    "Auto-restored empty database from Azure Blob Storage"
                );
            }
        }
        Some(replicator)
    } else {
        None
    };

    let mut service = OverseerService::new(store, embedder.clone(), decision.clone());
    if let Some(min_sim) = cfg.search.min_similarity {
        service = service.with_min_similarity(min_sim);
    }

    if cli.reindex {
        tracing::info!(
            embedding_provider = embedder.provider_name(),
            embedding_model = embedder.model_name(),
            dimensions = embedder.dimensions(),
            "Re-embedding all stored posts and rebuilding HNSW index (--reindex)"
        );
        let report = service.reindex_embeddings().await?;
        tracing::info!(
            total_posts = report.total_posts,
            reindexed_posts = report.reindexed_posts,
            embedding_provider = %report.provider,
            embedding_model = %report.model,
            dimensions = report.dimensions,
            "Embedding re-index complete"
        );
    } else if cli.auto_reindex {
        let mismatched = service.count_mismatched_embeddings().await?;
        if mismatched > 0 {
            tracing::info!(
                mismatched_posts = mismatched,
                embedding_provider = embedder.provider_name(),
                embedding_model = embedder.model_name(),
                dimensions = embedder.dimensions(),
                "Detected embedding mismatch; re-embedding stored posts and rebuilding HNSW index (--auto-reindex)"
            );
            let report = service.reindex_embeddings().await?;
            tracing::info!(
                total_posts = report.total_posts,
                reindexed_posts = report.reindexed_posts,
                embedding_provider = %report.provider,
                embedding_model = %report.model,
                dimensions = report.dimensions,
                "Automatic embedding re-index complete"
            );
        } else {
            service.ensure_embedding_index().await?;
        }
    } else {
        let mismatched = service.count_mismatched_embeddings().await?;
        if mismatched > 0 {
            tracing::warn!(
                mismatched_posts = mismatched,
                active_provider = embedder.provider_name(),
                active_model = embedder.model_name(),
                active_dimensions = embedder.dimensions(),
                "Detected stored post(s) embedded with a different provider/model/dimensions; restart with --reindex or --auto-reindex to re-embed all posts and rebuild the HNSW index"
            );
        }
    }

    let system_admin = Principal {
        id: "system".into(),
        display_name: "system".into(),
        email: None,
        tenant_id: None,
        roles: vec!["Overseer.Admin".into()],
        groups: vec![],
        authority: AuthorityLevel::Admin,
        is_agent: false,
    };

    match cli.command {
        Commands::Serve { bind, public_url } => {
            let bind_addr = bind.unwrap_or_else(|| cfg.server.bind.clone());
            let public_url = public_url.unwrap_or_else(|| cfg.server.public_url.clone());

            service
                .seed_defaults(&system_admin, &cfg.seed.default_tags)
                .await?;

            let backup_status = backup_replicator.as_ref().map(|r| r.status_tracker());
            let (backup_shutdown_tx, backup_shutdown_rx) = tokio::sync::watch::channel(false);
            let backup_task = backup_replicator
                .as_ref()
                .map(|r| r.clone().spawn_background_loop(backup_shutdown_rx));

            let state = AppState {
                service: service.clone(),
                auth: auth.clone(),
                public_url: public_url.clone(),
                backup_status,
            };
            let router = build_router(state);

            let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
            tracing::info!(
                bind = %bind_addr,
                public_url = %public_url,
                review_url = %format!("{}/review", public_url.trim_end_matches('/')),
                storage = %cfg.storage.endpoint,
                auth = auth.name(),
                embedding_provider = embedder.provider_name(),
                embedding_model = embedder.model_name(),
                dimensions = embedder.dimensions(),
                min_similarity = service.default_min_similarity(),
                decision_provider = decision.provider_name(),
                decision_model = decision.model_name(),
                backup_enabled = backup_replicator.is_some(),
                backup_target = backup_replicator.as_ref().map(|r| r.target_label()).unwrap_or("disabled"),
                "Overseer server listening"
            );

            axum::serve(listener, router)
                .with_graceful_shutdown(shutdown_signal())
                .await?;

            if let Some(handle) = backup_task {
                let _ = backup_shutdown_tx.send(true);
                if let Err(err) = handle.await {
                    tracing::error!(error = %err, "Backup replicator task exited with join error");
                }
            }
            tracing::info!("Overseer server shut down cleanly");
        }
        Commands::Mcp { token } => {
            service
                .seed_defaults(&system_admin, &cfg.seed.default_tags)
                .await?;
            run_stdio_server(service, auth, &token).await?;
        }
        Commands::Backup { .. } | Commands::InitConfig => unreachable!(),
    }

    Ok(())
}

async fn run_backup_command(cfg: &OverseerConfig, action: BackupAction) -> Result<()> {
    match action {
        BackupAction::List => {
            let (target, snapshots) = list_azure_snapshots(&cfg.backup.azure).await?;
            if snapshots.is_empty() {
                println!("No snapshots found in {target}");
                return Ok(());
            }
            println!("Snapshots in {target} (newest first):");
            for snap in snapshots {
                let marker = if snap.is_latest { " [latest]" } else { "" };
                println!(
                    "  {}  {:>10} bytes  {}{}",
                    snap.last_modified.to_rfc3339(),
                    snap.size_bytes,
                    snap.blob_path,
                    marker
                );
            }
            Ok(())
        }
        BackupAction::Now => {
            let store = SurrealStore::connect_with_options(
                &cfg.storage.endpoint,
                &cfg.storage.namespace,
                &cfg.storage.database,
                0,
                true,
            )
            .await?;
            let replicator = BackupReplicator::from_azure_config(store, cfg.backup.clone())?;
            match replicator.backup_once(true).await? {
                BackupRunOutcome::Uploaded(manifest) => {
                    println!("{}", serde_json::to_string_pretty(&manifest)?);
                }
                BackupRunOutcome::SkippedUnchanged { .. } => unreachable!("force=true never skips"),
            }
            Ok(())
        }
        BackupAction::Restore { blob, force } => {
            let store = SurrealStore::connect_with_options(
                &cfg.storage.endpoint,
                &cfg.storage.namespace,
                &cfg.storage.database,
                0,
                true,
            )
            .await?;
            let replicator = BackupReplicator::from_azure_config(store, cfg.backup.clone())?;
            let temp_dir = surrealkv_restore_temp_dir(&cfg.storage.endpoint);
            let manifest = replicator
                .restore_snapshot(blob.as_deref(), force, temp_dir.as_deref())
                .await?;
            println!("{}", serde_json::to_string_pretty(&manifest)?);
            Ok(())
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sigterm.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("received SIGINT, draining connections..."),
        _ = terminate => tracing::info!("received SIGTERM, draining connections..."),
    }
}

fn apply_cli_overrides(cfg: &mut OverseerConfig, cli: &Cli) -> Result<()> {
    if let Some(ref storage) = cli.storage {
        cfg.storage.endpoint = storage.clone();
    }
    if let Some(ref mode) = cli.auth_mode {
        cfg.auth.mode = match mode.to_ascii_lowercase().as_str() {
            "entra" => AuthMode::Entra,
            "dev" => AuthMode::Dev,
            other => anyhow::bail!("unsupported --auth-mode '{other}'; expected 'entra' or 'dev'"),
        };
    }
    if let Some(ref provider) = cli.embedding_provider {
        cfg.embedding.provider = match provider.to_ascii_lowercase().as_str() {
            "openai" => EmbeddingProviderKind::Openai,
            "anthropic" | "voyage" => EmbeddingProviderKind::Anthropic,
            "local" => EmbeddingProviderKind::Local,
            other => anyhow::bail!(
                "unsupported --embedding-provider '{other}'; expected 'openai', 'anthropic', or 'local'"
            ),
        };
    }
    if let Some(ref model) = cli.embedding_model {
        cfg.embedding.model = Some(model.clone());
    }
    if let Some(ref provider) = cli.decision_provider {
        cfg.decision.provider = match provider.to_ascii_lowercase().as_str() {
            "openai" => DecisionProviderKind::Openai,
            "local" => DecisionProviderKind::Local,
            other => anyhow::bail!(
                "unsupported --decision-provider '{other}'; expected 'openai' or 'local'"
            ),
        };
    } else if cfg.embedding.provider == EmbeddingProviderKind::Local
        && cfg.decision.api_key.is_none()
        && std::env::var("OPENAI_API_KEY")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .is_none()
    {
        // Smooth local-dev ergonomics: if running offline local embeddings without an OpenAI key,
        // automatically default decision provider to local heuristic unless explicitly overridden.
        cfg.decision.provider = DecisionProviderKind::Local;
    }
    if let Some(ref model) = cli.decision_model {
        cfg.decision.model = Some(model.clone());
    }
    if let Some(min_sim) = cli.min_similarity {
        if !(0.0..=1.0).contains(&min_sim) {
            anyhow::bail!("--min-similarity must be between 0.0 and 1.0, got {min_sim}");
        }
        cfg.search.min_similarity = Some(min_sim);
    }
    Ok(())
}
