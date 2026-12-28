<div align="center">

<img src="./docs/assets/monarr-icon.svg" width="88" height="88" alt="Monarr" />

# Monarr

**Monarr brings media search, download management, library automation, playback and MCP into one modular Rust application.**

<p>
  <a href="https://github.com/getmonarr/monarr/actions/workflows/ci.yml"><img src="https://github.com/getmonarr/monarr/actions/workflows/ci.yml/badge.svg" alt="Workspace CI" /></a>
  <a href="https://github.com/getmonarr/monarr/actions/workflows/privacy-security-guard.yml"><img src="https://github.com/getmonarr/monarr/actions/workflows/privacy-security-guard.yml/badge.svg" alt="Privacy &amp; Security Guard" /></a>
  <a href="./LICENSE-MIT"><img src="https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-0ea5e9.svg" alt="License: MIT / Apache-2.0" /></a>
  <a href="./Cargo.toml"><img src="https://img.shields.io/badge/Rust-1.99%2B-dea584.svg" alt="Rust 1.99+" /></a>
  <a href="./Cargo.toml"><img src="https://img.shields.io/badge/%23!%5Bforbid(unsafe__code)%5D-enforced-16a34a.svg" alt="#![forbid(unsafe_code)]" /></a>
</p>

</div>

---

<a id="60-second-quick-start"></a>

## Start here

Choose one way to start Monarr. You can browse an existing library without connecting a downloader. [What Monarr does in plain English](./docs/MONARR_IN_PLAIN_ENGLISH.md)

### Docker Compose

From the repository folder, start the default service with [Docker Compose](./docker-compose.yml). The default configuration keeps settings in `./config` and mounts `./data` as `/data`. Keep downloads and media on the same filesystem if you want hard links.

```bash
mkdir -p config data
docker compose up -d --build
```

<details>
<summary>Use the smaller NAS build or a published image</summary>

For the smaller build, run `MONARR_FEATURES=nas-mediacenter docker compose up -d --build` in place of the second command. To use a published version, run `MONARR_IMAGE=ghcr.io/getmonarr/monarr:latest docker compose up -d --no-build --pull always`. A published version can differ from this checkout.

</details>

