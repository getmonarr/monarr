# Monarr visual guidelines

[Brand kit](README.md) · [Writing guide](VOICE_AND_COPY.md) · [Project documentation](../docs/README.md)

**Your media, on your server.** Monarr is a self-hosted Rust application for managing a media library. Use the mark to identify the project, the library illustration to introduce it and the workflow diagram to explain how files reach a library.

## Logo

| On a dark background | On a light background |
| --- | --- |
| ![Monarr mark for a dark background](svg/monarr-mark.svg) | ![Monarr mark for a light background](svg/monarr-mark-light.svg) |

Use the [horizontal lockup](svg/monarr-lockup-horizontal-dark.svg) when the project name and mark appear together. The [stacked lockup](svg/monarr-lockup-stacked-dark.svg) adds the site address below the name. For a single ink color, choose the [white mark](svg/monarr-mark-mono-light.svg) on a dark background or the [dark mark](svg/monarr-mark-mono-dark.svg) on a pale background.

### Size and clear space

Leave at least one quarter of the mark’s width clear on each side. A 64 px mark needs 16 px of clear space. Keep the original aspect ratio and leave the full ring and upper-right dot visible.

| Asset | Minimum width | Placement |
| --- | ---: | --- |
| Browser favicon | 16 px | Use the 16 or 32 px PNG or the combined ICO. |
| Full-color mark | 24 px | Compact headers, application links and badges |
| Monochrome mark | 20 px | Print and single-color overlays |
| Wordmark | 88 px | The SVG is 220 × 40. Check letter spacing at the final size. |
| Horizontal lockup | 120 px | The 280 × 64 artwork scales to about 27 px high at this width. |
| Stacked lockup | 96 px | Use a larger size if readers need to see the site address. |

### Construction

The primary [mark](svg/monarr-mark.svg) uses a 64 × 64 coordinate system. The [light variant](svg/monarr-mark-light.svg) keeps the same geometry with a slightly heavier arc and dot.

| Element | Geometry in SVG units |
| --- | --- |
| Frame | 60 × 60 at (2, 2), corner radius 15, inner rim 1.5 |
| Dotted ring | Center (32, 32), radius 23.5, stroke 1, dash pattern 2.5 / 3.5 |
| Arc | Radius 23.5, rounded ends, stroke 2 on dark or 2.2 on light |
| Dot | Center (48.62, 15.38), radius 2.4 on dark or 2.5 on light, halo radius 4.6 |
| Letter M | 30 × 27 from (17, 18.5), with 5.6-unit stems |

Use the supplied paths for the wordmark. On dark surfaces, **MONA** uses `#f3f6fb` and **RR** uses `#32c5f4`. On light surfaces, use `#0b1120` and `#0070a8`. Keep the dot at the upper right, preserve the letterforms and leave monochrome variants free of shadows or gradients.

