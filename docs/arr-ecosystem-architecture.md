# Monarr `*arr` Ecosystem Integration Architecture

## 1. First-Principles Decomposition: 6 Archetypes, 32 Modular Capabilities

Instead of duplicating 15 separate `.NET`/Python/Go databases, HTTP loops, and polling state machines, Monarr consolidates the `*arr` ecosystem onto **one shared Rust + SQLite WAL + `EventBus` substrate**, isolating only the genuinely dissimilar domain rules behind Rust traits and Cargo feature flags.

| Archetype | Shared Foundation | Modules (`ModuleId`) & Upstream Equivalents | Dissimilar Domain Axes |
|---|---|---|---|
| **A. Catalog Acquisition** | `CatalogItem` + `ExternalIdRef` + `CatalogNode` + `SearchQuery` + `QualityProfile` + `TransferBinding` + Atomic Hardlink Import | `media-tv` (**Sonarr**), `media-movies` (**Radarr**), `media-music` (**Lidarr**), `media-books` (**Chaptarr** / retired Readarr), `media-comics` (**Kapowarr** / Mylar3), `media-manga` (**Kaizoku** / Suwayomi), `media-adult` (**Whisparr**), `media-feeds` (**Pinchflat** / Podgrab) | Hierarchy depth (`Series->Season->Episode`, `Volume->Issue`), release availability gates, edition/format scoring, TPB coverage dedup, privacy root isolation, non-tracker RSS/Atom feed ingestion |
| **B. Discovery & Signal** | `IndexerClient` + `TokenBucket` + `CircuitBreaker` + `HourlyQuotaBudget` + `grab_history` + `EventBus` | `indexers` (**Prowlarr**), `racer` (**autobrr**), `hunter` (**Huntarr**) | Priority lanes (`Interactive` > `RacerAnnounce` > `RssSync` > `BacklogHunt` with `interactive_reserve`), sub-second IRC announce matching, per-item hunt cooldowns |
| **C. Transport & Seed Lifecycle** | `TransferBackend` + `TransferBinding` + `inode_index` `(dev, ino, nlink)` | `bt-native`, `bt-external` (**qBittorrent / Transmission / Cleanuperr / Decluttarr / Swaparr**), `usenet` (**SABnzbd / NZBGet**), `crossseed` (**cross-seed**), `guardian` (**qbit_manage**), `unpack` (**Unpackerr**), `maker` (**mkbrr**) | BEP-27 strict `private=1` guard, tracker whitelist routing, BEP-3 piece SHA-1 cross-seeding, HnR/ratio/bonus pruning, Zip-Slip extraction, malware/stalled hygiene |
| **D. Post-Import Ops** | `MediaFile` + `postprocess_jobs` + `SafetyVerdict` (`nlink` & HnR lock) | `media-subtitles` (**Bazarr**), `transcode` (**Tdarr / Unmanic / FileFlows**), `integrity` (**Checkrr**), `collections` (**Kometa / PMM**) | Sidecar subtitle language detection, **copy-on-write transcode on `nlink > 1` or HnR lock**, container magic-byte integrity verification, declarative smart collections |
| **E. Policy & Scoring-as-Code** | `monarr-scoring::QualityProfile` + `policy_bundles` + `kv_settings` | `policy-sync` (**Recyclarr / Profilarr / Configarr**) | Versioned TRaSH-Guides & Dictionarry custom-format bundles, dry-run drift diffing, live SQLite profile activation |
| **F. Requests, Retention & Ops** | `media_requests` + `watch_events` + `SafetyVerdict` + `EventBus` + `ControlPlane` | `requests` (**Seerr / Overseerr / Jellyseerr**), `retention` (**Maintainerr / Janitorr**), `telemetry` (**Tautulli / Tracearr**), `notifications` (**Notifiarr**), `invites` (**Wizarr**), `live-tv` (**Dispatcharr / Tunarr**), `mediaserver`, `web`, `mcp` | Per-user weekly quotas & auto-fulfill on `FileImported`, **fail-closed HnR/hardlink retention guard**, playback analytics, deduplicated alerts, expiring invites, M3U/XMLTV EPG |

## 2. Shared Data Engineering Graph (`0002_arr_ecosystem.sql`)

