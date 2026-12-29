# Monarr Mycelium design and implementation plan

[Documentation](../README.md) · [Runtime architecture](../arr-ecosystem-architecture.md) · [Test handoff](monarr-swarm-handoff.md) · [Release review](../MONARR_RELIABILITY_PLAN.md#release-and-rollout)

**Production remains on hold.** Mycelium is an optional, invitation-only network. The [full build](../../bin/monarr/Cargo.toml) includes its code. The [configuration](../../monarr.example.toml) keeps `swarm = false` under `[modules]` at startup. Changing that switch requires a restart. Publication has its own opt-in policy.

For an isolated evaluation, follow the [operator verification steps](../OPERATIONS.md#mycelium-verification-in-an-isolated-installation). The CLI uses `monarr mycelium` with aliases `myc` and `swarm`. The internal crates retain the `monarr-swarm` name. Embedded MonarrBT handles private Mycelium transfers. qBittorrent continues to own its external tracker sessions.

## Original design scope

This proposal was prepared on `feat/monarr-swarm` from `bfcc89d6`. The sections below preserve the initial design decisions and proposed milestones. Consult the [handoff](monarr-swarm-handoff.md) for the cases actually tested and the remaining release conditions.

> **Hard Safety Boundary:** Upstream dirty `main`, standalone read-only `monarr-bt` (`3f2d6dd`), and the MuddleMail CAPMail server repo remain untouched during Phase 0. `#![forbid(unsafe_code)]`, `panic = "abort"`, zero `-rc` OpenMLS crates in Epoch 1, and `PUBLIC_DISCOVERY_COMPILED == false` on `monarr-bt` are immutable invariants.

---

## 1. Executive Summary & Founding Decisions (7 Locked Decisions)

MonarrSwarm embeds a private, invite-only, stealth-governed peer-to-peer swarm directly inside Monarr's single static Rust binary (`#![forbid(unsafe_code)]`, musl-safe, zero Node.js runtime) while keeping external BTN/PTP qBittorrent/Transmission fleets 100% isolated behind 4 hard isolation walls.

1. **Embedded `monarr-bt` With Single Unified `monarr-metainfo`:** Re-embed `crates/monarr-bt` (`default = []`, `PUBLIC_DISCOVERY_COMPILED == false`) and `crates/monarr-capmail` into the `monarr` workspace, consolidating onto one `crates/monarr-metainfo` targeting `monarr-core` (retaining `rewrite_torrent_preserving_raw_info` and BEP-52 `merkle.rs`), re-targeting from `monarr-bt-core` / `monarr-bt-runtime` to `monarr-core` / `monarr-storage` / `monarr-kernel` / `monarr-db`, and adding `maker` + `swarm` to both `full` and `nas-mediacenter` in `bin/monarr/Cargo.toml` (with `[modules].swarm = false` default).
2. **Two-Clock Stealth Founder & Airgapped Root Binary:** `bin/monarr`, `monarr-web`, and `monarr-ui` MUST contain zero Founder keys, `is_founder` flags, exemptions, or sequential seat indices. Monthly `GovernanceEpochCheckpoint` + `ReleaseFeedManifest` signing lives solely in an airgapped offline binary `bin/monarr-swarm-root` (never linked into `bin/monarr`). Genesis launches at `m >= 4` Supernodes (`m >= 5` recommended). Daily `SwarmEpochPSK_e` derives strictly via pure-`ring` Supernode X25519 + HKDF-SHA256 pairwise-sealed quorum commit-reveal (zero Founder daily touches, zero `-rc` OpenMLS crates in Epoch 1, 100% identical binary across Member / Supernode / Founder).
3. **90-Day Dead-Man's Switch Succession:** Strict BFT quorum `Q_succ = floor(2 * |S| / 3) + 1` (`|S| >= 4`) gated on: (1) local-clock `now_local >= last_checkpoint_utc + 90d`, (2) mandatory `14d` public `SuccessionIntent` contest window with single-packet Founder veto (`Swarm_Root_SK` or `Recovery_Root_SK`), (3) `EquivocationSlashingProof` demoting split-brain equivocators, and (4) permanent `revoked_root_pks_json` tombstone rejecting generation `<= g` forever.
4. **Recursive Cluster Trees (`depth 0..=4`) & Invites-Only `SubtreeFreezeOrder`:** Cold `Swarm_Root_PK` is off-tree. `tree_depth = 0` = Cluster Supernode; `tree_depth = 1..=4` = Members (`lineage_path.len() == tree_depth`; `depth == 4` hard-codes `can_invite = false`). Every `SwarmMemberCert` requires `K`-of-`M` non-cluster Witness co-signatures. Damped upward risk ($\gamma = 0.5$, branch cap $C_{\text{branch}} = 2.0$ / `3.0` on `>= 2` Tier-3) ensures 1 rogue subtree (`B -> 20: 18 bad`) collapses `B` locally (`RESTRICTED_ACCESS` = `SEED_ONLY`, `0` collateral strikes) without grief-nuking Supernode `S`. `SubtreeFreezeOrder` (`72h` initial hold, `webauthn_verified`, `<= 2/30d`, renewable once to `14d` by Witness Quorum) freezes **new invite minting ONLY** — never downgrades `S == 0` users' grabs or seeding.
5. **Cohort 1–4 Launch Curve, Unlinkable `svch1.` Vouchers & Anti-Squatting:** Hosted MuddleMail billing (`$0` / `$5` / `$10` / `$20/yr`; open self-hosted MuddleMail CAPMail servers always `$0`) runs in an airgapped DB with zero `member_id` or `Node_PK` columns. `swarm.db` stores zero seat numbers or raw emails. Cohort 1–3 seats require `>= 1` cleared HnR torrent OR `>= 72h` verified PoS within `30d` (auto-reclaimed on Day 31). Atomic 1-time `swarm_member_state.activation_proof_claimed` (`0 -> 1`, zero `ticket_id` stored) caps `1` `ActivationProofToken` per member lifetime. Swarm surfaces only coarse rounded Ignition buckets (`25`-seat `< 450`, `5`-seat `450..495`, plus `T_start + 180d` safety valve). Detached `svch1.` vouchers (`EarnedFreeYear` / `GiftASeat`, month-quantized, `409` replay nullifier, `<= 1` Earned Free Year per `member_id` AND per `mailbox_id` per rolling `12mo`, `<= 30%` global dilution ceiling) preserve billing unlinkability.
6. **2-Phase `15s`/`1.2s` PoS, Mystery-Shopper, Ingest-to-Swarm & Anti-Collusion Requests/Flagging:** Self-reported announces are never authoritative. 2-Phase BEP-52 PoS allows `15s` HDD spin-up (`0x80 PosWake`/`0x81 PosReady`) followed by a tight `500–1200ms` 8-block burst (`0x82`/`0x83`) verified via `monarr_metainfo::merkle::verify_merkle_proof_for_file`. `>= 2` cross-subtree & cross-`/24`/`/48` choke reports trigger an indistinguishable ephemeral-lease Mystery-Shopper probe (`+2` Strikes on `2` failures). Auto-ingest defaults OFF, immutably blocks BTN/PTP/exclusive/`no-swarm`, performs O(1) `pieces_root` CoW cross-seeding (`O_NOFOLLOW` + `break_hardlink_cow()`), and pauses immediately on `>= 1` active flag. Escrowed `SwarmRequest`s enforce `monarr-probe` contracts + `>= 95%` `72h` PoS Hold + `90d` refund. Flagging (`>= 10%` `SwapReceipt`, `100 BP` bond) uses uploader-fee-funded `HonestDefect` Patrol (`200 BP` fee -> `+150 BP` Patrol / `50 BP` burn -> **`-50 BP` net collusion EV**), `>= 2` cross-subtree subjective `SoftQuarantine`, strike-free `Self-Retract` (`<= 2/90d`, `<= 24h` post-publish or `<= 12h` post-1st-flag, blocked on `Malware` proof), and `ReleaseTombstone` clearing snatcher HnRs.
7. **3-Tier ISA-18.2 Notifications, `redacted_payload_mode` & Lazy `monarr_swarm.wasm`:** Preserves Monarr's 7-landmark IA and `<= 1 MiB` gz startup budget via a 3rd lazy WASM bin `monarr-swarm` (`<= 128 KiB` gz, `0 B` startup/admin/globe overhead when off). `AppState::has_transfer_client` covers all 5 verified `monarr-ui` sites for swarm-only nodes. Cloud webhooks default `redacted_payload_mode = true` with Discord `allowed_mentions.parse = []`, Slack `mrkdwn` escaping, and CRLF/bidi/token stripping.

---

## 2. Workspace Consolidation & Cargo Dependency Alignment

### Single Unified `monarr-metainfo` & Re-Targeted `monarr-bt` / `monarr-capmail`

- **One `crates/monarr-metainfo`:** Keep `monarr`'s `crates/monarr-metainfo` (targeting `monarr-core`), retaining `rewrite_torrent_preserving_raw_info`, strict BEP-3 ascending dictionary key validation, hybrid consistency checks, subfolder stem sanitization, and identical BEP-52 `src/merkle.rs` (`verify_merkle_proof_for_file`).
- **Imported `crates/monarr-bt`:** Default features `[]` (`PUBLIC_DISCOVERY_COMPILED == false`, `#![forbid(unsafe_code)]`). Re-targeted to `monarr-core`, `monarr-metainfo`, `monarr-db`, `monarr-storage`, and `monarr-kernel` (zero duplicate `Database` actor or `StorageEngine` duplication; small bt-specific config/types live inside `crates/monarr-bt/src/`).
- **Imported `crates/monarr-capmail`:** `#![forbid(unsafe_code)]`. SSRF/IP checks point to `monarr_core::net` (strict superset adding `is_teredo` and `is_nat64_local` metadata guards). Phase 1 fixes `K7-CAP-001` (`x-capmail-epoch` strict parser at `src/client.rs:488,804`).
- **New Crates (Phases 1–2):**
  - `crates/monarr-swarm-crypto` (pure `ring 0.17` + `blake3 1` + `zeroize 1`, zero `openmls`).
  - `crates/monarr-swarm-econ` (pure-Rust deterministic math, multi-leg `mBP` ledger, discrete-event simulation suite).
  - `crates/monarr-swarm` (`ModuleId::Swarm`, `swarm.db`, `swarm_catalog.db`, quorum, PoS, mirror, ingest, requests, flagging, backend).
  - `bin/monarr-swarm-root` (airgapped Founder CLI, NEVER linked into `bin/monarr`).

### Unified Cargo Versions (`Cargo.toml`)

| Crate / Setting | Resolution | Rationale |
|---|---|---|
| `rust-version` | `1.99` | Aligned with `monarr` workspace |
| `sha1` | `0.11` | Preserves ARM SHA / x86 SHA-NI in `monarr-bt`; BTN hash invariants byte-identical |
| `sha2` / `ring` / `rusqlite` | `0.11` / `0.17` / `0.32` (`bundled`) | Already aligned (includes SQLite FTS5) |
| `base64` | `0.23` | Align `monarr-capmail` to `monarr` |
| `rand` | `0.10` | Port `monarr-bt` `thread_rng().gen()` -> `rand::rng().random()` (`RngExt`) |
| `webpki-roots` | `1.0` | Align `monarr-bt` to `monarr` |
| `blake3` | `1`, `default-features = false`, `features = ["pure", "std"]` | Safe static `x86_64`/`aarch64-unknown-linux-musl` builds without C/ASM toolchain breaks |
| `socket2` | `0.6`, `features = ["all"]` | Needed by `monarr-bt/src/net_guard.rs` and `utp.rs` |
| `openmls` | **Excluded in Epoch 1** | Zero `-rc` crates, zero `ed25519-dalek` duplication, 100% Member/Supernode binary parity |

---

## 3. Cryptography, Identity, Governance & Unlinkable Vouchers

### Wire Schemas & Algorithm Agility
- Canonical `SigEnvelope<T>` (`#[serde(deny_unknown_fields)]`, max `16 KiB`): signs `("monarr.swarm.sig.v1", proto_epoch, alg, domain_tag, swarm_id_hex, &payload)` with `BTreeMap` canonical key order.
- Epoch 1 accepts `"ed25519-v1"` via strict canonical `ring` Ed25519 (rejecting weak/non-canonical keys). Epoch 2 introduces `"ed25519+mldsa44-v2"` dual-sig with `>= 30d` dual-accept rollback window before `min_alg` enforcement.
- **Token Plane Separation:** `cap1.` = MCP control plane; `scap1.` = `SwarmStandingLease` (`6h` TTL, renew at `3h`, `±120s` skew, `K`-of-`M` non-cluster Witness multi-sig, `72h` `SEED_ONLY` partition fallback); `svch1.` = Unlinkable MuddleMail Billing Voucher / Launch Ticket. `scap1.` and `svch1.` fail closed (`401`) on `/mcp` and are blocked in MCP tool arguments.

### Two-Clock Stealth Founder & Pure-`ring` `SwarmEpochPSK_e`
- Cold `Swarm_Root_SK` lives offline (`bin/monarr-swarm-root`), signing monthly UTC `GovernanceEpochCheckpoint` + `ReleaseFeedManifest` (with `min_protocol_version` `30d` sunset floor, or `>= 72h` only on `urgent_cve` co-signed by `K`-of-`M` Supernodes).
- Post-sunset outdated peers downgrade to `SEED_ONLY` (`SWARM_UPGRADE_REQUIRED`) for `30d` grace with `0` false HnR strikes (unless `urgent_cve_hard_cut == 1`).
- Daily `SwarmEpochPSK_e` uses pairwise-sealed X25519 + HKDF-SHA256 + AES-256-GCM quorum commit-reveal across active unrevoked Supernodes (`|S| <= 64`, `< 5ms`, `<= 7 KiB`):
  - **Liveness invariant:** Round-2 derivation hashes strictly the canonical quorum-agreed `revealed_cert_ids` subset (`|revealed| >= K`) signed in `SwarmOperationalEpochSummary`, so 1 Supernode crashing between Round 1 and Round 2 never stalls rollover.
  - Mid-day Supernode eviction triggers immediate sub-epoch `(day, rev + 1)` excluding the evicted Supernode's `sn_x25519_pubkey` (instant PCS).
  - Public PoS seed: `epoch_beacon_e = BLAKE3("monarr.swarm.pos_beacon.v1" || swarm_id || e_le || sorted(commit_i))`.

### 90-Day Dead-Man's Switch Succession
- `Q_succ = floor(2 * |S| / 3) + 1` (`|S| >= 4`).
- Gate 1: local clock `now_local >= last_checkpoint_utc + 90d` (kills clock-lie coups).
- Gate 2: mandatory `14d` public `SuccessionIntent` contest window; any valid checkpoint/rotation from `Swarm_Root_SK` or `Recovery_Root_SK` cancels globally.
- Gate 3: `2 * Q_succ > |S| + |S|/3` guarantees overlap -> `EquivocationSlashingProof` demotes split-brain equivocators.
- Gate 4: `SuccessionFinal(g + 1)` permanently writes `old_root_pk` into `swarm_root_state.revoked_root_pks_json` (rejects `<= g` forever).

### Recursive Cluster Trees (`depth 0..=4`) & `SubtreeFreezeOrder`
- `depth = 0`: Cluster Supernode (`SwarmSupernodeCert`, `lineage_path = []`).
- `depth = 1..=4`: Members (`SwarmMemberCert`, `lineage_path.len() == tree_depth`, `lineage_path[0] == cluster_anchor_cert_id`, `lineage_path.last() == parent_id`).
- `depth == 4`: hard-coded `can_invite = false` (inviters require `tree_depth <= 3`).
- `SwarmAdoptionCert` is strictly individual leaf-level (resets one member to `depth = 1`, zero descendant smuggling).
- `SubtreeFreezeOrder`: Cluster Supernode `depth == 0` only, `signer_cert_id == target.cluster_anchor_cert_id`, `webauthn_verified == true`, `<= 2 / 30d`, `E_u >= 0.70 B_u` or pending Witness audit, `72h` initial hold (renewable once to `14d` by Witness Quorum), freezes **new invite minting ONLY**.

### Cohort 1–4 Launch Curve & Unlinkable `svch1.` Vouchers
- **DB Airgap:** `muddle-store` billing DB (`billing_seats`, `billing_redeemed_vouchers`, `billing_cohort_counter`) holds zero `member_id` / `Node_PK`. `swarm.db` holds zero seat numbers, emails, or payment info.
- **Pricing:** Cohort 1 (`#1–500`): `$0` Year-1 (`T_500` clock start + `T_start + 180d` safety valve + `72h` Ignition Festival); Cohort 2 (`#501–1000`): `$5`; Cohort 3 (`#1001–1500`): `$10`; Cohort 4 (`#1501+`) & Year 2+: `$20/yr`. Self-hosted MuddleMail CAPMail servers always `$0`.
- **Anti-Squatting:** Cohort 1–3 require `>= 1` cleared HnR torrent OR `>= 72h` verified PoS within `30d` (reclaimed Day 31). `swarm_member_state.activation_proof_claimed` (`0 -> 1`, zero `ticket_id` stored) caps `1` `ActivationProofToken` per member lifetime.
- **Coarse Ignition Buckets:** `25`-seat buckets `< 450`, `5`-seat buckets `450..495`, plus `T_start + 180d` safety valve.
- **Earned Free Year & Gift-a-Seat:** 3 paths (48/52w Mastery `>= 98%` + `150,000 BP` burn; Top 5% Season; Healthy Supernode Witness `>= 98%`). `<= 1` Earned Free Year per `member_id` AND per `mailbox_id` per rolling `12mo`, `409` replay nullifier, `<= 25%` non-Supernode + `<= 5%` Supernode = `<= 30%` global dilution ceiling (`+$2,935` to `+$35,832` Y2 net margin at 30% cap).
- **14d Lapsed Billing Grace & Escape Hatch:** Zero seeding interruption during 14d grace; migrate anytime to a self-hosted MuddleMail CAPMail server via signed `"monarr.swarm.capmail_migrate.v1"`.
- **Honest Boundary:** Epoch 1 detached `svch1.` (`witness-multisig-v1`) is unlinkable against single-DB compromise; Epoch 2 upgrades via version agility to RFC 9474 RSABSSA blind signatures.

---

## 4. 4 Hard BTN/PTP Isolation Walls, SQLite Schemas & Core Subsystems

### 4 Hard BTN/PTP Isolation Walls
1. **Routing Interlock:** Dedicated `TransferBackendKind::MonarrSwarm` (preserving legacy `"native_bt"` -> `Qbittorrent` deserialization and additive `/api/v1/*` + `*arr` compat). `TransferRouter` routes `monarr-swarm+https://` / `TransferSource::SwarmManifest` only to `MonarrSwarm`, and immutably refuses `broadcasthe.net`, `landof.tv`, `passthepopcorn.me`, and strict-whitelist domains (dual-enforced in `monarr-bt/src/policy.rs`).
2. **Process/DB/Net Quarantine:** Dedicated `swarm-data/{swarm.db, swarm_catalog.db, seeds/, torrents/, keys/}`, separate `SwarmNoise` listener port, optional independent `bind_interface` / `proxy_url`, excluded from `audit_fleet_ips`.
3. **Cryptographically Distinct Infohashes:** `MakeTorrentOptions::swarm_preset()` forces BEP-52 Hybrid, `private = true`, `source = "MONARR-SWARM:<short_id>"`, randomized `entropy`.
4. **Hardlink CoW Safety:** `O_NOFOLLOW` hardlinks/reflinks guarded by `monarr-bt/src/storage_io.rs::break_hardlink_cow()` so external BTN/PTP files are bit-for-bit untouchable.

### SQLite Schemas (`PRAGMA locking_mode=EXCLUSIVE`, `WAL`, `synchronous=FULL`, zero `-shm`)
- **`swarm.db`:** `swarm_schema_migrations`, `swarm_identity` (`CHECK(tree_depth BETWEEN 0 AND 4)`), `swarm_governance_epochs`, `swarm_operational_epochs`, `swarm_standing_leases`, `swarm_revocation_deltas`, `swarm_tree_edges`, `swarm_obligations`, `swarm_swap_receipts`, `swarm_pos_journal`, `swarm_choke_reports`, **multi-leg `swarm_ledger_tx` + `swarm_ledger_legs`** (`SUM(delta_mbp) == 0` atomically, `UNIQUE(idem_key)`), **`swarm_root_state`** (90d Dead-Man's Switch + `revoked_root_pks_json` + protocol sunset), **`swarm_member_state`** (`unpaid_clawback_debt_mbp`, `activation_proof_claimed`, `free_year_last_claimed_at`, `self_retract_count_90d`, `auto_ingest_paused_reason`), `swarm_requests`, `swarm_flags`, `swarm_ingest_queue`, `swarm_replay_guards`.
- **`swarm_catalog.db`:** `catalog_sync_state`, `catalog_releases`, `catalog_release_files` (O(1) `pieces_root` index), `catalog_releases_fts` (FTS5 `< 5ms` p99 at 100k releases), `catalog_torrent_cache` (128 MiB LRU).

### `SwarmNoise`, Keyless Mirrors, 2-Phase PoS & Mystery-Shopper
- `Noise_XXpsk0` with daily `SwarmEpochPSK_e` (`±1h` UTC midnight overlap) + `SwarmStandingLease` wire check + `min_protocol_version` `SEED_ONLY` post-sunset downgrade (`30d` grace) + opcodes `0x80..0x85`.
- Keyless stateless `monarr swarm-mirror` (zero signing keys, client-verified deltas/torrents, authenticated STUN + uTP hole-punch `0x85 UtpPunchSignal`, zero media bytes relayed, independent of CAPMail uptime).
- 2-Phase PoS: `0x80 PosWake` -> `0x81 PosReady` (`<= 15s` HDD spin-up) -> `0x82 PosBurstChallenge` (8 random 16 KiB blocks) -> `0x83 PosBurstProof` (`RTT_p20 + clamp(2*RTT_p20 + 350ms, 500ms, 1200ms)`), verified by `verify_merkle_proof_for_file`. Adaptive Witness quorums (`|S| >= 5`: `3-of-5`; `|S| == 4`: `2-of-3`; degraded `|S| == 3`: `1-of-2` leases only with strikes paused).
- Mystery-Shopper: `>= 2` cross-subtree & cross-`/24`/`/48` `ChokeTimeoutReport`s trigger indistinguishable ephemeral-lease fetch (`+2` Strikes on `2` failures + `100%` epoch PoS/BP void).

### Ingest-to-Swarm, Escrowed Requests & Bad-Upload Flagging
- **Ingest-to-Swarm (`PostProcessStage::SwarmIngest`):** Defaults OFF; hard-blocks BTN/PTP/exclusive/`no-swarm`; O(1) `pieces_root` zero-download CoW cross-seed; non-duplicate fresh BEP-52 Hybrid publish (`<= 10/hr` rate cap; immediate circuit-breaker pause on `>= 1` active flag).
- **Requests (`requests.rs`):** `>= 1,000 BP` escrow (`5%` burn; `0%` Vanguard own pledge only; `0` Pioneer/leaderboard on self-fill; `90d` refund), mechanical `monarr-probe` contract gate, `72h` PoS Hold (`>= 95%` pass), `250 BP` dispute bond, `2-of-3` cross-subtree arbitration.
- **Flagging (`flagging.rs`):** Verified snatcher (`>= 10%` `SwapReceipt`, `100 BP` bond) or `Sentinel+` (`0 BP`, `<= 5/24h`). Subjective `SoftQuarantine` requires `>= 2` cross-subtree & cross-`/24`/`/48` verifiers; mechanical `ManifestMismatchProof` triggers instant `SoftQuarantine`. Strike-free `Self-Retract` (`<= 2/90d`, `<= 24h` post-publish or `<= 12h` post-1st-flag, blocked on `Malware` proof, `0 BP` Patrol). `HonestDefect`: `200 BP` Uploader Defect Fee -> `+150 BP` Patrol + `50 BP` burn (`-50 BP` net collusion EV). `DeceptiveFraud`: `+2` Strikes + BP clawback. `Malware`: instant Tier-3 + quorum push-revocation.

---

## 5. Recursive Economy & Double-Entry `mBP` Ledger (`crates/monarr-swarm-econ`)

- **Risk Equations (`180d` window, $\gamma = 0.5$):** $r_{\text{self}}(x) = w_{\text{age}}(x)\sum \text{sev}(k)$, $c_{\text{self}}(x) = \min(C_{\text{node}}, r_{\text{self}})$, $E_u = \sum \Phi(c)$, $\Phi(c) = \min(C_{\text{branch}}, c_{\text{self}}(c) + 0.5 E_c)$. $C_{\text{node}} = 1.5$ (or `3.0` Tier-3), $C_{\text{branch}} = 2.0$ (or `3.0` for `>= 2` Tier-3). $B_u = \max(3.1, 1.2 + 0.18 N_u^{\text{eff}})$ (Recruiter), $B_s = \max(3.5, 1.5 + 0.18 N_s^{\text{eff}})$ (Supernode). Amber pause at `0.70 B_u` (resumes `< 0.60 B_u`). Adoption excluded from $B_u$ for `90d` (`<= 50%` cap, `<= 10/30d`).
- **Dynasty Dividends:** Requires `Seeder` (`>= 5` cleared + `>= 500h` PoS) + distinct `/24`/`/48`, capped `<= 6` BP dividends (`6,000 BP`) and `<= 2` slots / `180d`.
- **Double-Entry `mBP` (`1 BP = 1,000 mBP`, checked `i64`):** Accounts `SYS:TREASURY_MINT`, `SYS:BURN_SINK`, `SYS:CLAWBACK_SINK`, `USER:{id}`, `ESCROW:REQ:{id}`, `ESCROW:DISPUTE:{id}`, `ESCROW:FLAG:{id}`. Every transaction has `>= 2` balanced legs (`SUM(delta_mbp) == 0`), `UNIQUE(idem_key)`, `USER:* >= 0`, clawback shortfall spilled to `unpaid_clawback_debt_mbp` (50% garnishment).

---

## 6. Human Factors Engineering (`ui-ergonomics-hfe`)

- **Operator Mental Model & Navigation:** Strictly preserves Monarr's 7-landmark IA (`PipelineTab::Swarm` at `/pipeline/swarm`, no 8th nav item) + `⌘K` palette group + isolated `/requests` PWA (`403` on `/api/v1/swarm/*`, zero swarm DOM). Private swarm is excluded from GeoIP Globe (`Private Swarm: N` numeric KPI only). `AppState::has_transfer_client` updates all 5 verified `monarr-ui` sites (`nav.rs:140`, `shell.rs:1937`, `headline.rs:42`, `overview.rs:639,686`) for swarm-only parity.
- **State, Freshness & Countdown Visibility:** Tri-clock freshness (`local_engine_at`, `quorum_lease_synced_at`, `capmail_last_probe_at`), `PoS Wake Margin` (`wake s / 15s`, `burst ms / 1.2s`), absolute + relative UTC countdowns (`T-24h/12h/2h`, `30d` protocol sunset, `14d` billing grace, `30d` Cohort activation), coarse Ignition Meter buckets, and progressive disclosure (`Archivist+` Trust Tree).
- **Feedback Cadence (ISA-18.2 3-Tier Alerts):** Tier-1 Urgent -> `needs_you` + CAPMail + push; Tier-2 Tactical -> opt-in / activity feed (`0` `needs_you` bump); Tier-3 Digest -> weekly CAPMail digest (`0` instant webhooks); `0` orange noise when healthy.
- **Actionable Error Recovery & Anti-Anxiety:** Zero-passkey `< 90s` CAPMail onboarding; `SEED_ONLY` preservation during `S=3`, `RESTRICTED_ACCESS`, `72h` partition, `14d` lapsed billing, and `30d` post-sunset grace (`0` false HnR strikes); explicit `SubtreeFreezeOrder` copy confirming grabs/seeds/PoS remain uninterrupted; 1-click zero-title Good-Standing Adoption.
- **Low-Friction Ergonomics & Accessibility:** Lazy `monarr_swarm.{js,wasm}` (`<= 128 KiB` gz, `0 B` startup delta when off), dry-run-first 2-phase confirms (`confirm_token` `300s` TTL) on all destructive/BP-spending ops, stdin-only CLI token ingestion, CVD-safe dual-encoded badges (`>= 4.5:1` OKLCH Dark/Light), `>= 44px` touch targets, `Incognito` (`Shift+I`) `.sensitive-text` blur on handles/titles/vouchers, zero Leptos `style=`, and zero `"founder"` or sequential seat strings anywhere in UI/CLI/API.

---

## 7. Security Engineering (`security-appsec-isolation`)

- **Trust Boundaries & Fail-Closed Auth:** 4 hard BTN/PTP isolation walls; strict token-plane separation (`cap1.` vs `scap1.` vs `svch1.`, `401` cross-plane rejection on `/mcp`, blocked in MCP tool args); `deployment_mode = "local"` preserves `404` on `/api/v1/capmail/*` remote-MCP routes; `/requests` PWA strictly isolated (`403` on `/api/v1/swarm/*`); `K7-CAP-001..005` strict CAPMail epoch/auth hardening + `monarr_core::net` SSRF guards (blocking RFC1918/metadata/Teredo/NAT64); `PUBLIC_DISCOVERY_COMPILED == false` on `monarr-bt`.
- **Input Validation & Canonical Path Safety:** Strict canonical BEP-3 bencode + ascending dict keys; `O_NOFOLLOW` + `break_hardlink_cow()` hardlink safety; `<<<UNTRUSTED_DATA>>>` fencing on peer strings; `sanitize_untrusted_notification_text()` stripping C0/C1/bidi/zero-width/ANSI/CRLF; Discord `allowed_mentions.parse = []`; Slack `mrkdwn` escaping; Telegram `escape_html`; canonical zero-passkey/zero-watermark `.torrent` files.
- **Secret & PII Hygiene:** `#![forbid(unsafe_code)]`, `Zeroizing`, `0600`/`0700` file perms, AES-256-GCM `SecretVault` (`swarm.node_ed25519_pkcs8`, `swarm.capmail_token`, `swarm.voucher_blinding_seed`) + `backup_and_stage_rotated_key` (`7d` dual-key overlap); `redact_*` extended for `scap1.` / `svch1.`; zero raw emails on swarm wire (`capmail_commitment` only); zero `member_id`/`Node_PK` in MuddleMail billing DB; zero seat numbers in `swarm.db`; `redacted_payload_mode = true` default on all third-party cloud webhooks.
- **Bounded Blast Radius & Replay Defense:** `bin/monarr-swarm-root` strictly airgapped offline; `swarm_replay_guards` (`2-slot × 64-shard`) surviving restarts; `SubtreeFreezeOrder` invites-only; `<= 10/hr` auto-publish rate cap + instant circuit-breaker pause on `>= 1` flag; `|S| == 3` pauses strikes fail-closed; loopback-only external sinks in all tests/burn-ins.

---

## 8. Phased Implementation Roadmap (Phase 0 – Phase 6)

| Phase | Scope & Key Targets | Exit Gate |
|---|---|---|
| **Phase 0 (Current)** | Master plan doc; consolidate single `crates/monarr-metainfo`; import `crates/monarr-bt` (`default-features = false`) & `crates/monarr-capmail`; align `Cargo.toml` (`sha1 0.11`, `base64 0.23`, `rand 0.10`, `webpki-roots 1.0`, `blake3 ["pure","std"]`, `socket2 0.6`); add `ModuleId::Swarm`, `TransferBackendKind::MonarrSwarm`, `ModulesConfig::swarm = false`, `swarm` + `maker` in `full` & `nas-mediacenter`. | `fmt`, `clippy -D warnings`, `cargo test --workspace`, `cargo deny check`, static `x86_64-unknown-linux-musl` check. |
| **Phase 1** | `crates/monarr-swarm-crypto`, offline `bin/monarr-swarm-root`, `monarr-capmail` `K7-CAP-001` fix, `monarr-core/{vault,secret}.rs` + `/mcp` token guards, `crates/monarr-swarm-econ` (6 sims + 50k ledger conservation). | K7 ratchets, Dead-Man's Switch chaos, `depth 0..=4` + freeze matrix, 50k `residual == 0 mBP`, 0 `founder` strings in `bin/monarr`. |
| **Phase 2** | `monarr-bt/src/{swarm_noise.rs, utp_punch.rs, transport.rs, policy.rs}`, `crates/monarr-swarm/src/{db.rs, backend.rs}`, 4 BTN/PTP walls in `monarr-clients` + runtime bootstrap/shutdown. | Unauth `0 B`, `SEED_ONLY` enforcement, BTN/PTP fail-closed, `SIGKILL` integrity (`0` `*-shm`). |
| **Phase 3** | `crates/monarr-swarm/src/{quorum.rs, pos.rs, catalog.rs, mirror.rs}`, `IndexerKind::MonarrSwarm`, `/torznab/swarm/api`, `monarr swarm-mirror`. | 100k FTS5 p99 `< 5ms`, `< 256 MiB` RSS, 10s HDD PoS, 700ms cheater fail, Mystery-Shopper catch, 48h CAPMail blackhole liveness. |
| **Phase 4** | `MakeTorrentOptions::swarm_preset`, `PostProcessStage::SwarmIngest`, `crates/monarr-swarm/src/{ingest.rs, requests.rs, flagging.rs}`. | BTN ingest blocked, CoW `0` library bytes mutated, 5 same-subtree flags ignored, self-flag EV `-50 BP`, `ReleaseTombstone` HnR clear. |
| **Phase 5** | MuddleMail CAPMail server isolated billing tables & `/api/v1/billing/*`, 3-tier `notifiarr.rs` + `redacted_payload_mode`, REST/MCP/CLI surfaces, `monarr-ui` `has_transfer_client` (5 sites) + lazy `monarr-swarm` WASM (`<= 128 KiB` gz), `xtask bundle` + no-founder leak scan. | Bundle budgets, Playwright Desktop/Mobile/swarm-only/CSP/A11y, `notifiarr::swarm_tests`, billing forensic scan. |
| **Phase 6** | 5-Supernode + 20-Member + 1-Mirror + Loopback-MuddleMail Docker compose chaos lab, 24h soak (`256 MiB` cap), BTN/PTP PCAP sentinel, NAS musl smoke. | 0 errors/panics/leaks/BTN packets; full release gate green. |

---

## 9. Proposed Lean Tier-0B Constitution Extension (`propose_only`)

1. **Stealth Founder & Governance Red Lines:** `bin/monarr`, `monarr-web`, and `monarr-ui` contain `0` Founder keys, `is_founder` flags, exemptions, or sequential seat indices; genesis `m >= 4`; pure-`ring` `SwarmEpochPSK_e` (`0` `-rc` OpenMLS, binary parity); 90d Dead-Man's Switch with local clock + `Q_succ` + 14d single-packet veto + permanent `revoked_root_pks` tombstone.
2. **Isolation, Custody & Privacy Airgaps:** 4 hard BTN/PTP walls; auto-ingest default OFF + immutable BTN/PTP/exclusive/`no-swarm` block; `cap1.`/`scap1.`/`svch1.` plane separation; `deployment_mode="local"` `404` preservation; zero-passkey/zero-watermark `.torrent`; billing DB / `swarm.db` airgap; `redacted_payload_mode = true` default + webhook sanitization.
3. **Accountability, Anti-Death-Spiral & Conservation Invariants:** 2-Phase PoS + `SwapReceipt` + Mystery-Shopper; `SEED_ONLY` preserved on `S=3`, `RESTRICTED_ACCESS`, `72h` partition, `14d` lapsed billing, `30d` post-sunset grace; `SubtreeFreezeOrder` invites-only; `SUM(delta_mbp) == 0`; `1–2` non-leak moles or `1` rogue branch cannot collapse healthy parent/Supernode; `activation_proof_claimed` 1x cap; `HonestDefect` Patrol uploader-fee-funded (`<= 0` collusion EV); `0` direct BP-to-strike buyouts.
4. **HFE, Bundle & Ship Gates:** 7-landmark IA, `startup <= 1 MiB` gz, lazy `monarr_swarm.{js,wasm} <= 128 KiB` gz, private swarm excluded from GeoIP Globe, `has_transfer_client` swarm-only parity, tri-clock freshness, dry-run 2-phase confirms, full gate suite green before release.
