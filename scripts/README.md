# Monarr Operational, CI & Verification Scripts

This directory contains canonical production build & CI release-gate assets, codified MediaCenter release scripts (`scripts/release/`), pull-request verification automation, deterministic protocol fixtures, and subsystem/browser qualification harnesses.

> **Path stability note:** `bin/xtask/src/verify.rs`, `scripts/monarr_pr_verifier.py`, `Dockerfile`, and `.github/workflows/*.yml` reference existing paths directly. Keep canonical filenames stable.

---

## 1. Canonical Build & Embedded Asset Tooling (Active Release Gates)

| Script | Purpose & Invoker |
| --- | --- |
| `build_ui_wasm.sh` | Compiles `crates/monarr-ui` (`monarr-ui` + `monarr-globe`) for `wasm32-unknown-unknown`, runs `wasm-bindgen`, optimizes & splits on-demand admin/globe WASM modules via `wasm-opt -Oz` + `wasm-split` (`monarr_admin.wasm`), validates syntax/instantiation via `node`, and enforces wire budgets via `cargo run --locked -p xtask -- bundle` (`<= 2 MiB` startup shell, `<= 64 KiB` lazy Globe, `<= 512 KiB` split admin WASM, `<= 64 KiB` on-demand JS; supports `--skip-xtask-bundle` inside Docker `ui-builder` where `builder` runs `xtask bundle`). |
| `monarr_css.rs`, `monarr_js.rs`, `monarr_wasm.rs` | Pure-Rust CSS/JS minification, `wasm-split` closure dependency analysis, and WASM post-processing helpers compiled during `build_ui_wasm.sh` (zero Node.js build dependency). |
| `build_fiber_atlas.py` | Cleanroom offline generator for `crates/monarr-web/src/ui/{world_fiber,world_land,world_borders}.bin` from Natural Earth (`CC0-1.0`) and analytic great-circle submarine cable geometry (see [`THIRD_PARTY_NOTICES.md`](../THIRD_PARTY_NOTICES.md)). |

---

## 2. Codified Production Release Pipeline (`scripts/release/`) (Active)

Safe, verifiable MediaCenter production deployment pipeline replacing ad-hoc container replacement. See [`scripts/release/README.md`](release/README.md) and [`docs/OPERATIONS.md`](../docs/OPERATIONS.md) for full operator usage, drain checks, and rollback guarantees.

| Script | Purpose |
| --- | --- |
| `release/build.sh` | Clean-worktree & ancestor-gated static `x86_64-unknown-linux-musl` release build (`RUSTUP_TOOLCHAIN=1.99.1`, 27 modules in the full profile) with embedded UI gzipped SHA-256 verification and `manifest.json` / `SHA256SUMS` output. |
| `release/stage-image.sh` | Builds/flattens single-layer `monarr:runtime-*` base (`docker/mediacenter/Dockerfile.runtime`, `docker export \| docker import` avoiding BuildKit `COPY --from` zeroing) and stages a 2-layer `monarr:prepared-<sha>` candidate verified under `--network none --read-only --cap-drop ALL`. |
| `release/verify-idle.sh` | Read-only pre-cutover drain check: dynamic Plex container PID discovery (`docker inspect`, zero open media file descriptors) and Monarr active-session/HLS/LiveTV/YouTube/postprocess/cleanup drain verification. |
| `release/activate.sh` | [Activation of the merged Swarm build remains on hold](release/README.md). Container cutover via Docker Engine API (`Config`/`HostConfig`/`Mounts` parity check), `.deploy.lock`, `/data/*` read-drain gate, `docker stop -t 1200`, `0` open DB FDs & `0` `-wal`/`-shm` check, `cp -p` backup + read-only `monarr db check` (`monarr.db` & `telemetry.db`) + `.vault.key` coupling, and automatic `trap rollback EXIT`. |

---

## 3. CI Gates, PR Verifier & Soak Automation (Active)

| Script | Purpose |
| --- | --- |
| `ci/check_docs_parity.py` | CI gate verifying `SECURITY.md` CSP parity with `crates/monarr-web/src/middleware.rs` (`CONTENT_SECURITY_POLICY_VALUE`), `rust-toolchain.toml` / `Cargo.toml` / `Dockerfile` MSRV parity, `gosu`-free `Dockerfile` (`setpriv`), valid Unraid XML template, and `+x` shell script permissions. |
| `monarr_pr_verifier.py` | Pull-based macOS PR verifier for `monarr-assistant` incidents (`--auto-deploy` disabled by default; scrubs `HTTP_PROXY` and delegates deployments strictly to `scripts/release/` after container mount checks and verification of all 26 expected running services). |
| `test_monarr_pr_verifier.py` | Unit test suite for `monarr_pr_verifier.py`, executed in `.github/workflows/ci.yml` (`workspace-tests`). |
| `com.monarr.pr-verifier.plist.example` | Example macOS `launchd` plist for `monarr_pr_verifier.py` (`MONARR_AUTO_DEPLOY=0` safe default). |
| `monarr_nightly_chaos.sh`, `com.monarr.nightly-chaos.plist.example` | Scheduled nightly qBittorrent 4.x/5.x and workspace resilience soak runner writing `0600` JSONL logs. |
| `provision_mail_route.sh` | Cloudflare Email Routing provisioning helper for `getmonarr.com` operational addresses. |

