# `monarr-bt` Private-Tracker Staff Whitelisting & Compliance Dossier

**Engine:** `monarr-bt` `v0.2.0` GA (Pure Rust, `#![forbid(unsafe_code)]`, `panic = "abort"`)
**Target Trackers:** Gazelle / Ocelot, UNIT3D, and strict BEP-27 private BitTorrent trackers
**Compile-Time Posture:** `bt-public-discovery` disabled (`default = []`, `PUBLIC_DISCOVERY_COMPILED == false`); all public toggles default `false`

---

## 1. Client Identity & Wire Fingerprinting

| Attribute | Value / Format | Enforcement Location |
|---|---|---|
| **Compile-Time Derivation** | Derived directly from `CARGO_PKG_VERSION` (`M.m.p` with `M <= 9`, `m <= 9`, `p <= 99`; prerelease/build suffixes rejected) | `crates/monarr-bt/src/policy.rs` (`ENGINE_WIRE_UA`, `compiled_wire_identity`, `derive_wire_identity_for_version`) |
| **Peer-ID Prefix** | `-MN<M><m><pp>-` (current `0.2.0` GA -> `-MN0200-`; `0.1.0` -> `-MN0100-`; `1.0.0` -> `-MN1000-`) | `crates/monarr-bt/src/policy.rs` (`compiled_peer_id_prefix`, `generate_honest_peer_id`) |
| **Peer-ID Suffix** | 12 cryptographically random `[0-9A-Za-z]` bytes generated once per engine startup | `crates/monarr-bt/src/policy.rs` |
| **HTTP `User-Agent`** | `Monarr/<M>.<m>.<p>` (current `0.2.0` GA -> `Monarr/0.2.0`; strictly matches `^Monarr/\d+\.\d+\.\d+$`) | `crates/monarr-bt/src/policy.rs` (`compiled_wire_user_agent`, `validate_honest_user_agent`) |
| **Query Encoding** | RFC-3986 unreserved (`A-Z a-z 0-9 - . _ ~`) preserved unencoded (`peer_id=-MN0200-...`) | `crates/monarr-bt/src/tracker.rs` (`RFC3986_UNRESERVED`) |
| **Immutability & Anti-Spoofing** | **Compile-time locked.** Third-party prefixes (`-qB...`, `-TR...`, `-UT...`) and non-`Monarr/` user agents fail closed at startup (`MonarrError::Policy`). Legacy Monarr identity keys left in an upgraded `monarr-bt.toml` are logged and overridden to the running binary's compiled identity (`NativeBtEngine::wire_user_agent()`, `wire_peer_id_prefix()`). | `crates/monarr-bt/src/lib.rs` (`NativeBtEngine::new_with_admission_and_budget`) |
| **Versioning Policy** | Every release tag (`monarr-bt-vM.m.p`) permanently freezes a unique `(Monarr/M.m.p, -MN<M><m><pp>-)` pair; pre-releases and GA never share a wire ID. | `.github/workflows/monarr-bt-release.yml`, `docs/WHITELIST_AUDIT.md` |

---

## 2. BEP Compliance Matrix

### Supported & Enforced Specifications