All modules read and write one SQLite WAL database (`monarr-db`):

- `catalog_items` ← `external_ids` (`imdb`, `tmdb`, `tvdb`, `tvmaze`, `anilist`, `mal`, `anidb`, `musicbrainz_*`, `isbn13`, `asin`, `comicvine`, `mangadex`, `stashdb`, `tpdb`, `youtube_channel`, `rss_feed`)
- `catalog_items` ← `catalog_nodes` (`season`, `episode`, `special`, `edition`, `album`, `track`, `work`, `chapter`, `issue`, `scene`, `feed_entry`)
- `catalog_items` ← `transfer_bindings` (`info_hash`, `indexer_id`, `release_title`, `grab_score`, `state`, `hnr_protected`, `blocklisted`, `blocklist_reason`)
- `grab_history` & `indexer_capabilities` (shared feedback loop between Prowlarr, Sonarr/Radarr/etc., Huntarr, and Cleanuperr/Swaparr)
- `postprocess_jobs`, `media_requests`, `retention_rules` / `retention_queue`, `policy_bundles`, `watch_events`, `notification_channels`

## 3. Deep In-Process Integration Mechanics

### Deep BitTorrent ↔ `*arr` Coupling
1. **Grab (`MediaManager::grab_candidate_for_item`)**: Checks `is_release_blocklisted(info_hash, title)` first, dispatches through `TransferRouter` (honoring tracker whitelists and BEP-27), writes `TransferBinding` + `GrabHistoryRecord`, and emits `MonarrEvent::TransferBound`.
2. **Completion Auto-Import (`MediaManager::process_completed_transfer`)**: Triggered automatically on `MonarrEvent::TransferCompleted`, hardlinks non-sample media files into the canonical domain path, updates `TransferBinding.state` to `Seeding`, marks linked `CatalogNode`s `Available`, and triggers Seerr fulfillment (`RequestsEngine`) on `MonarrEvent::FileImported`.
3. **Blocklist & Swap**: `MediaManager::blocklist_transfer` marks `TransferBinding`s `blocklisted = 1`, records `grab_history`, and emits `MonarrEvent::ReleaseBlocklisted` so the same bad torrent/release is never re-grabbed.

### Deep Prowlarr ↔ `*arr` Coupling
- **Priority Quota Lanes (`IndexerHub::search_with_intent`)**: Every indexer enforces both a short-term `TokenBucket` and a 1-hour sliding `HourlyQuotaBudget` (defaulting BTN to 150 req/hr). `IndexerSearchIntent::BacklogHunt` yields automatically when remaining hourly quota reaches `interactive_reserve`, guaranteeing background Huntarr loops never starve interactive or RSS searches.

## 4. Dissimilar Domain Trait Contracts (`crates/monarr-core/src/traits.rs`)

- `ArrCatalogDomain`: `build_search_queries`, `evaluate_candidate`, `plan_import_path`, `release_gate`, `should_upgrade`.
- `PostImportProcessor`: `check_inode_safety(&SafetyVerdict)` + `plan_action`.
- `PolicySyncProvider`: `diff_bundle(&PolicyBundleSpec)`.
- `LifecycleCoordinator`: `evaluate_dry_run()`.

## 5. Multi-Domain Engineering Standards

- **Rust Engineering**: `#![forbid(unsafe_code)]`, zero circular crate dependencies (`monarr-arr` depends only on `monarr-core`, `monarr-db`, `monarr-kernel`, `monarr-scoring`, `monarr-storage`), independent compile-time Cargo features and runtime hot-toggling.
- **Storage & Reliability Safety**: POSIX `(dev, ino, nlink)` + Guardian HnR lock (`compute_safety_verdict`) enforced uniformly before deletion (`Guardian`, `Maintainerr`) or in-place transcoding (`Tdarr`). Destructive operations and policy syncs default to `dry_run = true`.
- **Human Factors & UI/UX**: Zero-Node.js embedded dashboard (`monarr-web/src/dashboard.html`) with strict `textContent`/`esc()` XSS defense, 6-archetype grouped module browser with search/filtering, and a single-pane **Unified Provenance Inspector** joining Catalog, External IDs, Nodes, Live Transfers, Hardlink `nlink`, HnR locks, and Grab History.
