# Monarr Brand Guidelines

**Version:** 0.1.0  
**Canonical Domain:** `getmonarr.com` · **Organization & Repo:** `github.com/getmonarr/monarr` · **License:** `MIT OR Apache-2.0`

---

## 1. Positioning & Product Truth

Monarr is a single-binary, modular Rust control plane that consolidates the `*arr` media automation stack onto one shared **SQLite WAL + `EventBus`** substrate. Instead of running fifteen separate `.NET`, Python, and Go daemons with duplicated databases, polling loops, and fragile HTTP glue, Monarr compiles up to 26 runtime modules (28 `full` Cargo feature flags, or 21 modules / 23 flags in `nas-mediacenter`) across 6 architectural archetypes into one static Rust binary (`#![forbid(unsafe_code)]`) with zero Node.js runtime:

- **6 Consolidated Archetypes (26 Runtime Modules):**
  1. **Catalog Acquisition (6):** `media-tv` (Sonarr), `media-movies` (Radarr), `media-feeds` (Pinchflat / Podgrab), `media-music`, `media-books`, `media-illustrated` sharing `ArrCatalogDomain`
  2. **Discovery & Signal (3):** `indexers` (Prowlarr), `racer` (autobrr), `horizon` (release & radar intelligence) sharing `TokenBucket`, `CircuitBreaker`, and `HourlyQuotaBudget` priority lanes
  3. **Transport & Seed Lifecycle (4):** `bt-external` (deep qBittorrent 4.x/5.x fleet engine + Transmission), `usenet` (SABnzbd / NZBGet), `crossseed` (cross-seed), `guardian` (qbit_manage / HnR safety) — plus the `maker` (mkbrr) Cargo feature flag
  4. **Post-Import Ops (4):** `media-subtitles` (Bazarr), `transcode` (Tdarr / Unmanic / FileFlows), `integrity` (Checkrr), `collections` (Kometa / PMM)
  5. **Policy & Scoring-as-Code (1):** `policy-sync` (Recyclarr / Profilarr / Configarr) with dry-run drift diffing
  6. **Requests, Retention & Ops (8):** `requests` (Seerr / Overseerr / Jellyseerr), `retention` (Maintainerr / Janitorr), `notifications` (Notifiarr), `live-tv` (Dispatcharr / Tunarr), `mediaserver`, `plex`, `web` (Leptos CSR WASM), `mcp`
- **Hard Operational Guarantees:**
  - `monarr.db` enforces `PRAGMA locking_mode = EXCLUSIVE` (preventing `-shm` lock file hazards) and `PRAGMA synchronous = FULL` with clean WAL checkpointing on shutdown.
  - Credentials live in an **AES-256-GCM write-only Vault** and are automatically redacted from REST, WebSocket, and MCP outputs.
  - Private tracker integrity is enforced fail-closed: BTN/PTP external client version whitelist and `<= 3` egress-IP enforcement on qBittorrent/Transmission, **BEP-27** tracker guards on `private=1` torrents, verified `RemotePathMapping` hardlink checks, and POSIX `(dev, ino, nlink)` + Guardian HnR locks before deletion or transcoding.
  - AI/automation control runs natively over **MCP** (`monarr mcp` stdio or authenticated HTTP `/mcp`) with untrusted external data fencing and a **2-phase single-use `confirm_token`** (`300s` TTL) for destructive actions.

The visual brand reflects that engineering philosophy: **precision obsidian telemetry, deterministic geometry, zero visual bloat, and legible contrast under real operational load.**

---

## 2. Visual System & Console Architecture

Monarr shares one unified design language across its embedded Web UI (`crates/monarr-ui`, Leptos CSR WASM + JS + CSS `<= 1 MiB` gzipped), transactional email templates, and public documentation site (`getmonarr.com`):

- **7-Landmark Control Plane + Requests PWA:** The desktop console anchors on a collapsible left landmark rail (`Overview`, `Library`, `Schedule`, `Pipeline`, `Swarm Globe`, `Operations`, `Settings`, plus integrated `Requests` / isolated `/requests` PWA and `⌘K` command palette).
- **Theme Polarity:** Dark-first Precision Slate/Obsidian (`oklch(0.145 0.012 252)`) for low-glare NOC and homelab operation, paired with a high-contrast Light Paper (`oklch(0.968 0.005 248)`) theme.
- **Zero CSS `zoom`:** Density (`comfortable` vs `compact`) and UI scale (`90%`–`125%`) adjust pure `rem` tokens and padding variables rather than non-standard `zoom` transforms.
- **Privacy & Operator Safety:** Global Incognito toggle blurs `.sensitive-text` fields (`filter: blur(7px)`) for safe screenshots and screen sharing; destructive mutations enforce dry-run-first two-phase confirmation.

