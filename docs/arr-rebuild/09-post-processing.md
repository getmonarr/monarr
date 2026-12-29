# Phase 09 · Process downloads without losing the source

[Phase index](README.md#delivery-sequence) · [Remaining work](#remaining-work) · [Recorded checks](#recorded-checks) · [December evidence](evidence/p09-candidate-2026-12-13.md)

**Can a stopped worker resume from verified input without overwriting a later edit or changing a protected seed?**

Depends on [P07](07-tv-and-movies.md) and the [P01 safety rules](01-safety.md) · Storage, media and worker maintainers

Every operation identifies the exact bytes it can read, the outputs it owns and the proof required to publish them. An archive may be the only copy a client can seed. An extracted payload may be the only copy a library can play. Treat those lifetimes separately.

Rust now extracts supported timed text and speech audio. [Queued CPU recipes](../NATIVE_MEDIA.md#queued-conversion) can select streams, copy packets, encode supported video and verify the full output in Rust. The safety checks and reverse publication receipt apply to either engine. See [subtitle and speech configuration](../NATIVE_MEDIA.md#subtitles-and-speech) for opt-in helpers and model formats.

The [caption workflow check](../SPEECH_BENCHMARK.md#check-the-caption-workflow) queues a real local transcription, reads back the installed subtitle track and checks that the original video is unchanged. The CPU and Apple Silicon Metal workers share the same recognition and publication rules.

See [current runtime requirements](../RUST_CONSOLIDATION.md#software-needed-by-feature) before reproducing an older comparison with external tools.

## Execution sequence

[Delivery plan](DELIVERY.md) · [Worker risks](CONSOLIDATION_AUDIT.md#before-expanding-catalogs-and-automation)

Two workers acting on the same input can erase a seed or replace an operator's edit. Start from the verified P07 plain-file owner. Enable integration once P01 protects originals, P02 can recover the claim and P07 can publish verified output. Keep library installation in the media manager.

**Next check.** After direct discovery, trace one job from the real scheduler to a verified output and its receipt. Close the archive, subtitle and conversion paths independently.

## Remaining work

1. **P09-A · Establish one owner.** Map [bootstrap handlers](../../bin/monarr/src/runtime/bootstrap.rs), the [worker](../../crates/monarr-postprocess/src/worker.rs), explicit media processing and native NNTP stages. Record who queues, claims, cancels, publishes and recovers each step. Where a manual operation lacks scheduled execution, route it through the existing claim and revision checks. A completed NNTP manifest must not trigger a second extraction.
2. **P09-B · Replace Unpackerr.** Exercise [archived torrents](../../scripts/verify_torrent_archive.py) and [watch folders](../../scripts/verify_archive_watch.py) separately. Use a split set beside an unrelated release, nested and encrypted inputs, insufficient space and a killed worker. Reopen after extraction and publication. P07 must retain E02, both film tiers, exact output counts and seeding bytes.
3. **P09-C · Replace Bazarr.** Prove native missing-language discovery, provider ranking, forced and hearing-impaired choices, upgrades and [timing](../../scripts/verify_subtitle_sync.py) with no external manager. Compare cue identity, text and decoded positions through offsets, drift, silence and cuts. Race a manual edit and revoke a grant mid-write. Preserve the edit and hold an ambiguous alignment.
4. **P09-D · Replace conversion and integrity jobs.** Translate supported Tdarr, Unmanic and FileFlows recipes into versioned local steps. Exercise valid conversion, truncated output, a missing drive and [confirmed corruption](../../scripts/verify_integrity_search.py). Independently decode, invalidate obsolete probe results and allow one bounded replacement only for proven damage.
5. **P09-E · Recover under load.** Exercise cancellation, timeout, abrupt child exit and daemon death while an HLS reader and repair are active. Compare child count, permits, scratch and receipts with baseline. Restart twice and resume only unfinished work.

**Exit.** Each supported step has one scheduler, one verified publication, reproducible failure reporting and reversible output. Record any retained helper, format or codec against R01–R03 or R06. Keep unqualified recipes disabled.

### Recorded checks

| Task | Recorded evidence · 12–13 Dec 2026 | Action | Exit proof |
|---|---|---|---|
| P09-A | **[Scoped pass](evidence/execution-2026-12-12.md#publication-under-competing-claims)** · Two workers raced across a same-name replacement. Only the current claim published. Withdrawal of automatic permission fenced both staging and installation. | Extend [PostProcessJobHandler](../../crates/monarr-postprocess/src/worker.rs) and [bootstrap registration](../../bin/monarr/src/runtime/bootstrap.rs) with stage dependencies, input revision, policy, claim and output evidence. Reuse R01 admission and cancellation. | Race two workers, replace the input and reopen the database. Only the current claim can install a result. Disabled handlers launch zero children. |
| P09-B | **[Scoped pass](evidence/execution-2026-12-12.md#client-packs-and-served-video)** · Split archive replay, failed worker exit, independent watch folders and the interrupted qBittorrent pack passed. | Assign native unpacking to P05 under R04 while retiring external Usenet clients under P06. Use the R03 [archive worker](../../crates/monarr-archive/src/lib.rs) for selected torrent members and independently identified watch folders. | A split archive beside an unrelated release imports once after restart. A failed worker exit after valid frames publishes nothing. Previously processed manifests cause zero extractions. Repeat the P07 torrent trials. |
| P09-C | **[Scoped pass](evidence/execution-2026-12-12.md#reader-and-processing-checks)** · Interrupted replacement restored only a trusted version. Manual edits survived, ambiguous audio kept the original and replay scheduled no duplicate. | In parallel, bind [subtitle upgrades](../../crates/monarr-postprocess/src/subtitle_module.rs) to the installed revision and R06 timing evidence. Save the previous sidecar before synchronization. | Race a manual edit against publication and interrupt replacement. Restore the owned version or preserve the later edit. Ambiguous alignment leaves the original playable. A second sweep schedules zero duplicates. |
| P09-D | **[Scoped pass](evidence/execution-2026-12-12.md#reader-import-and-corruption-searches)** · Real decoding rejected a truncated conversion. Confirmed damage produced one search after repeated scans and restart. Missing mounts and disabled policy produced none. | Schedule [conversion](../../crates/monarr-arr/src/postops/tdarr.rs) and [integrity checks](../../crates/monarr-arr/src/postops/checkrr.rs) through those handlers. Combine R02 inspection with independent decode before publication. Recheck dependent subtitles. | A truncated output fails despite valid headers. The source and seed hashes match their originals. Confirmed corruption allows one P07 replacement search. An absent mount allows none. |
| P09-E | **[Scoped pass](evidence/execution-2026-12-12.md#subtitle-claims-and-restart)** · Shared HLS, conversion and repair returned their permits. A cancelled sidecar install left one verified result after retry, reopen and replay. | Replay concurrent playback, repair and conversion under the same R01 limits. Interrupt between validation and receipt. | One verified output survives restart. Children and permits drain. Every source and scratch file has an identified owner before cleanup. |

Hold unsupported tools, uncertain ownership and partial outputs. Stop new claims, preserve scratch and use P01 restore only against the recorded revision.

## Starting evidence

The [Usenet rehearsal](../USENET_AND_RUNTIME_PLAN.md#evidence-and-limits) covers native parity repair, selected archive formats and external queue fixtures. Native processing has its own [checkpoint and extraction code](../../crates/monarr-usenet/src/processing.rs). The general [worker](../../crates/monarr-postprocess/src/worker.rs) has leases, retries and module gates. [Bootstrap](../../bin/monarr/src/runtime/bootstrap.rs) registers subtitle, Plex collection and feed handlers. [Transcoding](../../crates/monarr-arr/src/postops/tdarr.rs) waits for cancellation in its module loop, with real execution available [on request](../../bin/monarr/src/runtime/control_ecosystem.rs). [Integrity checks](../../crates/monarr-arr/src/postops/checkrr.rs) record a recommendation. These are separate starting points.

Reuse [monarr-probe](../../crates/monarr-probe/src/lib.rs) and [monarr-archive](../../crates/monarr-archive/src/lib.rs) through their existing isolation and resource controls. Consolidation workstreams 2, 3 and 6 own inspection, archive formats and synchronization. Require a complete stream inventory and independent replacement checks before retiring files. Invalidate cached metadata when the active file revision or probe version changes. Matching fields from fixed-block FLAC, MP4 or Matroska headers cannot authorize a transcode replacement. Keep independent decode validation for the selected output and preserve hardlinked seeds.

[Phase 4](../RUST_CONSOLIDATION.md#phase-4-verification-record) established one framed extraction stream and a bounded [Ogg Opus projection](../../crates/monarr-probe/src/opus.rs). Require the end marker, EOF, successful worker exit and verified files before import. A valid payload followed by a failed worker exit must remain unpublished. Exercise this through each new source route without adding a second decoder.

## 09.1 · Put each stage under one owner

Extend the worker with the [P02 effect](02-durable-jobs.md) reference, policy revision, input manifest digest, target file or slot, worker capability, lease revision and output manifest. Name dependencies explicitly. Extraction precedes import. Probing the installed file precedes subtitle matching and encoding. Regenerate probe results after changing the file. Revalidate dependent sidecars against the new timing. A failed optional subtitle must leave the verified video playable.

P05 owns native extraction. Observe its checkpoint and verified output in P02. P09 may request extraction for a torrent or watch folder using the same confined helper. A processed manifest must never schedule a second extraction. External Usenet clients are retired under [P06](06-remote-usenet.md), leaving native Usenet extraction under P05 and torrent or watch-folder extraction under P09. Report held, unsupported and retryable states per stage in the queue, API and MCP. Apply disk reservations, CPU and hardware limits, playback deferral, cancellation and offline recovery to each worker. Register handlers in lean builds where their features are selected.

## 09.2 · Qualify archives by source and format

[Unpackerr](https://github.com/Unpackerr/unpackerr) covers monitored transfers, watch folders, multipart and nested archives, encrypted sets and post-import cleanup. Start with a torrent containing a split archive and a sibling release. Select members only from the completed client inventory for that instance. Give a watch folder its own intake ID and require a stable inventory across scans. Never infer an automatic catalog binding from its directory name.

Reuse [confined processing](../../crates/monarr-usenet/src/confined.rs) in an isolated workspace per attempt. Give helpers read-only inputs and scratch space with cumulative limits on files, expansion, depth, bytes and elapsed time. Reject traversal, links, aliases, devices and incomplete volumes. Qualify ZIP, multipart 7z, stored RAR4, compressed RAR5, tar variants, nested archives and disc images separately. For encrypted sets require an explicit vault reference and a helper supporting private input. Hold unsupported formats with the missing capability visible. Hand cue-sheet splitting to P10.

Reuse the [qualified TAR subset](05-native-usenet.md) for long names. Verify confinement again under torrent and watch-folder ownership with a sibling release present. A successful reader comparison gives no evidence about safe retirement of an imported archive.

Publish verified media and allowed sidecars without overwrite. Require an import receipt for every required output before reclaiming owned scratch. Retain source archives, protected links, failed sets and uncertain ownership. Test a lost receipt, restart after extraction, a replacement volume, missing helper, hostile paths and exhausted disk. Require unchanged source hashes and exactly one import per selected slot.

## 09.3 · Complete the subtitle lifecycle

[Bazarr](https://github.com/morpheus65535/bazarr) supports per-title language preferences, upgrades and multiple providers. Preserve bounded upgrade-only work and live gating in the [subtitle scheduler](../../crates/monarr-postprocess/src/subtitle_module.rs). Schedule bounded upgrade effects by file revision, language, forced and hearing-impaired flags. Preserve manual locks and blacklist history. Respect embedded tracks, audio exclusions, provider quotas, score thresholds and upgrade windows. Execute Monarr's four registered providers directly without Bazarr runtime dependency or credential reuse, and treat any upstream provider comparison as optional.

[Phase 4 audio tests](../RUST_CONSOLIDATION.md#phase-4-verification-record) covered all six conversion directions between 24000/1001, 24 and 25 fps. The [shared timing model](../../crates/monarr-postprocess/src/sync_timeline.rs) now also handles steady drift up to 5% given strong evidence. [Stream selection](../../crates/monarr-postprocess/src/postprocess.rs) considers language and an explicit audio override. Keep UTF-8 and BOM-marked UTF-16 text, positioning and line endings intact.

[Earlier reference comparisons](../RUST_CONSOLIDATION.md#subtitle-timing-and-helper-safety) measured differences on synthetic audio. [The current timing engine](../NATIVE_SUBTITLE_SYNC.md) uses Rust for both audio and reference tracks. Compare real dialogue, changing drift, multiple tracks and ambiguous matches. Preserve the user's version if a manual edit races publication. Replay provider cooldowns and require an unchanged second sweep.

## 09.4 · Automate conversion and repair

Model [Tdarr](https://github.com/HaveAGitGat/Tdarr) worker pools and [Unmanic](https://github.com/Unmanic/unmanic) library presets as versioned, bounded operations. Add scheduled scans and file-change triggers, ordered conditions, remux, stream selection, CPU and GPU encoding, health checks and worker drain. Translate supported [flow steps](https://docs.tdarr.io/docs/plugins/flow-plugins/basics/) explicitly. Hold unknown plugins. Remote workers need authenticated leases and mapped scratch roots. Only the coordinator may install output.

Probe stream inventory, language, duration, decode success and expected codec. Preserve shared sources and required editions. For [Checkrr](https://github.com/aetaric/checkrr) replacement, distinguish unreadable mounts from reproducible corruption. Confirm a second probe, record the affected coverage and use P07's bounded replacement search. Keep the original recoverable until verified replacement.

## Local exit and rollback

Run selected existing tests from the shared cache as each slice lands.

```sh
cargo test --locked -p monarr-postprocess --features subtitles subtitle_handler
cargo test --locked -p monarr-usenet real_stored_rar -- --ignored
cargo test --locked -p monarr-arr --test ecosystem_tests real_ffmpeg_tdarr -- --ignored
```

Record actual helper versions, fixture hashes, worker exits, per-file receipts and preserved seed identities. Missing helpers leave their combinations unverified. Stop new claims on failure, cancel workers, preserve uncertain scratch and restore verified previous files through P01. Keep distributed execution and destructive cleanup disabled until separately qualified.
