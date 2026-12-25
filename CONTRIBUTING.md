# Contributing to Monarr

Thank you for your interest in contributing to **Monarr** (`getmonarr/monarr`). Please read this guide carefully before opening a pull request so your changes pass all safety, build, privacy, and compliance gates cleanly.

## Code of Conduct

Participation in this repository is governed by the [Code of Conduct](CODE_OF_CONDUCT.md). Report unacceptable behavior to [conduct@getmonarr.com](mailto:conduct@getmonarr.com). For security vulnerabilities, follow [SECURITY.md](SECURITY.md) instead of opening a public issue or PR.

## Development Toolchain

- **Rust Toolchain:** Minimum Supported Rust Version is **Rust 1.99** (`rust-version = "1.99"` in [Cargo.toml](Cargo.toml), pinned to `1.99.1` via [rust-toolchain.toml](rust-toolchain.toml)) with `rustfmt` and `clippy` components.
- **Web UI WASM Toolchain (only when modifying `crates/monarr-ui` or UI assets):**
  - `rustup target add wasm32-unknown-unknown`
  - `wasm-bindgen-cli` matching [crates/monarr-ui/Cargo.toml](crates/monarr-ui/Cargo.toml) (`wasm-bindgen = "=0.2.130"`)
  - `wasm-opt` **and** `wasm-split` from **Binaryen** (`version_134.a`+; both are required by [scripts/build_ui_wasm.sh](scripts/build_ui_wasm.sh) to optimize and split on-demand admin WASM modules)
  - `node` (used solely as a build-time syntax & WebAssembly module instantiation verifier in [scripts/build_ui_wasm.sh](scripts/build_ui_wasm.sh) and for headless Playwright CSP smoke checks in `tests/browser/`; zero Node.js runtime exists in `monarr`)
- **Recommended Security Tooling:** `gitleaks`, `cargo-deny`, and `cargo-audit` (enforced by repository CI workflows across root, `crates/monarr-ui`, and `tools/tear`).

### Shared Build Cache (`CARGO_TARGET_DIR`)

When working across multiple branches or git worktrees, set a shared `CARGO_TARGET_DIR` (and optionally `RUSTC_WRAPPER=sccache`) in your shell environment rather than cold-building per worktree. Note that [scripts/build_ui_wasm.sh](scripts/build_ui_wasm.sh) respects `CARGO_TARGET_DIR` (defaulting to `./target-wasm` when unset). Never commit `target/` or `target-wasm/` directories.

## Architectural & Safety Invariants

