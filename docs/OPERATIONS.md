# Monarr Day-0 & Day-2 Operations Runbook

This guide codifies production bootstrap, credential custody, health and metrics probing, online database backups under `EXCLUSIVE` SQLite locking, zero-disruption drain upgrades, rollback recovery, and repository branch governance for **Monarr** (`monarr`).

---

## 1. Day-0 Bootstrap & Credential Custody

### First-Boot `bootstrap.token` & `SecretVault`

For the first sign-in choose **Admin token**. Keep the token private. After creating an admin account, check that you can sign in with **Password** or a linked **Plex** account in a separate private browser window before restarting.

1. **Docker / Compose (`Dockerfile`, `docker-compose.yml`):**
   - On first start without `MONARR_AUTH_TOKEN`, `docker-entrypoint.sh` generates a 256-bit CSPRNG hex token at `/config/bootstrap.token` (`0600`) and writes `/config/monarr.toml` (`0600`) plus `/config/vault.key` (`0600`).
   - All pre-`setpriv` entrypoint operations reject symlinks inside `/config` (`[ -L "$path" ]`), enforce `chown -h` and `set -C` (`noclobber`), and use unpredictable `mktemp -d /tmp/monarr-bootstrap.XXXXXX` directories when `/config` is mounted read-only.
   - With default Compose mounts the file is `./config/bootstrap.token` on the host. Docker only reads `MONARR_AUTH_TOKEN` when creating `monarr.toml`. Changing that environment variable leaves an existing configuration untouched.
2. **Bare-Metal / `systemd` (`deploy/monarr.service`):**
   - Generate `/etc/monarr/monarr.toml` and anchor `./monarr-data` to an absolute `/var/lib/monarr` `data_dir` so CLI maintenance commands (`db backup`, `drain`) locate `/var/lib/monarr/monarr.db.cli.sock` regardless of the operator's shell `cwd`:
     ```bash
     sudo -u monarr /usr/local/bin/monarr init-config --output /var/lib/monarr/monarr.toml
     sudo -u monarr sed -i 's|\./monarr-data|/var/lib/monarr|g' /var/lib/monarr/monarr.toml
     sudo install -m 0640 -o root -g monarr /var/lib/monarr/monarr.toml /etc/monarr/monarr.toml
     sudo rm -f /var/lib/monarr/monarr.toml
     ```
   - With no accounts, configured sign-in token or access bypass, `monarr serve` creates `<data_dir>/bootstrap.token` (`0600`) and logs its path. New installations can resume setup with the same file if only requesters or admins without a usable sign-in exist. On the first restart with an admin who can sign in, Monarr retires that setup token. A leftover file alone cannot restore access to an existing account database.
   - Remote HTTP `/mcp` (`[web].enable_mcp_http = false`, `[mcp].enable_http = false`) and MCP write mutations (`[mcp].read_only = true`) default to **off / read-only** across both bare-metal and Docker.

### Keeping a replacement sign-in token

Changing the sign-in token in **Vault** takes effect immediately. Save the new value privately and update connected apps. If the button says **Replace until restart**, the startup configuration will take precedence again. To keep the replacement, save the actual token in Vault first. In the active `monarr.toml`, set `auth_token = "${secret:web.auth_token}"` inside the existing `[web]` section before restarting. The reference belongs in the configuration file. Use the actual token to sign in.

If you administer an older installation with users and no working sign-in, set a fresh, private `web.auth_token` in the protected configuration and restart. Keep the database and vault key intact.

