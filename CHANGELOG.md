# Changelog

All notable changes to **Monarr** (`monarr` and standalone `monarr-bt`) are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [Unreleased]

### Added

- Flagship repository documentation (`README.md`, `CHANGELOG.md`) and minimalist vector brand mark ([`docs/assets/monarr-icon.svg`](./docs/assets/monarr-icon.svg)).
- Dual MIT / Apache-2.0 license texts ([`LICENSE-MIT`](./LICENSE-MIT), [`LICENSE-APACHE`](./LICENSE-APACHE)), vulnerability disclosure policy ([`SECURITY.md`](./SECURITY.md)), contributor guide ([`CONTRIBUTING.md`](./CONTRIBUTING.md)), code of conduct ([`CODE_OF_CONDUCT.md`](./CODE_OF_CONDUCT.md)), and GitHub issue/PR templates.
- Workspace CI workflow, Dependabot configuration, Cargo workspace metadata, and `getmonarr/monarr` deployment URL alignment.
- Public-safe repository anti-leak guardrails (`.gitignore`, `.gitleaks.toml`, and Privacy & Security Guard CI workflow).

---

## [0.1.0] - 2026-12-07

Initial public release of the **Monarr** unified modular Rust control plane.

### Added

- **Single-binary modular control plane (`bin/monarr`):**
  - Compile-time Cargo profiles (`full` default, `nas-mediacenter`, `arr-ecosystem`) and 26 individual feature flags (`indexers`, `bt-native`, `bt-public-bench`, `bt-external`, `usenet`, `media-tv`, `media-movies`, `media-subtitles`, `media-feeds`, `crossseed`, `guardian`, `racer`, `maker`, `transcode`, `integrity`, `collections`, `policy-sync`, `requests`, `retention`, `notifications`, `live-tv`, `mediaserver`, `plex`, `horizon`, `web`, `mcp`).
  - Runtime module toggling via `[modules]` in [`monarr.example.toml`](./monarr.example.toml), the Web UI, and MCP `monarr_module_toggle`.
  - Full CLI surface: `serve`, `mcp`, `init-config`, `check`, `status`, `transfers`, `guardian-audit`, `modules`, `import-arr`, `explain-release`, `make-torrent`, `horizon`, `plex`, `metadata`, `bt-route`, `bt-migrate`, `secrets`, `cross-seed-btn-hashes`, `db`, `transition`, `feeds`, `collections`, `policy`, `cross-seed`, and `guardian`.
- **Shared substrate & storage safety:**
  - Single SQLite WAL database (`monarr.db`) with `PRAGMA locking_mode = EXCLUSIVE` (preventing host `-shm` exposure) and `PRAGMA synchronous = FULL`, plus `db check`, `db checkpoint`, and `db backup` (`VACUUM INTO`).
  - Write-only AES-256-GCM `SecretVault` (`ring::aead`, `monarr-secret-v1:<key>` AAD, `zeroize`, `0600` key file) with automatic URL/passkey/token redaction across logs, errors, telemetry, and MCP.
  - POSIX `(dev, ino, nlink)` atomic hardlink storage engine (`StorageEngine`) with same-filesystem preflight checks and Guardian HnR locks before deletion, eviction, or transcode planning.
- **Embedded Leptos CSR WebAssembly UI & Headless APIs:**
  - Pure-Rust `Leptos CSR` Web UI (`crates/monarr-ui`) built with `wasm-bindgen` and `wasm-opt -Oz` under a strict `<= 1 MiB` gzipped bundle cap (zero Node.js), featuring 8 navigation workspaces, command palette (`Cmd/Ctrl+K`), WebGL2 Swarm Globe (`globe.js`), and an isolated `/requests` PWA.
  - Native MCP server (`stdio` and Bearer-authenticated `POST /mcp`) with untrusted external metadata fencing (`<<<UNTRUSTED_DATA>>>`) and two-phase single-use `confirm_token` gating for destructive mutations.
  - Authenticated `/api/v1/*` REST API, OpenMetrics (`/api/v1/metrics`), and opt-in compatibility shims for qBittorrent (`/qbit/api/v2/*`), Sonarr (`/sonarr/api/v3/*`), Radarr (`/radarr/api/v3/*`), Seerr (`/seerr/*`), and Torznab (`/torznab/*`).
- **Deployment manifests:**
  - Multi-stage [`Dockerfile`](./Dockerfile), [`docker-compose.yml`](./docker-compose.yml), and Unraid template ([`docker/unraid/my-monarr.xml`](./docker/unraid/my-monarr.xml)).

### Security

- Enforced `#![forbid(unsafe_code)]` workspace-wide in [`Cargo.toml`](./Cargo.toml) (`panic = "abort"` in release).
- Hardened HTTP security headers (`Content-Security-Policy` with `'wasm-unsafe-eval'`, `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`), DNS-rebinding `Host` allowlists, per-IP auth lockout (`429`), and anti-LAN-spoofing header checks.

---

## [monarr-bt-v0.2.0] - 2026-12-08

First GA release of the standalone private-tracker **`monarr-bt`** daemon and MCP server ([`docs/monarr-bt/README.md`](./docs/monarr-bt/README.md), [`docs/monarr-bt/TRACKER_COMPLIANCE.md`](./docs/monarr-bt/TRACKER_COMPLIANCE.md)).

### Added & Hardened

- **Compiled Immutable Wire Identity & Private-Only Posture (`Monarr/0.2.0` / `-MN0200-`):**
  - `bt-public-discovery` remains compiled out (`default = []`, `PUBLIC_DISCOVERY_COMPILED == false`, zero DHT/PEX/LSD/`ut_metadata`/WebSeed in shipped builds), with opt-in `bt-public-bench` strictly isolated for synthetic benchmark/soak runs and private=1 quarantine checks.
  - Defaults remain fail-closed (`deployment_mode = "local"`, `capmail.enabled = false`, `private_tracker_mode = "always_strict"`, `require_private_torrents = true`, `use_default_strict_whitelist = true`, `enable_{dht,pex,lsd,webseeds}_public = false`).
