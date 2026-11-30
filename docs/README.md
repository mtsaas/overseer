# Overseer Operations & Deployment Docs

This directory contains deployment, configuration, authentication, backup, and schema migration guides for operators and automation agents deploying Overseer.

## Quick Index

| Topic | Guide | Primary Reference Files |
| :--- | :--- | :--- |
| **Helm & Argo CD Deployment** | [`deployment-helm-argocd.md`](deployment-helm-argocd.md) | [`charts/overseer/values.yaml`](../charts/overseer/values.yaml), [`deploy/argocd/application.yaml`](../deploy/argocd/application.yaml) |
| **All Configuration Options** | [`configuration.md`](configuration.md) | [`charts/overseer/values.schema.json`](../charts/overseer/values.schema.json), [`overseer.example.toml`](../overseer.example.toml) |
| **Microsoft Entra ID & RBAC** | [`entra-auth.md`](entra-auth.md) | [`src/auth/entra.rs`](../src/auth/entra.rs), [`src/auth/mod.rs`](../src/auth/mod.rs) |
| **Azure Blob Backups & Migrations** | [`backups-and-migrations.md`](backups-and-migrations.md) | [`src/backup/mod.rs`](../src/backup/mod.rs), [`src/storage/migrations.rs`](../src/storage/migrations.rs) |

## Published Artifacts

Releases are automated by `release-please` on `main`:

- **Multi-arch container image (`linux/amd64`, `linux/arm64`):** `ghcr.io/mtsaas/overseer:<version>`
- **OCI Helm chart:** `oci://ghcr.io/mtsaas/charts/overseer` (version `<version>`)

## Fast Checklist for Production (AKS + Argo CD)

1. **Deploy single replica with persistent storage:** `replicaCount: 1`, `persistence.enabled: true`, SSD-backed `storageClassName` (e.g. `managed-csi-premium`), `persistence.volumeMode: Filesystem`.
2. **Keep secrets out of Git:** Create a Kubernetes `Secret` (via External Secrets Operator, Azure Key Vault CSI, or Sealed Secrets) with `OPENAI_API_KEY` (and/or `VOYAGE_API_KEY`) and reference it with `secrets.existingSecret`.
3. **Configure Microsoft Entra ID:** Set `config.auth.mode: entra`, `config.auth.entra.tenantId`, `config.auth.entra.clientId`, and map `adminRoles`/`adminGroups` + `authoritativeRoles`/`authoritativeGroups`. Set **Assignment required = Yes** on the Enterprise App so only assigned users get `Contributor` access.
4. **Enable idempotent GitOps re-indexing:** Set `config.autoReindexOnMismatch: true` so future embedding model/dimension upgrades require only a single declarative Git commit.
5. **Enable Azure Blob Storage backups:** Bind AKS Workload Identity (`serviceAccount.annotations["azure.workload.identity/client-id"]` + `podLabels["azure.workload.identity/use"] = "true"`), set `config.backup.enabled: true`, `config.backup.restoreOnEmpty: true`, and configure `config.backup.azure.accountName` + `container`.
6. **Configure Ingress timeouts for MCP:** Set `proxy-read-timeout` / `proxy-send-timeout` to `"3600"` for Streamable HTTP MCP / SSE connections.