### Vault Master Key & Kubernetes `Secret` Volume Mounts
- **Default local key (`<data_dir>/.vault.key`):** Created automatically with `O_NOFOLLOW` and strict `0600` ownership.
- **Explicit key path (`MONARR_VAULT_KEY_FILE` / `--key-file`):** Supports Kubernetes projected `Secret` mounts (e.g. `MONARR_VAULT_KEY_FILE=/run/secrets/monarr/vault.key` where `vault.key -> ..data/vault.key`), verifying that the canonical target is a regular file owned by `root` (`uid 0`) or the Monarr process UID with no group-write or world permissions (`mode & 0o027 == 0`, permitting `0400`, `0440`, and `0600`).
- **Fail-closed `${secret:*}` resolution:** Any `${secret:*}` placeholder on an inbound authentication boundary (`web.auth_token`, `mcp.auth_token`, `web.*_compat_api_key`, `web.torznab_api_key`, `web.usenet_compat.api_key`, `crossseed.webhook_secret`) that cannot be decrypted aborts startup before binding TCP rather than degrading to unauthenticated mode.

### Optional Container Media Helpers (`MONARR_MEDIA_TOOLS`)
- The base `ghcr.io/getmonarr/monarr` image includes `ffmpeg` and `ffprobe` with zero Node.js or Python runtime dependencies.
- Operators using `media_feeds` / YouTube TV channel acquisition can build the SHA-256-pinned media helper layer (`yt-dlp 2026.12.12` + `deno v2.7.4`) directly from `Dockerfile`:
  ```bash
  MONARR_MEDIA_TOOLS=true docker compose build monarr
  ```
- For local `whisper.cpp` subtitle generation (`media_subtitles`), mount a read-only `whisper-cli` binary and model directory (`MONARR_WHISPER_MODELS=/opt/monarr-models`).

### Reverse-Proxy Hardening
- Keep `docker-compose.yml` bound to `127.0.0.1:8787` on the host and terminate TLS at your reverse proxy (Caddy, Nginx, or Traefik).
- Set `[web].allowed_hosts = ["monarr.example.com"]`, `[web].cookie_secure = true`, and `[web].trusted_proxy_hops = 1` in `monarr.toml`.
- Forward WebSocket upgrades on `/ws/events` and disable response buffering on `/media/hls/*` and `/livetv/*` streaming routes.
- Note: Monarr automatically blocks tokenless loopback bootstrap and `auth_bypass_local_lan` whenever proxy-forwarding headers (`X-Forwarded-For`, `Forwarded`, `X-Real-IP`, `CF-Connecting-IP`) are present.

---

## 2. Health Probes, Structured Logs & Least-Privilege Metrics

| Endpoint | Auth Required | Purpose & Semantics |
|---|---|---|
| `GET /livez` | None | Process listener liveness (`200 ok` whenever the HTTP server loop is alive). Use for Kubernetes `livenessProbe`. |
| `GET /readyz` | None | Drain- and database-aware readiness (`200 {"status":"ok"}` when serving; `503 Service Unavailable` when draining/shutting down or when SQLite/control plane is unhealthy). Use for Docker `HEALTHCHECK`, Kubernetes `readinessProbe`, and load balancers. |
| `GET /api/v1/status` | Admin or LAN policy | Detailed runtime telemetry (`git_sha`, `compiled_modules`, `running_modules`, `runtime_mutations_locked`, client reachability, writer fences). |
| `GET /api/v1/metrics` | Scoped `dashboard_token_sha256` or Admin | OpenMetrics / Prometheus scrape endpoint (`monarr_runtime_up`, `monarr_db_up`, `monarr_client_reachable`, `monarr_client_vpn_healthy`, `monarr_guardian_holds_total`, `monarr_storage_free_bytes`, HTTP request/status counters, transfer/job gauges). |

### Least-Privilege Prometheus Scraping (`dashboard_token_sha256`)
Never give Prometheus or external dashboards the master admin `[web].auth_token`. Mint a dedicated read-only dashboard bearer token (`monarr_dash_<64_lowercase_hex>`) and store only its SHA-256 hex digest in `monarr.toml`:

```bash
# 1. Mint a read-only scrape token (give ONLY this bearer token to Prometheus)
DASH_SECRET="monarr_dash_$(od -An -tx1 -N32 /dev/urandom | tr -d ' \n')"
printf 'Prometheus bearer_token: %s\n' "$DASH_SECRET"

# 2. Compute SHA-256 for [web].dashboard_token_sha256 in monarr.toml
printf '%s' "$DASH_SECRET" | shasum -a 256 | awk '{print "dashboard_token_sha256 = \"" $1 "\""}'
```

