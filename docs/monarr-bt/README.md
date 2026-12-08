# `monarr-bt` (`v0.2.0` GA) Standalone Private-Tracker Daemon & MCP Server

`monarr-bt` (`0.2.0` GA, wire identity `Monarr/0.2.0` / `-MN0200-`) is a single-binary, pure-Rust BitTorrent daemon (`#![forbid(unsafe_code)]`, pure-Rust `rustls` + `ring`, zero Node.js) built strictly for private trackers (`bt-public-discovery` compiled out by default; `PUBLIC_DISCOVERY_COMPILED == false`) with an embedded **Model Context Protocol (MCP)** server over `stdio` and authenticated HTTP (`POST /mcp`), optional qBittorrent WebAPI v2 compatibility (`[qbit]`), and optional remote-only CAPMail v0.1 (`[capmail]`).

For tracker-staff protocol verification details, see [TRACKER_COMPLIANCE.md](TRACKER_COMPLIANCE.md).

---

## 1. Operator Quickstart

### 1.1 Initialize Config & Directories
```bash
# Local / co-located install (default: deployment_mode = "local", CAPMail hard-disabled)
monarr-bt init --dir ./monarr-bt-data

# Remote seedbox / torrent client install where monarr runs locally (sets deployment_mode = "remote")
monarr-bt init --dir ./monarr-bt-data --remote
```
`init` creates `0700` state/data directories, writes a `0600` `monarr-bt.toml` pre-populated with a 32-byte random hex `[mcp].auth_token`, and prints ready-to-paste MCP client snippets.

Validate the configuration before starting:
```bash
monarr-bt verify-config --config ./monarr-bt-data/monarr-bt.toml
```

### 1.2 Start the Daemon (`serve`)
```bash
monarr-bt serve --config ./monarr-bt-data/monarr-bt.toml
```
- Binds HTTP MCP/API/observability on `127.0.0.1:8790` (loopback-only by default).
- Binds BitTorrent peer listener on `0.0.0.0:6881`.
- Handles `SIGINT` / `SIGTERM` gracefully: flushes `event=stopped` (`numwant=0`) announces within `shutdown_announce_timeout_secs`, persists dirty compact resume state (`0600`), and truncates the SQLite WAL cleanly.

### 1.3 Live CLI Operations
```bash
# Query daemon health & active torrent summary over HTTP (no SQLite lock conflict)
monarr-bt status --config ./monarr-bt-data/monarr-bt.toml

# Run security & runtime compliance diagnostics against the running daemon
monarr-bt doctor --config ./monarr-bt-data/monarr-bt.toml

# Add a private=1 .torrent file
monarr-bt add /path/to/release.torrent --config ./monarr-bt-data/monarr-bt.toml --category movies
```

### 1.4 Connecting MCP Clients

#### Option A: Bridge `stdio` Client to a Running Daemon (`mcp --connect`, Recommended)
Because `monarr.db` enforces `PRAGMA locking_mode = EXCLUSIVE`, connect MCP `stdio` clients to the running `monarr-bt serve` daemon over HTTP rather than opening a second database handle:
```json
{
  "mcpServers": {
    "monarr-bt": {
      "command": "/usr/local/bin/monarr-bt",
      "args": [
        "mcp",
        "--config", "/etc/monarr-bt/monarr-bt.toml",
        "--connect", "http://127.0.0.1:8790/mcp"
      ]
    }
  }
}
```
(`--connect` reads `[mcp].auth_token` from `--config` or `MONARR_BT_TOKEN`.)

#### Option B: Direct Streamable HTTP (`POST /mcp`)
```json
{
  "mcpServers": {
    "monarr-bt": {
      "url": "http://127.0.0.1:8790/mcp",
      "headers": {
        "Authorization": "Bearer <64-hex-char-token-from-monarr-bt-init>"
      }
    }
  }
}
```

#### Option C: Embedded Single-Process `stdio` (No `serve` Daemon Running)
```bash
monarr-bt mcp --config ./monarr-bt-data/monarr-bt.toml
```

---

## 2. Security & Private-Only Model

`monarr-bt` fails closed across protocol, network, filesystem, and MCP boundaries:

