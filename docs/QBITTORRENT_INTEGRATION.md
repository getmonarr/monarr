# Connect and maintain qBittorrent

[Documentation](README.md) · [One-series trial](TV_WITH_QBITTORRENT.md) · [Transmission routing](TRANSMISSION_INTEGRATION.md) · [Application backups](OPERATIONS.md#3-online-database-backups--sealed-snapshots)

Monarr selects releases, sends requests over HTTP WebAPI v2 and imports completed files. The separate `qbittorrent-nox` process owns private tracker sessions, downloads and seeding. You can restart Monarr while that client keeps running. The repository pins qBittorrent **5.3.1**. [Transmission](TRANSMISSION_INTEGRATION.md) has its own RPC backend. Embedded MonarrBT handles Mycelium separately.

## 1. Choose a deployment

| If you have… | Set `mode` to | Connect from Monarr using |
| --- | --- | --- |
| An existing client on a NAS, desktop or seedbox (Mode C) | `"external"` (configuration default) | The existing Web UI URL. Loopback only works if the two programs share a network namespace. |
| A [Compose sidecar](#run-a-compose-sidecar) (Mode B) | `"sidecar"` | `http://qbittorrent:8080` on the Compose bridge, or `http://gluetun:8080` for the VPN profile. |
| A [managed Linux client](#run-a-managed-linux-client) (Mode A) | `"managed"` | `http://127.0.0.1:8080` on the same host. The supplied systemd unit gives the client its own lifetime. |

All modes use TCP for Web UI access. The pinned client has no Web UI Unix socket. Adjust the examples if you change the Web UI port. You can mix modes across `[clients.qbittorrent]` and `[[clients.qbittorrent_instances]]`. Keep instance IDs unique across both clients. Mycelium reserves `monarr_swarm` regardless of letter case. A conflict blocks startup without moving jobs.

### Connect an existing client

Start with monitoring only. Merge the following into the existing sections of `monarr.toml`. For a sidecar, change both the mode and URL using the table above. Substitute the actual username.

```toml
[modules]
bt_external = true

[clients.qbittorrent]
id = "primary"
mode = "external"
url = "http://127.0.0.1:8080"
username = "admin"
read_only = true
allowed_write_categories = []
```

Store the password using the private prompt for the same profile. For a new native installation, run `monarr -c /path/to/monarr.toml secrets set clients.qbittorrent.primary.password`. Start or restart Monarr after file edits. The [credential section](#3-authenticate-the-client) explains API keys and instance names.

1. Check authenticated `GET /api/v1/qbit/instances` for `primary`. Confirm the endpoint, version and read-only state. Use `GET /api/v1/qbit/instances/primary/diagnose` to investigate a failed connection.
2. Compare the actual save directory with `[storage].download_roots`. If the client sees `/downloads` and Monarr sees the **same files** at `/data/downloads`, add the mapping below. A mapping translates names. It cannot mount files or give the process access.
3. Check the [effective route](TRANSMISSION_INTEGRATION.md#route-downloads-with-both-clients) and the [category and provider](TV_WITH_QBITTORRENT.md#check-the-category-and-provider) before granting writes. Even with `read_only = true`, an entry in `allowed_write_categories` can permit new submissions in that category.

```toml
[[clients.qbittorrent.path_mappings]]
remote_prefix = "/downloads"
local_prefix = "/data/downloads"
```

### Using an existing host VPN

If qBittorrent already runs on a VPN-equipped NAS, seedbox or desktop, you can use the `external` mode without a Gluetun container. Configure the tunnel and a host firewall that continues to enforce egress when the VPN stops. In qBittorrent, select the tunnel under **Advanced → Network interface**. Use the interface on the qBittorrent host, which may differ from the Monarr host.

For a local instance, merge these options into the existing section, keeping credentials and path mappings. For a remote instance, keep its existing authenticated Web API URL. Each entry under `[[clients.qbittorrent_instances]]` can have its own policy.

```toml
[clients.qbittorrent]
mode = "external"
url = "http://127.0.0.1:8080"
require_vpn_bound = true
require_vpn_interface = "wg0"
```

An explicit interface also enables the binding requirement. Use its exact ID or name, including letter case. Selecting only `require_vpn_bound` allows any concrete active interface, including ordinary Ethernet. With the named policy, Monarr checks qBittorrent's live preferences, interface list and transfer status before allowing an add, resume, force-start or reannounce. Missing or stale evidence, a different interface and a disconnected client block the request. A firewalled but connected interface can still transfer. Pausing remains available.

These checks cover commands from Monarr. They cannot establish a tunnel, observe all packets, stop traffic from already-running peers or protect the separate Transmission process. Keep the host firewall or the isolated Gluetun profile for continuous network enforcement.

### Run a Compose sidecar

[Compose](../docker-compose.yml) starts only Monarr by default. Choose **one** sidecar profile. The two profiles share the same qBittorrent configuration directory and cannot run together against it. The sidecar runs as the configured numeric user with a read-only root filesystem. Ensure the mounted configuration and download directories are writable by that user.

For a fresh Linux installation with the default paths and IDs, create the directories before starting. If a directory already contains a library or profile, inspect its permissions instead of recursively changing ownership.

```sh
sudo install -d -o 1000 -g 1000 -m 0700 ./config ./qbit-config ./data
```

| Profile | Start command | Network |
| --- | --- | --- |
| Standard | `docker compose --profile qbit up -d` | qBittorrent shares Monarr’s bridge. The host publishes the Web UI on loopback. |
| VPN | `docker compose --profile qbit-vpn up -d` | Only qBittorrent shares Gluetun’s tunnel. Monarr, Plex and Live TV keep their normal connections. |

For WireGuard, configure `VPN_SERVICE_PROVIDER`, `VPN_TYPE=wireguard`, `WIREGUARD_PRIVATE_KEY` and `WIREGUARD_ADDRESSES` privately before starting the VPN profile. Keep secrets out of source control. Check Gluetun’s health and the client’s selected interface before submitting work.

Both services mount `${MONARR_MEDIA_DIR:-./data}:/data`. Configure qBittorrent to save under `/data/downloads` and keep library files under `/data/media` on the same filesystem for hardlinks. Use the [connection steps](#connect-an-existing-client) to give Monarr its endpoint and credentials. Selecting a Compose profile starts the service without registering it in Monarr.

On Unraid, use [the Monarr template](../docker/unraid/my-monarr.xml) with a separate qBittorrent container. Share `/mnt/user/data` as `/data` and set `--stop-timeout=300` or longer for a large fleet.

### Run a managed Linux client

The [systemd template](../deploy/monarr-qbit@.service) uses the `monarr` service account. Prepare that [account and state directory](OPERATIONS.md#prepare-a-new-systemd-installation) first. Check the unit’s `/data` write path and use a drop-in if your media is elsewhere.

Set `id = "primary"`, `mode = "managed"` and `profile_dir = "/var/lib/monarr/qbit/primary"` under `[clients.qbittorrent]`. Use the loopback URL above. Set the profile explicitly because the CLI’s default path adds a `profile` subdirectory that the supplied unit does not use. The default binary path under this service’s data directory is `/var/lib/monarr/qbit/bin/qbittorrent-nox`.

Preview the binary and profile destinations before writing either one.

```sh
sudo -u monarr monarr -c /etc/monarr/monarr.toml qbit install --instance primary --dry-run
sudo -u monarr monarr -c /etc/monarr/monarr.toml qbit init-config --instance primary --dry-run
```

For a **new** client, compare the artifact with the [release manifest](../deploy/qbit-release-manifest.json), then repeat each command without `--dry-run`. Provisioning generates an API key in the private profile and reports the intended vault slot. Store the key in that slot privately. If a profile already exists, back it up and review it before making changes.

```sh
sudo install -m 0644 deploy/monarr-qbit@.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now monarr-qbit@primary.service
```

Use `/etc/monarr/qbit-primary.env` or `sudo systemctl edit monarr-qbit@primary.service` for overrides. The unit uses `--profile=/var/lib/monarr/qbit/primary`, `--webui-port=8080` and `--torrenting-port=6881` by default. Use `=` for value flags. Bind the Web UI in `qBittorrent.conf` with `Address=127.0.0.1`. Check that the unit and the Monarr instance use the same paths and port.

When Monarr starts a managed client itself, Linux with glibc or musl and macOS use the operating system’s session-creation flag through Rust. Monarr starts the configured qBittorrent binary directly, disconnects its standard streams and records its PID and exact profile argument. No `setsid` command or `--daemon` option is needed. A host that rejects session creation reports a launch error. Other targets continue to use direct launch with disconnected standard streams.

A running Monarr collects exited children. Restarting Monarr leaves an independent client running and the next start can adopt it. A service manager can still stop every process in a service group, so use the separate systemd unit above for independent service lifetimes. Private tracker identity, version checks and single-signal shutdown stay unchanged.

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

## 2. Review the qBittorrent profile

The [profile generator](../crates/monarr-clients/src/qbit_provision.rs) writes `qBittorrent.conf` on Linux and BSD or `qBittorrent.ini` on macOS and Windows. In version 5.3.1 with `MigrationVersion=12`, Web UI keys belong in the top-level `[WebUI]` section. Older `[Preferences]` entries such as `WebUI\APIKey` can be ignored. Enum settings use exact names. Finished-torrent hooks use lowercase `enabled` and `program`, while added-torrent keys use `OnTorrentAdded\Enabled` and `OnTorrentAdded\Program`.

Use this excerpt to review a stopped client’s profile. The key and password hash are placeholders. Keep the file private (mode `0600` in a `0700` directory).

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

## 3. Authenticate the client

Use [Monarr’s vault](OPERATIONS.md#store-the-vault-key) to store secrets. [Named clients](../crates/monarr-core/src/config.rs) have separate credential slots. An ID of `primary` is a named client even if it is the first one in the file.

| Client ID | Password slot | API key slot |
| --- | --- | --- |
| `primary` | `clients.qbittorrent.primary.password` | `clients.qbittorrent.primary.api_key` |
| `qbittorrent` | `clients.qbittorrent.password`, then legacy `qbit.password` | `clients.qbittorrent.api_key`, then legacy `qbit.api_key` |

Named clients use only their own slots. To reference a saved password explicitly, set `password = "${secret:clients.qbittorrent.primary.password}"` in the matching client section. Use the corresponding `api_key` reference for a saved key.

**API keys.** The [pinned release](../deploy/qbit-release-manifest.json) uses WebAPI 2.16.2 with `Authorization: Bearer qbt_<28 alphanumeric characters>`. The full key is 32 characters. A rejected key can return 403 on `/api/v2/*`. Use the login endpoint only with a username and password. A rejected password can return 401 and trigger backoff. Monarr only expects `X-API-Key` support from WebAPI 2.17.0 onward.

**Polling.** An API key works for stateless requests. For `sync/maindata` and `sync/torrentPeers`, configuring a username and password as well lets Monarr keep a dedicated cookie session. This prevents another program using the same key from advancing the shared incremental sync cursor (`rid`). With only an API key, Monarr serializes its own polling requests.

**Rotation.** `app/rotateAPIKey` invalidates the old key immediately. Update other consumers, then verify a fresh poll. The [operator tool](MCP_AND_API_AGENT_GUIDE.md#qbittorrent-preferences-and-instance-controls) writes the replacement to the vault. The ordinary preference editor blocks changes to `web_ui_api_key`.

### WebAPI compatibility

[Monarr’s capability checks](../crates/monarr-core/src/qbit.rs) adapt to the client’s reported WebAPI version.

- `server_state.session_state = true` indicates a paused session.
- `torrents/add` uses `seedMode` from 2.16.0. From 2.14.0 onward, Monarr reads JSON submission counts and IDs and handles HTTP 202 and 409.
- `torrents/setShareLimits` requires `shareLimitAction` from 2.12.0 and `shareLimitsMode` (`Default`, `MatchAny` or `MatchAll`) from 2.15.3.
- `torrents/editTracker` uses `url` from 2.13.0. The coalescing preference is `enable_coalesce_read_write`.

## 4. Check private tracker policy before an upgrade

These checks describe the policy encoded in this revision. Verify the tracker’s current requirements separately. The [pinned manifest](../deploy/qbit-release-manifest.json) records peer ID prefix `-qB5310-` and User-Agent `qBittorrent/5.3.1`. Keep anonymous mode, DHT, PeX and LSD disabled for the private profile.

- Monarr’s BTN check accepts stable `2.3.x–3.3.x`, `4.0.x–4.4.x`, `4.5.2–4.5.5`, `4.6.x` and `5.0.x–5.3.x`.
- Its PTP check accepts `4.0–4.4.5`, `4.5.2–4.5.5`, `4.6.0–4.6.7`, `5.0.0–5.0.5`, `5.1.0–5.1.4`, `5.2.0–5.2.4` and `5.3.x`. Both reject prerelease or development builds.
- Use `GET /api/v1/qbit/fleet/ip-audit` to inspect egress. Monarr’s [routing guard](../crates/monarr-clients/src/lib.rs) groups overlapping external IPv4 and IPv6 reports and counts an active instance with unknown addresses conservatively as another host. Review any unknowns before adding work across the three-host limit.

For a managed client, use `monarr -c /etc/monarr/monarr.toml qbit check-upgrade --instance primary --target-version 5.3.1 --tracker broadcasthe.net --tracker passthepopcorn.me`, substituting the actual tracker domains. Review the decision and preview `qbit upgrade` with the same arguments. The CLI requires `--apply` to install an upgrade. Back up the profile and database first. Keep the previous binary for rollback. After restarting, verify the version, build information, interface, anonymous mode and current seeds.

## 5. Stop qBittorrent cleanly

**Send a single shutdown signal and wait for exit.** A second `SIGTERM` or `SIGINT` during shutdown can interrupt tracker notices and database writes. Use the service manager to stop its own process. Do not also run `monarr qbit stop` on the same process.

Allow time to pause the session, send stopped announces, finish storage moves, save resume data and close `torrents.db`. The outer service timeout must leave time beyond the client’s shutdown deadline.

### Recommended Timeout Matrix

| Fleet Size / Storage | `StopTrackerTimeout` | `ShutdownTimeout` | Compose `stop_grace_period` / Unraid `--stop-timeout` / systemd `TimeoutStopSec` | LSIO / hotio `S6_KILL_GRACETIME` (ms) |
|---|---:|---:|---:|---:|
| `< 1,000` torrents (SSD) | `5` s | `45` s | `90s` (or `5m` default) | `90000` (or `300000`) |
| `1,000–5,000` torrents | `10` s | `120` s | `5m` (`300` s) | `300000` |
| `> 5,000` torrents / HDD / heavy moves | `10` s | `300`–`1500` s | `30m` (`1800` s) | `1800000` |

For an image using `s6-overlay`, check its internal kill timeout as well as Docker’s grace period. An internal timeout shorter than Docker’s can terminate the client early. Set `S6_KILL_GRACETIME` in milliseconds when applicable.

---

## 6. Back up resume data

When `Session\ResumeDataStorageType=SQLite`, [Monarr’s database checks](../crates/monarr-clients/src/qbit_db_guard.rs) locate `torrents.db` under the configured profile and check `meta.version` (10 for the pinned release). The profile must be visible to the process performing the backup. The default Compose mount for Monarr does not include the sidecar profile.

```sh
sudo -u monarr monarr -c /etc/monarr/monarr.toml qbit status --instance primary
sudo -u monarr monarr -c /etc/monarr/monarr.toml qbit backup --instance primary
```

- Review `db_health` and the reported backup location. The backup uses the SQLite backup API, compacts the copy and runs `quick_check`. A plain copy of a running database can miss recent writes.
- Keep the copy in a private directory with file mode `0600`. Resume data, metadata, TLS key fields and unused pages can contain private information. Back up the profile configuration separately.
- For read-only live inspection, use `mode=ro`, `PRAGMA query_only=ON` and a busy timeout. Avoid `immutable=1` for a live database. SQLite needs access to shared memory.
- For offline compaction, stop qBittorrent cleanly and allow at least twice the database size in free space. Preview `qbit compact --instance primary` with the same configuration. Add `--apply` only after checking the path and backup. Restart and confirm the expected seeds return.

## 7. Notify Monarr when a download finishes

In Mode A or a shared-binary sidecar setup, qBittorrent can trigger a delta sync as soon as a download finishes. The hook defaults to `http://127.0.0.1:8787`. Pass `--url` to select a different Monarr listener. Hooks, cache refreshes and periodic polls use the same completion transition. An accepted hook confirms receipt. Import success is recorded separately on the transfer binding.

When automatic imports are enabled, Monarr also checks pending bindings against completed transfers on startup and every 30 seconds. It skips ambiguous hashes, retains failed imports for retry, and avoids re-importing successful files. Keep a transfer in its client until the library shows the imported file.

Both processes must be able to read the same private secret. With the example systemd setup, use the `monarr` account. Reuse the generated hook secret if one already exists. Otherwise create a fresh file in a private directory. Keep existing files intact.

```sh
sudo -u monarr sh -c 'umask 077 && set -C && openssl rand -hex 32 > /var/lib/monarr/qbit/primary/qbit-hook.secret'
```

In Monarr’s existing `[clients.qbittorrent]` section, configure the path for that instance.

```toml
hook_enabled = true
hook_secret_path = "/var/lib/monarr/qbit/primary/qbit-hook.secret"
```

Check `[AutoRun]` in the stopped client’s `qBittorrent.conf`. When using a non-default Monarr configuration path, specify it so the hook can resolve the same secret.

```ini
[AutoRun]
enabled=true
program=/usr/local/bin/monarr -c /etc/monarr/monarr.toml qbit-hook --instance primary --event finished --id %K
```

Pass only the torrent ID placeholder `%K`. qBittorrent can log the expanded command. Keep secrets and filenames out of arguments. The [hook](../crates/monarr-clients/src/qbit_hook.rs) reads a private `0600` file and signs the timestamp, newline and body using HMAC-SHA256. Monarr checks `X-Monarr-Timestamp` and `X-Monarr-Signature` on `POST /api/v1/qbit/instances/{id}/hook`. Keep clocks aligned within the 30-second replay window. Configure AutoRun locally. Monarr’s remote preferences editor blocks command, program, AutoRun and Web UI credential changes.

## 8. Optional External Adaptive Tuner

Keep the official client in charge of peer connections, tracker identity, announces and accounting. [MonarrBT](../crates/monarr-bt) handles the separate Mycelium swarm. Enabling Mycelium cross-seeding leaves private tracker seeding with qBittorrent. The optional Rust controller uses supported WebAPI telemetry and a small allowlist of reversible preferences. It leaves tracker announce concurrency alone. Use the version and build permitted by each tracker.

Set `tuner_enabled = true` for the selected client. Keep `tuner_dry_run = true` for recommendations. A dry-run proposal cannot write preferences, train the controller or authorize a rollback. A live trial requires explicit live configuration, a writable instance and fresh, unpaused telemetry. The controller can change only values actually observed within their supported range.

`step` drives evaluation. At least three advancing observations over a 30–60 second window are required. An early counter advance is remembered even when it arrives too soon to count as a sample. Reading that same value from cache later cannot qualify it as fresh. A partial reset is detected against the last observation. The measured gain must meet the configured margin, a minimum gain and the sample noise threshold. A counter reset, an expired trial, a configured memory ceiling or a missing required RSS reading triggers a rollback decision on evaluation. A checked rollback refuses to overwrite a later manual edit.

Monarr holds new trials when the queue exceeds 200 disk I/O jobs or reported free space is positive and below 2 GiB. Zero free space is treated as missing telemetry. During a trial, a change in either speed limit, an alternate-speed mode change, a complete reversal of upload and download demand or disk pressure triggers a rollback decision without training the tuner. Dry runs send no rollback patch.

Monarr serializes tuner actions and preference edits for each instance. An operator using the qBittorrent UI can still change a preference between WebAPI calls. If rollback detects a conflict, inspect the current value. Use `abandon` to keep the operator's value and discard the trial and its undo record. It sends no preference change to qBittorrent. A preview with `dry_run = true` keeps the undo record. Live `step`, `apply`, `rollback` and `abandon` requests through MCP require a two-phase confirmation token.

Before sending a trial change the controller records the affected preference values and the expected new values in SQLite. The record is scoped to a digest of the instance ID, endpoint and profile. Live telemetry and learning stay in memory. After journaling, Monarr reads the affected preferences again. If a value changed before apply, Monarr cancels the trial and restores the previous journal without sending a preference change. Rollback also rechecks the values and skips a redundant write if the original settings have already returned. A change after the final read can still race the WebAPI write. A restart or an uncertain WebAPI reply can set `recovery_required`. Further trials then wait for an operator decision. No automatic writes occur on restart.

Review the current values. Use `rollback` to restore the original values when they still match the trial, or to confirm that the client already restored them. Use `abandon` to preserve a manual change. Dry-run mode keeps the record intact. There is no independent watchdog.

---

## 9. Distribution and notices

Monarr’s own code uses the MIT or Apache-2.0 license. The [standard container](../Dockerfile) can also include programs such as FFmpeg. qBittorrent runs as a separate process, either from an upstream image, a separately downloaded static binary or an existing installation.

See [third-party notices](../THIRD_PARTY_NOTICES.md#external-services) for component licenses and the [release manifest](../deploy/qbit-release-manifest.json) for artifact and source locations. If you redistribute a combined package, review the licenses, notices and corresponding source requirements for every included component.