---

## 3. Logo Mark Construction, Clearspace & Misuse Rules

### 3.1 64×64 Mark Anatomy (`brand/svg/monarr-mark.svg`)

The Monarr mark combines a chamfered obsidian monolith **`M`** with a 45° **orbital telemetry ring**:

| Element | Geometry (`viewBox="0 0 64 64"`) | Engineering Meaning |
|---|---|---|
| **Outer Frame** | `60×60` rounded squircle at `(2, 2)`, `rx="15"`, `1.5px` inner rim (`rx="14.25"`) | Single-binary containment; crisp icon legibility across favicons and OS docks |
| **Dashed Orbital Track** | Circle centered at `(32, 32)`, `r="23.5"`, `1px` dashed (`2.5 3.5`) at 16% accent opacity | Continuous swarm & indexer telemetry baseline |
| **Active Telemetry Arc** | `23.5px` radius sweeping arc (`2px` dark / `2.2px` light, round linecap) | Active pipeline synchronization and orbital peer routing |
| **NE Telemetry Beacon** | Node centered at `(48.62, 15.38)` (`45°` azimuth): `2.4px` solid core + `4.6px` translucent halo | Live status beacon anchored in the upper-right quadrant |
| **Monolith `M` Glyph** | Centered `30×27` bounding box (`x: 17..47`, `y: 18.5..45.5`), `5.6px` vertical stems, crisp chevron vertex | Structural solidity and geometric permanence |

### 3.2 Wordmark & Lockups

- **Geometric Wordmark (`220×40`):** Path-locked uppercase geometric sans `MONARR`. The first four glyphs (`MONA`) render in primary ink (`#f3f6fb` dark / `#0b1120` light); the trailing **`RR`** renders in Signal Cyan (`#32c5f4` dark / `#0070a8` light) as a deliberate nod to Monarr's `*arr` consolidation heritage.
- **Horizontal Lockup (`280×64`):** `56×56` scaled mark (`0.875×` at `(4, 4)`) paired with the geometric wordmark at `x=76`. Preferred for navigation headers, documentation tops, and wide banners.
- **Stacked Lockup (`200×140`):** Centered mark above `MONARR` and `GETMONARR.COM` sub-label. Used on hero badges, modal auth gates, and square social cards.
- **512×512 App Icon (`monarr-app-icon.svg`):** `480×480` beveled squircle (`rx=112`), dual concentric orbital tracks (`r=204`, `r=184`), cardinal alignment ticks, and multi-stop telemetry halo for macOS, PWA (`192×192`, `512×512`), and Apple Touch (`180×180`) targets.
- **Email Badge (`monarr-email-badge.svg`):** Rounded `#38bdf8` → `#0284c7` cyan squircle (`rx=16`) with pure `#ffffff` `M` matching `bin/monarr/src/email_template.rs` for email client compatibility.

### 3.3 Clearspace & Minimum Sizes

- **Clearspace:** Maintain an unobstructed margin of at least **`0.25×` mark width** (`16px` around the `64×64` mark, or half the height of the `M` glyph) on all four sides.
- **Minimum Reproduction Sizes:**

| Asset | Minimum Width / Size | Notes |
|---|---|---|
| `monarr-mark.svg` / `favicon-16.png` | `16 × 16 px` | Raster favicons (`16×16`, `32×32`) only; for UI display with orbital ring clarity use `>= 24 × 24 px` |
| `monarr-mark-mono-*.svg` | `20 × 20 px` | Single-color print, terminal docs, or high-contrast monochrome badges |
| `monarr-wordmark-*.svg` | `88 px` wide | Never shrink below `16px` cap-height |
| `monarr-lockup-horizontal-*.svg` | `120 px` wide (`28px` height) | Mobile web header floor (`390px` viewport) |
| `monarr-lockup-stacked-*.svg` | `96 px` wide | Square/vertical badges and cover cards |

### 3.4 Variant Selection & Misuse Rules

