# qBittorrent v5.3.1 Integration Guide

Monarr integrates tightly with **unmodified, SHA-256-pinned `qbittorrent-nox` `v5.3.1`** (`release-5.3.1`, `2026-11-24`, WebAPI **`2.16.2`**, peer ID **`-qB5310-`**, User-Agent **`qBittorrent/5.3.1`**) over HTTP WebAPI v2. Monarr stays 100% pure Rust (`#![forbid(unsafe_code)]`, `MIT OR Apache-2.0`) with zero bundled GPLv3+ binaries, keeps torrent seeding 100% uninterrupted across `monarr` restarts, and presents a strictly unmodified client to private trackers.

> **Transport note:** `qbittorrent-nox` `v5.3.1` does **not** support Unix domain sockets for WebUI (`Http::Server` inherits `QTcpServer`; `QLocalServer` is used solely for the single-instance lock). Use TCP loopback (`127.0.0.1`) for bare-metal Mode A or the internal Docker bridge network (`http://qbittorrent:8080` / `http://gluetun:8080`) for Mode B.

---

## 1. Deployment Topologies (Modes A / B / C)

All three modes speak the exact same `QbittorrentBackend` HTTP WebAPI v2 contract and can be mixed across `[clients.qbittorrent]` and `[[clients.qbittorrent_instances]]`.

| Mode | `mode =` | Target Environment | Artifact Source | Seeding Survives `monarr` Restart | VPN Isolation | GPLv3 §6 Duty |
|---|---|---|---|---|---|---|
| **Mode B (Default)** | `"sidecar"` | Docker Compose / Unraid | Official upstream `qbittorrentofficial/qbittorrent-nox` (`@sha256` pinned) | Yes (separate container) | **Optimal** (`network_mode: service:gluetun` isolates ONLY qBit; Monarr/Plex/LiveTV stay on LAN) | Zero (user pulls upstream) |
| **Mode A** | `"managed"` | Bare-metal Linux / NAS (`musl`) | On-demand SHA-256-verified `userdocs/qbittorrent-nox-static` binary | Yes (`monarr-qbit@.service` or `setsid` + PID/cmdline adoption; never `--daemon`) | Shared host netns (`Session\Interface=wg0` + host policy routing) | Zero (fetched on-demand) |
| **Mode C** | `"external"` | Existing NAS / remote seedbox fleet | User-managed (`4.x`/`5.x`, mixed `lt1`+`lt2`) | Yes (external) | Per-node | Zero |

### Quickstart — Mode B (Docker Compose Sidecar)

Pre-create host directories owned by `${PUID:-1000}:${PGID:-1000}` (required because the hardened sidecar runs non-root with `read_only: true`, `cap_drop: [ALL]`, and `no-new-privileges:true`):

```bash
mkdir -p ./config ./qbit-config ./data
chown -R "${PUID:-1000}:${PGID:-1000}" ./config ./qbit-config ./data
```

- **Standard LAN sidecar (`http://qbittorrent:8080`):**
  ```bash
  docker compose --profile qbit up -d
  ```
- **VPN-isolated sidecar via Gluetun `v3.41.3` (`http://gluetun:8080`):**
  Set `VPN_SERVICE_PROVIDER`, `VPN_TYPE=wireguard`, `WIREGUARD_PRIVATE_KEY`, and `WIREGUARD_ADDRESSES` in `.env` (never commit keys), then run:
  ```bash
  docker compose --profile qbit-vpn up -d
  ```
  Do **not** enable both `qbit` and `qbit-vpn` simultaneously against the same `./qbit-config` directory.
- **Standalone Monarr only (backward-compatible default):**
  ```bash
  docker compose up -d
  ```
- **Hardlinks:** Both `monarr` and the qBittorrent sidecar mount `${MONARR_MEDIA_DIR:-./data}:/data` so imports and cross-seeds occur on one filesystem via atomic zero-copy hardlinks.
- **Unraid:** Use [docker/unraid/my-monarr.xml](../docker/unraid/my-monarr.xml) alongside a companion qBittorrent `v5.3.1` container sharing `/mnt/user/data -> /data` with `--stop-timeout=300` (or `1800` for `>5k` torrents).

### Quickstart — Mode A (Bare-Metal / NAS via systemd)