`Bearer monarr_dash_...` authorizes strictly `GET /api/v1/metrics` and `GET /api/v1/dashboard/health` (returning `403 Forbidden` on every other route).

### Structured Logging
Set `log_json = true` and `log_level = "info"` under `[general]` in `monarr.toml` (or override filter directives via `RUST_LOG=info,monarr_clients=debug`) to emit single-line structured JSON logs with automatic URL passkey/token redaction.

---

## 3. Online Database Backups & Sealed Snapshots

Monarr opens `monarr.db` with `PRAGMA locking_mode = EXCLUSIVE` and `PRAGMA synchronous = FULL`. While `monarr serve` is running, direct third-party `sqlite3` opens will fail with `SQLITE_BUSY` by design.

### Online Maintenance via `.cli.sock` (Zero Downtime)
Same-UID `monarr` CLI commands automatically proxy over the `0600` Unix domain socket `<data_dir>/monarr.db.cli.sock` held by the running daemon:

```bash
# Docker online compacted VACUUM INTO backup (mode 0600, verified atomic write)
docker exec monarr monarr db backup /config/backups/monarr-$(date -u +%Y%m%dT%H%M%SZ).db

# Bare-metal / systemd online backup & integrity check (with absolute data_dir = "/var/lib/monarr" in /etc/monarr/monarr.toml)
sudo -u monarr monarr --config /etc/monarr/monarr.toml db check
sudo -u monarr monarr --config /etc/monarr/monarr.toml db checkpoint
sudo -u monarr monarr --config /etc/monarr/monarr.toml db backup /var/lib/monarr/backups/monarr.db
```

### Offline Full-State Sealed Snapshots (`monarr db snapshot`)
When `monarr serve` is stopped (and `-wal` / `-shm` sidecars have truncated cleanly), `monarr db snapshot` captures `monarr.db`, `telemetry.db` (when present), and an AES-256-GCM-sealed `config.sealed.json` bound to `vault.key` and the database SHA-256 digest:

```bash
sudo systemctl stop monarr.service
sudo -u monarr monarr --config /etc/monarr/monarr.toml db snapshot \
  --output /var/lib/monarr/snapshots/pre-upgrade-$(date -u +%Y%m%d) \
  --key-file /var/lib/monarr/.vault.key
```

---

## 4. Upgrade and rollback

Prepare the new release before stopping Monarr. Allow time for a restart. The companion `qbittorrent-nox` runs separately, but streams and other work served by Monarr can stop during an upgrade. For a remote container or NAS, see the [release scripts](../scripts/release/README.md).

### Step 1 — Verify Idle / Drain State Before Stopping
Wait for active HLS/LiveTV/Plex streams, `/api/v1/library/cleanup` file deletions, post-processing jobs, and feed downloads to finish:

```bash
# Docker
docker exec monarr monarr drain --wait --timeout-secs 1200

# Bare-metal / systemd
sudo -u monarr monarr --config /etc/monarr/monarr.toml drain --wait --timeout-secs 1200
```

While draining, `GET /readyz` returns `503 Service Unavailable` (`{"status":"draining"}`) while `GET /livez` remains `200 ok`.

### Step 2 — Back up and keep the running version

For Docker Compose, keep the exact image used by the running container. The tag used to install it may now point to a different build. If you already have a `monarr:prev` rollback image you need to keep, give it a separate tag first.

```bash
docker exec monarr monarr db backup /config/backups/pre-upgrade.db
docker tag "$(docker inspect --format '{{.Image}}' monarr)" monarr:prev
```

Choose a release image, then pull or build it while the old version is still available. Keep the candidate tag distinct from `monarr:prev`. For a system service, retain the previous executable and configuration alongside the backup.

### Step 3 — Stop, check both databases and start the chosen version

