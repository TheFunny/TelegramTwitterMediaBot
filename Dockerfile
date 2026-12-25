# ---------- build stage ----------
# Pinned rust:<version>-bookworm (full, not slim) ships the C toolchain needed
# by rusqlite's bundled SQLite, plus wget/unzip for the ffmpeg download.
# Pinning the exact version prevents an upstream Rust upgrade from keeping the
# Dockerfile hash unchanged (which would otherwise exact-hit a stale CI Cargo
# cache and wipe /build/target on every run); Dependabot keeps the pin current.
FROM rust:1.100.1-bookworm AS builder

ARG APP_NAME=telegram-twitter-media-bot
ARG TARGETARCH
# Prebuilt static ffmpeg (glibc-linked, includes libx264) for ugoira MP4
# encoding. Served from https://ffmpeg.martin-riedl.de (Cloudflare CDN,
# built on Debian 12 — glibc-compatible with the bookworm-slim runtime).
# johnvansickle.com throttles datacenter IPs and served garbage from GitHub
# runners.
#
# Pinned per target architecture instead of `/redirect/latest/`: the floating
# URL changes under every build and ships no sha256 sidecar, while each pair
# (zip + `<url>.sha256`) is verified on every run. To override, supply *both*
# FFMPEG_URL and FFMPEG_SHA256 build args; supplying only one fails loudly.
ARG FFMPEG_URL=
ARG FFMPEG_SHA256=

WORKDIR /build

# 1. Static ffmpeg first: only TARGETARCH and the two optional override ARGs
#    invalidate this layer, so a manifest or source edit never re-downloads it.
#    The zip contains a single `ffmpeg` binary at the root. `unzip -t` verifies
#    the archive before extraction so a bad download fails loudly here.
RUN set -eu; \
    if [ -n "$FFMPEG_URL" ] || [ -n "$FFMPEG_SHA256" ]; then \
        if [ -z "$FFMPEG_URL" ] || [ -z "$FFMPEG_SHA256" ]; then \
            echo "error: FFMPEG_URL and FFMPEG_SHA256 must be set together" >&2; \
            exit 1; \
        fi; \
        url="$FFMPEG_URL"; \
        sha256="$FFMPEG_SHA256"; \
    else \
        case "${TARGETARCH:-amd64}" in \
            amd64) \
                url="https://ffmpeg.martin-riedl.de/download/linux/amd64/1795205506_9.1/ffmpeg.zip"; \
                sha256="707d4fa675932cc310e39e1506ac9224049786119689e345fed1c453a8a0896e"; \
                ;; \
            arm64) \
                url="https://ffmpeg.martin-riedl.de/download/linux/arm64/1795204341_9.1/ffmpeg.zip"; \
                sha256="e42242dd20b01cf9fe6cff1902b6e5e72be07c2b551d95abc8f332cdb0ff7d86"; \
                ;; \
            *) \
                echo "error: unsupported TARGETARCH=$TARGETARCH (pass FFMPEG_URL and FFMPEG_SHA256)" >&2; \
                exit 1; \
                ;; \
        esac; \
    fi; \
    wget -q -O /tmp/ffmpeg.zip "$url"; \
    printf '%s  /tmp/ffmpeg.zip\n' "$sha256" > /tmp/ffmpeg.zip.sha256; \
    sha256sum -c /tmp/ffmpeg.zip.sha256; \
    rm -f /tmp/ffmpeg.zip.sha256; \
    unzip -tq /tmp/ffmpeg.zip; \
    unzip -q /tmp/ffmpeg.zip -d /usr/local/bin; \
    chmod +x /usr/local/bin/ffmpeg; \
    rm /tmp/ffmpeg.zip; \
    /usr/local/bin/ffmpeg -version >/dev/null

# 2. Build the release binary with BuildKit cache mounts for Cargo's registry
#    and incremental target/ artifacts. Because the mounts live outside the
#    image layers, bumping crate versions or updating a single crate in
#    Cargo.lock reuses the rest of the compiled dependencies instead of
#    recompiling from scratch.
#    - The rustc version marker wipes /build/target when the Rust builder
#      image upgrades the compiler so stale artifacts never accumulate unboundedly.
#    - `touch` ensures our own workspace .rs and compile-time embedded locale
#      .yml files are always newer than cached dep-info/artifacts in
#      /build/target (Cargo's mtime check).
#    - GIT_SHA is declared after COPY so commit changes never invalidate the
#      ffmpeg download layer; build.rs embeds it into the startup banner since
#      .git is excluded by .dockerignore.
#    - The finished binary is installed out of the ephemeral cache mount to
#      /usr/local/bin/xmedia-bot so the runtime stage can COPY it.
COPY Cargo.toml Cargo.lock ./
COPY crates/ ./crates/
ARG GIT_SHA=
RUN --mount=type=cache,id=cargo-registry-${TARGETARCH},target=/usr/local/cargo/registry \
    --mount=type=cache,id=cargo-target-${TARGETARCH},target=/build/target \
    set -eu; \
    rustc --version > /tmp/rustc-version; \
    if ! cmp -s /tmp/rustc-version /build/target/.rustc-version; then \
        find /build/target -mindepth 1 -delete; \
        cp /tmp/rustc-version /build/target/.rustc-version; \
    fi; \
    rm -f /tmp/rustc-version; \
    find crates -type f \( -name '*.rs' -o -name '*.yml' \) -exec touch {} +; \
    GIT_SHA="$GIT_SHA" cargo build --release --locked -p xmedia-bot; \
    install -m 0755 /build/target/release/xmedia-bot /usr/local/bin/xmedia-bot

# ---------- runtime stage ----------
FROM debian:bookworm-slim

# ARG scope is per-stage: re-declare for the label below.
ARG APP_NAME=telegram-twitter-media-bot

LABEL org.opencontainers.image.authors="admin@yoursfunny.top"
LABEL org.opencontainers.image.title="${APP_NAME}"

# Everything is copied in — no apt in the runtime stage. Privilege dropping is
# done by docker-entrypoint.sh with setpriv (util-linux, already in
# bookworm-slim), so no gosu needed. TLS is rustls (webpki-roots baked in,
# see Cargo.toml feature `rustls`/`rustls-tls`), so no system CA bundle or
# libssl are needed; the static ffmpeg only processes local files (all
# downloads go through reqwest).
COPY --from=builder /usr/local/bin/ffmpeg /usr/local/bin/ffmpeg

WORKDIR /app
COPY --from=builder /usr/local/bin/xmedia-bot /usr/local/bin/xmedia-bot
COPY docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh
RUN chown root:root /usr/local/bin/docker-entrypoint.sh \
    && chmod 0755 /usr/local/bin/docker-entrypoint.sh \
    && mkdir -p /app/data

# State lives in /app/data (SQLite task queue + chat state); mount a volume
# there to keep it across restarts. /app itself stays root:root so the
# unprivileged bot user can only write to /app/data.
ENTRYPOINT ["/usr/local/bin/docker-entrypoint.sh"]
CMD ["xmedia-bot"]
