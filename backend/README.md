# Backend

## Structure

`sources/` decodes providers into owner domain types; `integrations/` wraps provider HTTP transport and GTFS-RT/OBA helpers. `network/` owns imports, restore, schedules, transfers and catalog revisions. `operations/` owns stable run identity, visits, observations, explicit GPS samples, atomic ingestion and shared retained-history materialization. `alerts/` owns notices and current/retained applicability. `trajectory/` owns geometry, interpolation and continuity.

Local SSD storage under `TRAINSTATUS_DATA_DIR` is the durable tier. Live reads use immutable committed source snapshots shared by `Arc`; historical reads load retained records from the filesystem store. Network revisions pair routing inputs with exact catalog JSON/ETags and publish all affected catalogs together. Historical trajectories use retained shape assets and eligible recorded GPS anchors. No realtime generations, prediction versions or encoded API/map artifacts are persisted.

Vehicle observations with the same provider timestamp may update passenger/status metadata and run linkage. Coordinates retain the first accepted fix at that timestamp; only a newer report replaces them. Recorded GPS samples remain first-wins per run and timestamp.

`api/dto/` defines wire representations and borrowed encoders; domain types and private persisted shapes are separate. `app.rs` constructs owners, starts workers and stops them during shutdown. This architecture assumes one ingestion writer per source in one process.

## Config

All runtime application settings are loaded once at startup by `config::AppConfig::from_env()` and prefixed with `TRAINSTATUS_`. Provider credentials are validated eagerly at server startup; offline tooling (`fixtures`, `openapi`), tests, and benchmarks do not require them. Capture settings stay fail-open (invalid capture configuration disables capture rather than preventing startup).

| Environment Variable             | Usage                                                                                     | Required        | Default                 |
| -------------------------------- | ----------------------------------------------------------------------------------------- | --------------- | ----------------------- |
| `TRAINSTATUS_ADDRESS`            | Bind address for the Axum HTTP server listener.                                           | No              | `127.0.0.1:3055`        |
| `TRAINSTATUS_API_PREFIX`         | Base URL prefix for API routes and docs routes (`/v1`, `/docs`, `/openapi.json`, `/map`). | No              | `/api`                  |
| `TRAINSTATUS_DATA_DIR`           | Root directory for durable local storage (operations, network, alerts, and journals).     | No              | `data`                  |
| `TRAINSTATUS_BASEMAP_PMTILES`    | Path to the Planetiler MLT PMTiles archive served at `/api/map/basemap.pmtiles`.          | No              | `/data/basemap.pmtiles` |
| `TRAINSTATUS_MAP_GLYPHS_DIR`     | Path to pre-generated static SDF glyph stacks served at `/api/map/glyphs/`.               | No              | `/assets/glyphs`        |
| `TRAINSTATUS_MTA_OBA_API_KEY`    | API key for MTA Bus Time OBA endpoints used by the MTA bus source.                        | Yes (server)    | None                    |
| `TRAINSTATUS_NJT_USERNAME`       | NJ Transit API username used to authenticate and fetch access tokens.                     | Yes (server)    | None                    |
| `TRAINSTATUS_NJT_PASSWORD`       | NJ Transit API password used to authenticate and fetch access tokens.                     | Yes (server)    | None                    |
| `TRAINSTATUS_ARCHIVE_DIR`        | Optional root directory for immutable cold day-pack archives (`native/<source>/<date>/`). | No              | None (disabled)         |
| `TRAINSTATUS_HOT_RETENTION_DAYS` | Agency-local days on SSD before transfer to cold storage (`>= 1`, archive enabled only).  | No              | `7`                     |
| `TRAINSTATUS_COLD_CACHE_OPEN`    | Maximum number of open cold day-pack `ArchiveStore` handles in the LRU cache (`>= 1`).    | No              | `32`                    |
| `TRAINSTATUS_CAPTURE_MODE`       | Integrated fixture capture mode: `off`, `failures`, or `all`.                             | No              | `off`                   |
| `TRAINSTATUS_CAPTURE_DIR`        | Directory for capture spool output (must be disjoint from `TRAINSTATUS_DATA_DIR`).        | When capture on | None                    |
| `TRAINSTATUS_CAPTURE_MAX_GIB`    | Maximum disk budget for the capture spool in GiB (`> 0`).                                 | No              | `64`                    |

With `TRAINSTATUS_ARCHIVE_DIR` unset, all history stays on SSD. When enabled, hourly maintenance moves inactive partitions to the archive once they reach the retention age. Cold history is immutable and retained indefinitely. Keep the archive directory dedicated to one data root and back up both together. Once a partition has moved, the server requires the archive configuration on restart and refuses to start unless that directory holds each source's newest archived day.

`MTA_API_URL` is a compile-time build variable (`env!("MTA_API_URL")`), not a runtime setting. Standard `OTEL_*` and `RUST_LOG` variables are read directly by `telemetry/mod.rs`.