- Run `docker compose stop monarr`. The 25-second container grace period gives Monarr time to stop workers and finish accepted writes. Monarr checks and closes `monarr.db` and `telemetry.db` before it confirms that both are closed.
- Before replacing files, check the service exit status and the data directory under `/config`. A database shutdown error returns a nonzero exit status. If the stop was interrupted, or a `-wal`, `-shm` or `-journal` file remains beside either database, pause the upgrade. Preserve each database with its companion files. Deleting a journal can lose recent changes.
- Set `MONARR_IMAGE` to the verified local tag or digest for the candidate. Start that image using the same Compose project and data mount. For a system service, stop the service, perform the same database checks, install the candidate executable and start the service.
  ```bash
  MONARR_IMAGE="${MONARR_IMAGE:?Set MONARR_IMAGE to the chosen local image}" docker compose up -d --no-build --pull never monarr
  ```
- On startup, before upgrading an existing, versioned SQLite database, Monarr stages a fresh snapshot, runs SQLite `quick_check`, and verifies the source schema version. The file `monarr.db.pre-migrate-v<cur>-to-v<target>.bak` holds the latest rollback point for that version pair. On Unix the new file has mode `0600`.
- Repeating an upgrade after a rollback preserves the previous file as `monarr.db.pre-migrate-v<cur>-to-v<target>.previous.bak` before replacing the standard file. Monarr keeps two snapshots per version pair. Archive older snapshots separately before retrying and keep room for one fresh staging copy. If the filesystem cannot hardlink the previous file, migration stops. Move that file to separate backup storage while Monarr is stopped, verify the copy, then retry. Record the backup path from the startup log for this upgrade.
- Wait for the service to become ready. Use the configured host port if it differs from 8787.
  ```bash
  curl -fsS http://127.0.0.1:8787/readyz
  docker exec monarr monarr status
  ```

### Step 4 — Rollback Procedure
1. **Same-schema rollback** (no DB migration ran): stop the candidate container/service, restore `monarr:prev` (or `/usr/local/bin/monarr.prev`), and start `monarr`.
2. **Cross-migration rollback**: Monarr refuses to open a database whose `MAX(schema_migrations.version)` exceeds the binary's `LATEST_SCHEMA_VERSION` (fail-closed against forward-schema corruption). To roll back across a schema migration:
   - Stop Monarr with `docker compose stop monarr`. Locate the host directory mounted at `/config` (default `./config`). Check both databases and any companion files as in Step 3. Resolve an incomplete shutdown before restoring.
   - Save the current database separately. Copy the exact pre-migration `.bak` recorded for this upgrade to `monarr.db`, preserving file ownership and permissions. The restore discards changes made since that snapshot. Use a `.previous.bak` only when deliberately returning to an earlier attempt.
   - Restart the previous image with `MONARR_IMAGE=monarr:prev docker compose up -d --no-build --pull never monarr` and verify readiness and library contents.

---

## 5. Release Verification & Repository Governance

### Cryptographic Verification of Tagged Releases
Every `v*` tag triggers `.github/workflows/release.yml`, publishing multi-arch archives, CycloneDX and SPDX SBOMs, keyless Sigstore Cosign signatures, SLSA v1 build provenance attestations, and multi-arch (`linux/amd64`, `linux/arm64`) `ghcr.io/getmonarr/monarr` images:

```bash
sha256sum -c SHA256SUMS.txt

cosign verify-blob --bundle SHA256SUMS.txt.sigstore.json \
  --certificate-identity-regexp "^https://github.com/getmonarr/monarr/" \
  --certificate-oidc-issuer "https://token.actions.githubusercontent.com" \
  SHA256SUMS.txt

gh attestation verify monarr-v0.1.3-x86_64-unknown-linux-musl.tar.gz --owner getmonarr
```

### Enforcing Non-Bypassable `main` Branch Rulesets (`REL-C5`)
GitHub Actions skips `push` workflows whenever the pushed `HEAD` commit message contains `[skip ci]`. To guarantee that neither `Privacy & Security Guard` (`privacy-security-guard.yml`) nor `Workspace CI` (`ci.yml`) can ever be bypassed on `main`, apply the repository ruleset below with admin credentials:

```bash
gh api --method POST repos/getmonarr/monarr/rulesets --input - <<'JSON'
{
  "name": "main-non-bypassable-release-gates",
  "target": "branch",
  "enforcement": "active",
  "conditions": {
    "ref_name": {
      "include": ["~DEFAULT_BRANCH"],
      "exclude": []
    }
  },
  "rules": [
    { "type": "deletion" },
    { "type": "non_fast_forward" },
    {
      "type": "pull_request",
      "parameters": {
        "dismiss_stale_reviews_on_push": true,
        "require_code_owner_review": false,
        "require_last_push_approval": false,
        "required_approving_review_count": 0,
        "required_review_thread_resolution": true
      }
    },
    {
      "type": "required_status_checks",
      "parameters": {
        "strict_required_status_checks_policy": true,
        "do_not_enforce_on_create": false,
        "required_status_checks": [
          { "context": "Gitleaks & Tracked Leak Guard" },
          { "context": "Fmt, Clippy, Docs Parity & Lean Feature Matrix" },
          { "context": "Workspace, UI Host, Guardian & Chaos Tests" },
          { "context": "Supply-Chain Policy (cargo-deny across all lockfiles)" },
          { "context": "Embedded WASM UI Build & Bundle Budget Gate" },
          { "context": "Headless Browser CSP & Viewport Smoke" },
          { "context": "Static Musl Build & Link (x86_64-unknown-linux-musl)" },
          { "context": "Static Musl Build & Link (aarch64-unknown-linux-musl)" },
          { "context": "Clean-Context Docker Buildx & Entrypoint Verification" }
        ]
      }
    }
  ]
}
JSON
```

With required status checks active on `main`, any commit carrying `[skip ci]` leaves the required checks in `Expected` state and is mechanically blocked from merging.

## Mycelium verification in an isolated installation

Keep `[modules].swarm = false` in production. The current backend can stage a
paused private transfer. It cannot connect to peers, automatically publish a
release, or collect live proofs of seeding. A successful local preview, staging
operation, or database health check provides no evidence of a live transfer.

Use a separate test data directory with the module enabled. The CLI opens its own
runtime and requires exclusive access to the databases. Stop the test daemon before
running it. Use `monarr mycelium doctor` to check both databases and
`monarr mycelium status --json` to inspect enrollment. Commands preview by
default. Supply `--execute` to apply a mutation. Cryo-Freeze requires an explicit
`--enable` or `--disable`. The HTTP routes require a verified administrator.
LAN bypass alone grants no access.

For genesis enrollment, provide the base64 PKCS#8 node key through
`monarr secrets set swarm.node_ed25519_pkcs8 --from-stdin`. Keep the root key
offline. Obtain the network identifier independently of the enrollment file.
Pass the signed standing lease on stdin to
`monarr mycelium invite --token-stdin --membership membership.json --swarm-id "$SWARM_ID"`.
Use a fresh input stream when applying the preview. The JSON file contains
`genesis`, `certificate`, and `subnet_attestations`. The last field is an array of
`SigEnvelope` objects for domain `monarr.swarm.subnet_attestation.v1` and the
pinned network. Each witness signs the same `lease_id`, `member_cert_id` and
`subnet` prefix. A prefix is encoded as `{"V4":[8,8,8]}` for an IPv4 /24 or
`{"V6":[8193,4860,4860]}` for an IPv6 /48. The adaptive quorum excludes the
sponsor and cluster anchor. Renew leases without these attestations before using
membership operations. A signed adoption also requires a fresh lease.

For hosted voucher tests, set `MONARR_SWARM_BILLING_ORIGIN` to the trusted
HTTPS origin and provision a dedicated mailbox token with the `billing.redeem`
scope using `monarr secrets set swarm.billing_token --from-stdin`. Preview via
`monarr mycelium voucher redeem --voucher-stdin`. Never put bearer values in
command arguments. If the service may have committed a redemption before a
connection failure, check mailbox entitlement before retrying. The local annual
allowance stays reserved until reconciliation.
