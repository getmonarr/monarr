# Contributing to Monarr

Thank you for your interest in contributing to **Monarr** (`getmonarr/monarr`). Please read this guide carefully before opening a pull request so your changes pass all safety, build, privacy, and compliance gates cleanly.

## Code of Conduct

Participation in this repository is governed by the [Code of Conduct](CODE_OF_CONDUCT.md). Report unacceptable behavior to [conduct@getmonarr.com](mailto:conduct@getmonarr.com). For security vulnerabilities, follow [SECURITY.md](SECURITY.md) instead of opening a public issue or PR.

## Development Toolchain

- **Rust Toolchain:** Minimum Supported Rust Version is **Rust 1.85** (`rust-version = "1.85"` in [Cargo.toml](Cargo.toml)); CI targets **Rust 1.88** with `rustfmt` and `clippy` components.
- **Web UI WASM Toolchain (only when modifying `crates/monarr-ui` or UI assets):**
  - `rustup target add wasm32-unknown-unknown`
  - `wasm-bindgen-cli` matching [crates/monarr-ui/Cargo.toml](crates/monarr-ui/Cargo.toml) (`wasm-bindgen = "=0.2.130"`)
  - `wasm-opt` from **Binaryen** (enforced by [scripts/build_ui_wasm.sh](scripts/build_ui_wasm.sh); `MONARR_ALLOW_UNOPT_WASM=1` is available only for unoptimized local iteration)
- **Recommended Security Tooling:** `gitleaks`, `cargo-deny`, and `cargo-audit` (used by repository CI workflows).

### Shared Build Cache (`CARGO_TARGET_DIR`)

When working across multiple branches or git worktrees, set a shared `CARGO_TARGET_DIR` (and optionally `RUSTC_WRAPPER=sccache`) in your shell environment rather than cold-building per worktree. Note that [scripts/build_ui_wasm.sh](scripts/build_ui_wasm.sh) respects `CARGO_TARGET_DIR` (defaulting to `./target-wasm` when unset). Never commit `target/` or `target-wasm/` directories.

## Architectural & Safety Invariants

- **`#![forbid(unsafe_code)]`:** Enforced workspace-wide via `[workspace.lints.rust] unsafe_code = "forbid"` in [Cargo.toml](Cargo.toml) and [crates/monarr-ui/Cargo.toml](crates/monarr-ui/Cargo.toml).
- **Pure-Rust TLS & Static Portability:** `openssl-sys` is banned in [deny.toml](deny.toml); all TLS/crypto uses `rustls` and `ring`.
- **Feature Isolation & Quarantine:**
  - `bt-public-discovery` (`bt-public-bench` in [bin/monarr/Cargo.toml](bin/monarr/Cargo.toml) and [bin/monarr-bt/Cargo.toml](bin/monarr-bt/Cargo.toml)) must **never** be enabled in default builds (`full`, `nas-mediacenter`, `monarr-bt`).
  - `[capmail]` (`crates/monarr-capmail`) must remain hard-disabled when `deployment_mode = "local"`.
  - `/api/v1/*` and `*arr` compatibility endpoints must remain strictly additive.
- **UI & CSP Constraints:** Pure Rust/WASM (`Leptos CSR`), zero Node.js runtime, strict CSP (`'wasm-unsafe-eval'`, no inline scripts/HTML).

## Verification Gates

Run the workspace checks locally before opening a pull request:

```bash
# 1. Formatting
cargo fmt --all -- --check

# 2. Zero-warning Clippy across all workspace targets
cargo clippy --locked --workspace --all-targets -- -D warnings

# 3. Workspace library tests
cargo test --locked --workspace --lib

# 4. Lean feature-profile compilation checks (matching bin/monarr/Cargo.toml)
cargo check --locked -p monarr --no-default-features
cargo check --locked -p monarr --no-default-features --features nas-mediacenter
cargo check --locked -p monarr --no-default-features --features "bt-native,mcp"
```

