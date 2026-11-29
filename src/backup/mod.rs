use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use flate2::Compression;
use flate2::write::{GzDecoder, GzEncoder};
use futures::StreamExt;
use object_store::azure::MicrosoftAzureBuilder;
use object_store::buffered::BufWriter;
use object_store::path::Path as ObjectPath;
use object_store::{Attribute, Attributes, ObjectStore, ObjectStoreExt, PutPayload};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, watch};

use crate::format_error_chain;
use crate::storage::SurrealStore;

/// Multipart upload chunk threshold (8 MiB): smaller backups upload in a single atomic PUT,
/// larger backups stream automatically as Azure Block Blob multipart uploads.
const MULTIPART_CHUNK_BYTES: usize = 8 * 1024 * 1024;
/// Flush compressed bytes from the gzip encoder to the object-store writer every 256 KiB.
const GZIP_DRAIN_THRESHOLD_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupConfig {
    /// Enable periodic replication of gzipped SurrealDB snapshots to Azure Blob Storage.
    #[serde(default)]
    pub enabled: bool,

    /// Replication cadence in seconds (default: 900 = every 15 minutes).
    #[serde(default = "default_interval_secs")]
    pub interval_secs: u64,

    /// Maximum number of recent snapshots to retain (0 = unlimited; default: 96 = 24h at 15m).
    #[serde(default = "default_retention_count")]
    pub retention_count: usize,

    /// Optional maximum age in hours for retained snapshots (None = no age limit).
    #[serde(default)]
    pub retention_max_age_hours: Option<u64>,

    /// Run an initial backup right after startup (default: false).
    #[serde(default)]
    pub on_startup: bool,

    /// Flush one final backup during graceful SIGTERM/SIGINT shutdown when unbacked-up writes exist.
    #[serde(default = "default_true")]
    pub on_shutdown: bool,

    /// Skip exporting and uploading when no database writes occurred since the last successful backup.
    #[serde(default = "default_true")]
    pub skip_if_unchanged: bool,

    /// Automatically restore the latest Azure backup on startup if the local database is completely empty.
    #[serde(default)]
    pub restore_on_empty: bool,

    /// Timeout in seconds for a single backup or restore operation (default: 300).
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,

    #[serde(default)]
    pub azure: AzureBackupConfig,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_secs: default_interval_secs(),
            retention_count: default_retention_count(),
            retention_max_age_hours: None,
            on_startup: false,
            on_shutdown: true,
            skip_if_unchanged: true,
            restore_on_empty: false,
            timeout_secs: default_timeout_secs(),
            azure: AzureBackupConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AzureBackupConfig {
    /// Azure Storage account name (or set via `AZURE_STORAGE_ACCOUNT_NAME`).
    #[serde(default)]
    pub account_name: Option<String>,

    /// Azure Blob Storage container name (or set via `AZURE_STORAGE_CONTAINER_NAME` / `AZURE_CONTAINER_NAME`).
    #[serde(default)]
    pub container: Option<String>,

    /// Logical blob key prefix inside the container (default: `"overseer"`).
    #[serde(default = "default_prefix")]
    pub prefix: String,

    /// Optional custom blob service endpoint (sovereign clouds, private endpoints, or Azurite).
    #[serde(default)]
    pub endpoint: Option<String>,

    /// Optional Storage Account Access Key (prefer AKS Workload Identity or Managed Identity instead).
    #[serde(default)]
    pub access_key: Option<String>,

    /// Optional Shared Access Signature (SAS) token.
    #[serde(default)]
    pub sas_token: Option<String>,

    /// Allow plaintext HTTP connections (only for local Azurite emulator testing).
    #[serde(default)]
    pub allow_http: bool,

    /// Connect to local Azurite emulator (`AZURE_STORAGE_USE_EMULATOR`).
    #[serde(default)]
    pub use_emulator: bool,

    /// Acquire OAuth tokens via `az` CLI (convenient for local developer workflows).
    #[serde(default)]
    pub use_azure_cli: bool,
}

impl Default for AzureBackupConfig {
    fn default() -> Self {
        Self {
            account_name: None,
            container: None,
            prefix: default_prefix(),
            endpoint: None,
            access_key: None,
            sas_token: None,
            allow_http: false,
            use_emulator: false,
            use_azure_cli: false,
        }
    }
}

fn default_interval_secs() -> u64 {
    900
}

fn default_retention_count() -> usize {
    96
}

fn default_timeout_secs() -> u64 {
    300
}

fn default_true() -> bool {
    true
}

fn default_prefix() -> String {
    "overseer".to_string()
}

/// JSON manifest written atomically to `<prefix>/latest.json` after each snapshot upload.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupManifest {
    pub version: u32,
    pub blob_path: String,
    pub created_at: DateTime<Utc>,
    pub namespace: String,
    pub database: String,
    pub uncompressed_bytes: u64,
    pub compressed_bytes: u64,
    pub sha256_uncompressed: String,
    pub sha256_compressed: String,
    pub overseer_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupSnapshotInfo {
    pub blob_path: String,
    pub size_bytes: u64,
    pub last_modified: DateTime<Utc>,
    pub is_latest: bool,
}

#[derive(Debug, Clone)]
pub enum BackupRunOutcome {
    Uploaded(BackupManifest),
    SkippedUnchanged { mutation_seq: u64 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupStatus {
    pub enabled: bool,
    pub target: String,
    pub interval_secs: u64,
    pub last_attempt_at: Option<DateTime<Utc>>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub last_blob: Option<String>,
    pub last_compressed_bytes: Option<u64>,
    pub last_uncompressed_bytes: Option<u64>,
    pub last_error: Option<String>,
    pub total_uploaded: u64,
    pub total_skipped: u64,
    pub total_failed: u64,
}

/// Thread-safe runtime telemetry tracker exposed on `/healthz`.
pub struct BackupStatusTracker {
    inner: RwLock<BackupStatus>,
}

impl BackupStatusTracker {
    pub fn new(target: String, interval_secs: u64) -> Self {
        Self {
            inner: RwLock::new(BackupStatus {
                enabled: true,
                target,
                interval_secs,
                last_attempt_at: None,
                last_success_at: None,
                last_blob: None,
                last_compressed_bytes: None,
                last_uncompressed_bytes: None,
                last_error: None,
                total_uploaded: 0,
                total_skipped: 0,
                total_failed: 0,
            }),
        }
    }

    pub fn snapshot(&self) -> BackupStatus {
        self.inner
            .read()
            .expect("backup status lock poisoned")
            .clone()
    }

    fn record_uploaded(&self, manifest: &BackupManifest) {
        let mut st = self.inner.write().expect("backup status lock poisoned");
        let now = Utc::now();
        st.last_attempt_at = Some(now);
        st.last_success_at = Some(now);
        st.last_blob = Some(manifest.blob_path.clone());
        st.last_compressed_bytes = Some(manifest.compressed_bytes);
        st.last_uncompressed_bytes = Some(manifest.uncompressed_bytes);
        st.last_error = None;
        st.total_uploaded += 1;
    }

    fn record_skipped(&self) {
        let mut st = self.inner.write().expect("backup status lock poisoned");
        st.last_attempt_at = Some(Utc::now());
        st.total_skipped += 1;
    }

    fn record_failed(&self, err: &str) {
        let mut st = self.inner.write().expect("backup status lock poisoned");
        st.last_attempt_at = Some(Utc::now());
        st.last_error = Some(err.to_string());
        st.total_failed += 1;
    }
}

/// Builds an Azure Blob Storage `ObjectStore` client supporting AKS Workload Identity,
/// Managed Identity (IMDS), Service Principal, SAS Token, Storage Account Key, Azure CLI,
/// and Azurite emulator.
pub fn build_azure_object_store(cfg: &AzureBackupConfig) -> Result<(Arc<dyn ObjectStore>, String)> {
    let mut builder = MicrosoftAzureBuilder::from_env();

    let account = cfg
        .account_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let container = cfg
        .container
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let endpoint = cfg
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(acct) = account {
        builder = builder.with_account(acct);
    }
    if let Some(cont) = container {
        builder = builder.with_container_name(cont);
    }
    if let Some(ep) = endpoint {
        builder = builder.with_endpoint(ep.to_string());
    }
    if let Some(key) = cfg
        .access_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        builder = builder.with_access_key(key);
    }
    if let Some(sas) = cfg
        .sas_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        builder = builder.with_config(object_store::azure::AzureConfigKey::SasKey, sas);
    }
    if cfg.allow_http {
        builder = builder.with_allow_http(true);
    }
    if cfg.use_emulator {
        builder = builder.with_use_emulator(true);
    }
    if cfg.use_azure_cli {
        builder = builder.with_use_azure_cli(true);
    }

    let store = builder.build().map_err(|e| {
        anyhow::anyhow!(
            "failed to initialize Azure Blob Storage backup client: {}",
            format_error_chain(&e)
        )
    })?;

    let target_label = format!(
        "azure://{}/{}/{}",
        account.unwrap_or("<env-account>"),
        container.unwrap_or("<env-container>"),
        normalize_prefix(&cfg.prefix)
    );
    Ok((Arc::new(store), target_label))
}

/// Derives a safe temp directory next to the SurrealKV database directory (on the Persistent Disk)
/// so restores of large `.surql` snapshots do not exhaust a small `/tmp` emptyDir in Kubernetes.
pub fn surrealkv_restore_temp_dir(endpoint: &str) -> Option<PathBuf> {
    let raw_path = endpoint.strip_prefix("surrealkv://")?;
    let db_path = Path::new(raw_path);
    let parent = db_path.parent().filter(|p| !p.as_os_str().is_empty())?;
    if parent.is_dir() {
        Some(parent.to_path_buf())
    } else {
        None
    }
}

/// Periodic SurrealDB -> Azure Blob Storage snapshot replicator and disaster-recovery restorer.
pub struct BackupReplicator {
    store: SurrealStore,
    object_store: Arc<dyn ObjectStore>,
    config: BackupConfig,
    prefix: String,
    target_label: String,
    status: Arc<BackupStatusTracker>,
    /// Serializes backup/restore executions and tracks the last successfully backed-up mutation_seq.
    run_guard: Mutex<Option<u64>>,
}

impl BackupReplicator {
    pub fn from_azure_config(store: SurrealStore, config: BackupConfig) -> Result<Self> {
        if config.interval_secs == 0 {
            bail!("backup.interval_secs must be >= 1");
        }
        if config.timeout_secs == 0 {
            bail!("backup.timeout_secs must be >= 1");
        }
        let (object_store, target_label) = build_azure_object_store(&config.azure)?;
        Ok(Self::with_object_store(
            store,
            object_store,
            config,
            target_label,
        ))
    }

    pub fn with_object_store(
        store: SurrealStore,
        object_store: Arc<dyn ObjectStore>,
        config: BackupConfig,
        target_label: impl Into<String>,
    ) -> Self {
        let prefix = normalize_prefix(&config.azure.prefix);
        let target_label = target_label.into();
        let status = Arc::new(BackupStatusTracker::new(
            target_label.clone(),
            config.interval_secs,
        ));
        Self {
            store,
            object_store,
            config,
            prefix,
            target_label,
            status,
            run_guard: Mutex::new(None),
        }
    }

    pub fn status_tracker(&self) -> Arc<BackupStatusTracker> {
        self.status.clone()
    }

    pub fn target_label(&self) -> &str {
        &self.target_label
    }

    fn latest_manifest_path(&self) -> ObjectPath {
        join_object_path(&self.prefix, "latest.json")
    }

    fn snapshots_prefix_path(&self) -> ObjectPath {
        join_object_path(&self.prefix, "snapshots")
    }

    fn snapshot_blob_path(&self, now: DateTime<Utc>) -> ObjectPath {
        let filename = format!("overseer-{}.surql.gz", now.format("%Y%m%dT%H%M%S%3fZ"));
        join_object_path(&self.prefix, &format!("snapshots/{filename}"))
    }

    /// Captures a gzipped SurrealQL snapshot from the live database, streams it to object storage,
    /// atomically updates `latest.json`, and enforces configured retention policies.
    pub async fn backup_once(&self, force: bool) -> Result<BackupRunOutcome> {
        let timeout = Duration::from_secs(self.config.timeout_secs.max(1));
        match tokio::time::timeout(timeout, self.backup_once_inner(force)).await {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(err)) => {
                self.status.record_failed(&format!("{err:#}"));
                Err(err)
            }
            Err(_) => {
                let msg = format!(
                    "backup to {} timed out after {}s",
                    self.target_label, self.config.timeout_secs
                );
                self.status.record_failed(&msg);
                bail!("{msg}");
            }
        }
    }

    async fn backup_once_inner(&self, force: bool) -> Result<BackupRunOutcome> {
        let mut last_backed_up_seq = self.run_guard.lock().await;
        let current_seq = self.store.mutation_seq();

        if !force && self.config.skip_if_unchanged && *last_backed_up_seq == Some(current_seq) {
            self.status.record_skipped();
            tracing::debug!(
                target = %self.target_label,
                mutation_seq = current_seq,
                "Skipping periodic backup: no database mutations since last snapshot"
            );
            return Ok(BackupRunOutcome::SkippedUnchanged {
                mutation_seq: current_seq,
            });
        }

        let started = Instant::now();
        let now = Utc::now();
        let blob_path = self.snapshot_blob_path(now);

        let mut attrs = Attributes::new();
        attrs.insert(Attribute::ContentType, "application/gzip".into());

        let mut writer = BufWriter::with_capacity(
            self.object_store.clone(),
            blob_path.clone(),
            MULTIPART_CHUNK_BYTES,
        )
        .with_max_concurrency(4)
        .with_attributes(attrs);

        let mut export_stream = self
            .store
            .export_stream()
            .await
            .context("failed to start SurrealDB streaming export")?;

        let mut encoder = GzEncoder::new(
            Vec::with_capacity(GZIP_DRAIN_THRESHOLD_BYTES),
            Compression::default(),
        );
        let mut raw_hasher = Sha256::new();
        let mut gz_hasher = Sha256::new();
        let mut uncompressed_bytes: u64 = 0;
        let mut compressed_bytes: u64 = 0;

        let stream_result: Result<()> = async {
            while let Some(chunk_res) = export_stream.next().await {
                let chunk = chunk_res.context("SurrealDB export stream error")?;
                if chunk.is_empty() {
                    continue;
                }
                raw_hasher.update(&chunk);
                uncompressed_bytes += chunk.len() as u64;
                encoder
                    .write_all(&chunk)
                    .context("failed to gzip-compress export chunk")?;

                if encoder.get_ref().len() >= GZIP_DRAIN_THRESHOLD_BYTES {
                    let compressed = std::mem::take(encoder.get_mut());
                    gz_hasher.update(&compressed);
                    compressed_bytes += compressed.len() as u64;
                    writer.put(Bytes::from(compressed)).await.map_err(|e| {
                        anyhow::anyhow!("object store upload error: {}", format_error_chain(&e))
                    })?;
                }
            }

            let tail = encoder
                .finish()
                .context("failed to finalize gzip backup stream")?;
            if !tail.is_empty() {
                gz_hasher.update(&tail);
                compressed_bytes += tail.len() as u64;
                writer.put(Bytes::from(tail)).await.map_err(|e| {
                    anyhow::anyhow!(
                        "object store final chunk upload error: {}",
                        format_error_chain(&e)
                    )
                })?;
            }

            writer.shutdown().await.map_err(|e| {
                anyhow::anyhow!(
                    "object store multipart commit error: {}",
                    format_error_chain(&e)
                )
            })?;
            Ok(())
        }
        .await;

        if let Err(err) = stream_result {
            let _ = writer.abort().await;
            return Err(err);
        }

        let manifest = BackupManifest {
            version: 1,
            blob_path: blob_path.to_string(),
            created_at: now,
            namespace: self.store.namespace().to_string(),
            database: self.store.database().to_string(),
            uncompressed_bytes,
            compressed_bytes,
            sha256_uncompressed: hex::encode(raw_hasher.finalize()),
            sha256_compressed: hex::encode(gz_hasher.finalize()),
            overseer_version: env!("CARGO_PKG_VERSION").to_string(),
        };

        let manifest_bytes =
            serde_json::to_vec_pretty(&manifest).context("failed to serialize backup manifest")?;
        let manifest_path = self.latest_manifest_path();
        let mut manifest_attrs = Attributes::new();
        manifest_attrs.insert(Attribute::ContentType, "application/json".into());
        self.object_store
            .put_opts(
                &manifest_path,
                PutPayload::from(manifest_bytes),
                object_store::PutOptions {
                    attributes: manifest_attrs,
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "failed to write backup manifest {}: {}",
                    manifest_path,
                    format_error_chain(&e)
                )
            })?;

        *last_backed_up_seq = Some(current_seq);
        self.status.record_uploaded(&manifest);

        let pruned = self.prune_old_snapshots(&blob_path, now).await;

        tracing::info!(
            target = %self.target_label,
            blob = %manifest.blob_path,
            uncompressed_bytes = manifest.uncompressed_bytes,
            compressed_bytes = manifest.compressed_bytes,
            pruned_snapshots = pruned,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "Replicated backup snapshot to object storage"
        );

        Ok(BackupRunOutcome::Uploaded(manifest))
    }

    async fn prune_old_snapshots(&self, protected_blob: &ObjectPath, now: DateTime<Utc>) -> usize {
        if self.config.retention_count == 0 && self.config.retention_max_age_hours.is_none() {
            return 0;
        }

        let snapshots_prefix = self.snapshots_prefix_path();
        let mut metas = Vec::new();
        let mut list_stream = self.object_store.list(Some(&snapshots_prefix));
        while let Some(item) = list_stream.next().await {
            match item {
                Ok(meta) if meta.location.as_ref().ends_with(".surql.gz") => metas.push(meta),
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(
                        target = %self.target_label,
                        error = %format_error_chain(&e),
                        "Failed to list snapshots during retention pruning"
                    );
                    return 0;
                }
            }
        }

        // Sort newest-first (lexicographical timestamp filename order matches chronological order).
        metas.sort_by(|a, b| {
            b.location
                .as_ref()
                .cmp(a.location.as_ref())
                .then_with(|| b.last_modified.cmp(&a.last_modified))
        });

        let age_cutoff = self
            .config
            .retention_max_age_hours
            .filter(|&h| h > 0)
            .map(|hours| now - chrono::Duration::hours(hours as i64));

        let mut deleted = 0usize;
        for (idx, meta) in metas.into_iter().enumerate() {
            if &meta.location == protected_blob {
                continue;
            }
            let exceeds_count =
                self.config.retention_count > 0 && idx >= self.config.retention_count;
            let exceeds_age = age_cutoff.is_some_and(|cutoff| {
                parse_snapshot_timestamp(meta.location.as_ref()).unwrap_or(meta.last_modified)
                    < cutoff
            });

            if exceeds_count || exceeds_age {
                match self.object_store.delete(&meta.location).await {
                    Ok(()) => deleted += 1,
                    Err(e) => {
                        tracing::warn!(
                            blob = %meta.location,
                            error = %format_error_chain(&e),
                            "Failed to delete expired backup snapshot"
                        );
                    }
                }
            }
        }
        deleted
    }

    /// Reads `<prefix>/latest.json` if present, returning `Ok(None)` when no backup exists yet.
    pub async fn latest_manifest(&self) -> Result<Option<BackupManifest>> {
        let path = self.latest_manifest_path();
        match self.object_store.get(&path).await {
            Ok(resp) => {
                let bytes = resp.bytes().await.map_err(|e| {
                    anyhow::anyhow!(
                        "failed to read backup manifest {}: {}",
                        path,
                        format_error_chain(&e)
                    )
                })?;
                let manifest: BackupManifest = serde_json::from_slice(&bytes)
                    .with_context(|| format!("failed to parse backup manifest {path}"))?;
                Ok(Some(manifest))
            }
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => bail!(
                "failed to fetch backup manifest {}: {}",
                path,
                format_error_chain(&e)
            ),
        }
    }

    /// Lists available `.surql.gz` backup snapshots in newest-first order.
    pub async fn list_snapshots(&self) -> Result<Vec<BackupSnapshotInfo>> {
        list_snapshots_in_store(&self.object_store, &self.prefix).await
    }

    /// Restores the latest snapshot from object storage only if the local database is empty.
    pub async fn restore_latest_if_empty(
        &self,
        temp_dir: Option<&Path>,
    ) -> Result<Option<BackupManifest>> {
        if !self.store.is_empty().await? {
            tracing::debug!(
                target = %self.target_label,
                "Local SurrealDB is non-empty; skipping restore-on-empty"
            );
            return Ok(None);
        }

        let Some(manifest) = self.latest_manifest().await? else {
            tracing::info!(
                target = %self.target_label,
                "Local SurrealDB is empty and no backup manifest exists yet in object storage"
            );
            return Ok(None);
        };

        tracing::info!(
            target = %self.target_label,
            blob = %manifest.blob_path,
            created_at = %manifest.created_at,
            "Local SurrealDB is empty; restoring latest snapshot from object storage"
        );
        let restored = self
            .restore_snapshot(Some(&manifest.blob_path), false, temp_dir)
            .await?;
        Ok(Some(restored))
    }

    /// Downloads, verifies (SHA-256), decompresses, and imports a snapshot into `SurrealStore`.
    pub async fn restore_snapshot(
        &self,
        explicit_blob_path: Option<&str>,
        force: bool,
        temp_dir: Option<&Path>,
    ) -> Result<BackupManifest> {
        let _guard = self.run_guard.lock().await;

        let is_empty = self.store.is_empty().await?;
        if !is_empty && !force {
            bail!(
                "refusing to restore into a non-empty database without --force (existing data would be overwritten)"
            );
        }

        let latest = self.latest_manifest().await?;
        let (target_path, expected_manifest) = match explicit_blob_path {
            Some(path) => {
                let normalized = path.trim_start_matches('/').to_string();
                let matching_manifest = latest.filter(|m| m.blob_path == normalized);
                (ObjectPath::from(normalized.as_str()), matching_manifest)
            }
            None => {
                let manifest = latest.ok_or_else(|| {
                    anyhow::anyhow!(
                        "no backup manifest found at {} in {}",
                        self.latest_manifest_path(),
                        self.target_label
                    )
                })?;
                let obj_path = ObjectPath::from(manifest.blob_path.as_str());
                (obj_path, Some(manifest))
            }
        };

        let get_res = self.object_store.get(&target_path).await.map_err(|e| {
            anyhow::anyhow!(
                "failed to download backup blob {}: {}",
                target_path,
                format_error_chain(&e)
            )
        })?;

        let mut tmp_file = match temp_dir {
            Some(dir) => tempfile::Builder::new()
                .prefix(".overseer-restore-")
                .suffix(".surql")
                .tempfile_in(dir)
                .with_context(|| {
                    format!("failed to create restore temp file in {}", dir.display())
                })?,
            None => tempfile::Builder::new()
                .prefix(".overseer-restore-")
                .suffix(".surql")
                .tempfile()
                .context("failed to create restore temp file")?,
        };

        let mut gz_hasher = Sha256::new();
        let mut raw_hasher = Sha256::new();
        let mut compressed_bytes: u64 = 0;
        let mut uncompressed_bytes: u64 = 0;

        {
            struct HashingWriter<'a, W: Write> {
                inner: W,
                hasher: &'a mut Sha256,
                written: &'a mut u64,
            }
            impl<W: Write> Write for HashingWriter<'_, W> {
                fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                    let n = self.inner.write(buf)?;
                    self.hasher.update(&buf[..n]);
                    *self.written += n as u64;
                    Ok(n)
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    self.inner.flush()
                }
            }

            let hashing_file = HashingWriter {
                inner: std::io::BufWriter::new(tmp_file.as_file_mut()),
                hasher: &mut raw_hasher,
                written: &mut uncompressed_bytes,
            };
            let mut decoder = GzDecoder::new(hashing_file);

            let mut stream = get_res.into_stream();
            while let Some(chunk_res) = stream.next().await {
                let chunk = chunk_res.map_err(|e| {
                    anyhow::anyhow!(
                        "error streaming backup blob {}: {}",
                        target_path,
                        format_error_chain(&e)
                    )
                })?;
                gz_hasher.update(&chunk);
                compressed_bytes += chunk.len() as u64;
                decoder
                    .write_all(&chunk)
                    .context("failed to gunzip backup snapshot")?;
            }
            let mut hashing_file = decoder
                .finish()
                .context("failed to finalize gunzip of backup snapshot")?;
            hashing_file
                .flush()
                .context("failed to flush decompressed restore file")?;
        }

        let actual_gz_sha = hex::encode(gz_hasher.finalize());
        let actual_raw_sha = hex::encode(raw_hasher.finalize());

        if let Some(ref manifest) = expected_manifest {
            if manifest.sha256_compressed != actual_gz_sha {
                bail!(
                    "compressed SHA-256 mismatch for {}: expected {}, got {}",
                    target_path,
                    manifest.sha256_compressed,
                    actual_gz_sha
                );
            }
            if manifest.sha256_uncompressed != actual_raw_sha {
                bail!(
                    "uncompressed SHA-256 mismatch for {}: expected {}, got {}",
                    target_path,
                    manifest.sha256_uncompressed,
                    actual_raw_sha
                );
            }
        }

        self.store
            .import_file(tmp_file.path(), force && !is_empty)
            .await
            .context("failed to import restored SurrealQL snapshot")?;

        let restored_manifest = expected_manifest.unwrap_or_else(|| BackupManifest {
            version: 1,
            blob_path: target_path.to_string(),
            created_at: parse_snapshot_timestamp(target_path.as_ref()).unwrap_or_else(Utc::now),
            namespace: self.store.namespace().to_string(),
            database: self.store.database().to_string(),
            uncompressed_bytes,
            compressed_bytes,
            sha256_uncompressed: actual_raw_sha,
            sha256_compressed: actual_gz_sha,
            overseer_version: env!("CARGO_PKG_VERSION").to_string(),
        });

        tracing::info!(
            target = %self.target_label,
            blob = %restored_manifest.blob_path,
            uncompressed_bytes = restored_manifest.uncompressed_bytes,
            compressed_bytes = restored_manifest.compressed_bytes,
            "Restored SurrealDB snapshot from object storage"
        );

        Ok(restored_manifest)
    }

    /// Spawns the periodic background backup loop. Stops cleanly when `shutdown_rx` receives `true`.
    pub fn spawn_background_loop(
        self: Arc<Self>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            tracing::info!(
                target = %self.target_label,
                interval_secs = self.config.interval_secs,
                retention_count = self.config.retention_count,
                retention_max_age_hours = ?self.config.retention_max_age_hours,
                skip_if_unchanged = self.config.skip_if_unchanged,
                on_startup = self.config.on_startup,
                on_shutdown = self.config.on_shutdown,
                "Periodic Azure backup replicator started"
            );

            if self.config.on_startup
                && let Err(err) = self.backup_once(false).await
            {
                tracing::error!(
                    target = %self.target_label,
                    error = %format!("{err:#}"),
                    "Startup backup failed (will retry on next interval)"
                );
            }

            let mut ticker =
                tokio::time::interval(Duration::from_secs(self.config.interval_secs.max(1)));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Consume the immediate first tick so we wait one full interval after startup.
            ticker.tick().await;

            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        if let Err(err) = self.backup_once(false).await {
                            tracing::error!(
                                target = %self.target_label,
                                error = %format!("{err:#}"),
                                "Periodic backup replication failed"
                            );
                        }
                    }
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
            }

            if self.config.on_shutdown {
                tracing::info!(
                    target = %self.target_label,
                    "Running final backup flush before shutdown"
                );
                match self.backup_once(false).await {
                    Ok(BackupRunOutcome::Uploaded(m)) => {
                        tracing::info!(
                            blob = %m.blob_path,
                            compressed_bytes = m.compressed_bytes,
                            "Final shutdown backup complete"
                        );
                    }
                    Ok(BackupRunOutcome::SkippedUnchanged { .. }) => {
                        tracing::info!("No unbacked-up writes at shutdown; skipping final upload");
                    }
                    Err(err) => {
                        tracing::error!(
                            target = %self.target_label,
                            error = %format!("{err:#}"),
                            "Final shutdown backup failed"
                        );
                    }
                }
            }
        })
    }
}

