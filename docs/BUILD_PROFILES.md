# Build profiles and runtime modules

[Documentation](README.md) · [Install Monarr](../README.md#start-here) · [Cargo features](../bin/monarr/Cargo.toml) · [Example configuration](../monarr.example.toml)

Use **full** if you want Monarr to serve files to a browser. Choose **nas-mediacenter** if you already use Plex and can leave the built-in media server, Usenet, conversion jobs, integrity scans, notifications and the edge proxy out of the binary.

## Choose a build

| Cargo profile or feature group | Runtime modules | Direct feature entries | What it includes |
| --- | ---: | ---: | --- |
| `full` (default) | 27 | 31 | All modules plus `edge`, `maker`, `native-speech` and `reader-check` |
| `nas-mediacenter` | 22 | 26 | The NAS selection plus `archive`, `maker`, `native-speech` and `reader-check` |
| `arr-ecosystem` | 9 | 9 | Feeds, transcode, integrity, collections, policy sync, requests, retention, notifications and live TV |

These counts describe the explicit lists in the manifest. Cargo also resolves dependencies. For example, `bt-external` brings in `archive`, and `media-tv` pulls in shared catalog code through `media-library`. The latter does not turn on the `indexers` or `bt-external` modules. The `edge` feature builds a separate command that runs independently of `monarr serve`.

Run one command from the root of the checkout. Each produces `target/release/monarr`.

```sh
# Default build
cargo build --release --locked -p monarr

# NAS with Plex
cargo build --release --locked -p monarr --no-default-features --features nas-mediacenter

# External torrent clients and MCP without the web interface
cargo build --release --locked -p monarr --no-default-features --features bt-external,mcp
```

Use `--no-default-features` for a smaller selection. Otherwise Cargo adds your choices to `full`. With Docker, set `MONARR_FEATURES` on the [Compose build](../docker-compose.yml). A build without `web` has no HTTP readiness endpoint for the default Compose health check.

## Check what is running

Run `monarr --config /path/to/monarr.toml modules` as the service user. On Unix, a local CLI can reach the running daemon over its private control socket. Use [helper-check](OPERATIONS.md#check-your-dependencies) for the installed tools and file configuration.

| Field | Question it answers |
| --- | --- |
| `compiled` | Does this binary contain the module? A missing feature requires a new build. |
| `enabled` | Has this installation selected the module? Check `[modules]` and its dependencies. |
| `healthy` | Is the module passing its current health check? |
| `operationally_qualified` | Has it met the runtime's criteria for operation? Check feature-specific limits before granting writes. |
| `restart_required` | Does a change still need a daemon restart? |

Use the [registry](../crates/monarr-core/src/types.rs) for API names. Two Cargo spellings differ from their API IDs. `crossseed` is `cross-seed` and `mediaserver` is `media-server`.

## Module reference

The settings below are keys inside `[modules]`. Client credentials, storage permissions, compatibility routes and write permissions are configured separately.

| Cargo feature | Setting | Scope |
| --- | --- | --- |
| `media-tv` | `media_tv` | Series, episode monitoring and [TV imports](TV_WITH_QBITTORRENT.md) |
| `media-movies` | `media_movies` | Movie searches, availability, quality and editions |
| `media-feeds` | `media_feeds` | RSS and video subscriptions, downloads and captions. Review timer behavior before enabling automation. |
| `media-music` | `music_catalog` | Music catalog and coverage preview |
| `media-books` | `book_catalog` | Books, audiobooks and [Calibre](NATIVE_CALIBRE.md). Check delivery separately from catalog access. |
| `media-illustrated` | `illustrated_catalog` | Comics and manga preview with format checks |
| `indexers` | `indexers` | Search providers, [direct feeds](NATIVE_INDEXERS.md), request limits and quotas |
| `racer` | `racer` | Filter IRC and RSS announcements |
| `horizon` | `horizon` | Release schedules and [local review](RUST_CONSOLIDATION.md#local-schedule-review) |
| `bt-external` | `bt_external` | [qBittorrent](QBITTORRENT_INTEGRATION.md) and [Transmission](TRANSMISSION_INTEGRATION.md). `transfer-check` also offers read-only inspection of other clients. |
| `usenet` | `usenet` | Experimental native NNTP, repair and extraction. Check [isolation and formats](USENET_AND_RUNTIME_PLAN.md) before enabling. |
| `swarm` | `swarm` | Mycelium private transfers. Read at startup. Keep off in production pending [release checks](design/monarr-swarm-handoff.md). |
| `crossseed` | `crossseed` | Search for matching payloads and verify reuse. Requires external client support at runtime. |
| `guardian` | `guardian` | Check seeding obligations and cleanup eligibility. Requires external client support at runtime. |
| `media-subtitles` | `media_subtitles` | [Subtitle timing](NATIVE_SUBTITLE_SYNC.md), sidecars and [local captions](NATIVE_SPEECH.md) with speech support and model weights |
| `transcode` | `transcode` | Plan conversions and protect linked source files |
| `integrity` | `integrity` | Check media files and containers |
| `collections` | `collections` | Smart collections, poster overlays and Plex synchronization |
| `policy-sync` | `policy_sync` | Preview and apply profile and custom format policies |
| `requests` | `requests` | Request workflow and portal at `/requests` |
| `retention` | `retention` | Review retention rules and reversible staging. Permanent purge is disabled in preview. |
| `notifications` | `notifications` | Route alerts and suppress duplicates |
| `live-tv` | `live_tv` | Channel lists, program guides and [recordings](NATIVE_DVR.md) |
| `mediaserver` | `mediaserver` | [Direct play, HLS and progressive MP4](NATIVE_PLAYBACK.md) under `/media` |
| `plex` | `plex` | Library comparison, status and path-scoped scans |
| `web` | `web` | Embedded browser app, REST and WebSocket events |
| `mcp` | `mcp` | [Local stdio and opt-in HTTP tools](MCP_AND_API_AGENT_GUIDE.md) |

## Commands and interfaces

- Use `monarr explain-release "Example.Film.2026.1080p.BluRay" --profile default` to inspect parsing and scoring. With `maker`, `monarr make-torrent --help` covers source tags, piece sizes and protocol versions.
- Run `monarr mcp` for stdio. HTTP requires both `[web].enable_mcp_http` and `[mcp].enable_http`, with `[mcp].http_path` defaulting to `/mcp`. Keep `[mcp].read_only` on while testing. Review the [agent guide](MCP_AND_API_AGENT_GUIDE.md) before allowing changes.
- For a separate reverse proxy, validate its own configuration with `monarr --config /etc/monarr-edge/edge.toml edge --check`. The [service unit](../deploy/monarr-edge.service) describes process isolation, certificate paths and the upstream listener.
- The browser bundle is built [separately](../scripts/build_ui_wasm.sh) and embedded in the web server. The build script caches its compiled `monarr_js` and `monarr_css` helper binaries under `$WASM_TARGET_DIR/helper-bin/` keyed by `rustc --version` and source SHA-256. [Bundle checks](../bin/xtask/src/bundle.rs) cap compressed startup assets at 2 MiB and the on-demand globe and loader at 64 KiB.

## Workspace map

The [workspace](../Cargo.toml) contains 32 library members and three binaries. The Leptos [browser app](../crates/monarr-ui/) builds separately for WebAssembly. Library names below omit the `monarr-` prefix except for `aprender-common`.

| Area | Where to look |
| --- | --- |
| Executables | [Daemon and CLI](../bin/monarr/) · [Mycelium administration](../bin/monarr-swarm-root/) · [Verification and packaging](../bin/xtask/) |
| State and services | `core`, `db`, `storage`, `kernel` |
| Sources, policy and catalogs | `indexers`, `scoring`, `horizon`, `media`, `arr` |
| Transfers and archives | `clients`, `metainfo`, `usenet`, `archive`, `crossseed`, `guardian`, `racer`, `maker` |
| Private transfers | `bt`, `swarm`, `capmail`, `swarm-crypto`, `swarm-econ` |
| Processing and playback | `probe`, `postprocess`, `aprender-common`, `mediaserver`, `livetv`, `plex` |
| Integration and migration | `web`, `mcp`, `edge`, `transition` |

The [public discovery benchmark](../crates/monarr-bt/src/public_discovery/README.md) uses a separate build switch. Neither server profile enables it.

See the [architecture guide](arr-ecosystem-architecture.md) for shared interfaces and the [phase index](arr-rebuild/README.md) for compatibility results and remaining work.
