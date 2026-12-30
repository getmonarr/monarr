# Changelog

[Upgrade guide](docs/OPERATIONS.md#upgrading-the-runtime) · [Documentation](docs/README.md) · [Tagged releases](https://github.com/getmonarr/monarr/releases)

Monarr follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and [Semantic Versioning](https://semver.org/spec/v2.0.0.html). The standalone BitTorrent daemon has a [separate release history](https://github.com/getmonarr/monarr-bt).

## [Unreleased]

### Changed

- **SQLite, storage & kernel performance (`monarr-db`, `monarr-kernel`, `monarr-storage`):**
  - Switched the main database writer (`monarr.db`) to WAL `PRAGMA synchronous = NORMAL` (preserving `PRAGMA locking_mode = EXCLUSIVE` and zero `-shm` sidecars; `swarm.db` and `swarm_catalog.db` remain `synchronous = FULL`), set `PRAGMA analysis_limit = 400` before boot `PRAGMA optimize(0x10002)`, raised the prepared-statement cache capacity from 128 to 512, and routed heavy bulk reads through `with_conn_background` / `with_conn_background_map`.
  - Added migration `0081` (`0081_transfer_hash_lookup_indexes.sql`) expression indexes for `LOWER(TRIM(info_hash))` on `transfer_bindings`, `transfer_file_bindings`, and `LOWER(info_hash)` on `blocklist_entries`; replaced dynamic `IN (?1..?N)` queries with static `json_each(?1)` batches (`ITEM_CHUNK = 64`), batched owner/slot lookups in `transfer_badge_inputs`, hoisted `prepare_cached` outside the VOD mapping upsert loop, and converted EPG pruning to set-based `json_each` `DELETE`/`UPDATE`.
  - Added a 200 ms TTL cache to `MemoryPressureMonitor::pressure_level()` (bypassed for simulated overrides), removed duplicate host lowercasing in `HostRateLimiter`, and guarded `ArtworkStore::prune_if_over_quota` with an `AtomicBool` try-lock.
- **Web, Edge, MCP & WASM UI performance (`monarr-web`, `monarr-edge`, `monarr-mcp`, `monarr-ui`):**
  - Snapshotted `Arc<WebConfig>` once in `web_telemetry_middleware` and reused it via request extensions; short-circuited public routes before `seerr_auth_check()`.
  - Scoped read-cache event invalidation so `TransferAdded`, `TransferCompleted`, and `TransferFailed` no longer wipe catalog, wanted, calendar, or globe caches; added `SingleFlightCache` slots for `library_artwork_enrichment`, `catalog_item_buckets`, and `library_tags` reused by filtered/paginated `GET /api/v1/library`.
  - Cached MCP base tool JSON schemas in `OnceLock`; stored `Arc<CachedResponse>` in `EdgeCache` (eliminating `HeaderMap` clones under mutex) and skipped cache-key allocations on bypassed `/api/*`, `/mcp/*`, and `/ws/*` routes.
  - Switched `monarr-ui` transfer rows and memos to `Arc<TransferRow>` (eliminating per-tick deep clones), precomputed lowercase search haystacks once on parse, eliminated `cb.forget()` JS `Closure` leaks on search debounce and toast expiry, and refreshed embedded `crates/monarr-web/src/ui/dist/` bundles.
- **Runtime, automation & media I/O performance (`bin/monarr`, `monarr-arr`, `monarr-clients`, `monarr-guardian`, `monarr-horizon`, `monarr-indexers`, `monarr-livetv`, `monarr-maker`, `monarr-media`, `monarr-postprocess`, `monarr-scoring`, `monarr-swarm`, `monarr-transition`, `monarr-usenet`, `monarr-archive`):**
  - Replaced repeated 3 s full SHA-256 re-hashing of unchanged completed archive directories in `archive_watch_inbox` with fingerprint/receipt metadata checks; offloaded directory scanning, `hash_verified_file`, `consume_stream` write+hash, Usenet hashing/copy, and swarm ingest torrent building/linking to `spawn_blocking`; added capped exponential backoff with jitter to archive lock contention and idle `fallback_imports` polling.
  - Collapsed separate SHA-1 v1 and BEP-52 SHA-256 v2 reads in `monarr-maker::build_named_v2` into a single streaming pass; built the BEP-52 Merkle tree once per PoS challenge for `O(K log N)` proofs; pre-allocated NNTP article buffers and switched yEnc decode + CRC32 to single-pass chunked decoding; buffered RAR5 `vint` reads with `BufReader`; retained `DirEntry::file_type()` in `read_dir_entries_sorted` to avoid redundant `lstat` calls.
  - Cached compiled regexes across `monarr-scoring` (`EXACT_REGEX_CACHE`), Radarr, YouTube, Horizon scrapers, LiveTV DVR rules, and `monarr-transition` JS harvesters; replaced nested linear scans with `HashMap`/`HashSet` lookups across Recyclarr, `IndexerRssRing`, `maintainerr`, Guardian orphan merging, DVR dedupe, and Reddit buzz matching; reused a pooled `reqwest::Client` in `monarr-clients::transfer_check`; parallelized Docker container inspection bounded by `MAX_PARALLEL_PROBES`; and batched `discover_all_sidecars` off-Tokio in `subtitle_module`.
- **Developer build speed (`Cargo.toml`, `scripts/build_ui_wasm.sh`):**
  - Configured `[profile.dev]` with `debug = "line-tables-only"` and `[profile.dev.package."*"]` with `debug = false` (inherited by `[profile.test]`), reducing `target/debug` footprint by ~84% on a full workspace build.
  - Cached compiled `scripts/monarr_js.rs` and `scripts/monarr_css.rs` helper binaries under `$WASM_TARGET_DIR/helper-bin/` keyed by SHA-256 of `rustc --version` and source contents while keeping `wasm-opt`/`wasm-split` flags lossless.

### Fixed

- Preserved ascending `path` sort order in `RetentionEngine::queue_candidates` (`monarr-arr`) after switching from per-item `list_media_files(Some(id))` to bulk `list_media_files(None)`.
- Removed unused `ExtractedInventory::target` and unread `CompletedChildSnapshot::entries` dead code in the torrent archive worker/watcher (`bin/monarr`), and gated test-only `all_tool_definitions` with `#[cfg(test)]` in `monarr-mcp`.

## [0.1.4] - 2026-12-29

**Before upgrading**, use the new binary to run `monarr --config /path/to/monarr.toml helper-check` against your configuration. Its [dependency inventory](docs/OPERATIONS.md#check-your-dependencies) lists compiled features, configured clients and retired executables without printing connection details. Review the [runtime migration checklist](docs/OPERATIONS.md#upgrading-the-runtime) for changes to models, subtitles, Calibre and worker isolation.

### Added

- Optional pure-Rust `monarr edge` reverse proxy (`crates/monarr-edge`, `edge` Cargo feature) with HTTP/2 and HTTP/1.1 ALPN, hot-reloading PEM TLS and opt-in Let's Encrypt ACME HTTP-01 auto-HTTPS, drain-aware `/readyz` maintenance pages, zero-copy streaming and WebSocket upgrade tunneling, bounded singleflight LRU caching, slow-body idle timeouts, per-IP rate limiting, multi-upstream routing, offline Ed25519 CAPMail `cap1.*` edge authentication, and [`deploy/monarr-edge.service`](deploy/monarr-edge.service).

- [Native video conversion](docs/NATIVE_MEDIA.md) and full-stream verification for supported formats. Local tools include `media-transcode`, `media-verify`, stereo AAC and raw AVC export, speech WAV export and plain-text subtitle extraction. Library conversions retain the existing claim, backup and reversal checks.
- [Browser playback](docs/NATIVE_PLAYBACK.md), [live TV and DVR processing](docs/NATIVE_DVR.md), clear fragmented MP4 byte ranges for live TV, and opt-in [HDR to SDR conversion](docs/NATIVE_MEDIA.md#hdr-to-sdr) for tagged PQ and HLG sources. New timestamps use absolute boundaries with microsecond precision where supported. See the [comparison with FFmpeg](docs/MEDIA_BENCHMARK.md).
- Rust inspection for PCM AIFF, ADTS AAC, MP3 chapters and cover art, color metadata, additional Matroska audio formats and attachment details. Monarr can verify MP3 and AAC M4B audiobook samples and compare compressed audio hashes when replacing Matroska episodes with a single audio track.
- [GGML speech model import](docs/NATIVE_SPEECH.md), [read-only Calibre inspection and Content Server delivery](docs/NATIVE_CALIBRE.md), and bounded Zstandard extraction for supported ZIP and TAR archives.
- [YouTube feed support](docs/NATIVE_MEDIA.md) for scoped watch cookies, whole-file DASH, MKV output and embedded captions.
- Opt-in [incident diagnosis](docs/NATIVE_ASSISTANT.md) and local schedule review.

### Changed

- [Native speech recognition](docs/NATIVE_SPEECH.md) loads checkpoints directly, tiles attention and caches audio projections. Apple Silicon builds can retain compressed weights on Metal and recover on the CPU. Both `full` and `nas-mediacenter` include APR speech support and omit the unused C Zstandard dependency. See the [whisper-cli comparison](docs/SPEECH_BENCHMARK.md) for timing, memory and word errors.
- The caption worker carries unfinished speech across windows. Monarr checks language, model and audio track before queuing a video or series and recognizes legacy language aliases in queued subtitles.
- [Transmission](docs/TRANSMISSION_INTEGRATION.md) remains a permanent RPC backend alongside qBittorrent. Embedded MonarrBT handles Mycelium. Monarr also strengthens the opt-in qBittorrent interface guard and direct indexer feed handling.
- The static Monarr binary replaces the Python Usenet worker and handles PID 1 supervision for both the worker and daemon. Supported Linux hosts can confine native workers with Landlock and seccomp. A separate build option enables the fallback sandbox. macOS and BSD use native interface lookup.

### Fixed

- Monarr now picks up Transmission completions that could previously be missed during a settings reload.

### Removed

- Retired the whisper-cli, ALASS, ffsubsync, calibredb, bsdtar and par2 executable paths.
- Removed FFprobe, yt-dlp and Deno from runtime images. [Check existing feeds and media formats](docs/NATIVE_MEDIA.md#upgrading) before upgrading. FFmpeg remains available for compatibility. Set `MONARR_FFMPEG=false` at build time to omit it.

---

## [0.1.3] - 2026-12-25

Linux process-group termination parity, pure static Debian `musl-gcc` container linking, and `main` ruleset alignment patch release.

### Fixed

- **Linux `procps-ng` process-group `SIGKILL` option termination (`monarr-arr`, `monarr-horizon`, `xtask`):** Passed explicit `"--"` before `-{pgid}` (`/bin/kill -KILL -- -{pgid}`) in Tdarr FFmpeg cancellation, Horizon CLI curator timeouts, and `xtask verify` timeout reaping so Linux `procps-ng` `/bin/kill` never misinterprets negative PGIDs as CLI option flags.
- **Pure static `musl` ELF linking under Debian `musl-gcc` (`Dockerfile`, `ci.yml`):** Added `-C relocation-model=static` alongside `-C target-feature=+crt-static` and verified zero ELF `PT_INTERP` segments via `readelf -l` so clean-context `Dockerfile` builds execute inside `debian:bookworm-slim` without `/lib/ld-musl-*.so.1`.
- **Operations ruleset parity (`docs/OPERATIONS.md`):** Aligned `main-non-bypassable-release-gates` `required_status_checks` contexts with all 9 live GitHub Actions check-run names across `Privacy & Security Guard` and `Workspace CI`.

---

## [0.1.2] - 2026-12-25

Read-only volume/snapshot SQLite verification and multi-arch CI/Docker parity patch release.

### Fixed

- **Read-only volume & ZFS snapshot `monarr db check [--telemetry]` (`monarr-db`):** Added a guarded `SQLITE_CANTOPEN` / `SQLITE_READONLY` `immutable=1` fallback when opening cleanly checkpointed WAL databases on read-only mounts (`-v ...:/verify:ro` in `scripts/release/activate.sh` or read-only ZFS snapshots) with zero `-wal`/`-shm` sidecars and zero live writers, while preserving `HIGH-SYS-2` (never using `immutable=1` on writable directories and failing closed if uncheckpointed `-wal` frames exist).
- **CI, `cargo-deny 0.20+` & clean-context Docker Buildx parity:** Removed deprecated `--config deny.toml` subcommand flag for `cargo-deny 0.20+` compatibility, retained full `brand/` and `site/` trees in the `Dockerfile` `builder` stage for `xtask bundle` parity checks (`0` bytes added to `runtime`), and verified fail-closed `bwrap` confinement checks on Ubuntu 24.04 runners without `bubblewrap`.

---

## [0.1.1] - 2026-12-25

Production durability, fleet VPN/egress governance, AppSec/MCP isolation, Day-0/Day-2 operations, and signed multi-arch release engineering patch release.

### Added

- **Online `.cli.sock` maintenance, drain & sealed snapshots (`monarr-db`, `bin/monarr`):**
  - Framed Unix domain socket RPC (`<data_dir>/monarr.db.cli.sock`, mode `0600`) proxying `monarr check`, `monarr db {check,checkpoint,backup} [--telemetry]`, `monarr secrets {list,set,delete}`, and `monarr drain [--wait] [--timeout-secs]` online without interrupting active swarms.
  - Added schema `v75` (`0075_user_invites_code_hash.sql`), automatic `0600` pre-migration `VACUUM INTO` backups (`.pre-migrate-v<cur>-to-v<target>.bak`), AEAD-sealed `monarr db snapshot` (`telemetry.db` + `user_invites` sealing), and BEP-52 `make-torrent --protocol-version v1|v2|hybrid`.
- **Day-0/Day-2 operator artifacts & supply-chain distribution:**
  - Added hardened bare-metal `systemd` unit ([`deploy/monarr.service`](./deploy/monarr.service)), Day-0/Day-2 operator runbook ([`docs/OPERATIONS.md`](./docs/OPERATIONS.md)), `scripts/` release-gate inventory ([`scripts/README.md`](./scripts/README.md)), opt-in SHA-256-pinned `--build-arg MONARR_MEDIA_TOOLS=true` (`yt-dlp` + `deno`), keyless Sigstore Cosign signing (`SHA256SUMS.txt.sigstore.json`), 40-hex commit-SHA GitHub Action pinning, and `/readyz` drain-aware readiness (`503` while draining) + expanded OpenMetrics gauges.
- **Fleet VPN policy & UI/HFE poka-yokes:**
  - Added opt-in per-instance `[clients.qbittorrent].require_vpn_bound` / `require_vpn_interface` submission/resume gating, Kubernetes projected `Secret` (`..data/key`, `0440`) support for `MONARR_VAULT_KEY_FILE`, operator-gated `monarr_qbit_preferences_patch` MCP tool, first-boot `0600` `bootstrap.token` generation, 32 KiB per-module lazy JS budget gate, and 2-phase `lock_runtime_mutations` confirmation UX.

### Security

- Hardened `docker-entrypoint.sh` in [`Dockerfile`](./Dockerfile) to reject symlinks across `/config`, `/data`, `bootstrap.token`, `monarr.toml`, and `monarr.db*`/`telemetry.db*` (for both root and non-root containers), enforce `chown -h` and `set -C` (`noclobber`), and use unpredictable `mktemp -d` fallback directories on read-only `/config`; hardened [`docker/assistant/Dockerfile`](./docker/assistant/Dockerfile) to require SHA-256 verification (`AGY_INSTALL_SHA256`) or pre-staged binaries instead of unverified `curl | bash`.
- Defaulted `[mcp].read_only = true` and `[mcp].enable_http = false` fail-closed, validated IP-literal SSRF targets in `HttpClientPool::{request,request_streaming}`, confined `[storage].download_roots` path overrides, and hardened `monarr-racer` TLS/SASL/SSRF and subprocess PGID/environment sandboxing.

---

## [0.1.0] - 2026-12-25

Initial public release of the **Monarr** unified modular Rust control plane.

### Production & Release Hardening

- **SQLite identity & downgrade safety:** Stamped `PRAGMA application_id` (`MNRD` for `monarr.db`, `MNRT` for `telemetry.db`) with legacy foreign-table fail-closed checks, forward-schema downgrade refusal (`MAX(version) > 74`), strictly read-only `monarr db check [--telemetry]`, and non-creating maintenance opens for `checkpoint`/`backup`.
- **Vault key custody:** Added atomic offline `monarr secrets rotate-key`, transparently migrated `artwork.hmac_secret` out of plaintext `kv_settings` into AES-256-GCM `secrets_vault`, and documented Kubernetes `Secret` `subPath` + `defaultMode: 0400` mounting for `MONARR_VAULT_KEY_FILE`.
- **Fail-closed tracker & fleet enforcement:** Enforced the `<=3` simultaneous strict-tracker (BTN/PTP) egress-IP ceiling and VPN kill-switch health checks across both qBittorrent and Transmission before transfer submission (counting unknown egress IPs conservatively and clearing cached IPs on interface changes), plus multi-instance/mapped-path Guardian support with per-`MediaKind` write gates and split-cour unmatched episode holds.
- **AppSec, proxy & subprocess isolation:** Restricted zero-user implicit loopback admin to direct non-proxied loopback peers, defaulted `web.enable_mcp_http = false`, scoped automatic IP-literal `Host` allowlisting to private/local ranges, allowed non-loopback binds when an enabled admin user exists, enforced `Sec-Fetch-Site`/matching `Origin` CSRF checks on cookie-authenticated mutations, scrubbed inherited secret env vars across media/postprocess subprocesses, and sanitized `502` upstream errors.
- **Split WASM budgets, static CSP & HFE gates:** Enforced explicit gzipped budgets in `xtask bundle` for startup (`<=1 MiB`), lazy Globe (`<=64 KiB` with `5,004 B` headroom), lazy admin WASM (`<=512 KiB`), and lazy JS islands (`<=64 KiB`), added fail-closed static `style=`/`innerHTML` scanning and headless Chromium `securitypolicyviolation` CI checks, closed Incognito (`Shift+I`) mask gaps, fixed Globe `Space`/`Escape` focus handling, added 2-phase `dry_run` confirmation to `⌘K` `ResumeAllTransfers`, fixed mobile `#monarr-workflows-slot` clearance and tablet `>=44px` touch targets, split Day-0 `"Fresh setup"` vs `"Import from *arr"` CTAs, and fixed WebSocket reconnect countdown timer leaks.
- **Codified release engineering & supply chain:** Committed `docker/mediacenter/Dockerfile.runtime`, safe container-cloning `scripts/release/{build,stage-image,verify-idle,activate}.sh`, non-destructive `monarr_pr_verifier.py` defaults, GPL-3.0 `gosu` replacement with `util-linux` `setpriv`, `THIRD_PARTY_NOTICES.md`, pinned `rust-toolchain.toml` (`1.99.1`), 3-lockfile `cargo deny`, `monarr.example.toml` parity tests, docs/site/brand sync, and `.github/workflows/release.yml` (4-target binaries, `SHA256SUMS`, CycloneDX/SPDX SBOMs, multi-arch `ghcr.io/getmonarr/monarr`, and SLSA build-provenance attestations).

### Changed

- **ZIP files:** Updated the ZIP library from version 2 to 9, which fixes crashes on damaged archives. Monarr still refuses an archive whose second copy of a name or comment is damaged.
- **Rust 1.99:** Building Monarr from source now needs Rust 1.99 or newer, up from 1.88. The interface that loads first is about 36 KB smaller as a result.
- **New look for every main screen:** Posters now show the state of things. Full colour is here, grey is on its way and orange needs you. Home, Activity, Library, Calendar, Discover and Seeding protection each open with one sentence that sums them up. Activity can be arranged by stage, by the space removing a transfer would free, or as the full list. The Library has a distance slider, from every title at once to large posters. Its earlier cards are under Details. Seeding rules are set by moving a line across a chart of what each rule holds, and a rule that protects less asks for confirmation.
- **Extracted `monarr-bt` into standalone repository (`getmonarr/monarr-bt`):** Removed embedded `monarr-bt`, `monarr-qbit-compat`, `monarr-capmail`, `bt-native`/`bt-public-bench` features, and native-BT UI/MCP surfaces from `monarr` while keeping `monarr-metainfo`, `monarr-maker`, historical SQLite migration `0028`, and graceful config/DB deserialization compatibility for legacy `native_bt` entries.
- **Deep qBittorrent 4.x & 5.x fleet integration:** Upgraded `monarr-clients`, `bin/monarr`, `monarr-web`, `monarr-mcp`, and `monarr-ui` with a single-source-of-truth `sync/maindata` + `sync/torrentPeers` incremental `rid` engine, automatic 4.x/5.x WebAPI capability negotiation (`stop`/`start` vs `pause`/`resume`), multi-instance fleet control, native batch `h1|h2` mutations, categories/tags/pieces/rename/queue/webseeds/logs, VPN kill-switch monitoring, strict safe-allowlist preferences control, `RemotePathMapping` hardlink/`EXDEV` verification, and unified `SafeHardlink` unshared-file cleanup.
- **Limits when adding a torrent:** A ratio, seeding time or speed limit is refused for a client that cannot set it while adding, such as Transmission. It used to be dropped without a word. Add the torrent without limits or choose a qBittorrent instance.
- **Removing at a limit:** The qBittorrent actions "remove" and "remove with files" are refused when adding or tuning a torrent, because the client would then delete by itself.
- **Numbers in the Sonarr, Radarr and Lidarr APIs:** Custom formats, delay profiles, import lists, notifications and indexers without a number in their stored ID now have a fixed number. The old one was its position in the list, so it could point to another format after a change. Tools that saved such a number, for example Recyclarr or Profilarr, need to read the list once more. When two entries share a number, reads and writes by it are refused. A profile that refers to an unknown custom format is refused as well.
- **Quality profile numbers:** The numbers Sonarr and Radarr apps know your quality profiles by now stay as they are today. Until now, adding or renaming a profile moved the others, so an app or a saved request rule could end up with a different profile.
- **Racer filters:** A filter list that cannot be loaded matches nothing, and a filter with an unknown field is refused.
- **Settings:** Saving names the changed settings that wait for a restart. Import mode, Racer listen-only, media server, feed and notification settings apply at once, and a failed save puts all of them back.
- **Share limits and Trakt lists in the API:** Setting share limits without a ratio or a time is answered with an error instead of doing nothing. A Trakt import list saved through the Sonarr or Radarr API needs your Trakt client ID, in the new `clientId` field.

### Fixed

- **VPN state in the qBittorrent console:** The heading said "Connected" whenever Monarr could reach qBittorrent, even with its VPN down. It now gives the VPN's state first and the client's separately.
- **qBittorrent without a VPN:** Leaving the network interface open is no longer shown as a warning, since you may not use a VPN or one may already cover the whole host. The client's Overview now sets, changes or clears the VPN interface. Clearing it also clears the VPN's address, which would otherwise keep qBittorrent on it. A chosen interface that disconnects or disappears still raises an alert.
- **Safari:** Closing a window returns you to the button that opened it, and right-clicking a transfer column heading keeps the column chooser open, as in other browsers.
- **Live TV guide:** Programmes stand at their time. The page's security policy blocked their position.
- **Missing posters:** Transfers that Monarr did not start itself now show the poster of the one library title their release name fits. Calendar entries show their title's poster.
- **Orphan count in the seeding report:** Files inside a pack that is still seeding are no longer counted as orphans when the client lists only the pack's folder. Moving orphans to the recycle bin was not affected.
- **Settings lock:** Locking settings from the web page could never be undone. Stop Monarr and run `monarr unlock-mutations`. It removes only that saved lock.
- **Removing downloads:** An unfinished download is never picked for pruning, and its partial data in a separate folder no longer counts as an orphan. Orphans are moved only from folders you configured. A file that cannot be read holds the removal back. A ratio below 1.0 can no longer weaken BTN's own rule.
- **qBittorrent:** Monarr never sets a share limit that makes the client delete by itself. A torrent whose privacy is unknown is looked up instead of being treated as public, and a private torrent's tracker can only be replaced within the same family.
- **Cross-seeding:** A partial match no longer links a file of the right size that could not be checked against the torrent.
- **Edits during an import or scan:** Turning monitoring off, choosing another profile or editing a title is kept when an import, a metadata refresh or a library scan finishes later. Two entries for one title are merged with their downloads, history and protection.
- **Profiles from Sonarr and Radarr tools:** Delay profiles, release profiles and notifications saved through those APIs now take effect. Changing a quality profile judges stored episodes again.
- **Lidarr API:** The queue, blocklist, indexers, notifications, exclusions, delay profiles and release profiles now show the music entries that exist. They used to be empty or to show entries for TV and films. A release search returns its results, and artists carry their quality profile and tags.
- **Release names:** Season ranges, packs, worded episodes, "2nd Season - 05", revisions, TS and 4K labels are read correctly in more cases, and ordinary words are no longer taken for streaming services.
- **Live TV recordings:** A recording follows its show when the guide moves it, back-to-back shows on one channel are both recorded, and long lists no longer cause repeats. A recording that ends early is kept and says so. "Keep latest" counts every recording, not only the newest 500, so it may remove old ones it missed before.
- **Live TV rules and sources:** A rule no longer records a placeholder guide entry. A source's own headers are sent only to that source's server.
- **Downloads waiting for a free slot:** A torrent that is only queued in the client no longer counts as stalled, so it is not removed, blocked and searched again.
- **Usenet and subtitles:** A damaged article is repaired from the recovery files where possible instead of failing the download. Subtitles for TV episodes are recognised by the show's ID, so good matches are no longer turned down.
- **Transcoding:** A long film is no longer encoded again because the final check ran out of time. Encoding with VAAPI keeps 10-bit video, and embedded cover art no longer makes it fail. An imported Tdarr plugin that cleans subtitles no longer removes audio tracks instead, and tracks without a language are kept. An imported Tdarr or FileFlows flow now follows its connections, so "if not HEVC, encode" is no longer read the other way round. One that branches is held.
- **Collections:** A collection with its own schedule still runs when its job starts late, and one list that cannot be loaded no longer stops the others. "Most watched" is filled separately for films and shows.
- **Poster badges:** Restoring a poster works right after the badges were added and after Plex refreshed the title. Both used to look like a change by someone else and blocked the poster for good. A poster you choose in Plex after a restore is kept.
- **TRaSH guide profiles:** Applying a guide profile now also brings the custom formats it lists, and later changes to its qualities, cutoff or minimum score are shown and applied. Cleaning up old formats leaves those of another guide profile alone.
- **Calendar:** One failed day or source no longer costs the others, and data that could not be saved is fetched again. Titles you merged stay merged. A second season is listed as returning, not as new. Every title gets its turn when posters and TVDB dates are looked up.
- **Custom indexers:** Definitions with ordered fields, conditions, entities, months and years or 1024-based sizes are read as written.
- **Migration:** Names, paths and passwords with `&` or quotes are read correctly from the old apps, and Windows paths are written correctly to the exported settings. Docker Compose files that use `$VARIABLE` or list the web port second are understood. IRC networks that were switched off stay out.
- **Plex sign-in:** Only the browser that started a Plex sign-in can finish it.
- **Requests:** Someone who may manage users can no longer take over an administrator or grant rights they do not have. The setting that hides other people's requests now works.
- **Email and IRC:** A reply by email is relayed once, stays unread until it has been, and is accepted only from the one sender address in the message. A failed alert email no longer silences the next one.
- **Swarm globe:** Traffic history no longer counts the same bytes again after a restart or when a peer drops out of view. Totals saved before this are not corrected.
- **Guides and feeds:** Control characters in titles no longer make the XML unreadable.
- **Stability:** Odd text or huge numbers in release names, feeds, mail servers and settings can no longer stop the server.
- **Removal messages:** After removing downloads, the message says how many were really removed and why others were held back. It used to report success for all of them.
- **Pages that stay open:** Alerts on Home, transfer details and the full transfer list keep up by themselves without losing your place, and an offline page says when its data is from.
- **Settings page:** Emptying a field now clears the saved value. The assistant address left the System page: the running server refuses to change it, and that refusal blocked every other change saved with it. Set it in the settings file.
- **Assistant and TV alerts:** An installation without these optional helpers no longer shows "Sync Stale" on every page. If a helper you use goes down, it is still reported.

### Added

- **Production release, packaging, CI & Day-2 operations hardening:**
  - Added tag-driven multi-arch release workflow ([`.github/workflows/release.yml`](./.github/workflows/release.yml)) publishing static `x86_64`/`aarch64` Linux `musl` and macOS archives, CycloneDX and SPDX SBOMs, keyless Sigstore Cosign signatures (`SHA256SUMS.txt.sigstore.json`), SLSA v1 provenance attestations, and multi-arch (`linux/amd64`, `linux/arm64`) `ghcr.io/getmonarr/monarr` container images with OCI revision and binary SHA-256 metadata.
  - Added hardened bare-metal `systemd` service template ([`deploy/monarr.service`](./deploy/monarr.service)), Day-0/Day-2 operator runbook ([`docs/OPERATIONS.md`](./docs/OPERATIONS.md)), codified production container cutover scripts ([`scripts/release/README.md`](./scripts/release/README.md)), `scripts/` release-gate inventory ([`scripts/README.md`](./scripts/README.md)), and opt-in SHA-256-pinned container media helper build arg (`--build-arg MONARR_MEDIA_TOOLS=true` for `yt-dlp` and `deno`).
  - Expanded [`Workspace CI`](./.github/workflows/ci.yml) to verify docs/CSP/MSRV parity ([`scripts/ci/check_docs_parity.py`](./scripts/ci/check_docs_parity.py)), headless Chromium CSP & viewport smoke ([`tests/browser/csp-smoke.mjs`](./tests/browser/csp-smoke.mjs)), clean-archive `docker buildx` builds, `crates/monarr-ui` and `tools/tear` `cargo-deny` lockfile audits, `monarr-ui` host unit tests, `xtask chaos --run`, proxy-scrubbed and `--test-threads`-bounded daemon/Guardian tests, and static `x86_64`/`aarch64` `musl` binary linking.
- **Delete replaced files:** Library → Storage & seeding now opens with every larger file that has a verified copy at your target resolution. Search and sort the list, select files, review the exact result and delete them in one run. Season packs can be cleared once their seeding goals are met. Subtitle files that Monarr saved for the larger file go with it when the copy has the same languages. Files that must stay show the reason. A video that Monarr could not match to an episode holds only the episode its name states, not the whole show, and the reason names it. See [Delete replaced files across the library](./docs/DUPLICATE_REVIEW.md#delete-replaced-files-across-the-library).
- Flagship repository documentation (`README.md`, `CHANGELOG.md`) and minimalist vector brand mark ([`docs/assets/monarr-icon.svg`](./docs/assets/monarr-icon.svg)).
- Dual MIT / Apache-2.0 license texts ([`LICENSE-MIT`](./LICENSE-MIT), [`LICENSE-APACHE`](./LICENSE-APACHE)), vulnerability disclosure policy ([`SECURITY.md`](./SECURITY.md)), contributor guide ([`CONTRIBUTING.md`](./CONTRIBUTING.md)), code of conduct ([`CODE_OF_CONDUCT.md`](./CODE_OF_CONDUCT.md)), and GitHub issue/PR templates.
- Workspace CI workflow, Dependabot configuration, Cargo workspace metadata, and `getmonarr/monarr` deployment URL alignment.
- Public-safe repository anti-leak guardrails (`.gitignore`, `.gitleaks.toml`, and Privacy & Security Guard CI workflow).
- **Single-binary modular control plane (`bin/monarr`):**
  - Compile-time Cargo profiles (`full` default, `nas-mediacenter`, `arr-ecosystem`), 26 runtime modules, and individual capability flags (`archive`, `indexers`, `bt-external`, `usenet`, `media-library`, `media-tv`, `media-movies`, `media-subtitles`, `media-feeds`, `media-music`, `media-books`, `media-illustrated`, `crossseed`, `guardian`, `racer`, `maker`, `transcode`, `integrity`, `collections`, `policy-sync`, `requests`, `retention`, `notifications`, `live-tv`, `mediaserver`, `plex`, `horizon`, `web`, `mcp`, `reader-check`).
  - Runtime module toggling via `[modules]` in [`monarr.example.toml`](./monarr.example.toml), the Web UI, and MCP `monarr_module_toggle`.
  - Full CLI surface: `serve`, `mcp`, `init-config`, `check`, `status`, `transfers`, `guardian-audit`, `modules`, `import-arr`, `explain-release`, `make-torrent`, `horizon`, `plex`, `metadata`, `bt-route`, `bt-migrate`, `secrets`, `cross-seed-btn-hashes`, `db`, `transition`, `feeds`, `collections`, `policy`, `cross-seed`, and `guardian`.
- **Shared substrate & storage safety:**
  - Single SQLite WAL database (`monarr.db`) with `PRAGMA locking_mode = EXCLUSIVE` (preventing host `-shm` exposure) and `PRAGMA synchronous = FULL`, plus `db check`, `db checkpoint`, and `db backup` (`VACUUM INTO`).
  - Write-only AES-256-GCM `SecretVault` (`ring::aead`, `monarr-secret-v1:<key>` AAD, `zeroize`, `0600` key file) with automatic URL/passkey/token redaction across logs, errors, telemetry, and MCP.
  - POSIX `(dev, ino, nlink)` atomic hardlink storage engine (`StorageEngine`) with same-filesystem preflight checks and Guardian HnR locks before deletion, eviction, or transcode planning.
- **Embedded Leptos CSR WebAssembly UI & Headless APIs:**
  - Pure-Rust `Leptos CSR` Web UI (`crates/monarr-ui`) built with `wasm-bindgen` and `wasm-opt -Oz` under a strict `<= 1 MiB` gzipped bundle cap (zero Node.js), featuring 8 navigation workspaces, command palette (`Cmd/Ctrl+K`), WebGL2 Swarm Globe (`globe.js`), and an isolated `/requests` PWA.
  - Native MCP server (`stdio` and Bearer-authenticated `POST /mcp`) with untrusted external metadata fencing (`<<<UNTRUSTED_DATA>>>`) and two-phase single-use `confirm_token` gating for destructive mutations.
  - Authenticated `/api/v1/*` REST API, OpenMetrics (`/api/v1/metrics`), and opt-in compatibility shims for Sonarr (`/sonarr/api/v3/*`), Radarr (`/radarr/api/v3/*`), Seerr (`/seerr/*`), and Torznab (`/torznab/*`).
- **Deployment manifests:**
  - Multi-stage [`Dockerfile`](./Dockerfile), [`docker-compose.yml`](./docker-compose.yml), and Unraid template ([`docker/unraid/my-monarr.xml`](./docker/unraid/my-monarr.xml)).

### Security

- Enforced `#![forbid(unsafe_code)]` workspace-wide in [`Cargo.toml`](./Cargo.toml) (`panic = "abort"` in release).
- Hardened HTTP security headers (`Content-Security-Policy` with `'wasm-unsafe-eval'`, `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`), DNS-rebinding `Host` allowlists, per-IP auth lockout (`429`), and anti-LAN-spoofing header checks.

---

- **Historical standalone `monarr-bt` releases (`monarr-bt-v0.1.0` – `monarr-bt-v0.2.0`):** Previously developed in this monorepo and subsequently extracted into the dedicated repository [getmonarr/monarr-bt](https://github.com/getmonarr/monarr-bt).

[Unreleased]: https://github.com/getmonarr/monarr/compare/v0.1.4...HEAD
[0.1.4]: https://github.com/getmonarr/monarr/compare/v0.1.3...v0.1.4
[0.1.3]: https://github.com/getmonarr/monarr/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/getmonarr/monarr/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/getmonarr/monarr/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/getmonarr/monarr/releases/tag/v0.1.0
