FROM ghcr.io/pnpm/pnpm:12@sha256:e995993dd0438c025b50b4aa23206755956c391793a3ee3ad84afe34e843a881 AS pnpm
FROM quay.io/hummingbird/nodejs:26@sha256:78537919c68569c9b15218916d2cf7d72869f10ee176a9515089c1a8bd50cc64 AS runtime

FROM runtime AS base
COPY --from=pnpm /opt/pnpm /opt/pnpm
ENV PATH="/opt/pnpm:$PATH"

COPY --chown=65532:0 . /app
WORKDIR /app

FROM base AS prod-deps
RUN --mount=type=cache,id=pnpm-node,uid=65532,target=/var/cache/pnpm \
    pnpm install --store-dir /var/cache/pnpm --prod --frozen-lockfile

FROM base AS build
RUN --mount=type=cache,id=pnpm-node,uid=65532,target=/var/cache/pnpm \
    pnpm install --store-dir /var/cache/pnpm --frozen-lockfile
RUN pnpm run build

FROM runtime
ENV NODE_ENV=production
WORKDIR /app

COPY --from=build /app/package.json ./
COPY --from=prod-deps /app/node_modules ./node_modules
COPY --from=build /app/build ./build

USER 10001:10001
CMD ["node", "build"]
