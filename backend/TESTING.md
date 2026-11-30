# Backend testing

Run commands from `backend/`.

| Task                                        | Purpose                                                                              |
| ------------------------------------------- | ------------------------------------------------------------------------------------ |
| `mise run test:unit`                        | Private unit and public behavior tests; no running services or tile extract required |
| `mise run test`                             | Full suite including integration tests and doctests                                  |
| `mise run test:integration`                 | Filesystem-backed persistence, ingestion, and engine tests                           |
| `mise run test:services integration <name>` | Focused integration filter                                                           |
| `mise run test:performance`                 | Opt-in ingestion and static import/restart benchmarks; use an idle machine           |
| `mise run smoke:storage`                    | End-to-end storage smoke (HTTP, all sources, restart recovery); see root task        |

`smoke:storage` selects the ignored `storage_cutover` integration test in `tests/storage_smoke.rs`. It allocates an isolated temporary root, invokes the same test executable for bootstrap/recovery/HTTP phases, kills the writer after durable acknowledgement, exercises the production TCP router, then cleans the root. Private child-phase environment variables are an internal test protocol, not a CLI. There are no `build-catalog` or `storage-smoke` binaries. Do not rebuild the selected test executable while its supervisor is spawning children.

Bus smoke replay includes both TripUpdates and VehiclePositions; MTA also includes OBA enrichment. Recovery compares independently selected unambiguous captured GPS reports with stored anchors and rejects a report queried immediately before its observation time. It does not substitute polling time for provider evidence.

For a focused service-free test, use `mise run test:unit <name>`. Native Valhalla build dependencies still apply; see `mise.toml`. Normal tests use committed fixtures and make no network requests to transit providers. The test tasks set `MTA_API_URL=https://mta.invalid` because Rust embeds it at compile time; tests need no fnox or provider credentials. The pre-commit Clippy step uses the same placeholder. For direct Cargo commands, supply `MTA_API_URL` explicitly (a placeholder URL suffices for tests). Integration and smoke tests use isolated directories under the filesystem store only.

## Placement and ownership

Private tests live in an owning module's `tests/` directory and are registered with `#[cfg(test)]` in that module. This preserves access to private functions without test bodies in production files. Realtime engine persistence coverage additionally requires `integration-tests`; service-free derivation tests do not.

Cargo has four explicit public test targets:

- `tests/behavior/`: source normalization, static validation, live trajectory derivation, and service-free HTTP behavior.
- `tests/integration/`: ingestion, historical stores, static import lifecycle/persistence, source scenarios and HTTP/geometry output.
- `tests/performance/`: opt-in benchmarks, never part of the ordinary suite.
- `tests/storage_smoke.rs`: the opt-in all-source crash/TCP smoke; private helpers live in `tests/support/storage_smoke.rs`.

For captured NJT schedule import/restart memory, run `mise run test:services performance njt_static_import_and_restart_memory` on an idle machine. This reports expanded trip count, import/restart timing, RSS during overlapping pinned revisions and peak RSS with jemalloc. Expansion uses the explicit captured service clock, not the machine's current date. The full captured GTFS uses a smaller GIS pattern set, so this is not a complete production workload measurement.

The large captured NJT GTFS import remains an ignored library test. Run it explicitly by its name with `--ignored` when checking the full import; the ordinary suite uses smaller committed cases.

Only target entrypoints live at the root of `tests/`. Nested modules must be registered in their owner's `mod.rs`; helpers belong in `tests/support/`. Name files after the behavior, not an ambiguous `trajectory` or `snapshot` bucket. Live trajectory derivation is `behavior/trajectory/live`; historical inputs are `integration/operations/history`; ingestion shape selection is `integration/operations/ingestion`.

## Storage layout and isolation

`test:services` selects a suite and supplies its test environment; it does not start or stop Podman pods. Each test constructs fresh store owners in a temporary directory (or uses helpers in `tests/support/`). Set `TRAINSTATUS_DATA_DIR` only when you intentionally share a directory across commands. Normal Rust test parallelism is supported; helpers allocate distinct roots per case where needed.

Each owner shares its intended caches and root pins across readers; construct fresh owners for independent test roots. Never delete a development or production data directory for tests. Test helpers own and remove their temporary directories.

Use fixed historical timestamps and explicit fixture service dates. Live derivation reads the real clock, so its inputs remain relative to that clock. Do not add a public test-only clock API just to relocate tests.

## Choosing assertions

Start with the contract and inspect its owner before adding a test. Prefer observable IDs, linkage, predictions, atomic publication, retained versus live membership, and decoded geometry/Arrow data. Counts and successful calls alone rarely establish the contract. Timestamp precision, unchanged-write tuple checks and rollback tests protect persistence requirements and are intentional.

Source parity means applicable coverage for static normalization, realtime normalization, alerts, persistence, tiles and Arrow. Share setup and contracts, but retain each source's expectations: NJT exact patterns/direction/remaps, MTA bus OBA enrichment and shape membership, subway connected segments/platforms/consists. Equal test counts or copies of the NJT scenario do not provide parity. Output tests use matched normalized inputs; separate adapter tests prove parsing of captured feeds.

Before deleting a test, identify the obsolete requirement or surviving test that catches the same failure. Keep distinct private algorithms, transaction behavior and HTTP dispatch coverage even if their setups resemble each other. Fixture manifests protect capture integrity; production normalization tests protect domain behavior. Ordinary tests must not write frontend fixtures or OpenAPI artifacts as optional environment-driven side effects.

## Fixture commands

