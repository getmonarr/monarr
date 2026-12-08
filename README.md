<div align="center">

<img src="./docs/assets/monarr-icon.svg" width="88" height="88" alt="Monarr" />

# Monarr

**Single-binary modular Rust control plane for the `*arr` media stack, private-tracker BitTorrent (`monarr-bt v0.2.0` GA), media serving, and agentic MCP operations.**

<p>
  <a href="https://github.com/getmonarr/monarr/releases/tag/monarr-bt-v0.2.0"><img src="https://img.shields.io/badge/monarr--bt-v0.2.0%20GA-16a34a.svg" alt="monarr-bt v0.2.0 GA" /></a>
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

Self-hosted media automation typically spreads across a dozen `.NET`, Python, and Go containers—each maintaining its own SQLite database, polling loop, API key bridge, and fragile filesystem path mapping. **Monarr** collapses that stack into pure-Rust binaries (`#![forbid(unsafe_code)]`, pure-Rust `rustls` + `ring`, zero Node.js runtime) built on a shared `PRAGMA locking_mode = EXCLUSIVE` (`PRAGMA synchronous = FULL`) SQLite WAL substrate, a write-only AES-256-GCM `SecretVault`, and an in-process `EventBus`:

- **Standalone `monarr-bt v0.2.0` (GA):** A standalone, memory-safe private-tracker BitTorrent daemon & MCP server (`Monarr/0.2.0` / `-MN0200-`) with **zero public discovery compiled in** (`PUBLIC_DISCOVERY_COMPILED == false`), signed multi-arch OCI & musl binaries, optional qBittorrent Web API v2 compatibility, and optional remote-only CAPMail v0.1 capability auth & HITL approvals.
- **Unified `monarr` (`0.1.0`) control plane:** Modular single-binary automation for the `*arr` ecosystem (`default = ["full"]` or lean `nas-mediacenter` / `arr-ecosystem` Cargo profiles), toggleable cleanly via `[modules]` in `monarr.toml`, the Web UI, or MCP.
- **Hardlink & HnR safety by construction:** Every import, deletion, prune, and transcode plan verifies POSIX `(dev, ino, nlink)` link counts, Copy-on-Write breaks (`break_hardlink_cow()`), `O_NOFOLLOW` symlink-escape guards, and Guardian hit-and-run locks before modifying disk state.
- **Agent-native & browser-native:** Operate headlessly via native **Model Context Protocol (MCP)** (`stdio` or Bearer/`cap1.` HTTP `POST /mcp`) and authenticated `/api/v1/*`, or via the embedded **Leptos CSR WebAssembly UI** (`<= 1 MiB` gzipped).

```mermaid
flowchart LR
  Monarr["monarr (0.1.0)<br/>Unified *arr + Web UI + MCP"] --> Sub["Shared Rust Substrate<br/>SQLite WAL (EXCLUSIVE) · AES-256-GCM Vault<br/>EventBus · StorageEngine (dev, ino, nlink)"]
  Sub --> Caps["26 Feature Modules<br/>indexers · bt-native / bt-external / usenet<br/>media-tv / media-movies · crossseed / guardian / racer<br/>arr-ecosystem · horizon / mediaserver / plex"]
  Sub --> UI["Embedded Leptos/WASM UI<br/>(<= 1 MiB gz · WebGL2 Globe · /requests PWA)"]
  Bt["monarr-bt v0.2.0 GA<br/>(Monarr/0.2.0 · -MN0200- · Zero DHT/PEX/LSD)"] --> BtCtrl["MCP (stdio / POST /mcp) · /api/v1/*<br/>Optional [qbit] /api/v2/* · Remote-Only [capmail]"]
```

---

## `monarr-bt v0.2.0` GA Highlights

The standalone [`monarr-bt`](./docs/monarr-bt/README.md) daemon ships as **General Availability (`monarr-bt-v0.2.0`)** with compile-time private-tracker quarantine and fail-closed defaults:

- **Compile-Time Locked Wire Identity (`Monarr/0.2.0` / `-MN0200-`):** `User-Agent` and Peer-ID prefix are derived at compile time from `CARGO_PKG_VERSION`, preserved with RFC-3986 unreserved encoding (`peer_id=-MN0200-...`), and never spoof third-party clients.
- **All Public Switches Off & Compiled Out (`default = []`):** `crates/monarr-bt` compiles out `bt-public-discovery` (`PUBLIC_DISCOVERY_COMPILED == false`)—removing Mainline DHT (BEP-5), PEX (BEP-11), LSD (BEP-14), `ut_metadata` magnets (BEP-9), and HTTP WebSeeds (BEP-19) from shipped release artifacts. Public toggles default to `false` (`enable_{dht,pex,lsd,webseeds}_public = false`, `private_tracker_mode = "always_strict"`, `require_private_torrents = true`, `use_default_strict_whitelist = true`). Opt-in `bt-public-bench` (benchmark/soak builds only) hard-blocks every `private=1`, strict-whitelist, or passkey-bearing torrent at admission, announce, and socket guard boundaries.
- **Private-Tracker Protocol & Storage Resilience:**
  - Enforces BEP-3 (`trackerid` echo, `compact=1`), BEP-6 Fast Extension, BEP-7 dual-stack hints (auto-suppressed with proxy), BEP-12 tier shuffling, BEP-15 UDP trackers & scrape, BEP-23 compact peer lists, BEP-27 strict single-tracker isolation & parked `stopped` queue, BEP-29 uTP, BEP-31 retry directives, BEP-47 virtual zero padding files (`attr=p`), BEP-48 HTTP(S)/UDP `/scrape`, BEP-52 hybrid v1/v2 parsing, and MSE/PE encryption.
  - Hardens daemon stability with an adaptive host-memory pressure guard (`classify_memory_pressure`), Linux `musl` `mimalloc` allocator, outage-safe `dormant` tracker state machine, sparse peer bitfield byte-skipping, bounded parallel graceful shutdown (`flush_stopped_announces` with `numwant=0`), hardlink Copy-on-Write (`break_hardlink_cow()`), `O_NOFOLLOW` symlink checks, and crash-atomic `0600`/`0700` fastresume files.
- **Optional qBittorrent WebAPI v2 Compat (`[qbit]`):** Opt-in `/api/v2/*` shim (`enabled = false` by default, `404` when disabled) for Sonarr, Radarr, Prowlarr, and `cross-seed` with fail-closed auth, 5-attempt lockout (`429`), `Origin`/`Referer` CSRF validation, SSRF-safe URL resolution, `download_roots` containment, `setPreferences` refusal of `dht`/`pex`/`lsd = true`, and `DeletePolicy::SafeHardlink`.
- **Optional Remote-Only CAPMail v0.1 (`[capmail]`, `crates/monarr-capmail`):** Strictly restricted to `[daemon].deployment_mode = "remote"` + `[capmail].enabled = true` (rejected fail-closed on local installs, with zero `.capmail.key` and `404` on `/api/v1/capmail/*`). Provides `0600` Ed25519 key custody, attenuable `cap1.<b64url>` capability tokens, SQLite/in-memory cascade revocation, SSRF-safe `EventBus` alerts, tamper-locked `[capmail]` config patches, and cryptographic single-use `A2aApprovalDecision` HITL approvals.

---

## 60-Second Quick Start

### Path A: Standalone `monarr-bt v0.2.0` (Prebuilt Binary / OCI / `systemd`)

[`deploy/monarr-bt/`](./deploy/monarr-bt/monarr-bt.example.toml) ships hardened static `musl` binaries, signed multi-arch Alpine `3.21` OCI images (`ghcr.io/getmonarr/monarr-bt:v0.2.0`), and a sandboxed `systemd` unit (`MemoryMax=256M`, `ProtectSystem=strict`). Every tagged `monarr-bt-vM.m.p` release publishes `SHA256SUMS.txt`, a Cosign signature bundle, CycloneDX SBOMs, `cargo-tree` lock records, and SLSA build provenance attestations.

#### Verify Release Artifacts (`monarr-bt-v0.2.0`)

```bash
# Verify signed multi-arch OCI image provenance (Cosign keyless OIDC)
cosign verify ghcr.io/getmonarr/monarr-bt:v0.2.0 \
  --certificate-identity-regexp "^https://github.com/getmonarr/monarr/" \
  --certificate-oidc-issuer "https://token.actions.githubusercontent.com"

# Verify release archives, SHA256SUMS.txt, and GitHub SLSA attestation
sha256sum -c SHA256SUMS.txt
cosign verify-blob --bundle SHA256SUMS.txt.sigstore.json \
  --certificate-identity-regexp "^https://github.com/getmonarr/monarr/" \
  --certificate-oidc-issuer "https://token.actions.githubusercontent.com" \
  SHA256SUMS.txt
gh attestation verify monarr-bt-v0.2.0-x86_64-unknown-linux-musl.tar.gz --owner getmonarr
```

