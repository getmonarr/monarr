# Phase 01 · Protect libraries and stop false success

[Phase index](README.md#delivery-sequence) · [Remaining work](#remaining-work) · [Recorded checks](#recorded-checks) · [December evidence](evidence/delivery-2026-12-12.md#library-safety-and-publication)

**After a partial removal, which files still exist and which protected copies must remain untouched?**

Depends on the affected [P00](00-scope-and-evidence.md) cases · Storage, media, requests and transition maintainers

An attempted operation grants no permission to destroy data. A completed operation needs independent evidence of its effect. Protect current installations before widening automation. The [first execution record](EXECUTION.md) contains local results for all five original regressions. The failures described below are historical reproductions. Preserve those cases when changing shared services. The isolated publication and competing scan cases passed. Cross-filesystem recovery remains open.

## Execution sequence

[Delivery plan](DELIVERY.md) · R01 admission, R02 inspection and R11 handback. A pathname can outlive its owner. Authorize a change against the current file and every target it still satisfies. Use P00-A for isolated cases and P00-C for comparison with the selected predecessor.

**Next check.** Preserve the four local passes. Reopen a check when publication, cleanup, path translation, permissions or storage changes.

## Remaining work

1. **P01-A and P01-D · Before a new write.** Trace UI, REST, MCP, CLI and scheduled entry points to the shared permission check. Compare enabled, locked, stale approval and unavailable-module responses. Require zero effects when denied. Inspect the actual client request or output behind any success.
2. **P01-B · On a changed mount.** Rehearse reversible staging with a protected seed, hardlink, sidecar, open reader, missing destination, full volume and concurrent rename. Stop after each move and before the receipt. Restore the exact bytes without clobbering another file. Compare device and inode where supported.
3. **P01-C · At downstream publication.** Change an input under the same name, force a fresh verification and race an overlapping replacement. Verify the active file, episode or edition links, reader access and historical record after restart. Reuse the [authority inventory](evidence/write-authority.md) and add a row for a new writer.

**Exit.** Every destructive or publishing path has a current owner and a reversible result. Missing proof leaves that operation in preview. P17-C measures the same controls on the proposed filesystem.

### Recorded checks

| Task | Recorded evidence · 12–13 Dec 2026 | Action | Exit proof |
|---|---|---|---|
| P01-A | **[Scoped pass](evidence/delivery-2026-12-12.md#library-safety-and-publication)** · Previews left protected seeds intact. A replaced file stopped a forced batch before any unlink. | Trace every path that can retire a file, detach a job, replace a sidecar or mark work complete. Start with [retention](../../crates/monarr-arr/src/ops/maintainerr.rs), [feed pruning](14-feeds.md#execution-sequence), [removal](../../crates/monarr-clients/src/safe_remove.rs), manual actions and transition recommendations. Map each to its final check, owner and reversible action. | Run previews against a protected seed, a missing mount and a revoked rule. File digests, links, active rows and remote counters stay unchanged. Record any unchecked path as blocked for automation. |
| P01-B | **[Scoped pass](evidence/delivery-2026-12-12.md#library-safety-and-publication)** · Revocation, rewritten bytes, root loss and watch activity blocked moves. Interrupted staging and restore retained identities. | Reuse existing staging tests. Pause after eligibility and before the first move. Swap the file, revoke the rule, lose a root or start playback. Interrupt between two moves and during restore, then reopen SQLite. | No unowned file moves. Completed moves retain exact receipts. Restore never overwrites a new occupant. A later authorized retry returns the exact bytes and links. If external playback cannot be fenced, keep that route in preview. |
| P01-C | **[Scoped pass](evidence/delivery-2026-12-12.md#library-safety-and-publication)** · A competing scan saw no pending output. Both movie arrival orders and an E01 upgrade preserved other files. | Apply the same identity checks at publication and reader admission. Exercise a two-episode source, an E01 upgrade, HD and UHD in both orders, a late downgrade and concurrent rescan. Map sidecars by explicit ownership. | Read both episodes and editions after restart. E02 remains covered, seed links survive and the scanner never credits an uncommitted file. On ambiguity keep both revisions held for review. |
| P01-D | **[Scoped pass](evidence/delivery-2026-12-12.md#library-safety-and-publication)** · Approval scope, command classification and unsupported cutover refusals survived the local checks. Full restore remains under P17-C. | Challenge effect reporting independently. Replay pending, declined and approved requests. Exercise unsupported commands, missing backup output, a stale cutover plan and an authenticated empty inventory. | No false fulfillment, invented artifact or shutdown advice. Only the eligible approved target advances. Check the unchanged configuration and per-instance actions, including after reopening. |

B, C and D can overlap after A. On any wrong-file change stop the affected writer, preserve the receipt and both inventories, then follow the [restore procedure](evidence/ownership-and-recovery.md#restore-a-recycled-item) before repeating that case.

## Current implementation boundary

The [latest safety trials](evidence/delivery-2026-12-12.md#library-safety-and-publication) passed the isolated P01-A through P01-D checks. The [write authority map](evidence/write-authority.md) identifies the remaining restrictions. Manual catalog deletion has no automatic rollback. Folder cleanup tries only empty directories derived from the catalog item and its removed files. It leaves unrelated sidecars in place.

The [feed retention checks](14-feeds.md#starting-evidence) separately demonstrated recoverable staging and collision holds. Keep timer actions in preview. Confirm companion file ownership, all pages of explicit actions and independent recovery for every remaining deletion path.

The [worker admission check](evidence/ownership-and-recovery.md#revocation-and-renewal-timing) catches rule revocation between scheduling and starting a move. The original must survive and the held receipt must remain blocked after reopening SQLite.

[Recovery during discovery](evidence/ownership-and-recovery.md#discovery-during-an-interrupted-publication) keeps a pending video out of the catalog until its importer finishes. A second check in the database covers scans that were already reading the file. The last publication check compares each source directory as well as the file identity.

[Discovery](../../crates/monarr-db/src/catalog.rs) reserves the original row on a size, device or inode conflict at a known path. The existing integer column `media_files.superseded` uses 0 for active, 1 for historical and 2 for a held identity. The transaction drops stale probe data, blocks queued processing and removes unsupported availability. The hold survives restart. Preserve both files and the row for review. Import a verified replacement at a fresh path. Do not clear the hold merely because a scan finds the same name again. Before reverting the reader, suspend any writer that could treat state 2 as ordinary history. [Migration 0042](../../crates/monarr-db/migrations/0042_media_file_revisions.sql) adds SHA-256 evidence for newly published mappings. A Unix metadata token allows unchanged revisions to reuse the digest. Publication, coverage, playback, processing and retirement consult this evidence. A pre-upgrade mapping needs independent verification. A rescan cannot establish that baseline. See the [local witnesses and recovery procedure](evidence/ownership-and-recovery.md).

[Catalog publication](../../crates/monarr-storage/src/lib.rs) reserves a free destination atomically. If a TV or movie naming template collides with a verified active file for the same item, the [importer](../../crates/monarr-media/src/lib.rs) tries a numbered filename for a new release. A transfer retry keeps its original slot. An unowned collision stops publication. Failed database registration must retain a moved file that may be the last copy.

The [TV and movie deletion path](../../crates/monarr-media/src/tv_automation.rs) blocks whole-item removal during an identity hold. Even a forced unlink must match the file identity under an allowed root. Only a successful unlink can trigger sidecar cleanup. DVR and VOD publication require an exact owner and identity receipt before success. A failed registration cannot authorize deletion. A [publication receipt](../../crates/monarr-media/src/sonarr_radarr/publication.rs) now ties each prepared video and subtitle set to a target. On retry, only verified members can be reused. Leave a changed or unowned copy for inspection. See the [focused results](EXECUTION.md#independent-verification).

A [recovery claim](evidence/ownership-and-recovery.md#claim-identity-across-a-hold) now covers pending installation and the catalog write. Revocation after file commit also blocks a stale request for episode credit and notification delivery. A later eligible worker may reconcile an exact staged copy.

## 01.1 · Put retention behind one decision

The [operator restore procedure](evidence/ownership-and-recovery.md#restore-a-recycled-item) covers interrupted staging, completed recycling and interrupted restoration. Only the recorded operation can select the paths. Preview by default. Recover by repeating the same verified operation after resolving the hold. Older receipts without evidence for the prior catalog state require review. Keep the item opted out of automatic retention after restoration.

The original audit reproduced a file move under a preview rule, another after revocation and loss of a single-link file when recycling failed. The [engine](../../crates/monarr-arr/src/ops/maintainerr.rs) now persists the planned destination and verifies content through staging. The [runtime fixture](../../bin/monarr/src/runtime/tests.rs) exercises omitted, true and false dry-run arguments. Candidate evaluation proposes work. Preview the due queue for the current execution verdict.

The [ownership fixture](../../bin/monarr/src/runtime/adapters/retention_owner.rs) passed with two client identities, a copied marker, an ended generation and a successful re-add. The [runtime adapter](../../bin/monarr/src/runtime/adapters.rs) requires a completed observation and a binding in imported or seeding state. It verifies the current torrent attempt, client, remote reference, marker and binding before crediting seeding history. Legacy and competing owners remain held. Usenet requires completion evidence for the observed generation.

With stream deferral enabled, [runtime admission](../../bin/monarr/src/runtime/bootstrap.rs) checks native [open playback responses](../../crates/monarr-mediaserver/src/lib.rs), [HLS startup and sessions](../../crates/monarr-mediaserver/src/hls.rs) and [Plex](../../crates/monarr-plex/src/lib.rs). An enabled Plex connection must report a fresh idle sample from the current reader. Missing, stale, disconnected and degraded observations hold retention. A credential or endpoint change needs a new reader and successful poll. An unconfigured Plex server imposes no hold.

Local checks passed for overlapping byte ranges, an invalid range, a cancelled body, HLS startup and shutdown, stale Plex data, changed credentials and busy-to-idle transitions. An external player can still start between the final observation and the filesystem rename. With Plex enabled, runtime retention now keeps both manual and automatic staging in preview even when stream deferral is off. A configuration change after queueing also applies to work awaiting its move. Exact receipt restoration retains its own checks. Keep other external playback routes in preview pending equivalent protection.

The [interrupted staging and failed commit checks](../../crates/monarr-arr/tests/ecosystem_tests.rs) passed locally. The two-file fixture cancelled execution between moves and reopened SQLite. Preview preserved the partially staged set. An unrelated occupant at the second destination stopped staging without altering either original or the occupant. After the fixture moved the occupant aside, retry finished once and preserved both files' contents and identities. Match the historical paths to the recorded proposal before restoration. Reproduce with `cargo test --locked -p monarr-arr --test ecosystem_tests -- maintainerr_rules_interrupted_multi_file maintainerr_rules_commit_failure`.

1. Resolve execution mode inside the engine on every entry. A preview at any level wins. Automatic execution also requires the current auto-execute setting. An omitted manual mode defaults to preview. Re-read the rule, enabled state, grace deadline, opt-outs, active streams, mutation lock, tracker obligations, fresh link counts and client health immediately before staging. Missing or stale evidence holds the operation. A queued row is only a proposal.
2. Return the same reasons from preview and execution. Keep previews free of file changes, destructive queue transitions and client calls that mutate. Bind any live decision to the exact rule revision and current file identity. Invalidate the decision on changes.
3. Initially permit only recoverable staging. Reserve a unique private destination using operation ID and file ID. Persist the original identity, destination and intent, then stage without overwriting, verify and commit the new state. Record restoration metadata. A blocked directory, cross-device move or unavailable primitive leaves the source in place and an actionable hold. Never fall through to unlink. Permanent purge is a distinct, disabled operation with its own policy.
4. Test existing recycle names, interrupted moves and failed database writes. Recover from the recorded source and destination identities before admitting a retry. If both or neither match, freeze the operation for inspection. Respect [rename limitations](https://man7.org/linux/man-pages/man2/rename.2.html) and [directory durability](https://man7.org/linux/man-pages/man2/fsync.2.html). Verify equivalent behavior on each platform.

## 01.2 · Make replacement a coverage decision

Extend `import_list_sync_and_4k_provision_preserve_existing_1080p_file` in [movie automation](../../crates/monarr-media/src/domain_automation.rs) beyond provisioning through `import_movie_file_canonical`. The audit observed the dual-version flag and both intended paths, then one remaining row and a missing HD original. Guard [TV replacement](../../crates/monarr-media/src/sonarr_radarr.rs) with the same rule.

Treat a stable pathname with changed bytes as a new file revision. [Discovery](../../crates/monarr-db/src/catalog.rs) previously refreshed file statistics while retaining prior mappings. Require [coverage](../../crates/monarr-db/src/catalog_coverage.rs), probe caches and playback to revalidate those mappings before crediting the new revision. Exercise same-size replacement, a missing mount and an unchanged hardlink. A held mapping must not authorize removal of a different file.

The [Usenet manifest check](../../crates/monarr-db/src/usenet.rs) now compares the observed file identity again before recording completion. A substitution with the same length and modification time was rejected in a local fixture. Preserve that check. [P06](06-remote-usenet.md#verified-peer-handoff) covers the longer interval between confirmation and publication. Local revision and playback tests now exercise the general discovery cases. Qualify each target filesystem before cutover.

- Build the set of obligations for each old file, including node IDs, edition, language, quality band and explicit keep flags. Retire it only when all obligations remain satisfied by verified active mappings and policy explicitly allows replacement. Recheck current quality at import. An unknown variant stays separate or held.
- Wire both source and destination roots in [bootstrap](../../bin/monarr/src/runtime/bootstrap.rs) and [the shared importer](../../crates/monarr-media/src/lib.rs). Keep manual imports separately authorized. Revalidate resolved paths, directory handles and final identities after mapping. Hold missing mounts, link escapes, case collisions and source/destination aliasing.
- Install the new file and required sidecars with no overwrite, verify bytes and mappings, then consider recoverable staging of the old set. Preserve linked seeds. A failed move or database error cannot erase the old mapping. Extend [storage](../../crates/monarr-storage/src/lib.rs) for reuse by P02. Until verified, leave both versions intact.

Require two active rows with distinct playable variants after HD plus UHD import in either order. An E01 upgrade must leave E02 available from the shared E01–E02 file. Check a late lower-quality completion, lost source mount and concurrent rescan.

## 01.3 · Preserve approvals and truthful commands

In [RequestsEngine](../../crates/monarr-arr/src/ops/seerr.rs), preserve scoped evaluation when zero eligible rows are checked. Keep submission and replay on the same decision path. Only approved, linked requests with verified variants and complete requested seasons can advance. Assert that a pending-only and a declined-only fixture are unchanged after two import events. A 4K request on an HD movie stays unfulfilled. Include mixed rows to catch set-wide updates.

In `arr_compat_command_execute` and [TV handlers](../../crates/monarr-media/src/tv_automation.rs), separate invalid, unsupported, preview, queued, executed and failed outcomes. The original probes found apparent success without proof of a backup or untargeted rename. The [later comparison](evidence/backup-replay-2026-12-12.md) confirmed database artifacts on both routes. Configuration and command recovery still failed. Require [P07](07-tv-and-movies.md) effect and recovery evidence before relying on these commands.

## 01.4 · Block unsafe migration recommendations

Preserve the negative fixtures for two historical scorecards in [transition](../../crates/monarr-transition/src/parity.rs). Lidarr plus Readarr scored 100 with an empty patch and two shutdown suggestions. SABnzbd plus NZBGet and both torrent clients produced four stop suggestions while retaining external transport. Neither fixture stopped anything. The current cutover code suppresses these instructions. Keep old saved plans subject to fresh eligibility checks.

In [patch generation](../../crates/monarr-transition/src/cutover.rs) and [apply](../../bin/monarr/src/transition.rs), compute eligible instances before generating any settings or instructions. Missing estimates, skipped modules and adapters cannot authorize retirement. Suppress shutdown recommendations until P18 establishes positive evidence. Preserve read-only flags and all unrelated instances. Recheck at apply even for an old saved plan. Exercise a web-only build and an authenticated but empty inventory.

## Exit and rollback

Record before/after file digests, link counts, node sets, request rows, command artifacts and exact config diffs from focused fixture tests. Repeat failure cases after restart. Require zero unexpected file changes and zero shutdown suggestions for every unsupported case. On regression suspend the affected writer, preserve the intent record and both copies, restore only a verified original to an unoccupied path and reconcile the database. Keep the protective defaults through all later phases.
