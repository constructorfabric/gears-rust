# Generalized multi-stage build for one OoP gear image.
#
# One image per gear via build args: an OoP gear compiles only its own crate +
# SDK/client deps (resolution is REST, not in-process linking), not the full gear
# set.
#
# The per-gear recipe (package, binary, features, config, port) lives in
# deploy/components.yaml, fed to this Dockerfile by
# .github/workflows/publish-artifacts.yml — add a gear there, not here.
#
# Build by hand:
#   docker build -f deploy/docker/oop-gear.Dockerfile \
#     --build-arg GEAR_PACKAGE=hello \
#     --build-arg GEAR_BIN=hello-oop \
#     --build-arg GEAR_FEATURES="oop_module k8s-auth otel k8s-openapi/latest" \
#     --build-arg GEAR_CONFIG=config/oop-hello.yaml \
#     -t ghcr.io/constructorfabric/hello:1.0.0 .

# ---------------------------------------------------------------------------
# Stage 1: Builder
# ---------------------------------------------------------------------------
FROM rust:1.98.1-bookworm@sha256:93ce27a88655056a51dbdd8f5f2d7ddc071c7b0070fb288a37b5a285fc83971e AS builder

# Cargo package (crate) name, e.g. "hello".
ARG GEAR_PACKAGE
# Binary target name within the package, e.g. "hello-oop".
ARG GEAR_BIN
# Space-separated features for the Profile 3 OoP chart configuration.
ARG GEAR_FEATURES="oop_module k8s-auth otel k8s-openapi/latest"
# BUILD_PROFILE: "release" (default) or "dev" (fast compile).
ARG BUILD_PROFILE=release

# protobuf-compiler is required by prost-build (gRPC / directory protos).
RUN apt-get update && \
    apt-get install -y --no-install-recommends cmake protobuf-compiler libprotobuf-dev && \
    rm -rf /var/lib/apt/lists/*

WORKDIR /build

# Copy the full workspace context (.dockerignore trims target/, .git/, logs/).
COPY . .

RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,target=/build/target,sharing=locked \
    set -eux; \
    RELEASE_FLAG=""; OUTPUT_DIR="debug"; \
    if [ "$BUILD_PROFILE" = "release" ]; then RELEASE_FLAG="--release"; OUTPUT_DIR="release"; fi; \
    if [ -n "$GEAR_FEATURES" ]; then \
      cargo build $RELEASE_FLAG --features "$GEAR_FEATURES" \
        --bin "$GEAR_BIN" --package "$GEAR_PACKAGE"; \
    else \
      cargo build $RELEASE_FLAG \
        --bin "$GEAR_BIN" --package "$GEAR_PACKAGE"; \
    fi; \
    cp "/build/target/$OUTPUT_DIR/$GEAR_BIN" /tmp/gear

# ---------------------------------------------------------------------------
# Stage 2: Runtime
# ---------------------------------------------------------------------------
FROM debian:13.8-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

# Default gear config baked into the image; override by mounting a ConfigMap
# over /app/config/gear.yaml in Kubernetes.
ARG GEAR_CONFIG=config/oop-hello.yaml
# OoP REST + probes port; must match the gear's oop_http.listen_addr /
# chart service.port
ARG GEAR_PORT=9091

RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates && \
    rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY --from=builder /tmp/gear /app/gear
COPY --from=builder /build/${GEAR_CONFIG} /app/config/gear.yaml

# OoP REST + probes port (matches oop_http.listen_addr / chart service.port).
EXPOSE ${GEAR_PORT}

# Writable runtime state dir (non-root user has no home).
ENV APP__SERVER__HOME_DIR=/app/data

RUN useradd -U -u 1000 appuser && \
    mkdir -p /app/data && \
    chown -R 1000:1000 /app
USER 1000

CMD ["/app/gear", "--config", "/app/config/gear.yaml"]