/// Lists available backup snapshots directly from Azure Blob Storage without opening SurrealDB.
pub async fn list_azure_snapshots(
    cfg: &AzureBackupConfig,
) -> Result<(String, Vec<BackupSnapshotInfo>)> {
    let (object_store, target_label) = build_azure_object_store(cfg)?;
    let prefix = normalize_prefix(&cfg.prefix);
    let snapshots = list_snapshots_in_store(&object_store, &prefix).await?;
    Ok((target_label, snapshots))
}

async fn list_snapshots_in_store(
    object_store: &Arc<dyn ObjectStore>,
    prefix: &str,
) -> Result<Vec<BackupSnapshotInfo>> {
    let manifest_path = join_object_path(prefix, "latest.json");
    let latest_blob = match object_store.get(&manifest_path).await {
        Ok(resp) => {
            let bytes = resp.bytes().await.map_err(|e| {
                anyhow::anyhow!(
                    "failed to read backup manifest {}: {}",
                    manifest_path,
                    format_error_chain(&e)
                )
            })?;
            let manifest: BackupManifest = serde_json::from_slice(&bytes)
                .with_context(|| format!("failed to parse backup manifest {manifest_path}"))?;
            Some(manifest.blob_path)
        }
        Err(object_store::Error::NotFound { .. }) => None,
        Err(e) => bail!(
            "failed to fetch backup manifest {}: {}",
            manifest_path,
            format_error_chain(&e)
        ),
    };

    let snapshots_prefix = join_object_path(prefix, "snapshots");
    let mut items = Vec::new();
    let mut stream = object_store.list(Some(&snapshots_prefix));
    while let Some(entry) = stream.next().await {
        let meta = entry.map_err(|e| {
            anyhow::anyhow!(
                "failed to list backup snapshots under {}: {}",
                snapshots_prefix,
                format_error_chain(&e)
            )
        })?;
        if !meta.location.as_ref().ends_with(".surql.gz") {
            continue;
        }
        let blob_path = meta.location.to_string();
        items.push(BackupSnapshotInfo {
            is_latest: latest_blob.as_deref() == Some(blob_path.as_str()),
            blob_path,
            size_bytes: meta.size,
            last_modified: meta.last_modified,
        });
    }

    items.sort_by(|a, b| {
        b.blob_path
            .cmp(&a.blob_path)
            .then_with(|| b.last_modified.cmp(&a.last_modified))
    });
    Ok(items)
}

