# Telemetry

`telemetry::init` reads standard `OTEL_*` variables directly inside `telemetry/mod.rs` (via `TelemetryConfig::from_env`, using one `OnceLock<bool>` for `TRACE_EXPORT_ENABLED`) and installs stdout logging (`RUST_LOG`) before application construction. OTLP `http/protobuf` export for traces, metrics and logs is runtime opt-in: it starts only when `OTEL_EXPORTER_OTLP_ENDPOINT` or a signal-specific endpoint is set. Disable signals with `OTEL_{TRACES,METRICS,LOGS}_EXPORTER=none` or everything with `OTEL_SDK_DISABLED=true`. Invalid configuration disables only the affected signal, and exporter availability never gates readiness. Generic endpoints get `/v1/{traces,metrics,logs}` appended; signal-specific endpoints are full URLs. Standard OTEL resource, sampler, header, timeout and interval settings apply; defaults are 60-second cumulative metrics and parent-based always-on sampling. `service.version` defaults to the crate version, `service.instance.id` is a process UUID, and the deployment environment is never inferred.

Application code is vendor-neutral and reads no `DD_*` settings. SDK and lifecycle diagnostics go to stdout only, avoiding recursive export failures. Providers use dedicated threads with blocking HTTP export and are drained off Tokio workers on shutdown (best effort; panics and SIGKILL excluded).

## Logs

OTLP logs carry backend events only and inherit only `trainstatus.source` and `trainstatus.operation` from enclosing spans via `TracingSpanAttributes::allowlist`, even when trace export is disabled.

## Spans

Finite operation spans and duration histograms cover realtime poll/collect/ingest, static imports, alert attempts and live trajectory refreshes. Server span names and `http.route` use matched templates (unmatched routes omit the attribute), unknown methods use `_OTHER`, and only 5xx sets server error status. `SourcePath` in `api/extract.rs` records the validated source on the server span. Inbound trace context is deliberately ignored (root server spans only), and none is injected into provider requests. `integrations::http::fetch` measures send plus body decoding and strips URLs from errors, so paths, queries and credentials never become attributes.

