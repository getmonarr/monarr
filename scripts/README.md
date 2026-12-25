# Monarr `scripts/` Directory Guide

This directory contains **5 canonical build & CI release-gate assets** alongside local continuous-verification daemons, deterministic protocol fixtures, legacy `*arr` migration utilities, and subsystem qualification harnesses.

> **Path stability note:** `bin/xtask/src/verify.rs`, `scripts/monarr_pr_verifier.py`, `Dockerfile`, and `.github/workflows/*.yml` reference these paths directly. Keep canonical filenames stable.

---

## 1. Canonical Production Build & CI Release-Gate Scripts (5 Files)

These are the **only** files in `scripts/` invoked during production binary/Docker builds (`.github/workflows/ci.yml`, `.github/workflows/release.yml`, and `Dockerfile`):

| File | Role & Invoker |
|---|---|
| `build_ui_wasm.sh` | Compiles `crates/monarr-ui` (`monarr-ui` + `monarr-globe`) to `wasm32-unknown-unknown`, runs `wasm-bindgen`, `wasm-opt -Oz`, and `wasm-split` (`monarr_admin.wasm`), bundles CSS/JS, and validates wire budgets via `cargo run --locked -p xtask -- bundle` (supports `--skip-xtask-bundle` inside Docker `ui-builder` where `builder` runs `xtask bundle`). |
| `monarr_css.rs` | Pure-Rust CSS bundler and minifier compiled on the fly by `build_ui_wasm.sh` (zero Node.js build dependency). |
| `monarr_js.rs` | Pure-Rust JS minifier and `wasm-split` admin-closure dependency analyzer used by `build_ui_wasm.sh`. |
| `monarr_wasm.rs` | Pure-Rust WASM import/section helper paired with the UI packaging pipeline. |
| `test_monarr_pr_verifier.py` | Unit test suite for `monarr_pr_verifier.py`, executed in `.github/workflows/ci.yml` (`workspace-tests`). |

*(Offline asset regenerator: `build_fiber_atlas.py` regenerates `crates/monarr-web/src/ui/world_fiber.bin` cleanroom from `world_land.bin` when map geometry changes; not needed during normal builds.)*

---

## 2. Local Mac Verification & Nightly Chaos Runners (4 Files)

Optional pull-based local automation for workstation/NAS operators (never executed in hosted CI):

- `monarr_pr_verifier.py` — Scoped git-worktree PR verifier (`HTTP_PROXY`-scrubbed `cargo`, `cargo-deny`, `gitleaks`, and WASM cap checks).
- `monarr_nightly_chaos.sh` — Disposable-worktree nightly qBittorrent 4.x/5.x + workspace library soak runner writing `0600` JSONL logs.
- `com.monarr.pr-verifier.plist.example` / `com.monarr.nightly-chaos.plist.example` — Example macOS `launchd` templates.

---

## 3. Script Unit Tests (7 Additional `test_*.py` Files)

Unit tests covering standalone migration and verification helpers (`python3 -m unittest discover -s scripts -p 'test_*.py'`):

- `test_report_subtitle_recovery.py`, `test_verified_backfill.py`, `test_verified_plex.py`, `test_verified_qbit.py`, `test_verify_legacy_episodes.py`, `test_verify_legacy_groups.py`, `test_verify_replacement_snapshots.py`.

---

## 4. First-Library Scenario & Protocol Fixture Generators (12 Files)

Deterministic synthetic media-library and downloader fixtures used by offline qualification checks:

- `generate_first_library.py` and `first_library_{contention,movies,native,news,nzbget,polling,protected,sab,torrent_archive,transmission,tv}.py`.

---

## 5. Offline Migration, Audit & Cutover Helpers (15 Files)

Operator utilities for detached `*arr` / legacy library auditing and Phase 17–18 cutover rehearsals (read-only by default unless an explicit `--apply` flag is documented):

- `arr_coverage.py`, `audit_legacy_downloads.py`, `audit_legacy_subtitles.py`, `export_verified_inventory.py`, `installation_profile_startup.py`, `native_provider_tls.py`, `provision_mail_route.sh`, `queue_mcp.py`, `reconcile_legacy_library.py`, `reference_indexer_feed.py`, `report_subtitle_recovery.py`, `retry_browser.cjs`, `select_subtitle_receipts.py`, `verified_backfill.py`, `verified_plex.py`, `verified_qbit.py`.

---

## 6. Targeted Subsystem & Headless Browser Qualification Harnesses (103 `verify_*` Files)

Standalone Python (`verify_*.py`), Playwright/Chromium (`verify_*.cjs`, `verify_*.mjs`), and shell (`verify_native_archive_pair.sh`) harnesses corresponding to individual rebuild phases (`docs/arr-rebuild/`):

- **Catalogs & Media (`verify_album_*`, `verify_audiobook_*`, `verify_music_*`, `verify_reader_*`, `verify_readarr_preview.py`, `verify_komga.py`, `verify_audiobookshelf.py`, `verify_tv_*`, `verify_video_*`):** Exercise TV, movie, music, book, audiobook, and illustrated-catalog previews and playback.
- **Transport, Usenet & Handoffs (`verify_torrent_*`, `verify_transfer_*`, `verify_downloader_rotation.py`, `verify_sab_*`, `verify_nzbget_*`, `verify_native_provider.py`, `verify_retired_clients.py`, `verify_restricted_*`, `verify_aria2_inspection.py`):** Exercise qBittorrent/Transmission handoffs, native Usenet/archive confinement, and SABnzbd/NZBGet compatibility.
- **Indexers, Compatibility & Cutover (`verify_reference_{hydra,jackett,monarr,prowlarr}.py`, `verify_prowlarr_delivery.py`, `verify_{emby,jellyfin}_server.py`, `verify_teleseerr.py`, `verify_cutover_*`, `verify_installation_*`, `verify_observed_installation.py`, `verify_offline_snapshot.py`, `verify_arr_backup.py`, `verify_arr_coverage.py`):** Validate external ecosystem parity and offline snapshot recovery.
- **Browser UI & HFE (`verify_{activity,backlog,catalog,feed,globe,reader,screens,suggestions,tv}_ui.cjs`, `verify_catalog_races.cjs`, `verify_workflows_ui.mjs`):** Headless Chromium DOM, CSP, and responsive layout probes.

For standard pull-request verification, prefer `cargo run --locked -p xtask -- verify --run <changed-files>` and `cargo run --locked -p xtask -- chaos --run` (documented in [`CONTRIBUTING.md`](../CONTRIBUTING.md)).
