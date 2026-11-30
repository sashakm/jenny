{{/*
Helpers shared by the chart's templates. `cargo jenny new` copies every file under
templates/ verbatim; only Chart.yaml and values.yaml are written for the project.
*/}}

{{- define "jenny.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "jenny.fullname" -}}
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

{{- define "jenny.selectorLabels" -}}
app.kubernetes.io/name: {{ include "jenny.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{- define "jenny.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{ include "jenny.selectorLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{- define "jenny.serviceAccountName" -}}
{{- if .Values.serviceAccount.create }}
{{- default (include "jenny.fullname" .) .Values.serviceAccount.name }}
{{- else }}
{{- default "default" .Values.serviceAccount.name }}
{{- end }}
{{- end }}

{{- define "jenny.image" -}}
{{- printf "%s:%s" .Values.image.repository (default .Chart.AppVersion .Values.image.tag) }}
{{- end }}

{{/*
Where the certificates go. Each is a directory mount, never a `subPath`: a `subPath`
does not see a Secret's update, and jenny's file watchers follow the `..data` swap a
directory mount gets (ADR-027).
*/}}
{{- define "jenny.natsTlsPath" -}}/etc/tls/nats{{- end }}
{{- define "jenny.trustPath" -}}/etc/tls/trust{{- end }}

{{/* The NATS client certificate's Secret, or nothing when NATS gets none. */}}
{{- define "jenny.natsTlsSecret" -}}
{{- $mode := dig "tls" "mode" "none" .Values.AsMap }}
{{- if and (ne $mode "none") (dig "tls" "nats" "enabled" false .Values.AsMap) }}
{{- if eq $mode "certManager" }}
{{- printf "%s-nats-tls" (include "jenny.fullname" .) }}
{{- else if eq $mode "existingSecret" }}
{{- required "tls.nats.existingSecret: the Secret with tls.crt, tls.key and ca.crt for NATS" .Values.tls.nats.existingSecret }}
{{- else }}
{{- fail (printf "tls.mode must be none, existingSecret or certManager, not %q" $mode) }}
{{- end }}
{{- end }}
{{- end }}

{{/*
The volume source of the CA bundle Postgres's certificate is checked against, as YAML,
or nothing when the service does not check it. From `tls.trust.existingSecret` or
`tls.trust.existingConfigMap` (key `tls.trust.key`), else the `ca.crt` of the NATS
client certificate's Secret.
*/}}
{{- define "jenny.trustVolume" -}}
{{- $mode := dig "tls" "mode" "none" .Values.AsMap }}
{{- if and (ne $mode "none") (dig "tls" "postgres" "enabled" false .Values.AsMap) }}
{{- $trust := dig "tls" "trust" (dict) .Values.AsMap }}
{{- $key := default "ca.crt" $trust.key }}
{{- if $trust.existingSecret }}
secret:
  secretName: {{ $trust.existingSecret }}
  defaultMode: 0440
  items:
    - key: {{ $key }}
      path: ca.crt
{{- else if $trust.existingConfigMap }}
configMap:
  name: {{ $trust.existingConfigMap }}
  items:
    - key: {{ $key }}
      path: ca.crt
{{- else if (include "jenny.natsTlsSecret" .) }}
secret:
  secretName: {{ include "jenny.natsTlsSecret" . }}
  defaultMode: 0440
  items:
    - key: ca.crt
      path: ca.crt
{{- else }}
{{- fail "tls.postgres: name the CA bundle with tls.trust.existingSecret or tls.trust.existingConfigMap, as there is no NATS certificate whose ca.crt to use" }}
{{- end }}
{{- end }}
{{- end }}

{{/*
The service's configuration: files/config.yaml (the project's config.yaml), then what
the chart's values set, then `config:` from the values, each merged over the one before.
*/}}
{{- define "jenny.config" -}}
{{- $config := .Files.Get "files/config.yaml" | fromYaml }}
{{- $server := dict "address" (printf "[::]:%v" .Values.ports.http) }}
{{- if .Values.management.enabled }}
{{- $_ := set $server "management" (dict "address" (printf "[::]:%v" .Values.ports.management)) }}
{{- end }}
{{- $chart := dict "server" $server }}
{{- $nats := dict }}
{{- with dig "messaging" "nats" "url" "" .Values.AsMap }}
{{- $_ := set $nats "url" . }}
{{- end }}
{{- if include "jenny.natsTlsSecret" . }}
{{- $path := include "jenny.natsTlsPath" . }}
{{- $_ := set $nats "tls" (dict "ca" (printf "%s/ca.crt" $path) "cert" (printf "%s/tls.crt" $path) "key" (printf "%s/tls.key" $path)) }}
{{- end }}
{{- if $nats }}
{{- $_ := set $chart "messaging" (dict "nats" $nats) }}
{{- end }}
{{- with dig "objects" "url" "" .Values.AsMap }}
{{- $_ := set $chart "objects" (dict "url" .) }}
{{- end }}
{{- with dig "telemetry" "otlp" "endpoint" "" .Values.AsMap }}
{{- $_ := set $chart "telemetry" (dict "otlp" (dict "endpoint" .)) }}
{{- end }}
{{- mergeOverwrite $config $chart (deepCopy .Values.config) | toYaml }}
{{- end }}

{{/* The port the framework's endpoints (probes, metrics) are served on. */}}
{{- define "jenny.frameworkPort" -}}
{{- if .Values.management.enabled }}management{{ else }}http{{ end }}
{{- end }}