1. Download and verify the pinned static binary listed in [deploy/qbit-release-manifest.json](../deploy/qbit-release-manifest.json) (or run `monarr qbit install`) to `/var/lib/monarr/qbit/bin/qbittorrent-nox`.
2. Install [deploy/monarr-qbit@.service](../deploy/monarr-qbit@.service):
   ```bash
   sudo install -m 0644 deploy/monarr-qbit@.service /etc/systemd/system/
   sudo systemctl daemon-reload
   sudo systemctl enable --now monarr-qbit@primary.service
   ```
3. Optional per-instance overrides live in `/etc/monarr/qbit-<instance>.env` or `sudo systemctl edit monarr-qbit@primary.service`.
4. Note that `monarr-qbit@.service` is intentionally **not** `PartOf=` or `BindsTo=` `monarr.service`, so restarting `monarr` never interrupts seeding.

> **CLI flag syntax (`src/app/cmdoptions.cpp:246`):** `qbittorrent-nox` **requires `=`** for value flags (e.g. `--profile=/var/lib/monarr/qbit/primary`, `--webui-port=8080`, `--torrenting-port=6881`). Every `--foo-bar` flag also reads `QBT_FOO_BAR` (CLI wins). There is **no** `--webui-address` flag — bind to `127.0.0.1` inside `qBittorrent.conf`.

### Pinned `v5.3.1` Release Manifest

All verified digests live in [deploy/qbit-release-manifest.json](../deploy/qbit-release-manifest.json):

- **Official Docker (`libtorrent 2.1`, default, 0 patches):** `qbittorrentofficial/qbittorrent-nox:5.3.1-1@sha256:e1f616788e97894585e831da5a104aa09c6d91526fd00d5d931fff047dc3d8bf`
- **Official Docker (`libtorrent 1.2`, heavy seeders, 0 patches):** `qbittorrentofficial/qbittorrent-nox:5.3.1-lt1-1@sha256:ffef2b46308856f7badc5956755114646a33e2ce1d2137cbc4f6fe54a3cc2be5`
- **Companion VPN:** `qmcgaw/gluetun:v3.41.3@sha256:fa19cc76b2af13d57a8d3dc3066f2ada061b1c761b8aecf989b3877c0486e027`
- **Static musl (`userdocs/qbittorrent-nox-static`, SLSA v1):**
  - `release-5.3.1_v2.1.3` (default, 0 patches): `x86_64` / `aarch64`
  - `release-5.3.1_v2.0.16` (0 patches): `x86_64` / `aarch64`
  - `release-5.3.1_v1.2.20` (0 qBit patches; 1 libtorrent build-compat patch `userdocs/libtorrent@4974608` for Boost 1.87–1.92 / OpenSSL 4.0 — for strict zero-patch `lt 1.2`, prefer the official `5.3.1-lt1-1` Docker image).
- **Upstream source tarball:** `qbittorrent-5.3.1.tar.xz` (`5,746,456 B`, `sha256:426da2ff89f4e9642e5ed1f2ce2d3c6e14f85a663fa9ffbe79692aca0a5e978f`).

---

## 2. `MigrationVersion=12` `[WebUI]` Config Layout

- **Filename:** `qBittorrent.conf` on Linux/BSD; `qBittorrent.ini` on macOS/Windows (`QSettings::IniFormat`).
- **Critical `v5.3.0+` INI break (`src/app/upgrade.cpp:579-618`):** All `WebUI/*` keys moved from deprecated `[Preferences] WebUI\...` (`<= 5.2.4`) to a **top-level `[WebUI]` section** at `MigrationVersion=12`. Writing `[Preferences] WebUI\APIKey=...` alongside `MigrationVersion=12` is **silently ignored**.
- **Enum serialization (`src/base/settingsstorage.h`):** `Q_ENUM_NS` settings serialize as **exact string names**, never integers.
- **Case sensitivity in `[AutoRun]`:** Finished-torrent keys are **lowercase** (`enabled`, `program`), whereas added-torrent keys are **PascalCase** (`OnTorrentAdded\Enabled`, `OnTorrentAdded\Program`).

Minimal hardened `v5.3.1` example (`0600` inside a `0700` profile directory):

