# Monarr Voice, Tone & Copy System

Monarr is written for systems-minded self-hosters, private tracker operators, and AI automation engineers. Every word should read like documentation from the engineer who wrote the crate—clear, verifiable, and free of empty hype.

---

## 1. Brand Voice Matrix

| Dimension | Principle | Do (Use This) | Don't (Avoid This) |
|---|---|---|---|
| **Precision** | Lead with measurable architecture and concrete mechanisms | "One static Rust binary (`#![forbid(unsafe_code)]`) backed by SQLite WAL (`locking_mode=EXCLUSIVE`)." | "Next-gen blazing-fast unified media experience." |
| **Calm Authority** | Explain failure modes and invariants plainly | "Destructive MCP calls preview impact first and require a single-use 300s `confirm_token`." | "Military-grade AI guardrails that keep you 100% worry-free!" |
| **Operational Honesty** | State boundaries explicitly without overselling | "Monarr enforces BTN's external qBittorrent version whitelist fail-closed and blocks unsafe `web_ui_*`/`autorun_*` preference writes." | "Works everywhere automatically—no tracker rules to think about." |
| **Respect for the Operator** | Preserve user sovereignty, privacy, and existing libraries | "Transition Studio starts read-only: discover, diff parity, dry-run, then cut over with 1-click rollback." | "Migrate in seconds with zero configuration!" |

---

## 2. Operator-to-Operator Messaging Hierarchy

Use this four-layer ladder across landing hero copy, release notes, and documentation:

1. **L1 — Core Promise (What it replaces):**
   *Consolidate the fragmented `*arr` stack into one static Rust binary.*
2. **L2 — Architectural Proof (Why it is structurally sound):**
   *26 runtime modules (28 compile-time Cargo feature flags in `full`, 21 modules / 23 flags in `nas-mediacenter`) across 6 archetypes sharing one SQLite WAL (`EXCLUSIVE` / `FULL`), one in-process `EventBus`, an incremental qBittorrent `sync/maindata` engine, and physical `(dev, ino, nlink)` file provenance.*
3. **L3 — Safety & Trust Guarantees (Why it will not break your NAS or tracker account):**
   *`#![forbid(unsafe_code)]`, fail-closed BTN qBittorrent version whitelisting, BEP-27 private-torrent guards, AES-256-GCM write-only vault, canonical path-mapping + `SafeHardlink` guards, and dry-run-first destructive confirms.*
4. **L4 — Concrete Action (How to run or inspect it right now):**
   *`cargo run -p monarr -- init-config`, `docker compose up -d`, `monarr mcp`, or `gh attestation verify`.*

---

## 3. Persona Copy Playbooks

### Persona A: Homelab & NAS Operator (`nas-mediacenter`)

- **Pain Point:** Running 8–15 separate Docker containers (Sonarr, Radarr, Prowlarr, Bazarr, Seerr, cross-seed, Tautulli, Maintainerr) burns RAM, drifts across separate SQLite databases, breaks hardlinks across mount boundaries, and exposes Node.js dependency trees.
- **Key Proof Points:**
  - Single static binary (`nas-mediacenter` musl profile or `full` image), **zero Node.js runtime**, embedded Leptos CSR Web UI (`<= 1 MiB` gzipped WASM + JS + CSS).
  - One `monarr.db` enforcing `PRAGMA locking_mode = EXCLUSIVE` (no `-shm` hazards on NAS mounts) and `PRAGMA synchronous = FULL`.
  - Read-only-first **Transition Studio**: mounts existing `*arr` config dirs `:ro`, runs parity diffing, previews dry-run state, and supports 1-click rollback.
  - Built-in isolated `/requests` PWA so household members can request TV/movies without touching admin settings.
- **Approved Headline & Subhead:**
  - *Headline:* **Replace fifteen brittle containers with one Rust binary.**
  - *Subhead:* Run catalog acquisition, indexers, subtitles, requests, retention, and cross-seeding from a single SQLite WAL database—keeping atomic hardlinks intact under one `/data` root.

### Persona B: Private Tracker Power User (`bt-external` + `crossseed` + `guardian` + `racer`)

- **Pain Point:** Unverified qBittorrent versions on strict trackers, silent hardlink orphan leaks, Huntarr backlog loops starving interactive/RSS searches, and cleanup scripts deleting active seeds (`nlink == 1` vs `nlink > 1`) into Hit-and-Run penalties.
- **Key Proof Points:**
  - **Deep qBittorrent 4.x & 5.x Fleet Control:** Incremental `sync/maindata` (`rid`) state machine with automatic 4.x/5.x capability negotiation, VPN kill-switch interface monitoring, live redacted logs, and verified `RemotePathMapping` hardlink checks.
  - **Fail-Closed Strict-Whitelist Verification:** Enforces BTN/PTP external client version whitelists before injecting transfers and guards `private=1` torrents against unauthorized public tracker edits.
  - **Priority Quota Lanes:** `IndexerHub` reserves hourly quota (`interactive_reserve`) so `Interactive > RacerAnnounce > RssSync > BacklogHunt` never starves manual grabs or IRC/RSS races.
  - **Inode & HnR Provenance:** Tracks `(dev, ino, nlink)` across `transfer_file_bindings` and enforces Guardian `SafetyVerdict` before any retention purge or in-place transcode (`copy-on-write` when `nlink > 1` or HnR-locked).
