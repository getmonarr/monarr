# syntax=docker/dockerfile:1.7

ARG RUST_VERSION=1.99.1

FROM --platform=$BUILDPLATFORM rust:${RUST_VERSION}-bookworm AS ui-toolchain

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add wasm32-unknown-unknown

# SHA-256-pinned prebuilt wasm-bindgen-cli 0.2.130 (matches crates/monarr-ui/Cargo.toml),
# Binaryen version_134.a (wasm-opt/wasm-split), and static musl sccache v0.21.0
# from official GitHub release assets — always executed natively on $BUILDPLATFORM.
RUN set -eux; \
    arch="$(uname -m)"; \
    case "$arch" in \
        x86_64) \
            wb_arch="x86_64-unknown-linux-musl"; \
            wb_sha="9687f3bb551b9f66f37ed32a40d7913a00f7962db653054e56857bc306c3227f"; \
            bn_arch="x86_64-linux"; \
            bn_sha="1d36402f83ccef82f7d53ed5cc4a1f55b73b4e9e141e469397cdcdc33d46f6dd"; \
            sc_arch="x86_64-unknown-linux-musl"; \
            sc_sha="178e37c0b0d48f8f95f72b6ea9e1f2c1327be93822dc98de36d25c851dc65c80"; \
            ;; \
        aarch64|arm64) \
            wb_arch="aarch64-unknown-linux-musl"; \
            wb_sha="99ffc93ce80081b91632e2b539b782821a8f3439ab0fddc645287462b2f55d3d"; \
            bn_arch="aarch64-linux"; \
            bn_sha="9dee1c7735f4aaff2a18bd62b6087147f49dff66e709de436ffa7560a208c4df"; \
            sc_arch="aarch64-unknown-linux-musl"; \
            sc_sha="3665b29aa28a6bf40eb13cbc559a0597822d3cf6c868015de1dacd8372266918"; \
            ;; \
        *) echo "Unsupported builder arch: $arch" >&2; exit 1 ;; \
    esac; \
    curl -fsSL "https://github.com/wasm-bindgen/wasm-bindgen/releases/download/0.2.130/wasm-bindgen-0.2.130-${wb_arch}.tar.gz" -o /tmp/wb.tgz; \
    echo "${wb_sha}  /tmp/wb.tgz" | sha256sum -c -; \
    tar -xzf /tmp/wb.tgz -C /usr/local/bin --strip-components=1 "wasm-bindgen-0.2.130-${wb_arch}/wasm-bindgen"; \
    curl -fsSL "https://github.com/WebAssembly/binaryen/releases/download/version_134.a/binaryen-version_134.a-${bn_arch}.tar.gz" -o /tmp/binaryen.tgz; \
    echo "${bn_sha}  /tmp/binaryen.tgz" | sha256sum -c -; \
    tar -xzf /tmp/binaryen.tgz -C /usr/local/bin --strip-components=2 \
        "binaryen-version_134.a/bin/wasm-opt" \
        "binaryen-version_134.a/bin/wasm-split"; \
    curl -fsSL "https://github.com/mozilla/sccache/releases/download/v0.21.0/sccache-v0.21.0-${sc_arch}.tar.gz" -o /tmp/sccache.tgz; \
    echo "${sc_sha}  /tmp/sccache.tgz" | sha256sum -c -; \
    tar -xzf /tmp/sccache.tgz -C /usr/local/bin --strip-components=1 "sccache-v0.21.0-${sc_arch}/sccache"; \
    chmod 0755 /usr/local/bin/wasm-bindgen /usr/local/bin/wasm-opt /usr/local/bin/wasm-split /usr/local/bin/sccache; \
    rm -f /tmp/wb.tgz /tmp/binaryen.tgz /tmp/sccache.tgz; \
    wasm-bindgen --version; \
    wasm-opt --version; \
    wasm-split --version; \
    sccache --version

FROM --platform=$BUILDPLATFORM ui-toolchain AS ui-builder

WORKDIR /src

COPY scripts/build_ui_wasm.sh scripts/monarr_css.rs scripts/monarr_js.rs scripts/monarr_wasm.rs scripts/
COPY crates/monarr-ui crates/monarr-ui
COPY crates/monarr-web/src/ui/dist.files crates/monarr-web/src/ui/shell.js crates/monarr-web/src/ui/globe.js crates/monarr-web/src/ui/player.js crates/monarr-web/src/ui/reader.js crates/monarr-web/src/ui/backlog.js crates/monarr-web/src/ui/workflows.js crates/monarr-web/src/ui/

RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=monarr-sccache,target=/sccache,sharing=locked \
    --mount=type=cache,id=monarr-target-wasm,target=/target-wasm,sharing=locked \
    --mount=type=cache,id=monarr-target-xtask,target=/target-xtask,sharing=locked \
    chmod +x scripts/build_ui_wasm.sh \
    && export RUSTC_WRAPPER=sccache SCCACHE_DIR=/sccache SCCACHE_CACHE_SIZE=4G CARGO_INCREMENTAL=0 \
    && MONARR_HOST_TARGET_DIR=/target-xtask CARGO_TARGET_DIR=/target-wasm ./scripts/build_ui_wasm.sh --skip-xtask-bundle \
    && sccache --show-stats \
    && (sccache --stop-server >/dev/null 2>&1 || true)

FROM rust:${RUST_VERSION}-bookworm AS toolchain

ARG TARGETARCH

RUN apt-get update && apt-get install -y --no-install-recommends \
    binutils \
    ca-certificates \
    curl \
    file \
    musl-tools \
    tzdata \
    && rm -rf /var/lib/apt/lists/*

RUN case "${TARGETARCH:-$(dpkg --print-architecture)}" in \
      amd64) rustup target add x86_64-unknown-linux-musl ;; \
      arm64) rustup target add aarch64-unknown-linux-musl ;; \
      *) echo "ERROR: unsupported TARGETARCH '${TARGETARCH:-unknown}'" >&2; exit 1 ;; \
    esac

RUN set -eux; \
    arch="$(uname -m)"; \
    case "$arch" in \
        x86_64) \
            sc_arch="x86_64-unknown-linux-musl"; \
            sc_sha="178e37c0b0d48f8f95f72b6ea9e1f2c1327be93822dc98de36d25c851dc65c80"; \
            ;; \
        aarch64|arm64) \
            sc_arch="aarch64-unknown-linux-musl"; \
            sc_sha="3665b29aa28a6bf40eb13cbc559a0597822d3cf6c868015de1dacd8372266918"; \
            ;; \
        *) echo "Unsupported builder arch: $arch" >&2; exit 1 ;; \
    esac; \
    curl -fsSL "https://github.com/mozilla/sccache/releases/download/v0.21.0/sccache-v0.21.0-${sc_arch}.tar.gz" -o /tmp/sccache.tgz; \
    echo "${sc_sha}  /tmp/sccache.tgz" | sha256sum -c -; \
    tar -xzf /tmp/sccache.tgz -C /usr/local/bin --strip-components=1 "sccache-v0.21.0-${sc_arch}/sccache"; \
    chmod 0755 /usr/local/bin/sccache; \
    rm -f /tmp/sccache.tgz; \
    sccache --version

FROM toolchain AS builder

ARG TARGETARCH
ARG MONARR_FEATURES=full
ARG MONARR_GIT_SHA=
ARG MONARR_BUILD_UTC=
ARG SOURCE_DATE_EPOCH=

WORKDIR /src

COPY Cargo.toml Cargo.lock monarr.example.toml ./
COPY docs/MCP_AND_API_AGENT_GUIDE.md docs/MCP_AND_API_AGENT_GUIDE.md
COPY brand brand
COPY site site
COPY crates crates
COPY bin bin
COPY --from=ui-builder /src/crates/monarr-web/src/ui/dist crates/monarr-web/src/ui/dist

RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=monarr-sccache,target=/sccache,sharing=locked \
    --mount=type=cache,id=monarr-target-bin-musl,target=/target,sharing=locked \
    sh -eu -c ' \
      mkdir -p /out; \
      export CARGO_TARGET_DIR=/target; \
      export RUSTC_WRAPPER=sccache SCCACHE_DIR=/sccache SCCACHE_CACHE_SIZE=4G CARGO_INCREMENTAL=0; \
      cargo run --locked --quiet -p xtask -- bundle; \
      case "${TARGETARCH:-$(dpkg --print-architecture)}" in \
        amd64) \
          MUSL_TARGET="x86_64-unknown-linux-musl"; \
          export CC_x86_64_unknown_linux_musl=musl-gcc; \
          export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc; \
          ;; \
        arm64) \
          MUSL_TARGET="aarch64-unknown-linux-musl"; \
          export CC_aarch64_unknown_linux_musl=musl-gcc; \
          export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc; \
          ;; \
        *) echo "ERROR: unsupported TARGETARCH" >&2; exit 1 ;; \
      esac; \
      export RUSTFLAGS="${RUSTFLAGS:+${RUSTFLAGS} }-C target-feature=+crt-static -C relocation-model=static"; \
      if [ -n "${MONARR_GIT_SHA}" ]; then export MONARR_GIT_SHA; else unset MONARR_GIT_SHA; fi; \
      if [ -n "${MONARR_BUILD_UTC}" ]; then \
        export MONARR_BUILD_UTC; \
      elif [ -n "${SOURCE_DATE_EPOCH}" ]; then \
        export SOURCE_DATE_EPOCH; \
        MONARR_BUILD_UTC="$(date -u -d "@${SOURCE_DATE_EPOCH}" +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || echo "epoch:${SOURCE_DATE_EPOCH}")"; \
        export MONARR_BUILD_UTC; \
      else \
        MONARR_BUILD_UTC="$(date -u +%Y-%m-%dT%H:%M:%SZ)"; \
        export MONARR_BUILD_UTC; \
      fi; \
      if [ -z "${MONARR_FEATURES}" ] || [ "${MONARR_FEATURES}" = "none" ]; then \
        cargo build --release --locked --target "${MUSL_TARGET}" --no-default-features --bin monarr; \
      else \
        cargo build --release --locked --target "${MUSL_TARGET}" --no-default-features --features "${MONARR_FEATURES}" --bin monarr; \
      fi; \
      sccache --show-stats; \
      (sccache --stop-server >/dev/null 2>&1 || true); \
      cp "/target/${MUSL_TARGET}/release/monarr" /out/monarr; \
      chmod 0755 /out/monarr; \
      file_desc="$(file /out/monarr)"; \
      echo "Built container binary: ${file_desc}"; \
      case "${file_desc}" in \
        *ELF*statically\ linked*) ;; \
        *) echo "ERROR: expected pure static musl ELF without PT_INTERP, got: ${file_desc}" >&2; exit 1 ;; \
      esac; \
      if readelf -l /out/monarr | grep -q INTERP; then \
        echo "ERROR: /out/monarr unexpectedly carries a dynamic ELF PT_INTERP segment" >&2; \
        exit 1; \
      fi; \
      sha256sum /out/monarr | cut -c1-64 > /out/monarr.sha256 \
    '

# The networkless NAS worker reuses the exact same binary as the daemon.
# Its statically linked worker and health check need no shell or helper programs.
FROM scratch AS usenet-worker
COPY --from=builder --chmod=0755 /out/monarr /usr/local/bin/monarr
ENV TOKIO_WORKER_THREADS=1 TMPDIR=/jobs
USER 1000:1000
WORKDIR /jobs
ENTRYPOINT ["/usr/local/bin/monarr", "usenet-worker"]

# Only public trust roots, time-zone data and empty writable directories
# cross this stage. No builder package or interpreter is copied wholesale.
# Keep a fresh /data root-owned so container-init can set a custom PUID.
# The entrypoint preserves the ownership of non-root bind mounts.
FROM toolchain AS native-layout
RUN install -d /rootfs/etc/ssl/certs /rootfs/usr/share /rootfs/opt/monarr-models \
    && install -d -m 1777 /rootfs/tmp \
    && install -d -o 1000 -g 1000 -m 0700 /rootfs/config /rootfs/config/staging \
    && install -d -o 0 -g 0 -m 0755 /rootfs/data \
    && cp /etc/ssl/certs/ca-certificates.crt /rootfs/etc/ssl/certs/ \
    && cp -a /usr/share/zoneinfo /rootfs/usr/share/ \
    && cp -L /usr/share/zoneinfo/UTC /rootfs/etc/localtime

# Opt in with --target runtime-native. The normal runtime remains the last
# stage for hardware encoders, optional host integrations and older kernels.
FROM scratch AS runtime-native
ARG MONARR_VERSION=0.1.3
ARG MONARR_GIT_SHA=""
LABEL org.opencontainers.image.title="Monarr" \
      org.opencontainers.image.description="Static Monarr with built-in media workers" \
      org.opencontainers.image.source="https://github.com/getmonarr/monarr" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0" \
      org.opencontainers.image.version="${MONARR_VERSION}" \
      org.opencontainers.image.revision="${MONARR_GIT_SHA}"
COPY --from=native-layout /rootfs/ /
COPY --from=builder --chmod=0755 /out/monarr /usr/local/bin/monarr
COPY --from=builder --chmod=0444 /out/monarr.sha256 /usr/local/share/monarr.sha256
ENV PUID=1000 PGID=1000 UMASK=077 TZ=UTC HOME=/config \
    PATH=/usr/local/bin TMPDIR=/tmp \
    MONARR_DATA_DIR=/config MONARR_CONFIG=/config/monarr.toml \
    MONARR_BIND=0.0.0.0:8787 MONARR_ENABLE_MCP_HTTP=false \
    MONARR_WHISPER_MODELS=/opt/monarr-models MONARR_VAULT_KEY_FILE=/config/vault.key \
    MIMALLOC_PURGE_DELAY=0 MIMALLOC_PURGE_DECOMMITS=1 MIMALLOC_ARENA_EAGER_COMMIT=0
WORKDIR /config
EXPOSE 8787
VOLUME ["/config", "/data"]
STOPSIGNAL SIGTERM
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
  CMD ["/usr/local/bin/monarr", "healthcheck"]
ENTRYPOINT ["/usr/local/bin/monarr", "container-init"]
CMD ["serve"]

FROM debian:bookworm-slim AS runtime-base

# Optional native post-processing. Runtime activation also needs explicit
# [usenet.processing] settings and an available isolation mechanism.
ARG MONARR_USENET_SANDBOX=false
ARG MONARR_FFMPEG=true
ENV DEBIAN_FRONTEND=noninteractive

RUN set -eux; \
    apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates \
      tzdata \
    && case "$MONARR_FFMPEG" in \
         true) apt-get install -y --no-install-recommends ffmpeg ;; \
         false) : ;; \
         *) echo "MONARR_FFMPEG must be true or false" >&2; exit 1 ;; \
       esac \
    && case "$MONARR_USENET_SANDBOX" in \
         true) apt-get install -y --no-install-recommends bubblewrap ;; \
         false) : ;; \
         *) echo "MONARR_USENET_SANDBOX must be true or false" >&2; exit 1 ;; \
       esac \
    && rm -f /usr/bin/ffprobe \
    && mkdir -p -m 0755 /opt/monarr-models \
    && rm -rf /var/lib/apt/lists/*

RUN groupadd -g 1000 monarr \
    && useradd -u 1000 -g 1000 -d /config -s /usr/sbin/nologin -M monarr \
    && mkdir -p /config /config/staging /data \
    && chmod 0700 /config /config/staging \
    && chown -R 1000:1000 /config /data

ENV PUID=1000 \
    PGID=1000 \
    UMASK=077 \
    TZ=UTC \
    HOME=/config \
    MONARR_DATA_DIR=/config \
    MONARR_CONFIG=/config/monarr.toml \
    MONARR_BIND=0.0.0.0:8787 \
    MONARR_ENABLE_MCP_HTTP=false \
    MONARR_WHISPER_MODELS=/opt/monarr-models \
    MONARR_VAULT_KEY_FILE=/config/vault.key \
    MIMALLOC_PURGE_DELAY=0 \
    MIMALLOC_PURGE_DECOMMITS=1 \
    MIMALLOC_ARENA_EAGER_COMMIT=0

WORKDIR /config

EXPOSE 8787
VOLUME ["/config", "/data"]
STOPSIGNAL SIGTERM

HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
  CMD ["/usr/local/bin/monarr", "healthcheck"]

ENTRYPOINT ["/usr/local/bin/monarr", "container-init"]
CMD ["serve"]

FROM runtime-base AS runtime-prebuilt
ARG TARGETARCH
ARG MONARR_VERSION=0.1.3
ARG MONARR_GIT_SHA=""
LABEL org.opencontainers.image.title="Monarr" \
      org.opencontainers.image.description="Single-binary modular Rust *arr, deep qBittorrent fleet, media server, and MCP control plane" \
      org.opencontainers.image.source="https://github.com/getmonarr/monarr" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0" \
      org.opencontainers.image.version="${MONARR_VERSION}" \
      org.opencontainers.image.revision="${MONARR_GIT_SHA}"
COPY --chmod=0755 prebuilt/${TARGETARCH}/monarr /usr/local/bin/monarr
RUN sha256sum /usr/local/bin/monarr | awk '{print $1}' > /usr/local/share/monarr.sha256 \
    && chmod 0444 /usr/local/share/monarr.sha256

FROM runtime-base AS runtime
ARG MONARR_VERSION=0.1.3
ARG MONARR_GIT_SHA=""
ARG MONARR_BINARY_SHA256=""
LABEL org.opencontainers.image.title="Monarr" \
      org.opencontainers.image.description="Single-binary modular Rust *arr, deep qBittorrent fleet, media server, and MCP control plane" \
      org.opencontainers.image.source="https://github.com/getmonarr/monarr" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0" \
      org.opencontainers.image.version="${MONARR_VERSION}" \
      org.opencontainers.image.revision="${MONARR_GIT_SHA}" \
      monarr.binary.sha256="${MONARR_BINARY_SHA256}"
COPY --from=builder --chmod=0755 /out/monarr /usr/local/bin/monarr
COPY --from=builder --chmod=0444 /out/monarr.sha256 /usr/local/share/monarr.sha256
