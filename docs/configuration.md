# Configuration Reference

Overseer follows 12-factor configuration precedence:

```text
Built-in defaults  <  TOML file (--config / OVERSEER_CONFIG)  <  Environment variables  <  CLI flags
```

When deployed via the Helm chart, `config.*` in [`charts/overseer/values.yaml`](../charts/overseer/values.yaml) renders into a `ConfigMap` loaded via `envFrom`, and `secrets.*` (or `secrets.existingSecret`) loads API keys and optional backup credentials via `envFrom`.

For a complete TOML template, see [`overseer.example.toml`](../overseer.example.toml) or run `overseer init-config`.

---

## 1. Server & Operations

| Helm Value | Environment Variable | TOML Key | Default | Notes |
| :--- | :--- | :--- | :--- | :--- |
| `config.bind` | `OVERSEER_BIND` | `server.bind` | `"0.0.0.0:8080"` | HTTP listen address inside container. |
| `config.publicUrl` | `OVERSEER_PUBLIC_URL` | `server.public_url` | `"https://overseer.example.com"` (chart) / `"http://localhost:8080"` (bin) | External URL advertised in RFC 9728 OAuth metadata and `/review` UI links. |
| `config.logLevel` | `RUST_LOG` | — | `"overseer=info,warn"` | Rust `tracing` filter directive. |
| `config.autoReindexOnMismatch` | `OVERSEER_AUTO_REINDEX` | — (CLI `--auto-reindex`) | `false` | **Recommended for GitOps/Argo CD.** Defers HNSW creation, checks stored post provenance (`embedding_provider`, `embedding_model`, `embedding_dimensions`), and re-embeds *only* when mismatched. No-op (zero API calls) on subsequent restarts. |
| `config.reindexOnStartup` | `OVERSEER_REINDEX` | — (CLI `--reindex`) | `false` | Forces full re-embed + HNSW rebuild on **every** startup. Prefer `autoReindexOnMismatch` under Argo CD. |

---

## 2. Storage & SurrealKV Memory

| Helm Value | Environment Variable | TOML Key | Default | Notes |
| :--- | :--- | :--- | :--- | :--- |
| `config.storage.endpoint` | `OVERSEER_STORAGE_ENDPOINT` | `storage.endpoint` | Auto-derived: `surrealkv://<persistence.mountPath>/overseer-db` | Supports `surrealkv://<path>`, `mem://` (testing only), or `ws://<host>:<port>` (remote SurrealDB). |
| `config.storage.namespace` | `OVERSEER_STORAGE_NAMESPACE` | `storage.namespace` | `"overseer"` | SurrealDB namespace. |
| `config.storage.database` | `OVERSEER_STORAGE_DATABASE` | `storage.database` | `"memory"` | SurrealDB database name. |
| `config.surrealdb.maxMemtableSize` | `SURREAL_SURREALKV_MAX_MEMTABLE_SIZE` | — | `""` (auto from cgroup) | Optional byte count cap for SurrealKV memtable. |
| `config.surrealdb.blockCacheCapacity` | `SURREAL_SURREALKV_BLOCK_CACHE_CAPACITY` | — | `""` (auto from cgroup) | Optional byte count cap for SurrealKV block cache. |
| `config.surrealdb.hnswCacheSize` | `SURREAL_HNSW_CACHE_SIZE` | — | `""` (auto from cgroup) | Optional byte count cap for HNSW cache. |
| `config.surrealdb.memoryThreshold` | `SURREAL_MEMORY_THRESHOLD` | — | `""` (auto from cgroup) | Optional SurrealDB memory threshold (e.g. `"768MiB"`). |

---

## 3. Embeddings

| Helm Value | Environment Variable | TOML Key | Default | Notes |
| :--- | :--- | :--- | :--- | :--- |
| `config.embedding.provider` | `OVERSEER_EMBEDDING_PROVIDER` | `embedding.provider` | `"openai"` | `"openai"`, `"anthropic"` (Voyage AI; alias `"voyage"`), or `"local"` (offline deterministic hash embedder for dev/tests). |
| `config.embedding.model` | `OVERSEER_EMBEDDING_MODEL` | `embedding.model` | `"text-embedding-3-small"` | Examples: `text-embedding-3-small`, `text-embedding-3-large`, `voyage-4`, `voyage-code-4`. |
| `config.embedding.baseUrl` | `OVERSEER_EMBEDDING_BASE_URL` | `embedding.base_url` | `""` | Optional enterprise proxy/gateway base URL override. |
| `config.embedding.dimensions` | `OVERSEER_EMBEDDING_DIMENSIONS` | `embedding.dimensions` | `null` (model default) | Optional Matryoshka vector dimension override (e.g. `512` for `text-embedding-3-small`). |
| `secrets.existingSecret` / `secrets.openaiApiKey` | `OPENAI_API_KEY` | `embedding.api_key` | — | Required when `provider == "openai"`. |
| `secrets.existingSecret` / `secrets.voyageApiKey` | `VOYAGE_API_KEY` (fallback: `ANTHROPIC_EMBEDDING_API_KEY`, `ANTHROPIC_API_KEY`) | `embedding.api_key` | — | Required when `provider == "anthropic"`. |

