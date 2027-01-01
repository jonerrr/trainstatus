# Backend

[Backend architecture](../docs/architecture/backend.md) · [Storage and recovery](../docs/architecture/storage.md) · [Testing](TESTING.md) · [Capture & benchmarks](../docs/capture-and-benchmarks.md) · [Telemetry](../docs/telemetry.md)

## Config

All runtime application settings are loaded once at startup by `config::AppConfig::from_env()` and prefixed with `TRAINSTATUS_`. Provider credentials are validated eagerly at server startup; offline tooling (`fixtures`, `openapi`), tests, and benchmarks do not require them. `backend/src/bin/openapi.rs` reads only `TRAINSTATUS_API_PREFIX` (`config::api_prefix_from_env`) so schema export needs no credentials. Capture settings stay fail-open (invalid capture configuration disables capture rather than preventing startup).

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
| `TRAINSTATUS_CAPTURE_DIR`        | Directory for capture spool output (must be separate from the data and archive roots).    | When capture on | None                    |
| `TRAINSTATUS_CAPTURE_MAX_GIB`    | Maximum disk budget for the capture spool in GiB (`> 0`).                                 | No              | `64`                    |

Setting `TRAINSTATUS_HOT_RETENTION_DAYS` or `TRAINSTATUS_COLD_CACHE_OPEN` without `TRAINSTATUS_ARCHIVE_DIR` fails startup so retention settings cannot silently do nothing. With `TRAINSTATUS_ARCHIVE_DIR` unset, all history stays on SSD. When enabled, hourly maintenance moves inactive partitions to the archive once they reach the retention age. Cold history is immutable and retained indefinitely. Start with an empty, dedicated archive directory. The server pairs it with one data root and rejects unpaired history. Back up both together as described in [backup and recovery](../docs/architecture/storage.md#restart-and-failure-boundaries). Once a partition has moved, the server requires the archive configuration on restart and refuses to start unless that directory holds each source's newest archived day.

`MTA_API_URL` is a compile-time build variable (`env!("MTA_API_URL")`), not a runtime setting. Standard `OTEL_*` and `RUST_LOG` variables are read directly by `telemetry/mod.rs`; see [telemetry](../docs/telemetry.md).