For HTTP router rate-limiting, timeouts and probe exemptions, see [backend API](architecture/backend.md#api).

## Metrics

Initialized once, after the metric exporter succeeds. Live/static gauges read published owners without SQL; alert and trajectory gauges keep tiny post-publication summaries. Ages are computed at collection time, so failed polls cannot renew them. Successful empty publications report zeros; never-published state stays absent (except `trainstatus.live.ready=0`). Domain instruments use only `trainstatus.source` plus the bounded dimensions below; durations and ages are seconds.

| Instrument                                   | Type/unit                  | Dimensions / semantics                                                          |
| -------------------------------------------- | -------------------------- | ------------------------------------------------------------------------------- |
| `trainstatus.operation.duration`             | Histogram `s`              | `operation`, `outcome` (success/error); one finished attempt                    |
| `trainstatus.realtime.changed`               | Counter `{entity}`         | `entity` (trip/stop_time/vehicle_observation/resolved_shape); committed changes |
| `trainstatus.realtime.static_recovery`       | Counter `{recovery}`       | Forced import/retry starts                                                      |
| `trainstatus.live.ready`                     | ObservableGauge `1`        | First committed snapshot, including empty                                       |
| `trainstatus.live.entities`                  | ObservableGauge `{entity}` | `entity` (trip/stop_time/vehicle_observation/located_vehicle/linked_vehicle)    |
| `trainstatus.live.snapshot.age`              | ObservableGauge `s`        | Since live commit                                                               |
| `trainstatus.live.vehicle_observation.age`   | Histogram `s`              | Accepted observation age at each commit, clamped to zero                        |
| `trainstatus.static.entities`                | ObservableGauge `{entity}` | `entity` (route/stop/shape); published revision                                 |
| `trainstatus.alerts.entities`                | ObservableGauge `{alert}`  | Saved membership, not active-now candidates                                     |
| `trainstatus.alerts.snapshot.age`            | ObservableGauge `s`        | Since successful alert save                                                     |
| `trainstatus.trajectory.entities`            | ObservableGauge `{entity}` | `entity` (plan/render_unit); live hot snapshot                                  |
| `trainstatus.trajectory.snapshot.age`        | ObservableGauge `s`        | Since input commit                                                              |
| `trainstatus.trajectory.inputs`              | Counter `{trip}`           | `outcome`; per-trip derivation results                                          |
| `trainstatus.trajectory.continuity.discards` | Counter `{discard}`        | `reason` (stale_prev_state/backward_gap/forward_jump)                           |
| `trainstatus.trajectory.knots.removed`       | Counter `{knot}`           | `reason` (pre_anchor/backtracking)                                              |
| `trainstatus.trajectory.live_anchor.gap`     | Histogram `m`              | Individual available anchor gaps                                                |
| `trainstatus.operations.gc.failures`         | Counter `{failure}`        | Failed post-checkpoint garbage collections                                      |
| `trainstatus.archive.seal.duration`          | Histogram `s`              | `outcome` (success/error); cold day-pack seal attempts                          |
| `trainstatus.archive.sealed_bytes`           | Counter `By`               | Bytes published into newly sealed cold day-packs                                |
| `trainstatus.archive.pruned_partitions`      | Counter `{partition}`      | Verified sealed partitions pruned from hot SSD archive                          |
| `trainstatus.archive.cold_reads`             | Counter `{read}`           | `outcome` (hit/error); cold day-pack historical lookups                         |
| `trainstatus.capture.failures`               | Counter `{failure}`        | `trainstatus.capture.stream`, `trainstatus.capture.stage`                       |
| `trainstatus.capture.dropped`                | Counter `{event}`          | Capture events dropped due to queue/budget limits                               |
| `trainstatus.capture.dropped_bytes`          | Counter `By`               | Capture payload bytes dropped                                                   |
| `trainstatus.capture.status`                 | ObservableGauge `1`        | `trainstatus.capture.mode`, `trainstatus.capture.reason`                        |
| `trainstatus.capture.last_event.age`         | ObservableGauge `s`        | Seconds since last captured event                                               |
| `trainstatus.capture.queue_bytes`            | ObservableGauge `By`       | In-flight/queued capture bytes                                                  |
| `trainstatus.capture.disk_remaining_bytes`   | ObservableGauge `By`       | Remaining capture spool byte budget                                             |
| `trainstatus.capture.seal_backlog`           | ObservableGauge `{seg}`    | Unsealed segments awaiting compression                                          |
| `http.server.request.duration`               | Histogram `s`              | Method, templated route, status, error type; no source dimension                |
| `http.client.request.duration`               | Histogram `s`              | Method, server address/nondefault port, status, error type                      |

No metric includes GTFS IDs, coordinates, timestamps, URLs or error messages. Each replica polls a full source, so use **max per source**, not sum, for membership gauges. Stop times lack scheduled-versus-actual pairs, so telemetry makes no delay or ETA claims.

## Datadog

### Local development

Configure a collector in your local `dev.pod.yml` and run:

1. Run `mise containers:up` (`mise containers:down` first if the pod exists; volumes are kept).
2. From `backend/`, run `mise run dev:telemetry` instead of the ordinary dev task.

The `dev.pod.yml.example` file includes a commented Datadog Agent configuration as an example. If you use it, copy `dev.configmap.yml.example` to the gitignored `dev.configmap.yml` and set `DD_API_KEY` (stored in plaintext; keep it private). Filter Datadog by `service:trainstatus-backend env:development`.

### Production deployments

Run a Datadog Agent (7.48+) on the same host as the backend with OTLP ingestion enabled, or a generic Collector/DDOT for a central endpoint, and point the backend at it:

```sh
# Backend
OTEL_EXPORTER_OTLP_ENDPOINT=http://<agent-address>:4318
OTEL_SERVICE_NAME=trainstatus-backend
OTEL_RESOURCE_ATTRIBUTES=deployment.environment.name=production
OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE=Delta

# Agent only, not backend environment
DD_API_KEY=<secret>
DD_SITE=us5.datadoghq.com
DD_OTLP_CONFIG_RECEIVER_PROTOCOLS_HTTP_ENDPOINT=0.0.0.0:4318
DD_LOGS_ENABLED=true
DD_OTLP_CONFIG_LOGS_ENABLED=true
```

Keep port 4318 private. Do not also tail stdout into Datadog, which duplicates OTLP logs. Host/container metrics belong to Agent integrations. See [Agent OTLP ingestion](https://docs.datadoghq.com/opentelemetry/setup/otlp_ingest_in_the_agent/) and [Delta temporality](https://docs.datadoghq.com/opentelemetry/guide/otlp_delta_temporality/).