### Upgrading embedding models or dimensions safely

Every stored post tracks `embedding_provider`, `embedding_model`, and `embedding_dimensions`. With `config.autoReindexOnMismatch: true`, changing `config.embedding.provider`, `model`, or `dimensions` in Git causes the next pod startup to:
1. Defer HNSW index creation so mismatched dimensions don't fail startup.
2. Compute all new embeddings first (aborting without touching existing data if the upstream API fails).
3. Drop the old HNSW index, update vectors + provenance metadata, and rebuild `post_embedding_hnsw` at the new dimension.
4. Skip re-embedding completely on all subsequent restarts.

---

## 4. Decision Model

Used on `publish` to auto-assign pre-approved tags (when omitted), merge repeat-correction duplicates into `collision_count`, and flag semantic conflicts.

| Helm Value | Environment Variable | TOML Key | Default | Notes |
| :--- | :--- | :--- | :--- | :--- |
| `config.decision.provider` | `OVERSEER_DECISION_PROVIDER` | `decision.provider` | `"openai"` | `"openai"` (`POST /v1/decisions`) or `"local"` (offline heuristic fallback). |
| `config.decision.model` | `OVERSEER_DECISION_MODEL` | `decision.model` | `"gpt-6-luna"` | Model identifier for OpenAI Decisions API. |
| `config.decision.baseUrl` | `OVERSEER_DECISION_BASE_URL` | `decision.base_url` | `""` | Optional gateway/proxy base URL override. |
| `config.decision.timeoutMs` | `OVERSEER_DECISION_TIMEOUT_MS` | `decision.timeout_ms` | `5000` (bin) / `null` (chart) | Request timeout in milliseconds. |
| `secrets.existingSecret` / `secrets.openaiApiKey` | `OPENAI_API_KEY` | `decision.api_key` | — | Shared with OpenAI embeddings when `provider == "openai"`. |

---

## 5. Search & Seed Tags

| Helm Value | Environment Variable | TOML Key | Default | Notes |
| :--- | :--- | :--- | :--- | :--- |
| `config.search.minSimilarity` | `OVERSEER_MIN_SIMILARITY` | `search.min_similarity` | `null` (`0.30` neural, `0.12` local) | Minimum cosine similarity `[0.0, 1.0]` applied before vote/applied re-ranking. |
| `config.seedTags` | `OVERSEER_SEED_TAGS` | `seed.default_tags` | 10 starter tags (`architecture`, `security`, `database`, `api-design`, `testing`, `performance`, `error-handling`, `deployment`, `gotcha`, `conventions`) | Comma-separated in env var; idempotently seeded on startup. |

---

## 6. Authentication & Backups

- **Microsoft Entra ID options** (`config.auth.*` / `ENTRA_*`): documented in [`entra-auth.md`](entra-auth.md).
- **Azure Blob Storage backup options** (`config.backup.*` / `OVERSEER_BACKUP_*`): documented in [`backups-and-migrations.md`](backups-and-migrations.md).

---

## 7. CLI Subcommands & Flags

```text
overseer [OPTIONS] <COMMAND>

Commands:
  serve         Run Streamable HTTP MCP + /review UI + OAuth proxy + K8s probes
  mcp           Run stdio MCP server (--token / OVERSEER_BEARER_TOKEN)
  backup        Manage Azure Blob Storage snapshots (list | now | restore)
  init-config   Print example overseer.toml to stdout

Global Options:
  -c, --config <PATH>                  Path to TOML config (env: OVERSEER_CONFIG)
      --storage <ENDPOINT>             Override storage.endpoint
      --auth-mode <entra|dev>          Override auth.mode
      --embedding-provider <PROVIDER>  Override embedding.provider
      --embedding-model <MODEL>        Override embedding.model
      --decision-provider <PROVIDER>   Override decision.provider
      --decision-model <MODEL>         Override decision.model
      --min-similarity <FLOAT>         Override search.min_similarity (0.0..=1.0)
      --reindex                        Unconditional re-embed on startup (env: OVERSEER_REINDEX)
      --auto-reindex                   Idempotent re-embed on mismatch (env: OVERSEER_AUTO_REINDEX)
```

> **Note:** `auth.mode: dev` accepts synthetic `dev:<user>:<admin|authoritative|contributor>[:agent]` tokens and is strictly for local development/testing — never use it in production.
