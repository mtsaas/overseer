# Azure Blob Storage Backups & Embedded Schema Migrations

---

## Part 1: Periodic Azure Blob Storage Backups

Embedded SurrealKV runs on a local Kubernetes Persistent Disk (`surrealkv://`), not directly on object storage. To provide off-disk durability and point-in-time disaster recovery, Overseer includes a built-in streaming backup replicator and restorer backed by `object_store`.

### How it works

- **Zero local temp disk on backup:** Streams `db.export(())` → `flate2` gzip compression → 8 MiB multipart Azure Block Blob upload to:
  - `<prefix>/snapshots/overseer-YYYYMMDDTHHMMSSfffZ.surql.gz`
  - Atomically updates `<prefix>/latest.json` with `blob_path`, `created_at`, `compressed_bytes`, `uncompressed_bytes`, `sha256_compressed`, and `sha256_uncompressed`.
- **Write-aware deduplication:** Tracks a monotonic in-process `mutation_seq`. When `skipIfUnchanged: true`, scheduled ticks with zero writes since the last backup are skipped cleanly.
- **Retention pruning:** Prunes old snapshots by `retentionCount` (default `96` = 24h at 15m) and optional `retentionMaxAgeHours`, always protecting the latest snapshot.
- **Graceful shutdown flush:** When `onShutdown: true`, a final backup runs after HTTP/MCP connections drain on `SIGTERM`/`SIGINT` if unbacked-up writes exist.
- **Checksum-verified auto-restore (`restoreOnEmpty: true`):** On startup, if all Overseer data tables are empty (e.g. brand-new PVC after disaster recovery), Overseer downloads the snapshot referenced by `latest.json`, verifies both compressed and uncompressed SHA-256 digests, stages the decompressed `.surql` adjacent to SurrealKV on the PVC (avoiding small `/tmp` `emptyDir` limits), imports it, runs any pending schema migrations, and then runs `--auto-reindex` if embedding dimensions changed.

### Authentication (AKS Workload Identity recommended)

1. Create a **User-Assigned Managed Identity (UAMI)** in Azure and grant it **Storage Blob Data Contributor** on the backup Storage Account (or container).
2. Create a federated identity credential linking the UAMI to your AKS OIDC issuer and Kubernetes ServiceAccount (`system:serviceaccount:<namespace>:<release-name>`).
3. Configure the Helm values (no static storage keys required; works cleanly with `serviceAccount.automount: false`):

```yaml
serviceAccount:
  create: true
  automount: false
  annotations:
    azure.workload.identity/client-id: "<uami-client-id>"

podLabels:
  azure.workload.identity/use: "true"

config:
  backup:
    enabled: true
    intervalSecs: 900
    retentionCount: 96
    retentionMaxAgeHours: 168
    onStartup: false
    onShutdown: true
    skipIfUnchanged: true
    restoreOnEmpty: true
    timeoutSecs: 300
    azure:
      accountName: "<storage-account>"
      container: "overseer-backups"
      prefix: "prod/overseer"
```

Other supported authentication mechanisms (read automatically from environment / `secrets.existingSecret`):
- **Managed Identity (IMDS):** Automatic on Azure VMs / AKS node identity when no explicit credentials are set.
- **Service Principal:** `AZURE_CLIENT_ID`, `AZURE_CLIENT_SECRET`, `AZURE_TENANT_ID`.
- **SAS Token:** `AZURE_STORAGE_SAS_KEY`.
- **Storage Account Key:** `AZURE_STORAGE_ACCOUNT_KEY`.
- **Local Azurite emulator:** `config.backup.azure.useEmulator: true` + `allowHttp: true` + `endpoint`.

### Configuration Options

