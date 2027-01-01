# Monarr

![Monarr · Self-hosted media automation](docs/assets/monarr-banner.svg)

[Get started](#start-here) · [Documentation](docs/README.md) · [Build profiles](docs/BUILD_PROFILES.md) · [Releases](https://github.com/getmonarr/monarr/releases) · [Contribute](CONTRIBUTING.md)

[![Workspace CI](https://github.com/getmonarr/monarr/actions/workflows/ci.yml/badge.svg)](https://github.com/getmonarr/monarr/actions/workflows/ci.yml)
[![Privacy and security checks](https://github.com/getmonarr/monarr/actions/workflows/privacy-security-guard.yml/badge.svg)](https://github.com/getmonarr/monarr/actions/workflows/privacy-security-guard.yml)

Monarr consolidates **8+ containers and ~3–4 GB of idle RAM** — **Sonarr, Radarr, Lidarr, Readarr, Prowlarr, Bazarr, Overseerr, and Maintainerr/Tautulli, plus a built-in HLS and Jellyfin-compatible media server** — into **one `<256 MiB` single-binary Rust application**.

**Migrate safely without downtime or an external referee.** Built-in **Transition Studio** discovers your existing `*arr` stack, runs **shadow-mode parity verification** against your live folders, hard links, quality profiles, and download clients, and executes a **1-click local `*arr` quiescence cutover** with instant snapshot rollback — zero external referee service required. Prefer starting fresh? Point Monarr at your existing folders and browse or stream immediately before enabling any automation.

<a id="60-second-quick-start"></a>

## Start here

### 1. Run Monarr locally

From the repository root, use [Docker Compose](docker-compose.yml) to build this checkout. The default service listens on the host's loopback interface. It stores settings and the database in `./config` and mounts `./data` at `/data`.

```sh
mkdir -p config data
docker compose up -d --build
docker compose ps
```

Wait for the service to report **healthy**. To use an existing media tree, set `MONARR_MEDIA_DIR` to its parent directory before the first start. The default layout is `/data/media/tv`, `/data/media/movies` and `/data/downloads`. Keep downloads and media on one filesystem for hard links.

<details>
<summary>Other choices for Docker and Unraid</summary>

Run one of these commands in place of the Compose start command above.

```sh
# Smaller build for a NAS using Plex
MONARR_FEATURES=nas-mediacenter docker compose up -d --build

# Published image, which may differ from this checkout
MONARR_IMAGE=ghcr.io/getmonarr/monarr:latest docker compose up -d --no-build --pull always
```

The default image includes FFmpeg for compatibility. Check [format support](docs/NATIVE_MEDIA.md#before-removing-ffmpeg) before choosing the [single-executable image](docs/OPERATIONS.md#single-executable-image). On Unraid, import the [template](https://raw.githubusercontent.com/getmonarr/monarr/main/docker/unraid/my-monarr.xml) and map `/data` to your media share.

</details>

<details>
<summary>Build and run directly with Cargo</summary>

Use the [pinned Rust toolchain](rust-toolchain.toml) in a fresh checkout. The repository includes the browser bundle. See [Contributing](CONTRIBUTING.md) for the additional tools needed to rebuild it.

```sh
cargo run --locked -p monarr -- init-config --output monarr.toml
cargo run --locked -p monarr -- check
cargo run --locked -p monarr -- serve --bind 127.0.0.1:8787
```

Leave the server running. The [example configuration](monarr.example.toml) places state, downloads and media under `./monarr-data`. Use the same working directory for subsequent commands or set absolute paths in your configuration.

</details>

### 2. Create your administrator account

Open [127.0.0.1:8787](http://127.0.0.1:8787) directly on the host. On a fresh local loopback install (`127.0.0.1` / `::1`), Monarr's **1-screen Day-0 onboarding** guides you straight through creating your administrator account and either **adding media folders** or launching **1-click `*arr` Transition Studio** — no token hunting required.

If you open Monarr across your LAN or through a reverse proxy on first boot, enter the one-time setup token from disk alongside your new administrator credentials:

| Installation | Non-loopback first-run token | Configuration |
| --- | --- | --- |
| Default Compose | `./config/bootstrap.token` | `./config/monarr.toml` |
| Cargo with the example settings | `./monarr-data/bootstrap.token` | `./monarr.toml` |

Keep the token, configuration and vault key out of Git and support reports. See [sign-in and recovery](docs/OPERATIONS.md#1-day-0-bootstrap--credential-custody) if you need to rotate credentials.

### 3. Migrate an existing `*arr` stack or import a folder

- **Consolidate an existing `*arr` stack (Transition Studio):** Open **Manage → Migration** (`/settings/transition`), auto-discover your local Sonarr, Radarr, Lidarr, Readarr, Prowlarr, Bazarr, and Overseerr services, verify shadow-mode parity, and run a **1-click local `*arr` quiescence cutover** (with snapshot rollback and zero external referee service).
- **Or start directly from your folders:**
  1. In Setup, choose **Browse my existing library** and confirm your media folders are readable.
  2. Open **Library → All Media → Import folders**, review the paths and title counts, and leave **Allow automatic downloads for new titles** off for a browsing-only import.
  3. Choose **Import to library**, then open any title to inspect files or stream directly in your browser or a Jellyfin client.

If the preview is empty, check the mount and the service user's read permissions before trying another scan. [First-use guide](docs/MONARR_FIRST_USE_REVIEW.md) · [Monarr in plain English](docs/MONARR_IN_PLAIN_ENGLISH.md)

## Choose your next task

| Goal | Where to begin |
| --- | --- |
| Add a title | In **Find & Add**, leave automatic downloads off for **Add to library**. Choose **Add and monitor** for ongoing searches. To choose a release yourself, use **Interactive Search → Download now** on a saved title. |
| Connect a download client | [Test one series in qBittorrent](docs/TV_WITH_QBITTORRENT.md). Check its category, path mapping and providers. [Transmission](docs/TRANSMISSION_INTEGRATION.md) has its own routing settings. |
| Watch a video or record a show | Check [browser playback](docs/NATIVE_PLAYBACK.md), [live TV recording](docs/NATIVE_DVR.md) and [which formats need FFmpeg](docs/NATIVE_MEDIA.md). |
| Align or download captions | [Adjust an existing track](docs/NATIVE_SUBTITLE_SYNC.md), extract embedded subtitle streams, or search configured subtitle providers. |
| Free disk space | [Review duplicates](docs/DUPLICATE_REVIEW.md) and move extra copies to recovery. Permanent deletion is a separate action. See [why free space may stay the same](docs/REPLACEMENT_SPACE.md). |
| Connect an agent | Start with [local, read-only MCP](docs/MCP_AND_API_AGENT_GUIDE.md). Remote HTTP access is off by default. |

> [!IMPORTANT]
> Keep Mycelium (`[modules].swarm`) off in production while [release checks](docs/design/monarr-swarm-handoff.md) remain open. Its startup switch requires a restart. Native [Usenet](docs/USENET_AND_RUNTIME_PLAN.md) is experimental and disabled by default. Check the [module guide](docs/BUILD_PROFILES.md) before relying on preview features.

<a id="why-monarr"></a>

## How it works

![The browser, CLI and MCP share a catalog. Monarr checks releases, tracks transfers and links imported files to their source.](brand/svg/monarr-architecture-diagram.svg)

A film can appear at two paths while occupying disk space once. A **hard link** lets a download client keep seeding at its original path while Monarr organizes the library. Guardian checks sharing obligations before cleanup. Removing one link may free no space while another still points to the file.

[System design](docs/arr-ecosystem-architecture.md) · [qBittorrent integration](docs/QBITTORRENT_INTEGRATION.md) · [Recovery and reliability](docs/MONARR_RELIABILITY_PLAN.md)

<a id="workspace-crates--cargo-feature-matrix"></a>
<a id="security--private-tracker-compliance"></a>
<a id="embedded-ui--headless-agent-control"></a>

## Running a server

- **Check readiness.** `GET /livez` checks the listener. `GET /readyz` returns `503` while draining or if the database is unavailable. Run `docker compose exec monarr monarr healthcheck` for the container's readiness probe.
- **Review dependencies.** Run `monarr helper-check` with the active configuration. Compare [full and NAS builds](docs/BUILD_PROFILES.md) before removing a helper or changing profiles.
- **Back up before upgrading.** Use the [operations guide](docs/OPERATIONS.md) for online backups, draining and rollback. Preserve the matching vault key and configuration.
- **Limit access.** Review the [security policy](SECURITY.md) before exposing the web interface or enabling remote MCP. Keep private tracker downloads on the [configured qBittorrent route](docs/QBITTORRENT_INTEGRATION.md).

## Documentation map

[Browse all guides](docs/README.md) for setup, troubleshooting, media processing, benchmarks and developer references.

| For | Resources |
| --- | --- |
| Operators | [Configuration](monarr.example.toml) · [Operations](docs/OPERATIONS.md) · [Service units](deploy/) · [Release history](CHANGELOG.md) |
| Developers | [Build profiles and crate map](docs/BUILD_PROFILES.md) · [Scripts](scripts/README.md) · [Roadmap](docs/ROADMAP.md) · [Verification by phase](docs/arr-rebuild/README.md) |
| Contributors | [Contributing](CONTRIBUTING.md) · [Brand kit](brand/README.md) · [Code of conduct](CODE_OF_CONDUCT.md) · [Report a vulnerability privately](SECURITY.md) |

## License

Choose the [MIT License](LICENSE-MIT) or [Apache License 2.0](LICENSE-APACHE). See [third-party notices](THIRD_PARTY_NOTICES.md) for bundled assets and optional packages.
