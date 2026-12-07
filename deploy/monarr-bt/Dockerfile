# syntax=docker/dockerfile:1

ARG RUST_VERSION=1.88

FROM rust:${RUST_VERSION}-alpine AS builder

ARG TARGETARCH=amd64

RUN apk add --no-cache \
    binutils \
    gcc \
    linux-headers \
    make \
    musl-dev \
    pkgconfig

WORKDIR /src

COPY Cargo.toml Cargo.lock monarr.example.toml ./
COPY docs/MCP_AND_API_AGENT_GUIDE.md docs/MCP_AND_API_AGENT_GUIDE.md
COPY crates crates
COPY bin bin

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,id=monarr-bt-musl-target-${TARGETARCH},target=/target \
    sh -eu -c ' \
      HOST_TRIPLE="$(rustc -vV | sed -n "s/^host: //p")"; \
      export CARGO_TARGET_DIR=/target; \
      export RUSTFLAGS="-C target-feature=+crt-static"; \
      cargo build --release --locked --target "${HOST_TRIPLE}" -p monarr-bt-cli --bin monarr-bt --no-default-features; \
      mkdir -p /out; \
      cp "/target/${HOST_TRIPLE}/release/monarr-bt" /out/monarr-bt; \
      chmod 0755 /out/monarr-bt; \
      readelf -d /out/monarr-bt >/dev/null; \
      (! readelf -d /out/monarr-bt | grep -q "NEEDED") && /out/monarr-bt --version \
    '

FROM alpine:3.21 AS runtime

RUN apk add --no-cache \
    ca-certificates \
    tini \
    tzdata \
    wget \
    && addgroup -g 1000 -S monarr \
    && adduser -u 1000 -S -G monarr -h /config -s /sbin/nologin monarr \
    && mkdir -p /config /config/data /config/bt-resume /downloads \
    && chown -R 1000:1000 /config /downloads \
    && chmod 0700 /config /config/data /config/bt-resume

COPY --from=builder --chmod=0755 /out/monarr-bt /usr/local/bin/monarr-bt

USER 1000:1000
WORKDIR /config

ENV HOME=/config \
    TZ=UTC \
    MONARR_BT_HTTP_PORT=8790 \
    MIMALLOC_PURGE_DELAY=0 \
    MIMALLOC_PURGE_DECOMMITS=1 \
    MIMALLOC_ARENA_EAGER_COMMIT=0

EXPOSE 8790 6881/tcp 6881/udp

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD wget -qO- "http://127.0.0.1:${MONARR_BT_HTTP_PORT}/healthz" >/dev/null 2>&1 || exit 1

ENTRYPOINT ["tini", "--", "/usr/local/bin/monarr-bt"]
CMD ["serve", "--config", "/config/monarr-bt.toml"]
