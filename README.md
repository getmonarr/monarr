<div align="center">

<img src="./docs/assets/monarr-icon.svg" width="88" height="88" alt="Monarr" />

# Monarr

**Single-binary modular Rust control plane for the `*arr` media stack, private-tracker BitTorrent, media serving, and agentic MCP operations.**

<p>
  <a href="https://github.com/getmonarr/monarr/actions/workflows/ci.yml"><img src="https://github.com/getmonarr/monarr/actions/workflows/ci.yml/badge.svg" alt="Workspace CI" /></a>
  <a href="https://github.com/getmonarr/monarr/actions/workflows/monarr-bt-ci.yml"><img src="https://github.com/getmonarr/monarr/actions/workflows/monarr-bt-ci.yml/badge.svg" alt="monarr-bt CI" /></a>
  <a href="https://github.com/getmonarr/monarr/actions/workflows/privacy-security-guard.yml"><img src="https://github.com/getmonarr/monarr/actions/workflows/privacy-security-guard.yml/badge.svg" alt="Privacy &amp; Security Guard" /></a>
  <a href="./LICENSE-MIT"><img src="https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-0ea5e9.svg" alt="License: MIT / Apache-2.0" /></a>
  <a href="./Cargo.toml"><img src="https://img.shields.io/badge/Rust-1.85%2B-dea584.svg" alt="Rust 1.85+" /></a>
  <a href="./Cargo.toml"><img src="https://img.shields.io/badge/%23!%5Bforbid(unsafe__code)%5D-enforced-16a34a.svg" alt="#![forbid(unsafe_code)]" /></a>
</p>

</div>

---

## Why Monarr?

Self-hosted media automation typically spreads across a dozen `.NET`, Python, and Go containers—each maintaining its own SQLite database, polling loop, API key bridge, and fragile filesystem path mapping. **Monarr** collapses that stack into a **single static Rust binary** (`#![forbid(unsafe_code)]`, zero Node.js runtime) built on one `PRAGMA locking_mode = EXCLUSIVE` (`PRAGMA synchronous = FULL`) SQLite WAL database, one write-only AES-256-GCM `SecretVault`, and an in-process `EventBus`:

- **Compile-time & runtime modularity:** Ship the full stack (`default = ["full"]`), compile lean NAS profiles (`nas-mediacenter`, `arr-ecosystem`, or individual Cargo flags), and toggle compiled modules cleanly via `[modules]` in `monarr.toml`, the Web UI, or MCP.
- **Private-tracker-first transport:** Run the standalone [`monarr-bt`](./docs/monarr-bt/README.md) daemon (zero DHT/PEX/LSD compiled in, immutable `-MN0100-` wire identity, signed OCI & SBOM provenance) or combine native BT with strict-whitelist external client routing (`bt-external` + `bt-route`).
- **Hardlink & HnR safety by construction:** Every deletion, prune, and transcode plan checks POSIX `(dev, ino, nlink)` link counts, Guardian hit-and-run locks, and copy-on-write isolation before touching bytes on disk.
- **Agent-native & browser-native:** Operate headless via native **Model Context Protocol (MCP)** (`stdio` or authenticated `POST /mcp`) and `/api/v1/*`, or through the embedded **Leptos CSR WebAssembly UI** (`<= 1 MiB` gzipped).

```mermaid
flowchart LR
  Bin["monarr Binary<br/>(Static Rust · unsafe_code = forbid)"] --> Sub["Shared Substrate<br/>SQLite WAL (EXCLUSIVE) · AES-256-GCM Vault<br/>EventBus · StorageEngine (dev, ino, nlink)"]
  Sub --> Caps["Modular Capabilities<br/>indexers · bt-native / bt-external / usenet<br/>media-tv / media-movies · crossseed / guardian / racer / maker<br/>arr-ecosystem · horizon / mediaserver / plex"]
  Sub --> UI["Embedded Leptos/WASM UI<br/>(<= 1 MiB gz · WebGL2 Globe · /requests PWA)"]
  Sub --> API["MCP (stdio / POST /mcp)<br/>REST /api/v1/* · *arr &amp; qBit Compat Shims"]
```

---

## Cargo Feature & Binary Matrix

Monarr builds two workspace binaries defined in [`bin/monarr/Cargo.toml`](./bin/monarr/Cargo.toml) and [`bin/monarr-bt/Cargo.toml`](./bin/monarr-bt/Cargo.toml).