| BEP / Spec | Scope | Implementation & Private-Tracker Guarantees |
|---|---|---|
| **BEP-3** | HTTP Tracker & Peer Wire | Compact tracker query/response, `tracker id` (`&trackerid=`) echo, piece SHA-1 verification before disk write (`DiskIoEngine::write_verified_piece`). |
| **BEP-6** | Fast Extension | `HaveAll`, `HaveNone`, `SuggestPiece`, `RejectRequest`, `AllowedFast` (`reserved[7] & 0x04`). |
| **BEP-7** | IPv6 Dual-Stack Hints | Optional `&ipv6=` / `&ipv4=` global-unicast hint (`announce_dual_stack_ip`); automatically suppressed whenever `proxy_url` is configured. |
| **BEP-12** | Multitracker Metadata | Tier-order preservation with per-tier shuffle (`shuffle_bep12_tiers`), governed by BEP-27 single-tracker isolation below. |
| **BEP-15** | UDP Trackers & Scrape | Connect (`action=0`) -> Announce (`action=1`) / Scrape (`action=2`), 60s `connection_id` cache; fail-closed blocked when `proxy_url` is active. |
| **BEP-23** | Compact Peer Lists | Always transmits `compact=1&no_peer_id=1`; parses 6-byte IPv4 `peers` and 18-byte IPv6 `peers6`. |
| **BEP-27** | Private Torrents | Unconditionally enforced when `info.private == 1` (ignores deprecated `allow_private_override`). Disables DHT/PEX/LSD/BEP-10/WebSeeds/fallback trackers. |
| **BEP-31** | Failure Retry Extensions | Honors `retry in` delays and `retry in: never`; classifies `410 Gone` and fatal identity/passkey errors as permanent without breaking outage safety. |
| **BEP-47** | Padding Files (`attr=p`) | Virtual zero bytes never created on disk; malformed padding hash aborts torrent cleanly without inflating `corrupt=` or banning honest peers. |
| **BEP-48** | Tracker Scrape | Derives `/scrape*` from `/announce*` over HTTP(S) and UDP under the same `net_guard` SSRF, proxy, and passkey-redaction guards. |
| **BEP-52** | BitTorrent v2 Metainfo | Hybrid v1/v2 parsing; pure-v2 torrents lacking embedded `piece_layers` fail loudly with `MonarrError::Policy` rather than wedging (v2 wire `HashRequest` disabled). |
| **MSE/PE** | Protocol Encryption | Configurable `prefer` / `require` / `allow` / `disabled`; sends `supportcrypto=1` (`&requirecrypto=1` when `require`). |

### Quarantined / Excluded Specifications (Compile-Time & Runtime)

| BEP / Spec | Status in Default Release Build | Enforcement Mechanism |
|---|---|---|
| **BEP-5 (DHT)** | **Compiled Out** (`PUBLIC_DISCOVERY_COMPILED == false`) | Gated behind opt-in Cargo feature `bt-public-discovery` (`crates/monarr-bt/Cargo.toml`). |
| **BEP-9 (`ut_metadata` / Magnets)** | **Compiled Out** (`PUBLIC_DISCOVERY_COMPILED == false`) | `NativeBtEngine::add_transfer` rejects magnet URIs with `MonarrError::Policy`. |
| **BEP-10 (Extension Protocol)** | **Disabled on Private Swarms** | `Handshake::new(..., false)` clears `reserved[5] & 0x10`; inbound `Extended` frames on private swarms are dropped and counted (`bep10_private_drops`). |
| **BEP-11 (PEX)** | **Compiled Out** (`PUBLIC_DISCOVERY_COMPILED == false`) | `SwarmPolicy::pex_enabled == false`; module absent when `bt-public-discovery` is off. |
| **BEP-14 (LSD)** | **Compiled Out** (`PUBLIC_DISCOVERY_COMPILED == false`) | Zero multicast UDP `239.192.152.143:6771` / `BT-SEARCH` code paths in default build. |
| **BEP-19 (HTTP WebSeeds)** | **Compiled Out** (`PUBLIC_DISCOVERY_COMPILED == false`) | `SwarmPolicy::webseed_enabled == false`. |

In benchmark-only builds compiled with `--features bt-public-discovery`, `check_public_discovery_quarantine()` (`crates/monarr-bt/src/policy.rs`, `tracker.rs`) refuses every `private=1`, strict-whitelist, or passkey-bearing torrent before any socket or announce runs.

---

## 3. Announce State Machine & Accounting Invariants

Implemented in `crates/monarr-bt/src/tracker.rs` (`TrackerSession`) and `crates/monarr-bt/src/swarm.rs`:

1. **Read-Only Pre-Flight Planning (`TrackerSession::plan_announce`):**
   - Never mutates `session_started`, `completed_sent`, or byte counters before tracker acknowledgement.
   - `commit_announce_success` advances state only after HTTP `2xx` bencoded success or UDP reply.
   - `commit_announce_failure_with_directive` preserves unreported counters and schedules exponential backoff (`30s -> 60s -> 120s -> 300s`) or honors `Retry-After` (`429`/`503`) / BEP-31 `retry in`.
