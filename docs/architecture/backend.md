# Backend architecture

Rust/Axum, authoritative local-SSD files, immutable live snapshots and bounded Moka caches. Sources: `mta_subway` (Helium), `mta_bus` (GTFS-RT/OBA), `njt_bus` (GTFS-RT).

The [backend image](../../backend/Dockerfile) builds on Hummingbird’s Rust builder and runs the dynamically linked binary on Hummingbird core-runtime as UID/GID 10001. The default data directory is relative to the writable `/app` working directory.

The basemap and glyph workflows publish separate GHCR images with per-build tags. The [demo pod](../../demo.pod.yml) pins their image manifest digests and mounts them read-only at `/data` and `/assets` respectively.

## Data flow

[Storage and recovery](storage.md) · [Configuration](../../backend/README.md#config) · [Capture & benchmarks](../capture-and-benchmarks.md) · [Telemetry](../telemetry.md)

```mermaid
flowchart TD
    S[Static imports] --> N[Network revision]
    N --> C[Catalog API]
    N --> P[Realtime collection]
    P --> W[Operations writer]
    W -->|Sync first| J[Journal and retained state]
    W -->|Then publish| L[Live snapshot]
    L --> R[Service API]
    L --> D[Trajectory worker]
    D --> T[Trajectories API]
    J -->|Historical window| R
    J -->|Historical inputs| T
    A[Alert collection] --> B[Alert store]
    B --> E[Alerts API]
```

Each source commits independently. Passenger service can see a commit before the map worker finishes deriving motion. Static revisions supply the route, stop and shape data used to interpret each poll. Alerts have their own publication cycle.

## Modules (`backend/src/`)

| Module          | Owns                                                                                                                                                                                                                            |
| --------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `app.rs`        | Construction, production HTTP assembly, owner handles, background worker startup/shutdown. `main.rs` handles process lifetime and signals.                                                                                      |
| `network/`      | Static imports, schedules, transfers, restore, atomic revision/catalog publication. A `NetworkRevision` pairs routing inputs with exact catalog bytes and ETag.                                                                 |
| `operations/`   | Source-scoped run keys, run/visit/observation reconciliation, GPS sample writes, committed live membership, passenger indexing, retained-history materialization.                                                               |
| `alerts/`       | Source-typed alert aggregates, transactional replacement, current membership, effective windows for historical reads, local cache.                                                                                              |
| `trajectory/`   | Source builders, geometry, PCHIP, continuity. See [trajectories](trajectories.md).                                                                                                                                              |
| `sources/`      | Per-provider realtime, alerts, and static collection modules dispatched directly by `Source` enum (`collect_realtime`, `collect_alerts`, `collect_static`).                                                                     |
| `recording/`    | Opt-in integrated provider capture (`off`/`failures`/`all`), `v3`/`TFX3` checksummed spool, content-addressed `static/` and `payloads/` blobs, bounded async handoff. See [capture & benchmarks](../capture-and-benchmarks.md). |
| `api/`          | Request validation, handlers, borrowed domain-to-DTO encoding, OpenAPI. `AppState` holds owner read handles and a readiness check.                                                                                              |
| `integrations/` | Provider input transport, GTFS-RT/OBA protocol helpers.                                                                                                                                                                         |
| `telemetry/`    | Optional OTLP lifecycle, finite operation/HTTP spans, bounded instruments, committed-state callbacks and publication summaries. See [telemetry](../telemetry.md).                                                               |
| `protos/`       | GTFS-RT protobuf compiled in `build.rs` into `crate::feed`; provider enums are translated at collection.                                                                                                                        |
| `storage/`      | Exclusive root lock, bounded typed CBOR/zstd codec, packed independently addressable records, checksummed journals and durable filesystem publication.                                                                          |

`network`, `operations`, `alerts` and `trajectory` own their domain, persistence and reads. Typed persisted records/indexes are distinct from HTTP DTOs. Source-specific payload ADTs remain shared where appropriate. No SQL server, embedded database engine, database URL or connection pool participates in the backend.

## API

Transit and health paths below are relative to `/api/v1`. Map assets use `/api/map`. See [router assembly](../../backend/src/app.rs) for prefix configuration.

- `GET /catalog/{source}`: static catalog, weak `ETag`-validated (`W/"<hash>"`, `Vary: Accept-Encoding` on `304`); returns `503` with `Retry-After: 30` until initialized. Uses capability-based flat optional fields (`directions`, `is_shuttle`, `is_boardable`, `direction`, `station_group_id`, `platform_edges`, `stop_sequence` omitting `0`) plus minimal agency-specific `ext` enums (`StopExt::MtaSubway`, `StopRouteExt::MtaSubway`). Stop coordinates are rounded to 7 decimal places and `nearby_stops[].distance_m` to integer meters.
- `GET /service/{source}`: uniform optional `?route_ids=` across all sources (omitted returns every route; unknown IDs are omitted rather than returning `404`). Live reads return weak `ETag` / `304 Not Modified` (`Cache-Control: no-cache`) and encode borrowed wire structs directly outside the lock. Each route carries `partition_dates` and `platform_edges` dictionaries referenced by integer index; calls use CSR `call_offsets` per trip, `base_time`-relative `arrival` deltas, optional `dwell`, and optional `platform_edges`. `ServiceTrip` and `VehicleStatus` are flattened with capability fields (`consist`, `consist_cars`, `deviation`, `headsign`, `assigned`, `status`, and `occupancy: { kind: "count" | "status" }`).
- `GET /alerts/{source}`: returns `AlertsResponse { source, at?, alerts }` with flattened `ApiAlert { id, alert_type?, header?, description?, updated_at, end_time?, entities }` where `header`/`description` are `AlertText { text, html? }`. Pre-encoded live response cache with weak `ETag` / `304 Not Modified` (`Cache-Control: no-cache`); historical queries do not acquire live fill locks.
- `GET /trajectories/{source}` and `GET /shapes/{source}?keys=...`: see [trajectories wire format](trajectories.md#wire-format-and-evaluation).
- `GET /trips/{source}/{run_id}/samples?partition_date=YYYY-MM-DD[&start=&end=]`: chronological telemetry and GPS samples with whole-second response timestamps for one scheduled run in columnar format (`base_time`, `vehicles`/`stops` dictionaries, and optional flat telemetry columns omitted when all null). Hot and archived lookups require a matching run ID and partition date. Responses use `Cache-Control: no-store` because runs can receive samples after midnight or reopen after archival.
- Service, alerts and trajectories accept `?at=<unix_timestamp>` for historical reads, including historical `VehicleStatus` resolved from `[at - 5 min, at]` observation samples. Historical responses older than 6 hours emit `Cache-Control: public, max-age=3600`; newer historical reads emit `no-store`.
- `GET /api/map/basemap.pmtiles` and `GET /api/map/glyphs/{fontstack}/{range}.pbf`: uncompressed static basemap PMTiles (`Range`-capable) and pre-generated SDF font glyphs mounted outside `CompressionLayer`.
- Health probes are `GET /health/live` and `GET /health/ready` (`Cache-Control: no-store` on both `200` and `503`). `main.rs` binds `TcpListener` before constructing the app and marks readiness as shutting down on termination signals.
- `app::http_service` owns the production router: `/health/live` and `/health/ready` sit outside the global `BufferLayer`/`RateLimitLayer` (with a 5 s timeout) so queued traffic cannot trip probes, while all other routes and 404s share the global bucket with a 30 s `TimeoutLayer` (returning `503 Service Unavailable`) and compression inside the router.
- `Application::fatal_error` checks once per second for failures that only a restart can clear: a fenced network or alerts publication, a poisoned operations journal, a panicked operations writer, or any long-running background worker that exited. `main.rs` then logs `trainstatus.fatal`, marks readiness as shutting down, allows HTTP up to five seconds to drain, stops the workers and exits non-zero so the supervisor restarts the process. Blocked operations maintenance, capture faults and finished one-shot capture refreshes do not stop the process.

## Network

- Static imports consume owned datasets and publish source-selected typed sections, factored schedules, and nearby stops, building each new `NetworkRevision` directly from its persisted `NetworkBundle` without re-reading blobs from disk. All source manifests live inline in `network/current.trst` (`NetworkPublication`, validated against `NETWORK_SCHEMA_VERSION`); unchanged sections reuse their existing content-addressed blobs under `network/blobs/`. Catalog JSON/ETags are encoded in memory via an injected `CatalogEncoder` callback rather than persisted on disk. Cross-source nearby refreshes skip rewriting stops/catalogs when a source's `nearby_stops` are unchanged, and do not decode unrelated schedules or geometry.
- If current-publication installation fails (or a `persist_revision` blocking task aborts), every clone fences further imports/restores until reopen. Existing resident revisions and freshness remain unchanged; reopening loads the durable root before another source can publish. Startup always runs unreferenced-blob GC, even when no current publication exists.
- `RealtimeEngine` calls `NetworkController::ensure_updated(source)` before collection. Each realtime adapter pins the revision it used on the collected snapshot. Both the live engine and fixture replay preserve that pin. A `StaticReferenceMissing` error owns the rejected snapshot, allowing one forced import followed by renormalization or rebinding of the same provider batch against the refreshed revision. A `ForceUpdate` arriving during an in-flight non-forced import schedules a follow-up forced import.
- Empty routes/stops are rejected as incomplete imports; empty schedules are allowed. Shape IDs are matched case-sensitively during validation and runtime lookup. Retained route (`color`) and stop (`data`, `geom`) descriptions remain readable after removal from current membership. Nearby candidates use EPSG:6538 coordinates with exact directed 150 m boarding eligibility, skipping stops without valid point geometry.
- Geometry is content-addressed per source under `network/shapes/<source>/`. `NetworkIndex` owns one shared `ShapeAssets` handle per source, avoiding directory locks and reload-on-miss. Shape IDs are BLAKE3 digests of the uncompressed CBOR geometry (`codec::record_digest`), so codec/compression changes do not alter shape identities. Static imports deduplicate encoded shapes, pack new records in immutable blocks and atomically publish a source-local `index.trst` (`ShapeIndexFile`, validated against `SHAPE_ASSETS_SCHEMA_VERSION`) mapping content IDs to block slots before committing catalog bindings. Readers verify the uncompressed CBOR digest on read; startup reclaims unreferenced orphan `.trsb` blocks and fails closed when `index.trst` is missing alongside `.trsb` or legacy `.trst` files. Ordered accepted bindings cannot be rewritten by reusing a provider name. Live and historical binding views and consecutive static refreshes share one per-source byte-weighted decoded `GeometryCache` owned by `NetworkIndex`; retired shapes retain asset references, not coordinate copies. Subway leg IDs preserve station junctions. Runtime imports are the only publication workflow; no separate catalog builder/promotion CLI remains.
- Schedules share immutable `Arc<TripTemplate>` calls across dated occurrences. NJT occurrences expire 48 hours after their import and lookups check expiry against the provider observation time, retaining that expiration across rollover and restart. Patterns and child-stop remaps stay pinned during enrichment.
- GTFS times use local noon minus twelve hours plus elapsed seconds, preserving DST and offsets above 24 hours. Helium origin IDs remain wall-clock codes. Missing-date inference checks schedule eligibility at the provider observation time.

## Operations and reads

See [storage and recovery](storage.md) for the write sequence, file layout, index diagrams, retention rules, replay and backup. The following details cover ingestion and query semantics.

- Deterministic `RunId` is an opaque BLAKE3 digest. Scheduled buses use provider trip ID and explicit/resolved service date; subway uses normalized base train line, origin time and origin code plus resolved date. Mutable vehicle assignment, trip type, destination and current direction do not identify a scheduled occurrence. Missing/ambiguous NJT dates isolate the run. Helium date inference retains a documented finite window.
- Visits use a nonnegative ordered sequence, including repeated stops. Missing bus sequences require one unique scheduled occurrence; conflicting repeated sequences reject a collection.
- [OperationsOwner](../../backend/src/operations/owner.rs) serializes commits through one writer thread per source. Each thread owns a typed `State<S>` selected by `ActiveState`. Hot state and the published archive handle share an `RwLock`. The owner joins its writers before releasing the exclusive storage lock.
- Live reads retain the last accepted `Arc` and perform no filesystem reads. Failure preserves it; successful empty collection clears it. Startup returns `503` until a successful collection. Known routes remain present when empty; unknown requested route IDs are omitted from `routes`. Live `updated_at` is the acceptance time, not refetch time.
- Historical queries use latest-record materialization with hot records shadowing archive versions; see [read a historical window](storage.md#read-a-historical-window) for time-window semantics.
- History admission allows eight running-or-waiting requests, while a separate execution semaphore allows two running requests. Excess requests and requests waiting over five seconds for execution get `503`. Live requests and settled trajectory cache hits bypass both limits. Cancellation while queued releases admission immediately. Once started, an owned task retains both permits through blocking reads, calculation and response encoding, even if the HTTP caller leaves.
- Bus adapters consider all trips reported for the vehicle. The supplied trip ID and service date narrow the candidates. Repeated rows for one run count once. Without a hint the vehicle must have exactly one distinct run. Conflicting or ambiguous reports stay unlinked.
- When several vehicles report one run, ingestion prefers the existing vehicle while it still reports, then the newest trip update, keeping the first on ties. A position must match the selected vehicle and partition date before it can supply live status, trajectory input or a retained sample. GPS-only polls can use a known hot or reopened run. Unlinked observations stay vehicle-only, and service encoding never guesses an assignment.
- Coordinates use microsecond timestamps and are first-wins on equal times; equal-time enrichment/linkage can update and strictly older observations are rejected. Identical polls do not add samples.
- Invalid vehicle point coordinates are dropped with a source-scoped warning while the remaining observation and collection are accepted. Equal-time reports retain the previously accepted geometry.
- Native `Run<S>` aggregates own metadata, ordered visits and `RunGeometry::{Unresolved, Accepted}`. `SourceSpec` selects concrete source payloads (per-source trip, position, and telemetry sample payloads); accepted deltas do not serialize whole runs or API source tags. `Visit` is source-independent (`stop_sequence`, `stop_id`, `arrival`, `departure`, optional `platform_edges`) with no per-visit freshness timestamp, subway stop status, or bus schedule relationship. Collected positions retain `RunRef { id, partition_date }`, including sample-only archive reopening. Run metadata carries the update time.

## Alerts

**Live reads** require membership in the last successful poll and an active window. **Historical reads** ask which alerts apply at `?at=` using the latest accepted text, entities and periods for each occurrence. A correction can change the answer for an earlier time. The store does not keep every version passengers saw.

[GTFS parsing](../../backend/src/alerts/gtfs.rs) keeps the bounds the provider supplied. The [store](../../backend/src/alerts/store.rs) saves those periods in immutable `AlertContent` and writes effective windows to `AlertHead` in both the current manifest and historical pages. Both reads use the same rule, `start <= at < end`, with a missing end meaning the window stays open. The API exposes only the provider's end when all periods have one. It never exposes an inferred start.

| Provider bounds   | Effective window                                              | After a successful poll omits the alert                          |
| ----------------- | ------------------------------------------------------------- | ---------------------------------------------------------------- |
| Start and end     | From the supplied start until the supplied end                | Keep the declared window in history                              |
| Start only        | From the supplied start onward                                | Keep the open window in history                                  |
| End only          | From the first observation of that end until the supplied end | Keep the bounded window in history                               |
| No usable periods | From the first observation until the first successful absence | Close the window. Reappearance opens another, preserving the gap |

For example, an alert first seen at 10:00 with only an 11:00 end disappears from the feed at 10:30. Live reads stop showing it at 10:30. Historical reads include it at 10:45 and exclude it at 09:59 and 11:00.

```mermaid
flowchart LR
    P[Provider periods] --> C[Immutable alert content]
    P --> W[Build effective windows]
    H[Previous head] --> W
    T[Observation time] --> W
    W --> A[Alert head]
    A --> L[Current membership]
    A --> I[Historical pages]
    L --> F{Active at query time?}
    I --> F
    F -->|Yes| R[Return latest content]
    C --> R
```

Each end-only period matches the previous head by its end, so reordering, text edits and restarts preserve its first observation. A changed end starts a new period. A period already expired when first seen matches no time. A failed poll leaves membership and windows untouched. A successful empty poll clears live membership. MTA clone replacements remove the original from that source's history.

[Alert identity](../../backend/src/alerts/types.rs) uses the source, provider ID and optional creation time. MTA supplies a creation time. NJT uses the earliest valid declared start when available. Without one, the source and provider ID alone identify the alert across polls.

Each source owns `alerts/<source>/blocks/` and an atomic `manifest.trst`. The manifest holds `current` and indexes historical pages. Any window without an end puts its head in `open`. Otherwise the earliest effective start selects the UTC month in `months`. Only touched buckets are rewritten. Page descriptors track the earliest start and latest end for query pruning, creation-time bounds for finding past occurrences, and content block IDs for garbage collection. Pages have a 512-entry limit and a 1 MiB encoded budget.

The per-source live cache expires after 30 seconds or at the next effective boundary, whichever comes first. A shared 64 MiB byte-weighted cache holds immutable content. Pinned manifest generations protect readers while startup and poll-time garbage collection reclaim unreferenced blocks. An uncertain manifest replacement fences further writes until reopen.

An owned save task serializes mutations per source through durable and in-memory publication, so caller cancellation cannot abandon an installed manifest. Content preparation (reusing the source's `BlockStore`), page writes, validation, and atomic manifest replacement run in one blocking task off Tokio workers; live and historical queries likewise execute in a single blocking task each. Unchanged alert polls (including poll-time `recorded_at` bumps and NJT `updated_at` bumps without content change) skip disk writes while still refreshing `alerts_published` metrics. Live cache materialization after a write preserves committed `updated_at`/`recorded_at` clocks for unchanged alerts.

## Startup and configuration

See [backend configuration](../../backend/README.md#config) for all environment variables and defaults, and [storage and recovery](storage.md) for on-disk layout, format/schema versioning, atomic publication, recovery and backup.

`LocalApplication::open` takes a clock, `MapAssetsConfig`, and optional `ArchiveConfig`, constructing the owners without provider workers or env lookups. The live `Application` passes its system clock and loaded config to the owners and collection workers. Startup validates provider credentials once; workers supply them through `Inputs::Live` and `Inputs::Record`, and static, realtime and alert collectors take the same `Inputs` value. `Inputs::Replay` carries only captured responses and bypasses request construction and NJT authentication. The NJT download helper handles token caching and a single retry after a 401 or 403. Readiness checks local storage availability and owner health flags (fenced publications, poisoned journals, panicked writers, blocked maintenance), never capture status or provider freshness.
