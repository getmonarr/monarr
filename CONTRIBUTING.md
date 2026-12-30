# Contributing to Monarr

[Documentation](docs/README.md) · [Script guide](scripts/README.md) · [Pull request checklist](.github/PULL_REQUEST_TEMPLATE.md) · [Code of conduct](CODE_OF_CONDUCT.md)

Start with the smallest change that reproduces a problem or improves a workflow. For a bug, include a failing test or a short, repeatable example. For a documentation change, check the example against the current binary or source and follow its links.

**Report vulnerabilities and credential leaks [privately](SECURITY.md#reporting-a-vulnerability).** Report conduct concerns to [conduct@getmonarr.com](mailto:conduct@getmonarr.com).

## Choose a starting point

| Change | Start here | Check locally |
|---|---|---|
| Documentation, configuration examples or packaging | [Documentation map](docs/README.md) and [example configuration](monarr.example.toml) | [Documentation and packaging](#documentation-and-packaging) |
| Daemon or library behavior | [CLI entry point](bin/monarr/src/main.rs), [features](bin/monarr/Cargo.toml) and the affected crate | [Change-specific checks](#run-checks-for-your-change) and [workspace tests](#workspace-tests) |
| External download clients | [qBittorrent](docs/QBITTORRENT_INTEGRATION.md) or [Transmission](docs/TRANSMISSION_INTEGRATION.md) | [Client tests](#client-tests) |
| Web app, public site or brand | [Leptos UI](crates/monarr-ui), [site](site) and [brand assets](brand/README.md) | [UI and site checks](#ui-and-site-checks) |
| Build scripts and release tooling | [Scripts](scripts/README.md) and [MediaCenter release guide](scripts/release/README.md) | [Script tests](#script-tests) |

The [standalone BitTorrent daemon](https://github.com/getmonarr/monarr-bt) has its own repository. Changes to Monarr’s [embedded transport crate](crates/monarr-bt) and Swarm integration belong here.

## Set up the toolchain

Run commands from the repository root. [Rustup configuration](rust-toolchain.toml) pins Rust 1.99.1 with rustfmt, Clippy and `wasm32-unknown-unknown`. The [workspace](Cargo.toml) declares Rust 1.99 as its minimum. The UI and `tools/tear` have separate manifests and lockfiles.

```bash
rustup show active-toolchain
cargo fetch --locked
cargo check --locked -p monarr --bin monarr
```

For multiple worktrees, you can share an absolute `CARGO_TARGET_DIR` and optionally use `RUSTC_WRAPPER=sccache`. The [workspace manifest](Cargo.toml) sets `[profile.dev]` to `debug = "line-tables-only"` and `[profile.dev.package."*"]` to `debug = false` (inherited by `[profile.test]`) to keep debug artifacts small and linking fast. The UI build respects `CARGO_TARGET_DIR` (otherwise `target-wasm/`) and caches its compiled `monarr_js`/`monarr_css` helper binaries under `$WASM_TARGET_DIR/helper-bin/`. Keep build caches out of Git.

## Run checks for your change

The [verification planner](bin/xtask/src/verify.rs) takes explicit repository-relative paths. Preview its JSON list first. Add `--run` to execute the checks for those paths.

```bash
cargo run --locked -p xtask -- verify crates/monarr-clients/src/lib.rs
cargo run --locked -p xtask -- verify --run crates/monarr-clients/src/lib.rs
```

The planner runs Cargo checks offline and clears proxy variables for Cargo tests. Fetch dependencies for each affected manifest first. When no rule matches, it falls back to a workspace check. Run the documentation checks separately for prose changes.

## Verification gates

[Workspace CI](.github/workflows/ci.yml) defines the full matrix. Use a dedicated shell for the following commands so the proxy changes only affect local tests. Direct loopback connections keep HTTP and download-client fixtures local.

```bash
unset HTTP_PROXY HTTPS_PROXY ALL_PROXY http_proxy https_proxy all_proxy
export NO_PROXY="127.0.0.1,localhost" no_proxy="127.0.0.1,localhost"
```

### Documentation and packaging

```bash
cargo test --locked -p xtask docs_parity::
cargo run --locked -p xtask -- docs-parity
```

Look for `DOCS_PARITY_OK`. This covers the documented Content Security Policy (CSP), toolchain pins, container startup, Unraid XML, notices, changelog, Binaryen references and executable bits. Review links and example commands separately.

### Formatting and linting

```bash
cargo fmt --all -- --check
cargo fmt --manifest-path crates/monarr-ui/Cargo.toml --all -- --check
cargo fmt --manifest-path tools/tear/Cargo.toml --all -- --check

cargo clippy --locked --workspace --all-targets -- -D warnings
cargo clippy --locked --manifest-path crates/monarr-ui/Cargo.toml --target wasm32-unknown-unknown --all-targets -- -D warnings
cargo clippy --locked --manifest-path tools/tear/Cargo.toml --all-targets -- -D warnings
```

### Workspace tests

Run the daemon tests serially to limit contention for exclusive SQLite locks. `[profile.dev]` already limits debug info to line tables for workspace crates and disables it for dependencies; setting both debug profiles to `0` reduces memory use further in CI.

```bash
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
cargo test --locked --workspace --exclude monarr --all-targets -- --test-threads=2
cargo test --locked -p monarr --all-targets -- --test-threads=1
CARGO_TARGET_DIR=target-ui-host cargo test --locked --manifest-path crates/monarr-ui/Cargo.toml -- --test-threads=2
CARGO_TARGET_DIR=target-tear cargo test --locked --manifest-path tools/tear/Cargo.toml -- --test-threads=2
cargo run --locked -p xtask -- chaos --run
```

### Feature combinations and dependencies

Keep optional modules out of builds that omit them. Run the lean profiles from [the daemon manifest](bin/monarr/Cargo.toml) and check all three lockfiles using `cargo-deny`.

```bash
cargo clippy --locked -p monarr --no-default-features --bins -- -D warnings
cargo clippy --locked -p monarr --no-default-features --features nas-mediacenter --bins -- -D warnings
cargo clippy --locked -p monarr --no-default-features --features arr-ecosystem --bins -- -D warnings
cargo clippy --locked -p monarr --no-default-features --features "bt-external,mcp" --bins -- -D warnings
cargo deny --locked check
cargo deny --locked --manifest-path crates/monarr-ui/Cargo.toml check
cargo deny --locked --manifest-path tools/tear/Cargo.toml check advisories bans licenses
```

### Client tests

For client, metainfo, cross-seeding or Guardian changes, exercise client policy and recovery as well as the crate you edited.

```bash
cargo clippy --locked -p monarr-clients --all-targets -- -D warnings
cargo test --locked -p monarr-clients --all-targets -- --test-threads=2
cargo test --locked -p monarr-crossseed --lib -- --test-threads=2
cargo test --locked -p monarr-guardian --all-targets -- --test-threads=2
```

### UI and site checks

For the public website or brand assets, validate the staged site and the embedded app’s bundle checks. The website command writes a local build under `deploy/website/dist/`.

```bash
cargo run --locked -p xtask -- website
cargo run --locked -p xtask -- bundle
```

For the embedded app, install the matching [wasm-bindgen CLI](crates/monarr-ui/Cargo.toml) (0.2.130), Binaryen (CI pins `version_134.a`), Python 3 and Node.js (CI uses 22). Both `wasm-opt` and `wasm-split` are required. Node runs build-time validation and Playwright tests. The daemon does not need Node at runtime.

Rebuild the daemon **after** packaging the UI so Chromium tests the new embedded assets. With a custom Cargo target directory, point `MONARR_BIN` at its absolute binary path.

```bash
./scripts/build_ui_wasm.sh
cargo build --locked -p monarr --no-default-features --features nas-mediacenter --bin monarr
(
  export MONARR_BIN="$PWD/target/debug/monarr"
  cd tests/browser && npm ci &&
    npx --no-install playwright-core install chromium &&
    node csp-smoke.mjs --self-test &&
    node csp-smoke.mjs
)
```

The [bundle checker](bin/xtask/src/bundle.rs) caps the gzipped startup files at 2 MiB and warns above 1,800 KiB. It also limits the globe with loader to 64 KiB, Swarm to 128 KiB, Operations and Settings to 512 KiB each, and other lazy JavaScript to 32 KiB per module and 64 KiB combined.

### Script tests

```bash
python3 -m unittest docker/assistant/test_assistant_server.py scripts/test_monarr_pr_verifier.py
python3 -m unittest scripts/release/test_module_gate.py scripts/release/test_restore_set.py
```

## Preserve compatibility and privacy

- Keep `unsafe_code = "forbid"` in the workspace and UI. Use the configured rustls and ring stack for TLS. [Dependency policy](deny.toml) bans `openssl-sys`.
- Preserve additive changes to `/api/v1/*` and `*arr` compatibility endpoints. Keep the [legacy backend mapping](crates/monarr-core/src/types.rs) from `native_bt` to `qbittorrent`.
- Preserve [tracker rules](crates/monarr-core/src/policy.rs). If a required external client version cannot be verified, refuse the operation. Keep qBittorrent preference writes behind the server allowlist. Reject `web_ui_*` and `autorun_*` and pass `log/main` and `log/peers` through `redact_url_secrets`.
- Keep the embedded Leptos/WASM app compatible with the [web CSP](SECURITY.md#browser-and-api-access). Avoid inline scripts, inline styles and unsafe HTML insertion.
- Use synthetic data, `127.0.0.1` and `.example` domains in examples and fixtures. Remove credentials, cookies, passkeys, full tracker URLs, private torrents, LAN addresses, personal details, workstation paths, mounted volumes and private NAS paths from code, logs, screenshots and PR text.
- Keep private plans, keys, database files and environment files out of Git. Use `.env.example` for placeholders. Review [.gitleaks.toml](.gitleaks.toml) and run the local checks before pushing.

```bash
gitleaks protect --staged --no-banner --redact
gitleaks detect --source . --no-git --no-banner --redact
```

## Open a pull request

1. Keep the diff focused. Preserve unrelated comments and add tests for changed behavior.
2. Use Conventional Commits, for example `fix(web): preserve the selected library after refresh`. Omit `[skip ci]` and `[ci skip]` from commits and merge messages targeting `main`.
3. Complete the [pull request checklist](.github/PULL_REQUEST_TEMPLATE.md). Include the checks you ran and explain any gaps. Both [Workspace CI](.github/workflows/ci.yml) and the [Privacy & Security Guard](.github/workflows/privacy-security-guard.yml) are required for `main`. See the [operations guide](docs/OPERATIONS.md) for release verification and branch rules.

## Licensing & DCO

Monarr is dual-licensed under **MIT OR Apache-2.0** ([LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE)).

By submitting a contribution (pull request, patch, or commit) to this repository, you certify in accordance with the Developer Certificate of Origin (DCO) that:

1. You authored the contribution in whole or in part and have the right to submit it under the open-source licenses of this project; or
2. The contribution is based upon previous work covered under a compatible open-source license and is accurately attributed; and
3. You agree that your contribution is licensed under **MIT OR Apache-2.0** (as also reflected in Section 5 of the Apache License, Version 2.0), unless explicitly stated otherwise.

Signed commits (`git commit -S`) and `Signed-off-by` trailers are encouraged.
