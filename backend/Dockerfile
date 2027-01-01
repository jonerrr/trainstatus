FROM quay.io/hummingbird/rust:1-builder@sha256:bfd37fe80750e0a68320f04a437b97d7f0f41d32483d8144078983c92630356e AS build

ARG MTA_API_URL
ENV MTA_API_URL=${MTA_API_URL}
ENV PROTOC=/usr/bin/protoc

RUN dnf install -y cmake gawk gcc-c++ make pkgconf-pkg-config protobuf-compiler && dnf clean all

WORKDIR /src
COPY . .

RUN test -n "$MTA_API_URL" && cargo build --locked --release --bin backend

FROM quay.io/hummingbird/core-runtime:latest@sha256:d292dd0749d61c4c87bdaeac634ac3a7bdcde95fb1f394e8902ba325af523b19

COPY --from=build --chown=10001:10001 /src/target/release/backend /app/backend

WORKDIR /app
USER 10001:10001

ENTRYPOINT ["/app/backend"]