2. **Lifecycle Events & Single `completed` Guarantee:**
   - First announce for any active download is `event=started` with `left == total_size` (or remaining unverified bytes on resume).
   - `session_downloaded` increments **only after** full piece SHA-1 verification and `DiskIoEngine::write_verified_piece` succeed. Corrupt pieces increment `&corrupt=`, never `downloaded`.
   - `session_uploaded` increments **only after** `writer.flush().await` succeeds on outgoing piece frames.
   - Partial-file selections (`initial_file_priorities` skipping files via `TransferFilePriority::DoNotDownload`) leave `left > 0`; `on_download_completed` and `announce_event` strictly suppress `event=completed` whenever `left > 0`.
   - Pre-verified seeds (`100%` at add/import time) initialize `completed_sent = true` and **never** emit `event=completed`.
   - Full downloads emit `event=completed` **at most once** with `left == 0` after `fsync_on_complete` (`file.sync_data()`).
3. **Session Key & Interval Compliance:**
   - Generates one constant 8-hex-character `key` (`generate_session_key()`) per torrent session and preserves it across `started -> periodic -> completed -> stopped`.
   - Periodic and operator `reannounce_transfer` calls obey tracker `interval` and `min interval` (`announces_suppressed_min_interval`).
4. **BEP-27 Single-Tracker Isolation & Parked `stopped` Delivery:**
   - URLs sharing `(host, path, query)` across `http`/`https` or port aliases share one `tracker_identity()` without triggering a tracker switch.
   - Switching to a different private tracker happens only after `SWITCH_MIN_FAILED_ROUNDS` (`2`) consecutive failed rounds across all aliases (or permanent rejection). Before contacting the new tracker, Monarr sends `event=stopped` (carrying unacknowledged counters) to the old tracker, disconnects all peers, clears peer candidates, and resets session counters for the new tracker's `started`.
   - Unreachable `stopped` announces are queued in `parked_stops` (`PARKED_STOPS_MAX = 8`, max `PARKED_STOP_MAX_ATTEMPTS = 5`) and flushed strictly **before** any subsequent `started` to that tracker.
5. **Outage-Safe Unregistered Handling:**
   - Never-acknowledged uploads retry `"unregistered torrent"` / `"torrent not found"` on a `5/10/20/40/60s` curve up to `REGISTRATION_GRACE_SECS` (`600s`).
   - Previously acknowledged sessions seeing `"unregistered"` enter `dormant` (preserving session `key` and unreported counters, retrying at `max(interval, 1800s, min_interval)` + jitter) and promote to permanent stop only after `>= 3` dormant failures over `>= 2h` while sibling torrents on the same tracker host remain healthy (`TrackerHostHealth`).
6. **Bounded Graceful Shutdown (`flush_stopped_announces`):**
   - `NativeBtEngine::flush_stopped_announces` (`crates/monarr-bt/src/lib.rs`) executes `event=stopped` with `numwant=0` across all active torrents (plus any `parked_stops`, including on paused torrents) in parallel (concurrency `64`) under an `8s` global shutdown budget (`4s` per-entry cap), followed by parallel dirty-only `0600` resume persistence and an O(1)-lock-cost `BtEngineSummaryTelemetry` write via `append_summary_telemetry_jsonl()` (keeping graceful shutdown `< 5s` even at 5,000+ seeds).

---

## 4. Storage, Hardlink CoW Safety & Crash Atomicity

- **Hardlink Copy-on-Write (`crates/monarr-bt/src/storage_io.rs`):** Before opening any file for writing, `FileHandlePool::get_or_open_with_canon` checks `path_is_hardlinked` (`nlink > 1`) and `file_is_hardlinked`. When `nlink > 1`, `break_hardlink_cow()` clones the file to a unique `.monarr-cow-*` temp file (`reflink_copy::reflink` or `O_NOFOLLOW` copy + `sync_data()`), atomically `rename()`s it over the torrent path, and `fsync`s the parent directory. Sibling cross-seed / media library inodes and bytes remain completely untouched.
- **Symlink Escape Guard & `O_NOFOLLOW`:** `ensure_no_symlink_escape()` validates every open, read, write, preallocation, and `sync_data` path against `save_root`, and every file open uses `O_NOFOLLOW`.
- **Crash-Atomic `0600`/`0700` Persistence (`crates/monarr-bt/src/resume.rs`):** State JSON (`state/{hash}.json`, schema version `1`) and `.torrent` files (`torrents/{hash}.torrent`) are written via unique temp files (`O_CREAT | O_EXCL | O_NOFOLLOW` mode `0o600`), `sync_data()`, atomic `rename()`, and parent-dir `fsync()`.
- **Corrupt Resume Quarantine:** `load_all_states_detailed()` quarantines any truncated or invalid `.json` / `.torrent` file to `*.corrupt` instead of failing engine boot for healthy torrents.

