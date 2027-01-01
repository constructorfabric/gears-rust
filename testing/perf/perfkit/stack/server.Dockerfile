# syntax=docker/dockerfile:1
# The tested server, as a release build. The build context is the root of the repository.
# Unlike testing/docker/cf-gears.Dockerfile, it keeps the build cache, so a small change does not rebuild everything.
# aws-lc-fips-sys needs Go on ARM
FROM rust:1.98.1-bookworm@sha256:93ce27a88655056a51dbdd8f5f2d7ddc071c7b0070fb288a37b5a285fc83971e AS builder
ARG CARGO_FEATURES
ARG CARGO_BUILD_JOBS=6
RUN apt-get update && \
    apt-get install -y --no-install-recommends cmake golang-go protobuf-compiler libprotobuf-dev && \
    rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY . .
RUN --mount=type=cache,id=gears-perf-target,target=/build/target \
    --mount=type=cache,id=gears-perf-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=gears-perf-git,target=/usr/local/cargo/git \
    cargo build --release --locked --bin cf-gears-example-server --features "$CARGO_FEATURES" && \
    cp target/release/cf-gears-example-server /cf-gears-example-server

FROM debian:13.8-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
RUN useradd -m -u 1000 app
COPY --from=builder /cf-gears-example-server /usr/local/bin/cf-gears-example-server
USER 1000
CMD ["cf-gears-example-server", "--config", "/config/config.yaml", "run"]
