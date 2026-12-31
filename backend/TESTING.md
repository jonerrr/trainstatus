# Backend testing

Run commands from `backend/`.

| Task                     | Purpose                                                                       |
| ------------------------ | ----------------------------------------------------------------------------- |
| `mise run test [filter]` | Private unit tests, public correctness suite (`tests/suite.rs`), and doctests |
| `mise run smoke`         | End-to-end storage smoke (HTTP, all sources, process kill, restart recovery)  |

For `mise run bench` and `mise run fixtures:oci-smoke`, see [capture, replay and benchmarks](../docs/capture-and-benchmarks.md).

`smoke` selects the ignored `storage_cutover` integration test in `tests/smoke.rs`. It allocates an isolated temporary root, invokes the same test executable for bootstrap/recovery/HTTP phases, kills the writer after durable acknowledgement, exercises the production TCP router, then cleans the root. Private child-phase environment variables are an internal test protocol, not a CLI. There are no `build-catalog` or `storage-smoke` binaries. Do not rebuild the selected test executable while its supervisor is spawning children.

Bus smoke replay includes both TripUpdates and VehiclePositions; MTA also includes OBA enrichment. Recovery compares independently selected unambiguous captured GPS reports with stored anchors and rejects a report queried immediately before its observation time. It does not substitute polling time for provider evidence.

For a focused test, use `mise run test <name>` (for example, `mise run test operations::tests::engine` or `mise run test suite::sources::njt_bus`). Native build dependencies apply; see `mise.toml`. Normal tests use committed fixtures and make no network requests to transit providers. The test and Clippy tasks supply a placeholder `MTA_API_URL`; see [configuration](README.md#config) for direct Cargo commands. Persistence and smoke tests use isolated directories under the filesystem store only.

## Placement and ownership

Private tests live in an owning module's `tests/` directory and are registered with `#[cfg(test)]` in that module. This preserves access to private functions without test bodies in production files. All backend targets share one compilation graph with no Cargo feature gates.

Cargo has two explicit public test targets and one benchmark target:

- `tests/suite.rs` (`tests/suite/`): public correctness tests organized by domain (`api`, `network`, `operations`, `recording`, `sources`, `trajectory`).
- `tests/smoke.rs`: the opt-in all-source crash/TCP smoke; private helpers live in `tests/support/storage_smoke.rs`.
- `benches/bench.rs` (`benches/workloads/`): self-contained release-mode benchmark runner (`harness = false`), never part of `mise run test`.

For captured NJT schedule import/restart memory benchmarks (`static_restart`), see [benchmarks](../docs/capture-and-benchmarks.md#benchmarks).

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

## Capture, replay and benchmarks

For integrated runtime capture, the `fixtures` CLI, replay, benchmark workloads, baseline comparisons and OCI fixture publishing/fetching, see [capture, replay and benchmarks](../docs/capture-and-benchmarks.md).