```ini
[Meta]
MigrationVersion=12

[LegalNotice]
Accepted=true

[WebUI]
Enabled=true
# Exact 32 chars: "qbt_" + 28 alphanumeric chars (invalid lengths are silently ignored)
APIKey=qbt_REPLACEWITH28ALPHANUMCHARS12
# Use 127.0.0.1 on bare metal (Mode A); use * or container IP only inside isolated Docker bridge (Mode B)
Address=127.0.0.1
Port=8080
LocalHostAuth=true
CSRFProtection=true
HostHeaderValidation=true
SessionsCountLimit=15
Username=admin
# 100,000-iteration PBKDF2-HMAC-SHA512 ("@ByteArray(<base64-salt>:<base64-hash>)")
Password_PBKDF2="@ByteArray(<b64salt>:<b64hash>)"

[BitTorrent]
Session\ResumeDataStorageType=SQLite
Session\DHTEnabled=false
Session\PeXEnabled=false
Session\LSDEnabled=false
Session\AnonymousModeEnabled=false
Session\StopTrackerTimeout=10
Session\ShutdownTimeout=120
Session\AsyncIOThreadsCount=10
Session\DiskIOType=Default
Session\DiskIOReadMode=EnableOSCache
Session\DiskIOWriteMode=EnableOSCache
# Optional interface pinning (Mode A host WireGuard):
# Session\Interface=wg0
# Session\InterfaceName=wg0

[AutoRun]
enabled=false
program=
OnTorrentAdded\Enabled=false
OnTorrentAdded\Program=
```

---

## 3. Authentication: `Authorization: Bearer` vs `v5.4` `X-API-Key`

| Behavior | `v5.3.1` (`API_VERSION 2.16.2`) | `v5.4` `master` (`2.17.0`, unreleased) |
|---|---|---|
| API key header | **`Authorization: Bearer qbt_<28>`** (only!) | `Authorization: Bearer` **or** `X-API-Key` |
| Invalid API key HTTP status | **`403 Forbidden`** on `/api/v2/*` (`404` elsewhere) | `401 Unauthorized` + `WWW-Authenticate: Bearer` |
| Key format (`apikey.cpp:38-49`) | `qbt_` + exact 28 alphanum chars (**32 total**) | Same |
| `auth/*` routes with API key | Rejected (`403`) | Rejected |
| `auth/login` invalid password (`>= 2.14.0`) | `401 Unauthorized` (triggers Monarr exponential backoff) | Same |

- **Vault storage:** Store keys write-only in Monarr's AES-256-GCM Vault and reference them in `monarr.toml` (`api_key = "${secret:clients.qbittorrent.primary.api_key}"`, `password = "${secret:clients.qbittorrent.primary.password}"`). Key resolution order is `clients.qbittorrent.<id>.api_key` -> `clients.qbittorrent.api_key` -> `qbit.api_key`.
- **Why Monarr splits Bearer + Cookie sessions:** In qBittorrent (`webapplication.cpp:827-838`), all Bearer callers share **one** `APIKeyBasedWebSession`. If another script/tool uses the same API key to call `sync/maindata`, it clobbers the incremental `rid` cursor. Therefore Monarr uses:
  1. **`Authorization: Bearer`** for stateless RPCs (automatically skipping CSRF checks), and
  2. A **dedicated cookie session** (`auth/login` -> unique `SID_<port>`, serialized by a mutex) for stateful `sync/maindata` and `sync/torrentPeers` polling (falling back to mutex-serialized Bearer only when no username/password is configured).
- **Rotation:** `app/rotateAPIKey` (`POST` -> `{"apiKey":"qbt_..."}`) invalidates the old key immediately (`slowEquals`), and the old session slot is reclaimed on LRU eviction. `web_ui_api_key` cannot be modified via `app/setPreferences` and stays hard-blocked in Monarr's preference allowlist.
- **Notable `v5.3.x` WebAPI contract quirks handled automatically by Monarr:**
  - `server_state.session_state == true` means the session is **PAUSED** (`session->isPaused()`).
  - `torrents/add` uses `seedMode=true` on `>= 2.16.0` (renamed from `skip_checking`, no alias) and parses JSON `{success_count, failure_count, pending_count, added_torrent_ids}` + `202`/`409` on `>= 2.14.0`.
  - `torrents/setShareLimits` sends `shareLimitAction` (`>= 2.12.0`) and `shareLimitsMode` (`Default|MatchAny|MatchAll`, `>= 2.15.3`).
  - `torrents/editTracker` sends `url` (`>= 2.13.0`) instead of `origUrl`.
  - Coalesce preference key is `enable_coalesce_read_write` (not `coalesce_reads_writes`).

---

## 4. Private Tracker Compliance (BTN / PTP) & 3-IP Egress Rule