### Workspace Binaries & Composite Profiles

| Target / Profile | Manifest | Included Capabilities | Purpose |
|---|---|---|---|
| `monarr` (`default = ["full"]`) | [`bin/monarr/Cargo.toml`](./bin/monarr/Cargo.toml) | All 25 capability flags below (excludes `bt-public-bench`) | Full unified control plane |
| `monarr` (`--features nas-mediacenter`) | [`bin/monarr/Cargo.toml`](./bin/monarr/Cargo.toml) | `indexers`, `bt-external`, `media-tv`, `media-movies`, `media-subtitles`, `media-feeds`, `crossseed`, `guardian`, `racer`, `collections`, `policy-sync`, `requests`, `retention`, `plex`, `horizon`, `web`, `mcp` | Lean NAS / Plex MediaCenter footprint |
| `monarr` (`--features arr-ecosystem`) | [`bin/monarr/Cargo.toml`](./bin/monarr/Cargo.toml) | `media-feeds`, `transcode`, `integrity`, `collections`, `policy-sync`, `requests`, `retention`, `notifications`, `live-tv` | Extended `*arr` lifecycle bundle |
| `monarr-bt` (`monarr-bt-cli`) | [`bin/monarr-bt/Cargo.toml`](./bin/monarr-bt/Cargo.toml) | `monarr-bt` (`default = []`, `bt-public-discovery` compiled out), `monarr-qbit-compat`, `monarr-mcp` (`core`, `bt`, `transfers`) | Standalone private-tracker BT daemon |

### Individual Cargo Features (`bin/monarr/Cargo.toml`)

| Domain | Feature Flag | Backing Crate(s) | Scope |
|---|---|---|---|
| **Discovery & Feeds** | `indexers` | `monarr-indexers` | Multi-indexer hub, token buckets, hourly quota budgets, Torznab/Newznab & native tracker APIs |
| | `racer` | `monarr-racer` | Sub-second IRC / RSS release racing and filter evaluation |
| | `media-feeds` | `monarr-arr/feeds`, `monarr-postprocess` | YouTube / `ytdl-sub` preset import and non-tracker RSS ingestion |
| | `horizon` | `monarr-horizon` | Multi-source TV & movie release schedule radar and bounded LLM curator |
| **Transport & Seeding** | `bt-native` | `monarr-bt`, `monarr-clients` | Pure-Rust BitTorrent engine (`Monarr/0.1.0`, `-MN0100-`) |
| | `bt-public-bench` | `bt-native`, `monarr-bt/bt-public-discovery` | Opt-in benchmark/public-swarm flag (never in `full`, `nas-mediacenter`, or `monarr-bt`) |
| | `bt-external` | `monarr-clients` | External client adapters (`qbittorrent`, `transmission`) and per-tracker routing |
| | `usenet` | `monarr-usenet`, `monarr-clients` | Usenet / NZB client integration (`SABnzbd`, `NZBGet`) |
| | `crossseed` | `monarr-crossseed`, `monarr-clients` | In-process cross-seed search and hash matching |
| | `guardian` | `monarr-guardian`, `monarr-clients` | HnR, ratio, orphan staging, and Cleanuperr safety audits |
| | `maker` | `monarr-maker` | Deterministic BEP-27 `.torrent` creation (`make-torrent`) |
| **Media & Post-Ops** | `media-tv` | `monarr-media/tv`, `monarr-arr/sonarr`, `indexers`, `bt-external` | TV series tracking, quality scoring, and Sonarr v3 compat |
| | `media-movies` | `monarr-media/movies`, `monarr-arr/radarr`, `indexers`, `bt-external` | Movie tracking, quality scoring, and Radarr v3 compat |
| | `media-subtitles` | `monarr-postprocess/subtitles` | Sidecar subtitle language detection and post-processing |
| | `transcode` | `monarr-arr/tdarr` | Hardlink-safe copy-on-write media transcode planning |
| | `integrity` | `monarr-arr/checkrr` | Media container magic-byte and integrity scanning |
| | `collections` | `monarr-arr/kometa`, `monarr-postprocess` | Smart collections, YAML import, Plex sync, and poster overlays |
| | `policy-sync` | `monarr-arr/recyclarr` | Quality profile and custom-format YAML policy synchronization |
| **Requests & Serving** | `requests` | `monarr-arr/seerr` | Media request workflows, `/requests` portal, and `/seerr` compat |
| | `retention` | `monarr-arr/maintainerr` | Hardlink- and HnR-guarded retention evaluation and eviction |
| | `notifications` | `monarr-arr/notifiarr` | Deduplicated notification routing and alerts |
| | `live-tv` | `monarr-livetv` | Live TV channels, M3U/XMLTV EPG, and streaming routes |
| | `mediaserver` | `monarr-mediaserver`, `monarr-postprocess` | Built-in self-hosted `/media` streaming server |
| | `plex` | `monarr-plex` | Plex status, 3-way drift audit, and path-scoped library scans |
| **Interfaces** | `web` | `monarr-web` | Axum REST API (`/api/v1/*`), WebSockets, compat shims, and embedded WASM UI |
| | `mcp` | `monarr-mcp` | Native Model Context Protocol server (`stdio` and `POST /mcp`) |

