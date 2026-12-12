# Mercury gateway — multi-stage build.
# Builder: pinned Rust toolchain matching the development host (rustc 1.100.1).
# Runtime: Debian slim with only the gateway binary, CA roots (for outbound
# provider calls), and curl for the HEALTHCHECK probe. The gateway binary runs
# unprivileged as `mercury` (uid 10001); state lives in the /data volume.
FROM rust:1.100.1-bookworm AS builder
# Build scripts in the dependency graph shell out to cmake/pkg-config.
RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake pkg-config \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p hermes-gateway \
    && cp target/release/hermes-gateway /usr/local/bin/hermes-gateway

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
RUN groupadd --system mercury \
    && useradd --system --gid mercury --uid 10001 \
        --home-dir /home/mercury --create-home mercury
COPY --from=builder /usr/local/bin/hermes-gateway /usr/local/bin/hermes-gateway

# Env-based bind config (explicit --host/--port/--data-dir flags still win).
# The gateway refuses non-loopback binds without --allow-remote plus TLS
# cert/key flags, so the default stays loopback-only inside the container;
# see docker-compose.yml and crates/gateway/README.md before publishing ports.
ENV HERMES_RUST_GATEWAY_HOST=127.0.0.1 \
    HERMES_RUST_GATEWAY_PORT=8000 \
    HERMES_RUST_DATA_DIR=/data \
    HERMES_RUST_DRAIN_TIMEOUT_SECS=25 \
    HOME=/home/mercury
RUN mkdir -p /data && chown mercury:mercury /data
USER mercury
WORKDIR /data
VOLUME ["/data"]
EXPOSE 8000
# /health is the gateway's existing readiness route. It answers 200 only when
# the profile is ready (503 while draining/degraded), so this probe doubles
# as a readiness check, not just a liveness check. The probe is plain HTTP
# to loopback: override or disable it in TLS deployments
# (--allow-remote --tls-*), where the listener cannot answer it.
HEALTHCHECK --interval=30s --timeout=5s --start-period=30s --retries=3 \
    CMD curl -fsS "http://127.0.0.1:${HERMES_RUST_GATEWAY_PORT:-8000}/health" >/dev/null || exit 1
ENTRYPOINT ["hermes-gateway"]
