{{/*
Expand the name of the chart.
*/}}
{{- define "overseer.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Create a default fully qualified app name.
Truncated at 63 chars because some Kubernetes name fields are limited to this (by the DNS naming spec).
If release name contains chart name it will be used as a full name.
*/}}
{{- define "overseer.fullname" -}}
{{- if .Values.fullnameOverride }}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- $name := default .Chart.Name .Values.nameOverride }}
{{- if contains $name .Release.Name }}
{{- .Release.Name | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" }}
{{- end }}
{{- end }}
{{- end }}

{{/*
Create chart name and version as used by the chart label.
*/}}
{{- define "overseer.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Common labels
*/}}
{{- define "overseer.labels" -}}
helm.sh/chart: {{ include "overseer.chart" . }}
{{ include "overseer.selectorLabels" . }}
{{- if .Chart.AppVersion }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
{{- end }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- with .Values.commonLabels }}
{{ toYaml . }}
{{- end }}
{{- end }}

{{/*
Immutable selector labels
*/}}
{{- define "overseer.selectorLabels" -}}
app.kubernetes.io/name: {{ include "overseer.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{/*
Create the name of the service account to use
*/}}
{{- define "overseer.serviceAccountName" -}}
{{- if .Values.serviceAccount.create }}
{{- default (include "overseer.fullname" .) .Values.serviceAccount.name }}
{{- else }}
{{- default "default" .Values.serviceAccount.name }}
{{- end }}
{{- end }}

{{/*
Headless service name required by StatefulSet.spec.serviceName
*/}}
{{- define "overseer.headlessServiceName" -}}
{{- printf "%s-headless" (include "overseer.fullname" .) | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Container image reference supporting optional immutable sha256 digest
*/}}
{{- define "overseer.image" -}}
{{- $tag := default .Chart.AppVersion .Values.image.tag -}}
{{- if .Values.image.digest }}
{{- printf "%s@%s" .Values.image.repository .Values.image.digest }}
{{- else }}
{{- printf "%s:%s" .Values.image.repository $tag }}
{{- end }}
{{- end }}

{{/*
Effective SurrealDB storage endpoint
*/}}
{{- define "overseer.storageEndpoint" -}}
{{- if .Values.config.storage.endpoint }}
{{- .Values.config.storage.endpoint }}
{{- else }}
{{- printf "surrealkv://%s/overseer-db" (trimSuffix "/" .Values.persistence.mountPath) }}
{{- end }}
{{- end }}

{{/*
Returns "true" if any inline secret key is populated
*/}}
{{- define "overseer.hasInlineSecrets" -}}
{{- if or .Values.secrets.openaiApiKey .Values.secrets.voyageApiKey .Values.secrets.anthropicEmbeddingApiKey .Values.secrets.anthropicApiKey .Values.secrets.azureStorageAccountKey .Values.secrets.azureStorageSasKey .Values.secrets.azureClientId .Values.secrets.azureClientSecret .Values.secrets.azureTenantId -}}
true
{{- end -}}
{{- end }}

{{/*
Returns "true" when this chart should create a Secret resource
*/}}
{{- define "overseer.createSecret" -}}
{{- if and (not .Values.secrets.existingSecret) (eq (include "overseer.hasInlineSecrets" .) "true") -}}
true
{{- end -}}
{{- end }}

{{/*
Secret name to mount via envFrom (empty when neither existingSecret nor inline secrets are configured)
*/}}
{{- define "overseer.secretName" -}}
{{- if .Values.secrets.existingSecret }}
{{- .Values.secrets.existingSecret }}
{{- else if eq (include "overseer.createSecret" .) "true" }}
{{- include "overseer.fullname" . }}
{{- end }}
{{- end }}

{{/*
Validate mutually incompatible Helm value combinations at template time
*/}}
{{- define "overseer.validateValues" -}}
{{- $endpoint := include "overseer.storageEndpoint" . -}}
{{- if and (gt (int .Values.replicaCount) 1) (hasPrefix "surrealkv://" $endpoint) }}
{{- fail "Invalid configuration: replicaCount > 1 is not supported with embedded surrealkv:// storage (SurrealKV holds an exclusive file lock on its PVC). Point config.storage.endpoint at a remote SurrealDB cluster (ws://...) to run multiple replicas." }}
{{- end }}
{{- if and (not .Values.persistence.enabled) (hasPrefix "surrealkv://" $endpoint) }}
{{- fail "Invalid configuration: persistence.enabled is false while storage endpoint is surrealkv://. Enable persistence to avoid losing the database on pod restart, or set config.storage.endpoint to a remote SurrealDB cluster (ws://...) or mem://." }}
{{- end }}
{{- if and .Values.podDisruptionBudget.enabled .Values.podDisruptionBudget.minAvailable .Values.podDisruptionBudget.maxUnavailable }}
{{- fail "Invalid configuration: set only one of podDisruptionBudget.minAvailable or podDisruptionBudget.maxUnavailable." }}
{{- end }}
{{- if .Values.config.backup.enabled }}
{{- if and (not .Values.config.backup.azure.useEmulator) (not .Values.config.backup.azure.endpoint) (or (not .Values.config.backup.azure.accountName) (not .Values.config.backup.azure.container)) }}
{{- fail "Invalid configuration: config.backup.enabled is true, so config.backup.azure.accountName and config.backup.azure.container must both be set (unless using config.backup.azure.endpoint or useEmulator)." }}
{{- end }}
{{- end }}
{{- end }}
