# Security policy

**[Report a vulnerability privately](https://github.com/getmonarr/monarr/security/advisories/new)** or email [security@getmonarr.com](mailto:security@getmonarr.com) if GitHub is unavailable. Keep suspected vulnerabilities and credential leaks out of public issues, discussions and pull requests.

## Reporting a vulnerability

Include enough detail for a maintainer to reproduce the issue with synthetic data.

1. Identify the affected component, Monarr version or commit, and deployment type. Include relevant client versions.
2. Describe the expected behavior, what happened, who could trigger it and what data or operations were affected.
3. Include minimal reproduction steps and sanitized evidence. If relevant, describe the web bind address, proxy arrangement, HTTP MCP exposure, client `read_only` state or `allowed_write_categories`.

We aim to acknowledge reports within **72 hours**, provide an initial assessment within **7 days** and coordinate the fix and advisory with the reporter.

### What to remove before sharing

Review all screenshots, configuration excerpts, stack traces and logs, even for a private report.

| Remove | What to share instead |
|---|---|
| Private torrents, complete announce URLs and passkeys, including `passkey`, `authkey`, `torrent_pass`, `pid` and `key` parameters | A synthetic tracker name such as `tracker.example` and the operation that failed |
| Web and MCP tokens, passwords, cookies, `Authorization` or `X-Api-Key` headers, vault keys, bootstrap files and client credentials | Whether the credential was configured, which role was used and the response status |
| Private IPs and hostnames, personal directories and NAS mount paths | A diagram or example using loopback, `.example` names and generic paths |

When available, start with the redacted `monarr://config` resource, `GET /api/v1/qbit/instances` or logs processed by `redact_url_secrets`. Check the output for identifying details before sharing it.

## Supported versions

Security fixes cover **Monarr 0.1.x and `main`**. Older pre-release snapshots are unsupported. Upgrade to a supported build before reproducing a problem when possible.

Report problems in the [embedded transport](crates/monarr-bt) or its Monarr integration here. For the separate standalone BitTorrent daemon, follow the [monarr-bt project’s security process](https://github.com/getmonarr/monarr-bt/security).

## Security boundaries

For setup, token replacement, backup and recovery procedures, use the [operations guide](docs/OPERATIONS.md). The sections below describe the controls a report may concern.

### Browser and API access

- By default, [web middleware](crates/monarr-web/src/middleware.rs) refuses a non-loopback bind without a token or enabled administrator. The explicit `allow_unauthenticated_non_loopback` setting relaxes this check. Fresh native and Docker installs can generate a private `bootstrap.token` with mode `0600`.
- With the default access rules, forwarding headers disqualify a request from direct-loopback bootstrap and local LAN authentication bypass. A rejected `Host` returns HTTP 403. Repeated failed authentication can trigger an HTTP 429 response for the client IP.
- HTTP `/mcp` starts disabled and `mcp.read_only` defaults to `true`. [MCP controls](docs/MCP_AND_API_AGENT_GUIDE.md) separate untrusted input from instructions, restrict preference changes to operators and require bound confirmation tokens for protected writes. Non-operator HTTP sessions cannot obtain destructive confirmation tokens in the response.

The embedded web app uses the following base Content Security Policy. A validated `Host` can add `ws://<host>` and `wss://<host>` to `connect-src` for WebSockets. Inline scripts and styles remain disabled.

`Content-Security-Policy: default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src 'self' data: blob: https:; media-src 'self' blob:; connect-src 'self'; font-src 'self' data:; manifest-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'`

The middleware also sets `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY` and `Referrer-Policy: no-referrer`. Sensitive responses use `Cache-Control: no-store`.

### Vault and database

[SecretVault](crates/monarr-core/src/vault.rs) seals credentials with AES-256-GCM, a random 96-bit nonce per seal and associated data bound to `monarr-secret-v1:<key_name>`. The master key and derived HKDF subkeys use `zeroize::Zeroizing`. Credential catalogs return status and masked hints such as `••••` or `••••<last4>`. Unresolved [authentication placeholders](crates/monarr-core/src/secret.rs) block startup.

| Key source, in lookup order | Behavior |
|---|---|
| `MONARR_VAULT_KEY_FILE` | Supports Kubernetes `Secret` mounts using `subPath` with `defaultMode: 0400` (decimal 256) and projected symlinks such as `..data/key`. On Unix, the resolved target must be a regular file owned by root or the daemon user. The permission check `mode & 0o027 == 0` allows `0400`, `0440` or `0600` and rejects group writes and world access. The standard container uses `/config/vault.key`. |
| `MONARR_VAULT_KEY` | Supplies key material directly. The offline rotation command refuses to run with this override set. |
| `<data_dir>/.vault.key` | The native fallback rejects symlinks and uses `O_NOFOLLOW` on Unix. New key files use exclusive creation, mode `0600` and a private `0700` directory. |

[Offline rotation](bin/monarr/src/main.rs) uses `monarr secrets rotate-key` to back up the old file-backed key and reseal records. Keep each database backup with the matching key. [Monarr’s database](crates/monarr-db/src) sets SQLite exclusive locking before WAL mode and uses full synchronization. The live database does not need a shared `-shm` file.

### Client permissions and storage

- [qBittorrent controls](crates/monarr-clients/src/qbit_control.rs) apply instance write restrictions and category exceptions on the server. The `app/setPreferences` allowlist excludes `web_ui_*` and `autorun_*`. Client logs from `log/main` and `log/peers` pass through URL redaction.
- [Tracker policy](crates/monarr-core/src/policy.rs) requires approved external client versions for restricted trackers. Monarr rejects unauthorized public tracker additions to private torrents and forbids crawling BTN HTML.
- Remote path mappings reject traversal and null bytes. The [storage engine](crates/monarr-storage/src/lib.rs) confines deletion to approved roots. The ordinary `SafeHardlink` deletion path requires a single live link (`nlink == 1`) before unlinking.

### Repository checks

The [workspace](Cargo.toml) and [web UI](crates/monarr-ui/Cargo.toml) forbid unsafe Rust. [Dependency rules](deny.toml) ban `openssl-sys` and the workspace uses rustls with ring for TLS. The [Privacy & Security Guard](.github/workflows/privacy-security-guard.yml) scans history, the working tree and tracked paths. See [contributor checks](CONTRIBUTING.md#preserve-compatibility-and-privacy) for local scanning commands.
