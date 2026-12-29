# Monarr brand kit

[Visual guidelines](BRAND_GUIDELINES.md) · [Writing guide](VOICE_AND_COPY.md) · [Project documentation](../docs/README.md)

![Monarr · Self-hosted media automation](../docs/assets/monarr-banner.svg)

**Your media, on your server.** Monarr is a self-hosted Rust application for managing a media library.

The [brand page](../site/brand.html) presents 24 downloadable assets. Use the 16 [SVGs](svg/) for scalable graphics and the eight [raster exports](exports/) for browser icons and social previews. The README banner and documentation icon are separate generated files.

## Choose a logo

The mark is the **M** inside a ring. The wordmark spells out **MONARR**. A lockup combines the two in a fixed arrangement.

| Use | Dark background | Light background | SVG size |
| --- | --- | --- | --- |
| Compact icon | [Color mark](svg/monarr-mark.svg) | [Light theme mark](svg/monarr-mark-light.svg) | 64 × 64 |
| Single-color print or overlay | [White ink](svg/monarr-mark-mono-light.svg) | [Dark ink](svg/monarr-mark-mono-dark.svg) | 64 × 64 |
| Name alone | [Light lettering](svg/monarr-wordmark-dark.svg) | [Dark lettering](svg/monarr-wordmark-light.svg) | 220 × 40 |
| Navigation or page header | [Horizontal, dark theme](svg/monarr-lockup-horizontal-dark.svg) | [Horizontal, light theme](svg/monarr-lockup-horizontal-light.svg) | 280 × 64 |
| Cover or vertical layout | [Stacked, dark theme](svg/monarr-lockup-stacked-dark.svg) | [Stacked, light theme](svg/monarr-lockup-stacked-light.svg) | 200 × 140 |

For the full-color wordmark and lockups, the filename suffix describes the **background**. For the monochrome marks, it describes the **ink**. Check [spacing and minimum sizes](BRAND_GUIDELINES.md#size-and-clear-space) before placing a logo.

## Choose an illustration or preview

| Placement | Graphic | Size |
| --- | --- | --- |
| Website introduction | [Original library illustration](svg/monarr-library.svg) | 640 × 520 |
| Product explanation | [How a title reaches the library](svg/monarr-architecture-diagram.svg) | 1120 × 560 |
| Website link preview | [Open Graph PNG](exports/og-image.png) · [Generated SVG](svg/monarr-og-card.svg) | 1200 × 630 |
| GitHub social preview | [Repository PNG](exports/github-social-preview.png) · [Generated SVG](svg/monarr-github-banner.svg) | 1280 × 640 |
| Repository README | [Generated banner](../docs/assets/monarr-banner.svg) | 1200 × 400 |
| Documentation icon | [Copy of the primary mark](../docs/assets/monarr-icon.svg) | 64 × 64 |

## Choose a browser, app or email icon

| Placement | Source | Export |
| --- | --- | --- |
| Browser tab | [Primary mark](svg/monarr-mark.svg) | [16 px](exports/favicon-16.png) · [32 px](exports/favicon-32.png) · [ICO with both sizes](exports/favicon.ico) |
| App launcher | [512 px app icon](svg/monarr-app-icon.svg) | [192 px](exports/icon-192.png) · [512 px](exports/icon-512.png) |
| Apple touch icon | [App icon](svg/monarr-app-icon.svg) | [180 px](exports/apple-touch-icon.png) |
| Email | [64 px badge](svg/monarr-email-badge.svg) | See the [email template](../bin/monarr/src/email_template.rs) for the corresponding HTML treatment. |

## Regenerate the artwork

Run these commands from the repository root. The [renderer](scripts/render_assets.mjs) uses Node.js with a built-in WebSocket client (Node 22 or later) and a local Chrome or Chromium installation. Set `CHROME_BIN` to the browser executable if automatic discovery fails. The website check uses the [pinned Rust toolchain](../rust-toolchain.toml).

```sh
node brand/scripts/render_assets.mjs
cargo run --locked -p xtask -- website
```

1. **Edit the sources.** Change the [library illustration](svg/monarr-library.svg) or [horizontal logo](svg/monarr-lockup-horizontal-dark.svg) to update all three covers. Edit `composeCovers()` in the renderer for placement and wording. Edit the [workflow diagram](svg/monarr-architecture-diagram.svg) separately.
2. **Run the renderer.** It writes the two social SVGs, the README banner and the documentation icon. It then exports seven PNGs, assembles the ICO and copies the public assets into [site/assets/brand](../site/assets/brand/). Direct edits to generated files will be overwritten.
3. **Run the website check.** It compares the expected public assets with their source files and stages the site in `deploy/website/dist/`. It does not publish the site.
4. **Inspect the result.** Review the README on a narrow screen, both social previews at thumbnail size and each logo on its intended background. Confirm that the diagram still matches the [library workflow](../README.md#how-it-works).

Keep artwork self-contained. Exclude external fonts, remote images, inline scripts, private paths and real server data. If the public inventory changes, update the [download list](../site/brand.html), [website checks](../bin/xtask/src/website.rs) and this guide together.

## Design tokens

The [portable CSS](tokens/monarr-tokens.css) and [JSON tokens](tokens/monarr-tokens.json) describe the public palette. Compare changes against the [website stylesheet](../site/css/tokens.css) and the [contrast tables](BRAND_GUIDELINES.md#contrast-reference). The [application console](../crates/monarr-ui/styles/00-tokens.css) has a separate neutral palette. The artwork renderer does not synchronize these files.