- **Polarity Pairing:** Always match dark assets (`*-dark.svg`, `monarr-mark.svg`) to dark obsidian/slate surfaces and light assets (`*-light.svg`, `monarr-mark-light.svg`) to white or light-paper surfaces. In web markup, pair `.theme-img-dark` and `.theme-img-light` so CSS swaps polarity atomically on `:root[data-theme="light"]`.
- **Prohibited Treatments (Do Not):**
  - Do **not** substitute a system font for the path-locked `MONARR` wordmark.
  - Do **not** stretch, skew, shear, or crop the squircle frame or orbital beacon.
  - Do **not** rotate the orbital beacon away from the 45° northeast quadrant (`(48.62, 15.38)` on `64×64`).
  - Do **not** apply neon drop-shadows, heavy outer glows, or rainbow gradients to monochrome marks (`monarr-mark-mono-*`).
  - Do **not** place the dark-mode cyan wordmark (`#32c5f4` `RR`) directly over `#ffffff` light paper; always switch to the deep light-mode Signal Cyan (`#0070a8`).

---

## 4. OKLCH Color Architecture & WCAG Contrast Tables

Monarr authors all UI and web tokens in **perceptually uniform OKLCH** (`crates/monarr-ui/styles/00-tokens.css`, exported as W3C DTCG JSON in `brand/tokens/monarr-tokens.json` and portable CSS in `brand/tokens/monarr-tokens.css`). sRGB hex values below are computed via **CSS Color Level 4 OKLCH chroma-reduction gamut mapping** so digital and print consumers match modern browsers accurately.

> **Canonical SVG / Email Brand Anchors:** While CSS surfaces live in `oklch(...)`, vector assets and email templates use `#080c14` / `#0b1120` (Obsidian Slate), `#32c5f4` (Dark Signal Cyan), and `#0070a8` (Light Signal Cyan).

### 4.1 Elevation & Ink Hierarchy

| Token | Dark OKLCH | Dark Hex | Light OKLCH | Light Hex | Role |
|---|---|---|---|---|---|
| `--bg-canvas` | `oklch(0.145 0.012 252)` | `#070a0f` | `oklch(0.968 0.005 248)` | `#f2f5f8` | Primary viewport canvas |
| `--bg-rail` | `oklch(0.165 0.014 252)` | `#0a0f14` | `oklch(0.985 0.004 248)` | `#f8fafd` | Navigation rail & site footer |
| `--bg-surface` | `oklch(0.195 0.014 252)` | `#10151b` | `oklch(1 0 0)` | `#ffffff` | Cards, panels, tables |
| `--bg-elevated` | `oklch(0.228 0.015 252)` | `#171d23` | `oklch(0.955 0.006 248)` | `#edf1f4` | Raised controls, popovers |
| `--bg-inset` | `oklch(0.125 0.011 252)` | `#04070a` | `oklch(0.938 0.008 248)` | `#e6ebf0` | Inputs, code blocks, terminal wells |
| `--border-subtle` | `oklch(0.265 0.014 252)` | `#20262c` | `oklch(0.91 0.007 248)` | `#dee2e6` | Hairline dividers |
| `--border` | `oklch(0.315 0.015 252)` | `#2c3239` | `oklch(0.855 0.01 248)` | `#cad0d6` | Default control strokes |
| `--border-strong` | `oklch(0.41 0.018 252)` | `#434b54` | `oklch(0.74 0.014 248)` | `#a4acb3` | Focused / active strokes |
| `--ink-1` | `oklch(0.955 0.006 250)` | `#edf0f4` | `oklch(0.205 0.018 252)` | `#11181f` | Headings & primary copy |
| `--ink-2` | `oklch(0.815 0.012 250)` | `#bdc3ca` | `oklch(0.36 0.018 252)` | `#363e47` | Secondary prose & labels |
| `--ink-3` | `oklch(0.655 0.014 250)` | `#8a9299` | `oklch(0.51 0.016 252)` | `#60676f` | Metadata, timestamps, hints |
| `--ink-on-accent` | `oklch(0.14 0.02 230)` | `#020b10` | `oklch(0.99 0.004 220)` | `#f9fcfe` | Ink inside solid `--accent` buttons |

### 4.2 Semantic Accent Families (6 Signals)

Every status signal pairs a base chromatic token (`--ok`, `--warn`, etc.) for indicators/borders/bars with a dedicated high-contrast **`*-fg`** ink token for readable labels on both surfaces and tinted `*-bg` pills.

