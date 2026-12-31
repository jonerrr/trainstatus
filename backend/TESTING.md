# Backend testing

Run commands from `backend/`.

| Task                                                 | Purpose                                                                                           |
| ---------------------------------------------------- | ------------------------------------------------------------------------------------------------- |
| `mise run test [filter]`                             | Private unit tests, public correctness suite (`tests/suite.rs`), and doctests                     |
| `mise run smoke`                                     | End-to-end storage smoke (HTTP, all sources, process kill, restart recovery)                      |
| `mise run bench [workload]`                          | Release-mode committed-input benchmarks (`all`, `ingestion`, `static_restart`, `retention`)       |
| `mise run bench [recording\|history] --root <spool>` | Release-mode recording replay, reopen, trajectory, and historical reads on the project filesystem |
| `mise run fixtures:oci-smoke`                        | Opt-in OCI registry round trip requiring ORAS and a disposable localhost registry                 |

`smoke` selects the ignored `storage_cutover` integration test in `tests/smoke.rs`. It allocates an isolated temporary root, invokes the same test executable for bootstrap/recovery/HTTP phases, kills the writer after durable acknowledgement, exercises the production TCP router, then cleans the root. Private child-phase environment variables are an internal test protocol, not a CLI. There are no `build-catalog` or `storage-smoke` binaries. Do not rebuild the selected test executable while its supervisor is spawning children.

Bus smoke replay includes both TripUpdates and VehiclePositions; MTA also includes OBA enrichment. Recovery compares independently selected unambiguous captured GPS reports with stored anchors and rejects a report queried immediately before its observation time. It does not substitute polling time for provider evidence.

For a focused test, use `mise run test <name>` (for example, `mise run test operations::tests::engine` or `mise run test suite::sources::njt_bus`). Native build dependencies apply; see `mise.toml`. Normal tests use committed fixtures and make no network requests to transit providers. The test tasks set `MTA_API_URL=https://mta.invalid` because Rust embeds it at compile time; tests need no fnox or provider credentials. The pre-commit Clippy step uses the same placeholder. For direct Cargo commands, supply `MTA_API_URL` explicitly (a placeholder URL suffices for tests). Persistence and smoke tests use isolated directories under the filesystem store only.

## Placement and ownership

Private tests live in an owning module's `tests/` directory and are registered with `#[cfg(test)]` in that module. This preserves access to private functions without test bodies in production files. All backend targets share one compilation graph with no Cargo feature gates.

Cargo has two explicit public test targets and one benchmark target:

- `tests/suite.rs` (`tests/suite/`): public correctness tests organized by domain (`api`, `network`, `operations`, `recording`, `sources`, `trajectory`).
- `tests/smoke.rs`: the opt-in all-source crash/TCP smoke; private helpers live in `tests/support/storage_smoke.rs`.
- `benches/bench.rs` (`benches/workloads/`): self-contained release-mode benchmark runner (`harness = false`), never part of `mise run test`.

For captured NJT schedule import/restart memory, run `mise run bench static_restart` on an idle machine. This reports expanded trip count, import/restart timing, RSS during overlapping pinned revisions and peak RSS with jemalloc. Expansion uses the explicit captured service clock, not the machine's current date. The full captured GTFS uses a smaller GIS pattern set, so this is not a complete production workload measurement.

The large captured NJT GTFS import remains an ignored library test. Run it explicitly by its name with `--ignored` when checking the full import; the ordinary suite uses smaller committed cases.

Only target entrypoints live at the root of `tests/`. Nested modules must be registered in their owner's `mod.rs`; helpers belong in `tests/support/`. Name files after the behavior, not an ambiguous `trajectory` or `snapshot` bucket. Live trajectory derivation is `suite/trajectory/live`; historical inputs are `suite/operations/history`; ingestion shape selection is `suite/operations/ingestion`.

## Storage layout and isolation

`mise run test` supplies its test environment and runs with `RUST_TEST_THREADS=4`; it does not start or stop Podman pods. Each test constructs fresh store owners in a temporary directory (or uses helpers in `tests/support/`). Set `TRAINSTATUS_DATA_DIR` only when you intentionally share a directory across commands. Normal Rust test parallelism is supported; helpers allocate distinct roots per case where needed.

