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
4. Pull the geo image digests pinned in `demo.pod.yml` before creating the pod. The manifest pins the `linux/amd64` images and the volumes use local images only.

   ```sh
   awk '$1 == "reference:" && $2 ~ /^ghcr\.io\/jonerrr\/trainstatus-geo-/ { print $2 }' demo.pod.yml |
     xargs -r podman pull
   ```

   Each geo workflow publishes a `build-<run-id>-<attempt>` tag, and successful builds from `master` also update that package’s `latest`. To upgrade or roll back the demo, set the image manifest digests in `demo.pod.yml`, pull them, and recreate the pod. To run the demo with local geo builds, run `mise //geo:build` and set the two volume references to `localhost/trainstatus-geo-data:dev` and `localhost/trainstatus-geo-assets:dev`.

5. Pull or build the backend and frontend images (`mise build`) since `demo.pod.yml` uses `imagePullPolicy: Never`, then launch with `mise demo`. For an existing demo, stop and remove the old pod with `mise containers:down demo` first. That keeps its data volume.

### Local Development Setup

1. Clone the repository
2. Run `mise bootstrap --only tools,task` to install the tools and Git hooks.
3. Copy `dev.pod.yml.example` to `dev.pod.yml` if you want the optional Datadog Agent container for [telemetry](docs/telemetry.md#local-development).
4. Create `fnox.local.toml` in the repository root with your provider secrets as described in [Local secrets](#local-secrets).
   - Non-sensitive variables like `TRAINSTATUS_DATA_DIR` are already set in the root `mise.toml`. Put additional non-sensitive overrides from [backend configuration](backend/README.md#config) in `backend/mise.local.toml`.
5. Within the `backend/` directory, run `mise bootstrap packages` to install the required native build dependencies (CMake, pkg-config, protobuf compiler).
6. Build the geo images with `mise //geo:build`, or pull the pinned images as shown in [Production Setup](#production-setup).
7. Run `mise //geo:export` for local builds. If you pulled the pinned images, pass the two `reference` values from `demo.pod.yml` in order with `mise //geo:export <basemap-image> <glyph-image>`. Both commands export `basemap.pmtiles` and static glyphs into `geo/artifacts/`.
8. Start the backend and frontend with `mise dev`.

`mise containers:down` stops the dev pod and keeps its volumes. `mise reset` deletes that pod and its volumes, then creates them again. Both commands take an optional suffix, `dev` by default: `mise reset demo` targets the `trainstatus-demo` pod from `demo.pod.yml`.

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

Each task explicitly lists the secrets it needs. The backend dev tasks and fixture capture receive the provider credentials; tests, OpenAPI export, container build, and storage smoke receive `MTA_API_URL` (see [backend configuration](backend/README.md#config); tests and smoke fall back to `https://mta.invalid` without fnox). Dispatcher tasks do not pass secrets to other tasks, and secrets do not appear in your activated shell. Run `mise secrets ls` to inspect the available keys and task grants without printing their values.

Podman kube deployments continue to use `demo.configmap.yml` and, when needed, `dev.configmap.yml`. Fill those in separately using their example files; the mise fnox integration does not populate the configmaps or inject secrets into containers automatically.

### Checks

From the repository root:

- `hk check` — run checks and relevant tests on changed files
- `hk fix` — apply fixes without staging
- `mise run test` — backend tests and frontend unit tests
- `mise run smoke` — backend filesystem storage smoke (capture replay, HTTP, restart)