---

## 60-Second Quick Start

### Path A: Docker Compose & Unraid (`monarr`)

Keep downloads and media under one shared `/data` mount so imports execute as atomic POSIX hardlinks (`stop_grace_period: 25s` ensures SQLite WAL checkpoints cleanly on shutdown). See [`docker-compose.yml`](./docker-compose.yml) and the Unraid template [`docker/unraid/my-monarr.xml`](./docker/unraid/my-monarr.xml).

```bash
mkdir -p config data

# Build and start locally (override MONARR_FEATURES=nas-mediacenter for a lean build,
# or set MONARR_IMAGE=ghcr.io/getmonarr/monarr:latest to run a published image)
docker compose up -d --build

# Open http://127.0.0.1:8787
```

> **Unraid:** Import `https://raw.githubusercontent.com/getmonarr/monarr/main/docker/unraid/my-monarr.xml` and map `/data` to your unified TRaSH-compatible share (`/mnt/user/data`).

### Path B: Standalone `monarr-bt` (OCI / `systemd` + Provenance Verification)

[`deploy/monarr-bt/`](./deploy/monarr-bt/monarr-bt.example.toml) ships hardened non-root Alpine `musl` OCI images (`ghcr.io/getmonarr/monarr-bt`) and a sandboxed `systemd` unit (`MemoryMax=256M`, `ProtectSystem=strict`). Every tagged `monarr-bt-vM.m.p` release is signed with Cosign and accompanied by SLSA build provenance + CycloneDX SBOM attestations:

```bash
# Verify signed OCI image provenance (Cosign keyless OIDC)
cosign verify ghcr.io/getmonarr/monarr-bt:v0.1.0 \
  --certificate-identity-regexp "^https://github.com/getmonarr/monarr/" \
  --certificate-oidc-issuer "https://token.actions.githubusercontent.com"

# Verify release archives, SHA256SUMS.txt, and GitHub attestation
sha256sum -c SHA256SUMS.txt
cosign verify-blob --bundle SHA256SUMS.txt.sigstore.json \
  --certificate-identity-regexp "^https://github.com/getmonarr/monarr/" \
  --certificate-oidc-issuer "https://token.actions.githubusercontent.com" \
  SHA256SUMS.txt
gh attestation verify monarr-bt-v0.1.0-x86_64-unknown-linux-musl.tar.gz --owner getmonarr
```

Run with Docker Compose (`deploy/monarr-bt/docker-compose.yml`):

```bash
mkdir -p config downloads && chmod 0700 config
docker compose -f deploy/monarr-bt/docker-compose.yml run --rm \
  --entrypoint /usr/local/bin/monarr-bt monarr-bt init --dir /config
docker compose -f deploy/monarr-bt/docker-compose.yml up -d --build
```

Or run natively / under `systemd` (`deploy/monarr-bt/monarr-bt.service`):

```bash
monarr-bt init --dir ./monarr-bt-data
monarr-bt verify-config --config ./monarr-bt-data/monarr-bt.toml
monarr-bt serve --config ./monarr-bt-data/monarr-bt.toml

# Live HTTP health/compliance diagnostics and MCP stdio bridge (no SQLite lock conflict):
monarr-bt status --config ./monarr-bt-data/monarr-bt.toml
monarr-bt doctor --config ./monarr-bt-data/monarr-bt.toml
monarr-bt mcp --config ./monarr-bt-data/monarr-bt.toml --connect http://127.0.0.1:8790/mcp
```