- **On-wire identity (`release-5.3.1`):** Peer ID prefix `-qB5310-`, HTTP User-Agent `qBittorrent/5.3.1`.
- **Mandatory private defaults:** `Session\AnonymousModeEnabled=false` (enabling it strips User-Agent and randomizes peer ID -> instant rejection/ban), `DHTEnabled=false`, `PeXEnabled=false`, `LSDEnabled=false`.
- **Exact approved version ranges:**
  - **BTN:** `2.3.x–3.3.x`, `4.0.x–4.4.x`, `4.5.2–4.5.5`, `4.6.x`, `5.0.x–5.3.x` (`4.5.0`/`4.5.1` excluded).
  - **PTP (stricter):** `4.0–4.4.5`, `4.5.2–4.5.5`, `4.6.0–4.6.7`, `5.0.0–5.0.5`, `5.1.0–5.1.4`, `5.2.0–5.2.4`, `5.3.x` (`2.3–3.3`, `4.5.0`/`4.5.1`, and higher patch numbers excluded).
- **Prereleases rejected hard:** Any `alpha`, `beta`, `rc`, `dev`, or `git` suffix (e.g. `v5.3.0beta1`, `v5.4.0alpha1`) is rejected *before* numeric parsing.
- **3-IP max simultaneous seeding rule:** Both **BTN** and **PTP** cap simultaneous seeding to **at most 3 distinct egress IP addresses** per account across all clients/seedboxes. Monarr aggregates `last_external_address_v4` / `last_external_address_v6` across all configured qBittorrent instances seeding BTN or PTP and surfaces alerts before/when the 3-IP ceiling is crossed.
- **Whitelist-gated upgrade guard:** Monarr never auto-upgrades a managed instance to an unapproved release (e.g. `v5.4.0`). Upgrades require: (1) manifest SHA-256 pin + non-prerelease version, (2) intersection approval from *every* active strict-whitelist tracker, (3) 2-phase confirmation, (4) pre-upgrade `torrents.db` + `qBittorrent.conf` snapshot, (5) keeping `qbittorrent-nox.prev` for rollback, and (6) post-boot attestation (`app/version`, `app/buildInfo`, `anonymous_mode=false`).

---

## 5. Graceful Shutdown: `stop_grace_period`, `S6_KILL_GRACETIME` & Single-`SIGTERM`

> **CRITICAL — NEVER SEND A SECOND `SIGTERM` (OR `SIGINT`):**
> Upstream `src/app/signalhandler.cpp:95-129` traps `SIGTERM`/`SIGINT` **once** and resets the signal handler to `SIG_DFL` immediately. A second `SIGTERM` kills `qbittorrent-nox` instantly — dropping tracker `event=stopped` announces and risking unflushed SQLite `torrents.db` writes. (`SIGHUP` is not trapped.)

On the first `SIGTERM`, `qbittorrent-nox` executes:
1. `m_nativeSession->pause()` -> sends tracker `event=stopped` (bounded by `Session\StopTrackerTimeout`, upstream default `2s` — raise to **`5–10s`**).
2. Starts deadline timer from `Session\ShutdownTimeout` (upstream default `-1` infinite).
3. `saveResumeData()` writes modified fastresume handles and lets active storage moves complete (`30s` inactivity timeout per alert).
4. Joins the SQLite resume-data worker thread, commits all queued WAL writes, and closes `torrents.db`.

### Recommended Timeout Matrix

| Fleet Size / Storage | `StopTrackerTimeout` | `ShutdownTimeout` | Compose `stop_grace_period` / Unraid `--stop-timeout` / systemd `TimeoutStopSec` | LSIO / hotio `S6_KILL_GRACETIME` (ms) |
|---|---:|---:|---:|---:|
| `< 1,000` torrents (SSD) | `5` s | `45` s | `90s` (or `5m` default) | `90000` (or `300000`) |
| `1,000–5,000` torrents | `10` s | `120` s | `5m` (`300` s) | `300000` |
| `> 5,000` torrents / HDD / heavy moves | `10` s | `300`–`1500` s | `30m` (`1800` s) | `1800000` |

> **LSIO / hotio warning:** Images using `s6-overlay` default to a **3-second** kill grace time regardless of Docker's `stop_grace_period`. You **must** also set `S6_KILL_GRACETIME` in milliseconds (e.g. `300000` for 5 minutes, `1800000` for 30 minutes) if substituting LinuxServer or hotio images.

