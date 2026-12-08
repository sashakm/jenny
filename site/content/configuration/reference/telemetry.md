+++
title = "telemetry"
description = "Logs per sink with their own filters and formats, OTLP export of traces, logs and metrics, and head sampling."
weight = 40
+++

{{ <code path="site/content/configuration/reference.yaml" anchor="telemetry" /> }}

| Key | Type | Default | Feature | |
|---|---|---|---|---|
| `telemetry.service_name` | string | the top-level `service_name` | — | Renames the service in telemetry only (`service.name`). |
| `telemetry.service_version` | string | the top-level `service_version` | — | `service.version`, in telemetry only. |
| `telemetry.logs.stdout.format` | `pretty` \| `compact` \| `json` | `pretty` | — | `pretty`: coloured, with targets, files, lines and span events, for development. `compact`: one line per event. `json`: one object per event, for a log shipper. With `telemetry-otlp`, lines carry the trace id. |
| `telemetry.logs.stdout.level` | string, `RUST_LOG` syntax | `info` | — | The stdout filter, e.g. `info,jenny_server=debug`. `RUST_LOG` replaces it, and `--debug` sets it to `debug`. `debug` and below may log sensitive values. |
| `telemetry.logs.otlp.level` | string, `RUST_LOG` syntax | `info` | `telemetry-otlp` | The filter for log records *and* spans exported over OTLP. jenny's request, relay and delivery spans are `debug`, so a trace links across services only at `debug`. |
| `telemetry.otlp` | map | unset | `telemetry-otlp` | The collector. Unset, nothing is exported over OTLP. Set, traces and logs are exported, and metrics pushed unless `telemetry-prometheus` is on. |
| `telemetry.otlp.endpoint` | string | required | `telemetry-otlp` | The collector's base URL: `http://otel-collector:4317` for gRPC, `:4318` for HTTP (`/v1/traces`, `/v1/logs`, `/v1/metrics` are appended). `https://` over HTTP uses the platform's roots. |
| `telemetry.otlp.protocol` | `grpc` \| `http` | `grpc` | `telemetry-otlp` | `http` is `http/protobuf`, for proxies and agents that pass only HTTP. |
| `telemetry.sampling.ratio` | number, `0.0` to `1.0` | `1.0` | `telemetry-otlp` | The share of new traces recorded. Parent-based: a span with a parent, local or from a `traceparent`, follows its parent's decision. |

A filter that does not parse, an empty one, or a ratio outside `0.0..=1.0` stops the
service, naming the key. Prometheus scraping is not configured here: it is the
[`metrics` endpoint group](@/configuration/reference/server.md#server-endpoints-the-framework-s-endpoint-groups),
with `telemetry-prometheus`. See [observability](@/features/observability.md).