On **Unraid**, import the [Monarr template](https://raw.githubusercontent.com/getmonarr/monarr/main/docker/unraid/my-monarr.xml) and map `/data` to your media share, for example `/mnt/user/data`.

<details>
<summary>Build from source with Cargo instead</summary>

Requires **Rust 1.99+** (pinned via [`rust-toolchain.toml`](./rust-toolchain.toml)) and, if rebuilding the WASM UI via [`scripts/build_ui_wasm.sh`](./scripts/build_ui_wasm.sh), `wasm32-unknown-unknown`, `wasm-bindgen-cli` (`0.2.130`), **Binaryen** (`wasm-opt` + `wasm-split`), and `node` (build-time syntax & WebAssembly module preflight only).

```bash
# 1. Generate a documented, safe-by-default monarr.toml
cargo run --locked -p monarr -- init-config --output monarr.toml

# 2. Verify SQLite WAL health, same-filesystem hardlink preflight, and compiled modules
cargo run --locked -p monarr -- check

# 3. Start the server on this computer
cargo run --locked -p monarr -- serve --bind 127.0.0.1:8787
```

Leave the server running. Open a second terminal for other commands.

</details>

### Sign in and choose a task

Open [Monarr on this computer](http://127.0.0.1:8787). If you set an administrator token, use it to sign in. Otherwise, look for the first-run token in `./config/bootstrap.token` with the default Compose setup or `./monarr-data/bootstrap.token` with the example source configuration. Keep it private. See [first sign-in and credential storage](./docs/OPERATIONS.md#1-day-0-bootstrap--credential-custody) if your paths differ.

| I want to… | Where to start |
|---|---|
| Watch or read something I own | Open a title in **Library**. If your shows or movies are missing, choose **Browse my existing library** in Setup and check that Monarr can read the folders. Choose **Import folders** to review folder paths and title counts across your library. **Import to library** scans those folders again. Leave automatic downloads off to browse new titles without monitoring them. |
| Find something new | Search for a title in **Find & Add**. When results appear, turn **Allow automatic downloads** off to see **Add to library**, or on to see **Add and monitor**. To pick a release yourself, open the saved title and choose **Interactive Search**, then **Download now**. |
| Connect qBittorrent | [Check one series](./docs/TV_WITH_QBITTORRENT.md) or [try a separate movie profile](./docs/TV_WITH_QBITTORRENT.md#check-an-independent-movie-profile). [Check the category and providers](./docs/TV_WITH_QBITTORRENT.md#check-the-category-and-provider) before downloading. |
| Free space or check interrupted cleanup | In **Library → All Media**, choose **Review duplicates** on a title to move copies to recovery. **Library → Duplicates** handles [permanent deletion](./docs/DUPLICATE_REVIEW.md#delete-replaced-files-across-the-library) and [checks after an interruption](./docs/DUPLICATE_REVIEW.md#if-cleanup-was-interrupted). |

[Find a task by screen](./docs/MONARR_FIRST_USE_REVIEW.md#walk-through-the-screens) or [check what a confirmation will change](./docs/MONARR_FIRST_USE_REVIEW.md#before-you-confirm).

> **Mycelium (Swarm)** is an optional private transfer service. The full and NAS builds include its [local engine](./crates/monarr-bt). Monarr reads `swarm` under `[modules]` in `monarr.toml` at startup. Changes require a restart. Keep `swarm = false` in production while the [release checks](./docs/design/monarr-swarm-handoff.md) remain open.

<details>
<summary>Optional commands, backups, health checks and remote control</summary>

```bash
# Run native MCP over stdio for headless agent control
cargo run --locked -p monarr -- mcp

# Inspect release parsing & custom-format scoring against a quality profile
cargo run --locked -p monarr -- explain-release \
  "Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX.DV.TrueHD.Atmos-FraMeSToR" \
  --profile uhd-remux

# Create a BEP-27 private .torrent with automatic piece sizing
cargo run --locked -p monarr -- make-torrent /path/to/release \
  --announce https://tracker.example/announce \
  --source MYTAG
```

Read the [implementation plan and acceptance checks](./docs/IMPLEMENTATION_PLAN.md) and the [Day-0 & Day-2 Operations Runbook](./docs/OPERATIONS.md) for bootstrap tokens, online database backups, zero-disruption drain upgrades, rollback recovery, and systemd deployment ([`deploy/monarr.service`](./deploy/monarr.service)). On Unix, the same user can run `status`, `modules`, `transfers`, `guardian-audit`, `db {check,checkpoint,backup}`, `drain`, and `mcp` online against a running daemon via its `0600` `.cli.sock` control socket.

Use `GET /livez` to check that the HTTP listener responds and `GET /readyz` for the drain- and database-aware readiness check (`503` while draining or when SQLite is unavailable). Configure `[mcp].http_path` to change the default `/mcp` endpoint. Remote HTTP `/mcp` is disabled by default and requires both `[web].enable_mcp_http = true` and `[mcp].enable_http = true`.

Compile a smaller profile with `cargo build --release --locked -p monarr --no-default-features --features nas-mediacenter`. Additional CLI workflows include `status`, `transfers`, `guardian-audit`, `modules`, `import-arr`, `bt-route`, `bt-migrate`, `secrets`, `db`, `transition`, `horizon`, `plex`, `metadata`, `feeds`, `collections`, `policy`, `cross-seed`, and `guardian`.

</details>

## Why Monarr?

The same application handles requests, downloads, imports, playback and cleanup. The browser, command line and MCP tools use a shared catalog. Guardian checks whether removing a file could disrupt sharing. The [reliability review](./docs/MONARR_RELIABILITY_PLAN.md) explains what happens when a client stops responding or a task is interrupted.

<details>
<summary>Architecture and qBittorrent integration details</summary>

```mermaid
flowchart LR
  Monarr["monarr (0.1.3)<br/>Unified *arr + Web UI + MCP"] --> Sub["Shared Rust Substrate<br/>SQLite WAL (EXCLUSIVE) · AES-256-GCM Vault<br/>EventBus · StorageEngine (dev, ino, nlink)"]
  Sub --> Caps["27 Runtime Modules (6 Archetypes)<br/>indexers · bt-external (qBit 4.x/5.x, Transmission) · usenet · swarm<br/>media-tv / media-movies / media-music / media-books / media-illustrated<br/>media-feeds · crossseed · guardian · racer · horizon · web · mcp"]
  Sub --> Qbit["Deep qBittorrent Fleet Engine<br/>sync/maindata (rid) · 4.x/5.x Capabilities<br/>VPN Watchdog & Submission Gate · RemotePathMapping · SafeHardlink"]
  Sub --> UI["Embedded Leptos/WASM UI<br/>(<= 2 MiB gz · WebGL2 Globe · /requests PWA)"]
```


### qBittorrent 4.x and 5.x

- **Single-Source-of-Truth Delta Sync (`sync/maindata` + `sync/torrentPeers`):** One authoritative incremental `rid` store per qBittorrent instance with adaptive active/idle polling, explicit `Fresh | Stale | Degraded | Offline` freshness telemetry, automatic full resync on `full_update: true` / session expiry / config hot-reload, and live `/ws/events` delta push to the Web UI.
- **Automatic qBit 4.x / 5.x Version Negotiation:** Probes `app/version`, `app/webapiVersion`, and `app/buildInfo` once per session—automatically selecting `torrents/stop` & `torrents/start` (`WebAPI >= 2.11.0`, qBit 5.x) vs `torrents/pause` & `torrents/resume` (qBit 4.x), plus `stopped`/`paused`, `setTags`, `shareLimitAction`, `popularity`, `has_metadata`, `root_path`, and `private`.
- **Full Power-Console & Automation Surface:** Categories CRUD (`savePath` + `downloadPath`), Tags CRUD, Piece States map, File & Folder Rename, Tracker CRUD (with BEP-27 private-torrent guards), Queue Priority (`top`/`up`/`down`/`bottom`), Export `.torrent`, WebSeeds, multi-hash batch mutations, live redacted `log/main` + `log/peers`, VPN interface watchdog & submission gate (`networkInterfaceList` vs `current_network_interface`, blocking `add_transfer`/resume fail-closed when a bound VPN interface disconnects or disappears), and strict safe-allowlist preferences editor (hard-blocking `web_ui_*` and `autorun_*`).
- **Verified Path Mapping & `SafeHardlink`:** Multi-instance `RemotePathMapping` (`remote_prefix <-> local_prefix`) with live hardlink/`EXDEV` verification (`POST /api/v1/qbit/instances/{id}/verify-paths`), unified `SafeHardlink` unshared-file cleanup on removal, and fail-closed BTN external client version whitelist enforcement.

</details>

---

## Workspace Crates & Cargo Feature Matrix

The Cargo workspace in [`Cargo.toml`](./Cargo.toml) organizes **33 workspace members** (30 libraries plus `bin/monarr`, `bin/monarr-swarm-root` and `bin/xtask`), with `crates/monarr-ui` built separately to WASM via [`scripts/build_ui_wasm.sh`](./scripts/build_ui_wasm.sh):

| Layer | Crates / Binaries | Responsibility |
|---|---|---|
| **Binary** | `monarr` (`0.1.3`, [`bin/monarr`](./bin/monarr/Cargo.toml)) | Unified `*arr` + deep qBittorrent control plane daemon & CLI |
| **Core Substrate** | `monarr-core`, `monarr-db`, `monarr-storage`, `monarr-kernel` | Typed errors, config, AES-256-GCM `SecretVault`, URL redaction, SQLite WAL `EXCLUSIVE`, POSIX `(dev, ino, nlink)` engine, `EventBus` |
| **BitTorrent & Transport** | `monarr-metainfo`, `monarr-clients`, `monarr-usenet` | v1/v2/hybrid `.torrent` parsing & Merkle verification, deep qBittorrent 4.x/5.x & Transmission adapters, Usenet clients |
| **Mycelium** | `monarr-swarm`, `monarr-bt`, `monarr-capmail`, `monarr-swarm-crypto`, `monarr-swarm-econ`, `monarr-swarm-root` | Private transfers, peer identity, accounting and administrative tools |
| **Discovery & Media** | `monarr-indexers`, `monarr-scoring`, `monarr-media`, `monarr-horizon`, `monarr-arr`, `monarr-postprocess` | Token-bucket/quota indexers, TRaSH custom-format scoring, TV/Movie catalogs, schedule radar, `*arr` bridges, subtitles/collections |
| **Seed Ops & Serving** | `monarr-crossseed`, `monarr-guardian`, `monarr-racer`, `monarr-maker`, `monarr-mediaserver`, `monarr-livetv`, `monarr-plex`, `monarr-transition` | Cross-seeding, HnR/ratio guards, racing, BEP-27 `.torrent` creation, `/media`, Live TV, Plex drift audit, migration cutover |
| **Interfaces & UI** | `monarr-web`, `monarr-mcp`, `monarr-ui` (WASM) | Axum REST/compat APIs, MCP toolsets/resources/prompts, Leptos CSR WebAssembly UI |

### Binary Profiles (`bin/monarr/Cargo.toml`)

| Target / Profile | Manifest | Included Capabilities | Purpose |
|---|---|---|---|
| `monarr` (`default = ["full"]`, `0.1.3`) | [`bin/monarr/Cargo.toml`](./bin/monarr/Cargo.toml) | All 27 runtime modules + 3 build/CLI helpers (`maker`, `reader-check`, `media-library`) | Full unified control plane |
| `monarr` (`--no-default-features --features nas-mediacenter`) | [`bin/monarr/Cargo.toml`](./bin/monarr/Cargo.toml) | `archive`, `indexers`, `bt-external`, `maker`, `swarm`, `media-tv`, `media-movies`, `media-subtitles`, `media-feeds`, `media-music`, `media-books`, `media-illustrated`, `crossseed`, `guardian`, `racer`, `collections`, `policy-sync`, `requests`, `retention`, `live-tv`, `plex`, `horizon`, `web`, `mcp`, `reader-check` | Lean NAS / Plex MediaCenter footprint |
| `monarr` (`--no-default-features --features arr-ecosystem`) | [`bin/monarr/Cargo.toml`](./bin/monarr/Cargo.toml) | `media-feeds`, `transcode`, `integrity`, `collections`, `policy-sync`, `requests`, `retention`, `notifications`, `live-tv` | Extended `*arr` lifecycle bundle |

### Individual Cargo Features (`bin/monarr/Cargo.toml`)

Monarr separates compile-time Cargo features (`compiled`) from runtime activation (`enabled`), live health (`healthy`), qualification (`operationally_qualified`), and restart state (`restart_required`). `media-library` compiles shared catalog types without activating `bt-external` or `indexers`.

| Domain | Feature Flag | Backing Crate(s) | Scope & Runtime Qualification |
|---|---|---|---|
| **Discovery & Signal** | `indexers` | `monarr-indexers` | Multi-indexer hub, token buckets, hourly quota budgets, Torznab/Newznab & native tracker APIs (`qualified`) |
| | `racer` | `monarr-racer` | Sub-second IRC / RSS release racing and filter evaluation (`qualified`) |
| | `horizon` | `monarr-horizon` | Multi-source TV & movie release schedule radar and bounded LLM curator (`qualified`) |
| **Transport & Seeding** | `bt-external` | `monarr-clients` | Deep qBittorrent 4.x/5.x fleet engine (`sync/maindata`, VPN interface watchdog & submission gate, path mappings), Transmission adapter, per-tracker routing (`qualified`; required by `crossseed` and `guardian`), plus **Tier 3 `Preview / Read-Only`** `transfer-check` inspection for Deluge, rTorrent, aria2, and slskd |
| | `usenet` | `monarr-archive`, `monarr-usenet`, `monarr-clients` | **Tier 4 `Experimental`** (`modules.usenet = false` default) — NNTP/yEnc with opt-in PAR2 repair and isolated `usenet-worker` archive extraction (`docker-compose.usenet.yml` required on Linux containers without unprivileged `CLONE_NEWUSER`); accepts SABnzbd and NZBGet API requests when enabled. See [setup, tested formats and limits](docs/USENET_AND_RUNTIME_PLAN.md#implementation-and-validation). |
| | `swarm` | `monarr-swarm` | Optional private transfers in Mycelium. Keep `modules.swarm = false` in production. |
| | `crossseed` | `monarr-crossseed`, `monarr-clients` | In-process cross-seed search and v1/v2 Merkle hash matching (`qualified`; depends on `bt-external`) |
| | `guardian` | `monarr-guardian`, `monarr-clients` | HnR, share-limit, orphan staging, and Cleanuperr safety audits (`qualified`; depends on `bt-external`) |
| | `maker` *(CLI helper)* | `monarr-maker` | Deterministic BEP-27 v1 & BEP-52 v2/hybrid `.torrent` creation (`make-torrent`, Cargo feature only) |
| **Catalog Acquisition** | `media-tv` | `monarr-media/tv`, `monarr-arr/sonarr` | TV series tracking, quality scoring, and Sonarr v3 compat (`qualified`; uses `media-library`) |
| | `media-movies` | `monarr-media/movies`, `monarr-arr/radarr` | Movie tracking, quality scoring, and Radarr v3 compat (`qualified`; uses `media-library`) |
| | `media-feeds` | `monarr-arr/feeds`, `monarr-postprocess` | **Tier 3 `Preview / Read-Only`** (`preview_timers`) — YouTube / `ytdl-sub` preset import and non-tracker RSS ingestion (container builds support opt-in `--build-arg MONARR_MEDIA_TOOLS=true` for pinned `yt-dlp` + `deno`) |
| | `media-music` | `monarr-arr/media-music` | **Tier 3 `Preview / Read-Only`** (`shadow_preview`) — Music catalog indexing and read-only shadow coverage |
| | `media-books` | `monarr-arr/media-books`, `reader-check` | **Tier 3 `Preview / Read-Only`** (`preview_only`) — Native book/audiobook catalog indexing and validation |
| | `media-illustrated` | `monarr-arr/media-illustrated`, `reader-check` | **Tier 3 `Preview / Read-Only`** (`preview_only`, `.cbr`/`.pdf` held) — Native comic/manga catalog indexing and validation |
| | `reader-check` *(helper)* | `monarr-arr`, `monarr-archive` | Archive preflight validation shared by `media-books` and `media-illustrated` (Cargo feature only) |
| **Post-Import Ops & Policy** | `media-subtitles` | `monarr-postprocess/subtitles` | Sidecar subtitle language detection and post-processing (`qualified`) |
| | `transcode` | `monarr-arr/tdarr`, `monarr-postprocess` | Hardlink-safe copy-on-write media transcode planning (`qualified`) |
| | `integrity` | `monarr-arr/checkrr`, `monarr-postprocess` | Media container magic-byte and integrity scanning (`qualified`) |
| | `collections` | `monarr-arr/kometa`, `monarr-postprocess` | Smart collections, YAML import, Plex sync, and poster overlays (`qualified`) |
| | `policy-sync` | `monarr-arr/recyclarr` | Quality profile and custom-format YAML policy synchronization (`qualified`) |
| **Requests & Serving** | `requests` | `monarr-arr/seerr`, `monarr-plex` | Media request workflows, `/requests` portal, and `/seerr` compat (`qualified`) |
| | `retention` | `monarr-arr/maintainerr` | **Tier 3 `Preview / Read-Only`** (`guarded_preview`, permanent purge disabled) — Hardlink- and HnR-guarded retention evaluation and reversible staging |
| | `notifications` | `monarr-arr/notifiarr` | Deduplicated notification routing and alerts (`qualified`) |
| | `live-tv` | `monarr-livetv` | Live TV channels, M3U/XMLTV EPG, and streaming routes (`qualified`) |
| | `mediaserver` | `monarr-mediaserver`, `monarr-postprocess` | Built-in self-hosted `/media` streaming server (`qualified`; note: HLS seeking `> 0s` performs software video transcoding in static `musl` container builds without host GPU driver libraries) |
| | `plex` | `monarr-plex` | Plex status, 3-way drift audit, and path-scoped library scans (`qualified`) |
| **Interfaces** | `web` | `monarr-web` | Axum REST API (`/api/v1/*`), WebSockets, `*arr` compat shims, and embedded WASM UI (disabling requires daemon shutdown) |
| | `mcp` | `monarr-mcp` | Native Model Context Protocol server (`stdio` and `POST /mcp`; route/token/security-weakening changes require restart) |

---

## Security & Private-Tracker Compliance

| Control | Implementation & Guarantee |
|---|---|
| **Memory safety** | Workspace-wide `#![forbid(unsafe_code)]` in [`Cargo.toml`](./Cargo.toml) (`panic = "abort"` in release); pure-Rust `rustls` + `ring`, zero `openssl-sys`. |
| **Write-only AES-256-GCM Vault** | [`SecretVault`](./crates/monarr-core/src/vault.rs) seals qBittorrent passwords, API keys, and tracker passkeys with `ring::aead::AES_256_GCM` bound to `monarr-secret-v1:<key>` AAD, `zeroize`, and `0600` key files; plaintext secrets are never printed and passkeys/tokens are auto-redacted across logs, errors, qBit log feeds, and MCP. |
| **Exclusive SQLite WAL** | `monarr.db` opens with `PRAGMA locking_mode = EXCLUSIVE` (preventing host `-shm` exposure) and `PRAGMA synchronous = FULL` with graceful WAL truncation on shutdown. |
| **Strict browser CSP & HTTP hardening** | Embedded UI enforces `Content-Security-Policy: default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; ... object-src 'none'; frame-ancestors 'none'`, `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, DNS-rebinding `Host` allowlists, per-IP auth lockout (`429`), and anti-LAN-spoofing header checks. |
| **qBittorrent safety & path containment** | Per-instance `read_only` + `allowed_write_categories` enforcement, strict server-side safe allowlist for `app/setPreferences` (hard-blocking `web_ui_*` and `autorun_*`), canonical `RemotePathMapping` traversal rejection, and TOCTOU-safe `SafeHardlink` cleanup verifying `nlink == 1` under configured download roots. |
| **Private-tracker whitelist & BEP-27 safety** | Fail-closed BTN external client version whitelist enforcement on qBittorrent/Transmission (`monarr-core::policy`), BEP-27 private-torrent tracker CRUD guards (refusing public tracker injection onto `private=1` swarms), and zero HTML crawling of BTN. |

---

## Embedded UI & Headless Agent Control

### Zero-Node.js Leptos CSR WebAssembly UI (`monarr`)

- **Single-binary asset bundle:** The [UI build](./scripts/build_ui_wasm.sh) packages Leptos, WebAssembly and browser bindings. `xtask bundle` checks the versioned startup assets against **2 MiB gzipped** and the on-demand Rust globe module and bindings against **64 KiB gzipped**.
- **Power-console workspaces:** 7-landmark navigation (`Overview`, `Library` [incl. `Schedule`], `Requests`, `Pipeline`, `Globe`, `Ops`, `Settings`), global command palette (`Cmd/Ctrl+K`), keyboard chord navigation (`g` + view key), live qBittorrent fleet & VPN status strip, slide-over Torrent Inspector, Incognito mask (`Shift+I`), and an isolated requester PWA at `/requests`.

### Headless MCP & Compatibility APIs

- **Native MCP (`stdio` & `POST /mcp`):** Disable the browser UI (`[web].enable_ui = false`) and connect agents over `stdio` (`monarr mcp`) or authenticated `POST /mcp` (`<= 24 MiB` JSON-RPC payloads). Untrusted external metadata (torrent titles, indexer results, tracker messages, qBittorrent logs) is fenced (`<<<UNTRUSTED_DATA>>>`), and destructive mutations enforce a two-phase dry-run preview -> single-use `confirm_token` (`300s` TTL).
- **REST, Metrics & `*arr` Shims:** Exposes authenticated `/api/v1/*` routes (including `/api/v1/qbit/instances/*` and `/api/v1/transfers/*`), OpenMetrics (`/api/v1/metrics`), and opt-in compatibility shims for Sonarr (`/sonarr/api/v3/*`), Radarr (`/radarr/api/v3/*`), Seerr (`/seerr/*`), and Torznab (`/torznab/*`).

---

## Documentation Map

| Document | Audience & Topics |
|---|---|
| [`docs/OPERATIONS.md`](./docs/OPERATIONS.md) | Day-0 `bootstrap.token` & K8s Vault mounts, `/livez` vs `/readyz`, least-privilege Prometheus scraping, online `.cli.sock` DB backups, zero-disruption drain upgrades, rollback, and `main` rulesets |
| [`deploy/monarr.service`](./deploy/monarr.service) | Hardened bare-metal `systemd` service unit for `monarr` (paired with [`deploy/monarr-qbit@.service`](./deploy/monarr-qbit@.service)) |
| [Review duplicates and free disk space](./docs/DUPLICATE_REVIEW.md) | Compare copies, move files to recovery, restore them or review permanent deletion |
| [`docs/QBITTORRENT_INTEGRATION.md`](./docs/QBITTORRENT_INTEGRATION.md) | Unmodified qBittorrent v5.3.1 Modes A/B/C, pinned release manifest, `MigrationVersion=12`, Bearer/Cookie sync split, BTN/PTP compliance, single-`SIGTERM` shutdown, and `torrents.db` backups |
| [`docs/MCP_AND_API_AGENT_GUIDE.md`](./docs/MCP_AND_API_AGENT_GUIDE.md) | MCP toolsets, qBittorrent fleet tools, resources, prompts, REST security guards, and agent constitution |
| [`docs/arr-ecosystem-architecture.md`](./docs/arr-ecosystem-architecture.md) | 6-archetype decomposition, SQLite schema graph, quota lanes, and inode safety |
| [Monarr in plain English](./docs/MONARR_IN_PLAIN_ENGLISH.md) | What changes for someone setting up, finding, downloading and cleaning up media |
| [Monarr on the first visit](./docs/MONARR_FIRST_USE_REVIEW.md) | Where to start on each screen, which actions affect files and what changed on phones |
| [Reliability and usability review](./docs/MONARR_RELIABILITY_PLAN.md) | Findings after the Swarm merge, fixes, remaining failure cases, priorities and measurable acceptance criteria |
| [Architecture gap implementation plan](./docs/ARCHITECTURE_GAP_PLAN.md) | Risk priorities, dependencies, implementation steps, acceptance checks and rollback for the December 14 review |
| [Monarr finish plan](./docs/ROADMAP.md) | [Current audit](./docs/arr-rebuild/evidence/status-2026-12-13.md), [next TV and movie checks](./docs/arr-rebuild/07-tv-and-movies.md#remaining-work) and [delivery order](./docs/ROADMAP.md#replacement-order) |
| [Rust consolidation and compatibility](./docs/RUST_CONSOLIDATION.md) | Retained engines, native replacements, parity checks, performance targets and remaining work |
| [Media engine plan](./docs/MEDIA_ENGINE_PLAN.md) | Staged plan to replace FFmpeg with a Rust engine: current FFmpeg jobs, design, comparison rules and exit checks |
| [Rebuild status by phase](./docs/arr-rebuild/README.md#delivery-sequence) | Results for 92 tasks across 19 phases, [dependencies](./docs/arr-rebuild/delivery.csv), [delivery plan](./docs/arr-rebuild/DELIVERY.md) and [verification history](./docs/arr-rebuild/EXECUTION.md) |
| [`monarr.example.toml`](./monarr.example.toml) | Full `monarr` configuration reference (including multi-instance qBittorrent & `path_mappings`) |
| [`scripts/README.md`](./scripts/README.md) | Index of canonical build/CI release-gate scripts vs fixture and subsystem qualification harnesses |
| [`CHANGELOG.md`](./CHANGELOG.md) | Release history for `monarr` |
| [`CONTRIBUTING.md`](./CONTRIBUTING.md) | Toolchain setup, verification gates, privacy hygiene, and contribution guide |
| [`SECURITY.md`](./SECURITY.md) | Supported versions, private vulnerability reporting, and security boundaries |
| [`THIRD_PARTY_NOTICES.md`](./THIRD_PARTY_NOTICES.md) | Provenance and licenses for embedded cartography/topology assets and optional container packages |
| [`CODE_OF_CONDUCT.md`](./CODE_OF_CONDUCT.md) | Contributor Covenant v2.1 community standards |
| [getmonarr/monarr-bt](https://github.com/getmonarr/monarr-bt) | Standalone engine project. This workspace also includes a [local crate](./crates/monarr-bt) for Mycelium. |

---

## License

Monarr is dual-licensed under your choice of either:

- **MIT License** — see [`LICENSE-MIT`](./LICENSE-MIT)
- **Apache License, Version 2.0** — see [`LICENSE-APACHE`](./LICENSE-APACHE)
