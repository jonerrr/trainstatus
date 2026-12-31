# Capture, replay and benchmarks

For capture environment variables (`TRAINSTATUS_CAPTURE_MODE`, `TRAINSTATUS_CAPTURE_DIR`, `TRAINSTATUS_CAPTURE_MAX_GIB`), defaults and path-separation requirements, see [backend configuration](../backend/README.md#config). Start with a fresh spool when deploying the `v3` (`TFX3`) format. Monitor `trainstatus.capture.*` metrics in [telemetry](telemetry.md#metrics).

## Integrated runtime capture

Provider capture runs inside the backend process via `src/recording/` — there is no standalone collector binary, Docker target, or `fixtures record` command. At spool capacity or on writer/lock fault, capture disables itself without affecting live ingestion or `GET /health/ready`; the byte gauge includes in-flight responses and payloads held for writing or retry.

The recorder writes `v3`/`TFX3` checksummed segment frames on a dedicated writer thread with bounded event and byte budgets (and reserved headroom for static activations). Metadata files (`bindings.trst` and `*.cbor.index`) use self-contained `TFX3`-framed zstd CBOR independent of `storage::codec`, and segment indexes persist `session_closed` for O(1) clean-shutdown checks on reopen. Separate static and realtime budgets charge response bytes on arrival and hold that charge through queueing and retries. Content-addressed `static/` and `payloads/` blobs stream CBOR through BLAKE3 and zstd in a single pass with no inner `TFX3` frame header (the BLAKE3 filename is the integrity check). Static blob compression runs off `writer_loop` on a dedicated `capture-static` thread (panic-safe); while a source has an in-flight static job, only that source's subsequent attempts are held in order (bounded at `MAX_QUEUE_EVENTS` for non-static attempts) while the other sources keep writing freely. `active.cbor` batches `sync_data()` (~5 s interval) with immediate barrier syncs on session start/end, static activation, rotation, and shutdown. A background worker seals segments at UTC hours or size limits. Shutdown drains pending static jobs, closes the writer queue, and waits within the shared shutdown budget (detaching the writer thread on timeout so `Drop` cannot hang); dropping `ActiveRuntime` normally also closes and joins the writer thread so `spool.lock` is released.

All sources share response capture, staging and revision activation. Each successful static publication carries a durable `revision_id` and `imported_at` in `NetworkManifest`/`NetworkRevision` (preserved across `with_stops()`), registered with the capture writer before `NetworkIndex::publish_publication` exposes it. A capture writer fault closes the queue and releases pending startup binding checks so the backend can finish starting. NJT static recording checks GTFS metadata (including presence of the stop-times file) and processes ArcGIS pages one at a time, tagging malformed GTFS zips and non-200 OBA responses structurally as `Decode`. A failed refresh leaves the previous revision active. NJT downloads retry one HTTP 401/403 with a refreshed token only for live requests (not replay); capture retains both attempts and replay resolves the last attempt for a logical input.

A checksummed sidecar per immutable segment indexes complete realtime polls from `all` sessions, capture gaps, static activations and dependencies, failures, and record bounds. Missing or unreadable indexes are reconstructed from raw frames. Inspection bypasses caches; daily export verifies selected segments (plus `static/` and `payloads/` blobs) and restore regenerates indexes.

The queue assigns strictly increasing capture times per source, including across restarts. Pending loss is written as a coverage break before the next accepted poll or at shutdown.

## Fixture CLI and inspection

The workspace crate `backend/crates/fixtures/` provides offline tooling (`inspect-recording`, `audit-trajectories`, `failures`, `extract`, `replay`, `export-day`, `restore-days`, and `list`), keeping offline replay and CLI code out of the production `backend` binary. Like the server, the fixture CLI uses jemalloc on non-MSVC targets to limit memory retention after allocation bursts such as static schedule expansion.

Use `mise run fixtures --help` from `backend/` for command help and examples. `list` shows committed test bundles, which use `<root>/<source>/<kind>/<scenario>` (a scenario is a directory label, such as `basic`, that the consuming test selects explicitly).

```sh
mise run fixtures:inspect-recording --root /var/tmp/trainstatus-capture
mise run fixtures:audit-trajectories --root /var/tmp/trainstatus-capture --source all --minutes 60
mise run fixtures failures --root /var/tmp/trainstatus-capture --source all
mise run fixtures extract --root /var/tmp/trainstatus-capture --event <uuid> --output /var/tmp/case-1 --warmup-from 2026-10-06T23:45:00Z
```

`failures` lists failed, degraded, and cancelled attempts with durable `Uuid` event IDs, failure stage, repeat count, safe input summaries, and missing dependencies (`static_baseline`, `response_bytes`, `payload_blob`). Repeat counts group matching failures within the same static revision. `extract` exports a minimal self-contained `v3` spool containing `case.json` metadata (no secrets, URLs, headers, or tokens), the target attempt and retry chain, optional warmup attempts, and all referenced `static/` and `payloads/` blobs so the case can be replayed directly with `fixtures replay --root <dir> --retry-failures`.

Inspection always reads and verifies the sealed `v3` frames and referenced `static/` and `payloads/` blobs. The per-source and shared coverage reports show gaps and the longest continuous interval among sources present. Use `mise run fixtures:inspect-recording --root <dir> --reindex` on a writable copy to rebuild derived per-segment indexes. Daily exports verify selected frames and omit index files; restore rebuilds them.

## Local replay

```sh
mise run fixtures:replay --root /var/tmp/trainstatus-capture --data-dir /var/tmp/trainstatus-replay-1
mise run fixtures:replay --root /var/tmp/trainstatus-capture --data-dir /var/tmp/trainstatus-retry-1 --retry-failures
mise run fixtures:replay --root /var/tmp/trainstatus-capture --data-dir /var/tmp/trainstatus-api-1 --paced --speed 4 --serve 127.0.0.1:8080
```

Replay streams each source in capture order and merges sources by capture time. Poll completion and provider observation times remain available separately. It applies static activations in order and supplies each realtime poll with its pinned revision. NJT schedule expansion uses the original expansion clock, and retained schedule expiry uses the original import time. The decoder returns provider snapshots, alert collections, or (only under `--retry-failures`) isolated static candidates, not accepted storage deltas: reconciliation still belongs to operations.

[replay.rs](../backend/crates/fixtures/src/replay.rs) advances the recorded clock, applies those inputs to local owners, and reports results (plus `retry_outcomes` when `--retry-failures` is set). The data directory must be a new path with an existing parent. Replay uses the production decoders and storage owners without provider workers or credentials. Default replay preserves recorded failures and gaps (normal replay retains outages). Pass `--retry-failures` to re-decode captured failures against current decoders; failed static candidates and mismatched-revision realtime retries run in isolated scratch stores (cached per `(source, revision_id)`) so they never mutate the main replay `NetworkIndex` or NJT schedules. Outcomes are reported separately under `retry_outcomes` (`recovered`, `still_failing`, `changed_outcome`, `insufficient_context`).

`--source` defaults to `all`. Use RFC 3339 `--from` and `--to` for a half-open interval and `--warmup-from` to build earlier state outside the reported poll counts. `--paced` waits between captured poll times (scaled by `--speed <f64>`, while domain clocks always use recorded UTC times). `--serve <addr>` (or `derive_trajectories`) spawns `trajectory_worker` per source and serves the local HTTP API until completion or Ctrl+C without starting production pollers. The JSON report includes applied, failed, degraded, and rejected polls, committed changes, and empty collections after normalization. The storage root is retained for inspection.

## Benchmarks

Run from `backend/`. The runner prints one JSON report per workload to stdout and comparison tables to stderr.

| Command                                              | Purpose                                                                                                              |
| ---------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- |
| `mise run bench [workload]`                          | Release-mode committed-input benchmarks (`all`/`quick`, `ingestion`, `static_restart`, `retention`)                  |
| `mise run bench [1h\|24h\|72h] --root <spool>`       | Named recording profiles with baseline comparison and optional `--save NAME`                                         |
| `mise run bench [recording\|history] --root <spool>` | Release-mode recording replay, reopen, trajectory (`--trajectories`), and historical reads on the project filesystem |

Running `mise run bench` without `--root` runs all standard committed-input workloads (`ingestion`, `static_restart`, and `retention`), each in a fresh process so peak RSS (`VmHWM`) is isolated.

For captured NJT schedule import/restart memory, run `mise run bench static_restart` on an idle machine. This reports expanded trip count, import/restart timing, RSS during overlapping pinned revisions and peak RSS with jemalloc. Expansion uses the explicit captured service clock, not the machine's current date. The full captured GTFS uses a smaller GIS pattern set, so this is not a complete production workload measurement.

The `retention` benchmark advances a controlled clock across Eastern midnight and NJT's 48-hour schedule expiry to verify archival, expiry, and reopen.

### Comparing baselines

`quick` (also the default `all`) runs ingestion, static restart and retention in isolated processes with committed inputs.

```sh
mise run bench quick --compare 2e215820
export TRAINSTATUS_BENCH_ROOT=/path/to/verified/sealed/spool
mise run bench 1h --compare 2e215820
mise run bench 24h --compare 2e215820
mise run bench 72h --compare 2e215820 --save candidate
```

`--save NAME` writes versioned JSON under `benches/baselines/NAME/` without overwriting existing files. Use a new name for each candidate and review the files before committing them. A quick run saves one file per workload; you can also compare a single workload, e.g. `mise run bench retention --compare 2e215820`. Each file records Git revision, backend working-tree status, CPU, platform, compiler, input fingerprint and results. Keep the spool separately. The original 2e215820 measurements are single runs with temporary instrumentation, not statistical thresholds.

The recorded profiles use all sources, 15 minutes of warm-up and a fixed measured start of **2026-12-25 20:00 UTC**. Each starts from an empty store without pacing, retry or inline trajectory derivation. Pass `--root` to override the environment. Verify the spool first with `mise run fixtures:inspect-recording`. Comparison fingerprints the compressed segments overlapping warm-up and replay (including recorded blob references), not indexes, local paths or external blob contents. Repacking can therefore invalidate the comparison. The 72h profile also fingerprints the probe list.

- All named recording runs report retirement and checkpoint latency and sample RSS, writes and logical storage every 15 seconds.
- After the normal 72h report is measured, advance the clock nine days, retire the remaining history, measure archive handoff, advance two more hours for reclamation and compare reopened hot and cold stores. The 21 route/time probes check filtered history, full history, trajectory **inputs** and alerts. Each query runs four times. Timings exclude hashing and summarize first reads and median repeats by source and query type. Unstable or unequal results fail the run.
- A different fingerprint stops comparison before replay. Environment differences warn. Changed counts, timestamps, sample IDs and digests cause a nonzero exit after reporting. Timing, throughput, RSS and storage deltas have no pass/fail threshold; positive means larger, not necessarily better. Inspect growth samples and per-path storage directly in JSON.

### Benchmarking a recording

Use any sealed `v3` spool or set `TRAINSTATUS_FIXTURE_REFERENCE` to a pinned `v3` artifact and fetch it once into a new directory. The benchmark never fetches data or contacts a provider.

```sh
mise run fixtures:fetch --root /var/tmp/trainstatus-dec1 \
  --reference "$TRAINSTATUS_FIXTURE_REFERENCE"
mise run bench --root /var/tmp/trainstatus-dec1
mise run bench --root /var/tmp/trainstatus-dec1 --minutes 540 --warmup-minutes 5
# Cross Eastern midnight on this recording.
mise run bench --root /var/tmp/trainstatus-dec1 --source njt_bus --from 2026-12-01T04:30:00Z --minutes 60 --warmup-minutes 5
```

By default, replay one minute of warm-up and measure the next five minutes of recorded time across all sources. Pass `--root` to select the spool and `--source` to select `all`, `mta_bus`, `mta_subway` or `njt_bus`. Durations are whole minutes; zero warm-up includes initial imports in the measurement.

Strict benchmark windows intersect successful realtime coverage from `all` sessions across the selected sources, including empty collections with a static reference. Capture gaps, session boundaries and intervals over two minutes split coverage. The first shared span long enough for warm-up and measurement wins, unless pinned. The benchmark also checks actual measured commit gaps after reconciliation. Missing sources or insufficient coverage fail rather than shortening the window.

For comparisons, use the same artifact digest and pass the JSON result's `from` back as `--from` (RFC 3339) with the same durations. This pins the measured start, not the warm-up start; the end is exclusive. Automatic selection can change when adding earlier captures or changing sources. Each run creates and removes a unique store under `target/bench-tmp`. `mise run bench recording --root <spool> --trajectories` and `mise run bench history --root <spool>` share the unified recorded-spool workload (`window.rs`) to derive live trajectories, measure write amplification, steady RSS, and probe early/mid/recent history points.

Read the single JSON result line in the test output. `elapsed_seconds` includes warm-up; `measured_seconds` starts with the first in-range poll. Throughput divides successful realtime commits by measured replay time, including intervening alerts, decoding and spool reads. Per-source nearest-rank latencies time successful realtime ingestion only, including reconciliation and durable publication. Check poll counts and failures before comparing runs. Use longer windows for tail latency.

Store bytes are logical file lengths before reopen, including static data and warm-up. Recording, history and retention report `store_bytes_by_path` summing to `store_bytes` (counting shared operations blocks once). Operations blocks share a directory across sample pages, passenger records, dictionaries and indexes; checkpoint and archive directories contain metadata, not all referenced blocks. Replay process writes include warm-up and use Linux `/proc/self/io` accounting, not physical SSD writes. Peak RSS covers the whole test process. Reopen measures constructing the local owners, not waiting for live feeds. Early and recent history probes read at the first and last measured commits per source, repeat the same query and check a recovered run's telemetry against its historical anchor. The first read is not a forced cold-cache measurement.

For an offline integration scenario, use [window.rs](../backend/crates/fixtures/src/window.rs) (`Window::resolve`) with a duration and optional pinned start. Pass the same fresh directory under `TestContext` to `window.replay` and `window.reopen`. The registry test module also exercises this path with a small spool built from committed subway responses, without ORAS.

## Publish and fetch OCI fixtures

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

For an incident regression, record the artifact digests and replay arguments with the test. Substitute the two daily artifact digests from ORAS, including the `sha256:` prefix.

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
