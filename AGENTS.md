# Train Status - Agent Instructions

Real-time tracker for MTA subway, MTA buses and NJT buses. Rust/Axum backend, SvelteKit frontend, local-SSD file storage. Sources: `mta_subway`, `mta_bus`, `njt_bus`.

## Commands

Run from the directory shown. `mise.toml` in each directory is authoritative.

| Where       | Command                                                                                                       |
| ----------- | ------------------------------------------------------------------------------------------------------------- |
| root        | `hk check` / `hk fix` (changed files)                                                                         |
| root        | `mise run test` (backend tests + frontend unit tests), `mise run smoke` (all-source storage/HTTP smoke)       |
| `backend/`  | `mise run test [filter]`, `mise run smoke`, `mise run bench [workload]`, `mise run bench --root <spool>`      |
| `frontend/` | `mise run test`, `pnpm check`, `pnpm lint`                                                                    |
| `backend/`  | `cargo run --bin openapi`, then `pnpm openapi-ts --input <json>` in `frontend/` after any API contract change |

See [README.md](README.md) for setup and environment variables.

Use `hk check` from the repository root for routine validation. It runs checks
and tests selected by the changed files; pass paths to narrow it or use
`hk check --plan` to see what will run. Changes to hook configs trigger
`hk validate --deny-warnings`.

## Read before working

| Touching                    | Read first                                                                                               |
| --------------------------- | -------------------------------------------------------------------------------------------------------- |
| Anything backend            | [docs/architecture/backend.md](docs/architecture/backend.md)                                             |
| Storage, persistence, WAL   | [docs/architecture/storage.md](docs/architecture/storage.md)                                             |
| Anything under `frontend/`  | [docs/architecture/frontend.md](docs/architecture/frontend.md), [frontend/AGENTS.md](frontend/AGENTS.md) |
| Trajectories or the map     | [docs/architecture/trajectories.md](docs/architecture/trajectories.md)                                   |
| Capture, replay, benchmarks | [docs/capture-and-benchmarks.md](docs/capture-and-benchmarks.md)                                         |
| Telemetry, metrics, OTLP    | [docs/telemetry.md](docs/telemetry.md)                                                                   |
| Backend tests               | [.agents/skills/backend-testing/SKILL.md](.agents/skills/backend-testing/SKILL.md)                       |
| Frontend tests              | [.agents/skills/frontend-testing/SKILL.md](.agents/skills/frontend-testing/SKILL.md)                     |
| UI, styling                 | [DESIGN.md](DESIGN.md)                                                                                   |

## Core invariants

- Live reads use the last committed source snapshot and never hit disk (except live alerts, which may reload from disk after the 30 s cache expires). Failed collection preserves it; a successful empty collection clears it.
- Each owner module (`network`, `operations`, `alerts`, `trajectory`) owns its directory under `Storage`, persistence and reads. No SQL server, embedded database engine or connection pool participates in the backend.
- Direct submodule imports: declare submodules as `pub mod` without barrel re-exports (`pub use`) in `mod.rs`. Consumers import directly from defining submodules (e.g., `crate::operations::ingestor::OperationsIngestor`). Enforced by `clippy::pub_use`.
- Visibility is binary: plain `pub` for items shared across files, private for file-local items. No scoped visibilities (`pub(crate)`, `pub(super)`, `pub(in ...)`). Enforced by `hk` step `backend:no-scoped-pub`.
- Imports: no renaming `as` aliases for internal types or modules. Group multi-item imports (`use foo::{A, B};`). Use `super::` within the same top-level domain module, `crate::` across top-level modules.
- Add a source by adding its adapters under `backend/src/sources/<name>/`, registering it in `Source::ALL`, `sources/mod.rs` and `LiveSnapshots`, and updating the source-typed domain enums, codecs and DTOs across `network/`, `operations/`, `alerts/`, `trajectory/` and `api/dto/`.
- Backend errors: `AppError(anyhow::Error)` maps to 500; use `?` freely.
- Frontend API types come only from the generated client in `frontend/src/lib/client`.
- Components read passenger API data only through `TransitData`; they hold no request state. `TransitMap.svelte` fetches trajectories separately through `createTrajectories`, which registers their update status with `TransitData`.
- Frontend error handling stays minimal: the shared update indicator and the shared error screen only. Do not add per-view error states or UIs.

## Rules

- Prefer the simplest implementation that meets the requirement. Search for existing helpers and conventions before adding new ones.
- **Dependencies:** the bar is high. Prefer the standard library, the existing stack, or a few lines of code. Ask first, with the reason, alternatives and cost.
- Do not add functionality or architecture beyond what was requested without discussing it first.
- **Ask** before deciding anything meaningful: ambiguity, trade-offs, unexpected problems. Present options instead of silently choosing or working around.
- Make routine, low-risk decisions yourself.
- **No backward compatibility** unless asked: no shims, fallbacks or deprecated paths. Remove obsolete code and references when replacing something.
- Local development data directories are disposable; prefer schema updates and a reset over migration compatibility. Ask before destructive operations.
- No speculative future-proofing or needless defensive code.
- Favor maintainability over a small diff. Surface simplification opportunities, but ask before expanding scope.
- Comments explain why, not what.

## Documentation

- `docs/architecture/` describes how the system works **now**. Update the relevant doc in the same change as the code.
- Plans and scratch notes go in the gitignored `plans/` directory. When work ships, fold lasting facts into the architecture docs and delete the plan.
- Never link committed files to uncommitted ones.

## Commits and PRs

Conventional Commit subject for every commit and PR title: `<type>(<scope>): <imperative description>`, lowercase after the colon. Scopes: `backend`, `frontend`, `api`, `deps`; omit when none fits. Types: `feat` (user-visible), `fix`, `perf`, `refactor`, `docs`, `test`, `build`, `ci`, `chore`. Mark breaking changes with `!` and explain in the body or a `BREAKING CHANGE:` footer. Squash merge; the PR title becomes the commit, and Release Please reads `feat` and `fix`. Add a commit body only when context is needed.