Additional targeted checks when modifying specific subsystems:

- **BitTorrent engine & CAPMail (`crates/monarr-bt`, `crates/monarr-qbit-compat`, `crates/monarr-capmail`, `bin/monarr-bt`):**
  ```bash
  cargo test --locked -p monarr-bt --lib --tests
  cargo test --locked -p monarr-bt --features bt-public-discovery --lib policy
  cargo test --locked -p monarr-qbit-compat
  cargo test --locked -p monarr-capmail
  cargo test --locked -p monarr-bt-cli --bins --tests
  cargo deny --manifest-path bin/monarr-bt/Cargo.toml --locked check
  ```
  See [docs/monarr-bt/TRACKER_COMPLIANCE.md](docs/monarr-bt/TRACKER_COMPLIANCE.md) for BEP-27, wire-identity, and interop lab requirements.
- **Embedded Leptos WASM UI (`crates/monarr-ui`, `crates/monarr-web/src/ui`):**
  ```bash
  ./scripts/build_ui_wasm.sh
  ```
  The combined gzipped bundle (`monarr_ui_bg.wasm` + `monarr_ui.js` + `monarr_ui.css` + `monarr_boot.js` + `globe.js`) must stay **<= 1 MiB (`1048576` bytes)**; the script warns above `921600` bytes (`900 KiB`).
- **Python assistant & verifier tooling (`docker/assistant/`, `scripts/`):**
  ```bash
  python3 -m unittest docker/assistant/test_assistant_server.py scripts/test_monarr_pr_verifier.py
  ```

## Privacy & Anti-Leak Hygiene

Repository CI ([privacy-security-guard.yml](.github/workflows/privacy-security-guard.yml)) and [.gitleaks.toml](.gitleaks.toml) enforce strict public-repository hygiene. Never include any of the following in commits, tests, examples, issues, or PR descriptions:

- Secrets, API keys, vault master keys, passwords, cookies, or auth tokens.
- Real private-tracker passkeys, `authkey`/`torrent_pass` tokens, unredacted announce URLs, or private `.torrent` files.
- Private LAN IP addresses (use `127.0.0.1` or `*.example` domains in tests and docs).
- Personal names, email addresses, handles, local user home directories, external volume mount paths, or internal NAS pool/package paths.
- Untracked local planning directories, `.env` files (other than `.env.example`), `.pem`/`.key`, or `.db`/`.sqlite` files.

You can scan staged changes and the working tree locally before pushing:

```bash
gitleaks protect --staged --no-banner --redact
gitleaks detect --source . --no-git --no-banner --redact
```

## Commit Style & Pull Request Workflow

- **Conventional Commits:** Prefix commit titles with `<type>(<scope>): <summary>` (for example, `feat(bt): ...`, `fix(web): ...`, `docs(community): ...`, `ci(repo): ...`).
- **Keep Changes Focused:** Preserve unrelated comments and docstrings, add targeted unit/integration tests for behavioral changes, and avoid unrelated refactors.
- **Pull Request Checklist:** Fill out every applicable item in [.github/PULL_REQUEST_TEMPLATE.md](.github/PULL_REQUEST_TEMPLATE.md).

## Licensing & DCO

Monarr is dual-licensed under **MIT OR Apache-2.0** ([LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE)).

By submitting a contribution (pull request, patch, or commit) to this repository, you certify in accordance with the Developer Certificate of Origin (DCO) that:

1. You authored the contribution in whole or in part and have the right to submit it under the open-source licenses of this project; or
2. The contribution is based upon previous work covered under a compatible open-source license and is accurately attributed; and
3. You agree that your contribution is licensed under **MIT OR Apache-2.0** (as also reflected in Section 5 of the Apache License, Version 2.0), unless explicitly stated otherwise.

Signed commits (`git commit -S`) and `Signed-off-by` trailers are encouraged.