---

## 6. `torrents.db` (`DB_VERSION=10`) Backup & Offline `VACUUM`

When `Session\ResumeDataStorageType=SQLite` is enabled, qBittorrent stores fastresume state in `<profile>/data/BT_backup/torrents.db` (or `<SpecialFolder::Data>/torrents.db`) with `meta.value = 10` (note: **not** `PRAGMA user_version`). qBittorrent sets `PRAGMA journal_mode = WAL` only during `createDB()` and does not run `auto_vacuum` or destructor checkpoints.

- **Read-only live telemetry:** Open strictly with `SQLITE_OPEN_READONLY` (`file:torrents.db?mode=ro` — **never** `immutable=1` on a live database; `-shm` mmap access is required) plus `PRAGMA query_only=ON; PRAGMA busy_timeout=5000;`. Safe queries include `page_count`, `page_size`, `freelist_count`, `journal_mode`, `meta`, and `COUNT(*) FROM torrents`.
- **Live hot backups (`0o600`):** **Never** plain-`cp` `torrents.db` while `qbittorrent-nox` is running. Use Monarr's backup action (`monarr qbit backup` or WebUI card), which performs SQLite **`VACUUM INTO`** (or Online Backup API) + `PRAGMA quick_check`.
- **Secret hygiene (`0o600` mandatory):** `libtorrent_resume_data`, `metadata`, `ssl_private_key`, and SQLite **freelist pages** contain raw private-tracker **passkeys** and TLS private keys. All backups must be created with **`0o600`** permissions inside an unshared directory and never committed or logged.
- **Offline `VACUUM` compaction:** Stop `qbittorrent-nox` cleanly (single `SIGTERM`, wait for exit), verify at least **`2×` DB size** in free disk space, run `PRAGMA wal_checkpoint(TRUNCATE); VACUUM;`, then start `qbittorrent-nox`.

---

## 7. Sub-100ms Completion Push (`monarr qbit-hook` HMAC Webhook)

In Mode A or a shared-binary sidecar setup, qBittorrent can trigger a delta sync as soon as a download finishes. The hook defaults to `http://127.0.0.1:8787`. Pass `--url` to select a different Monarr listener. Hooks, cache refreshes and periodic polls use the same completion transition. An accepted hook confirms receipt. Import success is recorded separately on the transfer binding.

When automatic imports are enabled, Monarr also checks pending bindings against completed transfers on startup and every 30 seconds. It skips ambiguous hashes, retains failed imports for retry, and avoids re-importing successful files. Keep a transfer in its client until the library shows the imported file.

1. Create a high-entropy random HMAC secret file readable **only** by the qBittorrent and Monarr user (`chmod 0600`):
   ```bash
   install -m 0600 /dev/null /var/lib/monarr/qbit/primary/qbit-hook.secret
   openssl rand -hex 32 > /var/lib/monarr/qbit/primary/qbit-hook.secret
   ```
2. Configure `[clients.qbittorrent]` in `monarr.toml`:
   ```toml
   hook_enabled = true
   hook_secret_path = "/var/lib/monarr/qbit/primary/qbit-hook.secret"
   ```
3. Configure `[AutoRun]` in `qBittorrent.conf` (auto-generated by Monarr in Mode A):
   ```ini
   [AutoRun]
   enabled=true
   program=/usr/local/bin/monarr qbit-hook --instance primary --event finished --id %K
   ```

**Security invariants:**
- qBittorrent executes `program` via `QProcess::startDetached` (**no shell**); pass only fixed safe token `%K` (torrent ID/hash).
- **NEVER pass the HMAC secret in CLI arguments (`argv`):** upstream `src/app/application.cpp:736` logs the expanded AutoRun command line! `monarr qbit-hook` always reads the secret from its `0o600` file.
- Each request hits `POST /api/v1/qbit/instances/{id}/hook` with `X-Monarr-Timestamp` and `X-Monarr-Signature` computed as `HMAC-SHA256(secret, timestamp || "\n" || body)`, verified in constant time with a **`<= 30s` replay window**.
- `autorun_*`, `*program*`, `*command*`, and `web_ui_api_key` are **hard-blocked** in `QBIT_SAFE_PREF_ALLOWLIST` so WebUI/API users can never reconfigure AutoRun remotely (preventing RCE escalation).
- Native Lua `5.5.1` scripting plugins exist only on `v5.4` `master` and remain deferred until `v5.4.x` is released and whitelisted on BTN/PTP.