| Family | Meaning | Dark Base (`*-fg`) | Light Base (`*-fg`) | Dark `*-fg` on `bg-surface` | Light `*-fg` on `bg-surface` |
|---|---|---|---|---|---|
| **Signal Cyan (`accent`)** | Brand accent, primary CTA, active orbital routes | `#00c2e6` (`#5eddfe`) | `#007190` (`#00556e`) | **11.57:1 (AAA)** | **8.32:1 (AAA)** |
| **Emerald OK (`ok`)** | Healthy daemon, seeding, verified SHA-1/hardlink | `#48c063` (`#80dd8f`) | `#007f30` (`#00541e`) | **11.05:1 (AAA)** | **9.18:1 (AAA)** |
| **Sky Info (`info`)** | Telemetry notice, disabled-by-config, neutral metadata | `#52a6f8` (`#95c9ff`) | `#006abe` (`#004b8a`) | **10.55:1 (AAA)** | **8.85:1 (AAA)** |
| **Amber Warn (`warn`)** | Degraded queue, quota reserve warning, HnR alert | `#f4a500` (`#ffc669`) | `#bb7400` (`#7d4600`) | **11.82:1 (AAA)** | **7.64:1 (AAA)** |
| **Crimson Danger (`danger`)** | Failed check, blocked path, destructive 2-phase action | `#f84b4e` (`#ffa59f`) | `#c90d23` (`#a30018`) | **9.72:1 (AAA)** | **8.17:1 (AAA)** |
| **Ultraviolet MCP (`violet`)** | Native MCP protocol, AI agent tools, policy-as-code | `#9f84fa` (`#c8bdff`) | `#6f49ca` (`#572fa7`) | **10.64:1 (AAA)** | **8.86:1 (AAA)** |

### 4.3 Verified WCAG 2.1 Contrast Ratios

All ratios below are computed from sRGB relative luminance (`brand/tokens/monarr-tokens.json`):

| Foreground / Background Pair | Dark Ratio (Level) | Light Ratio (Level) |
|---|---|---|
| `--ink-1` on `--bg-canvas` | **17.34:1 (AAA)** | **16.34:1 (AAA)** |
| `--ink-1` on `--bg-surface` | **16.04:1 (AAA)** | **17.88:1 (AAA)** |
| `--ink-1` on `--bg-elevated` | **14.86:1 (AAA)** | **15.75:1 (AAA)** |
| `--ink-1` on `--bg-inset` | **17.67:1 (AAA)** | **14.91:1 (AAA)** |
| `--ink-2` on `--bg-surface` | **10.32:1 (AAA)** | **10.84:1 (AAA)** |
| `--ink-2` on `--bg-inset` | **11.37:1 (AAA)** | **9.04:1 (AAA)** |
| `--ink-3` on `--bg-canvas` | **6.28:1 (AA)** | **5.23:1 (AA)** |
| `--ink-3` on `--bg-surface` | **5.81:1 (AA)** | **5.73:1 (AA)** |
| `--ink-3` on `--bg-inset` | **6.40:1 (AA)** | **4.77:1 (AA)** |
| `--ink-on-accent` on `--accent` | **9.32:1 (AAA)** | **5.41:1 (AA)** |
| `--danger-solid-ink` on `--danger-solid-bg` | **6.36:1 (AA)** | **6.36:1 (AA)** |
| `--accent-fg` on `--accent-bg` (over `bg-surface`) | **9.14:1 (AAA)** | **7.23:1 (AAA)** |
| `--ok-fg` on `--ok-bg` (over `bg-surface`) | **8.78:1 (AAA)** | **7.88:1 (AAA)** |
| `--info-fg` on `--info-bg` (over `bg-surface`) | **8.30:1 (AAA)** | **7.57:1 (AAA)** |
| `--warn-fg` on `--warn-bg` (over `bg-surface`) | **9.06:1 (AAA)** | **6.64:1 (AA)** |
| `--danger-fg` on `--danger-bg` (over `bg-surface`) | **8.18:1 (AAA)** | **6.72:1 (AA)** |
| `--violet-fg` on `--violet-bg` (over `bg-surface`) | **8.41:1 (AAA)** | **7.56:1 (AAA)** |

> **Accessibility Rule — Light `--warn` vs `--warn-fg`:** In Light mode, `--warn` (`oklch(0.62 0.165 68)`, `#bb7400`) measures **3.74:1** against `#ffffff` (`bg-surface`), meeting WCAG 2.1 non-text UI contrast (`>= 3.0:1`). Always use **`--warn-fg`** (`7.64:1` AAA) for small warning text, badge labels, and inline notices.
>
> **CVD-Safe Semantics:** Never encode status by hue alone. Pair semantic badge tones with explicit text (`Running`, `Degraded`, `Failed`) and a geometric icon or status dot.

---

## 5. Typography & Numeric Precision

Both the Leptos WASM dashboard (`script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; connect-src 'self'`) and `getmonarr.com` (`script-src 'self'; style-src 'self'; connect-src 'none'`) operate under a **zero-external-CDN strict Content Security Policy** with `font-src 'self'` and zero inline styles or scripts. All typography relies on crisp system-native font stacks with zero external `@import` or remote font fetches:

- **UI & Editorial Sans (`--font-sans`):** `ui-sans-serif, -apple-system, BlinkMacSystemFont, "Segoe UI", "Inter", system-ui, sans-serif`
- **Tabular Monospace (`--font-mono`):** `ui-monospace, SFMono-Regular, "SF Mono", Menlo, Monaco, Consolas, monospace` paired with `font-variant-numeric: tabular-nums` on all speeds, ratios, info-hashes, timestamps, ports, and KPI figures.
- **Scale Hierarchy:**
  - **Console tokens (`00-tokens.css`):** `--text-xs` (`0.75rem` / `12px` floor), `--text-sm` (`0.8125rem` / `13px`), `--text-base` (`0.875rem` / `14px`), `--text-md` (`0.9375rem` / `15px`), `--text-lg` (`1.125rem` / `18px`), `--text-xl` (`1.375rem` / `22px`), `--text-2xl` (`1.75rem` / `28px`).
  - **Editorial web tokens (`site/css/tokens.css`):** `--text-hero` (`clamp(2.5rem, 5.5vw, 4.5rem)`), `--text-h1` (`clamp(2rem, 4vw, 3.25rem)`), `--text-h2` (`clamp(1.5rem, 2.8vw, 2.25rem)`), `--text-h3` (`1.1875rem`).

---

## 6. Iconography

UI icons (`crates/monarr-ui/src/components/icons.rs`) follow a strict geometric contract:
- `24 × 24` integer `viewBox` with `fill="none"`, `stroke="currentColor"`, `stroke-width="2"`, `stroke-linecap="round"`, `stroke-linejoin="round"`.
- Default sizes: `16px` inside buttons/rail items, `18px` for header brand badges, `13px` inside compact inline controls.
- Always pair icon-only controls with `aria-label`, `title`, and `>= 44×44 px` touch hit areas on mobile viewports (`<= 768px`).

---

## 7. Orbital Telemetry Motion & Reduced Motion

Motion in Monarr communicates live network and pipeline state—never decorative distraction:
- **Orbital Telemetry Cadence:** `globe.js` (WebGL2/2D peer swarm) and `globe-canvas.js` (marketing hero swarm) render smooth `60fps` orbital arcs, peer pulses, and dark/light theme transitions (`monarr:themechange`) in Signal Cyan and Emerald OK.
- **Micro-Transitions:** Interactive state feedback (`hover`, `active`, `copy-btn` confirmation, mobile drawer slide) stays within **`0.12s–0.20s ease`** so power-console interactions feel immediate.
- **No Unsolicited Kinetic Noise:** Never introduce bouncy spring overshoots, infinite attention-seeking pulsing on idle CTAs, or parallax scroll hijacking.
- **`prefers-reduced-motion: reduce`:** All CSS animations and transitions collapse to `0.01ms` (`scroll-behavior: auto`), and canvas telemetry loops (`globe-canvas.js` / `globe.js`) immediately pause on a clean, legible static orbital frame.

---

## 8. Voice & Tone Summary

Monarr speaks **operator-to-operator**: direct, falsifiable, architecture-literate, and respectful of user infrastructure and tracker rules. State exact mechanisms (`PRAGMA locking_mode=EXCLUSIVE`, `BEP-27 private=1`, POSIX `(dev, ino, nlink)`, `confirm_token`) rather than vague marketing adjectives. See [`VOICE_AND_COPY.md`](./VOICE_AND_COPY.md) for complete messaging matrices, persona playbooks, and boilerplate.

---

## 9. Open-Source Licensing & Trademark Guidance

- **Code License:** Dual-licensed under **`MIT OR Apache-2.0`** (`Cargo.toml` `[workspace.package]`), copyright **Monarr Contributors**.
- **Canonical Namespace:** `getmonarr` (`https://github.com/getmonarr/monarr`, `https://getmonarr.com`).
- **External Client Compliance:** Always verify external qBittorrent/Transmission versions against strict-whitelist tracker rules fail-closed and never spoof third-party client identities.
- **Brand & Trademark Use:**
  - **Permitted Nominative Use:** Community guides, compatibility adapters, and themes may reference "Monarr" truthfully (e.g., *"Built for Monarr"* or *"Compatible with Monarr `/api/v1`"*).
  - **Restricted Use:** Downstream forks, third-party SaaS wrappers, or modified container images must use a distinct name and mark and must not imply official upstream endorsement from `getmonarr` or distribute modified binaries under Monarr's brand assets as official signed releases.
