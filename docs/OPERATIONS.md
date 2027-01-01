# Run and maintain Monarr

[Documentation](README.md) · [Install Monarr](../README.md) · [Configuration example](../monarr.example.toml) · [Security policy](../SECURITY.md)

| Task | Start here |
| --- | --- |
| Sign in for the first time or recover access | [First sign-in](#first-sign-in) · [Replace a token](#keeping-a-replacement-sign-in-token) |
| Choose an image or retire old helper programs | [Migration checklist](#upgrading-the-runtime) · [Dependency check](#check-your-dependencies) · [Single-executable image](#single-executable-image) |
| Diagnose an unhealthy container | [Readiness and logs](#2-health-probes-structured-logs--least-privilege-metrics) |
| Protect the database and configuration | [Online backup or offline snapshot](#3-online-database-backups--sealed-snapshots) |
| Replace a running version | [Verify the release](#5-release-verification--repository-governance) · [Upgrade and rollback](#4-upgrade-and-rollback) |
| Test private sharing away from production | [Isolated Mycelium installation](#mycelium-verification-in-an-isolated-installation) |

Examples use the repository’s [Compose service](../docker-compose.yml) or [systemd unit](../deploy/monarr.service). **Match the daemon’s user and configuration** for local commands. Replace `1000:1000` in Compose examples with your actual `PUID:PGID`. Use the same Compose files, environment and project name that started the service.

## 1. Day-0 Bootstrap & Credential Custody

### First sign-in

Open [the local dashboard](http://127.0.0.1:8787) on the server host. Choose **Admin token**. Read the token privately from the correct location below. After creating an administrator, test **Password** or linked **Plex** sign-in in a separate private window before restarting.

| Installation | Default token location | What happens on restart |
| --- | --- | --- |
| Docker Compose | `./config/bootstrap.token` on the host, mounted at `/config/bootstrap.token` | The generated configuration stores the token. It remains valid until you change it. If you supplied `MONARR_AUTH_TOKEN` at initial setup, use that value. |
| Native example | `./monarr-data/bootstrap.token` relative to the working directory | Setup can resume until an administrator has a usable login. Monarr retires the setup token on the next restart after that. |
| Bundled systemd unit | `/var/lib/monarr/bootstrap.token` | Same lifecycle as the native example. |

The [container entrypoint](../bin/monarr/src/container.rs) drops privileges before creating credentials. With a fresh writable configuration directory it creates private files (mode `0600`) for `monarr.toml`, `vault.key` and, if needed, a random 256-bit token. It rejects symlinks at managed paths. Creating a missing configuration can reuse an existing private token file. Changing `MONARR_AUTH_TOKEN` leaves an existing configuration untouched. Keep the configuration and token files out of source control.

Native setup generates a token when no working administrator, configured token or access bypass is available on a new installation. The server logs the path. A leftover token file alone cannot restore access to an existing account database. Both installation types start with HTTP MCP disabled and MCP writes blocked. See [agent access](MCP_AND_API_AGENT_GUIDE.md) before enabling either.

### Prepare a new systemd installation

Follow the [unit’s installation steps](../deploy/monarr.service) to create the service account and directories first. Use absolute paths so the service and CLI always open the same database. Run this example only for a new installation.

```bash
sudo -u monarr /usr/local/bin/monarr init-config --output /var/lib/monarr/monarr.toml
sudo -u monarr sed -i 's|\./monarr-data|/var/lib/monarr|g' /var/lib/monarr/monarr.toml
sudo install -m 0640 -o root -g monarr /var/lib/monarr/monarr.toml /etc/monarr/monarr.toml
```

Use `/etc/monarr/monarr.toml` for subsequent edits. Remove the temporary example in `/var/lib/monarr` after verifying the installed copy. Review the unit’s `ReadWritePaths` if downloads or media live outside `/data` or the service state directory.

### Keeping a replacement sign-in token

Changing the sign-in token in **Vault** takes effect immediately. Save the new value privately and update connected apps. If the button says **Replace until restart**, the startup configuration will take precedence again. To keep the replacement, save the actual token in Vault first. In the active `monarr.toml`, set `auth_token = "${secret:web.auth_token}"` inside the existing `[web]` section before restarting. The reference belongs in the configuration file. Use the actual token to sign in.

If you administer an older installation with users and no working sign-in, set a fresh, private `web.auth_token` in the protected configuration and restart. Keep the database and vault key intact.

### Store the vault key

Keep a protected backup of the key separately from your database backups. Docker uses `/config/vault.key`. The native default has a leading dot. See [key handling](../SECURITY.md) before changing mounts.

- **Default local key (`<data_dir>/.vault.key`):** Created automatically with `O_NOFOLLOW` and strict `0600` ownership.
- **Explicit key path (`MONARR_VAULT_KEY_FILE` / `--key-file`):** Supports Kubernetes projected `Secret` mounts (e.g. `MONARR_VAULT_KEY_FILE=/run/secrets/monarr/vault.key` where `vault.key -> ..data/vault.key`), verifying that the canonical target is a regular file owned by `root` (`uid 0`) or the Monarr process UID with no group-write or world permissions (`mode & 0o027 == 0`, permitting `0400`, `0440`, and `0600`).
- **Fail-closed `${secret:*}` resolution:** Any `${secret:*}` placeholder on an inbound authentication boundary (`web.auth_token`, `mcp.auth_token`, `web.*_compat_api_key`, `web.torznab_api_key`, `web.usenet_compat.api_key`, `crossseed.webhook_secret`) that cannot be decrypted aborts startup before binding TCP rather than degrading to unauthenticated mode.

### Container startup and isolation

When Monarr is Linux PID 1 it forwards shutdown signals to its child, reaps exited children and returns the main process status. Rebuild daemon and Usenet worker images to use this supervisor. Keep the Compose KILL capability when the child drops privileges.

Usenet uses `monarr-archive` and `monarr-par2` as internal selectors. Native Linux isolation needs working Landlock and seccomp on a supported architecture. For hosts without this support, `MONARR_USENET_SANDBOX=true` adds Bubblewrap at build time. It requires user namespaces. macOS uses `sandbox-exec`. You can also run the [separate networkless worker](../docker-compose.usenet.yml). Inspect [processing readiness](USENET_AND_RUNTIME_PLAN.md) before enabling live repairs.

Custom Usenet completion hooks run an operator-supplied program. They use Bubblewrap on Linux even when native isolation is available for archives. If you use these hooks, build the standard image with `MONARR_USENET_SANDBOX=true` and verify user namespace support. Leave the hooks disabled in the single-executable image.

### Upgrading the runtime

1. Rebuild the daemon and any Usenet worker from the same revision. Remove `MONARR_USENET_TOOLS`. Old archive and PAR2 executable selectors migrate to the built-in workers. Verify the actual isolation mode before releasing held jobs.
2. Remove `MONARR_WHISPER_CLI` and old helper executables from the model bundle. A stale executable override holds speech jobs. Keep compatible weights. Review [subtitle sync settings](NATIVE_SUBTITLE_SYNC.md), particularly the opt-in for audio matching.
3. Reconcile any pending [Calibre deliveries](NATIVE_CALIBRE.md) before switching to server uploads. Local catalog access remains read-only. Check [FFmpeg coverage](NATIVE_MEDIA.md#before-removing-ffmpeg) before omitting the package.
4. Keep existing qBittorrent and [Transmission routes](TRANSMISSION_INTEGRATION.md). A configured host VPN can use [live interface checks](QBITTORRENT_INTEGRATION.md#using-an-existing-host-vpn). Gluetun remains available for the isolated container topology.
5. For optional services, review [direct feeds](NATIVE_INDEXERS.md), [built-in diagnosis](NATIVE_ASSISTANT.md) and [local schedule review](RUST_CONSOLIDATION.md#local-schedule-review). Changing diagnosis backend requires a restart. External providers remain explicitly selectable.

### Check your dependencies

Run the command for your installation. It inventories the settings file and the environment of this process. Check the live routing endpoint separately for saved overrides.

```sh
# Compose
docker compose exec --user 1000:1000 monarr /usr/local/bin/monarr helper-check

# Native
monarr --config /path/to/monarr.toml helper-check
```

- `runtime.compiled` shows the features built into this executable. `runtime.file_config` shows what the settings file requests, including counts for qBittorrent and Transmission and any optional worker, browser, diagnosis or schedule integrations. To check connected clients and saved routes, use the running daemon’s authenticated `GET /api/v1/transfers/routing` or run `monarr --config /path/to/monarr.toml bt-route` with the daemon stopped. The routing report can contain private tracker names.
- `runtime.retired_executables` lists programs Monarr no longer launches. The older `helpers` array remains available. Its FFprobe and PAR2 entries stay disabled. The FFmpeg slot reflects the first enabled group in the order below. A missing executable does not disable native operations.
- `runtime.ffmpeg` checks each enabled group separately. Playback, transcode and integrity use `mediaserver.ffmpeg_bin`, Live TV uses `arr.live_tv.ffmpeg_bin` and speech checks for feeds use `arr.feeds.ffmpeg_bin`. The command can run `-version` and hash each distinct setting once. Use a trusted configuration file.
- `runtime.compiled.speech_metal` shows whether the executable contains the Apple Silicon speech backend. `runtime.environment.speech_backend` reports `auto`, `cpu`, `metal` or `invalid` for an unsupported value. This check does not initialize the GPU. Use the [caption workflow](SPEECH_BENCHMARK.md#check-the-caption-workflow) with `--backend metal` to verify a device.
- `runtime.environment` reports whether the current process has `MONARR_CAPTION_FFMPEG`, `MONARR_WHISPER_MODELS` or `MONARR_WHISPER_CLI` set, even to an empty value. Run the check in the same environment as the daemon. It never opens the model directory or probes a caption override. If `retired_whisper_cli_override_set` is true, unset the variable and restart before using native transcription.

The inventory does not expose paths, URLs, credentials or tracker names. It does not start a client, download model weights or contact an external service.

### Single-executable image

Build from source with the [native Compose override](../docker-compose.native.yml) to package just the static Monarr program, its checksum, CA roots and time-zone data.

```sh
docker compose -f docker-compose.yml -f docker-compose.native.yml build monarr
docker compose -f docker-compose.yml -f docker-compose.native.yml up -d monarr
```

The equivalent Docker build target is `runtime-native`. Its default tag in Compose is `monarr:native-local`. The image uses the same mounts, numeric PUID/PGID, startup command and Rust health check. Set `MONARR_NATIVE_IMAGE` to use a different tag. Mount any transcription weights read-only at `/opt/monarr-models`. On a fresh image volume, the default entrypoint assigns the root-owned `/data` directory to PUID and PGID. It leaves existing non-root ownership in place. If you supply a bind mount or override the container user, ensure that user can write the mounted directories.

This target has no shell, package manager, FFmpeg or Bubblewrap. Use external qBittorrent and Transmission instances as usual. Local archive processing needs supported kernel isolation. You can append `-f docker-compose.usenet.yml` to the Compose commands for a networkless worker after [preparing the private work directory](USENET_AND_RUNTIME_PLAN.md). Use the standard image for external hooks, compatibility tools or hardware acceleration. Switching image targets keeps existing data and settings. Avoid running two daemons against the same database.

### Media tools

The default images include FFmpeg for hardware encoding and workflows the Rust engine cannot complete. To build without the executable, set `MONARR_FFMPEG=false` at build time. For example, run `MONARR_FFMPEG=false docker compose build monarr`. This option also works with the release staging script when building a new base. Setting it on a running container does not install or remove packages.

- [Native media processing](NATIVE_MEDIA.md) covers stream inventories, supported YouTube downloads, caption embedding, audio and video conversion, and full decoding. Test a representative sample from your own library before omitting the fallback. Unsupported playback or conversion can fail without it. A missing decoder leaves an integrity check inconclusive.
- Use [native browser playback](NATIVE_PLAYBACK.md) for supported HLS and MP4 clients. Keep the hardware-specific driver and FFmpeg setup when a device encoder is selected. The [benchmark](MEDIA_BENCHMARK.md) measures CPU work and output quality on generated media.
- Mount a read-only model directory at `MONARR_WHISPER_MODELS` for [native speech](NATIVE_SPEECH.md). Full and NAS media-center builds support APR and multilingual GGML models. Choose a checkpoint that fits the worker's memory allowance.
- Use a release build for transcription. The daemon budgets two CPU threads for one speech job. On Apple Silicon the default also uses Metal when available. Choose [`MONARR_SPEECH_BACKEND=cpu`](NATIVE_SPEECH.md#choose-the-processor) to reserve the GPU for other jobs. Memory needs depend on the checkpoint and backend. The [speech benchmark](SPEECH_BENCHMARK.md) covers model loading, decoding and caption output. Its reference executables are only used by developers.
- [Calibre inspection](NATIVE_CALIBRE.md) opens a local catalog read-only. Adding an approved EPUB requires an existing book and the configured Content Server.

### Configure a reverse proxy

- Keep `docker-compose.yml` bound to `127.0.0.1:8787` on the host and terminate TLS at your reverse proxy (Caddy, Nginx, or Traefik).
- For a single trusted loopback proxy, set `allowed_hosts = ["monarr.example.com"]`, `cookie_secure = true` and `trusted_proxy_hops = 1` in the existing `[web]` section. Substitute your hostname. Match the hop count to the actual trusted proxy chain.
- Forward WebSocket upgrades on `/ws/events` and `/ws/globe` and disable response buffering on `/media/hls/*` and `/livetv/*` streaming routes.
- Monarr blocks tokenless loopback bootstrap and `auth_bypass_local_lan` whenever proxy-forwarding headers (`X-Forwarded-For`, `Forwarded`, `X-Real-IP`, `CF-Connecting-IP`) are present.

---

## 2. Health Probes, Structured Logs & Least-Privilege Metrics

Check the listener first, then readiness. The container command exits successfully when its local readiness request succeeds.

```sh
docker compose exec monarr /usr/local/bin/monarr healthcheck
curl -fsS http://127.0.0.1:8787/livez
curl -fsS http://127.0.0.1:8787/readyz
```

Use the published port for host requests. The [container probe](../bin/monarr/src/healthcheck.rs) reads the internal port from `MONARR_BIND` and defaults to 8787. If host requests work but the probe fails, compare the actual listener with `MONARR_BIND` and `MONARR_CONTAINER_PORT`. If liveness succeeds and readiness fails, check for shutdown, database errors or a control plane timeout in the logs. A ready service can still have an offline downloader.

| Endpoint | Access | What it tells you |
|---|---|---|
| `GET /livez` | None | The HTTP listener responds with `200 ok`. Use for Kubernetes `livenessProbe`. |
| `GET /readyz` | None | A healthy service returns HTTP 200 with `status: ok`. Shutdown or an unhealthy database or control plane returns 503. Use for Docker, Kubernetes readiness and load balancers. |
| `GET /api/v1/status` | Admin or LAN policy | Detailed runtime telemetry (`git_sha`, `compiled_modules`, `running_modules`, `runtime_mutations_locked`, client reachability, writer fences). |
| `GET /api/v1/metrics` | Scoped `dashboard_token_sha256` or Admin | OpenMetrics / Prometheus scrape endpoint (`monarr_runtime_up`, `monarr_db_up`, `monarr_client_reachable`, `monarr_client_vpn_healthy`, `monarr_guardian_holds_total`, `monarr_storage_free_bytes`, HTTP request/status counters, transfer/job gauges). |

### Give Prometheus read-only access

Use a dedicated dashboard token in a private shell. Store the token in your scraper’s secret store and put only its SHA-256 hex digest under `[web]` in `monarr.toml`. Keep the administrator token private.

```bash
# Use a fresh private directory and keep the bearer value out of terminal logs.
DASH_DIR="$(mktemp -d)"
DASH_SECRET="monarr_dash_$(openssl rand -hex 32)"
printf '%s' "$DASH_SECRET" > "$DASH_DIR/bearer_token"
printf 'Token file: %s/bearer_token\n' "$DASH_DIR"


# Copy only the following output to the configuration file.
printf '%s' "$DASH_SECRET" | shasum -a 256 | awk '{print "dashboard_token_sha256 = \"" $1 "\""}'
```

After transferring the token to the scraper, unset `DASH_SECRET` and remove the temporary token file. Restart Monarr after the configuration change. A valid dashboard bearer grants access only to `GET /api/v1/metrics` and `GET /api/v1/dashboard/health`. Check that the scraper receives `monarr_runtime_up 1`.

### Structured logs

Set `log_json = true` and `log_level = "info"` under `[general]` in `monarr.toml` (or override filter directives via `RUST_LOG=info,monarr_clients=debug`) to emit single-line structured JSON logs with automatic URL passkey and token redaction. Review logs for paths, titles and other private details before sharing.

---

## 3. Online Database Backups & Sealed Snapshots

| Need | Command | Coverage |
| --- | --- | --- |
| Back up a running database | `db backup` | Main SQLite database by default. Use `--telemetry` in a separate call for telemetry. |
| Capture the databases and configuration together | `db snapshot` | Offline only on Linux and macOS. The configuration is sealed. Database files remain readable. |
| Check a snapshot before relying on it | `db restore-snapshot` | Writes to a fresh directory without activating a server. |

Protect every copy. Back up media files, recovery directories, client profiles and the vault key separately. Keep a verified copy away from the machine you may need to recover.

### Back up a running service

The [main database writer](../crates/monarr-db/src/schema.rs) uses SQLite `EXCLUSIVE` locking, write-ahead logging and `synchronous = NORMAL`. A power loss can roll back recent transactions that have yet to reach a checkpoint. An independent SQLite client may report `SQLITE_BUSY`. On Unix, the [local CLI](../bin/monarr/src/local_status.rs) can reach the running daemon over its same-user socket beside the database (`monarr.db.cli.sock`), or in a private directory under `/tmp` for long paths. Use the daemon’s UID, including inside Docker.

```bash
# Compose
stamp="$(date -u +%Y%m%dT%H%M%SZ)"
docker compose exec --user 1000:1000 monarr monarr db check
docker compose exec --user 1000:1000 monarr monarr db backup "/config/backups/monarr-$stamp.db"
docker compose exec --user 1000:1000 monarr monarr db backup --telemetry "/config/backups/telemetry-$stamp.db"
```

```bash
# systemd
stamp="$(date -u +%Y%m%dT%H%M%SZ)"
sudo -u monarr monarr --config /etc/monarr/monarr.toml db check
sudo -u monarr monarr --config /etc/monarr/monarr.toml db backup "/var/lib/monarr/backups/monarr-$stamp.db"
sudo -u monarr monarr --config /etc/monarr/monarr.toml db backup --telemetry "/var/lib/monarr/backups/telemetry-$stamp.db"
```

Expect `ok: true` and `proxied_via_cli_socket: true` on each online operation. Check the reported database and destination. A successful backup uses SQLite `VACUUM INTO` and publishes a private, verified copy. Use `db check --full` for a full integrity check or `db checkpoint` to flush the write-ahead log. Checkpointing alone leaves you without a backup.

### Create and test an offline snapshot

Stop the service cleanly. If a `-wal`, `-shm` or `-journal` file remains beside either database, preserve the files together and resolve the shutdown problem first. The [snapshot command](../bin/monarr/src/snapshot.rs) refuses these sidecars. Use an existing private parent directory and fresh destinations.

```bash
sudo systemctl stop monarr.service
sudo install -d -m 0700 -o monarr -g monarr /var/lib/monarr/snapshots
snapshot="/var/lib/monarr/snapshots/pre-upgrade-$(date -u +%Y%m%dT%H%M%SZ)"
sudo -u monarr monarr --config /etc/monarr/monarr.toml db snapshot \
  --output "$snapshot" --key-file /var/lib/monarr/.vault.key
sudo -u monarr monarr db restore-snapshot --input "$snapshot" \
  --output "$snapshot-test" --key-file /var/lib/monarr/.vault.key
```

The snapshot includes `monarr.db`, `telemetry.db` when present and `config.sealed.json`. Monarr binds the sealed configuration to the database digests and requires the original key to recover it. Inspect `monarr.toml.recovered` privately in the test directory. Its paths can still refer to the live installation. Keep that directory protected and avoid starting a second daemon with those paths. If this was a backup exercise, restart the original service with `sudo systemctl start monarr.service` and check readiness.

## 4. Upgrade and rollback

Prepare the new release before stopping Monarr. Allow time for a restart. The companion `qbittorrent-nox` runs separately, but streams and other work served by Monarr can stop during an upgrade. For a remote container or NAS, see the [release scripts](../scripts/release/README.md).

### Step 1 — Check active work and stop intake

Check HLS, Live TV and Plex sessions, `/api/v1/library/cleanup` and feed downloads separately. Wait for them to finish. The [drain command](../bin/monarr/src/local_status.rs) stops post-processing intake where available and waits for running jobs and monitored work queues. Keep new requests off the server during the maintenance window.

```bash
# Docker
docker compose exec --user 1000:1000 monarr monarr drain --wait --timeout-secs 1200

# Bare-metal / systemd
sudo -u monarr monarr --config /etc/monarr/monarr.toml drain --wait --timeout-secs 1200
```

For a running server, require both `daemon_running: true` and `ready_for_cutover: true`. If the report says `daemon_running: false` while the service is up, check the UID, configuration and socket before proceeding. A timeout can leave intake stopped. Once the server begins HTTP shutdown, `/readyz` can report `503` and `status: draining` while `/livez` still responds. The CLI drain alone does not toggle HTTP readiness.

### Step 2 — Back up and keep the running version

For Docker Compose, keep the exact image used by the running container. The tag used to install it may now point to a different build. If you already have a `monarr:prev` rollback image you need to keep, give it a separate tag first.

```bash
docker compose exec --user 1000:1000 monarr monarr db backup "/config/backups/pre-upgrade-$(date -u +%Y%m%dT%H%M%SZ).db"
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
- Wait for healthcheck to exit successfully. Compare the running version, modules and configured clients with your previous status. Verify a known title and its files before returning traffic.
  ```bash
  docker compose exec monarr /usr/local/bin/monarr healthcheck
  docker compose exec --user 1000:1000 monarr monarr status
  ```

### Step 4 — Roll back if necessary

1. **Same-schema rollback** (no DB migration ran): stop the candidate container/service, restore `monarr:prev` (or `/usr/local/bin/monarr.prev`), and start `monarr`.
2. **Cross-migration rollback**: Monarr refuses to open a database whose `MAX(schema_migrations.version)` exceeds the binary's `LATEST_SCHEMA_VERSION` (fail-closed against forward-schema corruption). To roll back across a schema migration:
   - Stop Monarr with `docker compose stop monarr`. Locate the host directory mounted at `/config` (default `./config`). Check both databases and any companion files as in Step 3. Resolve an incomplete shutdown before restoring.
   - Save the current database separately. Copy the exact pre-migration `.bak` recorded for this upgrade to `monarr.db`, preserving file ownership and permissions. The restore discards changes made since that snapshot. Use a `.previous.bak` only when deliberately returning to an earlier attempt.
   - Restart the previous image with `MONARR_IMAGE=monarr:prev docker compose up -d --no-build --pull never monarr` and verify readiness and library contents.

---

## 5. Release Verification & Repository Governance

### Verify a tagged release

The [release workflow](../.github/workflows/release.yml) builds platform archives, CycloneDX and SPDX software bills of materials, and `ghcr.io/getmonarr/monarr` images for Linux amd64 and arm64. A successful publishing run signs the checksums with Cosign and attests the release assets. Dry runs skip signing and publication.

Download the signed checksum file, signature bundle and release assets into a clean directory. Check the signature first. The checksum command below expects all listed archives and bills of materials. Set `ARCHIVE` to the exact filename for your platform.

```bash
cosign verify-blob --bundle SHA256SUMS.txt.sigstore.json \
  --certificate-identity-regexp "^https://github.com/getmonarr/monarr/" \
  --certificate-oidc-issuer "https://token.actions.githubusercontent.com" \
  SHA256SUMS.txt

sha256sum -c SHA256SUMS.txt
gh attestation verify "${ARCHIVE:?Set ARCHIVE to the downloaded tarball}" --repo getmonarr/monarr
```

### Require CI checks on the default branch

**Repository administrators only.** The following example creates an active ruleset and changes merge requirements. Review existing branch policies and any bypass permissions first. Check the job names against [Workspace CI](../.github/workflows/ci.yml) and [Privacy & Security Guard](../.github/workflows/privacy-security-guard.yml) before applying it.

<details>
<summary>Example GitHub ruleset for the default branch</summary>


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

</details>

Check the required statuses on a pull request after applying the policy. Avoid `[skip ci]` in commits targeting the default branch. A skipped workflow can leave a required check pending.

## Mycelium verification in an isolated installation

Keep `[modules].swarm = false` in production pending deployment qualification.
For the independent daemons and managed storage, follow the
[standalone service guide](MYCELIUM_LOCAL_SERVICES.md). That route keeps the
embedded module disabled. Use the [two-machine runbook](operations/mycelium-qualification.md)
to check the release gates. Review [seed continuity](operations/seed-reader-pins.md)
before a restart. Follow [issuer review](operations/mycelium-review.md) and
[signed settlement](operations/mycelium-rewards.md) before allocating points. The instructions below cover the embedded module.

In an isolated installation, enabling the module registers the local Mycelium catalog
for interactive and backlog searches unless an explicit indexer configuration takes precedence.
Search reads active records from the synchronized local catalog. Publishing requires
active membership, a signing key, and Cryo-Freeze off. Peer transfers require live
transport, and automatic announcements require CAPMail and known members.

### Test downloads and automatic sharing

For automatic downloads, enable live automation for movies or TV and monitor
the items you want. Leave dry-run mode off for that domain. The scheduled
backlog searches include Mycelium alongside other hunt-enabled indexers.
Normal release dates, quality profiles, reservations and cooldowns still apply.
When a Mycelium result wins, MonarrBT fetches it from authenticated peers.
With `auto_import_on_complete` enabled, Monarr checks the local transfer receipt
and verified files before importing them. The private seed remains in place.
These searches work independently of the sharing and backfill switches.

qBittorrent owns private tracker downloads, ratios, announces and seeding. To opt in
to sharing eligible **new imports**, select **Include eligible private qBittorrent imports** under **Automatic sharing rules** and review the change. For API access, preview a verified administrator POST to
`/api/v1/swarm/ingest/policy` with this JSON.

```json
{"dry_run":true,"allow_qbittorrent":true,"auto_cross_seed_enabled":true,"auto_publish_enabled":false}
```

Confirm by repeating the same settings with `dry_run` set to false and the returned
`confirm_token`. This example only joins matching releases. To publish new ones,
preview and confirm with `auto_publish_enabled` set to true too. The two automatic
actions apply to all allowed sources. Check the full policy before confirming.
Disabling automatic actions leaves existing seeds intact.

### Backfill an existing library

For ongoing backfill, save **Include eligible private qBittorrent imports**,
**Share files that match existing releases** and **Automatically backfill my
library** together in Mycelium. For API clients, add `"auto_backfill_enabled":true`
to both policy requests above. Automatic backfill defaults to off for existing
installations. Leave automatic publishing off for matches only.

The daemon scans on enable and startup. New imports trigger immediate checks.
Five minutes after each pass, another scan catches missed events, newly eligible
imports, new catalog matches and files deferred by the hourly publication limit.
The worker checks each candidate against the current rules before sharing.
After restart it rebuilds the remaining work from the library and saved seed
records. Progress counts describe the latest pass. Turn off automatic backfill
to stop future scans. The current file may finish and existing seeds stay in
place. New import events still follow the separate automatic sharing rules.

For qBittorrent TV packs, Monarr groups imports from the same transfer and
waits for one verified video per catalog episode in a single numbered season,
starting at episode 1. Gaps, duplicate episodes, mixed seasons and ambiguous
file mappings prevent pack sharing. The episode list in Monarr must be complete.
The worker checks all files against active Mycelium packs by content. With
publishing enabled, an unmatched season uses one publication slot. The new
torrent uses a generated folder and names such as `S01E01.mkv`. It leaves
sidecars, source filenames, tracker details and qBittorrent tags behind.
The video bytes and any metadata embedded in them stay unchanged.

For a one-time pass with automatic backfill off, under **Existing qBittorrent
downloads** choose **Review library backfill**, then **Start backfill**.
Use **Refresh progress** for counts or **Stop backfill** to finish the current
file. A one-time pass needs another review after a restart.

For API access, POST `{"dry_run":true,"stop":false}` to
`/api/v1/swarm/ingest/backfill`. Repeat with `dry_run` set to false and
include the returned `preview.plan_id` as `plan_id` alongside `confirm_token`.
Use `stop: true` in both requests to stop a job. Read `backfill` from
`GET /api/v1/swarm/ingest/policy` for progress.

Monarr needs an unambiguous completed or seeding private qBittorrent record
with a known tracker and an imported movie or TV video. Strict trackers including
BTN and PTP, exclusive items and opt-out tags remain blocked. Only share material
you have permission to distribute. Monarr creates fresh private hybrid metainfo,
uses a generic filename and shares catalog metadata without copying tracker URLs,
tags or original torrent identities. A same-filesystem hard link preserves the original
media bytes, including embedded metadata and watermarks. Hold the import if it would
require a second physical file. Content fingerprints,
catalog titles, member identities and peer addresses can still identify participants.
A verified local seed appears paused while transport is unavailable.

### Check membership and enrollment

For an enrolled member, see [automatic renewal and recovery](operations/mycelium-renewal.md).
The embedded runtime requests a fresh witness-approved pair at lease half-life
and on expiry. Set up an authorized renewal source first. A [coordinator and
independent witnesses](operations/mycelium-renewal.md#issue-fresh-leases-using-separate-witnesses)
can issue fresh leases from signed genesis and a verified history of witness removals.
Enable [roster synchronization](operations/mycelium-renewal.md#synchronize-a-roster-change)
to poll the coordinator and rekey after a checkpoint. A mailbox poll alone
cannot renew a lease. Check the running service's `membership_renewal` status,
lease and epoch lifetimes before accepting new work.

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

## Optional native media paths

* `monarr remux input.mp4 output.mkv` copies supported tracks without encoding. The output must be a new MKV or MP4 file. Track support and timing precision depend on the containers.
* Library summaries can use partial headers. Incomplete inventories cannot establish track counts for replacement decisions.
* [Native DVR](NATIVE_DVR.md) can retain a validated transport stream or remux supported broadcasts to MP4 and MKV. Choose `dvr_remux_format = "ts"` for additional tracks or changing programs.
* Feed downloads can use the cookie vault or a private Netscape cookie file for the YouTube watch page. Keep this file outside shared media folders. Choose either embedded creator captions or WebVTT sidecars.
* Public YouTube caption jobs fetch creator or automatic WebVTT tracks directly. An unavailable track returns an error.
* Build with `--features native-speech` and supply a [supported speech model](NATIVE_SPEECH.md) under `MONARR_WHISPER_MODELS`. The worker tries Rust audio extraction first.

For website maintainers, `cargo run --locked -p xtask -- website` checks and stages the static site locally. Deployment is separate.
