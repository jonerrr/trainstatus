# Trajectories

Motion validity belongs to the backend, which builds and reconciles trajectory plans. The browser evaluates those plans and places render units on the supplied geometry.

## Wire format and evaluation

- `/api/v1/trajectories/{source}` carries columnar JSON with one row per trip (`id`, `route`, `shape`, `unit_count`, `length_m`, `motion_offsets`), shared route/color/shape dictionaries, and flattened `[t0, t1, a, b, c, d]` cubics relative to `motion.base_time` (`ETag` / `If-None-Match` validated on live reads). Time offsets are rounded to `1e-3` s (preserving `t1 > t0`); coefficients and `length_m` are rounded to `1e-2` m.
- `/api/v1/shapes/{source}?keys=...` serves immutable content-addressed geometry as delta-encoded quantized WGS84 coordinates (`coords_e7`, `1e-7` deg deltas) and EPSG:6538 cumulative millimeter distances (`distances_mm`, non-negative deltas). The backend caches pre-encoded JSON blocks per shape and splices them into the response envelope; `decodeShape` in the browser reconstructs flat WGS84 coordinates and meter distances and caches them across polls and time changes.
- Historical snapshots durably retain each referenced shape by source and content key before returning the trajectory response. Shape lookups can recover that geometry after memory eviction or restart without recalculating trajectories.
- The browser expands rail consists client-side from `unit_count` and `length_m` (`offset_m = (index + 0.5) * length_m`).
- Both evaluators use normalized `[t0,t1,a,b,c,d]` intervals. Position and velocity are continuous at ordinary joins; holds and outer endpoints have zero speed. Shared fixed vectors check agreement within `1e-7`.
- Markers follow the source polyline every frame. Cars derive positions independently from one head distance. Orientation comes from nearby shape points.

## Backend derivation

- Prediction-only updates evaluate the previous compatible plan at the snapshot's `committed_at` time (no wall-clock `Timestamp::now()` during derivation). Feasible replacements preserve distance and velocity; delayed targets brake to a hold. Impossible map arrivals are retimed later without changing passenger ETAs. Different shape identities reset continuity, while recent WGS84 GPS history is still merged across shape changes (filtered to located observations within `[at - 240s, at]`). If rolling ETAs put an estimate more than the backward-gap allowance behind the prior plan, continuity is discarded with a `BackwardGap` reason.
- Live derivation runs on `spawn_blocking`. Historical reads load [retained calls and GPS anchors](storage.md#read-a-historical-window) in a blocking task, then use a second blocking task for shape loading, geometry assembly, motion calculation and shape retention. This keeps synchronous cache misses and projection work off the async worker. Both paths share a sync byte-bounded `ShapeGeometry` cache (`optionally_get_with`, 128 MiB) and encoded shape cache (64 MiB). Settled historical trajectory snapshots (`at <= now - 6h`) are cached in a byte-bounded cache (128 MiB) for 1 hour; recent or future timestamps bypass the cache. Generic CRS projection and polyline helpers live in `crate::geometry` so `network/` and `sources/` do not depend on `trajectory/`.
- Bus sources use the newest accepted observation, age and cross-track checks, directed branch candidates and recent distinct fixes. A fix contradicting a previous synthetic target is accepted immediately.
- Stop geometry follows `stop_sequence`, including repeats and colocated stops. Ambiguous projections are omitted.
- GPS estimates compensate observation latency before bounded speed decay. A sole fix remains a valid stationary plan.
- Live and historical builders use the same lazy immutable `ShapeIndex` binding view. A run keeps its accepted asset when a provider reuses a shape name; another run may accept the replacement. Unresolved chains expose no stale/partial geometry. Historical route/stop descriptions remain latest retained descriptions.
- Persisted GPS history is full fidelity in indexed immutable pages. The bounded recent-fix window below belongs only to the motion estimator, not storage retention.

## Frontend display

`TripMarkers.svelte` passes each current table and the render time to `buildActiveVehiclesAtTime`, which evaluates the supplied motion directly. The browser retains no displayed speed and runs no display controller; live rendering uses the current time and historical rendering uses the selected time.

## Limits

Conservative defaults validated on synthetic cases only. They have **not** been tuned from production captures or a ride-along.

| Policy                                                  | Default                                                                                      |
| ------------------------------------------------------- | -------------------------------------------------------------------------------------------- |
| Accepted live GPS age / cross-track offset              | 120 s / 100 m                                                                                |
| Projection alternatives / corner consolidation          | 5 m / 5 m                                                                                    |
| Motion speed cap (bus / subway)                         | 30 m/s / 25 m/s                                                                              |
| GPS extrapolation                                       | Pair: at most 120 s / 1,000 m. Single-fix fallback: 30 s / 300 m                             |
| Motion estimator's recent fixes (not storage retention) | At most 8 observations per run within 240 s                                                  |
| GPS correction rejoin                                   | `continuity::reconcile` derivation time + 10 s; other intervals if that bridge is infeasible |

The subway ceiling rounds the 55 mph not-to-exceed speed from the [MTA speed and capacity review](https://www.mta.info/document/13046). Before treating limits as tuned, replay consecutive provider captures, profile full-network geometry and mobile frames, and compare GPS targets with later observations and a bus ride-along. Full-network heap/RSS and mobile frame cost remain unmeasured.

## Where it is tested

Backend, from `backend/`: `MTA_API_URL=https://mta.invalid cargo test --locked --lib trajectory::`

- [Long replays](../../backend/src/trajectory/tests/long_replay.rs) (inputs in [long-replays.json](../../backend/tests/fixtures/trajectory/long-replays.json)): handoff continuity, forward motion, speed bounds, prediction-only NJT progress.
- [GPS replays](../../backend/src/trajectory/tests/gps.rs) and [continuity tests](../../backend/src/trajectory/tests/continuity.rs): delayed and sparse fixes, holds, delayed arrivals.

Frontend, from `frontend/`: `pnpm test:unit src/lib/map` and `pnpm test:component src/lib/map`

- [Geometry tests](../../frontend/src/lib/map/trajectory.test.ts): decoded coordinates, bearings, car offsets, backend polynomial vectors.
- [Marker tests](../../frontend/src/lib/map/TripMarkers.svelte.test.ts): production MapLibre/deck.gl renderer, same-ID refreshes, transparent padding, historical time.
- [Lifecycle tests](../../frontend/src/lib/map/rendering.svelte.test.ts) and [polling tests](../../frontend/src/lib/map/trajectories.test.ts).

These suites establish reproducible behavior, not live fleet accuracy or mobile frame performance.
