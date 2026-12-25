# Backend architecture

Rust/Axum, authoritative local-SSD files, immutable live snapshots and bounded Moka caches. Sources: `mta_subway` (Helium), `mta_bus` (GTFS-RT/OBA), `njt_bus` (GTFS-RT).

## Data flow

Feeds → `sources::collect_realtime` → `CollectedSnapshot` (pinned `NetworkRevision`) → validated accepted changes → durable operations journal → `Arc<SourceSnapshot>` → shared `LiveSnapshots` watch channels → `Operations` / `TrajectoryDeriver` → Axum API.

## Modules (`backend/src/`)

| Module          | Owns                                                                                                                                                                  |
| --------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `app.rs`        | Construction, production HTTP assembly, owner handles, background worker startup/shutdown. `main.rs` handles process lifetime and signals.                            |
| `network/`      | Static imports, schedules, transfers, restore, atomic revision/catalog publication. A `NetworkRevision` pairs routing inputs with exact catalog bytes and ETag.       |
| `operations/`   | Source-scoped run keys, run/visit/observation reconciliation, GPS sample writes, committed live membership, passenger indexing, retained-history materialization.     |
| `alerts/`       | Source-typed alert aggregates, transactional replacement, current membership, declared-period historical reads, local cache.                                          |
| `trajectory/`   | Source builders, geometry, PCHIP, continuity. See [trajectories](trajectories.md).                                                                                    |
| `sources/`      | Per-provider realtime, alerts, and static collection modules dispatched directly by `Source` enum (`collect_realtime`, `collect_alerts`, `collect_static`).           |
| `recording/`    | Opt-in integrated provider capture (`off`/`failures`/`all`), `v3`/`TFX3` checksummed spool, content-addressed `static/` and `payloads/` blobs, bounded async handoff. |
| `api/`          | Request validation, handlers, borrowed domain-to-DTO encoding, OpenAPI. `AppState` holds owner read handles and a readiness check.                                    |
| `integrations/` | Provider input transport, GTFS-RT/OBA protocol helpers.                                                                                                               |
| `telemetry/`    | Optional OTLP lifecycle, finite operation/HTTP spans, bounded instruments, committed-state callbacks and publication summaries.                                       |
| `protos/`       | GTFS-RT protobuf compiled in `build.rs` into `crate::feed`; provider enums are translated at collection.                                                              |
| `storage/`      | Exclusive root lock, bounded typed CBOR/zstd codec, packed independently addressable records, checksummed journals and durable filesystem publication.                |

`network`, `operations`, `alerts` and `trajectory` own their domain, persistence and reads. Typed persisted records/indexes are distinct from HTTP DTOs. Source-specific payload ADTs remain shared where appropriate. No SQL server, embedded database engine, database URL or connection pool participates in the backend.

## API (`/api/v1/`)

- `GET /catalog/{source}`: static catalog, `ETag`-validated; returns `503` with `Retry-After: 30` until initialized. Stop coordinates are rounded to 7 decimal places.
- `GET /service/{source}`: uniform optional `?route_ids=` across all sources (omitted returns every route; unknown IDs are omitted rather than returning `404`). Live reads return `ETag` / `304 Not Modified` (`Cache-Control: no-cache`) and assemble `ServiceSnapshot` outside the lock. Calls use CSR `call_offsets` per trip, `base_time`-relative `arrival` deltas, optional `dwell`, optional frozen-visit `last_seen_at`, subway `stop_status` / `platform_edges`, and optional bus `schedule_relationship`. Each `ServiceTrip` includes `partition_date`.
- `GET /alerts/{source}`: pre-encoded live response cache with `ETag` / `304 Not Modified` (`Cache-Control: no-cache`); historical queries do not acquire live fill locks.
- `GET /trajectories/{source}` (ETag-validated on live reads), `GET /shapes/{source}?keys=...` (immutable shape geometry).
- `GET /trips/{source}/{run_id}/samples?partition_date=YYYY-MM-DD[&start=&end=]`: full-resolution chronological telemetry and GPS samples for one scheduled run. Hot and archived lookups require a matching run ID and partition date. Responses use `Cache-Control: no-store` because runs can receive samples after midnight or reopen after archival.
- Realtime endpoints accept `?at=<unix_timestamp>` for historical reads, including historical `VehicleStatus` resolved from `[at - 5 min, at]` observation samples. Historical responses older than 6 hours emit `Cache-Control: public, max-age=3600`; newer historical reads emit `no-store`.
- `GET /api/map/basemap.pmtiles` and `GET /api/map/glyphs/{fontstack}/{range}.pbf`: uncompressed static basemap PMTiles (`Range`-capable) and pre-generated SDF font glyphs mounted outside `CompressionLayer`.
- Health probes are `GET /health/live` and `GET /health/ready`.

