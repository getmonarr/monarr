# Monarr `*arr` Ecosystem Integration Architecture

The [roadmap](ROADMAP.md#one-backend-and-one-release-decision) defines ownership. The [phase index](arr-rebuild/README.md#delivery-sequence) separates demonstrated behavior from open work. The six groups below describe the intended architecture. A component name identifies its role and grants no permission to retire an upstream service.

**13 December 2026.** The [domain registry](../crates/monarr-arr/src/domains/mod.rs) and [runtime bootstrap](../bin/monarr/src/runtime/bootstrap.rs) include paths for music, books and illustrated works as well as TV, films and feeds. Feature selection, active modules, accepted acquisition and verified publication are separate decisions. Reuse the existing registration and [shared contracts](arr-rebuild/README.md#backend-rules). See the [current audit](arr-rebuild/evidence/status-2026-12-13.md) for unproven paths.

## 1. First-Principles Decomposition: 6 Archetypes, 26 Runtime Modules (`ModuleId`)

Monarr uses a shared Rust backend, one SQLite database in WAL mode and an event bus. Domain-specific rules live behind Rust traits and Cargo features (`crates/monarr-arr/src/lib.rs`). Durable ownership and file receipts determine which operations may proceed after a restart.

| Archetype | Shared Foundation | Modules (`ModuleId`) & Upstream Equivalents | Dissimilar Domain Axes |
|---|---|---|---|
| **A. Catalog Acquisition** | `CatalogItem` + `ExternalIdRef` + `CatalogNode` + `SearchQuery` + `QualityProfile` + `TransferBinding` + Atomic Hardlink Import | **Qualified:** `media-tv` (**Sonarr**), `media-movies` (**Radarr**)<br>**Non-qualified / Preview:** `media-feeds` (**Pinchflat** / Podgrab, `preview_timers`), `media-music` (**Lidarr**, `shadow_preview`), `media-books` (**Chaptarr** / retired Readarr, `preview_only`), `media-illustrated` (**Kapowarr** / Mylar3 / Kaizoku / Suwayomi, `preview_only`) | Hierarchy depth (`Series->Season->Episode`, `Album->Disc->Track`, `Work->Chapter`, `Volume->Issue`), release availability gates, edition/format scoring, TPB coverage dedup, non-tracker RSS/Atom feed ingestion |
| **B. Discovery & Signal** | `IndexerClient` + `TokenBucket` + `CircuitBreaker` + `PersistentHourlyQuotaBudget` (`monarr-db`) + `grab_history` + `EventBus` | `indexers` (**Prowlarr**), `racer` (**autobrr**), `horizon` (**Horizon**, backlog/hunt) | Priority lanes (`Interactive` > `RacerAnnounce` > `RssSync` > `BacklogHunt` with `interactive_reserve`), sub-second IRC announce matching, per-item hunt cooldowns |
| **C. Transport & Seed Lifecycle** | `TransferBackend` + `QbitSyncStore` (`sync/maindata`) + `TransferBinding` + `inode_index` `(dev, ino, nlink)` | `bt-external` (deep **qBittorrent 4.x/5.x** fleet engine + **Transmission**), `usenet` (**experimental** `monarr-usenet` NNTP/yEnc, `modules.usenet = false` default; optional PAR2 repair and extraction, SABnzbd and NZBGet queues), `crossseed` (**cross-seed**, depends on `bt-external`), `guardian` (**qbit_manage / Cleanuperr**, depends on `bt-external`) *(plus `maker` / `reader-check` Cargo helpers)* | Incremental `rid` delta sync, 4.x/5.x capability negotiation, VPN kill-switch monitoring, canonical `RemotePathMapping`, strict-whitelist client verification (`monarr-core::policy`), BEP-3/BEP-52 piece cross-seeding, HnR/ratio/bonus pruning |
| **D. Post-Import Ops** | `MediaFile` + `postprocess_jobs` + `SafetyVerdict` (`nlink` & HnR lock) | `media-subtitles` (**Bazarr**), `transcode` (**Tdarr / Unmanic / FileFlows**), `integrity` (**Checkrr**), `collections` (**Kometa / PMM**, workflow dep: `plex`) | Sidecar subtitle language detection, **copy-on-write transcode on `nlink > 1` or HnR lock**, container magic-byte integrity verification, declarative smart collections |
| **E. Policy & Scoring-as-Code** | `monarr-scoring::QualityProfile` + `policy_bundles` + `kv_settings` | `policy-sync` (**Recyclarr / Profilarr / Configarr**) | Versioned TRaSH-Guides & Dictionarry custom-format bundles, dry-run drift diffing, live SQLite profile activation |
| **F. Requests, Retention & Ops** | `media_requests` + `watch_events` + `SafetyVerdict` + `EventBus` + `ControlPlane` | `requests` (**Seerr / Overseerr / Jellyseerr**, workflow dep: `media-tv`/`media-movies`), `retention` (**Maintainerr / Janitorr**, `guarded_preview`), `notifications` (**Notifiarr**), `live-tv` (**Dispatcharr / Tunarr**), `mediaserver`, `plex`, `web` (daemon shutdown required to stop), `mcp` | Per-user weekly quotas & auto-fulfill on `FileImported`, **fail-closed HnR/hardlink retention guard**, deduplicated alerts, M3U/XMLTV EPG, HTTP UI/REST & MCP |

### Runtime Capability Truth, Dependencies & Lifecycle Boundaries

1. **Five Distinct Runtime Flags (`ModuleId` + `/api/v1/modules` + `/api/v1/ecosystem`):**
   - `compiled`: Cargo feature compiled into the running binary (`media-library` compiles shared catalog types cleanly without enabling `bt-external` or `indexers`).
   - `enabled`: Runtime toggle in `ModuleRegistry` (`monarr.toml` `[modules]` / UI / REST / MCP).
   - `healthy`: `compiled && enabled && state == Running` (live subsystem operational health).
   - `operationally_qualified` + `qualification_status`: Whether automated mutating workflows are qualified (`qualified`) versus gated (`experimental`: `usenet`; `shadow_preview`: `media-music`; `preview_only`: `media-books`, `media-illustrated`; `guarded_preview`: `retention`; `preview_timers`: `media-feeds`).
   - `restart_required`: Config or binding changes that cannot hot-swap cleanly and need a daemon restart.
2. **Cross-Module Dependency Enforcement:**
   - Required module dependencies (`crossseed -> bt-external`, `guardian -> bt-external`) and workflow-scoped dependencies (`media-tv`/`media-movies` `release_search -> indexers` and `transfer_dispatch -> bt-external`, `racer -> bt-external`, `horizon -> indexers`, `requests -> media-tv/media-movies`, `collections -> plex`) are derived from `ArrRegistry`.
   - Disabling `bt-external` fails closed on pending transfer dispatch (`ModuleDisabled(BtExternal)`) while preserving catalog items and durable attempt ownership and keeping unrelated modules healthy. Unavailable module/dependency controls are disabled consistently in REST, UI, and MCP (`tools/list` filtering + `tools/call` `MODULE_DISABLED` / `MODULE_NOT_COMPILED` gate).
3. **Toggle, Patch, Restart & Rollback Rules:**
   - `web` refuses runtime disable (`stop_requires_daemon_shutdown: true`; stop the daemon or set `[modules] web = false` before boot).
   - Changing static HTTP listener/UI routes (`web.bind`, `web.tls`, `web.enable_ui`), static MCP route/credentials/assistant backend (`mcp.http_path`, `mcp.auth_token`, `web.assistant_backend`), or weakening MCP security flags sets `restart_required` cleanly.
   - Invalid mixed config patches or validation failures roll back cleanly without corrupting live module state.

## 2. Shared Data Engineering Graph (`0002_arr_ecosystem.sql`)

All modules read and write one SQLite WAL database (`monarr-db`):

- `catalog_items` ← `external_ids` (`imdb`, `tmdb`, `tvdb`, `tvmaze`, `anilist`, `mal`, `anidb`, `musicbrainz_*`, `isbn13`, `asin`, `comicvine`, `mangadex`, `stashdb`, `tpdb`, `youtube_channel`, `rss_feed`) — several domains share these identifiers before their runtime workers are available.
- `catalog_items` ← `catalog_nodes` (`season`, `episode`, `special`, `edition`, `album`, `track`, `work`, `chapter`, `issue`, `scene`, `feed_entry`)
- `catalog_items` ← `transfer_bindings` (`info_hash`, `indexer_id`, `release_title`, `grab_score`, `state`, `hnr_protected`, `blocklisted`, `blocklist_reason`)
- `grab_history` & `indexer_capabilities` (shared feedback loop between Prowlarr, Sonarr/Radarr, backlog hunting, and Cleanuperr/Guardian)
- `postprocess_jobs`, `media_requests`, `retention_rules` / `retention_queue`, `policy_bundles`, `watch_events`, `notification_channels`

## 3. Deep In-Process Integration Mechanics

### Deep BitTorrent ↔ `*arr` Coupling
1. **Acquisition.** [Media selection](../crates/monarr-media/src/lib.rs#L1501) passes the candidate to the selected client. A [durable attempt](../crates/monarr-db/src/torrent_attempts.rs) distinguishes the instance, hash and generation. Reconcile a lost reply before resubmitting.
2. **Publication.** Completion events and the [recovery sweep](../crates/monarr-media/src/recovery.rs) converge on the importer. The [claim checks](arr-rebuild/02-durable-jobs.md#execution-sequence) protect the binding during publication. Requests and playback use verified file coverage. Seeding and delivery receipts remain separate.
3. **Blocklisting.** [MediaManager::blocklist_transfer](../crates/monarr-media/src/lib.rs#L1627) serializes the decision with publication and records the affected transfer and history. [Replacement limits](arr-rebuild/evidence/delivery-2026-12-12.md#tv-and-movie-refresh-upgrades-and-retry-limits) were checked separately. A full corruption-to-replacement trial remains open.

### Deep Prowlarr ↔ `*arr` Coupling
- **Priority Quota Lanes (`IndexerHub::search_with_intent`)**: Every indexer enforces both a short-term `TokenBucket` and a SQLite-backed 1-hour sliding `PersistentHourlyQuotaBudget` (defaulting BTN to 150 req/hr shared across Hub, Racer, Horizon, CrossSeed, and Guardian). `IndexerSearchIntent::BacklogHunt` yields automatically when remaining hourly quota reaches `interactive_reserve`, guaranteeing background hunting never starves interactive or RSS searches.

### External Client & Usenet Status
- **External BitTorrent Clients (`monarr-clients`)**: Supports **qBittorrent** and **Transmission** only (strict-whitelist additions fail closed on unreachable/unverified client versions).
- **Usenet** remains experimental and disabled by default. Native NNTP/yEnc supports [optional article pacing](arr-rebuild/evidence/native-scheduling.md#scheduling-and-capacity) and isolated PAR2 repair and extraction. External SABnzbd and NZBGet clients own their processing. [Native, outbound, inbound and peer checks](USENET_AND_RUNTIME_PLAN.md#implementation-and-validation) have separate results.

## 4. Dissimilar Domain Trait Contracts (`crates/monarr-core/src/traits.rs`)

- `ArrCatalogDomain`: `build_search_queries`, `evaluate_candidate`, `plan_import_path`, `release_gate`, `should_upgrade`.
- `PostImportProcessor`: `check_inode_safety(&SafetyVerdict)` + `plan_action`.
- `PolicySyncProvider`: `diff_bundle(&PolicyBundleSpec)`.
- `LifecycleCoordinator`: `evaluate_dry_run()`.

## 5. Multi-Domain Engineering Standards

- **Rust Engineering**: `#![forbid(unsafe_code)]`, zero circular crate dependencies ([monarr-arr](../crates/monarr-arr/Cargo.toml) uses `monarr-core`, `monarr-db`, `monarr-kernel`, `monarr-scoring`, `monarr-storage` and optional `monarr-probe`), independent compile-time Cargo features and runtime hot-toggling.
- **Storage and recovery.** Check file identity, links, active readers, seed obligations and writer authority before a destructive action. [Batch removal defaults to preview](arr-rebuild/evidence/delivery-2026-12-12.md#library-safety-and-publication). Direct unlink lacks a reversible batch receipt. [Feed timers](arr-rebuild/14-feeds.md#execution-sequence) remain in preview. A verified local hold cannot establish safe cleanup on every mount.
- **Human Factors & UI/UX**: Zero-Node.js pure Rust/WASM frontend (`crates/monarr-ui`, Leptos CSR, `<=1 MiB` gzipped bundle) embedded by `monarr-web` under strict CSP (`'wasm-unsafe-eval'`, no inline scripts/HTML), 7-landmark IA + `⌘K` palette, and a single-pane **Unified Provenance Inspector** joining Catalog, External IDs, Nodes, `transfers[].binding`, `live_transfer`, `files[].safety`, and `overall_safety` (treating unavailable/stale/ambiguous evidence fail-closed as `Unknown`, disabling unsafe UI controls while keeping server checks and `review_digest` confirmation authoritative).