#### Run via Docker Compose ([`deploy/monarr-bt/docker-compose.yml`](./deploy/monarr-bt/docker-compose.yml))

```bash
mkdir -p config downloads && chmod 0700 config
docker compose -f deploy/monarr-bt/docker-compose.yml run --rm \
  --entrypoint /usr/local/bin/monarr-bt monarr-bt init --dir /config
docker compose -f deploy/monarr-bt/docker-compose.yml up -d --build
```

#### Run Natively or Under `systemd` ([`deploy/monarr-bt/monarr-bt.service`](./deploy/monarr-bt/monarr-bt.service))

```bash
# 1. Generate 0700 state dirs and 0600 fail-closed config (pass --remote for CAPMail-capable remote hosts, --qbit for /api/v2/*)
monarr-bt init --dir ./monarr-bt-data
monarr-bt verify-config --config ./monarr-bt-data/monarr-bt.toml

# 2. Start daemon (default bind: 127.0.0.1:8790 HTTP/MCP, 0.0.0.0:6881 BitTorrent)
monarr-bt serve --config ./monarr-bt-data/monarr-bt.toml

# 3. Live HTTP diagnostics, torrent add, and stdio MCP bridge (no SQLite EXCLUSIVE lock conflict)
monarr-bt status --config ./monarr-bt-data/monarr-bt.toml
monarr-bt doctor --config ./monarr-bt-data/monarr-bt.toml
monarr-bt add /path/to/release.torrent --config ./monarr-bt-data/monarr-bt.toml --category movies
monarr-bt mcp --config ./monarr-bt-data/monarr-bt.toml --connect http://127.0.0.1:8790/mcp

# 4. Optional remote-only CAPMail capability management (requires deployment_mode = "remote" + [capmail].enabled = true)
monarr-bt capmail identity --config ./monarr-bt-data/monarr-bt.toml
monarr-bt capmail mint --config ./monarr-bt-data/monarr-bt.toml --preset arr --ttl-secs 3600
```

Build the shipped zero-discovery `monarr-bt` binary from source:

```bash
cargo build --release --locked -p monarr-bt-cli --bin monarr-bt --no-default-features
```

### Path B: Unified `monarr` via Docker Compose & Unraid

Keep downloads and media under one shared `/data` mount so imports execute as atomic POSIX hardlinks (`stop_grace_period: 25s` ensures SQLite WAL checkpoints cleanly on shutdown). See [`docker-compose.yml`](./docker-compose.yml) and [`docker/unraid/my-monarr.xml`](./docker/unraid/my-monarr.xml).

```bash
mkdir -p config data

# Build and start locally (override MONARR_FEATURES=nas-mediacenter for a lean build,
# or set MONARR_IMAGE=ghcr.io/getmonarr/monarr:latest to run a published image)
docker compose up -d --build

# Open http://127.0.0.1:8787
```

> **Unraid:** Import `https://raw.githubusercontent.com/getmonarr/monarr/main/docker/unraid/my-monarr.xml` and map `/data` to your unified TRaSH-compatible share (`/mnt/user/data`).

### Path C: Build Unified `monarr` from Source (`cargo`)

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

## Workspace Crates & Cargo Feature Matrix

The Cargo workspace in [`Cargo.toml`](./Cargo.toml) organizes **28 workspace members** (26 library crates under `crates/` plus `bin/monarr` and `bin/monarr-bt`), with `crates/monarr-ui` built separately to WASM via [`scripts/build_ui_wasm.sh`](./scripts/build_ui_wasm.sh):

