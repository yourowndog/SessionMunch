# syntax=docker/dockerfile:1.7
#
# Multi-stage build for the sessionmunch MCP server.
# Builder: rust:1.95-slim with the release binary cached against
#          BuildKit's cargo registry + target caches.
# Runtime: debian:bookworm-slim with a non-root `sessionmunch` user that
#          owns /data. CA certificates included for outgoing HTTPS (LLM
#          providers in M6+).
#
# The default final target builds the binary from source. Release automation and
# CI can target the prebuilt runtime stages after downloading native release
# artifacts, avoiding duplicate Rust compiles in Docker jobs.

FROM rust:1.95-slim-bookworm AS builder
WORKDIR /work
RUN apt-get update \
 && apt-get install -y --no-install-recommends pkg-config build-essential curl ca-certificates \
 && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock rust-toolchain.toml deny.toml ./
COPY crates ./crates
# `evals/` is a workspace member (off-tree A/B harness, not shipped
# in the image — but Cargo refuses to parse the workspace manifest
# if a declared member doesn't exist on disk). Copy the dir so the
# manifest resolves; `-p sessionmunch-cli` keeps the binary build narrow.
COPY evals ./evals
# `docs/logo*.png` are include_bytes!'d by sessionmunch-web's static
# routes at compile time, so they must be in the build context.
COPY docs ./docs
# The hook scripts are compiled into the binary by sessionmunch-cli's build.rs.
COPY hooks ./hooks
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/work/target \
    cargo build --locked --release -p sessionmunch-cli \
 && cp target/release/sessionmunch /usr/local/bin/sessionmunch

FROM debian:bookworm-slim AS runtime-base
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 1000 --user-group --home-dir /data \
         --shell /usr/sbin/nologin sessionmunch \
 && mkdir -p /data \
 && chown -R sessionmunch:sessionmunch /data
# Lifecycle-hook scripts bundled into the image so docker-only users
# can `sessionmunch setup-agent` without needing a repo checkout. The
# scripts live on a path scanned by `install_hooks::resolve_hooks_dir`
# (and by `setup-agent`).
COPY hooks /usr/local/share/sessionmunch/hooks
ENV SESSIONMUNCH_DATA_DIR=/data
# Allow Docker Desktop's host alias by default so the macOS wrapper's
# thin-client commands — which reach the loopback-published server from a
# one-shot helper container via host.docker.internal — aren't rejected by the
# Host-header DNS-rebinding guard (issue #107). This widens only the *image*
# default; native (non-Docker) installs keep the loopback-only default, and
# exposed/homelab deployments still set their own `SESSIONMUNCH_ALLOWED_HOSTS`,
# which replaces this value entirely.
ENV SESSIONMUNCH_ALLOWED_HOSTS="localhost,127.0.0.1,::1,host.docker.internal"
# Tell the server it is containerised, so the unauthenticated-bind guard in
# `serve` knows the `0.0.0.0` bind below is a namespace requirement rather
# than evidence of network exposure (issue #407). `/.dockerenv` covers Docker
# and `/run/.containerenv` covers Podman; this makes the signal explicit and
# runtime-independent.
ENV SESSIONMUNCH_IN_CONTAINER=1
WORKDIR /data
EXPOSE 49374
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
    CMD ["/usr/local/bin/sessionmunch", "status"]
ENTRYPOINT ["/usr/local/bin/sessionmunch"]
CMD ["serve", "--transport", "http", "--bind", "0.0.0.0:49374", "--enable-web"]

FROM runtime-base AS runtime-prebuilt-amd64
COPY --chmod=0755 dist/docker/sessionmunch-linux-x86_64/sessionmunch /usr/local/bin/sessionmunch
USER sessionmunch

FROM runtime-base AS runtime-prebuilt-arm64
COPY --chmod=0755 dist/docker/sessionmunch-linux-aarch64/sessionmunch /usr/local/bin/sessionmunch
USER sessionmunch

FROM runtime-base AS runtime-source
COPY --from=builder /usr/local/bin/sessionmunch /usr/local/bin/sessionmunch
USER sessionmunch