For app launchers use the [512 px icon](svg/monarr-app-icon.svg), which has two rings and extra detail for larger displays. The [email badge](svg/monarr-email-badge.svg) uses a white M on a cyan gradient. Find both in the [asset inventory](README.md#choose-a-browser-app-or-email-icon).

## Illustration and diagrams

![Three illustrated covers show an eclipse, a mountain lake with a playback timeline and a record.](svg/monarr-library.svg)

The [library illustration](svg/monarr-library.svg) combines three original covers. Keep the lake and playback timeline in front, with the eclipse and record visible on either side. Warm orange and violet distinguish the two background covers. Use this artwork wherever a real screenshot would reveal a personal library.

The [social previews and README banner](README.md#choose-an-illustration-or-preview) combine the same artwork with the horizontal logo. Regenerate them together after changing either source. Keep the tagline readable at thumbnail size and leave the text clear of the covers.

The [workflow diagram](svg/monarr-architecture-diagram.svg) explains two ways to add a title. New requests start at search, and existing folders enter at import. Include that distinction in the surrounding text when the diagram appears at reduced size.

Give a linked logo an accessible name such as **Monarr home**. If an illustration repeats a nearby heading and adds no information, use `alt=""` in HTML. For screenshots, use fictional data and inspect the final image for private paths, usernames, addresses and tokens.

## Public color palette

Use the [website tokens](../site/css/tokens.css) for getmonarr.com and the [portable CSS](tokens/monarr-tokens.css) for other public materials. The tables list the OKLCH values and corresponding sRGB fallbacks. The [embedded console](../crates/monarr-ui/styles/00-tokens.css) uses a separate neutral palette so media artwork stands out.

### Surfaces, borders and text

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
| `--ink-3` | `oklch(0.72 0.016 250)` | `#9da6ae` | `oklch(0.42 0.016 252)` | `#474e56` | Metadata, timestamps, hints |
| `--ink-on-accent` | `oklch(0.14 0.02 230)` | `#020b10` | `oklch(0.99 0.004 220)` | `#f9fcfe` | Ink inside solid `--accent` buttons |

### Status and action colors

Use the base color for icons or indicators, the `-fg` token for text and the `-bg` token for a tinted background. Pair status colors with a label such as **Running**, **Paused** or **Failed**.

| Family | Meaning | Dark Base (`*-fg`) | Light Base (`*-fg`) | Dark `*-fg` on `bg-surface` | Light `*-fg` on `bg-surface` |
|---|---|---|---|---|---|
| **Signal Cyan (`accent`)** | Primary actions, links and active routes | `#00c2e6` (`#5eddfe`) | `#007190` (`#00556e`) | **11.57:1 (AAA)** | **8.32:1 (AAA)** |
| **Emerald OK (`ok`)** | Healthy service or verified file | `#48c063` (`#80dd8f`) | `#007f30` (`#00541e`) | **11.05:1 (AAA)** | **9.18:1 (AAA)** |
| **Sky Info (`info`)** | Informational notices and metadata | `#52a6f8` (`#95c9ff`) | `#006abe` (`#004b8a`) | **10.55:1 (AAA)** | **8.85:1 (AAA)** |
| **Amber Warn (`warn`)** | Queue delays or low quota | `#f4a500` (`#ffc669`) | `#bb7400` (`#7d4600`) | **11.82:1 (AAA)** | **7.64:1 (AAA)** |
| **Crimson Danger (`danger`)** | Failed checks or permanent deletion | `#f84b4e` (`#ffa59f`) | `#c90d23` (`#a30018`) | **9.72:1 (AAA)** | **8.17:1 (AAA)** |
| **Ultraviolet MCP (`violet`)** | Agent tools and policy settings | `#9f84fa` (`#c8bdff`) | `#6f49ca` (`#572fa7`) | **10.64:1 (AAA)** | **8.86:1 (AAA)** |

### Contrast reference

These ratios come from the [JSON contrast matrix](tokens/monarr-tokens.json). The tinted status backgrounds in the final six rows sit over `--bg-surface`. Check the actual foreground and background together if you change a token, opacity or underlying surface.

| Foreground and background | Dark | Light |
| --- | --- | --- |
| `--ink-1` on `--bg-canvas` | **17.34:1 (AAA)** | **16.34:1 (AAA)** |
| `--ink-1` on `--bg-surface` | **16.04:1 (AAA)** | **17.88:1 (AAA)** |
| `--ink-1` on `--bg-elevated` | **14.86:1 (AAA)** | **15.75:1 (AAA)** |
| `--ink-1` on `--bg-inset` | **17.67:1 (AAA)** | **14.91:1 (AAA)** |
| `--ink-2` on `--bg-canvas` | **11.16:1 (AAA)** | **9.91:1 (AAA)** |
| `--ink-2` on `--bg-surface` | **10.32:1 (AAA)** | **10.84:1 (AAA)** |
| `--ink-2` on `--bg-elevated` | **9.56:1 (AAA)** | **9.55:1 (AAA)** |
| `--ink-2` on `--bg-inset` | **11.37:1 (AAA)** | **9.04:1 (AAA)** |
| `--ink-3` on `--bg-canvas` | **8.00:1 (AAA)** | **7.71:1 (AAA)** |
| `--ink-3` on `--bg-surface` | **7.40:1 (AAA)** | **8.45:1 (AAA)** |
| `--ink-3` on `--bg-elevated` | **6.85:1 (AA)** | **7.43:1 (AAA)** |
| `--ink-3` on `--bg-inset` | **8.15:1 (AAA)** | **7.03:1 (AAA)** |
| `--ink-on-accent` on `--accent` | **9.32:1 (AAA)** | **5.41:1 (AA)** |
| `--danger-solid-ink` on `--danger-solid-bg` | **6.36:1 (AA)** | **6.36:1 (AA)** |
| `--accent-fg` on `--accent-bg` | **9.14:1 (AAA)** | **7.23:1 (AAA)** |
| `--ok-fg` on `--ok-bg` | **8.78:1 (AAA)** | **7.88:1 (AAA)** |
| `--info-fg` on `--info-bg` | **8.30:1 (AAA)** | **7.57:1 (AAA)** |
| `--warn-fg` on `--warn-bg` | **9.06:1 (AAA)** | **6.64:1 (AA)** |
| `--danger-fg` on `--danger-bg` | **8.18:1 (AAA)** | **6.72:1 (AA)** |
| `--violet-fg` on `--violet-bg` | **8.41:1 (AAA)** | **7.56:1 (AAA)** |

**Warning text on light backgrounds** needs `--warn-fg`. It has a contrast ratio of 7.64:1 on white, compared with 3.74:1 for the base `--warn` color. Reserve the latter for indicators and borders.

## Typography and interaction

- Use the local system font stack in `--font-sans` for headings, interface labels and body text. Set text in `rem` so it scales with the reader’s preferences. Use the website’s fluid `--text-hero`, `--text-h1` and `--text-h2` sizes for public pages.
- Use `--font-mono` for commands, paths and configuration keys. Use tabular numerals for times, rates and counts that update in place.
- Follow the [console icons](../crates/monarr-ui/src/components/icons.rs) for line work. Use a 24 × 24 view box, `currentColor` strokes and rounded ends and joins. Give icon-only buttons an accessible name, a visible keyboard focus state and a touch target of at least 44 × 44 px on phones.
- Keep hover and selection changes brief, around 120–200 ms. Respect `prefers-reduced-motion` and keep a static view available. Label the website’s [network globe](../site/js/globe-canvas.js) as a simulation so visitors can distinguish it from activity on their server.

## Project name and trademark use

The project is maintained under [getmonarr](https://github.com/getmonarr/monarr) and [getmonarr.com](https://getmonarr.com). Monarr Contributors offer the code under the [MIT License](../LICENSE-MIT) or [Apache License 2.0](../LICENSE-APACHE). See the [third-party notices](../THIRD_PARTY_NOTICES.md) for bundled assets.

Community guides, themes and adapters may use the name truthfully in phrases such as “Built for Monarr” or “Compatible with Monarr.” Downstream forks, hosted wrappers and modified container images must use a distinct name and mark. Do not imply endorsement by the project or present modified binaries as official signed Monarr releases.

Keep third-party client identities intact. Check the relevant client and tracker requirements before making a compatibility claim. See [build profiles](../docs/BUILD_PROFILES.md) and the [writing guide](VOICE_AND_COPY.md#check-a-claim-before-publishing).