Each owner shares its intended caches and root pins across readers; construct fresh owners for independent test roots. Never delete a development or production data directory for tests. Test helpers own and remove their temporary directories.

Use fixed historical timestamps and explicit fixture service dates. Live derivation reads the real clock, so its inputs remain relative to that clock. Do not add a public test-only clock API just to relocate tests.

## Choosing assertions

Start with the contract and inspect its owner before adding a test. Prefer observable IDs, linkage, predictions, atomic publication, retained versus live membership, and decoded geometry/columnar JSON data. Counts and successful calls alone rarely establish the contract. Timestamp precision, unchanged-write tuple checks and rollback tests protect persistence requirements and are intentional.

Source parity means applicable coverage for static normalization, realtime normalization, alerts, persistence, and columnar JSON responses. Share setup and contracts, but retain each source's expectations: NJT exact patterns/direction/remaps, MTA bus OBA enrichment and shape membership, subway connected segments/platforms/consists. Equal test counts or copies of the NJT scenario do not provide parity. Output tests use matched normalized inputs; separate adapter tests prove parsing of captured feeds.

Before deleting a test, identify the obsolete requirement or surviving test that catches the same failure. Keep distinct private algorithms, transaction behavior and HTTP dispatch coverage even if their setups resemble each other. Fixture manifests protect capture integrity; production normalization tests protect domain behavior. Ordinary tests must not write frontend fixtures or OpenAPI artifacts as optional environment-driven side effects.

## Fixture commands

The fixture CLI and library live in `backend/crates/fixtures/`. Use `mise run fixtures --help` for command help and examples. `list` shows committed test bundles. `mise run test` validates committed payloads and checks adapter behavior with explicit assertions.

Committed test bundles use `<root>/<source>/<kind>/<scenario>`. A scenario is a directory label, such as `basic`, that the consuming test selects explicitly.

### Integrated runtime capture

Provider capture runs inside the backend process via `src/recording/` — there is no standalone collector binary, Docker target, or `fixtures record` command. Enable capture with environment variables on a persistent spool volume disjoint from `TRAINSTATUS_DATA_DIR` (neither path may nest inside the other):

- `TRAINSTATUS_CAPTURE_MODE`: `off` (default), `failures` (retains failed/degraded attempts and reusable static baselines; discards ordinary successes including auth retries), or `all` (continuous history for replay/benchmarks).
- `TRAINSTATUS_CAPTURE_DIR`: spool root directory containing `v3/` (`TFX3` magic).
- `TRAINSTATUS_CAPTURE_MAX_GIB`: positive disk budget (default `64`). At capacity or on writer/lock fault, capture disables itself without affecting live ingestion or `GET /health/ready`; monitor `trainstatus.capture.*` OTel metrics and logs. The byte gauge includes in-flight responses and payloads held for writing or retry.

Start with a fresh spool when deploying this format.

```sh
mise run fixtures:inspect-recording --root /var/tmp/trainstatus-capture
mise run fixtures:audit-trajectories --root /var/tmp/trainstatus-capture --source all --minutes 60
mise run fixtures failures --root /var/tmp/trainstatus-capture --source all
mise run fixtures extract --root /var/tmp/trainstatus-capture --event <uuid> --output /var/tmp/case-1 --warmup-from 2026-10-06T23:45:00Z
```

`failures` lists failed, degraded, and cancelled attempts with durable `Uuid` event IDs, failure stage, repeat count, safe input summaries, and missing dependencies (`static_baseline`, `response_bytes`, `payload_blob`). Repeat counts group matching failures within the same static revision. `extract` exports a minimal self-contained `v3` spool containing `case.json` metadata (no secrets, URLs, headers, or tokens), the target attempt and retry chain, optional warmup attempts, and all referenced `static/` and `payloads/` blobs so the case can be replayed directly with `fixtures replay --root <dir> --retry-failures`.

Inspection always reads and verifies the sealed `v3` frames and referenced `static/` and `payloads/` blobs. The per-source and shared coverage reports show gaps and the longest continuous interval among sources present. Use `mise run fixtures:inspect-recording --root <dir> --reindex` on a writable copy to rebuild derived per-segment indexes. Daily exports verify selected frames and omit index files; restore rebuilds them.

