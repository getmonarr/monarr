# Monarr Native BitTorrent Engine (`monarr-bt`) — Tracker Whitelist Audit Specification

**Client Identity (`monarr-bt v0.2.0` GA)**
- **Client Name / `User-Agent`:** `Monarr/0.2.0` (derived at compile time from `crates/monarr-bt` `CARGO_PKG_VERSION`; strictly validated at startup against `^Monarr/\d+\.\d+\.\d+$` in `validate_honest_user_agent()`)
- **Peer-ID Prefix (Azureus-style):** `-MN0200-` (`-MN<M><m><pp>-`) followed by 12 cryptographically random alphanumeric bytes (`[0-9A-Za-z]`) generated once per engine instance (`crates/monarr-bt/src/policy.rs`)
- **Strict Identity Allowlist:** `generate_honest_peer_id()` strictly enforces the compile-time `-MN[0-9]{4}-` prefix matching the binary's version (`MonarrError::Policy` on any mismatch or third-party prefix). Monarr **never** spoofs another client's Peer-ID or `User-Agent`.
- **Strict-Whitelist Interlock:** `check_strict_whitelist_interlock()` fail-closed blocks unapproved `native_bt` announces to `broadcasthe.net`, `landof.tv`, and `passthepopcorn.me` unless explicitly authorized in `approved_private_trackers` (`use_default_strict_whitelist = true`, `approved_private_trackers = []` by default).
- **Versioning Policy:** Every future protocol or engine release increments the 4-digit version segment in `-MNxxyy-` and the HTTP `User-Agent` header monotonically.

> For the full private-tracker staff compliance dossier and release roadmap, see [`docs/monarr-bt/TRACKER_COMPLIANCE.md`](./monarr-bt/TRACKER_COMPLIANCE.md).

---

## 1. Gazelle / Ocelot Announce Compliance (`crates/monarr-bt/src/tracker.rs`)

`TrackerSession` enforces strict per-session state invariants designed for private trackers (including PassThePopcorn / Gazelle-Ocelot and BroadcastTheNet):

1. **RFC-3986 Unreserved Query Encoding:** `info_hash` and `peer_id` are percent-encoded with `RFC3986_UNRESERVED` (`A-Z a-z 0-9 - . _ ~` preserved unencoded), ensuring `-MN0200-...` transmits literally in the announce query string.
2. **Persistent Session `key` & `compact=1`:** Generates a constant 8-hex-character `key` per torrent session, always sends `compact=1&no_peer_id=1`, and preserves the exact same `key` across `started` -> periodic -> `completed` -> `stopped`.
3. **Strict Monotonic Post-Verification Session Accounting:**
   - `session_downloaded` is incremented **only after** full piece SHA-1 verification and `DiskIoEngine::write_verified_piece` succeed (corrupt pieces and duplicate blocks add zero bytes).
   - `session_uploaded` is incremented **only after** `writer.flush().await` succeeds for outgoing wire pieces.
   - `left` equals `total_size - verified_downloaded_bytes`.
4. **Pure Pre-Flight Planning & Single `event=completed` Guarantee:**
   - `TrackerSession::plan_announce` is strictly read-only; `session_started` and `completed_sent` only commit inside `commit_announce_success` after HTTP/UDP tracker acknowledgement, with exponential backoff retries (`30s / 60s / 120s / 300s`) on failure via `commit_announce_failure`.
   - Pre-existing/imported/rechecked torrents starting at `100%` (`pre_verified = true`) initialize `TrackerSession::completed_sent = true` and **never** emit `event=completed`.
   - Active downloads emit `event=completed` **at most once** when transitioning from `< 100%` to `100%` verified on disk (and only if `session_started == true`).
5. **Interval & `min interval` Enforcement:** Periodic and manual re-announces strictly honor tracker-returned `interval` and `min interval` bounds (`TrackerSession::plan_announce`).
6. **Clean `event=stopped` Shutdown & Redaction:** Pause, remove, and daemon shutdown (`NativeBtEngine::flush_stopped_announces`) stop the swarm, send `event=stopped` with `numwant=0` bounded by `shutdown_announce_timeout_secs`, and flush compact fastresume state. `inspect_transfer()` redacts tracker URLs via `monarr_core::redact_url_secrets()`.

---

## 2. BEP-27 Private Torrent Isolation & Duplicate Guard (`crates/monarr-bt/src/policy.rs`, `swarm.rs`, `wire.rs`)

When `info.private == 1` (`SwarmPolicy::derive` unconditionally ignores deprecated `allow_private_override`):
- **DHT, PEX, and LSD are hard-disabled** (`dht_enabled = false`, `pex_enabled = false`, `lsd_enabled = false`).
- **No cross-torrent fallback trackers** (`allow_fallback_trackers = false`); announces only contact trackers listed inside the `.torrent`'s own `announce` / `announce-list` (BEP-12 tier order).
- **Wire handshake isolation:** `Handshake::new_with_caps(..., enable_extensions = !is_private, enable_fast = true)` keeps the BEP-10 bit (`reserved[5] & 0x10`) cleared on private swarms and drops/ignores any incoming BEP-10 `Extended` frames (`bep10_private_drops`).
- **Duplicate Info-Hash Rejection & File Permissions:** Duplicate active `info_hash` additions fail with `MonarrError::Policy` (`infohash_collision_blocks`); resume `.torrent`, `.json`, and `telemetry.jsonl` files enforce `0o600` (`0o700` dirs) on Unix (`crates/monarr-bt/src/resume.rs`, `telemetry.rs`).

