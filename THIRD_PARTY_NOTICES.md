# Third-party notices and artifact provenance

Monarr’s own code is dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE). The notices below distinguish embedded assets, Rust dependencies, separate container processes and external services. Each dependency retains its upstream license.

For exact versions and registry checksums, see the [workspace](Cargo.lock), [UI](crates/monarr-ui/Cargo.lock) and [Tear](tools/tear/Cargo.lock) lockfiles. The [dependency policy](deny.toml) lists allowed licenses, exceptions and source restrictions. The [release workflow](.github/workflows/release.yml) generates repository software bills of materials (SBOMs) in SPDX and CycloneDX formats.

## Embedded globe data

The [Swarm Globe assets](crates/monarr-web/src/ui) ship with `monarr-web`. Rendering the map requires no external tile provider or CDN. The fiber paths illustrate connectivity, without revealing peer IP addresses or reproducing a third-party cable dataset.

| File | Format | Source and license |
|---|---|---|
| `world_fiber.bin` | `MWFB` v1 | Original work, MIT OR Apache-2.0. The [offline generator](scripts/build_fiber_atlas.py) uses curated city, port, island and exchange coordinates rounded to 0.01°, routes through the land mask with A* and smooths paths with great-circle geometry. |
| `world_land.bin` | `MWLD` | Simplified coastline rings from [Natural Earth](https://www.naturalearthdata.com/about/terms-of-use/) 1:110m Physical Vectors, public domain / CC0-1.0. Monarr’s binary encoding is MIT OR Apache-2.0. |
| `world_borders.bin` | `MWBD` | Simplified administrative boundaries from [Natural Earth](https://www.naturalearthdata.com/about/terms-of-use/) 1:110m Cultural Vectors, public domain / CC0-1.0. Monarr’s binary encoding is MIT OR Apache-2.0. |

### Verify the committed files

From the repository root, compare the output of `shasum -a 256 crates/monarr-web/src/ui/world_*.bin` with these SHA-256 digests.

```text
0f485a7f74b99bb0920c930245cd1e399aac713302736db2e968dd0998e61079  crates/monarr-web/src/ui/world_borders.bin
ff68f593cf658420cd00b71f9234b39972e216a9115b74443bc0741cad543eed  crates/monarr-web/src/ui/world_fiber.bin
6299c934d14cbd70047dd0c91c6b763cc96d4170880a6cfdc62783ef6dd88569  crates/monarr-web/src/ui/world_land.bin
```

## Rust libraries

The following tables cover selected libraries used by the [media engine](crates/monarr-probe/Cargo.toml), [daemon](bin/monarr/Cargo.toml) and workers. The linked manifests define which features and platforms select them.

### Media, books and archives

| Use | Dependencies and licenses |
|---|---|
| Audio decoding and WAV output | [Symphonia 0.5.5](https://crates.io/crates/symphonia/0.5.5) (MPL-2.0), Hound (Apache-2.0) |
| Containers and playback | containr 0.2.0 (Apache-2.0), mp4-atom 0.17.1 (MIT OR Apache-2.0) |
| OxideAV codecs | oxideav-core, oxideav-aac, oxideav-ac3, oxideav-dts, oxideav-h264 and oxideav-h265 (MIT) |
| Video and audio codecs | rust_h264, less-avc, rust_h265 and fabric_av1 (MIT OR Apache-2.0), rusty_vp9 (Apache-2.0), rav1e (BSD-2-Clause), opus1 (BSD-3-Clause) |
| Calibre and Zstandard | rmp (MIT), ruzstd and twox-hash (MIT) |

### Speech recognition

| Use | Dependencies and licenses |
|---|---|
| Model metadata, vocabulary and acoustic features | whisper-apr and aprender-core (MIT), half for GGML import (MIT OR Apache-2.0) |
| Inference | ndarray, matrixmultiply and Rayon (MIT OR Apache-2.0), bytemuck (Zlib OR MIT OR Apache-2.0) |
| macOS Accelerate framework | cblas-sys (MIT OR Apache-2.0) |
| Apple Silicon Metal and memory checks | wgpu and Naga (MIT OR Apache-2.0), objc2-metal (Zlib OR Apache-2.0 OR MIT), sysinfo (MIT) |

[Monarr’s compatibility crate](crates/aprender-common) implements the small subset of `aprender-common` 0.63.0 used by the speech worker ([Noah Gift, MIT OR Apache-2.0](https://github.com/paiml/batuta-common)). It omits the unused C Zstandard implementation. Linux [speech inference](docs/NATIVE_SPEECH.md) uses Rust matrix multiplication.

The [speech benchmark](docs/SPEECH_BENCHMARK.md) uses separate whisper.cpp executables and LibriSpeech recordings. The checked-in reports exclude those executables, recordings and model weights.

### Process supervision, verification and isolation

| Use | Dependencies and licenses |
|---|---|
| Container supervision | signal-hook (MIT OR Apache-2.0), nix (MIT) |
| Linux worker confinement | [landlock 0.4.8](https://github.com/landlock-lsm/rust-landlock) (MIT OR Apache-2.0), [seccompiler 0.5.0](https://github.com/rust-vmm/seccompiler) (Apache-2.0 OR BSD-3-Clause), libc (MIT OR Apache-2.0) |
| Worker verification | sha2 (MIT OR Apache-2.0) |

## Separate processes in container images

The [standard Debian images](Dockerfile) and [MediaCenter base](docker/mediacenter/Dockerfile.runtime) aggregate operating-system packages alongside the Monarr executable. These programs run in separate processes. The dependency policy excludes GPL and AGPL Rust libraries from the linked program.

| Program | Distribution and role | Upstream license |
|---|---|---|
| `/usr/bin/ffmpeg` | Standard runtime and MediaCenter builds with `MONARR_FFMPEG=true` (default). Handles compatible HLS/DVR remuxing, transcoding, audio extraction and decode checks. | LGPL-2.1-or-later / GPL-2.0-or-later (Debian `ffmpeg` package) |
| `/usr/bin/bwrap` | Standard runtime and MediaCenter builds with `MONARR_USENET_SANDBOX=true`. Bubblewrap provides a fallback sandbox on supported Linux hosts. | LGPL-2.0-or-later |
| `/usr/bin/tini` | Supervises the optional [assistant container](docker/assistant/Dockerfile). | MIT |

The `runtime-native` scratch image contains the static executable, its checksum, public CA certificates and time-zone data. The separate `usenet-worker` scratch target contains the executable alone. Both omit the programs above.

Corresponding source for unmodified Debian Bookworm packages installed with `apt-get` is available from the [Debian archive](https://deb.debian.org/debian/) and [Debian snapshot archive](https://snapshot.debian.org/archive/debian/).

## External services

- **qBittorrent** (`qbittorrent-nox`, GPL-2.0-or-later / GPL-3.0-or-later with OpenSSL exception) runs separately. Monarr uses HTTP WebAPI v2. Operators can run the upstream `qbittorrentofficial/qbittorrent-nox` container or a SHA-256-pinned static binary from the [release manifest](deploy/qbit-release-manifest.json).
- **Gluetun** (`qmcgaw/gluetun`, MIT) provides an optional WireGuard/OpenVPN sidecar in [Docker Compose](docker-compose.yml).
