# Overseer Helm Chart

Production Helm chart for **Overseer** — a single-binary Kubernetes `StatefulSet` backed by embedded SurrealDB (SurrealKV) on a Persistent Disk, with Microsoft Entra ID auth and optional periodic Azure Blob Storage backups.

## Install

```bash
helm upgrade --install overseer oci://ghcr.io/mtsaas/charts/overseer \
  --namespace overseer --create-namespace \
  -f values-prod.yaml
```

## Key Production Defaults & Constraints

- **Embedded SurrealKV requires `replicaCount: 1` and `persistence.enabled: true`** (enforced at template time). For multi-replica deployments, point `config.storage.endpoint` at a remote SurrealDB cluster (`ws://...`) and set `persistence.enabled: false`.
- **Secrets:** Set `secrets.existingSecret` to a pre-existing Kubernetes `Secret` containing `OPENAI_API_KEY` (and/or `VOYAGE_API_KEY`). When set, this chart does not create a `Secret` resource.
- **GitOps / Argo CD:** Enable `config.autoReindexOnMismatch: true` for single-commit embedding model/dimension upgrades, keep `persistence.volumeMode: Filesystem`, and use `helm.skipTests: true` with `ignoreDifferences` on `StatefulSet` `volumeClaimTemplates`.
- **Azure Blob Storage Backups:** Set `config.backup.enabled: true`, `config.backup.restoreOnEmpty: true`, `config.backup.azure.accountName`, and `config.backup.azure.container`. Prefer AKS Workload Identity via `serviceAccount.annotations["azure.workload.identity/client-id"]` and `podLabels["azure.workload.identity/use"] = "true"`.
- **Ingress for MCP:** Set proxy read/send timeouts to `"3600"` for Streamable HTTP MCP / SSE streams.

## Full Documentation

See the repository [`docs/`](https://github.com/mtsaas/overseer/tree/main/docs) directory for complete guides:

- [Helm & Argo CD Deployment Guide](https://github.com/mtsaas/overseer/blob/main/docs/deployment-helm-argocd.md)
- [Configuration Reference](https://github.com/mtsaas/overseer/blob/main/docs/configuration.md)
- [Microsoft Entra ID & RBAC](https://github.com/mtsaas/overseer/blob/main/docs/entra-auth.md)
- [Azure Blob Backups & Schema Migrations](https://github.com/mtsaas/overseer/blob/main/docs/backups-and-migrations.md)
- [Reference Argo CD Application Manifest](https://github.com/mtsaas/overseer/blob/main/deploy/argocd/application.yaml)
