# Third-Party Notices & Artifact Provenance

Monarr's compiled Rust binaries (`monarr`, `monarr-ui` WASM, `monarr-globe` WASM, and `xtask`) are dual-licensed under **MIT OR Apache-2.0** ([LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE)) and enforce permissive/weak-copyleft Rust dependency hygiene via [`deny.toml`](deny.toml) (`#![forbid(unsafe_code)]`, pure-Rust `rustls` + `ring`, zero linked `GPL` or `AGPL` Rust crates).

This document records the provenance and licenses of embedded cleanroom/public-domain binary assets in the repository and optional out-of-process operating-system packages aggregated in container distributions.

---

## 1. Embedded Swarm Globe Cartography & Topology Assets

The following binary assets under `crates/monarr-web/src/ui/` are embedded into `monarr-web` to render the zero-IP Swarm Globe completely offline (zero external map tile or CDN requests):

| Asset Path | Wire Magic | SHA-256 Digest | Provenance & License |
|---|---|---|---|
| `crates/monarr-web/src/ui/world_fiber.bin` | `MWFB` (v1) | `ff68f593cf658420cd00b71f9234b39972e216a9115b74443bc0741cad543eed` | **100% Cleanroom Original (`MIT OR Apache-2.0`):** Deterministically generated offline by [`scripts/build_fiber_atlas.py`](scripts/build_fiber_atlas.py) from curated public-geography city/port/IXP coordinates rounded to `0.01°` and procedural ocean-mask A* great-circle routing against `world_land.bin`. Contains zero third-party submarine cable datasets. |
| `crates/monarr-web/src/ui/world_land.bin` | `MWLD` | `6299c934d14cbd70047dd0c91c6b763cc96d4170880a6cfdc62783ef6dd88569` | **Public Domain Source -> `MIT OR Apache-2.0` Encoding:** Simplified coastline landmass rings derived from [Natural Earth](https://www.naturalearthdata.com/about/terms-of-use/) 1:110m Physical Vectors (**Public Domain / CC0-1.0**), quantized into Monarr's compact `MWLD` binary polyline format. |
| `crates/monarr-web/src/ui/world_borders.bin` | `MWBD` | `0f485a7f74b99bb0920c930245cd1e399aac713302736db2e968dd0998e61079` | **Public Domain Source -> `MIT OR Apache-2.0` Encoding:** Simplified administrative boundary polylines derived from [Natural Earth](https://www.naturalearthdata.com/about/terms-of-use/) 1:110m Cultural Vectors (**Public Domain / CC0-1.0**), quantized into Monarr's compact `MWBD` binary polyline format. |

---

## 2. Out-of-Process Container Runtime Packages (Mere Aggregation)

The standalone `monarr` executable contains **zero GPLv2/GPLv3 code**. When distributed inside the official `debian:bookworm-slim`-based OCI container images ([`Dockerfile`](Dockerfile)) or built with the MediaCenter runtime base ([`docker/mediacenter/Dockerfile.runtime`](docker/mediacenter/Dockerfile.runtime)), unmodified operating-system packages are aggregated alongside `/usr/local/bin/monarr` and invoked strictly out-of-process over sanitized `execve` CLI / pipe boundaries:

| Package / Binary | Container Stage(s) | Upstream License | Role & Process Boundary |
|---|---|---|---|
| `tini` (`/usr/bin/tini`) | `runtime`, `usenet-worker`, `Dockerfile.runtime` | MIT | PID 1 zombie reaper and `SIGTERM` forwarder. |
| `util-linux` (`/usr/bin/setpriv`) | `runtime`, `Dockerfile.runtime` | GPL-2.0-or-later / LGPL-2.1-or-later / BSD / Public Domain | Standard Debian base privilege-drop utility (`docker-entrypoint.sh`); replaces GPL-3.0 `gosu`. |
| `ffmpeg` / `ffprobe` (`/usr/bin/ffmpeg`) | `runtime`, `Dockerfile.runtime` | LGPL-2.1-or-later / GPL-2.0-or-later (Debian `ffmpeg` package) | Out-of-process HLS/DVR remuxing, transcoding, and fallback stream probing (`monarr-probe` provides native Rust container header parsing first). |
| `libarchive-tools` (`/usr/bin/bsdtar`) | `usenet-worker`, opt-in `MONARR_USENET_TOOLS=true` | BSD-2-Clause | Sandboxed out-of-process archive extraction helper when explicitly configured. |
| `par2` (`par2cmdline`, `/usr/bin/par2`) | `usenet-worker`, opt-in `MONARR_USENET_TOOLS=true` | GPL-2.0-or-later | Sandboxed out-of-process Usenet PAR2 verification/repair helper when native `monarr-par2` is not selected. |
| `bubblewrap` (`/usr/bin/bwrap`) | Opt-in `MONARR_USENET_TOOLS=true` | LGPL-2.0-or-later | Linux user-namespace sandbox wrapper for untrusted archive/PAR2 workers. |
| `yt-dlp`, `deno`, `whisper.cpp` (`whisper-cli`) | Optional `docker/mediacenter/Dockerfile.runtime` only (not in default `ghcr.io/getmonarr/monarr`) | Unlicense (`yt-dlp`), MIT (`deno`), MIT (`whisper.cpp`) | SHA-256-verified out-of-process feed acquisition and local speech-to-SRT helpers for MediaCenter deployments. |

Corresponding Source for all unmodified Debian Bookworm packages installed via `apt-get` in container layers is archived by the Debian Project at <https://deb.debian.org/debian/> and <https://snapshot.debian.org/archive/debian/>, and each tagged Monarr release publishes an SPDX/CycloneDX Software Bill of Materials (SBOM) enumerating exact package versions.

---

## 3. Out-of-Process Companion Services (Never Bundled)

- **qBittorrent (`qbittorrent-nox`):** Licensed under **GPL-2.0-or-later / GPL-3.0-or-later** with OpenSSL exception. Monarr **never** bundles or links `qbittorrent-nox`; operators run unmodified upstream `qbittorrentofficial/qbittorrent-nox` containers or SHA-256-pinned static binaries ([`deploy/qbit-release-manifest.json`](deploy/qbit-release-manifest.json)) and Monarr communicates exclusively over HTTP WebAPI v2.
- **Gluetun (`qmcgaw/gluetun`):** Licensed under **MIT**; optional companion WireGuard/OpenVPN sidecar profile in [`docker-compose.yml`](docker-compose.yml).