| Control | Standalone Default | Guarantee |
|---|---|---|
| **Compile-time immutable wire identity** | `Monarr/0.2.0` / `-MN0200-` (`Monarr/<M>.<m>.<p>`) | Locked to `CARGO_PKG_VERSION` at compile time (`policy.rs`). Third-party spoofing fails closed; legacy `user_agent`/`peer_id_prefix` config values from older releases are logged and overridden to the running binary's compiled identity. |
| **Compile-time discovery removal** | `PUBLIC_DISCOVERY_COMPILED == false` | DHT, PEX, LSD, `ut_metadata` (magnets), and HTTP WebSeeds are compiled out (`default = []`, `--no-default-features`). Shipped runtime startup refuses to run if compiled with `bt-public-discovery`, and opt-in `bt-public-bench` (`monarr-bt/bt-public-discovery`) hard-quarantines all `private=1`, strict-whitelist, and passkey-bearing torrents for synthetic soak/benchmark testing. |
| **Public switches default off** | `enable_*_public = false` | `enable_dht_public`, `enable_pex_public`, `enable_lsd_public`, and `enable_webseeds_public` all default to `false`; `[daemon].deployment_mode = "local"` and `[capmail].enabled = false` are fail-closed defaults. |
| **Proxy & network isolation** | `ssrf_mitigation = true` | `net_guard` blocks loopback, RFC1918, link-local, CGNAT, NAT64, multicast, and ports `< 1024`; proxy URLs validate fail-closed (requiring valid schemes and rejecting malformed slashless forms); `bind_interface` enforces fail-closed socket binding. |
| **Private-only torrent admission** | `[daemon].require_private_torrents = true` | Rejects `magnet:` links and any `.torrent` lacking `info.private == 1` (`MonarrError::Policy`) across CLI, MCP, and optional `[qbit]` endpoints. |
| **Strict tracker mode** | `[bt].private_tracker_mode = "always_strict"` | Disables public discovery engine-wide and clears BEP-10 on all handshakes. |
| **Strict-whitelist interlock** | `[bt].use_default_strict_whitelist = true` | Built-in fail-closed blocklist for `broadcasthe.net`, `landof.tv`, and `passthepopcorn.me` (exempted only via `[bt].approved_private_trackers` after staff whitelisting). |
| **Custom tracker blocklist** | `[daemon].blocked_trackers = []` | Case-insensitive, trailing-dot-normalized, subdomain-safe deny list. |
| **Authenticated non-loopback HTTP** | `http_bind = "127.0.0.1:8790"` | `verify-config` and `serve` refuse any non-loopback `http_bind` unless `[mcp].auth_token` is `>= 16` characters. HTTP responses carry `Cache-Control: private, no-store`, `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Cross-Origin-Resource-Policy: same-origin`. |
| **Canonical path confinement** | `[daemon].download_roots` | `add_transfer` and `set_transfer_location` enforce canonical prefix containment within `download_roots`; all disk I/O checks `ensure_no_symlink_escape()` + `O_NOFOLLOW`. |
| **Hardlink CoW & `0600` files** | Enabled unconditionally | `nlink > 1` files trigger copy-on-write before piece writes; resume JSONs and `.torrent` files use crash-atomic `0600`/`0700` writes. |
| **Two-phase destructive confirms** | `require_explicit_confirm_for_destructive = true` | Destructive MCP actions (`remove`, `patch`, `ban`, `blocklist`) require preview -> single-use `confirm_token`. `patch_config` refuses weakening `read_only`, `require_explicit_confirm_for_destructive`, `require_private_torrents`, `use_default_strict_whitelist`, `blocked_trackers`, or `approved_private_trackers`. |
| **Passkey redaction** | Enabled unconditionally | `?passkey=`, `?authkey=`, `?torrent_pass=`, `?pid=`, and path tokens are redacted to `REDACTED` in errors, logs, telemetry, and MCP outputs. |

---

## 3. MCP Surface (`[mcp].toolsets = ["core", "bt", "transfers"]`)