---

## 3. Live Telemetry & Compliance Audit (`crates/monarr-bt/src/telemetry.rs`)

- **REST Endpoint:** `GET /api/v1/transfers/bt-telemetry`
- **MCP Tool:** `monarr_bt_telemetry`
- **Rotating JSONL Stream:** `{resume_dir}/telemetry.jsonl` (10 MiB rotation to `telemetry.jsonl.1`, `0o600` permissions) written every `bt_native.telemetry_interval_secs` (default `60s`).
- **Runtime `BtComplianceAuditReport` Invariants:** Continuously verifies `honest_immutable_identity`, `strict_whitelist_interlock_active`, `zero_bep27_leaks`, `downloaded_matches_verified_only`, `completed_fired_at_most_once`, `min_interval_respected`, `persistent_session_key_verified`, and `file_permissions_0600`.

---

## 4. Protocol, Data Integrity & Memory Safety

- **Memory Safety:** Workspace-wide `#![forbid(unsafe_code)]` (`Cargo.toml`, `panic = "abort"` in release); zero C/C++ FFI or raw pointers.
- **Supported BEPs:** BEP-3 (HTTP compact + Peer Wire + `trackerid`), BEP-6 (Fast Extension: `HaveAll`, `HaveNone`, `SuggestPiece`, `RejectRequest`, `AllowedFast`), BEP-7 (IPv6 dual-stack hint, proxy-suppressed), BEP-12 (Multitracker Metadata), BEP-15 (UDP Trackers & Scrape), BEP-23 (Compact Peer Lists), BEP-27 (Private Torrents), BEP-29 (uTP), BEP-31 (`retry in`), BEP-47 (virtual zero padding `attr=p`), BEP-48 (HTTP/UDP `/scrape`), BEP-52 (Hybrid v1/v2 metainfo parsing; pure-v2 without `piece_layers` fails loudly), and MSE/PE encryption.
- **Piece Integrity & Bitfield Efficiency:** Every received piece is SHA-1 verified against `info.pieces` **before** touching disk (`DiskIoEngine::write_verified_piece`). Peers contributing to 3 failed SHA-1 pieces are automatically banned (`SwarmCoordinator::record_corrupt_strike`). Sparse peer bitfield scans use `Bitfield::byte_at` to skip empty bytes in O(1) chunks.
- **Adaptive Low-Footprint Memory Guard:** Bounded block read cache, container cgroup/host memory pressure scaling (`classify_memory_pressure`), `mimalloc` on Linux musl, streaming 64 KiB buffer verification, and per-torrent crash-atomic compact fastresume (`{resume_dir}/state/{info_hash}.json`).

---

### 4.1 Extended Announce & Storage Compliance