| Layer | Crates / Binaries | Responsibility |
|---|---|---|
| **Binaries** | `monarr` (`0.1.0`, [`bin/monarr`](./bin/monarr/Cargo.toml)), `monarr-bt-cli` (`0.2.0`, [`bin/monarr-bt`](./bin/monarr-bt/Cargo.toml)) | Unified `*arr` daemon/CLI (`monarr`) and standalone private-tracker BT + MCP daemon (`monarr-bt`) |
| **Core Substrate** | `monarr-core`, `monarr-db`, `monarr-storage`, `monarr-kernel` | Typed errors, config, AES-256-GCM `SecretVault`, URL redaction, SQLite WAL `EXCLUSIVE`, POSIX `(dev, ino, nlink)` engine, `EventBus` |
| **BitTorrent & Transport** | `monarr-metainfo`, `monarr-bt` (`0.2.0`), `monarr-qbit-compat`, `monarr-clients`, `monarr-usenet` | BEP-27 private-tracker BT engine, `/api/v2/*` qBittorrent shim, external qBit/Transmission adapters, Usenet clients |
| **Discovery & Media** | `monarr-indexers`, `monarr-scoring`, `monarr-media`, `monarr-horizon`, `monarr-arr`, `monarr-postprocess` | Token-bucket/quota indexers, TRaSH custom-format scoring, TV/Movie catalogs, schedule radar, `*arr` bridges, subtitles/collections |
| **Seed Ops & Serving** | `monarr-crossseed`, `monarr-guardian`, `monarr-racer`, `monarr-maker`, `monarr-mediaserver`, `monarr-livetv`, `monarr-plex`, `monarr-transition` | Cross-seeding, HnR/ratio guards, racing, BEP-27 `.torrent` creation, `/media`, Live TV, Plex drift audit, migration cutover |
| **Interfaces & UI** | `monarr-web`, `monarr-mcp`, `monarr-capmail`, `monarr-ui` (WASM) | Axum REST/compat APIs, MCP toolsets/resources/prompts, remote-only CAPMail v0.1 (`cap1.`, Ed25519, HITL), Leptos CSR UI |

### Binary Profiles (`bin/monarr/Cargo.toml` & `bin/monarr-bt/Cargo.toml`)

| Target / Profile | Manifest | Included Capabilities | Purpose |
|---|---|---|---|
| `monarr-bt` (`monarr-bt-cli`, `v0.2.0` GA) | [`bin/monarr-bt/Cargo.toml`](./bin/monarr-bt/Cargo.toml) | `monarr-bt` (`default = []`, `bt-public-discovery` compiled out), `monarr-qbit-compat`, `monarr-mcp` (`core`, `bt`, `transfers`), `monarr-capmail` (`remote`-only) | Standalone private-tracker BT daemon |
| `monarr` (`default = ["full"]`, `0.1.0`) | [`bin/monarr/Cargo.toml`](./bin/monarr/Cargo.toml) | All 25 capability flags below (excludes `bt-public-bench`) | Full unified control plane |
| `monarr` (`--features nas-mediacenter`) | [`bin/monarr/Cargo.toml`](./bin/monarr/Cargo.toml) | `indexers`, `bt-external`, `media-tv`, `media-movies`, `media-subtitles`, `media-feeds`, `crossseed`, `guardian`, `racer`, `collections`, `policy-sync`, `requests`, `retention`, `plex`, `horizon`, `web`, `mcp` | Lean NAS / Plex MediaCenter footprint |
| `monarr` (`--features arr-ecosystem`) | [`bin/monarr/Cargo.toml`](./bin/monarr/Cargo.toml) | `media-feeds`, `transcode`, `integrity`, `collections`, `policy-sync`, `requests`, `retention`, `notifications`, `live-tv` | Extended `*arr` lifecycle bundle |
| `bt-public-bench` *(opt-in only)* | [`bin/monarr/Cargo.toml`](./bin/monarr/Cargo.toml), [`bin/monarr-bt/Cargo.toml`](./bin/monarr-bt/Cargo.toml) | Enables `monarr-bt/bt-public-discovery` with hard `private=1` & strict-whitelist quarantine | Benchmark/soak testing only (never shipped default) |

### Individual Cargo Features (`bin/monarr/Cargo.toml`)

