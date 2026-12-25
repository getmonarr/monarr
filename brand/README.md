# Monarr Brand System & Asset Kit

Central index for Monarr's visual identity, W3C design tokens, voice & copy guidelines, vector/raster brand assets, and `getmonarr.com` shared base stylesheets.

---

## Directory & Deliverable Index

| Deliverable | Path | Purpose |
|---|---|---|
| **Brand Guidelines** | [`BRAND_GUIDELINES.md`](./BRAND_GUIDELINES.md) | Executive brand book: 64×64 mark anatomy, clearspace, misuse rules, OKLCH color system + WCAG AA/AAA tables, typography, orbital motion, and `MIT OR Apache-2.0` / `getmonarr` trademark policy |
| **Voice & Copy Guide** | [`VOICE_AND_COPY.md`](./VOICE_AND_COPY.md) | Operator-to-operator voice matrix, messaging ladder, homelab/tracker/MCP persona playbooks, forbidden hype words, and press/README boilerplate |
| **W3C DTCG Tokens (JSON)** | [`tokens/monarr-tokens.json`](./tokens/monarr-tokens.json) | Machine-readable Dark & Light OKLCH + sRGB hex pairs, typography, spacing, radii, shadows, z-index, and verified WCAG contrast matrix |
| **Portable CSS Tokens** | [`tokens/monarr-tokens.css`](./tokens/monarr-tokens.css) | Portable CSS custom properties synchronized 1:1 with `crates/monarr-ui/styles/00-tokens.css` plus `@supports not (color: oklch(...))` sRGB fallbacks |
| **Vector Brand Assets (15 SVGs)** | [`svg/`](./svg/) | Production XML-validated SVGs (`viewBox`, zero `<script>`, zero external URLs) mirrored to `site/assets/brand/` |
| **Raster Exports (8 files)** | [`exports/`](./exports/) | Anti-aliased Chromium PNGs and multi-size `favicon.ico` mirrored to `site/assets/brand/` |
| **Raster Render Pipeline** | [`scripts/render_assets.mjs`](./scripts/render_assets.mjs) | Zero-dependency Node + headless Chromium CDP script that renders PNGs/ICO and syncs `site/assets/brand/` |
| **Website Shared Tokens & Base CSS** | [`../site/css/tokens.css`](../site/css/tokens.css) · [`../site/css/base.css`](../site/css/base.css) | Shared CSS contract for `getmonarr.com` (default dark + `[data-theme="light"]`, fluid editorial scale, responsive layout containment, `>=44px` mobile touch targets) |

---

## Vector Inventory (`brand/svg/`)

| File | Dimensions | Usage |
|---|---|---|
| [`monarr-mark.svg`](./svg/monarr-mark.svg) | `64 × 64` | Primary dark-surface squircle mark (`#0b1120` + `#32c5f4` orbital beacon) |
| [`monarr-mark-light.svg`](./svg/monarr-mark-light.svg) | `64 × 64` | Light-surface calibrated mark (`#f8fbff` + `#0070a8` orbital beacon) |
| [`monarr-mark-mono-light.svg`](./svg/monarr-mark-mono-light.svg) | `64 × 64` | Pure `#ffffff` monochrome mark for dark overlays |
| [`monarr-mark-mono-dark.svg`](./svg/monarr-mark-mono-dark.svg) | `64 × 64` | Pure `#0b1120` monochrome mark for light print/badges |
| [`monarr-wordmark-dark.svg`](./svg/monarr-wordmark-dark.svg) | `220 × 40` | Path-locked `MONARR` geometric wordmark for dark surfaces |
| [`monarr-wordmark-light.svg`](./svg/monarr-wordmark-light.svg) | `220 × 40` | Path-locked `MONARR` geometric wordmark for light surfaces |
| [`monarr-lockup-horizontal-dark.svg`](./svg/monarr-lockup-horizontal-dark.svg) | `280 × 64` | Horizontal mark + `MONARR` lockup for dark headers |
| [`monarr-lockup-horizontal-light.svg`](./svg/monarr-lockup-horizontal-light.svg) | `280 × 64` | Horizontal mark + `MONARR` lockup for light headers |
| [`monarr-lockup-stacked-dark.svg`](./svg/monarr-lockup-stacked-dark.svg) | `200 × 140` | Stacked mark + `MONARR` + `GETMONARR.COM` lockup (dark) |
| [`monarr-lockup-stacked-light.svg`](./svg/monarr-lockup-stacked-light.svg) | `200 × 140` | Stacked mark + `MONARR` + `GETMONARR.COM` lockup (light) |
| [`monarr-app-icon.svg`](./svg/monarr-app-icon.svg) | `512 × 512` | Obsidian beveled squircle app icon with dual orbital rings |
| [`monarr-email-badge.svg`](./svg/monarr-email-badge.svg) | `64 × 64` | Email-safe cyan gradient badge aligned with `bin/monarr/src/email_template.rs` |
| [`monarr-og-card.svg`](./svg/monarr-og-card.svg) | `1200 × 630` | Open Graph preview card |
| [`monarr-github-banner.svg`](./svg/monarr-github-banner.svg) | `1280 × 640` | GitHub repository social preview banner |
| [`monarr-architecture-diagram.svg`](./svg/monarr-architecture-diagram.svg) | `1120 × 560` | 6-Archetype + SQLite WAL + EventBus + qBittorrent Fleet + MCP schematic |

---

## Raster Inventory (`brand/exports/`)

| File | Pixel Dimensions | Source SVG |
|---|---|---|
| `favicon.ico` | `16 × 16` + `32 × 32` | `monarr-mark.svg` |
| `favicon-16.png` | `16 × 16` | `monarr-mark.svg` |
| `favicon-32.png` | `32 × 32` | `monarr-mark.svg` |
| `apple-touch-icon.png` | `180 × 180` | `monarr-app-icon.svg` |
| `icon-192.png` | `192 × 192` | `monarr-app-icon.svg` |
| `icon-512.png` | `512 × 512` | `monarr-app-icon.svg` |
| `og-image.png` | `1200 × 630` | `monarr-og-card.svg` |
| `github-social-preview.png` | `1280 × 640` | `monarr-github-banner.svg` |

---

## Asset Regeneration & Token Sync

1. **Regenerate raster exports & sync `site/assets/brand/`** (requires Node.js and a local Chromium/Chrome binary; zero npm dependencies):

   ```bash
   node brand/scripts/render_assets.mjs
   ```

2. **Token Source of Truth:** Always update [`../crates/monarr-ui/styles/00-tokens.css`](../crates/monarr-ui/styles/00-tokens.css) first, then keep [`tokens/monarr-tokens.css`](./tokens/monarr-tokens.css), [`tokens/monarr-tokens.json`](./tokens/monarr-tokens.json), and [`../site/css/tokens.css`](../site/css/tokens.css) synchronized.
3. **Security & Privacy Guard:** Never introduce remote font/CDN URLs (`@import` / `url(http...)`), inline `<script>` tags, or local machine paths into `brand/` or `site/`.
