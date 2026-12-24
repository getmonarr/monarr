# Changelog

All notable changes to **Monarr** (`monarr`) are documented in this file. The standalone `monarr-bt` BitTorrent daemon now lives in its own repository at [getmonarr/monarr-bt](https://github.com/getmonarr/monarr-bt).

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [Unreleased]

### Changed

- **ZIP files:** Updated the ZIP library from version 2 to 9, which fixes crashes on damaged archives. Monarr still refuses an archive whose second copy of a name or comment is damaged.
- **Rust 1.99:** Building Monarr from source now needs Rust 1.99 or newer, up from 1.88. The interface that loads first is about 36 KB smaller as a result.
- **New look for every main screen:** Posters now show the state of things. Full colour is here, grey is on its way and orange needs you. Home, Activity, Library, Calendar, Discover and Seeding protection each open with one sentence that sums them up. Activity can be arranged by stage, by the space removing a transfer would free, or as the full list. The Library has a distance slider, from every title at once to large posters. Its earlier cards are under Details. Seeding rules are set by moving a line across a chart of what each rule holds, and a rule that protects less asks for confirmation.
- **Extracted `monarr-bt` into standalone repository (`getmonarr/monarr-bt`):** Removed embedded `monarr-bt`, `monarr-qbit-compat`, `monarr-capmail`, `bt-native`/`bt-public-bench` features, and native-BT UI/MCP surfaces from `monarr` while keeping `monarr-metainfo`, `monarr-maker`, historical SQLite migration `0028`, and graceful config/DB deserialization compatibility for legacy `native_bt` entries.
- **Deep qBittorrent 4.x & 5.x fleet integration:** Upgraded `monarr-clients`, `bin/monarr`, `monarr-web`, `monarr-mcp`, and `monarr-ui` with a single-source-of-truth `sync/maindata` + `sync/torrentPeers` incremental `rid` engine, automatic 4.x/5.x WebAPI capability negotiation (`stop`/`start` vs `pause`/`resume`), multi-instance fleet control, native batch `h1|h2` mutations, categories/tags/pieces/rename/queue/webseeds/logs, VPN kill-switch monitoring, strict safe-allowlist preferences control, `RemotePathMapping` hardlink/`EXDEV` verification, and unified `SafeHardlink` unshared-file cleanup.

### Fixed

- **VPN state in the qBittorrent console:** The heading said "Connected" whenever Monarr could reach qBittorrent, even with its VPN down. It now gives the VPN's state first and the client's separately.
- **qBittorrent without a VPN:** Leaving the network interface open is no longer shown as a warning, since you may not use a VPN or one may already cover the whole host. The client's Overview now sets, changes or clears the VPN interface. Clearing it also clears the VPN's address, which would otherwise keep qBittorrent on it. A chosen interface that disconnects or disappears still raises an alert.
- **Safari:** Closing a window returns you to the button that opened it, and right-clicking a transfer column heading keeps the column chooser open, as in other browsers.
- **Live TV guide:** Programmes stand at their time. The page's security policy blocked their position.
- **Missing posters:** Transfers that Monarr did not start itself now show the poster of the one library title their release name fits. Calendar entries show their title's poster.
- **Orphan count in the seeding report:** Files inside a pack that is still seeding are no longer counted as orphans when the client lists only the pack's folder. Moving orphans to the recycle bin was not affected.

### Added

- **Delete replaced files:** Library → Storage & seeding now opens with every larger file that has a verified copy at your target resolution. Search and sort the list, select files, review the exact result and delete them in one run. Season packs can be cleared once their seeding goals are met. Subtitle files that Monarr saved for the larger file go with it when the copy has the same languages. Files that must stay show the reason. See [Delete replaced files across the library](./docs/DUPLICATE_REVIEW.md#delete-replaced-files-across-the-library).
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
  - Authenticated `/api/v1/*` REST API, OpenMetrics (`/api/v1/metrics`), and opt-in compatibility shims for Sonarr (`/sonarr/api/v3/*`), Radarr (`/radarr/api/v3/*`), Seerr (`/seerr/*`), and Torznab (`/torznab/*`).
- **Deployment manifests:**
  - Multi-stage [`Dockerfile`](./Dockerfile), [`docker-compose.yml`](./docker-compose.yml), and Unraid template ([`docker/unraid/my-monarr.xml`](./docker/unraid/my-monarr.xml)).

### Security

- Enforced `#![forbid(unsafe_code)]` workspace-wide in [`Cargo.toml`](./Cargo.toml) (`panic = "abort"` in release).
- Hardened HTTP security headers (`Content-Security-Policy` with `'wasm-unsafe-eval'`, `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`), DNS-rebinding `Host` allowlists, per-IP auth lockout (`429`), and anti-LAN-spoofing header checks.

---

- **Historical standalone `monarr-bt` releases (`monarr-bt-v0.1.0` – `monarr-bt-v0.2.0`):** Previously developed in this monorepo and subsequently extracted into the dedicated repository [getmonarr/monarr-bt](https://github.com/getmonarr/monarr-bt).

[Unreleased]: https://github.com/getmonarr/monarr/commits/main
[0.1.0]: https://github.com/getmonarr/monarr/commits/main
