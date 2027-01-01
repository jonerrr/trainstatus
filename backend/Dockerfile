FROM quay.io/hummingbird/rust:1-builder@sha256:ae07b9e15a0811ff0c348d358c8666278c5f55f4a6b7ef1a6313ea47c3795928 AS build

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
