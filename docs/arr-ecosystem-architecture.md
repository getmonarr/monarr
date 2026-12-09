# Monarr `*arr` Ecosystem Integration Architecture

## 1. First-Principles Decomposition: 6 Archetypes, 32 Modular Capabilities

Instead of duplicating 15 separate `.NET`/Python/Go databases, HTTP loops, and polling state machines, Monarr consolidates the `*arr` ecosystem onto **one shared Rust + SQLite WAL + `EventBus` substrate**, isolating only the genuinely dissimilar domain rules behind Rust traits and Cargo feature flags.

| Archetype | Shared Foundation | Modules (`ModuleId`) & Upstream Equivalents | Dissimilar Domain Axes |
|---|---|---|---|
| **A. Catalog Acquisition** | `CatalogItem` + `ExternalIdRef` + `CatalogNode` + `SearchQuery` + `QualityProfile` + `TransferBinding` + Atomic Hardlink Import | **Implemented:** `media-tv` (**Sonarr**), `media-movies` (**Radarr**), `media-feeds` (**Pinchflat** / Podgrab)<br>**Planned / Schema-Only (`MediaKind` & SQLite schema only; no `ModuleId`/runtime yet):** `media-music` (**Lidarr**), `media-books` (**Chaptarr** / retired Readarr), `media-comics` (**Kapowarr** / Mylar3), `media-manga` (**Kaizoku** / Suwayomi), `media-adult` (**Whisparr**) | Hierarchy depth (`Series->Season->Episode`, `Volume->Issue`), release availability gates, edition/format scoring, TPB coverage dedup, privacy root isolation, non-tracker RSS/Atom feed ingestion |
| **B. Discovery & Signal** | `IndexerClient` + `TokenBucket` + `CircuitBreaker` + `PersistentHourlyQuotaBudget` (`monarr-db`) + `grab_history` + `EventBus` | `indexers` (**Prowlarr**), `racer` (**autobrr**), `horizon` (backlog/hunt) | Priority lanes (`Interactive` > `RacerAnnounce` > `RssSync` > `BacklogHunt` with `interactive_reserve`), sub-second IRC announce matching, per-item hunt cooldowns |
| **C. Transport & Seed Lifecycle** | `TransferBackend` + `QbitSyncStore` (`sync/maindata`) + `TransferBinding` + `inode_index` `(dev, ino, nlink)` | `bt-external` (deep **qBittorrent 4.x/5.x** fleet engine + **Transmission**), `usenet` (**experimental** `monarr-usenet` NNTP/yEnc, `modules.usenet = false` default; no PAR2 repair, archive extraction, or bandwidth limit), `crossseed` (**cross-seed**), `guardian` (**qbit_manage / Cleanuperr**), `unpack` (**Unpackerr**), `maker` (**mkbrr**) | Incremental `rid` delta sync, 4.x/5.x capability negotiation, VPN kill-switch monitoring, canonical `RemotePathMapping`, strict-whitelist client verification (`monarr-core::policy`), BEP-3/BEP-52 piece cross-seeding, HnR/ratio/bonus pruning, Zip-Slip extraction, malware/stalled hygiene |
| **D. Post-Import Ops** | `MediaFile` + `postprocess_jobs` + `SafetyVerdict` (`nlink` & HnR lock) | `media-subtitles` (**Bazarr**), `transcode` (**Tdarr / Unmanic / FileFlows**), `integrity` (**Checkrr**), `collections` (**Kometa / PMM**) | Sidecar subtitle language detection, **copy-on-write transcode on `nlink > 1` or HnR lock**, container magic-byte integrity verification, declarative smart collections |
| **E. Policy & Scoring-as-Code** | `monarr-scoring::QualityProfile` + `policy_bundles` + `kv_settings` | `policy-sync` (**Recyclarr / Profilarr / Configarr**) | Versioned TRaSH-Guides & Dictionarry custom-format bundles, dry-run drift diffing, live SQLite profile activation |
| **F. Requests, Retention & Ops** | `media_requests` + `watch_events` + `SafetyVerdict` + `EventBus` + `ControlPlane` | `requests` (**Seerr / Overseerr / Jellyseerr**), `retention` (**Maintainerr / Janitorr**), `telemetry` (**Tautulli / Tracearr**), `notifications` (**Notifiarr**), `live-tv` (**Dispatcharr / Tunarr**), `mediaserver`, `plex`, `web`, `mcp` | Per-user weekly quotas & auto-fulfill on `FileImported`, **fail-closed HnR/hardlink retention guard**, playback analytics, deduplicated alerts, M3U/XMLTV EPG |

## 2. Shared Data Engineering Graph (`0002_arr_ecosystem.sql`)

All modules read and write one SQLite WAL database (`monarr-db`):