### Path C: Build from Source (`cargo`)

Requires **Rust 1.85+** (CI validates on `1.88`) and, if rebuilding the WASM UI via [`scripts/build_ui_wasm.sh`](./scripts/build_ui_wasm.sh), `wasm32-unknown-unknown`, `wasm-bindgen-cli`, and `binaryen` (`wasm-opt`).

```bash
# 1. Generate a documented, safe-by-default monarr.toml
cargo run --locked -p monarr -- init-config --output monarr.toml

# 2. Verify SQLite WAL health, same-filesystem hardlink preflight, and compiled modules
cargo run --locked -p monarr -- check

# 3. Start the unified daemon (Web UI + /api/v1/* + HTTP /mcp + /media)
cargo run --locked -p monarr -- serve --bind 127.0.0.1:8787

# 4. Run native MCP over stdio for headless agent control
cargo run --locked -p monarr -- mcp

# 5. Inspect release parsing & custom-format scoring against a quality profile
cargo run --locked -p monarr -- explain-release \
  "Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX.DV.TrueHD.Atmos-FraMeSToR" \
  --profile uhd-remux

# 6. Create a BEP-27 private .torrent with automatic piece sizing
cargo run --locked -p monarr -- make-torrent /path/to/release \
  --announce https://tracker.example/announce \
  --source MYTAG
```

> **Lean builds:** Compile a smaller profile with `cargo build --release --locked -p monarr --no-default-features --features nas-mediacenter`. Additional CLI workflows include `status`, `transfers`, `guardian-audit`, `modules`, `import-arr`, `bt-route`, `bt-migrate`, `secrets`, `db`, `transition`, `horizon`, `plex`, `metadata`, `feeds`, `collections`, `policy`, `cross-seed`, and `guardian`.

---

## Security & Private-Tracker Compliance

