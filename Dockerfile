# syntax=docker/dockerfile:1.7

ARG RUST_VERSION=1.99
ARG ALPINE_VERSION=3.21

FROM rust:${RUST_VERSION}-alpine AS builder

WORKDIR /src

RUN apk add --no-cache musl-dev perl make

COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY benches ./benches

# Strip local build path references from generated binaries for reproducibility.
ENV RUSTFLAGS="--remap-path-prefix=/src=/build --remap-path-prefix=/usr/local/cargo=/cargo --remap-path-prefix=/usr/local/rustup=/rustup"

RUN cargo build --release --locked --bin registrator \
    && cp target/release/registrator /tmp/registrator \
    && chmod 0755 /tmp/registrator

FROM alpine:${ALPINE_VERSION} AS runtime

RUN apk add --no-cache ca-certificates \
    && addgroup -S registrator \
    && adduser -S -D -H -G registrator registrator

COPY --from=builder /tmp/registrator /bin/registrator
COPY LICENSE NOTICE /usr/share/licenses/registrator-rust/

LABEL org.opencontainers.image.title="registrator-rust" \
      org.opencontainers.image.description="Independent native Rust service registry bridge for Docker containers (compatible with gliderlabs/registrator)" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.source="https://github.com/pintortiedt926-cyber/registrator-rust"

# Run as non-root with a restricted Docker socket proxy or pass `--group-add <docker-sock-gid>`
# when mounting /var/run/docker.sock:/tmp/docker.sock directly (avoid --privileged).
USER registrator:registrator

ENTRYPOINT ["/bin/registrator"]