The fixture CLI and library live in `backend/src/fixtures/`. Use `mise run fixtures --help` for command help and examples. `list` shows committed test bundles. `mise run test:unit` validates committed payloads and checks adapter behavior with explicit assertions.

Committed test bundles use `<root>/<source>/<kind>/<scenario>`. A scenario is a directory label, such as `basic`, that the consuming test selects explicitly.

### Continuous raw capture

Use a spool on a persistent disk outside `TRAINSTATUS_DATA_DIR`. The recorder issues its own requests using the fixture task's provider credentials. It uses the live collectors and the intervals defined in `Source`, saves raw responses, and attaches the active static capture ID to realtime and alert polls. Static changes wait for in-flight realtime polls to finish. A bounded run is useful for checking feed access and estimating disk use before an overnight capture.

```sh
mise run fixtures record --source all --root /var/tmp/trainstatus-capture --duration-seconds 900
mise run fixtures:inspect-recording --root /var/tmp/trainstatus-capture
```

Omit `--duration-seconds` to keep recording until Ctrl+C or SIGTERM. `--source` accepts a single source name or `all`. The spool defaults to a 64 GiB data budget, configurable with `--max-spool-gib`. Leave extra disk space for one segment's temporary compressed copy. Recording exits visibly on budget exhaustion and retains captured inputs. Increase the budget or archive older sealed data and then restart. To resume with its existing active revision, keep the newest poll segment for each source and the static blobs referenced by retained segments.

The spool syncs checksummed CBOR frames and compresses segments with zstd when they reach a UTC-hour or size boundary. Polls are queued in event order. Static blobs are compressed and synced independently of the append worker before their activations enter the queue. A segment's name carries its poll bounds and final active static ID. Restart reads the latest segment metadata and recovers complete polls in the active file. The collector starts a fresh static refresh for each selected source. `inspect-recording` works offline and verifies sealed segments and their referenced static blobs. Its JSON reports UTC coverage, skipped and failed polls, empty polls, response failures, and realtime polls without a static baseline. Stop cleanly to see the newest active segment in the report.

### Replay a local recording

```sh
mise run fixtures:replay --root /var/tmp/trainstatus-capture --data-dir /var/tmp/trainstatus-replay-1
```

The data directory must be a new path with an existing parent. Replay uses the production decoders and storage owners without provider workers or credentials. The application clock advances from recorded events, and provider observation times come from the captured responses. Replay imports the referenced static inputs and expands NJT schedules against the recorded interval.

`--source` defaults to `all`. Use RFC 3339 `--from` and `--to` for a half-open interval and `--warmup-from` to build earlier state outside the reported poll counts. Replay opens only segments that overlap the interval, including warm-up. `--paced` waits between captured poll times. The default runs as fast as the storage and fixture readers allow. Provider-data rejections preserve the last committed snapshot and replay continues. The JSON report includes applied, failed, and rejected polls, committed changes, and empty collections after normalization. The storage root is retained for inspection.

### Publish and fetch OCI fixtures

Mise supplies ORAS. For a registry that requires credentials, run `mise exec -- oras login <host>`. Publish one UTC date at a time after its segments have sealed. The daily artifact includes all captured sources for that day and each static capture that its segments reference. The compressed files keep their spool paths, so adjacent days can reuse identical blobs. Use `--revision` for a corrected day and save the manifest digest ORAS prints for repeatable tests.

For a disposable local registry, start OCI Distribution with Podman in a separate terminal.

```sh
podman run --rm --publish 127.0.0.1:5000:5000 docker.io/library/registry:3
```

Fetch one day by tag or digest. `--plain-http` selects HTTP for this localhost registry. Set `ORAS_CACHE` to reuse downloaded content between runs. [ORAS pull cache](https://oras.land/docs/commands/oras_pull/)

```sh
mise run fixtures:publish --root /var/tmp/trainstatus-capture \
  --date 2026-10-07 --repository 127.0.0.1:5000/trainstatus-fixtures --plain-http
export ORAS_CACHE=/var/tmp/trainstatus-oras-cache
mise run fixtures:fetch --root /var/tmp/trainstatus-fetched \
  --reference 127.0.0.1:5000/trainstatus-fixtures:v1-day-20261007-r1 --plain-http
mise run fixtures:replay --root /var/tmp/trainstatus-fetched \
  --data-dir /var/tmp/trainstatus-replay-1
```

`fetch` validates the files and installs a new spool. Repeat `--reference` to assemble several days, choosing one revision per day. A segment that straddles midnight can appear in both artifacts and is restored once. Replay defaults to all polls in the assembled spool. Use `--from` and `--to` when the test needs exact day boundaries.

For an incident regression, record the artifact digests and replay arguments with the test. The following example uses the previous day's polls to build state before measuring a ten-minute interval. Substitute the two daily artifact digests from ORAS, including the `sha256:` prefix.

```sh
mise run fixtures:fetch --root /var/tmp/trainstatus-incident \
  --reference "127.0.0.1:5000/trainstatus-fixtures@${previous_day_digest}" \
  --reference "127.0.0.1:5000/trainstatus-fixtures@${incident_day_digest}" --plain-http
mise run fixtures:replay --root /var/tmp/trainstatus-incident \
  --data-dir /var/tmp/trainstatus-incident-replay --source njt_bus \
  --warmup-from 2026-10-06T23:45:00Z \
  --from 2026-10-07T00:00:00Z --to 2026-10-07T00:10:00Z
```

Run `TRAINSTATUS_FIXTURE_REGISTRY=127.0.0.1:5000 mise run fixtures:oci-smoke` against the disposable registry to exercise single-day and multi-day fetch, shared blobs, and replay into fresh storage. The test uses committed captures and a unique registry repository.