## Network

- Static imports consume owned datasets and publish source-selected typed sections, factored schedules, nearby stops and exact catalog bytes/ETags, building each new `NetworkRevision` directly from its persisted `NetworkBundle` without re-reading blobs from disk. One atomic all-source root selects durable files; unchanged sections are reused. Cross-source nearby refreshes do not decode unrelated schedules or geometry.
- If current-root installation fails, every clone fences further imports/restores until reopen. Existing resident revisions and freshness remain unchanged; reopening loads the durable root before another source can publish.
- `RealtimeEngine` calls `NetworkController::ensure_updated(source)` before collection. A typed missing-static-reference error returns ownership of the `CollectedSnapshot` (zero-clone recovery) and permits one forced import and one renormalization/retry of the same provider batch.
- Empty routes/stops are rejected as incomplete imports; empty schedules are allowed. Retained route/stop descriptions remain readable after removal from current membership. Nearby candidates use EPSG:6538 coordinates with exact directed 150 m boarding eligibility.
- Geometry is content-addressed per source (`ShapeAssets::put` skips re-reading/fsyncing already-present immutable files; `get_weighted` always validates identity). Ordered accepted bindings cannot be rewritten by reusing a provider name. Live and historical binding views and consecutive static refreshes share one per-source byte-weighted decoded `GeometryCache` owned by `NetworkIndex`; retired shapes retain asset references, not coordinate copies. Subway leg IDs preserve station junctions. Runtime imports are the only publication workflow; no separate catalog builder/promotion CLI remains.
- Schedules share immutable `Arc<TripTemplate>` calls across dated occurrences. NJT occurrences expire 48 hours after their import according to the application clock, including during replay, and retain that expiration across rollover and restart. Patterns and child-stop remaps stay pinned during enrichment.
- GTFS times use local noon minus twelve hours plus elapsed seconds, preserving DST and offsets above 24 hours. Helium origin IDs remain wall-clock codes. Missing-date inference checks schedule eligibility at the provider observation time.

## Operations and reads