### Replay a local recording

```sh
mise run fixtures:replay --root /var/tmp/trainstatus-capture --data-dir /var/tmp/trainstatus-replay-1
mise run fixtures:replay --root /var/tmp/trainstatus-capture --data-dir /var/tmp/trainstatus-retry-1 --retry-failures
mise run fixtures:replay --root /var/tmp/trainstatus-capture --data-dir /var/tmp/trainstatus-api-1 --paced --speed 4 --serve 127.0.0.1:8080
```

The data directory must be a new path with an existing parent. Replay uses the production decoders and storage owners without provider workers or credentials. Default replay preserves recorded failures and gaps. Pass `--retry-failures` to re-decode captured failures against current decoders; failed static candidates (and realtime polls pinned to a different revision than the active one) run in isolated scratch stores so they never mutate the main replay `NetworkIndex` or NJT schedules. Outcomes are reported separately under `retry_outcomes` (`recovered`, `still_failing`, `changed_outcome`, `insufficient_context`).

`--source` defaults to `all`. Use RFC 3339 `--from` and `--to` for a half-open interval and `--warmup-from` to build earlier state outside the reported poll counts. `--paced` waits between captured poll times (scaled by `--speed <f64>`, while domain clocks always use recorded UTC times). `--serve <addr>` spawns `trajectory_worker` per source and serves the local HTTP API until completion or Ctrl+C. The JSON report includes applied, failed, degraded, and rejected polls, committed changes, and empty collections after normalization. The storage root is retained for inspection.

### Compare benchmarks

Run from `backend/`. The runner prints one JSON report per workload to stdout and comparison tables to stderr.
`quick` (also the default `all`) runs ingestion, static restart and retention in isolated processes with committed inputs.

```sh
mise run bench quick --compare 2e215820
export TRAINSTATUS_BENCH_ROOT=/path/to/verified/sealed/spool
mise run bench 1h --compare 2e215820
mise run bench 24h --compare 2e215820
mise run bench 72h --compare 2e215820 --save candidate
```

`--save NAME` writes versioned JSON under `benches/baselines/NAME/` without overwriting existing files.
Use a new name for each candidate and review the files before committing them. A quick run saves one file per workload;
you can also compare a single workload, e.g. `mise run bench retention --compare 2e215820`.
Each file records Git revision, backend working-tree status, CPU, platform, compiler, input fingerprint and results.
Keep the spool separately. The original 2e215820 measurements are single runs with temporary instrumentation, not statistical thresholds.

The recorded profiles use all sources, 15 minutes of warm-up and a fixed measured start of **2026-12-25 20:00 UTC**.
Each starts from an empty store without pacing, retry or inline trajectory derivation. Pass `--root` to override the environment.
Verify the spool first with `mise run fixtures:inspect-recording`. Comparison fingerprints the compressed segments overlapping
warm-up and replay (including recorded blob references), not indexes, local paths or external blob contents. Repacking can
therefore invalidate the comparison. The 72h profile also fingerprints the probe list.

- All named recording runs report retirement and checkpoint latency and sample RSS, writes and logical storage every 15 seconds.
- After the normal 72h report is measured, advance the clock nine days, retire the remaining history, measure archive handoff,
  advance two more hours for reclamation and compare reopened hot and cold stores. The 21 route/time probes check filtered
  history, full history, trajectory **inputs** and alerts. Each query runs four times. Timings exclude hashing and summarize
  first reads and median repeats by source and query type. Unstable or unequal results fail the run.
- A different fingerprint stops comparison before replay. Environment differences warn. Changed counts, timestamps, sample IDs
  and digests cause a nonzero exit after reporting. Timing, throughput, RSS and storage deltas have no pass/fail threshold;
  positive means larger, not necessarily better. Inspect growth samples and per-path storage directly in JSON.

### Benchmark a recording

Use any sealed v3 spool or set `TRAINSTATUS_FIXTURE_REFERENCE` to a pinned v3 artifact and fetch it once into a new directory. The benchmark never fetches data or contacts a provider.