- **`#![forbid(unsafe_code)]`:** Enforced workspace-wide via `[workspace.lints.rust] unsafe_code = "forbid"` in [Cargo.toml](Cargo.toml) and [crates/monarr-ui/Cargo.toml](crates/monarr-ui/Cargo.toml).
- **Pure-Rust TLS & Static Portability:** `openssl-sys` is banned in [deny.toml](deny.toml); all TLS/crypto uses `rustls` and `ring`.
- **Client Safety & API Compatibility:**
  - BTN external client version whitelist enforcement (`crates/monarr-core/src/policy.rs`, `crates/monarr-clients`) must stay fail-closed.
  - qBittorrent `app/setPreferences` mutations must stay behind the server-side safe allowlist (hard-blocking `web_ui_*` and `autorun_*`), and `log/main` + `log/peers` must always pass through `redact_url_secrets`.
  - `/api/v1/*` and `*arr` compatibility endpoints must remain strictly additive, and legacy `monarr.toml` / `monarr.db` `native_bt` entries must degrade gracefully to `qbittorrent`.
  - *(Contributions to the standalone `monarr-bt` engine belong in [getmonarr/monarr-bt](https://github.com/getmonarr/monarr-bt).)*
- **UI & CSP Constraints:** Pure Rust/WASM (`Leptos CSR`), zero Node.js runtime, strict CSP (`'wasm-unsafe-eval'`, no inline scripts/HTML).

## Verification Gates

Run the workspace checks locally before opening a pull request (unset proxy environment variables so loopback HTTP/qBittorrent fixtures connect directly, and bound `--test-threads` on `--bin monarr` to prevent SQLite `EXCLUSIVE` lock contention on high-core hosts):

```bash
unset HTTP_PROXY HTTPS_PROXY ALL_PROXY http_proxy https_proxy all_proxy
export NO_PROXY="127.0.0.1,localhost" no_proxy="127.0.0.1,localhost"

# 1. Formatting (workspace, monarr-ui, tools/tear)
cargo fmt --all -- --check
cargo fmt --manifest-path crates/monarr-ui/Cargo.toml --all -- --check
cargo fmt --manifest-path tools/tear/Cargo.toml --all -- --check

# 2. Zero-warning Clippy across workspace, wasm32 UI, and tools/tear targets
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo clippy --locked --manifest-path crates/monarr-ui/Cargo.toml --target wasm32-unknown-unknown --all-targets -- -D warnings
cargo clippy --locked --manifest-path tools/tear/Cargo.toml --all-targets -- -D warnings

# 3. Workspace, daemon binary, UI host, tools/tear, and non-skipping chaos/recovery tests
#    (cap test threads and strip debug symbols to bound peak RSS and prevent SQLite EXCLUSIVE lock contention)
CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 cargo test --locked --workspace --exclude monarr --all-targets -- --test-threads=2
CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 cargo test --locked -p monarr --bin monarr -- --test-threads=2
cargo test --locked --manifest-path crates/monarr-ui/Cargo.toml -- --test-threads=2
cargo test --locked --manifest-path tools/tear/Cargo.toml -- --test-threads=2
cargo run --locked -p xtask -- chaos --run

# 4. Change-scoped deterministic verification planner (scrubs *_PROXY automatically)
cargo run --locked -p xtask -- verify --run <repo-relative-changed-files>

# 5. Lean feature-profile & standalone crate Clippy checks (matching bin/monarr/Cargo.toml)
cargo clippy --locked -p monarr --no-default-features --bins -- -D warnings
cargo clippy --locked -p monarr --no-default-features --features nas-mediacenter --bins -- -D warnings
cargo clippy --locked -p monarr --no-default-features --features arr-ecosystem --bins -- -D warnings
cargo clippy --locked -p monarr --no-default-features --features "bt-external,mcp" --bins -- -D warnings
cargo clippy --locked -p monarr-clients --all-targets -- -D warnings

# 6. Multi-lockfile supply-chain & docs parity checks
cargo deny --locked check
cargo deny --locked --manifest-path crates/monarr-ui/Cargo.toml check --config deny.toml
cargo deny --locked --manifest-path tools/tear/Cargo.toml check --config deny.toml advisories bans licenses
python3 scripts/ci/check_docs_parity.py
```

Additional targeted checks when modifying specific subsystems:

- **qBittorrent & external download clients (`crates/monarr-clients`, `crates/monarr-metainfo`, `crates/monarr-crossseed`, `crates/monarr-guardian`):**
  ```bash
  cargo clippy --locked -p monarr-clients --all-targets -- -D warnings
  cargo test --locked -p monarr-clients --all-targets -- --test-threads=2
  cargo test --locked -p monarr-crossseed --lib -- --test-threads=2
  cargo test --locked -p monarr-guardian --all-targets -- --test-threads=2
  cargo deny --locked check
  cargo deny --locked --manifest-path crates/monarr-ui/Cargo.toml check --config deny.toml
  ```
- **Embedded Leptos WASM UI & Headless Browser CSP Smoke (`crates/monarr-ui`, `crates/monarr-web/src/ui`, `tests/browser/`):**
  ```bash
  ./scripts/build_ui_wasm.sh
  (cd tests/browser && npm ci && npx --no-install playwright-core install chromium && MONARR_BIN=../../target/debug/monarr node csp-smoke.mjs)
  ```
  Both `wasm-opt` and `wasm-split` are mandatory (`scripts/build_ui_wasm.sh` fails closed without them; there is no unoptimized WASM bypass flag). The startup gzipped bundle (`monarr_ui_bg.wasm` + `monarr_ui.js` + `monarr_ui.css` + `monarr_boot.js`) must stay **<= 1 MiB (`1048576` bytes)** (warning above `921600` bytes / `900 KiB`), and the on-demand globe split (`globe.min.js` + `monarr_globe.js` + `monarr_globe_bg.wasm`) must stay **<= 64 KiB (`65536` bytes)**.
- **Python assistant, docs parity & verifier tooling (`docker/assistant/`, `scripts/`):**
  ```bash
  python3 -m unittest docker/assistant/test_assistant_server.py scripts/test_monarr_pr_verifier.py
  python3 scripts/ci/check_docs_parity.py --self-test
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

- **Conventional Commits:** Prefix commit titles with `<type>(<scope>): <summary>` (for example, `feat(qbit): ...`, `fix(web): ...`, `docs(community): ...`, `ci(repo): ...`).
- **Keep Changes Focused:** Preserve unrelated comments and docstrings, add targeted unit/integration tests for behavioral changes, and avoid unrelated refactors.
- **Pull Request Checklist:** Fill out every applicable item in [.github/PULL_REQUEST_TEMPLATE.md](.github/PULL_REQUEST_TEMPLATE.md). See [scripts/README.md](scripts/README.md) for an index of canonical build/CI scripts vs subsystem verification harnesses.
- **No `[skip ci]` on `main`:** Never include `[skip ci]` or `[ci skip]` in commits or merge messages targeting `main`. Both [Workspace CI](.github/workflows/ci.yml) and [Privacy & Security Guard](.github/workflows/privacy-security-guard.yml) are mandatory, non-bypassable status checks (see [docs/OPERATIONS.md](docs/OPERATIONS.md#5-release-verification--repository-governance)).

## Licensing & DCO

Monarr is dual-licensed under **MIT OR Apache-2.0** ([LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE)).

By submitting a contribution (pull request, patch, or commit) to this repository, you certify in accordance with the Developer Certificate of Origin (DCO) that:

1. You authored the contribution in whole or in part and have the right to submit it under the open-source licenses of this project; or
2. The contribution is based upon previous work covered under a compatible open-source license and is accurately attributed; and
3. You agree that your contribution is licensed under **MIT OR Apache-2.0** (as also reflected in Section 5 of the Apache License, Version 2.0), unless explicitly stated otherwise.

Signed commits (`git commit -S`) and `Signed-off-by` trailers are encouraged.