| Domain | Feature Flag | Backing Crate(s) | Scope |
|---|---|---|---|
| **Discovery & Feeds** | `indexers` | `monarr-indexers` | Multi-indexer hub, token buckets, hourly quota budgets, Torznab/Newznab & native tracker APIs |
| | `racer` | `monarr-racer` | Sub-second IRC / RSS release racing and filter evaluation |
| | `media-feeds` | `monarr-arr/feeds`, `monarr-postprocess` | YouTube / `ytdl-sub` preset import and non-tracker RSS ingestion |
| | `horizon` | `monarr-horizon` | Multi-source TV & movie release schedule radar and bounded LLM curator |
| **Transport & Seeding** | `bt-native` | `monarr-bt`, `monarr-clients` | Pure-Rust BitTorrent engine (`Monarr/0.2.0`, `-MN0200-`) |
| | `bt-public-bench` | `bt-native`, `monarr-bt/bt-public-discovery` | Opt-in benchmark/public-swarm flag (never in `full`, `nas-mediacenter`, or default `monarr-bt`) |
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

## Security & Private-Tracker Compliance

| Control | Implementation & Guarantee |
|---|---|
| **Memory safety** | Workspace-wide `#![forbid(unsafe_code)]` in [`Cargo.toml`](./Cargo.toml) (`panic = "abort"` in release); zero C/C++ FFI in `monarr-bt`. |
| **Write-only AES-256-GCM Vault** | [`SecretVault`](./crates/monarr-core/src/vault.rs) seals API keys and tracker passkeys with `ring::aead::AES_256_GCM` bound to `monarr-secret-v1:<key>` AAD, `zeroize`, and `0600` key files; plaintext secrets are never printed and passkeys/tokens are auto-redacted across logs, errors, telemetry, and MCP. |
| **Exclusive SQLite WAL** | `monarr.db` opens with `PRAGMA locking_mode = EXCLUSIVE` (preventing host `-shm` exposure) and `PRAGMA synchronous = FULL` with graceful WAL truncation on shutdown. |
| **Strict browser CSP & HTTP hardening** | Embedded UI enforces `Content-Security-Policy: default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; ... object-src 'none'; frame-ancestors 'none'`, `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, DNS-rebinding `Host` allowlists, per-IP auth lockout (`429`), and anti-LAN-spoofing header checks. |
| **SSRF & path-traversal containment** | `net_guard` blocks loopback, RFC1918, link-local, CGNAT, NAT64, multicast, and ports `< 1024` across tracker/peer/redirect URLs; disk I/O enforces canonical `download_roots` prefix containment, `ensure_no_symlink_escape()`, `O_NOFOLLOW`, and hardlink Copy-on-Write (`break_hardlink_cow()`). |
| **Compile-time BEP-27 quarantine** | [`monarr-bt`](./crates/monarr-bt/Cargo.toml) keeps `bt-public-discovery` compiled out by default (`PUBLIC_DISCOVERY_COMPILED == false`): DHT, PEX, LSD, `ut_metadata` (magnets), and WebSeeds are absent, and BEP-10 is cleared on private swarms. |
| **Immutable wire identity** | `User-Agent` and Peer-ID prefix (`Monarr/0.2.0` / `-MN0200-` from `monarr-bt`'s `CARGO_PKG_VERSION`) are derived at compile time, preserved with RFC-3986 unreserved encoding, and never spoof third-party clients. |
| **Strict-whitelist routing** | `use_default_strict_whitelist = true` blocks unapproved `native_bt` announces to strict-whitelist trackers (`broadcasthe.net`, `landof.tv`, `passthepopcorn.me`) fail-closed unless explicitly authorized in `approved_private_trackers` after staff whitelisting; `bt-route` pins strict trackers to whitelisted external clients. |
| **Remote-only CAPMail & HITL** | [`monarr-capmail`](./crates/monarr-capmail/Cargo.toml) is hard-disabled on `deployment_mode = "local"` installs (no `.capmail.key`, `404` on `/api/v1/capmail/*`); remote deployments enforce `0600` Ed25519 key custody, auth-before-parse `cap1.` capability tokens, cascade revocation, tamper-locked `[capmail]` config, and signed `A2aApprovalDecision` remote HITL. |

---

## Embedded UI & Headless Agent Control

### Zero-Node.js Leptos CSR WebAssembly UI (`monarr`)

- **Single-binary asset bundle:** Built with pure Rust (`Leptos CSR`, `wasm-bindgen`, `wasm-opt -Oz`) via [`scripts/build_ui_wasm.sh`](./scripts/build_ui_wasm.sh) under a hard **`<= 1 MiB` gzipped** budget (WASM + JS + CSS + WebGL2 `globe.js`).
- **Power-console workspaces:** 8 navigation domains (`Overview`, `Library`, `Schedule`, `Requests`, `Pipeline`, `Globe`, `Ops`, `Settings`), global command palette (`Cmd/Ctrl+K`), keyboard chord navigation (`g` + view key), Incognito mask (`Shift+I`), and an isolated requester PWA at `/requests`.

### Headless MCP & Compatibility APIs

- **Native MCP (`stdio` & `POST /mcp`):** Disable the browser UI (`[web].enable_ui = false`) on `monarr` or run standalone `monarr-bt`, and connect agents over `stdio` (`monarr mcp` / `monarr-bt mcp --connect ...`) or authenticated `POST /mcp` (`<= 2 MiB` JSON-RPC payloads). Untrusted external metadata (torrent titles, indexer results, tracker messages) is fenced (`<<<UNTRUSTED_DATA>>>`), and destructive mutations enforce a two-phase dry-run preview -> single-use `confirm_token` (`300s` TTL) — plus optional remote Ed25519 `A2aApprovalDecision` HITL when `[capmail]` is active on remote `monarr-bt` hosts.
- **REST, Metrics & `*arr` / Downloader Shims:** Exposes authenticated `/api/v1/*` routes, OpenMetrics (`/api/v1/metrics` on `monarr`, `/metrics` on `monarr-bt`), and opt-in compatibility shims for qBittorrent (`/qbit/api/v2/*` on `monarr`; `/api/v2/*` when `[qbit].enabled = true` on `monarr-bt`), Sonarr (`/sonarr/api/v3/*`), Radarr (`/radarr/api/v3/*`), Seerr (`/seerr/*`), and Torznab (`/torznab/*`).

---

## Documentation Map

| Document | Audience & Topics |
|---|---|
| [`docs/monarr-bt/README.md`](./docs/monarr-bt/README.md) | Standalone `monarr-bt v0.2.0` GA operator guide, `[qbit]` compat, remote-only `[capmail]`, Docker & `systemd` runbooks |
| [`docs/monarr-bt/TRACKER_COMPLIANCE.md`](./docs/monarr-bt/TRACKER_COMPLIANCE.md) | Private-tracker staff compliance dossier (`Monarr/0.2.0` / `-MN0200-`, BEP matrix, announce state machine, interop lab) |
| [`docs/WHITELIST_AUDIT.md`](./docs/WHITELIST_AUDIT.md) | Gazelle/Ocelot & UNIT3D invariants, BEP-27 isolation, BEP-47 padding, storage faults & outage resilience |
| [`docs/MCP_AND_API_AGENT_GUIDE.md`](./docs/MCP_AND_API_AGENT_GUIDE.md) | MCP toolsets, resources, prompts, REST security guards, `cap1.` capabilities, and agent constitution |
| [`docs/arr-ecosystem-architecture.md`](./docs/arr-ecosystem-architecture.md) | 6-archetype decomposition, SQLite schema graph, quota lanes, and inode safety |
| [`crates/monarr-bt/src/public_discovery/README.md`](./crates/monarr-bt/src/public_discovery/README.md) | Compile-time quarantine & physical removal guide for `bt-public-discovery` |
| [`monarr.example.toml`](./monarr.example.toml) | Full `monarr` configuration reference |
| [`deploy/monarr-bt/monarr-bt.example.toml`](./deploy/monarr-bt/monarr-bt.example.toml) | Standalone `monarr-bt` configuration reference |
| [`CHANGELOG.md`](./CHANGELOG.md) | Release history for `monarr` and `monarr-bt` |
| [`CONTRIBUTING.md`](./CONTRIBUTING.md) | Toolchain setup, verification gates, privacy hygiene, and contribution guide |
| [`SECURITY.md`](./SECURITY.md) | Supported versions, private vulnerability reporting, and security boundaries |
| [`CODE_OF_CONDUCT.md`](./CODE_OF_CONDUCT.md) | Contributor Covenant v2.1 community standards |

---

## License

Monarr is dual-licensed under your choice of either:

- **MIT License** — see [`LICENSE-MIT`](./LICENSE-MIT)
- **Apache License, Version 2.0** — see [`LICENSE-APACHE`](./LICENSE-APACHE)
