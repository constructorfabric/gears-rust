# syntax=docker/dockerfile:1
# The clients of the test of connected tenants, as one static program without an operating system.
# The same Rust image as in perfkit/stack/server.Dockerfile: it is on the computer anyway.
FROM rust:1.98.1-bookworm@sha256:93ce27a88655056a51dbdd8f5f2d7ddc071c7b0070fb288a37b5a285fc83971e AS builder
RUN apt-get update && apt-get install -y --no-install-recommends musl-tools && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN --mount=type=cache,id=te-clients-target,target=/build/target \
    --mount=type=cache,id=te-clients-registry,target=/usr/local/cargo/registry \
    target="$(uname -m)-unknown-linux-musl" && rustup target add "$target" && \
    cargo build --release --locked --target "$target" && cp "target/$target/release/te-clients" /te-clients

FROM scratch
COPY --from=builder /te-clients /te-clients
USER 1000
ENTRYPOINT ["/te-clients"]
