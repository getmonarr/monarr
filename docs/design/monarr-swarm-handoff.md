# Monarr Mycelium Cross-Machine Handoff

> **Production release decision: HOLD.** Keep `[modules].swarm = false` in production. Neither feature branch has been merged into `main`, tagged, or deployed to production.

## 1. Repositories, Branches, and Commits

### Monarr (`getmonarr/monarr`)

- **Branch:** `feat/monarr-swarm`
- **Code HEAD before this handoff commit:** `fef0be1f347e65bce520aaa65971ad6b81608b34`
- **Previously published HEAD:** `9cddec96ae93256b93995047ceb82c2aaec56c5a`
- **Commits added since `9cddec96`:**
  - `76de83dc` — `fix(mycelium): remediate audit defects, wire live SwarmNoise P2P, runtime bindings, and lazy CSS`
  - `b6a9fb81` — `feat(swarm): wire live CAPMail control-plane bridge and auto-start transport`
  - `9a325dc3` — `fix(swarm): streaming assembly, 4MiB binary frames, metainfo fetch, and async downloads`
  - `4fe0d4c2` — `fix(swarm): enable standalone Mycelium /api/v1/transfers routing and partial-peer fallback`
  - `fef0be1f` — `fix(swarm): add frame I/O timeouts, Pause cancellation, verifying state, and 30m beacon cadence`

### MuddleMail Billing (companion CAPMail server repository)

- **Branch:** `feat/monarr-swarm-billing`
- **HEAD:** `5ac26e1d6476d653f922e796ea7bb7a67010fad9`
- **Previously published HEAD:** `c3447a349989a8fe1ce6da007b43e00423deaa69`
- **Commit added since `c3447a3`:**
  - `5ac26e1` — `feat(billing): add mailbox-scoped zero-oracle voucher reconciliation endpoint`

### Quick Checkout on Another Machine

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
