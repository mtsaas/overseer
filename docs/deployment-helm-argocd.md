# Deploying Overseer with Helm & Argo CD

Overseer is packaged as a single-binary Kubernetes `StatefulSet` backed by embedded **SurrealDB (SurrealKV)** on a Persistent Disk. The Helm chart lives in [`charts/overseer/`](../charts/overseer/) and is published on every release to `oci://ghcr.io/mtsaas/charts/overseer`.

---

## 1. Architecture & Non-Negotiable Constraints

Before customizing `values.yaml`, understand how embedded SurrealKV behaves in Kubernetes:

- **Single writer (`replicaCount: 1`):** Embedded SurrealKV holds an exclusive `LOCK` file on its PVC. Running `replicaCount > 1` with `surrealkv://` is blocked at Helm template time. To scale horizontally, set `config.storage.endpoint` to an external SurrealDB cluster (`ws://...`) and `persistence.enabled: false`.
- **Persistent Disk required (`persistence.enabled: true`):** Template rendering fails if `persistence.enabled: false` while using `surrealkv://`. Never point SurrealKV at FUSE-mounted object storage; use an SSD-backed block storage class (e.g. `managed-csi-premium`, `gp3`, `pd-ssd`) and enable built-in [Azure Blob Storage backups](backups-and-migrations.md) for off-disk durability.
- **Graceful shutdown (`terminationGracePeriodSeconds: 30`):** Gives SurrealKV time to flush its WAL and release its `LOCK` file, and gives the backup replicator time to flush a final snapshot when `config.backup.onShutdown: true`.
- **Hardened pod security by default:** Runs as non-root UID/GID `10001`, `readOnlyRootFilesystem: true`, all Linux capabilities dropped, `seccompProfile: RuntimeDefault`, and `serviceAccount.automount: false`.
- **PodDisruptionBudget:** Keep `podDisruptionBudget.enabled: false` when `replicaCount: 1` (a PDB with `minAvailable: 1` on a single-replica workload blocks voluntary node drains).

---

## 2. Installing with Helm (CLI)

### From the OCI registry (recommended)

```bash
helm upgrade --install overseer oci://ghcr.io/mtsaas/charts/overseer \
  --version 0.1.1 \
  --namespace overseer --create-namespace \
  -f values-prod.yaml
```

### From a local checkout

```bash
helm upgrade --install overseer ./charts/overseer \
  --namespace overseer --create-namespace \
  -f values-prod.yaml
```

### Minimal production `values-prod.yaml`

```yaml
image:
  repository: ghcr.io/mtsaas/overseer
  # Optional: defaults to Chart.appVersion when empty; prefer digest in GitOps
  tag: ""
  # digest: "sha256:..."

serviceAccount:
  create: true
  automount: false
  annotations:
    azure.workload.identity/client-id: "<uami-client-id>"

podLabels:
  azure.workload.identity/use: "true"

persistence:
  enabled: true
  storageClassName: managed-csi-premium
  volumeMode: Filesystem
  size: 10Gi
  retentionPolicy:
    enabled: true
    whenDeleted: Retain
    whenScaled: Retain

resources:
  requests:
    cpu: 100m
    memory: 256Mi
  limits:
    cpu: 1000m
    memory: 1Gi

config:
  publicUrl: https://overseer.example.com
  autoReindexOnMismatch: true

  embedding:
    provider: openai
    model: text-embedding-3-small
    # dimensions: 512

  decision:
    provider: openai
    model: gpt-6-luna

  auth:
    mode: entra
    entra:
      tenantId: "<entra-tenant-id>"
      clientId: "<entra-client-id>"
      adminGroups:
        - "<admin-security-group-oid>"
      authoritativeGroups:
        - "<authoritative-security-group-oid>"

  backup:
    enabled: true
    intervalSecs: 900
    retentionCount: 96
    retentionMaxAgeHours: 168
    onShutdown: true
    skipIfUnchanged: true
    restoreOnEmpty: true
    azure:
      accountName: "<storage-account>"
      container: overseer-backups
      prefix: prod/overseer

secrets:
  existingSecret: overseer-api-keys

ingress:
  enabled: true
  className: nginx
  annotations:
    cert-manager.io/cluster-issuer: letsencrypt-prod
    nginx.ingress.kubernetes.io/proxy-read-timeout: "3600"
    nginx.ingress.kubernetes.io/proxy-send-timeout: "3600"
  hosts:
    - host: overseer.example.com
      paths:
        - path: /
          pathType: Prefix
  tls:
    - secretName: overseer-tls
      hosts:
        - overseer.example.com
```

---

## 3. Deploying with Argo CD

A complete reference manifest is maintained at [`deploy/argocd/application.yaml`](../deploy/argocd/application.yaml).

### Key Argo CD settings to preserve

1. **Source options:**
   - **OCI chart (recommended for version pinning):**
     ```yaml
     source:
       repoURL: ghcr.io/mtsaas/charts
       chart: overseer
       targetRevision: 0.1.1
       helm:
         releaseName: overseer
         skipTests: true
         valuesObject: { ... }
     ```
   - **Git repository:**
     ```yaml
     source:
       repoURL: https://github.com/mtsaas/overseer.git
       targetRevision: main
       path: charts/overseer
       helm:
         releaseName: overseer
         skipTests: true
         valuesObject: { ... }
     ```