Standalone `monarr-bt` enables **`core`**, **`bt`**, and **`transfers`** toolsets by default while excluding media/Plex/LiveTV/*arr ecosystem tools.

### `bt` Toolset (20 Tools)
- **Telemetry & Diagnostics:** `monarr_bt_telemetry`, `monarr_bt_telemetry_windows`, `monarr_bt_diagnose`, `monarr_transfer_inspect`, `monarr_transfer_pieces`
- **Autonomous Tuning Dials & RL Bandit:** `monarr_bt_dials_get`, `monarr_bt_dials_tune`, `monarr_bt_dials_canary`, `monarr_bt_rl_control`
- **Per-Transfer Control & Limits:** `monarr_transfer_tune`, `monarr_transfer_limits`, `monarr_transfer_reannounce`, `monarr_transfer_queue_priority`, `monarr_transfer_bind`, `monarr_transfer_route`, `monarr_transfer_migrate`
- **Security, Bans & Metadata:** `monarr_bt_strict_mode`, `monarr_bt_peers_ban`, `monarr_bt_banned_ips`, `monarr_bt_categories_tags`

### `transfers` Toolset (8 Tools)
- `monarr_transfers_list`, `monarr_transfer_add`, `monarr_transfer_control`, `monarr_transfer_blocklist`, `monarr_diagnose_transfer`, `monarr_queue_hygiene`, `monarr_queue_list`, `monarr_blocklist_list`

### `core` Toolset (13 Tools)
- `monarr_status`, `monarr_modules_list`, `monarr_module_toggle`, `monarr_config_get`, `monarr_config_patch`, `monarr_arr_discover`, `monarr_arr_port`, `monarr_transition_status`, `monarr_transition_discover`, `monarr_transition_parity`, `monarr_transition_shadow`, `monarr_transition_cutover`, `monarr_transition_rollback`

### Read-Only Resources (`resources/read`) & Prompts (`prompts/get`)
- **Resources:** `monarr://status`, `monarr://config`, `monarr://bt/telemetry`, `monarr://bt/dials`, `monarr://bt/diagnose`, `monarr://transfers`, `monarr://agent-guide`
- **Prompts:** `agent_security_and_ops`, `diagnose_bt_performance`, `tune_seedbox_dials`, `audit_hnr_safety`

---

## 4. Optional qBittorrent `/api/v2/*` Compatibility (`[qbit]`)

For drop-in integration with **Sonarr**, **Radarr**, **Prowlarr**, and **`cross-seed`**, `monarr-bt` can expose qBittorrent Web API v2 routes (`/api/v2/*`) on `[daemon].http_bind` alongside `/mcp` and `/api/v1/*`:

```bash
# Generate config with [qbit] enabled (optional --qbit-url-base /qbit)
monarr-bt init --dir ./monarr-bt-data --qbit

# Or toggle on an existing config at startup:
monarr-bt serve --config ./monarr-bt-data/monarr-bt.toml --qbit
```

Configuration (`monarr-bt.toml`):
```toml
[qbit]
enabled = false       # Opt-in; disabled by default (404 on /api/v2/*)
username = "admin"
# password = "..."    # Optional dedicated secret; falls back to [mcp].auth_token if omitted
url_base = ""         # Optional prefix e.g. "/qbit" -> /qbit/api/v2/*
cookie_secure = false # Set true behind HTTPS reverse proxy
```

**Security & Compliance Guarantees on `/api/v2/*`:**
- **Fail-Closed Auth:** Never runs unauthenticated, even on `127.0.0.1` (`[qbit].password` or `[mcp].auth_token` required; non-loopback `http_bind` requires `>= 16` non-whitespace chars). Login checks use constant-time SHA-256 comparison with 5-attempt lockout (`429`) and `Origin`/`Referer` CSRF enforcement on browser mutations.
- **Private-Only & Hardlink Preservation:** `/api/v2/torrents/add` enforces `require_private_torrents`, `check_tracker_url_policy` (`use_default_strict_whitelist` + `blocked_trackers`), `SsrfSafeTorrentResolver` across initial fetches and 3xx redirects, canonical `download_roots` containment, and `setPreferences` rejects `dht`/`pex`/`lsd = true` (`403`). `torrents/delete` with `deleteFiles=true` invokes `DeletePolicy::SafeHardlink` so cross-seeded sibling files stay intact.

---

## 5. Optional CAPMail v0.1 Control-Plane Capabilities, Alerts & Remote HITL (`[capmail]`, Remote-Only)

> [!IMPORTANT]
> CAPMail (`[capmail]`) is **strictly restricted to remote torrent client installs** where `monarr` runs locally and `monarr-bt` runs on a remote host (`[daemon].deployment_mode = "remote"`). Local installs (`deployment_mode = "local"`, the default) reject `[capmail].enabled = true` fail-closed, create no `.capmail.key`, do not mount `/api/v1/capmail/*` routes, and reject `Bearer cap1.<...>` tokens with `403 capmail_disabled`.

`monarr-bt` integrates pure-Rust Muddle Box **CAPMail v0.1** (`monarr-capmail`) for least-privilege scoped `cap1.<b64url>` bearer tokens, `0600` PKCS#8 v2 Ed25519 key custody (`[daemon].data_dir/.capmail.key` written atomically with `0700` parent dirs, `O_CREAT | O_EXCL | O_NOFOLLOW` symlink guards, and `Zeroizing` in memory), SSRF-safe outbound `EventBus` alerting, and cryptographic out-of-band human-in-the-loop (HITL) approval (`A2aApprovalRequest` / `A2aApprovalDecision`).

### 5.1 CLI Capability Lifecycle (`monarr-bt capmail`)
```bash
# Inspect or initialize this daemon's 0600 Ed25519 keypair (safe while `serve` is running)
monarr-bt capmail identity --config ./monarr-bt-data/monarr-bt.toml

# Mint a scoped capability token (presets: readonly | arr | cross-seed | operator)
monarr-bt capmail mint --config ./monarr-bt-data/monarr-bt.toml \
  --preset arr --subject sonarr@local --download-root /srv/downloads/tv --ttl-secs 3600

# Monotonically attenuate an existing token (narrowing only; widening fails closed)
monarr-bt capmail attenuate --config ./monarr-bt-data/monarr-bt.toml \
  --token cap1.... --tool monarr_transfers_list --deny-destructive --force-remote-hitl --ttl-secs 900

# Probe a Muddle Box discovery document (/.well-known/capmail.json)
monarr-bt capmail probe --config ./monarr-bt-data/monarr-bt.toml --domain muddle.example --url https://mail.muddle.example

# Revoke a token by token_id (or cap1.<...>) via HTTP on the running daemon (or --offline when stopped)
monarr-bt capmail revoke <token_id> --config ./monarr-bt-data/monarr-bt.toml --reason "rotated"
```
> [!NOTE]
> `capmail identity`, `mint`, `attenuate`, `probe`, and online `revoke` avoid opening `monarr-bt.db` directly, respecting SQLite `PRAGMA locking_mode = EXCLUSIVE`. Use `--offline` only when `monarr-bt serve` is stopped.

### 5.2 Remote HITL Approvals & Security Guarantees
- **Auth-before-parse & Scope Enforcement:** HTTP requests presenting `Bearer cap1.<...>` are cryptographically verified before reading/parsing request bodies and checked against both `InMemoryRevocationChecker` and SQLite KV (`capmail:revoked:{token_id}` + parent cascade). Scopes convert into `McpCallerPolicy` enforcing `allowed_tools`, `allow_destructive`, canonical `allowed_download_roots`, and `require_remote_hitl`.
- **Tamper-Locked `[capmail]` Config:** MCP `monarr_config_patch` refuses weakening `capmail.enabled` (`true` -> `false`), modifying/clearing `trusted_approvers`, disabling `require_remote_approval_for_destructive` or `require_webauthn_for_approval`, or enabling `allow_private_endpoints`. `muddle_capability_token_json` is always redacted to `"[REDACTED]"`.
- **Cryptographic HITL (`A2aApprovalDecision`):** When remote HITL is required, destructive calls return a `Pending` payload with `approval_id` and canonical `args_sha256` without mutating state, and dispatch `SemanticCard::A2aApprovalRequest` over SSRF-safe HTTPS (`PublicOnlyDnsResolver`, PoW `<= 22` bits). Signed `A2aApprovalDecision` cards submitted to `POST /api/v1/capmail/approvals/decision` verify pinned `trusted_approvers` Ed25519 keys, optional WebAuthn requirement, expiry, `args_sha256`, `requesting_token_id`, and single-use consumption (`409 approval_already_consumed` on replay). `"deny_and_revoke"` immediately revokes the requesting capability token.
- **EventBus Alert Bridge:** Subscribes to `GuardianAction`, `ReleaseBlocklisted`, `TransferCompleted`, and failed/degraded `ModuleStateChanged` events, redacts URLs/passkeys with `redact_embedded_urls`, applies per-`(event_kind, subject_key)` cooldown (`alert_cooldown_secs`), and sends `SemanticCard::Markdown`.

---

## 6. HTTP Endpoints

| Method & Path | Auth | Purpose |
|---|---|---|
| `GET /healthz` | Public | Liveness & safety check (`db`, engine alive, `public_discovery_compiled == false`). Returns `200` or `503`. |
| `GET /metrics` | Bearer (`<hex>` or `cap1.` w/ `read`) | Bounded OpenMetrics text exposition including CAPMail counters (zero secrets). |
| `POST /mcp` | Bearer (`<hex>` or `cap1.` w/ `mcp`) | Streamable JSON-RPC 2.0 MCP endpoint (`2 MiB` max payload). |
| `GET /api/v1/status` | Bearer (`<hex>` or `cap1.` w/ `read`) | Daemon status snapshot (`wire_user_agent`, `wire_peer_id_prefix`, `qbit_compat`, `capmail`). |
| `GET /api/v1/doctor` | Bearer (`<hex>` or `cap1.` w/ `read`) | Compliance & health diagnostics (`capmail_key_permissions`, `capmail_boundary`, `qbit_compat_boundary`). |
| `GET /api/v1/capmail/status` | Bearer (`<hex>` or `cap1.` w/ `read`) | CAPMail identity, policy summary, alert delivery health, and counters. |
| `POST /api/v1/capmail/revoke` | Operator / Admin (`<hex>` or `cap1.` w/ `admin`/`*`) | Revoke a capability `token_id` persistently (`64 KiB` max payload). |
| `POST /api/v1/capmail/approvals/decision` | Trusted Approver Ed25519 Signature | Submit signed `SemanticCard::A2aApprovalDecision` (`64 KiB` max payload). |
| `/api/v2/*` | `[qbit]` `SID` cookie or Bearer | Optional qBittorrent Web API v2 compatibility (`[qbit].enabled = true`) for Sonarr/Radarr/`cross-seed`. |

---

## 7. Deployment (Docker & systemd)

Reference deployment manifests live under `deploy/monarr-bt/`:
- `deploy/monarr-bt/Dockerfile` — Multi-stage static musl build (`rust:1.88-alpine` -> `alpine:3.21` non-root `USER 1000:1000`, `MONARR_BT_HTTP_PORT=8790` `/healthz` healthcheck, static linkage verified with `readelf -d`).
- `deploy/monarr-bt/docker-compose.yml` — Hardened standalone stack (`mem_limit: 256m`, `read_only: true`, `cap_drop: [ALL]`, `stop_grace_period: 20s`, `127.0.0.1:${MONARR_BT_HTTP_PORT:-8790}:8790`).
- `deploy/monarr-bt/monarr-bt.service` — Hardened `systemd` unit (`ProtectSystem=strict`, `NoNewPrivileges=yes`, `MemoryMax=256M`, `TimeoutStopSec=15`).
- `deploy/monarr-bt/monarr-bt.example.toml` — Clean standalone TOML configuration reference matching `monarr-bt init` (`deployment_mode = "local"`, `use_default_strict_whitelist = true`, compile-time wire identity comments, and commented `[qbit]` / fail-closed `[capmail]` sections).

### Release Roadmap & Upgrading Without Ghost Peers (`monarr-bt v0.2.0` GA)

- **Tiered Release Status:** `0.1.x` (`Monarr/0.1.0` / `-MN0100-`, pre-release) completed initial interop and soak validation -> **`0.2.0` (`monarr-bt-v0.2.0`, `Monarr/0.2.0` / `-MN0200-`) is shipped as GA** with adaptive host-memory pressure scaling (`classify_memory_pressure`), Linux musl `mimalloc`, sparse peer bitfield byte-skipping, slashless proxy URL fail-closed checks, and optional remote-only CAPMail v0.1 -> `1.0.0` (`Monarr/1.0.0` / `-MN1000-`) targets strict-whitelist Gazelle/Ocelot trackers. See [TRACKER_COMPLIANCE.md](TRACKER_COMPLIANCE.md#7-tiered-release--whitelisting-roadmap).
- **Zero-Ghost-Peer Upgrade (`monarr-bt-v0.2.0`):** Always stop `monarr-bt` gracefully (`systemctl stop monarr-bt` or `docker compose stop -t 20 monarr-bt`) so `event=stopped` (`numwant=0`) flushes before replacing the binary/image (`ghcr.io/getmonarr/monarr-bt:v0.2.0`), verify `SHA256SUMS.txt` / `cosign` / `gh attestation verify monarr-bt-v0.2.0-x86_64-unknown-linux-musl.tar.gz --owner getmonarr`, run `monarr-bt verify-config`, restart, and confirm `monarr-bt doctor` reports `ok: true`.

### Docker Compose Quickstart
```bash
mkdir -p config downloads
chmod 0700 config
docker compose -f deploy/monarr-bt/docker-compose.yml run --rm --entrypoint /usr/local/bin/monarr-bt monarr-bt init --dir /config
docker compose -f deploy/monarr-bt/docker-compose.yml up -d --build
```

### systemd Quickstart
```bash
sudo useradd --system --home-dir /var/lib/monarr-bt --shell /usr/sbin/nologin monarr-bt
sudo install -d -o monarr-bt -g monarr-bt -m 0700 /etc/monarr-bt /var/lib/monarr-bt /srv/downloads
sudo -u monarr-bt /usr/local/bin/monarr-bt init --dir /var/lib/monarr-bt
sudo mv /var/lib/monarr-bt/monarr-bt.toml /etc/monarr-bt/monarr-bt.toml
sudo install -m 0644 deploy/monarr-bt/monarr-bt.service /etc/systemd/system/monarr-bt.service
sudo systemctl daemon-reload
sudo systemctl enable --now monarr-bt
```
