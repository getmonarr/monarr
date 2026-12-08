# Security Policy

Monarr (`getmonarr/monarr`) and the standalone `monarr-bt` BitTorrent engine treat memory safety, credential isolation, web defense, and private-tracker compliance as hard security invariants.

## Supported Versions

| Version / Branch | Support Status | Notes |
|---|---|---|
| `monarr-bt` `0.2.x` (`monarr-bt-v0.2.0` GA) | :white_check_mark: Supported | Current GA release of standalone `monarr-bt` (`Monarr/0.2.0` / `-MN0200-`) |
| `monarr` `0.1.x` / `main` | :white_check_mark: Supported | Active security fixes for the unified `monarr` control plane (`0.1.0`) |
| `monarr-bt` `0.1.x` (`monarr-bt-v0.1.0`) | :x: Not supported | Pre-release series superseded by `monarr-bt-v0.2.0` GA |
| Older pre-release snapshots | :x: Not supported | Upgrade to `monarr-bt-v0.2.0` or `main` |

## Reporting a Vulnerability

**Do not open a public GitHub issue, pull request, or discussion for security vulnerabilities or suspected credential leaks.**

1. **Primary channel (GitHub Private Vulnerability Reporting):**
   Submit a private advisory at
   [https://github.com/getmonarr/monarr/security/advisories/new](https://github.com/getmonarr/monarr/security/advisories/new).
2. **Fallback channel (Email):**
   Send encrypted or plaintext details to [security@getmonarr.com](mailto:security@getmonarr.com) if you cannot access GitHub Security Advisories.

Please include:
- Affected component (`monarr`, `monarr-bt`, `monarr-capmail`, `monarr-qbit-compat`, `monarr-web`, `monarr-mcp`, `monarr-ui`, packaging/Docker) and version or commit SHA.
- Clear reproduction steps, minimal proof of concept, and security impact assessment.
- Any affected configuration settings (for example, bind address, `deployment_mode`, proxy/interface settings, or optional `[qbit]` / `[capmail]` / HTTP `/mcp` exposure).

We aim to acknowledge new reports within **72 hours**, provide an initial triage assessment within **7 days**, and coordinate remediation and advisory publication responsibly with the reporter.

## Secret, Passkey & Private-Data Redaction Warning

Before submitting logs, stack traces, configuration files, or diagnostic bundles—even in a private advisory—redact all sensitive values:
- Private tracker passkeys (`?passkey=`, `?authkey=`, `?torrent_pass=`, `?pid=`, `?key=`), full announce URLs, and `.torrent` files from private trackers.
- API tokens (`[web].auth_token`, `[mcp].auth_token`, indexer/media server tokens), vault keys (`.vault.key`), session cookies, and `Authorization` / `X-Api-Key` headers.
- LAN IP addresses, non-public hostnames, and personal local filesystem paths.

Use Monarr's redacted outputs (`monarr://config`, `monarr_bt_telemetry`, and `redact_url_secrets` log formatting) rather than raw secret material.

## Core Security Boundaries

| Boundary | Enforcement Mechanism | Reference |
|---|---|---|
| **Memory & Supply-Chain Safety** | Workspace-wide `#![forbid(unsafe_code)]` via `[workspace.lints.rust] unsafe_code = "forbid"` (and `crates/monarr-ui`); pure-Rust TLS (`rustls` + `ring`); `openssl-sys` banned via `deny.toml`. | [Cargo.toml](Cargo.toml), [deny.toml](deny.toml) |
| **Write-Only AES-256-GCM SecretVault** | Credentials are sealed in `SecretVault` using AES-256-GCM (`ring::aead`) with per-seal random 96-bit nonces and key-bound AAD (`monarr-secret-v1:<key_name>`). Master key material (`MONARR_VAULT_KEY_FILE`, `MONARR_VAULT_KEY`, or `<data_dir>/.vault.key`) is wrapped in `zeroize::Zeroizing`; API/MCP catalog responses expose only configuration status and non-reversible masked hints (`••••<last4>` or `••••`). | [crates/monarr-core/src/vault.rs](crates/monarr-core/src/vault.rs), [crates/monarr-core/src/secret.rs](crates/monarr-core/src/secret.rs) |
| **Strict Web CSP & HTTP Guardrails** | Browser UI responses enforce `Content-Security-Policy: default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; connect-src 'self' ws: wss:; font-src 'self' data:; manifest-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'`, `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, and `Cache-Control: no-store`. Non-loopback binds without `auth_token` fail closed; per-IP failed auth triggers `429` lockouts; DNS-rebinding `Host` checks return `403`; proxy headers disable local LAN auth bypass; MCP enforces untrusted-data fencing and two-phase cryptographic `confirm_token` gates for destructive actions. | [crates/monarr-web/src/lib.rs](crates/monarr-web/src/lib.rs), [docs/MCP_AND_API_AGENT_GUIDE.md](docs/MCP_AND_API_AGENT_GUIDE.md) |
| **SSRF & Path-Traversal Containment** | `net_guard` (`ssrf_mitigation = true` default) blocks loopback, RFC1918 private, link-local, CGNAT, NAT64, 6to4, Teredo, documentation/reserved, multicast, unspecified, `.localhost`/`.local`, and ports `< 1024` across tracker announces, HTTP redirects, scrapes, and peer dials; `bind_interface` and `proxy_url` enforce fail-closed traffic isolation. `ensure_no_symlink_escape()` and `O_NOFOLLOW` keep torrent I/O inside `save_root`, CoW-break hardlinks before write, and qBittorrent-compat rejects `..` or `savepath` outside `[storage].download_roots`. | [crates/monarr-bt/src/net_guard.rs](crates/monarr-bt/src/net_guard.rs), [crates/monarr-bt/src/storage_io.rs](crates/monarr-bt/src/storage_io.rs) |
| **BEP-27 Strict Private-Tracker Isolation** | Shipped builds compile out DHT, PEX, LSD, `ut_metadata` magnets, and WebSeeds (`bt-public-discovery` off; `PUBLIC_DISCOVERY_COMPILED == false`), with all public discovery toggles defaulting to `false`. Private torrents (`info.private == 1`) disable BEP-10 extension handshakes, enforce single-tracker isolation without fallback trackers, and fail closed on strict-whitelist trackers unless explicitly permitted in `approved_private_trackers`. Opt-in `bt-public-bench` builds hard-quarantine all `private=1`, strict-whitelist, and passkey-bearing torrents. | [docs/monarr-bt/TRACKER_COMPLIANCE.md](docs/monarr-bt/TRACKER_COMPLIANCE.md), [docs/WHITELIST_AUDIT.md](docs/WHITELIST_AUDIT.md) |
| **Immutable `-MNxxxx-` Wire Identity** | Compile-time locked `Monarr/<M>.<m>.<p>` HTTP `User-Agent` and `-MN<M><m><pp>-` Peer-ID prefix derived from `CARGO_PKG_VERSION` (`Monarr/0.2.0` / `-MN0200-` in `monarr-bt` `0.2.0`). Third-party prefixes fail closed at engine startup (`MonarrError::Policy`). | [docs/monarr-bt/TRACKER_COMPLIANCE.md](docs/monarr-bt/TRACKER_COMPLIANCE.md) |
| **Remote-Only CAPMail v0.1 Boundary** | `[capmail]` is hard-disabled on `deployment_mode = "local"` (zero `.capmail.key`, `404` on `/api/v1/capmail/*`, `Bearer cap1.` rejected with `403`). On `deployment_mode = "remote"`, `.capmail.key` enforces `0600`/`0700` symlink-safe Ed25519 custody, `cap1.` tokens verify cryptographically before body parsing with SQLite/in-memory cascade revocation, `[capmail]` MCP config patches are tamper-locked, outbound delivery uses `PublicOnlyDnsResolver` + PoW `<= 22` bits, and HITL `A2aApprovalDecision` cards are single-use (`409` on replay). | [crates/monarr-capmail/Cargo.toml](crates/monarr-capmail/Cargo.toml), [docs/monarr-bt/README.md](docs/monarr-bt/README.md) |
| **`0600` Filesystem & Exclusive SQLite WAL** | `monarr.db` enables `PRAGMA locking_mode = EXCLUSIVE;` prior to `PRAGMA journal_mode = WAL;` and `PRAGMA synchronous = FULL;` (preventing shared `-shm` files). Vault keys, `monarr-bt` resume `state/*.json`, `.torrent` files, `parts/`, and `telemetry.jsonl` are persisted atomically (`O_CREAT \| O_EXCL \| O_NOFOLLOW`, `sync_data()`, `rename()`) with `0600` file / `0700` directory modes. | [crates/monarr-db/src/lib.rs](crates/monarr-db/src/lib.rs), [crates/monarr-bt/src/resume.rs](crates/monarr-bt/src/resume.rs) |

## Repository Leak Prevention

All commits and pull requests are checked against [.gitleaks.toml](.gitleaks.toml) and [privacy-security-guard.yml](.github/workflows/privacy-security-guard.yml) to catch accidental secrets, private keys, database files, or local workstation paths before they enter history. See [CONTRIBUTING.md](CONTRIBUTING.md) for contributor hygiene guidelines.
