<!--
  PRIVACY & REDACTION REMINDER:
  Before submitting this PR, verify that your diff, commit messages, and this
  description contain NO passkeys, tracker URLs, API tokens, passwords, LAN IPs,
  personal handles/emails, local workstation/volume paths, or untracked plan docs.
-->

## Summary

<!-- Concise summary of what this PR changes and why. -->

Closes #

## Component & Feature Scope

- [ ] `monarr` core / daemon / CLI (`bin/monarr`, `crates/monarr-*`)
- [ ] `monarr-bt` / `monarr-qbit-compat` / `monarr-capmail` (`crates/monarr-bt`, `crates/monarr-capmail`, `bin/monarr-bt`)
- [ ] `monarr-ui` / `monarr-web` (Leptos WASM UI, REST, `*arr` compat)
- [ ] `monarr-mcp` (MCP tools, resources, prompts)
- [ ] CI / Docker / Packaging / Documentation

## Verification

List the exact commands executed after your final edit:

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --locked --workspace --all-targets -- -D warnings`
- [ ] `cargo test --locked --workspace --lib`
- [ ] Lean feature checks (`bin/monarr/Cargo.toml`):
  - `cargo check --locked -p monarr --no-default-features`
  - `cargo check --locked -p monarr --no-default-features --features nas-mediacenter`
  - `cargo check --locked -p monarr --no-default-features --features "bt-native,mcp"`
- [ ] Targeted crate / script checks (if applicable):
  - `cargo test --locked -p monarr-bt --lib --tests` / `cargo test --locked -p monarr-capmail` / `cargo deny --manifest-path bin/monarr-bt/Cargo.toml --locked check`
  - `./scripts/build_ui_wasm.sh` (combined gzipped bundle `<= 1 MiB`)
  - `python3 -m unittest docker/assistant/test_assistant_server.py scripts/test_monarr_pr_verifier.py`

## Privacy, Security & Feature-Gate Checklist

- [ ] **Redaction & zero-leak hygiene:** No passkeys, private tracker URLs, API tokens, cookies, LAN IPs, personal names/handles, local workstation paths, `.env` secrets, or internal plan files appear anywhere in the diff or PR text.
- [ ] **Memory & dependency safety:** `#![forbid(unsafe_code)]` is preserved; no `openssl-sys` or unapproved dependencies added (`deny.toml`).
- [ ] **Feature-gate & API compatibility:** Default and lean Cargo profiles build cleanly; `/api/v1/*` and `*arr` compat endpoints remain additive.
- [ ] **BEP-27 & wire-identity integrity** *(if touching BT/qBit code)*: `bt-public-discovery` stays disabled by default, `-MNxxxx-` wire identity remains compile-time locked, and `redact_url_secrets` covers any new URL paths.
- [ ] **UI WASM & CSP compliance** *(if touching UI/web code)*: Bundle fits `<= 1 MiB` gzipped via `./scripts/build_ui_wasm.sh`, preserves strict CSP (`'wasm-unsafe-eval'`, no inline scripts), and uses zero Node.js runtime tooling.
- [ ] **Contribution licensing & DCO:** Submitted under `MIT OR Apache-2.0` (`LICENSE-MIT` / `LICENSE-APACHE`) per `CONTRIBUTING.md`.
