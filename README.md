# Train Status

> [!WARNING]
> This is a work in progress. Some features are still missing/broken and breaking changes will occur.

The best website to check the status of your train (and bus).

If you'd like to try a hosted version of the API, you can read the [API Documentation](https://trainstat.us/api/docs). You can also host your own version using the prebuilt container images linked to this repository.

A realtime transit map is available at [trainstat.us/map](https://trainstat.us/map).

## Features

- Blazingly fast 😼😼😼😼
- Real-time alerts and arrivals for various transit agencies
- Works offline
- Installable as a PWA
- Shallow routing between modals so you never lose your place
- Shareable links for your trip
- Works on mobile and desktop
- No ads or tracking (your geolocation data never leaves your device)
- View transit data at a specific point in time
- Simple JSON API that you can use to develop your own applications.
- PMTiles + MLT basemap and static glyph hosting directly in the backend.

## Agencies Supported

| Agency     | Status |
| ---------- | ------ |
| MTA Subway | ✅     |
| MTA Bus    | ✅     |
| NJT Bus    | ✅     |
| NJT Rail   | 🚧     |
| LIRR       | 🚧     |
| MNR        | 🚧     |

- ✅: Complete
- ⚠️: Working on it
- 🚧: Not started yet

## Self Hosting

### Requirements

- Podman (Docker can be used, but mise tasks use podman)
- [mise](https://mise.jdx.dev/) (Required for local development)
- [BusTime API Key](https://register.developer.obanyc.com/)
- [NJT Developer Account](https://developer.njtransit.com/registration/register)

### Production Setup

1. Review and set the required environment variables listed in `backend/README.md` and `frontend/README.md`.
2. See `demo.pod.yml` for an example deployment with Traefik, the frontend, and the backend (serving `/api/map/basemap.pmtiles` and `/api/map/glyphs/`).
3. Copy `demo.configmap.yml.example` to `demo.configmap.yml` and fill in the required values.
4. Pull the compatible geo images before creating the pod, or build both locally with `mise //geo:build`.

   ```sh
   podman pull ghcr.io/jonerrr/trainstatus-geo-data:pmtiles-v1
   podman pull ghcr.io/jonerrr/trainstatus-geo-assets:sdf-v1
   ```

   The geo workflows publish these format tags when geo build inputs change on `master`. The demo's image volumes use local images only. The old Martin-era `:latest` images lack the PMTiles archive and generated glyphs.

5. Pull or build the backend and frontend images (`mise build`) since `demo.pod.yml` uses `imagePullPolicy: Never`, then launch with `mise demo`. For an existing demo, stop and remove the old pod with `mise containers:down demo` first. That keeps its data volume.

### Local Development Setup

1. Clone the repository
2. Run `mise bootstrap --only tools,task` to install the tools and Git hooks.
3. Copy `dev.pod.yml.example` to `dev.pod.yml` if you want the optional Datadog Agent container for [telemetry](#optional-telemetry).
4. Create `fnox.local.toml` in the repository root with your provider secrets as described in [Local secrets](#local-secrets).
   - Non-sensitive variables like `TRAINSTATUS_DATA_DIR` are already set in the root `mise.toml`. Put additional non-sensitive overrides from [backend configuration](backend/README.md#config) in `backend/mise.local.toml`.
5. Within the `backend/` directory, run `mise bootstrap packages` to install the required native build dependencies (CMake, pkg-config, protobuf compiler).
6. Pull the two geo image tags in [Production Setup](#production-setup) or build them locally with `mise //geo:build` (it will take a while).
7. Run `mise //geo:export` to export `basemap.pmtiles` and static glyphs into `geo/artifacts/`.
8. Start the backend and frontend with `mise dev`.

`mise containers:down` stops the dev pod and keeps its volumes. `mise reset` deletes that pod and its volumes, then creates them again. Both commands take an optional suffix, `dev` by default: `mise reset demo` targets the `trainstatus-demo` pod from `demo.pod.yml`.

For an existing PostgreSQL-era development setup, replace the local `dev.pod.yml` from `dev.pod.yml.example` (reapply optional telemetry settings), then run `mise containers:down` followed by `mise containers:up`. Starting an existing pod alone does not apply the new database-free definition. The old database volume is not used by the backend; local data now lives under `TRAINSTATUS_DATA_DIR`.

#### Local secrets

Local mise tasks use [fnox](https://fnox.jdx.dev/) through [mise's secrets integration](https://mise.jdx.dev/environments/secrets/fnox.html). fnox is included in the project's mise tools. Create a gitignored `fnox.local.toml` in the repository root with your own values:

```toml
[secrets]
MTA_API_URL = { default = "https://your-mta-api-host" }
TRAINSTATUS_MTA_OBA_API_KEY = { default = "your-bustime-api-key" }
TRAINSTATUS_NJT_USERNAME = { default = "your-njt-username" }
TRAINSTATUS_NJT_PASSWORD = { default = "your-njt-password" }
```

These `default` values are stored in plaintext. You can instead configure an [fnox provider](https://fnox.jdx.dev/) in the same local file for encrypted values or password-manager references.

Each task explicitly lists the secrets it needs. The backend dev tasks and fixture capture receive the provider credentials; tests, OpenAPI export, the container build, and the storage smoke command need `MTA_API_URL` because Rust embeds it at compile time (tests and smoke use `https://mta.invalid` without fnox). Dispatcher tasks do not pass secrets to other tasks, and secrets do not appear in your activated shell. Run `mise secrets ls` to inspect the available keys and task grants without printing their values.

Podman kube deployments continue to use `demo.configmap.yml` and, when needed, `dev.configmap.yml`. Fill those in separately using their example files; the mise fnox integration does not populate the configmaps or inject secrets into containers automatically.

#### Optional telemetry

The backend exports telemetry over OTLP. Configure a collector in your local `dev.pod.yml` and run:

1. Run `mise containers:up` (`mise containers:down` first if the pod exists; volumes are kept).
2. From `backend/`, run `mise run dev:telemetry` instead of the ordinary dev task.

The `dev.pod.yml.example` file includes a commented Datadog Agent configuration as an example. If you use it, copy `dev.configmap.yml.example` to the gitignored `dev.configmap.yml` and set `DD_API_KEY` (stored in plaintext; keep it private). Filter Datadog by `service:trainstatus-backend env:development`. See the [backend telemetry architecture](docs/architecture/backend.md#optional-telemetry) for details.

### Checks

From the repository root:

- `mise run check` — formatting, lint, and lock checks via hk
- `mise run test` — backend tests and frontend unit tests
- `mise run smoke` — backend filesystem storage smoke (capture replay, HTTP, restart)