---

## 5. Threat Model & Policy Controls

| Threat / Risk | Mitigation |
|---|---|
| **Accidental connection to strict-whitelist trackers** (`broadcasthe.net`, `landof.tv`, `passthepopcorn.me`) | Blocked fail-closed by `check_tracker_policy` / `check_strict_whitelist_interlock` (`use_default_strict_whitelist = true` by default in both full Monarr and standalone `monarr-bt`) unless explicitly listed in `approved_private_trackers` after staff whitelisting. |
| **Accidental public torrent admission** | Standalone `monarr-bt` defaults `[daemon].require_private_torrents = true` (`check_private_only_admission`), rejecting magnets and `private=0` `.torrent` payloads with `MonarrError::Policy` across CLI, MCP, and optional `[qbit]` `/api/v2/torrents/add`. |
| **Optional qBittorrent `/api/v2/*` API exposure** | Disabled by default (`[qbit].enabled = false`). When enabled for `*arr` / `cross-seed`, enforces fail-closed non-anonymous authentication, login throttling, `Origin`/`Referer` CSRF checks, SSRF + `check_tracker_url_policy` on URL adds (including 3xx redirects), `download_roots` containment, `setPreferences` refusal of `dht`/`pex`/`lsd = true`, and `DeletePolicy::SafeHardlink` on `deleteFiles=true`. |
| **Optional Remote-Only CAPMail v0.1 (`[capmail]`)** | Control-plane-only capability auth (`cap1.`) and HITL approval (`crates/monarr-capmail`), hard-disabled on `deployment_mode = "local"` (`404` routes, zero `.capmail.key`). Never touches BitTorrent wire handshakes, peers, or tracker announces. |
| **Passkey / secret leakage in logs, errors, telemetry, or MCP** | `redact_url_secrets()` (`crates/monarr-core/src/secret.rs`) and `redact_error_urls()` (`crates/monarr-bt/src/tracker.rs`) strip `?passkey=`, `?authkey=`, `?torrent_pass=`, `?pid=`, `?key=`, userinfo, and long hex/token path segments across HTTP/HTTPS/UDP/magnet URLs before logging, telemetry, or MCP responses. |
| **SSRF / LAN port scanning via tracker or peer lists** | `net_guard` (`ssrf_mitigation = true`) blocks loopback, RFC1918, link-local, CGNAT, NAT64, 6to4, Teredo, unspecified, multicast, `.localhost`/`.local`, and ports `< 1024`. |
| **VPN drop / IP leak** | `bind_interface` binds all TCP/UDP/tracker sockets (`SO_BINDTODEVICE`/`IP_BOUND_IF`) fail-closed and disables UPnP/NAT-PMP; `proxy_url` routes all TCP HTTP(S) announces and peer dials through SOCKS5/SOCKS5h while blocking UDP trackers, uTP, port mapping, and dual-stack hints. |
| **Untrusted external metadata injection via MCP** | `[mcp].fence_untrusted_data = true` sanitizes torrent names, tracker messages, and bidi control characters (`\u{202E}`) before returning MCP tool/resource payloads; destructive operations enforce two-phase `confirm_token`. |

---

## 6. Reproducible Verification

### Rust Unit, Conformance & Release-Gate Suites
```bash
# Full monarr-bt unit + integration suites (default private-only features)
cargo test -p monarr-bt

# Formal 4-gate private-tracker release gate
cargo test -p monarr-bt --test private_tracker_release_gate

# End-to-end swarm conformance suite
cargo test -p monarr-bt --test swarm_conformance

# Zero-warning Clippy gate across all targets
cargo clippy -p monarr-bt --all-targets -- -D warnings
```

### Live Docker Interop Lab (`monarr-bt` <-> `qBittorrent` <-> `Transmission` + PCAP Audit)
```bash
./scripts/bt_interop_lab/run_interop.sh
```
This spins up `tracker_oracle.py` (enforcing `private=1` and Gazelle/UNIT3D announce invariants), `monarr-bt`, `qbittorrent`, `transmission`, and a `tcpdump` sidecar on an isolated `internal: true` Docker bridge network, completes a multi-file private torrent round-trip, verifies byte-exact SHA-256 parity across all three clients, verifies clean `stopped` (`numwant=0`) on shutdown, and asserts `0` DHT/PEX/LSD/BEP-10 packets in the captured PCAP.