| Helm Value (`config.backup.*`) | Environment Variable | Default | Notes |
| :--- | :--- | :--- | :--- |
| `enabled` | `OVERSEER_BACKUP_ENABLED` | `false` | Enables periodic replication loop and optional `restoreOnEmpty`. |
| `intervalSecs` | `OVERSEER_BACKUP_INTERVAL_SECS` | `900` | Seconds between scheduled backups. |
| `retentionCount` | `OVERSEER_BACKUP_RETENTION_COUNT` | `96` | Max snapshots kept (`0` = unlimited). |
| `retentionMaxAgeHours` | `OVERSEER_BACKUP_RETENTION_MAX_AGE_HOURS` | `null` | Optional age-based pruning cutoff in hours. |
| `onStartup` | `OVERSEER_BACKUP_ON_STARTUP` | `false` | Upload an immediate backup right after startup. |
| `onShutdown` | `OVERSEER_BACKUP_ON_SHUTDOWN` | `true` | Flush final backup on `SIGTERM` if writes occurred. |
| `skipIfUnchanged` | `OVERSEER_BACKUP_SKIP_IF_UNCHANGED` | `true` | Skip export/upload when no mutations occurred. |
| `restoreOnEmpty` | `OVERSEER_BACKUP_RESTORE_ON_EMPTY` | `false` | Auto-restore latest snapshot on startup if local DB is empty. |
| `timeoutSecs` | `OVERSEER_BACKUP_TIMEOUT_SECS` | `300` | Per-operation timeout in seconds. |
| `azure.accountName` | `OVERSEER_BACKUP_AZURE_ACCOUNT_NAME` / `AZURE_STORAGE_ACCOUNT_NAME` | `""` | Azure Storage account name. |
| `azure.container` | `OVERSEER_BACKUP_AZURE_CONTAINER` / `AZURE_STORAGE_CONTAINER_NAME` | `""` | Azure Blob container name. |
| `azure.prefix` | `OVERSEER_BACKUP_AZURE_PREFIX` | `"overseer"` | Blob key prefix inside container. |
| `azure.endpoint` | `OVERSEER_BACKUP_AZURE_ENDPOINT` / `AZURE_STORAGE_ENDPOINT` | `""` | Optional custom endpoint (private endpoint, sovereign cloud, Azurite). |
| `azure.allowHttp` | `OVERSEER_BACKUP_AZURE_ALLOW_HTTP` | `false` | Plaintext HTTP (local emulator only). |
| `azure.useEmulator` | `OVERSEER_BACKUP_AZURE_USE_EMULATOR` | `false` | Connect to Azurite emulator. |

### Backup CLI & Observability

- **Health telemetry:** `GET /healthz` includes a `"backup"` JSON object with `enabled`, `target`, `interval_secs`, `last_attempt_at`, `last_success_at`, `last_blob`, `last_compressed_bytes`, `last_uncompressed_bytes`, `last_error`, `total_uploaded`, `total_skipped`, and `total_failed`.
- **List snapshots (lock-free; safe while server is running):**
  ```bash
  kubectl exec -n overseer statefulset/overseer -- overseer backup list
  ```
- **Manual snapshot or point-in-time restore** (stop the running `serve` process first when targeting embedded `surrealkv://`, since SurrealKV holds an exclusive file lock):
  ```bash
  overseer backup now
  overseer backup restore                           # restores latest.json into an empty DB
  overseer backup restore --blob <path> --force     # overwrites an existing DB with a specific snapshot
  ```

---

## Part 2: Embedded Schema Migrations

Because embedded SurrealKV holds an exclusive PVC lock, schema migrations run automatically inside the Overseer binary on startup (rather than via a separate Helm pre-upgrade `Job`).

### How it works

- Ordered, forward-only `.surql` files live in [`migrations/`](../migrations/) (starting with [`migrations/0001_initial_schema.surql`](../migrations/0001_initial_schema.surql)) and are compiled into the binary via `include_str!` in [`src/storage/migrations.rs`](../src/storage/migrations.rs).
- Applied migrations are tracked in the `_schema_migration` table (`version`, `name`, `checksum`, `applied_at`).
- On every startup (and immediately after any backup restore via `SurrealStore::import_file`):
  1. Already-applied migrations are verified against their SHA-256 checksum (CRLF-normalized). Editing a released migration fails fast.
  2. If the database is at a newer schema version than the running binary, startup fails fast to prevent accidental downgrades.
  3. Pending migrations execute in strictly ascending version order.
- **Note on HNSW:** `post_embedding_hnsw` is intentionally kept outside static `.surql` migrations because its `DIMENSION` is runtime-configured and managed by `ensure_embedding_index()` + `--auto-reindex`.

### Adding a new migration

1. Create `migrations/NNNN_<short_name>.surql` (for example, `migrations/0002_add_post_updated_idx.surql`). Never edit an already-released migration file.
2. Append a new `Migration` entry to `MIGRATIONS` in [`src/storage/migrations.rs`](../src/storage/migrations.rs) with the next strictly ascending `version`.
3. Run `cargo test` — unit and integration tests validate ascending version order, checksum integrity, idempotent reconnects, and backup-restore upgrades.