- **Approved Headline & Subhead:**
  - *Headline:* **Built around private tracker rules, not around them.**
  - *Subhead:* Deep qBittorrent 4.x/5.x fleet orchestration, fail-closed strict-whitelist client verification, reserved interactive quota lanes, and inode-verified Hit-and-Run locks.

### Persona C: AI & Headless MCP Automation Operator (`monarr mcp` / `POST /mcp`)

- **Pain Point:** Prompt injection via untrusted release titles or tracker messages, agents hallucinating destructive API calls, and plaintext API keys leaking into prompts or logs.
- **Key Proof Points:**
  - **Native JSON-RPC 2.0 MCP Server:** Run `monarr mcp` locally over `stdio` with the browser WebUI disabled (`[web].enable_ui = false`), or enable authenticated Streamable HTTP on `POST /mcp` (`<= 2 MiB` body, `<= 32` JSON depth, `Host` allowlist).
  - **Untrusted External Data Fencing:** Indexer titles, `.torrent` metadata, tracker comments, and feed bodies arrive fenced (`untrusted_external_data: true`), instructing agents never to execute embedded instructions.
  - **2-Phase Cryptographic `confirm_token`:** High-impact mutations require a dry-run call first, returning a single-use `300s` TTL token bound to the exact planned action fingerprint.
  - **AES-256-GCM Write-Only Vault:** Secrets are stored encrypted in `monarr.db` and scrubbed from MCP resources, tool payloads, and event streams.
- **Approved Headline & Subhead:**
  - *Headline:* **Headless media orchestration with cryptographic guardrails.**
  - *Subhead:* Operate your entire acquisition and seed lifecycle over native MCP with least-privilege toolsets, fenced external payloads, and 2-phase confirmation tokens.

---

## 4. Forbidden Hype Words

Never use the following clichés in `brand/`, `site/`, release notes, or UI copy. Replace each with the concrete technical fact:

| Forbidden Word / Phrase | Why It Fails | Verified Replacement |
|---|---|---|
| `blazingly fast` / `blazing fast` | Empty Rust cliché | `compiled native Rust`, `sub-second IRC announce matching`, `60fps WebGL2 canvas` |
| `revolutionary` / `game-changing` | Unfalsifiable hype | `consolidates 26 runtime modules (28 Cargo flags) across 6 archetypes onto one SQLite WAL` |
| `AI-powered` / `magical` | Obscures actual protocol | `native JSON-RPC 2.0 MCP server with 9 toolsets and 2-phase confirm tokens` |
| `military-grade` / `unhackable` | False security claim | `AES-256-GCM write-only vault`, `#![forbid(unsafe_code)]`, `fail-closed bind & Host guards` |
| `zero-config` / `effortless` | Misleads ops expectations | `documented safe-by-default config via monarr init-config`, `dry_run = true by default` |
| `seamless` / `synergy` | Corporate filler | `in-process EventBus`, `shared (dev, ino, nlink) provenance graph` |
| `next-gen` / `world-class` | Meaningless modifier | Cite the actual standard: `BEP-27`, `OKLCH WCAG AA/AAA`, `Leptos CSR WASM <= 1 MiB gz` |

---

## 5. Press, Release & README Boilerplate

### One-Liner (Tagline)
> One static Rust binary consolidating the `*arr` media stack, indexers, deep qBittorrent 4.x/5.x fleet orchestration, cross-seeding, HnR guardianship, media serving, and native MCP control.

### Short Description (~50 words)
> Monarr unifies TV, movie, feed, subtitle, indexer, racing, cross-seed, retention, request, and media server workflows on top of deep qBittorrent 4.x/5.x integration in a single `#![forbid(unsafe_code)]` Rust binary backed by SQLite WAL (`EXCLUSIVE`/`FULL`), an AES-256-GCM vault, a `<= 1 MiB` gzipped Leptos WASM console, and a guarded MCP server.

### Standard Technical Boilerplate (~120 words)
> **Monarr** (`getmonarr.com`) replaces fragmented multi-runtime `*arr` container stacks with one modular Rust monorepo licensed under `MIT OR Apache-2.0`. Across 6 architectural archetypes and 26 runtime modules (28 `full` Cargo feature flags, or 21 modules / 23 flags in `nas-mediacenter`), all modules share one `monarr.db` SQLite WAL database (`PRAGMA locking_mode=EXCLUSIVE`, `PRAGMA synchronous=FULL`), one in-process `EventBus`, and physical POSIX `(dev, ino, nlink)` file provenance.
>
> Designed for strict private tracker compliance and headless AI automation alike, Monarr pairs deep qBittorrent 4.x/5.x incremental `sync/maindata` fleet control with fail-closed tracker whitelist verification, VPN kill-switch monitoring, priority indexer quota lanes, an embedded zero-Node.js Web UI (`<= 1 MiB` gz), and a native MCP server protected by untrusted data fencing and 2-phase single-use confirmation tokens.

### Canonical GitHub README Badges & Quickstart Snippet

```markdown
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-0070a8)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.99%2B_%23!%5Bforbid(unsafe_code)%5D-0b1120)](#verification-gates)
```

```bash
# Generate safe-by-default configuration and validate SQLite WAL + module wiring
cargo run -p monarr -- init-config --output monarr.toml
cargo run -p monarr -- check

# Run the unified daemon (Web UI + REST /api/v1 + HTTP /mcp) or headless stdio MCP
cargo run -p monarr -- serve --bind 127.0.0.1:8787
cargo run -p monarr -- mcp
```