- Deterministic `RunId` is an opaque BLAKE3 digest. Scheduled buses use provider trip ID and explicit/resolved service date; subway uses normalized base train line, origin time and origin code plus resolved date. Mutable vehicle assignment, trip type, destination and current direction do not identify a scheduled occurrence. Missing/ambiguous NJT dates isolate the run. Helium date inference retains a documented finite window.
- Visits use a nonnegative ordered sequence, including repeated stops. Missing bus sequences require one unique scheduled occurrence; conflicting repeated sequences reject a collection.
- Omission removes live membership, not retained calls. Each source owns a dedicated writer thread (`ops-writer-<source>`) that serializes durable journal append, hot-state mutation, maintenance, and `LiveSnapshots` publication in strict commit order; `OperationsIngestor::ingest` dispatches synchronously onto the writer thread so caller cancellation cannot abort an accepted commit. Hot state and the latest `ArchiveStore` handle live under `Arc<RwLock<HotReadState>>`, write-locked only for sub-millisecond in-memory swaps (`apply_prepared`, `drop_run`, `apply_checkpoint_swap`) and never held across `shadow_runs_with_refs`, WAL fsync, archive writes, checkpoint file I/O, or GC. `OperationsOwner` joins all writer threads before dropping `Storage` and releasing the exclusive root lock.
- Live reads retain the last accepted `Arc` and perform no filesystem reads. Failure preserves it; successful empty collection clears it. Startup returns `503` until a successful collection. Known routes remain present when empty; unknown requested route IDs are omitted from `routes`. Live `updated_at` is the acceptance time, not refetch time.
- `at` selects latest authoritative runs with any arrival/departure in inclusive `[at, at + 4h]`, returning all retained visits and the latest retained observation sample in `[at - 5 min, at]` as historical `VehicleStatus`. Hot records shadow archive versions before predicates. This is latest-record materialization, not prediction replay.
- History admission allows eight running-or-waiting requests, while a separate execution semaphore allows two running requests. Further admission returns `503`; live traffic bypasses both. Cancellation while queued releases admission immediately. Once started, an owned task retains both permits through blocking reads, calculation and response encoding, even if the HTTP caller leaves.
- Coordinates use microsecond timestamps and are first-wins on equal times; equal-time enrichment/linkage can update and strictly older observations are rejected. Anchors select the newest located sample in inclusive `[at - 5 min, at]`. Identical polls do not add samples.
- Invalid vehicle point coordinates are dropped with a source-scoped warning while the remaining observation and collection are accepted. Equal-time reports retain the previously accepted geometry.
- Native `Run<S>` aggregates own metadata, ordered visits and `RunGeometry::{Unresolved, Accepted}`. `SourceSpec` selects concrete source payloads (`BusStopTimeData` with `StopScheduleRelationship` for buses, `MtaSubwayStopTimeData` with `SubwayStopStatus` and `platform_edges` for subway, and per-source telemetry sample payloads); accepted deltas do not serialize whole runs or API source tags. `Visit<S>` tracks per-visit freshness via omission-freeze: present visits inherit `run.metadata.updated_at` with zero rewrite amplification when unchanged, while omitted visits freeze `last_seen_at` at the prior poll's `updated_at` via a `FrozenVisit` delta until they reappear. Collected positions retain `RunRef { id, partition_date }`, including sample-only archive reopening. The duplicate last-seen map and persisted telemetry counts are gone.
- Linked vehicle telemetry and GPS samples (`operations/samples.rs`) use up to 256 samples per immutable columnar page, a bounded tail inside `State<S>` and a copy-on-write 64-way interval-index tree (`SampleRoot`). Columnar pages store scaled delta timestamps, delta+ZigZag+varint fixed-point `i32` (`1e-7` degree) coordinates, XOR byte-transposed `f32` bearing planes, and dictionary+RLE columns for `vehicle_id`, `stop_id` and source-specific telemetry (`passengers`/`capacity`/crowding, `deviation`, `occupancy_status`, `status`, `phase`, `assigned`). Anchor queries decode only timestamp and coordinate columns, skipping telemetry columns and `point: None` samples. Reopen loads sealed `SampleRoot` descriptors, not all samples. Prepared seals retain the bounded remainder so an uncertain checkpoint cannot lose later tail points during replay.
- Validating a sealed sample root reads its immediate index node and verifies its summary; descendant nodes and sample pages remain lazy. Domain status values serialize as strings, while native persisted visit and sample payloads use explicit compact codecs.
- Checkpoints reuse unchanged passenger blocks and publish their watermark/archive sequence and sealed `SampleRoot` descriptors before WAL reset. Cold archival batches at checkpoint cadence right before checkpoint publication and WAL reset. Cold runs use one head-tree root per service-date partition, with bounded 64-way nodes; updates copy touched paths only. Passenger-only reads skip description/sample payloads, and route predicates precede passenger decoding.
- Current and reader-pinned archive/sample roots protect shared blocks. Reclaim only after checkpoint publication and WAL reset; reconcile uncertain archive roots first. A missing checkpoint after reset or an archive older than its checkpoint fails closed. Historical I/O runs outside the source writer lock. Failed maintenance retries before admission; invalid trajectories never remove passenger calls.
- Sample thinning and age-based history deletion are not part of this cutover.

## Alerts

A successful collection durably replaces current membership and each alert's translations, periods and affected entities. Immutable versioned content blocks, bucketed head pages, a head index, and an atomic `manifest.cbor.zst` retain history with no alerts WAL. Empty polls clear current membership, not history; failures preserve the prior publication. Open-ended declared periods remain open after omission. GTFS alerts without `active_period` instead use persisted observed-presence windows: first observation opens one, successful absence closes it, failed collection does not, and reappearance opens a new window ([specification](https://gtfs.org/documentation/realtime/reference/#message-alert)). The API omits undeclared start/end bounds and sorts affected entities by `sort_order`. MTA clone replacements tombstone originals source-locally. `AlertCollection` structurally ties source and payload; deterministic `AlertId` uses source, original ID and creation time.

Immutable alert content is separate from observation/update clocks; unchanged content reuses its packed record while freshness advances. Original-ID hash buckets select time-ordered pages bounded to 128 entries and a 1 MiB encoded budget, with separate open/closed intervals. Freshness updates locate existing heads through current references and rewrite only affected pages, preserving untouched page descriptors. A 3-slot live TTL cache (30s) serves live reads while a single byte-weighted `record_cache` (using O(1) in-memory weight estimation) caches immutable alert content. Pinned generations protect GC; startup `gc_unreferenced` removes orphan blocks, pages, and indexes left by interrupted publications. An uncertain manifest replacement fences further writes until reopen.