---

## 8. Optional External Adaptive Tuner

Keep the official client in charge of peer connections, tracker identity, announces and accounting. MonarrBT is deprecated as a production engine. The optional Rust controller uses supported WebAPI telemetry and a small allowlist of reversible preferences. It leaves tracker announce concurrency alone. Use the version and build permitted by each tracker.

Set `tuner_enabled = true` for the selected client. Keep `tuner_dry_run = true` for recommendations. A dry-run proposal cannot write preferences, train the controller or authorize a rollback. A live trial requires explicit live configuration, a writable instance and fresh, unpaused telemetry. The controller can change only values actually observed within their supported range.

`step` drives evaluation. At least three advancing observations over a 30–60 second window are required. An early counter advance is remembered even when it arrives too soon to count as a sample. Reading that same value from cache later cannot qualify it as fresh. A partial reset is detected against the last observation. The measured gain must meet the configured margin, a minimum gain and the sample noise threshold. A counter reset, an expired trial, a configured memory ceiling or a missing required RSS reading triggers a rollback decision on evaluation. A checked rollback refuses to overwrite a later manual edit.

Monarr holds new trials when the queue exceeds 200 disk I/O jobs or reported free space is positive and below 2 GiB. Zero free space is treated as missing telemetry. During a trial, a change in either speed limit, an alternate-speed mode change, a complete reversal of upload and download demand or disk pressure triggers a rollback decision without training the tuner. Dry runs send no rollback patch.

Monarr serializes tuner actions and preference edits for each instance. An operator using the qBittorrent UI can still change a preference between WebAPI calls. If rollback detects a conflict, inspect the current value. Use `abandon` to keep the operator's value and discard the trial and its undo record. It sends no preference change to qBittorrent. A preview with `dry_run = true` keeps the undo record. Live `step`, `apply`, `rollback` and `abandon` requests through MCP require a two-phase confirmation token.

Before sending a trial change the controller records the affected preference values and the expected new values in SQLite. The record is scoped to a digest of the instance ID, endpoint and profile. Live telemetry and learning stay in memory. After journaling, Monarr reads the affected preferences again. If a value changed before apply, Monarr cancels the trial and restores the previous journal without sending a preference change. Rollback also rechecks the values and skips a redundant write if the original settings have already returned. A change after the final read can still race the WebAPI write. A restart or an uncertain WebAPI reply can set `recovery_required`. Further trials then wait for an operator decision. No automatic writes occur on restart.

Review the current values. Use `rollback` to restore the original values when they still match the trial, or to confirm that the client already restored them. Use `abandon` to preserve a manual change. Dry-run mode keeps the record intact. There is no independent watchdog.

---

## 9. GPLv3+ License Boundary

| Component | License | Distribution Path |
|---|---|---|
| **Monarr** (`ghcr.io/getmonarr/monarr`, `monarr` binary) | `MIT OR Apache-2.0` (`#![forbid(unsafe_code)]`) | Distributed by GetMonarr — contains **zero** qBittorrent / Qt / OpenSSL / GPL binaries. |
| **qBittorrent `v5.3.1`** (`qbittorrent-nox`) | **Binary:** `GPL-3.0-or-later` with OpenSSL exception<br>**Source:** `GPL-2.0-or-later` with OpenSSL exception | Pulled directly by the operator from official upstream Docker Hub/GHCR (`Mode B`) or downloaded on-demand from `userdocs/qbittorrent-nox-static` (`Mode A`). |

Running unmodified `qbittorrent-nox` out-of-process over the standard HTTP WebAPI v2 establishes a clean **GPL "mere aggregation"** boundary (separate address space and lifecycle, identical protocol to BYO remote clients). Because GetMonarr does **not** bundle or redistribute `qbittorrent-nox`, GetMonarr incurs **zero** GPLv3 §6(d) Corresponding Source hosting obligation.

> If you build and redistribute a **custom combined image or tarball** containing `qbittorrent-nox`, GPLv3 §6 requires you to include `COPYING`/`COPYING.GPLv3` notices and convey Corresponding Source for qBittorrent `5.3.1`, Qt6, libtorrent, Boost, OpenSSL, zlib, and build scripts (e.g., mirroring `userdocs/qbt-workflow-files` and including `/sbom.txt`) for as long as you distribute the binary.
