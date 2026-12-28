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
# Keep the reference tools here for explicitly configured legacy requests.
FROM debian:bookworm-slim AS usenet-worker
RUN apt-get update && apt-get install -y --no-install-recommends libarchive-tools par2 tini \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder --chmod=0755 /out/monarr /usr/local/bin/monarr
ENV TOKIO_WORKER_THREADS=1
USER 1000:1000
WORKDIR /jobs
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/monarr", "usenet-worker"]

FROM debian:bookworm-slim AS runtime-base

# Optional native post-processing. Runtime activation also needs explicit
# [usenet.processing] settings and an available isolation mechanism.
ARG MONARR_USENET_TOOLS=false
# Optional SHA-256-pinned feed/YouTube & media helpers (yt-dlp 2026.12.12 + deno v2.7.4),
# codifying the runtime helper layer used by production media-feeds deployments.
ARG MONARR_MEDIA_TOOLS=false

ENV DEBIAN_FRONTEND=noninteractive

RUN set -eux; \
    apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates \
      curl \
      ffmpeg \
      tini \
      tzdata \
      util-linux \
    && if [ "$MONARR_USENET_TOOLS" = true ]; then \
         apt-get install -y --no-install-recommends bubblewrap libarchive-tools par2; \
       fi \
    && if [ "$MONARR_MEDIA_TOOLS" = true ]; then \
         apt-get install -y --no-install-recommends unzip; \
         arch="$(uname -m)"; \
         case "$arch" in \
           x86_64) \
             ytdlp_asset="yt-dlp_linux"; \
             ytdlp_sha="57fb976d662123be366065e364f0f4a8924007c2988c7b1ca3b309201333cc7a"; \
             deno_asset="deno-x86_64-unknown-linux-gnu.zip"; \
             deno_sha="aef56590931e785af10bdab2077a2a01344b620c78b7086b88ebca73962ef25d"; \
             ;; \
           aarch64|arm64) \
             ytdlp_asset="yt-dlp_linux_aarch64"; \
             ytdlp_sha="13bfe554bc33a4c476a57f95484ddc3003a67d57381002ce2193005b84cbb81a"; \
             deno_asset="deno-aarch64-unknown-linux-gnu.zip"; \
             deno_sha="d2b99d1c072cab6ec8ececda1a1bd5889a9ea5217fafd9a9a9f5b0e56ef5e9cd"; \
             ;; \
           *) echo "Unsupported runtime arch for MONARR_MEDIA_TOOLS: $arch" >&2; exit 1 ;; \
         esac; \
         curl -fsSL "https://github.com/yt-dlp/yt-dlp/releases/download/2026.12.12/${ytdlp_asset}" -o /tmp/yt-dlp; \
         echo "${ytdlp_sha}  /tmp/yt-dlp" | sha256sum -c -; \
         install -m 0755 /tmp/yt-dlp /usr/local/bin/yt-dlp; \
         curl -fsSL "https://github.com/denoland/deno/releases/download/v2.7.4/${deno_asset}" -o /tmp/deno.zip; \
         echo "${deno_sha}  /tmp/deno.zip" | sha256sum -c -; \
         unzip -q /tmp/deno.zip deno -d /usr/local/bin; \
         chmod 0755 /usr/local/bin/deno; \
         rm -f /tmp/yt-dlp /tmp/deno.zip; \
         apt-get purge -y --auto-remove unzip; \
         mkdir -p -m 0755 /opt/monarr-models; \
         test "$(/usr/local/bin/yt-dlp --version)" = "2026.12.12"; \
         /usr/local/bin/deno --version | grep -F "deno 2.7.4"; \
       fi \
    && rm -rf /var/lib/apt/lists/*

RUN groupadd -g 1000 monarr \
    && useradd -u 1000 -g 1000 -d /config -s /usr/sbin/nologin -M monarr \
    && mkdir -p /config /config/staging /data \
    && chmod 0700 /config /config/staging \
    && chown -R 1000:1000 /config /data

RUN cat <<'EOF' > /usr/local/bin/docker-entrypoint.sh
#!/usr/bin/env sh
set -eu

PUID="${PUID:-1000}"
PGID="${PGID:-1000}"
UMASK="${UMASK:-077}"
TZ="${TZ:-UTC}"

MONARR_DATA_DIR="${MONARR_DATA_DIR:-/config}"
MONARR_CONFIG="${MONARR_CONFIG:-/config/monarr.toml}"
MONARR_BIND="${MONARR_BIND:-0.0.0.0:8787}"
MONARR_MEDIA_ROOT="${MONARR_MEDIA_ROOT:-/data}"

export HOME="$MONARR_DATA_DIR"
export MONARR_DATA_DIR
export MONARR_CONFIG
export MONARR_BIND

# Enforce strict umask 077 during bootstrap so secret & config files are never created world-readable.
umask 077

reject_symlink() {
  for p in "$@"; do
    if [ -n "$p" ] && [ -L "$p" ]; then
      echo "ERROR: refusing symlink at '$p'" >&2
      exit 1
    fi
  done
}

toml_escape() {
  printf '%s' "$1" | awk '{
    gsub(/\\/, "\\\\")
    gsub(/"/, "\\\"")
    gsub(/\r/, "\\r")
    if (NR > 1) printf "\\n"
    printf "%s", $0
  }'
}

RUN_USER="root"
if [ "$(id -u)" = "0" ]; then
  if [ -n "$TZ" ] && [ -e "/usr/share/zoneinfo/$TZ" ]; then
    ln -snf "/usr/share/zoneinfo/$TZ" /etc/localtime
    printf '%s\n' "$TZ" > /etc/timezone
  fi

  if [ "$PUID" = "0" ] && [ "$PGID" = "0" ]; then
    RUN_USER="root"
  else
    RUN_USER="monarr"
    if [ "$(id -g monarr)" != "$PGID" ]; then
      groupmod -o -g "$PGID" monarr
    fi
    if [ "$(id -u monarr)" != "$PUID" ]; then
      usermod -o -u "$PUID" -g "$PGID" monarr
    fi
    for sock in /var/run/docker.sock /run/docker.sock; do
      if [ -S "$sock" ]; then
        SOCK_GID="$(stat -c '%g' "$sock" 2>/dev/null || true)"
        if [ -n "$SOCK_GID" ] && [ "$SOCK_GID" != "0" ] && [ "$SOCK_GID" != "$PGID" ]; then
          if ! getent group "$SOCK_GID" >/dev/null 2>&1; then
            groupadd -o -g "$SOCK_GID" docker_sock >/dev/null 2>&1 || true
          fi
          SOCK_GRP="$(getent group "$SOCK_GID" | cut -d: -f1 || true)"
          if [ -n "$SOCK_GRP" ]; then
            usermod -aG "$SOCK_GRP" monarr >/dev/null 2>&1 || true
          fi
        fi
      fi
    done
  fi

  CFG_PARENT="$(dirname "$MONARR_CONFIG")"
  reject_symlink "$MONARR_DATA_DIR" "$MONARR_DATA_DIR/staging" "$CFG_PARENT" "$MONARR_CONFIG" "${MONARR_DATA_DIR}/bootstrap.token"
  mkdir -p -m 0700 "$MONARR_DATA_DIR" "$MONARR_DATA_DIR/staging" "$CFG_PARENT"
  reject_symlink "$MONARR_DATA_DIR" "$MONARR_DATA_DIR/staging" "$CFG_PARENT"
  chmod 0700 "$MONARR_DATA_DIR" "$MONARR_DATA_DIR/staging" 2>/dev/null || true
  chown -h "$PUID:$PGID" "$MONARR_DATA_DIR" "$MONARR_DATA_DIR/staging" "$CFG_PARENT" 2>/dev/null || true
  for db_file in "$MONARR_DATA_DIR"/monarr.db* "$MONARR_DATA_DIR"/telemetry.db*; do
    reject_symlink "$db_file"
    if [ -e "$db_file" ]; then
      chown -h "$PUID:$PGID" "$db_file" 2>/dev/null || true
    fi
  done
  reject_symlink /data
  if [ -d /data ] && [ "$(stat -c '%u:%g' /data 2>/dev/null || echo '')" = "0:0" ]; then
    chown -h "$PUID:$PGID" /data 2>/dev/null || true
  fi
fi

for db_file in "$MONARR_DATA_DIR"/monarr.db* "$MONARR_DATA_DIR"/telemetry.db*; do
  reject_symlink "$db_file"
done

if [ "$#" -eq 0 ]; then
  set -- serve
fi

if [ "$1" = "monarr" ]; then
  shift
  if [ "$#" -eq 0 ]; then
    set -- serve
  fi
fi

IS_MONARR_CMD=0
SKIP_BOOTSTRAP=0
case "$1" in
  -h|--help|-V|--version)
    IS_MONARR_CMD=1
    SKIP_BOOTSTRAP=1
    ;;
  init-config|explain-release|help|usenet-compat|usenet-worker|usenet-archive|usenet-par2|mcp-remote|review-video|transfer-check|helper-check|music-preview|readarr-preview|reader-check|reader-worker|worker-render-overlay)
    IS_MONARR_CMD=1
    SKIP_BOOTSTRAP=1
    ;;
  -*)
    IS_MONARR_CMD=1
    ;;
  serve|drain|mcp|check|status|transfers|guardian-audit|modules|import-arr|migrate-video|make-torrent|edit-torrent|horizon|plex|metadata|bt-route|bt-migrate|qbit|qbit-hook|secrets|unlock-mutations|cross-seed-btn-hashes|db|transition|feeds|collections|policy|cross-seed|guardian|tv-check|movie-check|external-library|reader-delivery)
    IS_MONARR_CMD=1
    ;;
esac

if [ "$IS_MONARR_CMD" -eq 1 ] && [ "$SKIP_BOOTSTRAP" -eq 0 ]; then
  if [ -n "${MONARR_VAULT_KEY_FILE:-}" ]; then
    if [ -L "$MONARR_VAULT_KEY_FILE" ]; then
      case "$MONARR_VAULT_KEY_FILE" in
        "$MONARR_DATA_DIR"/*|/config/*)
          echo "ERROR: refusing symlink at MONARR_VAULT_KEY_FILE='$MONARR_VAULT_KEY_FILE'" >&2
          exit 1
          ;;
      esac
      if [ ! -e "$MONARR_VAULT_KEY_FILE" ]; then
        echo "ERROR: dangling symlink at MONARR_VAULT_KEY_FILE='$MONARR_VAULT_KEY_FILE'" >&2
        exit 1
      fi
    elif [ ! -e "$MONARR_VAULT_KEY_FILE" ]; then
      case "$MONARR_VAULT_KEY_FILE" in
        "$MONARR_DATA_DIR"/*|/config/*)
          KEY_DIR="$(dirname "$MONARR_VAULT_KEY_FILE")"
          reject_symlink "$KEY_DIR" "$MONARR_VAULT_KEY_FILE"
          mkdir -p -m 0700 "$KEY_DIR"
          reject_symlink "$KEY_DIR" "$MONARR_VAULT_KEY_FILE"
          (
            umask 0077
            set -C
            od -An -tx1 -N32 /dev/urandom | tr -d ' \n' > "$MONARR_VAULT_KEY_FILE"
          )
          reject_symlink "$MONARR_VAULT_KEY_FILE"
          chmod 0600 "$MONARR_VAULT_KEY_FILE"
          if [ "$(id -u)" = "0" ]; then
            chown -h "$PUID:$PGID" "$MONARR_VAULT_KEY_FILE" 2>/dev/null || true
          fi
          ;;
        *)
          echo "ERROR: MONARR_VAULT_KEY_FILE='$MONARR_VAULT_KEY_FILE' does not exist; mount the key file or clear MONARR_VAULT_KEY_FILE" >&2
          exit 1
          ;;
      esac
    fi
  fi

  HAS_CLI_CONFIG=0
  for arg in "$@"; do
    case "$arg" in
      -c|--config|--config=*) HAS_CLI_CONFIG=1; break ;;
    esac
  done

  if [ "$HAS_CLI_CONFIG" -eq 0 ]; then
    CFG_DIR="$(dirname "$MONARR_CONFIG")"
    reject_symlink "$CFG_DIR" "$MONARR_CONFIG"
  fi

  if [ "$HAS_CLI_CONFIG" -eq 0 ] && [ ! -e "$MONARR_CONFIG" ]; then
    if [ ! -w "$CFG_DIR" ]; then
      BOOTSTRAP_TMP_DIR="$(umask 0077 && mktemp -d /tmp/monarr-bootstrap.XXXXXX)"
      if [ "$(id -u)" = "0" ] && [ "$RUN_USER" != "root" ]; then
        chown -h "$PUID:$PGID" "$BOOTSTRAP_TMP_DIR" 2>/dev/null || true
      fi
      BOOTSTRAP_CFG="${BOOTSTRAP_TMP_DIR}/monarr.toml"
      BOOTSTRAP_TOKEN_FILE="${BOOTSTRAP_TMP_DIR}/bootstrap.token"
      export MONARR_CONFIG="$BOOTSTRAP_CFG"
    else
      BOOTSTRAP_CFG="$MONARR_CONFIG"
      BOOTSTRAP_TOKEN_FILE="${MONARR_DATA_DIR}/bootstrap.token"
      reject_symlink "$BOOTSTRAP_TOKEN_FILE"
    fi

    ESC_DATA_DIR="$(toml_escape "$MONARR_DATA_DIR")"
    ESC_BIND="$(toml_escape "$MONARR_BIND")"
    ESC_MEDIA_ROOT="$(toml_escape "$MONARR_MEDIA_ROOT")"

    case "${MONARR_ENABLE_MCP_HTTP:-false}" in
      1|true|TRUE|yes|YES) MCP_HTTP_ENABLED="true" ;;
      *) MCP_HTTP_ENABLED="false" ;;
    esac

    if [ -n "${MONARR_AUTH_TOKEN:-}" ]; then
      ESC_TOKEN="$(toml_escape "$MONARR_AUTH_TOKEN")"
      AUTH_LINE="auth_token = \"${ESC_TOKEN}\""
    elif [ "${MONARR_ALLOW_UNAUTH_NON_LOOPBACK:-0}" = "1" ] || [ "${MONARR_ALLOW_UNAUTH_NON_LOOPBACK:-0}" = "true" ]; then
      AUTH_LINE="allow_unauthenticated_non_loopback = true"
      echo "SECURITY WARNING: MONARR_ALLOW_UNAUTH_NON_LOOPBACK=1 enabled; Monarr is running without WebUI/API authentication." >&2
    else
      reject_symlink "$BOOTSTRAP_TOKEN_FILE"
      if [ -f "$BOOTSTRAP_TOKEN_FILE" ] && [ -s "$BOOTSTRAP_TOKEN_FILE" ]; then
        GEN_TOKEN="$(tr -d '\r\n' < "$BOOTSTRAP_TOKEN_FILE")"
      else
        GEN_TOKEN="$(od -An -tx1 -N32 /dev/urandom | tr -d ' \n')"
        (
          umask 0077
          set -C
          printf '%s\n' "$GEN_TOKEN" > "$BOOTSTRAP_TOKEN_FILE"
        )
        reject_symlink "$BOOTSTRAP_TOKEN_FILE"
        chmod 0600 "$BOOTSTRAP_TOKEN_FILE"
        if [ "$(id -u)" = "0" ]; then
          chown -h "$PUID:$PGID" "$BOOTSTRAP_TOKEN_FILE" 2>/dev/null || true
        fi
        echo "NOTICE: Generated first-boot Monarr auth token at ${BOOTSTRAP_TOKEN_FILE} (mode 0600). Use it to sign in or set MONARR_AUTH_TOKEN." >&2
      fi
      ESC_TOKEN="$(toml_escape "$GEN_TOKEN")"
      AUTH_LINE="auth_token = \"${ESC_TOKEN}\""
    fi

    reject_symlink "$BOOTSTRAP_CFG"
    (
      umask 0077
      set -C
      cat > "$BOOTSTRAP_CFG" <<TOML
# Auto-generated zero-config Monarr configuration (safe fail-closed defaults).
# Edit freely or export updated configuration from Settings -> Transition Studio.
# Note: MONARR_BIND overrides [web].bind_addr for \`monarr serve\` when set.

[general]
data_dir = "${ESC_DATA_DIR}"
shutdown_timeout_secs = 15

[web]
bind_addr = "${ESC_BIND}"
enable_ui = true
enable_mcp_http = ${MCP_HTTP_ENABLED}
auth_bypass_local_lan = false
${AUTH_LINE}

[storage]
download_roots = ["${ESC_MEDIA_ROOT}/downloads"]
media_roots = ["${ESC_MEDIA_ROOT}/media"]
staging_dir = "${ESC_DATA_DIR}/staging"

[clients]
default_backend = "qbittorrent"

[usenet]
download_dir = "${ESC_MEDIA_ROOT}/downloads/usenet"

[usenet.processing]
enabled = false
repair = false

[crossseed]
link_dir = "${ESC_MEDIA_ROOT}/cross-seeds"

[media]
tv_root = "${ESC_MEDIA_ROOT}/media/tv"
movie_root = "${ESC_MEDIA_ROOT}/media/movies"
music_root = "${ESC_MEDIA_ROOT}/media/music"
book_root = "${ESC_MEDIA_ROOT}/media/books"

[arr.feeds]
root_path = "${ESC_MEDIA_ROOT}/media/feeds"
TOML
    )
    reject_symlink "$BOOTSTRAP_CFG"
    chmod 0600 "$BOOTSTRAP_CFG"
    if [ "$(id -u)" = "0" ]; then
      chown -h "$PUID:$PGID" "$BOOTSTRAP_CFG" 2>/dev/null || true
    fi
  fi

  umask "$UMASK"

  if [ "$1" = "serve" ] && [ -n "${MONARR_BIND:-}" ]; then
    HAS_BIND=0
    for arg in "$@"; do
      case "$arg" in
        --bind|--bind=*) HAS_BIND=1; break ;;
      esac
    done
    if [ "$HAS_BIND" -eq 0 ]; then
      set -- "$@" --bind "$MONARR_BIND"
    fi
  fi

  if [ "$(id -u)" = "0" ] && [ "$RUN_USER" != "root" ]; then
    exec setpriv --reuid="$RUN_USER" --regid="$RUN_USER" --init-groups -- /usr/local/bin/monarr "$@"
  fi
  exec /usr/local/bin/monarr "$@"
fi

if [ "$IS_MONARR_CMD" -eq 1 ]; then
  umask "$UMASK"
  if [ "$(id -u)" = "0" ] && [ "$RUN_USER" != "root" ]; then
    exec setpriv --reuid="$RUN_USER" --regid="$RUN_USER" --init-groups -- /usr/local/bin/monarr "$@"
  fi
  exec /usr/local/bin/monarr "$@"
fi

if [ "$(id -u)" = "0" ] && [ "$RUN_USER" != "root" ]; then
  exec setpriv --reuid="$RUN_USER" --regid="$RUN_USER" --init-groups -- "$@"
fi
exec "$@"
EOF
RUN chmod 0755 /usr/local/bin/docker-entrypoint.sh

ENV PUID=1000 \
    PGID=1000 \
    UMASK=077 \
    TZ=UTC \
    HOME=/config \
    MONARR_DATA_DIR=/config \
    MONARR_CONFIG=/config/monarr.toml \
    MONARR_BIND=0.0.0.0:8787 \
    MONARR_ENABLE_MCP_HTTP=false \
    MONARR_VAULT_KEY_FILE=/config/vault.key \
    MIMALLOC_PURGE_DELAY=0 \
    MIMALLOC_PURGE_DECOMMITS=1 \
    MIMALLOC_ARENA_EAGER_COMMIT=0

WORKDIR /config

EXPOSE 8787
VOLUME ["/config", "/data"]
STOPSIGNAL SIGTERM

HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
  CMD sh -c 'case "${MONARR_BIND:-}" in *:*) port="${MONARR_BIND##*:}" ;; *) port=8787 ;; esac; curl -fsS "http://127.0.0.1:${port:-8787}/readyz" >/dev/null || exit 1'

ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/docker-entrypoint.sh"]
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