- `catalog_items` ← `external_ids` (`imdb`, `tmdb`, `tvdb`, `tvmaze`, `anilist`, `mal`, `anidb`, `musicbrainz_*`, `isbn13`, `asin`, `comicvine`, `mangadex`, `stashdb`, `tpdb`, `youtube_channel`, `rss_feed`) — planned/schema-only kinds (`music`, `books`, `comics`, `manga`, `adult`) share schema tables while runtime orchestration is currently implemented for `media-tv`, `media-movies`, and `media-feeds`
- `catalog_items` ← `catalog_nodes` (`season`, `episode`, `special`, `edition`, `album`, `track`, `work`, `chapter`, `issue`, `scene`, `feed_entry`)
- `catalog_items` ← `transfer_bindings` (`info_hash`, `indexer_id`, `release_title`, `grab_score`, `state`, `hnr_protected`, `blocklisted`, `blocklist_reason`)
- `grab_history` & `indexer_capabilities` (shared feedback loop between Prowlarr, Sonarr/Radarr, backlog hunting, and Cleanuperr/Guardian)
- `postprocess_jobs`, `media_requests`, `retention_rules` / `retention_queue`, `policy_bundles`, `watch_events`, `notification_channels`

## 3. Deep In-Process Integration Mechanics

### Deep BitTorrent ↔ `*arr` Coupling
1. **Grab (`MediaManager::grab_candidate_for_item`)**: Checks `is_release_blocklisted(info_hash, title)` first, dispatches through `TransferRouter` (honoring canonical `monarr-core` strict whitelists, client version verification on **qBittorrent**/**Transmission**, and BEP-27), writes `TransferBinding` + `GrabHistoryRecord`, and emits `MonarrEvent::TransferBound`.
2. **Completion Auto-Import (`MediaManager::process_completed_transfer`)**: Triggered automatically on `MonarrEvent::TransferCompleted`, hardlinks non-sample media files into the canonical domain path, updates `TransferBinding.state` to `Seeding`, marks linked `CatalogNode`s `Available`, and triggers Seerr fulfillment (`RequestsEngine`) on `MonarrEvent::FileImported`.
3. **Blocklist & Swap**: `MediaManager::blocklist_transfer` marks `TransferBinding`s `blocklisted = 1`, records `grab_history`, and emits `MonarrEvent::ReleaseBlocklisted` so the same bad torrent/release is never re-grabbed.

### Deep Prowlarr ↔ `*arr` Coupling
- **Priority Quota Lanes (`IndexerHub::search_with_intent`)**: Every indexer enforces both a short-term `TokenBucket` and a SQLite-backed 1-hour sliding `PersistentHourlyQuotaBudget` (defaulting BTN to 150 req/hr shared across Hub, Racer, Horizon, CrossSeed, and Guardian). `IndexerSearchIntent::BacklogHunt` yields automatically when remaining hourly quota reaches `interactive_reserve`, guaranteeing background hunting never starves interactive or RSS searches.

### External Client & Usenet Status
- **External BitTorrent Clients (`monarr-clients`)**: Supports **qBittorrent** and **Transmission** only (strict-whitelist additions fail closed on unreachable/unverified client versions).
- **Usenet (`monarr-usenet`)**: **Experimental** (`modules.usenet = false` by default). Supports NZB parsing, pure-Rust yEnc decoding, and `kv_settings["usenet.jobs"]` segment/job persistence across restarts, while `par2_repair`, `archive_extract`, and `bandwidth_limit` remain unimplemented (`false`) and `TransferAction::Recheck` fails closed with `MonarrError::Policy`.

## 4. Dissimilar Domain Trait Contracts (`crates/monarr-core/src/traits.rs`)

- `ArrCatalogDomain`: `build_search_queries`, `evaluate_candidate`, `plan_import_path`, `release_gate`, `should_upgrade`.
- `PostImportProcessor`: `check_inode_safety(&SafetyVerdict)` + `plan_action`.
- `PolicySyncProvider`: `diff_bundle(&PolicyBundleSpec)`.
- `LifecycleCoordinator`: `evaluate_dry_run()`.

## 5. Multi-Domain Engineering Standards

- **Rust Engineering**: `#![forbid(unsafe_code)]`, zero circular crate dependencies (`monarr-arr` depends only on `monarr-core`, `monarr-db`, `monarr-kernel`, `monarr-scoring`, `monarr-storage`), independent compile-time Cargo features and runtime hot-toggling.
- **Storage & Reliability Safety**: POSIX `(dev, ino, nlink)` + Guardian HnR lock (`compute_safety_verdict`) enforced uniformly before deletion (`Guardian`, `Maintainerr`) or in-place transcoding (`Tdarr`). Destructive operations and policy syncs default to `dry_run = true`, and Guardian/Cleanuperr fail closed on client hydration timeouts (`hydration_degraded`).
- **Human Factors & UI/UX**: Zero-Node.js pure Rust/WASM frontend (`crates/monarr-ui`, Leptos CSR, `<=1 MiB` gzipped bundle) embedded by `monarr-web` under strict CSP (`'wasm-unsafe-eval'`, no inline scripts/HTML), 7-landmark IA + `⌘K` palette, and a single-pane **Unified Provenance Inspector** joining Catalog, External IDs, Nodes, Live Transfers, Hardlink `nlink`, HnR locks, and Grab History.
