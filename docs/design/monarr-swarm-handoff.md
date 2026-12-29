# Monarr Mycelium test handoff

[Documentation](../README.md) · [Design](monarr-swarm-master-plan.md) · [Isolated verification](../OPERATIONS.md#mycelium-verification-in-an-isolated-installation) · [Release review](../MONARR_RELIABILITY_PLAN.md#release-and-rollout)

**Production remains on hold.** Keep `swarm = false` under `[modules]` in production. This record follows the original feature branches through local tests, a three-node ring and a separate two-node lab. The Monarr feature branch later merged into local `main` at `dbc4939`.

| To check | Read |
| --- | --- |
| Which code ran | Section 1 identifies the Monarr and companion billing branches. The recorded revisions describe the lab at the time of each run. |
| Which transfers were exercised | Sections 2–4 cover the 720 MiB ring, fixes, interruptions and the pause in sustained testing. |
| Which issues were retested | Section 5 records the later Fly.io builds, follow-up fixes and expired leases. A result on one build applies only to that test window. |
| What still blocks rollout | The [release review](../MONARR_RELIABILITY_PLAN.md#release-and-rollout) covers trust, governance, settlement, tracker isolation and a restore rehearsal. |

## 1. Repositories, Branches, and Commits

### Monarr (`getmonarr/monarr`)

- **Branch:** `feat/monarr-swarm`
- **Code HEAD after Fly.io burn-in fix batch:** `b04fe473c0e6e8101f00512012aaedf3a48576f7` (ahead of `origin/feat/monarr-swarm` at `b8ed355`)
- **Previously published HEAD:** `b8ed355` (handoff commit on top of `fef0be1f347e65bce520aaa65971ad6b81608b34`)
- **Commits added since `9cddec96`:**
  - `76de83dc` — `fix(mycelium): remediate audit defects, wire live SwarmNoise P2P, runtime bindings, and lazy CSS`
  - `b6a9fb81` — `feat(swarm): wire live CAPMail control-plane bridge and auto-start transport`
  - `9a325dc3` — `fix(swarm): streaming assembly, 4MiB binary frames, metainfo fetch, and async downloads`
  - `4fe0d4c2` — `fix(swarm): enable standalone Mycelium /api/v1/transfers routing and partial-peer fallback`
  - `fef0be1f` — `fix(swarm): add frame I/O timeouts, Pause cancellation, verifying state, and 30m beacon cadence`
  - `b8ed355` — `docs(swarm): save Mycelium burn-in handoff for cross-machine pickup`
  - `b04fe473` — `fix(swarm,web,ui): resolve Fly.io burn-in findings FIX-001 through FIX-014`

### MuddleMail Billing (companion CAPMail server repository)

- **Branch:** `feat/monarr-swarm-billing`
- **HEAD:** `5ac26e1d6476d653f922e796ea7bb7a67010fad9`
- **Previously published HEAD:** `c3447a349989a8fe1ce6da007b43e00423deaa69`
- **Commit added since `c3447a3`:**
  - `5ac26e1` — `feat(billing): add mailbox-scoped zero-oracle voucher reconciliation endpoint`

### Reproduce the historical branch

Use a separate checkout for the original experiment. Compare the resulting revision with the recorded hashes before interpreting a rerun. The branch tip may have moved.

```bash
git clone https://github.com/getmonarr/monarr.git
cd monarr && git checkout feat/monarr-swarm

# Also checkout branch feat/monarr-swarm-billing in the companion MuddleMail CAPMail server repository.
```

Keep GitHub CI local-only: do not add or enable branch protection rulesets, Dependabot PRs, or hosted PR/push/scheduled CI workflows. Run all quality gates locally and never bypass Git hooks (`--no-verify`).

---

## 2. Live Burn-In Fixes Verified (6/6 Findings Closed)

A 3-node live isolated lab burn-in (two cloud test VMs + one isolated home-lab container bridged via an isolated WireGuard 6PN sidecar) tested the built-in `monarr-bt` engine (`SwarmNoise` + BEP-52 Hybrid, zero external BitTorrent clients) with three distinct valid `720 MiB` (`754,974,720 B`, `360 × 2 MiB` pieces) synthetic MKV movies arranged in a 3-node ring.

### Batch 1 — `4fe0d4c28c597568f26bc13a05ab1cb1723872c3`

- **`F-001` (HIGH, `security-appsec-isolation`):** Standalone Mycelium nodes (`modules.swarm = true`, `bt_external = false`, `usenet = false`) returned `503 {"code":"module_disabled","module":"bt-external"}` on `GET/POST /api/v1/transfers`, `GET /api/v1/transfers/{hash}`, `POST /api/v1/transfers/{hash}/control`, and `GET /api/v1/transfers/{hash}/diagnose`.
  - Fixed by adding `ModuleId::Swarm` to `gate_any` in `bin/monarr/src/runtime/control.rs` and `bin/monarr/src/runtime/control_transfers.rs` while keeping external BT gated strictly on `ModuleId::BtExternal`.
- **`F-002` (HIGH, `memory-storage-durability`):** `MonarrRuntime::add_transfer` routed non-NZB torrents unconditionally through `reserve_manual_torrent` (which rejects `MonarrSwarm` and must never store Swarm hashes in `monarr.db`), and `legacy_write_backend` omitted `TransferBackendKind::MonarrSwarm`.
  - Fixed by adding `add_swarm_or_manual_torrent` (routes `MonarrSwarm` directly to `owner.add_transfer`, rejects conflicting routes / `save_path` / qBittorrent-only limits, writes zero rows to `monarr.db`) and adding `MonarrSwarm` with backend-module gating to `legacy_write_backend`.
- **`F-003` (MEDIUM, `network-protocols`):** `MonarrSwarmBackend::drive_download_inner` stopped on the first `Ok(DownloadReport)` even when incomplete, skipping fallback to remaining peers.
  - Fixed in `crates/monarr-swarm/src/backend.rs` to return early only when `report.state` is `"seeding"` or `"paused"`.
- **Regression tests added:**
  - `bin/monarr/src/runtime/tests.rs::swarm_only_runtime_routes_transfers_without_bt_external_or_monarr_db_writes`
  - `crates/monarr-swarm/tests/swarm_live_transfer_e2e.rs::drive_download_falls_back_past_zero_piece_peer`

### Batch 2 — `fef0be1f347e65bce520aaa65971ad6b81608b34`

- **`F-004` (HIGH, `network-protocols`):** `SwarmPeerTransport` lacked per-frame read/write timeouts and `Pause` cancellation, causing a silent mid-transfer WireGuard drop during an initial run of Leg 1 (`46.94%`) to hang indefinitely on `state = "downloading"`, `error_message = null`.
  - Fixed in `crates/monarr-swarm/src/peer_transport.rs` and `crates/monarr-swarm/src/backend.rs` with `DEFAULT_FRAME_IO_TIMEOUT = 30s`, bounded read/write helpers across inbound and outbound sessions, `CancellationToken`-wired `Pause`/`Remove`, generation-guarded `in_flight` map, and 3-round retry with `5s` cancellable backoff.
- **`F-005` (MEDIUM, `network-protocols`):** `DEFAULT_CAPMAIL_BEACON_SECS = 600` plus unconditional startup beacons exhausted the CAPMail server's `20/hour` send quota during redeploys.
  - Fixed in `crates/monarr-swarm/src/capmail_bridge.rs` by raising `DEFAULT_CAPMAIL_BEACON_SECS` to `1800` (30 min) and adding `should_skip_startup_beacon` to skip redundant startup broadcasts when `last_beacon_at` is within half an interval.
- **`F-006` (LOW, `ui-ergonomics-hfe`):** During post-download streaming BEP-52 Merkle assembly/fsync at `progress = 1.0`, transfer `state` remained `"downloading"`.
  - Fixed by transitioning `swarm_staged_torrents.state` to `'verifying'` (mapped to `TransferState::Checking` -> `"checking"`) before assembly and `'seeding'` after completion.
- **Regression tests added:**
  - `crates/monarr-swarm/tests/swarm_live_transfer_e2e.rs::stalled_peer_times_out_and_pause_cancels_immediately`
  - `crates/monarr-swarm/src/capmail_bridge.rs::tests::startup_beacon_skip_respects_recent_timestamp_and_30m_default`

### Local Verification on `fef0be1f`

- `cargo fmt --all -- --check`: PASS
- `cargo clippy --locked -p monarr-swarm -p monarr-web -p monarr --all-targets -- -D warnings`: PASS (`0` warnings)
- `cargo test --locked -p monarr-swarm --lib`: `46/46` passed (`7.23s`)
- `cargo test --locked -p monarr-swarm --test swarm_live_transfer_e2e -- --nocapture`: `3/3` passed (`11.11s`)
- `cargo test --locked -p monarr --bin monarr -- swarm_bridge`: `4/4` passed (on `4fe0d4c2`; unchanged in `fef0be1f`)
- `cargo test --locked -p monarr --bin monarr -- swarm_only_runtime_routes_transfers_without_bt_external_or_monarr_db_writes`: `1/1` passed (on `4fe0d4c2`; unchanged in `fef0be1f`)
- Static `x86_64-unknown-linux-musl` binary: `PT_INTERP = 0`, `0` forbidden founder identifiers, SHA-256 `f197c9b6d2a1bb959fca7a294a0421f9d601ad7ba7b5a8c15fefa8fc79ebffad`

---

## 3. Live 3-Node `720 MiB` Ring Verification Results on `fef0be1f`

All three lab nodes ran commit `fef0be1f` (static musl SHA-256 `f197c9b6d2a1bb959fca7a294a0421f9d601ad7ba7b5a8c15fefa8fc79ebffad`) with `[modules].swarm = true`, `bt_external = false`, `usenet = false`. All three nodes verified `F-005` live on boot (`skipping startup CAPMail beacon because a recent beacon already exists beacon_interval_secs=1800`).

| Transfer Leg | Movie (`754,974,720 B`) | Torznab + `.torrent` | Download / Total | State Transitions | On-Disk Verification | RAM / Disk / Isolation |
|---|---|---:|---:|---|---|---|
| **Leg 1:** home lab -> cloud node 1 | `alpha` (`93fefd94...`) | `0.29s` | `4.80 MiB/s` (`149.9s` dl, `285.0s` total) | `downloading` -> `checking` -> `seeding` | SHA-256 `53b63470...` exact match, `ffprobe` `h264 1280x720` | `VmRSS 80.7 MiB` (`VmHWM 94.8 MiB`), `38%` disk, `0` `-shm`, `0` hits in `monarr.db`/`-wal` |
| **Leg 2 + Drill 701:** cloud node 1 -> cloud node 2 | `beta` (`f031dd2c...`) | `0.30s` | **`14.02 MiB/s` peak** (`51.3s` dl, `188.0s` total) | `downloading` -> `paused` (`12.5%`, `45` `.parts` on disk) -> `downloading` -> `checking` -> `seeding` | SHA-256 `afc19f1e...` exact match, `ffprobe` `h264 1280x720` | `VmRSS 82.8 MiB` (`VmHWM 94.6 MiB`), `38%` disk, `0` `-shm`, `0` hits in `monarr.db`/`-wal` |
| **Leg 3:** cloud node 2 -> home lab | `gamma` (`70bd96a7...`) | `0.01s` (`2.77s` cold cache-miss on `4fe0d4c2`) | `3.94 MiB/s` (`182.7s` dl, `184.7s` total) | `downloading` -> `checking` -> `seeding` | Completed cleanly (`seeding 1.0`); **re-verify SHA-256/`ffprobe`/`monarr.db` on `fef0be1f`** (previously passed exact match `1d7c63e7...` on `4fe0d4c2`) | Pending final check after handoff pause |

### Drills & Adversarial Checks Completed in Clean Window

- **Drill 701 (`drill-mid-transfer-pause-resume`, seed `701`):** PASS (Leg 2 paused at `12.5%` / `94,371,840 B`, `45` `.parts` persisted on disk, resumed without regression to `seeding 1.0`).
- **Drill 702 (`drill-byzantine-corrupt-piece-and-probe`, seed `702`):** PASS (live `:51820` probes with random garbage, fake frame headers, and HTTP GET on both home-lab LAN and cloud node 1 over 6PN echoed `0` bytes and closed silently; `swarm_live_transfer_e2e` `3/3` passed on `fef0be1f`).
- **Adversarial API checks:** PASS (`401` unauthenticated `/api/v1/transfers`, `401`/`403` bad Torznab API key, `503` fail-closed strict-tracker non-Swarm magnet add, `403` duplicate add, `404` unknown hash control, `503` unreviewed remove).

---

## 4. Paused Burn-In Status & Remaining Work

Work was intentionally paused at the user's request at **`919.47s / 1,200.0s`** into the clean soak window (`27` consecutive clean 30s telemetry ticks, `max_gap = 35.4s <= 120.0s`, `0` open findings, `6` verified findings, `2/3` chaos drills covered).

### Remaining Verification Steps (if completing the `/burnin` gate)

1. Verify **Leg 3 (`gamma`)** on-disk SHA-256 (`1d7c63e7cd3ba48308cef0f064c898325a5429be04693fb7f16e5fe4dc4cfce5`), `ffprobe` (`h264 1280x720`), `0` matches in `monarr.db`/`-wal`, `0` `-shm`, and `VmRSS`/`VmHWM` on the home-lab container.
2. Verify `uploaded_bytes >= 754,974,720` on all three seeders (confirms accepted signed `SwapReceipt`s across all three legs).
3. Record all 5 active workflow heartbeats inside a continuous `1,200s` clean window (`capmail-beacon-ping`, `torznab-search-metainfo-fetch`, `swarm-720mb-ring-transfer` with `--tier mutation --oracle-verified true`, `transfer-progress-hfe-reconcile`, `telemetry-counter-reconcile`), update `swarm-noise-transport` and `swarm-torznab` integrations to `LIVE_VERIFIED`, and finish **Drill 703 (`drill-scale-rss-disk-soak`, seed `703`)** to achieve `EXIT_ALLOWED`.

### Follow-Up Defects Discovered (Non-Blocking for Ring Transfer, Fix Before Prod)

1. **`transfer_batch_control` (`action=remove`) still gates on `bt-external`:** On standalone Mycelium nodes (`bt_external = false`, `swarm = true`), `POST /api/v1/transfers/{hash}/control` with `{"action": "remove"}` returns `503 {"code":"module_disabled","module":"bt-external"}` instead of allowing reviewed `torrent_only` removal of `MonarrSwarm` staging entries.
2. **Rolling-deploy peer `.internal` DNS re-resolution:** When cloud node 2 booted `21s` before cloud node 1, startup `lookup_host` on node 1's `.internal` hostname returned empty while node 1 was restarting; because `F-005` skipped node 1's startup beacon, node 2 lacked node 1's address until a manual `POST /api/v1/swarm/capmail/sync` refreshed the beacon. Add periodic re-resolution of `swarm_capmail_peers.p2p_addr` hostnames (or cache the last resolved `SocketAddr` in `swarm_capmail_peers`).
3. **Lab WireGuard MTU note:** Resetting the isolated WireGuard sidecar to `MTU 1280` with a fresh UDP port eliminated the earlier mid-transfer stall; keep `MTU 1280` documented for tunneled 6PN test environments.
4. **Still pending before production release:** All original P0/P1 production gates remain open (live standing-lease/subnet-attestation witness issuer, epoch rollover/governance sync, trusted live PoS journal and automated settlement writers, full hosted billing activation flow + production trust roots, multi-node 25-node chaos + 24h soak, BTN/PTP packet-capture sentinel, and staging backup/restore verification).

---

## 5. Fly.io Live Burn-In Remediation Batch (`b04fe473c0e6e8101f00512012aaedf3a48576f7`)

Follow-up live burn-in against both Fly.io Mycelium instances (`monarr-mycelium-node1` and `monarr-mycelium-node2`) logged 14 items (`FIX-001`–`FIX-014`): 13 real defects remediated across 31 files (`980 insertions(+), 143 deletions(-)`, including rebuilt `crates/monarr-web/src/ui/dist/*` bundles), and 1 confirmed intentional design (`FIX-012`, `.shot.bare` posterless tile wall in `crates/monarr-ui/styles/12-sheet.css`).

### Summary of Fixes in `b04fe473`

- **`FIX-001` (HIGH, UI/Auth):** `crates/monarr-ui/src/bin/monarr-swarm/main.rs::read_bearer_token()` now checks `localStorage` first, then `sessionStorage` for `["monarr_token", "monarr_bearer"]` (matching `api.rs::get_stored`). Added regression check in `scripts/verify_swarm_ui.cjs`.
- **`FIX-002` (HIGH, Runtime/Transfers):** Added `try_handle_swarm_only_batch_remove()` in `bin/monarr/src/runtime/control_transfers.rs` and updated `bin/monarr/src/runtime/control.rs::transfer_batch_control` so pure `MonarrSwarm` `TorrentOnly` removal uses `ReviewReceiptStore` 2-phase review gated on `ModuleId::Swarm` (rejects `force_delete` with `403`, writes zero rows to `monarr.db`). External/mixed targets remain strictly gated on `ModuleId::BtExternal` and Guardian.
- **`FIX-003` (MEDIUM, Swarm/Networking):** Added `register_peer_endpoint()`, `refresh_peer_addrs()`, and `peer_endpoints()` in `crates/monarr-swarm/src/peer_transport.rs`; wired into `lib.rs`, `capmail_bridge.rs`, and `backend.rs` to retain cached `SocketAddr`s on transient DNS failure and re-resolve hostname endpoints across rolling restarts.
- **`FIX-004` (MEDIUM, Web/Observability):** Updated `crates/monarr-web/src/assistant_proxy.rs` (`proxy_json_get_with_auth_quiet`, `assistant_json_get_quiet`, `proxy_json_get_quiet`) to log at `debug` instead of `warn` when probing unconfigured default sidecar URLs (`127.0.0.1:8788`/`8765`) that have never answered.
- **`FIX-005` (LOW, UI/Setup):** Updated `crates/monarr-ui/src/views/settings_setup.rs::DownloadClientsSummary` to accept `swarm_active: bool`, count standalone Mycelium toward `total_configured()`/`ready()`, and render a `Mycelium: Active` badge.
- **`FIX-006` (HIGH, Swarm/Backend):** Added `is_standing_refusal_error()` in `crates/monarr-swarm/src/backend.rs` so non-transient standing refusals (`PARTITION_GRACE_72H`, `peer standing forbids`, `REVOKED`, `SUBNET_SUSPENDED`) transition `swarm_staged_torrents.state` to `'error'` -> `TransferState::Error` (preserving `'paused'`).
- **`FIX-007` (MEDIUM, Swarm/Control):** Updated `crates/monarr-swarm/src/control.rs:114` SQL to project `lease_standing` as `CASE WHEN unixepoch(expires_at) > ?1 THEN standing ELSE 'EXPIRED' END`.
- **`FIX-008` (MEDIUM, Swarm/Details):** Added `read_staged_torrent_meta()` in `crates/monarr-swarm/src/backend.rs` (sanitized display name & `piece_length` from validated local `.torrent`, bounded 16 MiB, no symlinks) and populated top-level `infohash_v1`, `info_hash_v2`, `piece_size`, `pieces_have`, `pieces_num`, and `addition_date` (`i64`) on transfer info/inspect responses.
- **`FIX-009` (LOW, Swarm/Torznab):** `crates/monarr-web/src/prowlarr_routes/parity_ext.rs` now emits `<torznab:attr name="size" value="..."/>` matching `<enclosure length="..."/>`.
- **`FIX-010` (HIGH, UI/Transfers & Globe):** Updated `crates/monarr-ui/src/views/pipeline.rs` (`active` 3-tuple `(bt-external, usenet, swarm)`, recognizes `"monarr_swarm"` as online/writable) and `crates/monarr-web/src/ui/globe.js:3292` (`dataset.swarm !== 'true'`).
- **`FIX-011` (MEDIUM, UI/Module Gating):** Gated disabled-module API calls across `pipeline.rs`, `settings_setup.rs`, `schedule/week.rs`, `settings_indexers.rs`, and `settings_profiles.rs`.
- **`FIX-012` (UI/Overview):** Confirmed intentional design (`.shot.bare` posterless proportional-grid tile wall with `aria-label` + hover/focus caption).
- **`FIX-013` (LOW, UI/Mycelium Polish):** Human-readable ranges (`1–10`, `0–4`), blank input for `min_height_px: null`, sanitized `Dry-run preview result` card without `confirm_token`, `—` in empty `Flags` cells, and aligned `.swarm-clocks`/`.swarm-form-grid` layout.
- **`FIX-014` (LOW, UI/Setup Matrix):** Dynamic `total_groups`/`total_caps` (`27 capabilities`) and `Loading runtime modules…` state in `crates/monarr-ui/src/views/settings_setup.rs`.

### Local Quality Gates on `b04fe473`

- `./scripts/build_ui_wasm.sh`: PASS (all embedded budgets green: `startup` `1,046,770 / 1,048,576 B`, `lazy_swarm_on_demand` `65,681 / 131,072 B`, `globe_on_demand` `28,783 / 65,536 B`, `served_total_with_loader` `59,813 / 65,536 B`, `admin_on_demand` headroom `134,062 B`).
- `cargo fmt --all -- --check`: PASS.
- `cargo clippy --locked -p monarr-swarm -p monarr-web -p monarr --all-targets -- -D warnings`: PASS (`0` warnings).
- `cargo test --locked -p monarr-swarm --lib`: `fix00` regression tests `2/2` PASS (initial run `47/48`, fixed test SQL column names and re-verified).
- `cargo test --locked -p monarr-swarm --test swarm_live_transfer_e2e`: `3/3` PASS.
- `cargo test --locked -p monarr-web --lib swarm`: `7/7` PASS.
- `cargo test --locked -p monarr-web --lib assistant_proxy`: `3/3` PASS.
- `cargo test --locked -p monarr --bin monarr -- swarm`: `7/7` PASS.
- `cargo test --locked --manifest-path crates/monarr-ui/Cargo.toml --bins`: `249/249` `monarr-ui` + `6/6` `monarr-globe` PASS.
- `scripts/verify_swarm_ui.cjs`: updated with `FIX-001` regression check (not executed locally; requires `playwright-core`).

### Live Fly.io Deployments & Verification (`b04fe473`)

- **`monarr-mycelium-node1`:** `git_sha: b04fe473c0e6`, `build_utc: 2026-12-27T21:48:59Z`, image `registry.fly.io/monarr-mycelium-node1:deployment-01MAWQMZ8BFAF17R8NTF4CVFZG` (`54 MB`).
- **`monarr-mycelium-node2`:** `git_sha: b04fe473c0e6`, `build_utc: 2026-12-27T21:48:59Z`, image `registry.fly.io/monarr-mycelium-node2:deployment-01MAWRV4SSH911XEJZ85JT604Z` (`54 MB`).
- **Verified live (11/13 defects):** `FIX-001` (Remember-Me login, zero 401s on all 4 Mycelium tabs), `FIX-002` (`force_delete` → `403`, reviewed `torrent_only` detach of `gamma` on `node1` → `200`, `detached_confirmed`, `0` `monarr.db`/`-wal` hits), `FIX-003` (rolling restart of `node2` recovered `1/1`, `capmail_peer_count: 2`, `private_swarm_peers: 1` without manual sync), `FIX-004` (`0` `assistant_proxy` `WARN` lines and `0` `tini` warnings on both nodes), `FIX-005` (`Mycelium: Active` / `1 configured`), `FIX-007` (`lease_standing: "EXPIRED"` with `lease_ttl_secs: 0`), `FIX-008` (display names, `piece_size: 2097152`, `pieces_num: 360`, top-level `infohash_v1`/`info_hash_v2`), `FIX-009` (`<torznab:attr name="size" value="754974720"/>`), `FIX-011` (`0` HTTP 4xx/5xx across all UI views), `FIX-013`, `FIX-014`.
- **Unit-verified only (`FIX-006`):** Live re-trigger blocked because `gamma` was removed during the `FIX-002` check and both lab nodes' 24h standing leases remain expired (`lease_ttl_secs: 0`, `psk_ttl_secs: 0`).
- **Isolation & heartbeats:** Both nodes report `SHM_FILES:` (empty), `/config/monarr.db:0`, `/config/monarr.db-wal:0`, `failed_module_count=0`, `recent_error_events=0` (`node1` `rss_mib=98.6`, `node2` `rss_mib=93.4`). Track B security sweep passed (`0` 5xx, `0` secret leaks, `401` on bad/missing auth & Torznab keys, `409` on tampered `confirm_token`).
- **Current lab transfer state:** `node1` seeding `alpha` (`93fefd94...`) and `beta` (`f031dd2c...`); `node2` seeding `gamma` (`70bd96a7...`) and `beta` (`f031dd2c...`).

### Residual Follow-Ups & Final Fix Batch (`FIX-010` `/globe`, `FIX-015`, `FIX-016`)

Full local + live Fly.io end-to-end smoke and chaos testing also live-verified `FIX-006` (`gamma` on `node1` transitioned to `state='error'` in `2.8s` on `PARTITION_GRACE_72H`, `pause`→`paused`, `resume`→`200`, `force_delete`→`403`, reviewed detach→`detached_confirmed`), passed all 8 local `swarm_chaos_e2e` drills, `swarm_live_transfer_e2e` `3/3`, `monarr-bt` (`301/301`, `chaos_conformance` `5/5`, `private_tracker_release_gate` `4/4`, `swarm_conformance` `17/17`), `monarr-capmail` `8/8`, bidirectional Byzantine `:51820` TCP fuzzing (all 8 probes `0` bytes echoed), 40-request burst load on both nodes (`40/40` expected codes, `0` 5xx), and sequential rolling restarts (~`10s` per node, `0` manual `capmail/sync`).

Closed in the follow-up commit immediately following `41e1309`:
- **`FIX-010` (`/globe`):** `crates/monarr-web/src/ui/globe.js` now displays `Private swarm active` / `Mycelium peer IPs stay hidden on the public map.` on standalone Mycelium nodes instead of `No live client`.
- **`FIX-015` (Transfer Inspector files & pieces):** `crates/monarr-swarm/src/backend.rs` now populates `TransferInfo.files` from validated staged `.torrent` metainfo (non-padding, bounded 1000 entries, no symlinks), and `crates/monarr-ui/src/views/pipeline.rs` renders `Pieces: <have> / <num>`.
- **`FIX-016` (Pre-hydration flash):** Added loading guards on `/pipeline/swarm` (`pipeline.rs`) and `/settings/setup` Modules Matrix header (`settings_setup.rs`) so disabled/zero counts do not flash before `/api/v1/modules` resolves.

Remaining non-blocking / release-gate items:
1. **Expired 24h lab leases:** Both Fly.io lab nodes' 24h standing leases expired (`lease_ttl_secs: 0`), preventing fresh 720 MiB downloads, invite creation, and bounty fills without newly signed witness leases.
2. **Minor observations (non-bugs):** Leftover synthetic `aaaa...` placeholder item in lab catalog; `POST /api/v1/swarm/cryo-freeze` returns `403` rather than `400` on malformed payload (`enable` instead of `enabled`); `handlers_transfers.rs` calls `check_auth(&st.cfg, &headers)` rather than `EffectiveWebConfig` on some transfer routes.
