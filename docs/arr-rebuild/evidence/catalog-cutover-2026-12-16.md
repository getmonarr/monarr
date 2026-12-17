# One movie entered the verified catalog

16 December 2026 · Bogotá time (UTC−5) · [Phase 18](../18-cutover.md) · [Operating plan](cutover-rehearsal-2026-12-16.md)

**Follow-up.** The [first controlled acquisition](acquisition-cutover-2026-12-16.md) subsequently assigned the reserved route to a different movie. This page records the earlier catalog deployment and its recovery points.

**Production decision.** Keep the new release and the verified movie revision. Retain existing ownership of acquisition, import, seeding and playback. Cleanup stays locked in preview. The transition session remained idle. No domain was applied or retired.

The old Monarr process already ran movie and TV automation. Starting a second scheduler for this film would have introduced two potential writers. The authorized change therefore replaced that process and recorded one independently verified movie in the live catalog. No live download, forced upgrade, file move, notification test or tracker action was needed for this record.

## What changed

| Time | Observation |
|---|---|
| 08:06:42 | A supported manual backup restored successfully. The selected movie had one catalog owner, an exact Plex mapping, one single-link file, no associated transfer and three dry-run jobs. Its verified revision was absent. |
| 08:15:57 | After checking idle playback, Live TV and processing, automatic restart was disabled and the old process stopped cleanly. Independent host checks found no other running service with a writable catalog mount and no open Monarr database handle. |
| 08:15:59 | A media filesystem snapshot and a separate cold copy protected the databases, configuration, vault material and mail routing. Database integrity, foreign keys and the saved subtitle profile passed. |
| 08:16:31–08:17:03 | The offline verifier read 1,791,619,758 bytes and matched the independent ledger and file identity. A comparison of all 163 tables found one revision insert and three cached probe fields cleared on the matching details row. The second check again found zero database owners. |
| 08:17:07–08:17:15 | One successor started and passed three consecutive checks. All 18 expected modules ran, the UI responded and anonymous MCP access was rejected. The prior process remains stopped with restart disabled. Roughly 78 seconds elapsed from the stop request to confirmed service health. |
| 08:19:12 | A new manual backup restored in 5.1 seconds. The verified revision, digest, file identity, exact Plex match, three dry-run jobs and all 398 transfer holds were present. |

The deployed release is `4ef2e47ca4af-8167e1afdff8`. It builds on `4ef2e47ca4af-18d928ee5b9b` and includes the transition, MCP and UI safeguards. Six runtime checks and six MCP checks passed. The UI met both hard size limits and exceeded the startup advisory. Configuration comparison allowed only the two Guardian preview flags to change. Existing download roots, category grants, subtitle intake, four languages, matching-audio exclusions and the 2,000-per-day allowance survived.

## How the scope was isolated

The old trial category shared a movie destination with 126 transfers. Seven transfers also named the shared downloads parent. A new empty category and private directory were created outside that tree. The other five category definitions stayed identical. Both clients resolved the same directory identity. The successor sees that route through a read-only mount, outside its approved download roots and category grants. It remains reserved.

Repeated inventories covered 1,649 transfers. No observed save, content, temporary or held alias path intersected either trial folder. The 53 protected hashes present in the client remained seeding. Four absent hashes traced to superseded files with both names still present. Three replacements had proof receipts. One lacked a receipt. All 57 bindings and 341 file selections remain protected. Of the selections, 247 matched an active identity, 92 were superseded and two had conflicting identities. Thirty-five files reported over 1,300 hardlinks each. A hash match or a large link count cannot establish an accepted attempt or a completed tracker obligation.

## Validation and limits

- The [scheduled movie fixture](../../../scripts/verify_first_library.py) passed with `--qbit-5.2.3 --movie-scheduled --wanted-backlog` on the exact client image in an offline sandbox. It checked the JSON receipt and hash, held an unreleased movie, sent a single eligible upgrade to the intended origin, retained both editions and reopened both libraries. Interrupted transfer and return tests with the new and prior binaries preserved duties and reported zero losses or duplicate adds.
- A headless decoder played audio and video through Plex, sought to the midpoint and resumed in a new process with matching overlapping frames. All 48,312,737 sampled bytes from 18 range requests matched the file. No account watch state was written. A household device's saved resume position remains untested.
- A status check timed out under load. The next three rounds of liveness, readiness, status and health checks all passed in under 0.1 seconds each. Both releases logged contention during file verification and a separate IMAP certificate error. The precise timeout cause remains open. Fresh operator sessions and the observer worked. A pre-existing operator transport closed across service changes.
- The live transition endpoint still operates at domain scope. There is no independent acquisition fence for the single movie. TV and movie jobs already have live access, and other applications and the share can write to the media tree. The host checks establish exclusive database ownership during this deployment only. Do not grant the reserved route, expand automatic cleanup or adopt a disputed transfer on this evidence.

## Recheck and return

Keep the private release manifest, the exact original configuration, the stopped writer, the media checkpoint, the staged copy and the separate post-start backup. Protect all of them from routine cleanup. Their digests and restore locations are in the operator record. Never point a verifier at a daemon database.

1. For a detached rehearsal, the [movie helper](../../../crates/monarr-db/examples/verify_cutover_movie.rs) accepts the input, review and ledger SHA-256 digests followed by the snapshot GUID. Use read-only inputs, no network and an empty private output directory. The rehearsal option accepts a single unfinished backup command and writes a distinct rehearsal file. Production staging requires clean stopped input. No rehearsal output is eligible for promotion.
2. Run the [delta auditor](../../../scripts/verify_cutover_delta.py) with read-only detached copies under `/before` and `/after`, the reviewed record under `/candidate`, and the exact pins and category. It checks the schema, integrity, foreign keys, every unrelated row and the precise allowed movie changes. Use the [candidate verifier](../../../scripts/verify_cutover_candidate.py) separately on a fresh manual backup to verify the live file.
3. If an unexpected write, duplicate submission, lost job or persistent health failure appears, stop expanding the scope. Disable automatic restart for the current writer, stop it and independently check for zero writers. Preserve the latest data and reconcile work accepted since the checkpoint. Confirm the old build can open a detached copy with those duties and cleanup protection intact. Start only one reviewed owner and repeat checks. Keep both stopped if the owner or accepted work is uncertain. Never roll the whole shared filesystem back to reverse a single catalog entry.
4. To transfer acquisition, establish a bounded owner for the movie, root, category, retry and import paths. Exclude the existing scheduler and every competing caller from that scope, bind independent evidence to the current preview and verify one legitimate acquisition through import, downstream delivery and a full timer cycle. Until then, leave the new category empty.