| Control | Implementation & Guarantee |
|---|---|
| **Memory safety** | Workspace-wide `#![forbid(unsafe_code)]` in [`Cargo.toml`](./Cargo.toml) (`panic = "abort"` in release); zero C/C++ FFI in `monarr-bt`. |
| **Write-only AES-256-GCM Vault** | [`SecretVault`](./crates/monarr-core/src/vault.rs) seals API keys and tracker passkeys with `ring::aead::AES_256_GCM` bound to `monarr-secret-v1:<key>` AAD, `zeroize`, and `0600` key files; plaintext secrets are never printed and passkeys/tokens are auto-redacted across logs, errors, telemetry, and MCP. |
| **Exclusive SQLite WAL** | `monarr.db` opens with `PRAGMA locking_mode = EXCLUSIVE` (preventing host `-shm` exposure) and `PRAGMA synchronous = FULL` with graceful WAL truncation on shutdown. |
| **Strict browser CSP & HTTP hardening** | Embedded UI enforces `Content-Security-Policy: default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; ... object-src 'none'; frame-ancestors 'none'`, `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, DNS-rebinding `Host` allowlists, per-IP auth lockout (`429`), and anti-LAN-spoofing header checks. |
| **SSRF & path-traversal containment** | `net_guard` blocks loopback, RFC1918, link-local, CGNAT, NAT64, multicast, and ports `< 1024` across tracker/peer/redirect URLs; disk I/O enforces canonical `download_roots` prefix containment, `ensure_no_symlink_escape()`, `O_NOFOLLOW`, and hardlink Copy-on-Write (`break_hardlink_cow()`). |
| **Compile-time BEP-27 quarantine** | [`monarr-bt`](./crates/monarr-bt/Cargo.toml) keeps `bt-public-discovery` compiled out by default (`PUBLIC_DISCOVERY_COMPILED == false`): DHT, PEX, LSD, `ut_metadata` (magnets), and WebSeeds are absent, and BEP-10 is cleared on private swarms. |
| **Immutable wire identity** | `User-Agent` (`Monarr/0.1.0`) and Peer-ID prefix (`-MN0100-`) are derived at compile time from `CARGO_PKG_VERSION`, preserved with RFC-3986 unreserved encoding, and never spoof third-party clients. |
| **Strict-whitelist routing** | `use_default_strict_whitelist = true` blocks unapproved `native_bt` announces to strict-whitelist trackers (`broadcasthe.net`, `landof.tv`, `passthepopcorn.me`) fail-closed unless explicitly authorized in `approved_private_trackers` after staff whitelisting; `bt-route` pins strict trackers to whitelisted external clients. |

---

## Embedded UI & Headless Agent Control

### Zero-Node.js Leptos CSR WebAssembly UI

- **Single-binary asset bundle:** Built with pure Rust (`Leptos CSR`, `wasm-bindgen`, `wasm-opt -Oz`) via [`scripts/build_ui_wasm.sh`](./scripts/build_ui_wasm.sh) under a hard **`<= 1 MiB` gzipped** budget (WASM + JS + CSS + WebGL2 `globe.js`).
- **Power-console workspaces:** 8 navigation domains (`Overview`, `Library`, `Schedule`, `Requests`, `Pipeline`, `Globe`, `Ops`, `Settings`), global command palette (`Cmd/Ctrl+K`), keyboard chord navigation (`g` + view key), Incognito mask (`Shift+I`), and an isolated requester PWA at `/requests`.

### Headless MCP & Compatibility APIs

- **Native MCP (`stdio` & `POST /mcp`):** Disable the browser UI (`[web].enable_ui = false`) and connect agents over `monarr mcp` (`stdio`) or Bearer-authenticated `POST /mcp` (`<= 2 MiB` JSON-RPC payloads). Untrusted external metadata (torrent titles, indexer results, tracker messages) is fenced (`<<<UNTRUSTED_DATA>>>`), and destructive mutations enforce a two-phase dry-run preview -> single-use `confirm_token` (`300s` TTL).
- **REST, Metrics & `*arr` / Downloader Shims:** Exposes authenticated `/api/v1/*` routes, OpenMetrics (`/api/v1/metrics` on `monarr`, `/metrics` on `monarr-bt`), and opt-in compatibility shims for qBittorrent (`/qbit/api/v2/*` on `monarr`; `/api/v2/*` when `[qbit].enabled = true` on `monarr-bt`), Sonarr (`/sonarr/api/v3/*`), Radarr (`/radarr/api/v3/*`), Seerr (`/seerr/*`), and Torznab (`/torznab/*`).

---

## Documentation Map

| Document | Audience & Topics |
|---|---|
| [`docs/arr-ecosystem-architecture.md`](./docs/arr-ecosystem-architecture.md) | 6-archetype decomposition, SQLite schema graph, quota lanes, and inode safety |
| [`docs/MCP_AND_API_AGENT_GUIDE.md`](./docs/MCP_AND_API_AGENT_GUIDE.md) | MCP toolsets, resources, prompts, REST security guards, and agent constitution |
| [`docs/monarr-bt/README.md`](./docs/monarr-bt/README.md) | Standalone `monarr-bt` operator guide, `[qbit]` compat, Docker & `systemd` runbooks |
| [`docs/monarr-bt/TRACKER_COMPLIANCE.md`](./docs/monarr-bt/TRACKER_COMPLIANCE.md) | Private-tracker staff compliance dossier (BEP matrix, announce state machine, interop lab) |
| [`docs/WHITELIST_AUDIT.md`](./docs/WHITELIST_AUDIT.md) | Gazelle/Ocelot invariants, BEP-27 isolation, BEP-47 padding, and outage resilience |
| [`monarr.example.toml`](./monarr.example.toml) | Full `monarr` configuration reference |
| [`deploy/monarr-bt/monarr-bt.example.toml`](./deploy/monarr-bt/monarr-bt.example.toml) | Standalone `monarr-bt` configuration reference |
| [`CHANGELOG.md`](./CHANGELOG.md) | Release history for `monarr` and `monarr-bt` |
| [`CONTRIBUTING.md`](./CONTRIBUTING.md) | Toolchain setup, verification gates, privacy hygiene, and contribution guide |
| [`SECURITY.md`](./SECURITY.md) | Supported versions, vulnerability reporting, and security boundaries |
| [`CODE_OF_CONDUCT.md`](./CODE_OF_CONDUCT.md) | Contributor Covenant v2.1 community standards |

---

## License

Monarr is dual-licensed under your choice of either:

- **MIT License** — see [`LICENSE-MIT`](./LICENSE-MIT)
- **Apache License, Version 2.0** — see [`LICENSE-APACHE`](./LICENSE-APACHE)