fn normalize_prefix(raw: &str) -> String {
    raw.trim().trim_matches('/').to_string()
}

fn join_object_path(prefix: &str, suffix: &str) -> ObjectPath {
    if prefix.is_empty() {
        ObjectPath::from(suffix.trim_start_matches('/'))
    } else {
        ObjectPath::from(format!("{}/{}", prefix, suffix.trim_start_matches('/')))
    }
}

fn parse_snapshot_timestamp(path: &str) -> Option<DateTime<Utc>> {
    let filename = path.rsplit('/').next()?;
    let stem = filename
        .strip_prefix("overseer-")?
        .strip_suffix(".surql.gz")?;
    chrono::NaiveDateTime::parse_from_str(stem, "%Y%m%dT%H%M%S%3fZ")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(stem, "%Y%m%dT%H%M%SZ"))
        .ok()
        .map(|ndt| ndt.and_utc())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_prefix_trims_slashes() {
        assert_eq!(normalize_prefix(" /overseer/prod/ "), "overseer/prod");
        assert_eq!(normalize_prefix("/"), "");
        assert_eq!(normalize_prefix(""), "");
    }

    #[test]
    fn parse_snapshot_timestamp_handles_millis_and_seconds() {
        let dt =
            parse_snapshot_timestamp("overseer/snapshots/overseer-20261128T231500123Z.surql.gz")
                .expect("should parse ms timestamp");
        assert_eq!(
            dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
            "2026-11-28T23:15:00.123Z"
        );

        let dt2 = parse_snapshot_timestamp("snapshots/overseer-20261128T231500Z.surql.gz")
            .expect("should parse sec timestamp");
        assert_eq!(
            dt2.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            "2026-11-28T23:15:00Z"
        );
    }

    #[test]
    fn surrealkv_restore_temp_dir_extracts_existing_parent() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = format!("surrealkv://{}/overseer-db", dir.path().display());
        assert_eq!(
            surrealkv_restore_temp_dir(&endpoint).as_deref(),
            Some(dir.path())
        );
        assert!(surrealkv_restore_temp_dir("mem://").is_none());
        assert!(surrealkv_restore_temp_dir("ws://127.0.0.1:8000").is_none());
    }
}
