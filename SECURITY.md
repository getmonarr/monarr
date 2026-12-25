# Security Policy

Monarr (`getmonarr/monarr`) treats memory safety, credential isolation, web defense, qBittorrent control-plane safety, and private-tracker compliance as hard security invariants.

> **Standalone `monarr-bt` engine:** Security reports for the standalone Rust BitTorrent daemon belong in [getmonarr/monarr-bt](https://github.com/getmonarr/monarr-bt).

## Supported Versions

| Version / Branch | Support Status | Notes |
|---|---|---|
| `monarr` `0.1.x` / `main` | :white_check_mark: Supported | Active security fixes for the unified `monarr` control plane (`0.1.0`) |
| Older pre-release snapshots | :x: Not supported | Upgrade to `main` |

## Reporting a Vulnerability

**Do not open a public GitHub issue, pull request, or discussion for security vulnerabilities or suspected credential leaks.**

1. **Primary channel (GitHub Private Vulnerability Reporting):**
   Submit a private advisory at
   [https://github.com/getmonarr/monarr/security/advisories/new](https://github.com/getmonarr/monarr/security/advisories/new).
2. **Fallback channel (Email):**
   Send encrypted or plaintext details to [security@getmonarr.com](mailto:security@getmonarr.com) if you cannot access GitHub Security Advisories.

Please include:
- Affected component (`monarr`, `monarr-clients`, `monarr-web`, `monarr-mcp`, `monarr-ui`, `monarr-guardian`, `monarr-crossseed`, packaging/Docker) and version or commit SHA.
- Clear reproduction steps, minimal proof of concept, and security impact assessment.
- Any affected configuration settings (for example, bind address, qBittorrent instance `read_only` / `allowed_write_categories`, proxy/reverse-proxy settings, or HTTP `/mcp` exposure).

We aim to acknowledge new reports within **72 hours**, provide an initial triage assessment within **7 days**, and coordinate remediation and advisory publication responsibly with the reporter.

## Secret, Passkey & Private-Data Redaction Warning

Before submitting logs, stack traces, configuration files, or diagnostic bundles—even in a private advisory—redact all sensitive values:
- Private tracker passkeys (`?passkey=`, `?authkey=`, `?torrent_pass=`, `?pid=`, `?key=`), full announce URLs, and `.torrent` files from private trackers.
- API tokens (`[web].auth_token`, `[mcp].auth_token`, qBittorrent/indexer/media-server credentials), vault keys (`.vault.key`), session cookies, and `Authorization` / `X-Api-Key` headers.
- LAN IP addresses, non-public hostnames, and personal local filesystem paths.

Use Monarr's redacted outputs (`monarr://config`, `GET /api/v1/qbit/instances`, and `redact_url_secrets` log formatting) rather than raw secret material.

## Core Security Boundaries

| Boundary | Enforcement Mechanism | Reference |
|---|---|---|
| **Memory & Supply-Chain Safety** | Workspace-wide `#![forbid(unsafe_code)]` via `[workspace.lints.rust] unsafe_code = "forbid"` (and `crates/monarr-ui`); pure-Rust TLS (`rustls` + `ring`); `openssl-sys` banned via `deny.toml`. | [Cargo.toml](Cargo.toml), [deny.toml](deny.toml) |
| **Write-Only AES-256-GCM SecretVault** | Credentials (`clients.qbittorrent.<id>.password`, indexer keys, passkeys, `artwork.hmac_secret`) are sealed in `SecretVault` using AES-256-GCM (`ring::aead`) with per-seal random 96-bit nonces and key-bound AAD (`monarr-secret-v1:<key_name>`). Master key material (`MONARR_VAULT_KEY_FILE`, `MONARR_VAULT_KEY`, or `<data_dir>/.vault.key`) and derived HKDF subkeys (`derive_subkey`) are wrapped in `zeroize::Zeroizing` and support atomic offline rotation via `monarr secrets rotate-key`. `<data_dir>/.vault.key` opens/creates strictly with `O_NOFOLLOW` and `0600` regular-file checks (rejecting symlinks), whereas explicit `MONARR_VAULT_KEY_FILE` (`load_from_key_file`) supports both Kubernetes `Secret` `subPath` mounts with `defaultMode: 0400` (`256`) and projected `..data/key` / `/run/secrets` symlinks resolving to a canonical regular file owned by `root` (`uid 0`) or the daemon UID with `mode & 0o027 == 0` (`0400`/`0440`/`0600`, rejecting group-write and world access). Unreadable `${secret:*}` auth placeholders fail closed on startup. API/MCP catalog responses expose only configuration status and non-reversible masked hints (`••••<last4>` or `••••`). | [crates/monarr-core/src/vault.rs](crates/monarr-core/src/vault.rs), [crates/monarr-core/src/secret.rs](crates/monarr-core/src/secret.rs) |
| **Strict Web CSP & HTTP Guardrails** | Browser UI responses enforce `Content-Security-Policy: default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src 'self' data: blob: https:; media-src 'self' blob:; connect-src 'self'; font-src 'self' data:; manifest-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'` (dynamically scoping `connect-src` to `'self' ws://<host> wss://<host>` for validated `Host` headers, with zero `'unsafe-inline'` in `script-src` or `style-src`), `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, and `Cache-Control: no-store`. Non-loopback binds without `auth_token` or an enabled admin user fail closed; first native/Docker boots generate a `0600` `bootstrap.token`; per-IP failed auth triggers `429` lockouts; DNS-rebinding `Host` checks return `403`; proxy forwarding headers disable zero-user loopback implicit admin and local LAN auth bypass; HTTP `/mcp` is disabled and `mcp.read_only = true` by default; MCP enforces untrusted-data fencing, operator-only preference gating, and two-phase cryptographic `confirm_token` gates (withholding in-band destructive `confirm_token` responses from non-operator HTTP `/mcp` sessions). | [crates/monarr-web/src/middleware.rs](crates/monarr-web/src/middleware.rs), [docs/MCP_AND_API_AGENT_GUIDE.md](docs/MCP_AND_API_AGENT_GUIDE.md) |
| **qBittorrent Control-Plane & Path Containment** | Per-instance `read_only` and `allowed_write_categories` are enforced server-side on every mutating route and MCP tool. `app/setPreferences` patches enforce a strict safe allowlist, hard-rejecting `web_ui_*` and `autorun_*` to prevent RCE or lockout. `RemotePathMapping` rejects `..` traversal and null bytes, `SafeHardlink` verifies `nlink == 1` via `rustix` `openat`/`statat`/`unlinkat` under configured download roots, and `log/main` + `log/peers` are scrubbed through `redact_url_secrets`. | [crates/monarr-clients/src/lib.rs](crates/monarr-clients/src/lib.rs), [crates/monarr-storage/src/lib.rs](crates/monarr-storage/src/lib.rs) |
| **Private-Tracker & BEP-27 Safety** | External qBittorrent/Transmission version validation enforces strict-whitelist tracker rules (such as BTN's published client whitelist) fail-closed; tracker CRUD refuses adding unauthorized public trackers onto `private=1` torrents; BTN HTML is never crawled. | [crates/monarr-core/src/policy.rs](crates/monarr-core/src/policy.rs), [crates/monarr-clients/src/lib.rs](crates/monarr-clients/src/lib.rs) |
| **`0600` Filesystem & Exclusive SQLite WAL** | `monarr.db` enables `PRAGMA locking_mode = EXCLUSIVE;` prior to `PRAGMA journal_mode = WAL;` and `PRAGMA synchronous = FULL;` (preventing shared `-shm` files). `<data_dir>/.vault.key` uses `O_CREAT \| O_EXCL \| O_NOFOLLOW`, `sync_all()`, and parent dir fsync with `0600` file / `0700` directory modes. | [crates/monarr-db/src/lib.rs](crates/monarr-db/src/lib.rs), [crates/monarr-core/src/vault.rs](crates/monarr-core/src/vault.rs) |

## Repository Leak Prevention

All commits and pull requests are checked against [.gitleaks.toml](.gitleaks.toml) and [privacy-security-guard.yml](.github/workflows/privacy-security-guard.yml) to catch accidental secrets, private keys, database files, or local workstation paths before they enter history. See [CONTRIBUTING.md](CONTRIBUTING.md) for contributor hygiene guidelines.