*(See also [`tests/browser/csp-smoke.mjs`](../tests/browser/csp-smoke.mjs) for the headless Chromium Playwright CSP & viewport smoke gate run in `.github/workflows/ci.yml`.)*

---

## 4. Active Subsystem, Protocol & UI Verification Harnesses

- **Shell Archive & Media Harnesses:** `verify_native_archive_pair.sh` (RAR/7z/ZIP extraction parity).
- **Unit-Tested Operational Python Modules (`test_*.py`):**
  - `verified_plex.py` (`test_verified_plex.py`)
  - `verified_qbit.py` (`test_verified_qbit.py`)
  - `verified_backfill.py` (`test_verified_backfill.py`)
  - `report_subtitle_recovery.py`, `select_subtitle_receipts.py` (`test_report_subtitle_recovery.py`)
  - `verify_replacement_snapshots.py` (`test_verify_replacement_snapshots.py`)
- **Browser & Leptos UI Harnesses (`.cjs` / `.mjs`):** `verify_activity_ui.cjs`, `verify_backlog_ui.cjs`, `verify_catalog_races.cjs`, `verify_catalog_ui.cjs`, `verify_feed_ui.cjs`, `verify_globe.cjs`, `verify_reader_ui.cjs`, `verify_screens_ui.cjs`, `verify_suggestions_ui.cjs`, `verify_tv_ui.cjs`, `verify_workflows_ui.mjs`, `retry_browser.cjs`.
- **Protocol, Media Server & Client Harnesses (`.py`):** `native_provider_tls.py`, `queue_mcp.py`, `reference_indexer_feed.py`, `verify_album_acquisition.py`, `verify_archive_watch.py`, `verify_aria2_inspection.py`, `verify_audiobook_*.py`, `verify_audiobookshelf.py`, `verify_catalog_snapshot.py`, `verify_catalog_ui.py`, `verify_combined_history.py`, `verify_dashboard_scope.py`, `verify_downloader_rotation.py`, `verify_emby_server.py`, `verify_external_library.py`, `verify_feed_playback.py`, `verify_feed_ui.py`, `verify_globe.py`, `verify_indexer_scope.py`, `verify_integrity_search.py`, `verify_jellyfin_server.py`, `verify_komga.py`, `verify_local_performance.py`, `verify_mcp_agent.py`, `verify_music_*.py`, `verify_native_provider.py`, `verify_nzbget_*.py`, `verify_offline_snapshot.py`, `verify_opml_transfer.py`, `verify_p07_repair_interruptions.py`, `verify_prowlarr_delivery.py`, `verify_queue_consumers.py`, `verify_readarr_preview.py`, `verify_reader_*.py`, `verify_reference_*.py`, `verify_request_*.py`, `verify_restored_transfer.py`, `verify_restricted_*.py`, `verify_retired_clients.py`, `verify_sab_*.py`, `verify_subtitle_sync.py`, `verify_suggestions_ui.py`, `verify_teleseerr.py`, `verify_torrent_*.py`, `verify_trade_acquisition.py`, `verify_transfer_*.py`, `verify_tv_check.py`, `verify_tv_ui.py`, `verify_video_history.py`, `verify_video_rescan.py`, `verify_videotoolbox_decode.py`.

---

## 5. Archived Migration, First-Library & Cutover Rehearsal Scripts

Retained in-place for historical auditability and regression reproduction from the `*arr` -> Monarr cutover and legacy library reconciliation phases (not invoked by CI or routine releases):

- **Legacy `*arr` & Subtitle Audits:** `arr_coverage.py`, `audit_legacy_downloads.py`, `audit_legacy_subtitles.py`, `export_verified_inventory.py`, `reconcile_legacy_library.py`, `verify_arr_backup.py`, `verify_arr_coverage.py`, `verify_legacy_aliases.py`, `verify_legacy_arr_pieces.py`, `verify_legacy_episodes.py` (`test_verify_legacy_episodes.py`), `verify_legacy_groups.py` (`test_verify_legacy_groups.py`), `verify_legacy_missing_slots.py`, `verify_legacy_pieces.py`.
- **First-Library & Cutover Rehearsals:** `first_library_*.py`, `generate_first_library.py`, `verify_first_library.py`, `installation_profile_startup.py`, `verify_installation_profile.py`, `verify_installation_rehearsal.py`, `verify_observed_installation.py`, `verify_cutover_candidate.py`, `verify_cutover_delta.py`, `verify_cutover_missing_movie.py`.

For standard pull-request verification, prefer `cargo run --locked -p xtask -- verify --run <changed-files>` and `cargo run --locked -p xtask -- chaos --run` (documented in [`CONTRIBUTING.md`](../CONTRIBUTING.md)).