```sh
mise run fixtures:fetch --root /var/tmp/trainstatus-dec1 \
  --reference "$TRAINSTATUS_FIXTURE_REFERENCE"
mise run bench --root /var/tmp/trainstatus-dec1
mise run bench --root /var/tmp/trainstatus-dec1 --minutes 540 --warmup-minutes 5
# Cross Eastern midnight on this recording.
mise run bench --root /var/tmp/trainstatus-dec1 --source njt_bus --from 2026-12-01T04:30:00Z --minutes 60 --warmup-minutes 5
```

By default, replay one minute of warm-up and measure the next five minutes of recorded time across all sources. Pass `--root` to select the spool and `--source` to select `all`, `mta_bus`, `mta_subway` or `njt_bus`. Durations are whole minutes; zero warm-up includes initial imports in the measurement.

The resolver intersects successful realtime coverage from `all` sessions across the selected sources, including empty collections with a static reference. Capture gaps, session boundaries and intervals over two minutes split coverage. The first shared span long enough for warm-up and measurement wins, unless pinned. The benchmark also checks actual measured commit gaps after reconciliation. Missing sources or insufficient coverage fail rather than shortening the window. Use ordinary replay instead to preserve outages across a longer recording.

For comparisons, use the same artifact digest and pass the JSON result's `from` back as `--from` (RFC 3339) with the same durations. This pins the measured start, not the warm-up start; the end is exclusive. Automatic selection can change when adding earlier captures or changing sources. Each run creates and removes a unique store under `target/bench-tmp`. Running `mise run bench` without `--root` runs all standard committed-input workloads (`ingestion`, `static_restart`, and `retention`), each in a fresh process so peak RSS (`VmHWM`) is isolated. `mise run bench recording --root <spool> --trajectories` and `mise run bench history --root <spool>` share the unified recorded-spool workload to derive live trajectories, measure write amplification, steady RSS, and probe early/mid/recent history points.

Read the single JSON result line in the test output. `elapsed_seconds` includes warm-up; `measured_seconds` starts with the first in-range poll. Throughput divides successful realtime commits by measured replay time, including intervening alerts, decoding and spool reads. Per-source nearest-rank latencies time successful realtime ingestion only, including reconciliation and durable publication. Check poll counts and failures before comparing runs. Use longer windows for tail latency.

Store bytes are logical file lengths before reopen, including static data and warm-up. Recording, history and retention report `store_bytes_by_path` summing to `store_bytes`. Operations blocks share a directory across sample pages, passenger records, dictionaries and indexes; checkpoint and archive directories contain metadata, not all referenced blocks. Replay process writes include warm-up and use Linux `/proc/self/io` accounting, not physical SSD writes. Peak RSS covers the whole test process. Reopen measures constructing the local owners, not waiting for live feeds. Early and recent history probes read at the first and last measured commits per source, repeat the same query and check a recovered run's telemetry against its historical anchor. The first read is not a forced cold-cache measurement.

For an offline integration scenario, use `fixtures::window::Window::resolve` with a duration and optional pinned start. Pass the same fresh directory under `TestContext` to `window.replay` and `window.reopen`. The registry test module also exercises this path with a small spool built from committed subway responses, without ORAS.

### Publish and fetch OCI fixtures

Mise supplies ORAS. For a registry that requires credentials, run `mise exec -- oras login <host>`. Publish one UTC date at a time after its segments have sealed. The daily artifact includes all captured sources for that day and each static capture that its segments reference. The compressed files keep their spool paths, so adjacent days can reuse identical blobs. Use `--revision` for a corrected day and save the manifest digest ORAS prints for repeatable tests.

For a regular publishing destination, add the spool and repository to the `[env]` table in `backend/mise.local.toml`. Explicit flags override these defaults.

```toml
[env]
TRAINSTATUS_FIXTURE_SPOOL = "/var/tmp/trainstatus-capture"
TRAINSTATUS_FIXTURE_REPOSITORY = "ghcr.io/jonerrr/trainstatus-fixtures"
```

With those defaults, run `mise run fixtures:publish --date 2026-12-01`. ORAS reuses its saved login. To keep a GHCR token in fnox, configure `GHCR_TOKEN` there and use `mise exec -- fnox get GHCR_TOKEN | mise exec -- oras login -u jonerrr --password-stdin ghcr.io` when you need to log in again.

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
  --reference 127.0.0.1:5000/trainstatus-fixtures:v3-day-20261007-r1 --plain-http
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