- **Remote-Only CAPMail v0.1 (`crates/monarr-capmail`, `bin/monarr-bt`):**
  - Attenuable `cap1.` capability tokens, Ed25519 key custody (`0600`), signed receipts, and HITL remote approval endpoints gated strictly behind `[daemon].deployment_mode = "remote"` and `[capmail].enabled = true` (completely disabled with zero `.capmail.key` and `404` status routes on local installs).
- **Phase-2 Daemon, Security & Soak Remediations (`c2184e6`, `8d1dd13`):**
  - Slashless proxy URL fail-closed validation, capability resource/error isolation, and HITL redaction/fencing (`06c98d2`).
  - Public multi-tier `Stopped` announce active-tier affinity, permanent `404`/`410` BEP-19 WebSeed retirement, empty-byte skipping in sparse peer bitfield scans (`Bitfield::byte_at`), and BEP-19 WebSeed `RateMeter` download throughput accounting.

---

## [monarr-bt-v0.1.0] - 2026-12-07

Initial Tier 1 pre-release of the standalone private-tracker **`monarr-bt`** daemon and MCP server ([`docs/monarr-bt/README.md`](./docs/monarr-bt/README.md)).

### Added

- **Standalone daemon (`bin/monarr-bt`, package `monarr-bt-cli`):**
  - CLI commands: `init`, `verify-config`, `serve`, `mcp` (`stdio` + `--connect` HTTP bridge), `status`, `doctor`, and `add`.
  - MCP toolsets (`core`, `bt`, `transfers`), read-only resources (`monarr://status`, `monarr://config`, `monarr://bt/telemetry`, `monarr://bt/dials`, `monarr://bt/diagnose`, `monarr://transfers`, `monarr://agent-guide`), and operational prompts.
  - Optional opt-in qBittorrent Web API v2 compatibility (`[qbit]`, `/api/v2/*`) for Sonarr, Radarr, Prowlarr, and `cross-seed` with fail-closed auth, 5-attempt lockout (`429`), CSRF origin checks, SSRF + policy validation on URL adds, and `DeletePolicy::SafeHardlink`.
- **Private-tracker protocol compliance ([`docs/monarr-bt/TRACKER_COMPLIANCE.md`](./docs/monarr-bt/TRACKER_COMPLIANCE.md), [`docs/WHITELIST_AUDIT.md`](./docs/WHITELIST_AUDIT.md)):**
  - Compile-time locked immutable wire identity (`Monarr/0.1.0` HTTP `User-Agent`, `-MN0100-` Peer-ID prefix, RFC-3986 unreserved query encoding) with zero third-party client spoofing.
  - Compile-time discovery removal: `bt-public-discovery` compiled out (`default = []`, `PUBLIC_DISCOVERY_COMPILED == false`) removing DHT, PEX, LSD, `ut_metadata` (magnets), and HTTP WebSeeds.
  - Supported specifications: BEP-3 (`trackerid` echo, `compact=1`), BEP-6 Fast Extension, BEP-7 dual-stack hints (auto-suppressed with proxy), BEP-12 tier shuffling, BEP-15 UDP trackers & scrape, BEP-23 compact peer lists, BEP-27 strict single-tracker isolation & parked `stopped` queue, BEP-31 retry directives, BEP-47 padding files (`attr=p`), BEP-48 HTTP(S)/UDP `/scrape`, BEP-52 hybrid v1/v2 metainfo, and MSE/PE encryption.
  - Strict-whitelist interlock (`use_default_strict_whitelist = true` by default) and fail-closed `require_private_torrents = true`.
  - Outage-safe `dormant` state machine for transient unregistered responses, bounded graceful shutdown (`flush_stopped_announces` with `numwant=0`), hardlink Copy-on-Write (`break_hardlink_cow()`), `O_NOFOLLOW` + `ensure_no_symlink_escape()`, crash-atomic `0600`/`0700` fastresume files, and rotating `telemetry.jsonl`.
- **Deployment, verification & supply chain:**
  - Hardened [`deploy/monarr-bt/Dockerfile`](./deploy/monarr-bt/Dockerfile) (`rust:1.88-alpine` static musl -> `alpine:3.21` non-root), `deploy/monarr-bt/docker-compose.yml`, `deploy/monarr-bt/monarr-bt.service`, and [`deploy/monarr-bt/monarr-bt.example.toml`](./deploy/monarr-bt/monarr-bt.example.toml).
  - Reproducible Rust release-gate & swarm conformance suites plus isolated live Docker interop lab (`scripts/bt_interop_lab/run_interop.sh`) against qBittorrent and Transmission with PCAP verification.
  - Multi-arch release CI/CD (`.github/workflows/monarr-bt-ci.yml`, `.github/workflows/monarr-bt-release.yml`) publishing static `linux/amd64` + `linux/arm64` musl binaries, `aarch64-apple-darwin` archives, CycloneDX SBOMs, `cargo-tree` lock records, Cosign signatures, and SLSA build/SBOM provenance attestations.

[Unreleased]: https://github.com/getmonarr/monarr/compare/monarr-bt-v0.2.0...HEAD
[0.1.0]: https://github.com/getmonarr/monarr/releases/tag/monarr-bt-v0.1.0
[monarr-bt-v0.2.0]: https://github.com/getmonarr/monarr/releases/tag/monarr-bt-v0.2.0
[monarr-bt-v0.1.0]: https://github.com/getmonarr/monarr/releases/tag/monarr-bt-v0.1.0
