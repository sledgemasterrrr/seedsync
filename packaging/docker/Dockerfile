# syntax=docker/dockerfile:1
#
# SeedSync Revamped image for amd64 and arm64. Build from the repository root:
#   docker build -f packaging/docker/Dockerfile -t seedsync .
#
# Ubuntu 26.04 LTS is the base because it ships lftp 4.9.3 (the oldest
# version SeedSync supports) and 7-Zip with its RAR plugin.

ARG RUST_VERSION=1
ARG NODE_VERSION=22

# ---- web UI ----
FROM node:${NODE_VERSION}-slim AS ui
WORKDIR /src/ui
COPY ui/package.json ui/package-lock.json ./
RUN npm ci --no-audit --no-fund
COPY ui/ ./
RUN npm run build

# ---- binary ----
FROM rust:${RUST_VERSION}-trixie AS build
WORKDIR /src
COPY . .
COPY --from=ui /src/ui/dist ui/dist
# Use the toolchain that comes with the image instead of installing the
# one rust-toolchain.toml names (plus its lint tools) again.
RUN rm -f rust-toolchain.toml \
 && cargo build --release --locked --bin seedsync \
 && cp target/release/seedsync /seedsync

# ---- runtime ----
FROM ubuntu:26.04

ARG VERSION=dev
LABEL org.opencontainers.image.title="SeedSync Revamped" \
      org.opencontainers.image.description="SeedSync rewritten in Rust: fast, self-healing sync from your seedbox" \
      org.opencontainers.image.source="https://github.com/sledgemasterrrr/seedsync" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.version="${VERSION}"

# lftp and ssh for the lftp engine, 7-Zip (with RAR) for extraction,
# nss_wrapper for `docker run --user`, tini to reap lftp's ssh children.
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
        ca-certificates lftp openssh-client 7zip 7zip-rar \
        libnss-wrapper tini \
 && rm -rf /var/lib/apt/lists/* \
 && (userdel --remove ubuntu 2>/dev/null || true) \
 && groupadd --gid 1000 seedsync \
 && useradd --uid 1000 --gid seedsync --home-dir /home/seedsync --create-home \
        --shell /usr/sbin/nologin seedsync \
 && mkdir -p /config /downloads /home/seedsync/.ssh \
 && chown seedsync:seedsync /config /downloads /home/seedsync/.ssh \
 && chmod 700 /home/seedsync/.ssh

COPY --from=build /seedsync /usr/local/bin/seedsync
COPY packaging/docker/entrypoint.sh /usr/local/bin/entrypoint.sh

# The container's own network is private, so the web UI listens on every
# address inside it; it is reached through the published port, and the
# login protects it.
ENV SEEDSYNC_CONFIG_DIR=/config \
    SEEDSYNC_BIND=0.0.0.0 \
    SEEDSYNC_DEFAULT_LOCAL_PATH=/downloads \
    HOME=/home/seedsync \
    PUID=1000 \
    PGID=1000 \
    UMASK=022 \
    LANG=C.UTF-8 \
    LC_ALL=C.UTF-8

VOLUME ["/config", "/downloads"]
EXPOSE 8800
HEALTHCHECK --interval=30s --timeout=10s --start-period=30s --retries=3 \
    CMD ["seedsync", "healthcheck"]
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/entrypoint.sh"]
CMD ["seedsync", "run"]