An owned save task serializes mutations through durable and in-memory publication, so caller cancellation cannot abandon an installed manifest. Content preparation (reusing the owner's `BlockStore`), page/index writes, validation, and atomic manifest replacement run in one blocking task off Tokio workers; live and historical queries likewise execute in a single blocking task each. Unchanged alert polls (including poll-time `recorded_at` bumps and NJT `updated_at` bumps without content change) skip disk writes while still refreshing `alerts_published` metrics.

## Development checks

From the repository root, run `mise run check`, `mise run test`, and `mise run smoke`. From `backend/`, run `mise run bench` or `mise run bench --root <spool>`. See [backend/TESTING.md](../../backend/TESTING.md) for testing and fixture commands.

Like the server, the fixture CLI uses jemalloc on non-MSVC targets to limit memory retention after allocation bursts such as static schedule expansion.

The integrated runtime recorder (`recording/`) writes `v3`/`TFX3` checksummed segment frames on a dedicated writer thread with bounded event and byte budgets. Separate static and realtime budgets charge response bytes on arrival and hold that charge through queueing and retries. Content-addressed `static/` and `payloads/` blobs stream CBOR through BLAKE3 and zstd in a single pass with no inner `TFX3` frame header (the BLAKE3 filename is the integrity check). Static blob compression runs off `writer_loop` on a dedicated `capture-static` thread; while a source has an in-flight static job, only that source's subsequent attempts are held in order while the other sources keep writing freely. `active.cbor` batches `sync_data()` (~5 s interval) with immediate barrier syncs on session start/end, static activation, rotation, and shutdown. A background worker seals segments at UTC hours or size limits. Shutdown drains pending static jobs, closes the writer queue, and waits up to five seconds for it to finish. Capture runs inside the backend process. `fixtures` provides offline tooling for `inspect-recording`, `failures`, `extract`, `replay` (including `--retry-failures`, `--paced`, `--speed`, `--serve`), `export-day`, `restore-days`, and `list`.

All sources share response capture, staging and revision activation. Each successful static publication carries a durable `revision_id` and `imported_at` in `NetworkManifest`/`NetworkRevision` (preserved across `with_stops()`), registered with the capture writer before `NetworkIndex::publish_publication` exposes it. A capture writer fault closes the queue and releases pending startup binding checks so the backend can finish starting. NJT static recording checks GTFS metadata (including presence of the stop-times file) and processes ArcGIS pages one at a time, tagging malformed GTFS zips and non-200 OBA responses structurally as `Decode`. A failed refresh leaves the previous revision active. NJT downloads retry one HTTP 401/403 with a refreshed token only when live (`!inputs.is_replay()`); capture retains both attempts and replay resolves the last attempt for a logical input.

A checksummed sidecar per immutable segment indexes complete realtime polls from `all` sessions, capture gaps, static activations and dependencies, failures, and record bounds. Missing or unreadable indexes are reconstructed from raw frames. Inspection bypasses caches; daily export verifies selected segments (plus `static/` and `payloads/` blobs) and restore regenerates indexes. Strict benchmark windows intersect source coverage and split spans at capture gaps, session boundaries and intervals over two minutes. Normal replay retains outages.

The queue assigns strictly increasing capture times per source, including across restarts. Pending loss is written as a coverage break before the next accepted poll or at shutdown. Replay streams each source in capture order and merges sources by capture time. Poll completion and provider observation times remain available separately. It applies static activations in order and supplies each realtime poll with its pinned revision. NJT schedule expansion uses the original expansion clock, and retained schedule expiry uses the original import time. The decoder returns provider snapshots, alert collections, or (only under `--retry-failures`) isolated static candidates, not accepted storage deltas: reconciliation still belongs to operations.

`fixtures/replay.rs` advances the recorded clock, applies those inputs to local owners, and reports results (plus `retry_outcomes` when `--retry-failures` is set). Failed static candidates and mismatched-revision realtime retries run in isolated scratch stores (cached per `(source, revision_id)`) so they never mutate the main replay `NetworkIndex` or NJT schedules. `fixtures extract` writes a minimal self-contained `v3` spool (plus `case.json`) that can be passed directly to `fixtures replay`. Under `--serve <addr>` or `derive_trajectories`, replay drives trajectory derivation without starting production pollers. `fixtures/window.rs` selects a duration from shared coverage or pins the start for both tests and external recording workloads (`recording` and `history`, sharing one parameterized workload). The `retention` benchmark advances a controlled clock across Eastern midnight and NJT's 48-hour schedule expiry to verify archival, expiry, and reopen.

## Local storage

`TRAINSTATUS_DATA_DIR` selects the authoritative root (default `data`). `Storage::open` holds an exclusive writer lock for the shared handle lifetime. After acquiring that lock and before owner recovery, startup removes abandoned publisher temporary files with recognized targets and numeric PID/sequence suffixes from the three owner trees, syncing affected directories. It does not follow symlinks or delete unrelated `.part` files. Catalog chunks, retained identities, shape assets, operations, alerts, checkpoints and journals live under that root. Readiness checks local storage availability and owner health flags (fenced publications, poisoned journals, blocked maintenance), never capture status or provider freshness.

The native codec/block epoch is 4; journal version is 6 (frames store zstd-compressed CBOR payloads). Typed CBOR/zstd records have declared-size bounds and checksums; packed directories permit selected-record positional reads. Atomic publication uses unique temporary names and syncs content and containing directories. Established corruption fails closed; only incomplete unsealed WAL tails are truncated. Old experimental formats are rejected, not silently migrated or wiped.

`LocalApplication::open` takes a clock and constructs the owners without provider workers. The live application passes its system clock to the owners and collection workers.

For a consistent simple backup, stop the writer and copy the complete root to an independent device/host. Restore into another stopped root and validate before serving. Checksums do not reconstruct lost bytes. Unknown epochs require offline conversion of a copy, not fallback readers. See the [storage plan](../../Train%20Status%20storage%20architecture%20v2.md) for the format/recovery contract and research limitations.

## Optional telemetry

`telemetry::init` installs stdout logging (`RUST_LOG`) before application construction. OTLP `http/protobuf` export for traces, metrics and logs is runtime opt-in: it starts only when `OTEL_EXPORTER_OTLP_ENDPOINT` or a signal-specific endpoint is set. Disable signals with `OTEL_{TRACES,METRICS,LOGS}_EXPORTER=none` or everything with `OTEL_SDK_DISABLED=true`. Invalid configuration disables only the affected signal, and exporter availability never gates readiness. Generic endpoints get `/v1/{traces,metrics,logs}` appended; signal-specific endpoints are full URLs. Standard OTEL resource, sampler, header, timeout and interval settings apply; defaults are 60-second cumulative metrics and parent-based always-on sampling. `service.version` defaults to the crate version, `service.instance.id` is a process UUID, and the deployment environment is never inferred.

Application code is vendor-neutral and reads no `DD_*` settings. SDK and lifecycle diagnostics go to stdout only, avoiding recursive export failures. Providers use dedicated threads with blocking HTTP export and are drained off Tokio workers on shutdown (best effort; panics and SIGKILL excluded).

**Logs.** OTLP logs carry backend events only and inherit only `trainstatus.source` and `trainstatus.operation` from enclosing spans via `TracingSpanAttributes::allowlist`, even when trace export is disabled.

**Spans.** Finite operation spans and duration histograms cover realtime poll/collect/ingest, static imports, alert attempts and live trajectory refreshes. `app::http_service` owns the production router; observability wraps compression, error handling, buffering and rate limiting, and path normalization wraps routing. Server span names and `http.route` use matched templates (unmatched routes omit the attribute), unknown methods use `_OTHER`, and only 5xx sets server error status. `SourcePath` in `api/extract.rs` records the validated source on the server span. Incoming traces extract W3C trace context only; none is injected into provider requests. `integrations::http::fetch` measures send plus body decoding and strips URLs from errors, so paths, queries and credentials never become attributes.

**Metrics.** Initialized once, after the metric exporter succeeds. Live/static gauges read published owners without SQL; alert and trajectory gauges keep tiny post-publication summaries. Ages are computed at collection time, so failed polls cannot renew them. Successful empty publications report zeros; never-published state stays absent (except `trainstatus.live.ready=0`). Domain instruments use only `trainstatus.source` plus the bounded dimensions below; durations and ages are seconds.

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
| `http.server.request.duration`               | Histogram `s`              | Method, templated route, status, error type; no source dimension                |
| `http.client.request.duration`               | Histogram `s`              | Method, server address/nondefault port, status, error type                      |

No metric includes GTFS IDs, coordinates, timestamps, URLs or error messages. Each replica polls a full source, so use **max per source**, not sum, for membership gauges. Stop times lack scheduled-versus-actual pairs, so telemetry makes no delay or ETA claims.

### Datadog

Local setup is in the [README](../../README.md#optional-telemetry). For other deployments, run a Datadog Agent (7.48+) on the same host as the backend with OTLP ingestion enabled, or a generic Collector/DDOT for a central endpoint, and point the backend at it:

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
