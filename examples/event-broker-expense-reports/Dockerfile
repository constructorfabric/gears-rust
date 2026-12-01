# The one image every Rust process of the expense-reports example runs from:
# flight-control, cluster-oop, the event broker, the policy process and the
# reports service, plus the page the reports api serves. One cargo invocation
# builds the five binaries with one set of dependency features, and each
# Compose service picks its binary by `command` (compose.yaml).
#
# Build context: the repository root (compose.yaml does this).
# Dockerfile.dockerignore next to this file replaces the repository's
# .dockerignore for this build and keeps target/, node_modules, dist, .env
# files, keys and certificates out of the context at any depth, so no local
# secret or certificate reaches a layer. Configuration and the local CA are
# mounted at run time; the image holds neither.

# The page: index.html and app.js (ui/vite.config.js).
FROM node:22.23.4-bookworm-slim@sha256:5ec23b7c622b00547753bc6ffd78085dd868a68aeb41c8e0a1418f033e13d96d AS ui

WORKDIR /ui
COPY examples/event-broker-expense-reports/ui/package.json examples/event-broker-expense-reports/ui/package-lock.json ./
RUN npm ci
COPY examples/event-broker-expense-reports/ui/index.html examples/event-broker-expense-reports/ui/vite.config.js ./
COPY examples/event-broker-expense-reports/ui/src ./src
RUN npm run build

# The five binaries. `--no-default-features` drops flight-control's default
# `static-authn`, which accepts any bearer; flight-control and the broker are
# built with the OIDC plugin instead.
FROM rust:1.98.1-bookworm@sha256:93ce27a88655056a51dbdd8f5f2d7ddc071c7b0070fb288a37b5a285fc83971e AS builder

# protobuf-compiler is required by prost-build (gRPC / directory protos).
RUN apt-get update && \
    apt-get install -y --no-install-recommends cmake protobuf-compiler libprotobuf-dev && \
    rm -rf /var/lib/apt/lists/*

WORKDIR /build
COPY . .

# The cache mounts keep the cargo registry and the target dir across builds;
# the binaries are copied out of the target mount before it is unmounted. The
# target mount has its own id: cargo trusts a cached artifact newer than its
# sources, so one shared with images built from another checkout of the
# repository could hand this build a crate compiled from different sources.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=event-broker-expense-reports-target,target=/build/target,sharing=locked \
    set -eux; \
    cargo build --locked --release -p cf-gears-flight-control -p cf-gears-cluster -p cf-gears-event-broker-server -p event-broker-expense-reports-policy -p event-broker-expense-reports-service --bin flight-control --bin cluster-oop --bin cf-gears-event-broker-server --bin event-broker-expense-reports-policy --bin event-broker-expense-reports-service --no-default-features --features cf-gears-flight-control/oidc-authn,cf-gears-event-broker-server/oidc-authn; \
    mkdir /out; \
    cp target/release/flight-control target/release/cluster-oop \
       target/release/cf-gears-event-broker-server \
       target/release/event-broker-expense-reports-policy \
       target/release/event-broker-expense-reports-service /out/

FROM debian:13.7-slim@sha256:62bd423aeee912639ca8ee681c2b762cb3e25137e0a92b20be455898a9f034ad

# curl runs the Compose healthchecks.
RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates curl && \
    rm -rf /var/lib/apt/lists/*

# /data is every process's home directory (APP__SERVER__HOME_DIR); a named
# volume mounted there starts with this owner.
RUN useradd -U -u 1000 appuser && \
    mkdir -p /data && \
    chown 1000:1000 /data

COPY --from=builder /out/ /app/
COPY --from=ui /ui/dist/index.html /ui/dist/app.js /app/ui/

USER 1000
WORKDIR /app
