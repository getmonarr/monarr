# Monarr Native BitTorrent Engine (`monarr-bt`) — Tracker Whitelist Audit Specification

**Client Identity**
- **Client Name / `User-Agent`:** `Monarr/0.1.0` (matches compiled crate version; strictly validated at startup against `^Monarr/\d+\.\d+\.\d+$` in `validate_honest_user_agent()`)
- **Peer-ID Prefix (Azureus-style):** `-MN0100-` followed by 12 cryptographically random alphanumeric bytes (`[0-9A-Za-z]`) generated once per engine instance (`crates/monarr-bt/src/policy.rs`)
- **Strict Identity Allowlist:** `generate_honest_peer_id()` strictly enforces `-MN[0-9]{4}-` (`MonarrError::Policy` on any mismatch or third-party prefix). Monarr **never** spoofs another client's Peer-ID or `User-Agent`.
- **Strict-Whitelist Interlock:** `check_strict_whitelist_interlock()` fail-closed blocks unapproved `native_bt` announces to `broadcasthe.net`, `landof.tv`, and `passthepopcorn.me` unless explicitly authorized in `bt_native.approved_private_trackers` (empty by default).
- **Versioning Policy:** Every future protocol or engine release increments the 4-digit version segment in `-MNxxyy-` and the HTTP `User-Agent` header monotonically.

---

## 1. Gazelle / Ocelot Announce Compliance (`crates/monarr-bt/src/tracker.rs`)

`TrackerSession` enforces strict per-session state invariants designed for private trackers (including PassThePopcorn / Gazelle-Ocelot and BroadcastTheNet):

1. **RFC-3986 Unreserved Query Encoding:** `info_hash` and `peer_id` are percent-encoded with `RFC3986_UNRESERVED` (`A-Z a-z 0-9 - . _ ~` preserved unencoded), ensuring `-MN0100-...` transmits literally in the announce query string.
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

## 3. Protocol, Data Integrity & Memory Safety

- **Memory Safety:** Workspace-wide `#![forbid(unsafe_code)]` (`Cargo.toml`); zero C/C++ FFI or raw pointers.
- **Supported BEPs:** BEP-3 (HTTP compact + Peer Wire), BEP-6 (Fast Extension: `HaveAll`, `HaveNone`, `SuggestPiece`, `RejectRequest`, `AllowedFast`), BEP-12 (Multitracker Metadata), BEP-15 (UDP Trackers), BEP-23 (Compact Peer Lists), BEP-27 (Private Torrents).
- **Piece Integrity:** Every received piece is SHA-1 verified against `info.pieces` **before** touching disk (`DiskIoEngine::write_verified_piece`). Peers contributing to 3 failed SHA-1 pieces are automatically banned (`SwarmCoordinator::record_corrupt_strike`).
- **Bounded 256 MiB NAS Footprint:** Bounded 16 MiB block read cache, max 8 concurrent in-flight pieces in `PiecePicker`, streaming 64 KiB buffer verification, and per-torrent compact fastresume (`{resume_dir}/state/{info_hash}.json`).

---

## 4. Reproducing the Conformance Suite

```bash
cargo test -p monarr-bt
cargo clippy -p monarr-bt --all-targets -- -D warnings
```

`crates/monarr-bt/tests/swarm_conformance.rs` runs an end-to-end loopback multi-file private swarm (`Seeder -> Mock Gazelle Tracker -> Leecher`), verifying byte-exact disk output, RFC-3986 peer-id encoding, persistent `key`, single `completed` fire, `min interval` enforcement, `numwant=0` on `stopped`, corrupt-block rejection, and compact fastresume reload.