---

## 7. Tiered Release & Whitelisting Roadmap

Every `monarr-bt-vM.m.p` release tag maps 1:1 to a frozen compile-time wire identity (`Monarr/M.m.p` / `-MN<M><m><pp>-`) so tracker staff can audit, whitelist, or isolate any specific release without version collisions.

| Tier | Release Series | Wire Identity | Target Trackers & Gate Criteria |
|---|---|---|---|
| **Tier 1 (Completed Pre-release)** | `0.1.x` (`monarr-bt-v0.1.0`) | `Monarr/0.1.0` / `-MN0100-` | GitHub `--prerelease`. `use_default_strict_whitelist = true`, `require_private_torrents = true`. Validated via self-hosted `tracker_oracle.py`, live Docker interop (`qBittorrent` + `Transmission` + PCAP audit), and release gates (`0` leaks, `0` hardlink corruptions). |
| **Tier 2 (Current GA — UNIT3D & Permissive Gazelle)** | **`0.2.0` (`monarr-bt-v0.2.0`)** | **`Monarr/0.2.0` / `-MN0200-`** | **Shipped GA release (`prerelease = false`).** Includes adaptive host-memory pressure guard, musl `mimalloc`, sparse bitfield optimization, slashless proxy URL validation, and remote-only CAPMail v0.1. Whitelisting packet: `TRACKER_COMPLIANCE.md`, `SHA256SUMS.txt`, CycloneDX SBOM, `cargo-tree` lock record, and interop PCAP + oracle `/verify` output. |
| **Tier 3 (Next Target — Strict-Whitelist Gazelle/Ocelot)** | `1.0.0` (`monarr-bt-v1.0.0`) | `Monarr/1.0.0` / `-MN1000-` | GA release following sustained Tier 2 production track record. Formal staff review for `broadcasthe.net`, `landof.tv`, and `passthepopcorn.me`. Operators add approved domains to `[bt].approved_private_trackers` only after explicit staff whitelisting. |

---

## 8. Zero-Ghost-Peer Graceful Upgrade Runbook

To prevent ghost peers or unacknowledged uploaded/downloaded deltas when upgrading `monarr-bt`:

1. **Graceful Stop (flush `event=stopped`):**
   - systemd: `sudo systemctl stop monarr-bt` (`TimeoutStopSec=15`)
   - Docker Compose: `docker compose -f deploy/monarr-bt/docker-compose.yml stop -t 20 monarr-bt` (`stop_grace_period: 20s`)
   - Wait until the process exits cleanly (`ExitCode == 0`), allowing `flush_stopped_announces()` to transmit `event=stopped&numwant=0` and persist `0600` resume state.
2. **Verify Supply-Chain Artifacts:**
   ```bash
   sha256sum -c SHA256SUMS.txt
   cosign verify-blob --bundle SHA256SUMS.txt.sigstore.json \
     --certificate-identity-regexp "^https://github.com/getmonarr/monarr/" \
     --certificate-oidc-issuer "https://token.actions.githubusercontent.com" \
     SHA256SUMS.txt
   gh attestation verify monarr-bt-vX.Y.Z-x86_64-unknown-linux-musl.tar.gz --owner getmonarr
   ```
3. **Swap Binary / Image & Validate Config:**
   - Replace `/usr/local/bin/monarr-bt` (or update the GHCR digest/tag) and run `monarr-bt verify-config --config /etc/monarr-bt/monarr-bt.toml`.
   - Existing `monarr-bt.toml` files containing legacy `user_agent` / `peer_id_prefix` keys continue booting safely: `NativeBtEngine` warns and automatically uses the new binary's compile-time `Monarr/X.Y.Z` / `-MNxxxx-` identity.
4. **Start & Confirm Compliance:**
   - Start `monarr-bt serve` and run `monarr-bt doctor --config ...` (plus `monarr-bt status --config ...`) to verify `ok: true`, the expected compiled wire identity, and clean tracker re-registration (`event=started`).