- **`corrupt=` (hash failures only):** bytes of pieces that failed SHA-1 / SHA-256 Merkle verification are reported as `&corrupt=`. Local disk errors (`ENOSPC`, `EACCES`) are counted separately (`total_disk_write_errors`) and never inflate `corrupt` or strike peers (`storage_io::is_hash_mismatch_error`).
- **`trackerid` echo (BEP-3):** a `tracker id` returned by the tracker is retained for the session and echoed on every later announce, including responses that omit it.
- **`supportcrypto` / `requirecrypto`:** derived from `bt_native.encryption_mode` (`disabled` sends neither; `require` sends both).
- **BEP-31 failure handling:** `retry in` (minutes) schedules the next attempt; `retry in: never`, `410 Gone`, and unambiguous identity failures (invalid passkey, client not whitelisted, banned client, disabled account) mark that tracker dead with **no further automatic announces** until an operator reannounce. Bare `401/403/404` (CDN/WAF, maintenance) keep exponential backoff so seeding torrents never go silent on a healthy tracker.
- **Upload registration grace:** "unregistered torrent" / "torrent not found" on a torrent no tracker has ever acknowledged is retried at `5/10/20/40/60s` for at most `REGISTRATION_GRACE_SECS` (10 min) before becoming permanent; once any announce has succeeded the same reason makes the session dormant instead (below).
- **Outage-safe "unregistered" handling:** a tracker that is down reports every torrent as unregistered, so an acknowledged session is never silenced on that answer alone. It goes **dormant**: the session, `key`, and unreported `uploaded`/`downloaded` are kept, no failover or peer drop occurs, and it retries at `max(interval, 30 min, min interval)` with up to 10% jitter (`announces_dormant`). When at least three torrents and at least half of a tracker host's torrents fail this way at once, status reads `tracker outage suspected` and a `tracker_outage_suspected` security event is recorded. A dormant torrent becomes permanently stopped only after three consecutive dormant failures spanning two hours **while other torrents on the same host have announced successfully at or after `dormant_since`**. `monarr-guardian`, `Cleanuperr`, and auto-tagging recognize `dormant (` statuses as `PendingReannounce` (outage safeguard) and never prune, remove, or mis-tag them as unregistered.
- **BEP-27 single-tracker rule:** a private torrent announces to exactly one tracker at a time. URLs that differ only in scheme or port on the same named host (same path and query) are **aliases of one tracker** (`tracker_identity`): falling back between them repeats the same announce with the same `key`, counters and `trackerid`, with no `stopped` and no peer drop. A move to a *different* tracker happens only after every alias of the active tracker has failed in `SWITCH_MIN_FAILED_ROUNDS` (2) consecutive announce rounds, or the tracker has permanently refused us. On that switch Monarr sends `stopped` with the unacknowledged totals to the old tracker, disconnects every peer, clears all peer candidates, and opens the new tracker with `event=started` and zeroed counters (`bep27_tracker_switches`). If the old tracker cannot take the `stopped`, it is parked (deduplicated per identity, bounded at 8) and retried once per later successful announce, at most 5 times, or until permanently rejected (`410`/`retry in: never`) or flushed on shutdown (`parked_stops_delivered` / `parked_stops_abandoned`); any parked `stopped` for a tracker is always flushed strictly *before* sending `event=started` to that tracker and never after. Unreported bytes are never silently discarded.
- **`completed` across a switch:** `event=completed` is sent only to a tracker that acknowledged this client while it still had data left to download, exactly once, after that tracker's `started` and no sooner than its `min interval`. A tracker that never saw the download is not told it finished.
- **BEP-7 dual-stack hint:** optional `&ipv6=` / `&ipv4=` carries only a globally routable address of the family the listener actually accepts; suppressed whenever a proxy is configured (`bt_native.announce_dual_stack_ip`).
- **BEP-47 padding files:** `attr=p` files are virtual zeros: never created on disk or in the partfile, and zero-filled on read/verify. A hash-valid piece whose padding is not zero-filled marks the **torrent** as malformed: it is stopped in `Error` with a clean `stopped`, **no** bytes are reported as `corrupt` and **no** peer is struck or banned (`malformed_torrent_stops`). One padding-bearing piece is requested first so such a torrent fails within the first pieces.
- **Local storage faults:** a write failure never counts as `downloaded` or `corrupt`. Out of space, permission/read-only and missing-save-location errors stop the torrent immediately; other I/O errors stop it after 3 consecutive failures, so a failing disk cannot re-download pieces from the swarm indefinitely (`disk_fault_stops`). Cached block data and open file handles are evicted on fault and before recovery so remounted paths open fresh FDs. The torrent sends `stopped`, then an epoch-owned, shutdown-cancelled recovery probe (60 s doubling to 10 min, slower again if the fault recurs) verifies the existing non-symlink `save_root` accepts a unique `O_CREAT | O_EXCL` probe file and has room for the reserve plus two pieces, then atomically advances the lifecycle epoch, respects remaining `min interval`, persists resume state, and resumes with `started` automatically (`disk_fault_recoveries`). An operator pause, resume or removal cancels/clears probe ownership so it always wins cleanly.
- **Compile-time quarantine:** the default build compiles out `bt-public-discovery` (`default = []`, `PUBLIC_DISCOVERY_COMPILED == false`), contains zero DHT/PEX/LSD/`ut_metadata`/WebSeed code paths, keeps all public toggles `false`, and never sets the BEP-10 handshake bit on private swarms. Opt-in `bt-public-bench` (`monarr-bt/bt-public-discovery`) refuses every `private=1`, strict-whitelist, or passkey-bearing torrent before any packet or socket call is sent.
- **Remote-only control plane isolation:** `[capmail]` (`crates/monarr-capmail`) is a control-plane capability/HITL layer strictly forbidden on `deployment_mode = "local"` installs and never participates in BitTorrent peer/tracker wire exchanges.

---

## 5. Reproducing the Conformance, Release-Gate & Interop Suites

```bash
cargo test --locked -p monarr-bt
cargo test --locked -p monarr-bt --test private_tracker_release_gate
cargo test --locked -p monarr-bt --test swarm_conformance
cargo clippy --locked -p monarr-bt -p monarr-qbit-compat -p monarr-bt-cli --all-targets -- -D warnings
./scripts/bt_interop_lab/run_interop.sh
```

`crates/monarr-bt/tests/swarm_conformance.rs` runs an end-to-end loopback multi-file private swarm (`Seeder -> Mock Gazelle Tracker -> Leecher`), verifying byte-exact disk output, RFC-3986 peer-id encoding (`-MN0200-`), persistent `key`, single `completed` fire, `min interval` enforcement, `numwant=0` on `stopped`, corrupt-block rejection, and compact fastresume reload. `scripts/bt_interop_lab/run_interop.sh` validates live Docker round-trips against `qBittorrent` and `Transmission` with PCAP verification.
