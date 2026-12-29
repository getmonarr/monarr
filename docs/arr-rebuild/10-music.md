# Phase 10 · Acquire and maintain a music library

[Phase index](README.md#delivery-sequence) · [Remaining work](#remaining-work) · [Recorded checks](#recorded-checks) · [December evidence](evidence/p10-candidate-2026-12-13.md)

**After an album upgrade, does the library still contain every required track on every disc of the selected release?**

Depends on [P08](08-requests-and-compatibility.md) and [P09](09-post-processing.md) · Music domain and metadata maintainers

A complete album means every required track of a chosen release is present. A release group can describe editions with different tracks. Artist names, folder names and audio file counts alone cannot resolve those differences.

## Execution sequence

[Delivery plan](DELIVERY.md) · [Catalog recovery risk](CONSOLIDATION_AUDIT.md#before-expanding-catalogs-and-automation)

One recording can satisfy distinct track positions. Merging them can hide a missing disc or overwrite a collected edition. Start after shared publication, P08 request decisions and P09 processing are qualified for the selected path. Keep new catalog writers in preview while rehearsing recovery.

**Next check.** Use one multi-disc album to prove a complete monitored lifecycle, including the client readback and an interrupted upgrade.

## Remaining work

1. **P10-A and P10-B · Prove the shared contract.** Verify feature-off, module-off and active [catalog registration](../../crates/monarr-media/src/catalog_runtime.rs). Crash once after installation and before mapping. Reopen into a single occurrence receipt. A repeated recording on another disc must remain independently missing or present.
2. **P10-C · Replace Lidarr metadata management.** Stage a detached library with namesakes, compilations, regional releases and standard and deluxe editions. Preserve provider IDs, release group, medium, track index, tags and operator choices. Complete refresh, monitored lists and exclusions. Remove any outgoing Lidarr source and prove zero calls after restart.
3. **P10-D · Complete acquisition.** Compare [scheduled selection](../../crates/monarr-media/src/music_automation.rs), [manual acquisition](../../scripts/verify_music_acquisition.py) and [whole-album recovery](../../scripts/verify_album_acquisition.py). Keep generic guesses held. Admit only proven occurrences and compare tags, duration, audio checks, score and file links through loss, replacement and restart.
4. **P10-E · Close clients.** Extend the [narrow command contract](../../crates/monarr-web/src/lidarr_compat.rs) in [operation groups](evidence/status-2026-12-13.md#operation-groups). Exercise an independent read, search, edit and rescan with reply loss. Test Soularr-style matching and selected slskd transfers by peer, file and byte identity. Read-only inspection proves no write authority.

**Exit.** Compare every monitored occurrence and edition against the independent library after a second scan. No duplicate track, dropped disc, lost seed or unauthorized request. Hand the occurrence contract to P11 and P12.

### Recorded checks

| Task | Recorded evidence · 12–13 Dec 2026 | Action | Exit proof |
|---|---|---|---|
| P10-A | **[Scoped pass](evidence/execution-2026-12-12.md#catalog-identity)** · A real exit after file publication recovered one mapping and event. Unreceipted files, changed revisions and changed target sets stayed held. | Recover [import_catalog_occurrences](../../crates/monarr-media/src/catalog_coverage.rs) through P02 publication intent before treating an occupied destination as a collision. Verify the exact owner, file revision and requested node set. | Exit after installing bytes and before node updates. Reopen and finish the recorded mapping and event once. Identical bytes without that receipt and changed bytes with it both stay held. |
| P10-B | **[Scoped pass](evidence/execution-2026-12-12.md#native-music-and-edition-recovery)** · The feature-absent, disabled and enabled cases passed. Removing one copy affected one disc only. | Extend [ArrCatalogDomain](../../crates/monarr-core/src/traits.rs) and [active_domains](../../crates/monarr-arr/src/domains/mod.rs) with typed occurrences and a gated music worker. Share [coverage](../../crates/monarr-db/src/catalog_coverage.rs), P02 jobs and the existing importer with P11–13. | Run with the feature absent, disabled and enabled. Only the enabled configuration schedules work. One recording on two discs retains two distinct obligations. Losing one file reopens only its position. |
| P10-C | **[Scoped pass](evidence/execution-2026-12-12.md#publication-and-reader-recovery)** · Two shadow imports preserved namesakes, compilation artists, both editions, repeated recordings and the missing set. No downloads were created. | Build provider-qualified artist, release, medium and track mappings. In parallel with adapter work, shadow-import a sanitized Lidarr library and retain ambiguous redirects for review. | Import namesakes, a compilation and standard and deluxe editions twice. IDs, monitored targets and the missing set remain stable. Shadow mode issues zero grabs. |
| P10-D | **[Scoped pass](evidence/execution-2026-12-12.md#standalone-upgrades-and-dvr-arbitration)** · Two-disc FLAC recovery retained per-track scores, unrelated occurrences and original seed bytes. A wrong edition failed verification. | Route an approved album through P03 scoring. Compare R02 probe results with tags, duration and decoded audio. Use P09 private copies for retagging. | Interrupt a multi-disc lossless upgrade. Recover one mapping per intended occurrence, preserve the lossy seed digest and reject a wrong-edition track even when its filename matches. |
| P10-E | **[Scoped pass](evidence/execution-2026-12-12.md#independent-clients-on-13-december)** · A separate client read both editions, retried the opted-in known-artist rescan after discarding the reply and found one command after restart. | Verify Lidarr reads and commands through P08 consumers. Exercise Soularr and slskd independently when selected. | A client sees the correct edition, order, paths and missing count. A lost remote acknowledgement causes zero duplicate submissions. |

Stop music claims on any unexplained mapping. Preserve original files and tags, export reconciled changes and fence the new worker before returning write access.

## Starting evidence

The [music module](../../crates/monarr-arr/src/domains/music.rs) provides a gated scan, an artist inspector and per-occurrence coverage for monitored releases. The [native registry](../../crates/monarr-arr/src/domains/mod.rs) includes it when built with `media-music`. Set `modules.music_catalog` explicitly to activate it. The [current comparison](evidence/status-2026-12-13.md#api-and-workflow-inventory) finds 20 method and path candidates among 226 pinned Lidarr operations. Client behavior requires an independent replay.

Build on the [explicit occurrence import](../../crates/monarr-media/src/catalog_coverage.rs) and [coverage query](../../crates/monarr-db/src/catalog_coverage.rs). The same-title fixture distinguished track IDs and detected missing files. The [fixed-block FLAC reader](../../crates/monarr-probe/src/flac.rs) matched 15 projected fields on 18 generated samples. [MusicBrainz tag checks](evidence/execution-2026-12-12.md#archive-and-library-controls) distinguish a recording, a release and the track position. The middle frames and decoded checksum still require independent verification. Require decoded audio, provider identity and disc order before marking a release complete. Reuse [media inspection](../../crates/monarr-probe/src/lib.rs) for supported fields and record gaps there. P11–13 should reuse the occurrence contract once the same recording can belong to multiple releases without merging their monitored targets.

Use the [Opus](../../crates/monarr-probe/src/opus.rs), [MP3](../../crates/monarr-probe/src/mp3.rs) and [AAC](../../crates/monarr-probe/src/mp4/m4a.rs) readers within their tested bounds. Phase 4 covered selected Opus metadata. Later cases extend standard Opus layouts, indexed MP3 and one clear AAC-LC track across multiple chunks. Verify fallback on unsupported layouts, artwork and fragmentation. Matching headers still leave content integrity, edition selection, provider reconciliation and Lidarr behavior to P10.

## 10.1 · Establish a reusable domain extension

1. Preserve the [feature switch](../../bin/monarr/Cargo.toml), [disabled default](../../crates/monarr-core/src/config.rs) and [single worker registration](../../bin/monarr/src/runtime/bootstrap.rs). Test inspection, paging and cancellation with the other media modules disabled. Keep automatic acquisition off until the requested release and its files are verified.
2. Extend the domain interface with typed target sets, variant-aware release evaluation, file evidence and coverage proposal. The current scalar upgrade comparison and one-node path planner cannot express a multi-disc release. Keep TV and movie implementations working through adapters. Let P02 own dispatch, retries and file effects. Reuse this extension in P11–P13.
3. Persist provider-qualified node IDs, aliases, revisions and redirects. The current `external_ids` table targets items. Add a node-level relation with a scoped unique key, and a separate relation for shared identities such as recordings credited to several releases. Index parent and lookup keys. Migrate on copies and preserve all legacy IDs.

## 10.2 · Resolve artists and editions

Follow the [MusicBrainz entity model](https://musicbrainz.org/doc/MusicBrainz_Database/Schema). Use artist items, album nodes keyed by release group, edition nodes keyed by release and track occurrences scoped by medium and position. Keep the recording ID as a reference that can recur. Represent disc title, track label, credited artists, join phrases, compilation and bonus status explicitly. Preserve prior edition selections during refresh and hold ambiguous redirects.

Fetch through a configured provider, cache by provider and revision, coalesce identical requests and respect [MusicBrainz rate guidance](https://musicbrainz.org/doc/MusicBrainz_API/Rate_Limiting). For public MusicBrainz start with one shared request per second per egress address, an identified client and backoff on overload. Preload fixtures offline. A partial refresh cannot unmonitor or erase missing releases.

## 10.3 · Close the discovery and import loop

The [scheduled acquisition trial](evidence/execution-2026-12-12.md#scheduled-music-and-provider-quotas) imported one matching track with the built-in search and qBittorrent adapter. To preview a limited selection, use `media.music_automation_enabled`, leave `media.music_automation_dry_run` on and populate `media.music_canary_item_ids` with catalog IDs. An empty list selects nothing. The minimum search interval is 60 seconds.

- Implement artist search, metadata profiles, release-type and status filters, monitored albums, future releases, exclusions, import lists and backlog. Compare [Lidarr settings](https://github.com/Servarr/Wiki/blob/master/lidarr/settings.md) for release filtering, track naming and tag modes. Keep metadata eligibility separate from audio quality cutoff.
- Search by supported provider IDs first, then aliases, title, year and edition. Rank only eligible results through P03. Compare actual codec, lossless status, bit depth, sample rate and per-track completeness separately from format preferences. A partial improvement must preserve the remainder of the release.
- Reconcile embedded IDs, disc/track tags, durations, names and fingerprints where available. Offer a manual mapping preview for collisions, mixed editions, cue sheets and multi-artist releases. Preserve cues, logs, artwork and lyrics. Plan a complete disc layout before committing. Never modify seed bytes when writing tags or embedded covers. Use P09 private copies and compare decoded audio or retained stream identity.
- Expose wanted, calendar, manual import, retag and rename, missing tracks, failed grabs, requests, provenance and history through shared operations. Implement the [pinned Lidarr API](https://github.com/Lidarr/Lidarr/blob/3331d8a80ddecc714e25d430763122e999583b82/src/Lidarr.Api.V1/openapi.json) by tested resource families. Cover artist, release, album, track file and command consumers first. Track every remaining operation in P00.
- Test [Soularr](https://github.com/mrusse/soularr) and [slskd](https://github.com/slskd/slskd) as optional acquisition handoffs using the same job identity. Retain the remote engine while selected. Map playlist and recommendation sources to explicit approval policy.

## 10.4 · Migration, verification and rollback

Shadow-import a sanitized Lidarr export containing two namesakes, a compilation, a standard and a deluxe album, one track present on both discs, a missing track, an unmonitored EP and a lossy seed. Repeat the import. Require stable IDs, no duplicate tracks, the exact missing set and no new searches in shadow mode.

Simulate a provider redirect, rate limit, malformed tag and restart halfway through a lossless upgrade. After recovery require one mapping per intended occurrence, correct metadata and unchanged seed digest. Compare client-visible album completion and paths to the reference. Test build inclusion and exclusion, the domain evaluator, migration and import paths locally. Record the coverage diff and unresolved manual mappings.

Stop new music claims on regression. Preserve original tags and source paths in the operation journal, undo only verified owned changes and export newly acquired track mappings. Re-enable the former manager only after reconciling those files and transferring write ownership.