2. **Prevent `StatefulSet` `OutOfSync` drift:**
   - Keep `persistence.volumeMode: Filesystem` (explicitly set in `values.yaml`).
   - Add `ignoreDifferences` + `RespectIgnoreDifferences=true` on the Argo CD `Application` for Kubernetes-defaulted `volumeClaimTemplates` fields:
     ```yaml
     ignoreDifferences:
       - group: apps
         kind: StatefulSet
         jqPathExpressions:
           - .spec.volumeClaimTemplates[].apiVersion
           - .spec.volumeClaimTemplates[].kind
           - .spec.volumeClaimTemplates[].status
     syncPolicy:
       syncOptions:
         - CreateNamespace=true
         - ServerSideApply=true
         - RespectIgnoreDifferences=true
     ```
3. **Skip Helm test hook during sync:** Set `helm.skipTests: true` so `templates/tests/test-connection.yaml` is not treated as a live resource during Argo CD syncs.
4. **Deterministic rollouts on config/secret changes:** The `StatefulSet` pod template carries `checksum/config` (and `checksum/secret` when inline secrets are used), and templates avoid non-deterministic functions (`lookup`, `randAlphaNum`, `now`).
5. **Sync-wave ordering for `ExternalSecret`:** Use `extraObjects` (which accepts structured YAML objects inside `valuesObject` or templated YAML strings) with `argocd.argoproj.io/sync-wave: "0"`, and set `statefulSetAnnotations["argocd.argoproj.io/sync-wave"]: "1"` so the secret exists before the pod starts.

---

## 4. Secrets Management

**Production (recommended):** Leave inline secret values empty and set `secrets.existingSecret` to a Kubernetes `Secret` managed by External Secrets Operator, Azure Key Vault CSI, or Sealed Secrets. When `secrets.existingSecret` is set, the chart **does not** render a `Secret` resource.

Expected keys inside the secret (set only what your enabled providers require):

| Secret Key | Required When |
| :--- | :--- |
| `OPENAI_API_KEY` | `config.embedding.provider == "openai"` or `config.decision.provider == "openai"` |
| `VOYAGE_API_KEY` (or `ANTHROPIC_EMBEDDING_API_KEY` / `ANTHROPIC_API_KEY`) | `config.embedding.provider == "anthropic"` |
| `AZURE_STORAGE_ACCOUNT_KEY` | Azure backup auth using static storage account key (not needed with Workload Identity) |
| `AZURE_STORAGE_SAS_KEY` | Azure backup auth using a SAS token |
| `AZURE_CLIENT_ID`, `AZURE_CLIENT_SECRET`, `AZURE_TENANT_ID` | Azure backup auth using a Service Principal |

Alternatively, inject additional secret refs via `extraEnvFrom` or individual env vars via `extraEnv`.

---

## 5. Sizing & SurrealKV Memory Budgets

Embedded SurrealKV automatically scales its memtable and block cache to the pod's cgroup memory limit (`resources.limits.memory`).

- **Recommended baseline:** `requests.memory: 256Mi`, `limits.memory: 1Gi` (handles 20k+ posts comfortably). Increase to `2Gi` for very large corpora or heavy concurrent search.
- **Explicit tuning (optional):** Leave `config.surrealdb.*` empty to rely on cgroup auto-sizing, or explicitly cap SurrealDB/SurrealKV caches:
  ```yaml
  config:
    surrealdb:
      maxMemtableSize: "67108864"      # 64 MiB (bytes)
      blockCacheCapacity: "134217728"  # 128 MiB (bytes)
      hnswCacheSize: "134217728"       # 128 MiB (bytes)
      memoryThreshold: "768MiB"
  ```

---

## 6. Probes, Ingress & NetworkPolicy

- **Probes** (`probes.*`):
  - `startup`: `GET /healthz` (`periodSeconds: 5`, `failureThreshold: 60` = up to 5 minutes for cold PD replay, `restoreOnEmpty`, or one-time `--auto-reindex`).
  - `liveness`: `GET /healthz` (process liveness + backup telemetry JSON).
  - `readiness`: `GET /readyz` (verifies SurrealDB responds to queries).
- **Ingress** (`ingress.*`): Streamable HTTP MCP (`/mcp`) uses long-lived HTTP/SSE streams. Set generous proxy read/send timeouts (e.g. `nginx.ingress.kubernetes.io/proxy-read-timeout: "3600"`).
- **NetworkPolicy** (`networkPolicy.enabled: true`): Allows ingress only to `service.targetPort` (optionally restricted via `networkPolicy.ingressFrom`), and egress only to DNS (`53/UDP+TCP`) and HTTPS (`443/TCP`) plus any `networkPolicy.extraEgress` rules (e.g., private LLM gateway or remote SurrealDB ports).

---

## 7. Built-in Template Guardrails

[`charts/overseer/templates/_helpers.tpl`](../charts/overseer/templates/_helpers.tpl) fails `helm template` / `helm upgrade` immediately on unsafe combinations:

| Condition | Why It Fails |
| :--- | :--- |
| `replicaCount > 1` with `surrealkv://` | Embedded SurrealKV holds an exclusive PVC file lock. |
| `persistence.enabled: false` with `surrealkv://` | Database would be written to ephemeral storage and lost on restart. |
| `podDisruptionBudget.enabled: true` with both `minAvailable` and `maxUnavailable` | Kubernetes rejects PDBs that set both fields. |
| `config.backup.enabled: true` without `accountName` + `container` (unless `endpoint` or `useEmulator` is set) | Prevents silently starting without a valid Azure Blob target. |

---

## 8. Validation Commands

```bash
# Strict lint + schema check
helm lint --strict charts/overseer

# Render manifests with your values file
helm template overseer charts/overseer -f values-prod.yaml

# Post-install cluster verification (checks /healthz and /readyz)
helm test overseer --namespace overseer
```
