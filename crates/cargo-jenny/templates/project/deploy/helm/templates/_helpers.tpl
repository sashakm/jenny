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
{{- define "jenny.listenerTlsPath" -}}/etc/tls/server{{- end }}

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
The listeners' certificate's Secret (server.tls, server.management.tls), or nothing
when the service serves plain HTTP.
*/}}
{{- define "jenny.listenerTlsSecret" -}}
{{- $mode := dig "tls" "mode" "none" .Values.AsMap }}
{{- $enabled := dig "tls" "listeners" "enabled" false .Values.AsMap }}
{{- if and $enabled (eq $mode "none") }}
{{- fail "tls.listeners.enabled needs tls.mode certManager or existingSecret" }}
{{- end }}
{{- if and (ne $mode "none") $enabled }}
{{- if eq $mode "certManager" }}
{{- printf "%s-tls" (include "jenny.fullname" .) }}
{{- else if eq $mode "existingSecret" }}
{{- required "tls.listeners.existingSecret: the Secret with tls.crt, tls.key and ca.crt for the listeners" .Values.tls.listeners.existingSecret }}
{{- else }}
{{- fail (printf "tls.mode must be none, existingSecret or certManager, not %q" $mode) }}
{{- end }}
{{- end }}
{{- end }}

{{/*
Whether a listener serves HTTPS: "true" or nothing. Called with (list $ "api") or
(list $ "management"); the management port follows tls.listeners.management.tls.
*/}}
{{- define "jenny.listenerTls" -}}
{{- $ := index . 0 }}
{{- $listener := index . 1 }}
{{- if include "jenny.listenerTlsSecret" $ }}
{{- if or (eq $listener "api") (dig "tls" "listeners" "management" "tls" true $.Values.AsMap) }}true{{ end }}
{{- end }}
{{- end }}

{{/*
A listener's client-certificate setting: none, optional or required. Called with
(list $ "api") or (list $ "management").
*/}}
{{- define "jenny.clientAuth" -}}
{{- $ := index . 0 }}
{{- $listener := index . 1 }}
{{- $auth := dig "tls" "listeners" $listener "clientAuth" "none" $.Values.AsMap }}
{{- if not (has $auth (list "none" "optional" "required")) }}
{{- fail (printf "tls.listeners.%s.clientAuth must be none, optional or required, not %q" $listener $auth) }}
{{- end }}
{{- if include "jenny.listenerTls" (list $ $listener) }}{{ $auth }}{{ else }}none{{ end }}
{{- end }}

{{/*
The volume source of a listener's client CA, as YAML, when tls.listeners.<listener>.clientCa
names a Secret or a ConfigMap and the listener asks for client certificates. Without
one, the CA is the issuer's: the ca.crt of the listeners' own Secret.
*/}}
{{- define "jenny.clientCaVolume" -}}
{{- $ := index . 0 }}
{{- $listener := index . 1 }}
{{- if ne (include "jenny.clientAuth" (list $ $listener)) "none" }}
{{- $ca := dig "tls" "listeners" $listener "clientCa" (dict) $.Values.AsMap }}
{{- $key := default "ca.crt" $ca.key }}
{{- if and $ca.existingSecret $ca.existingConfigMap }}
{{- fail (printf "tls.listeners.%s.clientCa: name an existingSecret or an existingConfigMap, not both" $listener) }}
{{- end }}
{{- if $ca.existingSecret }}
secret:
  secretName: {{ $ca.existingSecret }}
  defaultMode: 0440
  items:
    - key: {{ $key }}
      path: ca.crt
{{- else if $ca.existingConfigMap }}
configMap:
  name: {{ $ca.existingConfigMap }}
  items:
    - key: {{ $key }}
      path: ca.crt
{{- end }}
{{- end }}
{{- end }}

{{/* A listener's server.tls block, as a dict in YAML; nothing without TLS. */}}
{{- define "jenny.listenerTlsConfig" -}}
{{- $ := index . 0 }}
{{- $listener := index . 1 }}
{{- if include "jenny.listenerTls" (list $ $listener) }}
{{- $path := include "jenny.listenerTlsPath" $ }}
{{- $tls := dict "cert" (printf "%s/tls.crt" $path) "key" (printf "%s/tls.key" $path) }}
{{- $auth := include "jenny.clientAuth" (list $ $listener) }}
{{- if ne $auth "none" }}
{{- $_ := set $tls "client_auth" $auth }}
{{- if include "jenny.clientCaVolume" (list $ $listener) }}
{{- $_ := set $tls "client_ca" (printf "/etc/tls/client-ca-%s/ca.crt" $listener) }}
{{- else }}
{{- $_ := set $tls "client_ca" (printf "%s/ca.crt" $path) }}
{{- end }}
{{- end }}
{{- toYaml $tls }}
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
{{- with include "jenny.listenerTlsConfig" (list . "api") }}
{{- $_ := set $server "tls" (fromYaml .) }}
{{- end }}
{{- if .Values.management.enabled }}
{{- $management := dict "address" (printf "[::]:%v" .Values.ports.management) }}
{{- with include "jenny.listenerTlsConfig" (list . "management") }}
{{- $_ := set $management "tls" (fromYaml .) }}
{{- end }}
{{- $_ := set $server "management" $management }}
{{- end }}
{{- with include "jenny.grpcPort" . }}
{{- $grpc := dict "address" (printf "[::]:%v" .) }}
{{- with include "jenny.listenerTlsConfig" (list $ "api") }}
{{- $_ := set $grpc "tls" (fromYaml .) }}
{{- end }}
{{- $_ := set $server "grpc" $grpc }}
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

{{/* gRPC's own port (`grpc.port`), or nothing when it shares the API port. */}}
{{- define "jenny.grpcPort" -}}
{{- with dig "grpc" "port" 0 .Values.AsMap }}{{ . }}{{ end }}
{{- end }}

{{/* The port the framework's endpoints (probes, metrics) are served on. */}}
{{- define "jenny.frameworkPort" -}}
{{- if .Values.management.enabled }}management{{ else }}http{{ end }}
{{- end }}

{{/* That port's listener, and whether it serves HTTPS ("true" or nothing). */}}
{{- define "jenny.frameworkListener" -}}
{{- if .Values.management.enabled }}management{{ else }}api{{ end }}
{{- end }}
{{- define "jenny.frameworkTls" -}}
{{- include "jenny.listenerTls" (list . (include "jenny.frameworkListener" .)) }}
{{- end }}

{{/*
The probes' scheme, HTTPS where the listener serves it. The kubelet presents no client
certificate, so a probed listener that requires one would never be ready.
*/}}
{{- define "jenny.probeScheme" -}}
{{- $listener := include "jenny.frameworkListener" . }}
{{- if eq (include "jenny.clientAuth" (list . $listener)) "required" }}
{{- fail (printf "tls.listeners.%s.clientAuth: required refuses the kubelet's probes, which present no client certificate; use optional" $listener) }}
{{- end }}
{{- if include "jenny.frameworkTls" . }}HTTPS{{ else }}HTTP{{ end }}
{{- end }}
