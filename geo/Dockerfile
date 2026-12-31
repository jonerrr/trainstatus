FROM debian:bookworm-slim@sha256:734a72b3d6142a71993b4bc580ca01d8ca687f77a2c422d96a961d3376b179bc AS osm-data

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    wget \
    osmium-tool \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build

RUN --mount=type=cache,id=osm-pbf-cache,target=/var/cache/osm-pbfs \
    set -eux; \
    for url in \
    https://download.geofabrik.de/north-america/us/new-york-latest.osm.pbf \
    https://download.geofabrik.de/north-america/us/new-jersey-latest.osm.pbf \
    https://download.geofabrik.de/north-america/us/pennsylvania-latest.osm.pbf \
    https://download.geofabrik.de/north-america/us/connecticut-latest.osm.pbf; do \
    file="$(basename "${url}")"; \
    if [ ! -s "/var/cache/osm-pbfs/${file}" ]; then \
    wget -O "/var/cache/osm-pbfs/${file}" "${url}"; \
    fi; \
    done; \
    osmium merge \
    /var/cache/osm-pbfs/new-york-latest.osm.pbf \
    /var/cache/osm-pbfs/new-jersey-latest.osm.pbf \
    /var/cache/osm-pbfs/pennsylvania-latest.osm.pbf \
    /var/cache/osm-pbfs/connecticut-latest.osm.pbf \
    -o /build/merged.osm.pbf

FROM ghcr.io/onthegomap/planetiler:latest@sha256:65250c408ad4ec576510284663a00d469cf69faf4ed91e08f0bf1450d60743f0 AS planetiler-builder

WORKDIR /data
COPY --from=osm-data /build/merged.osm.pbf /data/merged.osm.pbf

RUN --mount=type=cache,id=planetiler-sources-cache,target=/data/sources \
    --mount=type=cache,id=planetiler-tmp-cache,target=/tmp/planetiler \
    --mount=type=bind,source=config.properties,target=/data/config.properties,ro \
    java -Xmx4g -cp "/app/resources:/app/classes:/app/libs/*" com.onthegomap.planetiler.Main --config=/data/config.properties

FROM scratch

COPY --from=planetiler-builder /data/basemap.pmtiles /basemap.pmtiles
