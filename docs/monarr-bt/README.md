# `monarr-bt` Standalone Private-Tracker Daemon & MCP Server

`monarr-bt` is a single-binary, pure-Rust BitTorrent daemon (`#![forbid(unsafe_code)]`, zero Node.js) built strictly for private trackers (`bt-public-discovery` compiled out by default; `PUBLIC_DISCOVERY_COMPILED == false`) with an embedded **Model Context Protocol (MCP)** server over `stdio` and authenticated HTTP (`POST /mcp`).

For tracker-staff protocol verification details, see [TRACKER_COMPLIANCE.md](TRACKER_COMPLIANCE.md).

---

## 1. Operator Quickstart

### 1.1 Initialize Config & Directories
```bash
monarr-bt init --dir ./monarr-bt-data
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
| **Compile-time discovery removal** | `PUBLIC_DISCOVERY_COMPILED == false` | DHT, PEX, LSD, `ut_metadata` (magnets), and HTTP WebSeeds are compiled out (`default-features = false`). Startup refuses to run if compiled with `bt-public-discovery`. |
| **Private-only torrent admission** | `[daemon].require_private_torrents = true` | Rejects `magnet:` links and any `.torrent` lacking `info.private == 1` (`MonarrError::Policy`). |
| **Strict tracker mode** | `[bt].private_tracker_mode = "always_strict"` | Disables public discovery engine-wide and clears BEP-10 on all handshakes. |
| **Strict-whitelist interlock** | `[bt].use_default_strict_whitelist = false` (opt-in; full Monarr `BtNativeConfig` defaults `true`) | Opt-in built-in blocklist for `broadcasthe.net`, `landof.tv`, and `passthepopcorn.me` (exempted via `[bt].approved_private_trackers`). Set `use_default_strict_whitelist = true` to enforce it in standalone mode. |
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

## 4. HTTP Endpoints

| Method & Path | Auth | Purpose |
|---|---|---|
| `GET /healthz` | Public | Liveness & safety check (`db`, engine alive, `public_discovery_compiled == false`). Returns `200` or `503`. |
| `GET /metrics` | Bearer token (when configured) | Bounded OpenMetrics text exposition (zero secrets). |
| `POST /mcp` | Bearer token (when configured) | Streamable JSON-RPC 2.0 MCP endpoint (`2 MiB` max payload). |
| `GET /api/v1/status` | Bearer token (when configured) | Daemon status snapshot for `monarr-bt status`. |
| `GET /api/v1/doctor` | Bearer token (when configured) | Compliance & health diagnostics for `monarr-bt doctor`. |

---

## 5. Deployment (Docker & systemd)

Reference deployment manifests live under `deploy/monarr-bt/`:
- `deploy/monarr-bt/Dockerfile` — Multi-stage static musl build (`rust:1.85-alpine` -> `alpine:3.21` non-root `USER 1000:1000`, `/healthz` healthcheck).
- `deploy/monarr-bt/docker-compose.yml` — Hardened standalone stack (`mem_limit: 256m`, `read_only: true`, `cap_drop: [ALL]`, `127.0.0.1:8790:8790`).
- `deploy/monarr-bt/monarr-bt.service` — Hardened `systemd` unit (`ProtectSystem=strict`, `NoNewPrivileges=yes`, `MemoryMax=256M`, `TimeoutStopSec=15`).
- `deploy/monarr-bt/monarr-bt.example.toml` — Clean standalone TOML configuration reference matching `monarr-bt init`.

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
