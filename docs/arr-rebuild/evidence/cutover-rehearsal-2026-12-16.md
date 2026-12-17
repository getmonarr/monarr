# Monarr cutover decision and operating plan

16 December 2026 · [Phase 18](../18-cutover.md) · [Release readiness](../17-release-readiness.md)

**Follow-up.** See the [live installation decision](acquisition-cutover-2026-12-16.md#live-handoff-complete-for-this-installation) for the completed Monarr handoff and retained duties. The [catalog deployment](catalog-cutover-2026-12-16.md) describes the initial safeguards. The measurements below describe the earlier rehearsal.

**Rehearsal decision.** Retain the existing writers. The first isolated rehearsal passed. The proposed movie download location was shared by 126 transfers, including one with disputed ownership. No independent observer had established that the previous writers were stopped. No production switch, transfer adoption or retirement took place during that rehearsal.

## Start with ownership

The goal is uninterrupted playback and exactly one accountable owner for every change. During the switch, a short interval with no writer is acceptable when all work has been saved. Two writers can both act on the same release, remove a seed, or send the same notification.

The running Monarr already automates movies and TV and imports completed downloads. Its name includes “shadow” but its effective settings permit writes. Plex serves viewers. qBittorrent owns downloads and seeding. Keep both running. The transition session is idle. No separate, running Sonarr or Radarr container appeared in this host's inventory. Scheduled tasks, remote callers and other processes with writable mounts still need independent checks.

First identify the change being proposed. For a Monarr binary upgrade with the same owner, use one stopped process, a reviewed build, compatible data and a restart with the existing assignments. For a change in who can acquire, import or delete, use the ownership procedure below. If the current owner already performs a duty, keep it there and avoid enabling a second copy.

## Evidence and limits

| Question | Measured result | Decision |
|---|---|---|
| Which bytes can be trusted? | 14,368 distinct physical videos cover 14,497 of 18,563 catalog paths. The three original verification and staging audits passed. | Keep 4,066 paths outside the verified set. A missing comparison does not establish damage. Keep link diagnostics separate. |
| Can the proposed movie be identified? | One unique movie owner, one active file, one external match, one hardlink, three dry-run jobs. Its 1,791,619,758 bytes matched the independent ledger again. | Candidate for an isolated trial. Its verified revision was absent from the fresh database copy. Recheck the same bytes and identity under the current owner before recording it. |
| Can the catalog be recovered? | A new supported backup at 07:09:39 Bogotá time restored into disposable storage. Digest, SQLite integrity and foreign keys passed in 4.65 seconds. Repeating restoration after fault injection took 6.06 seconds. | Database recovery demonstrated. Full recovery of the installation, vault, current files and external effects remains open. |
| Does Plex have the right file? | An exact mapping and two 64 KiB HTTP range reads at opposite ends matched the movie. | Reads passed. A real client play, seek and resume during a change remains to be tested. |
| Are the download and library locations isolated? | Of 1,649 qBittorrent transfers, zero overlapped the movie folder. The empty trial category shared its save path with normal movies. 126 transfers overlapped that path. | Reject this route. Keep existing downloads and their locations unchanged. |
| Can outstanding work be explained? | The new copy contained 17,961 blocked subtitle jobs, 57 held transfer bindings and 341 held file selections. Live readback at 07:14 showed 18,359 held and 157 active. 53 held hashes appeared in the client and four were unseen. | Keep all 398 transfer records protected. A matching hash alone cannot establish ownership. Reconcile unseen records and any overlapping obligations before admission. Keep subtitle policy and retry times intact. |
| Can anything else write? | Monarr, Plex, qBittorrent and the feed downloader have writable mounts over the same media tree. TV and movie automation have no item limit. Guardian cleanup is unlocked, cross-seed is live, and the transition has no writer fence. | Mount access shows capability. Verify each actual writer, account, queue and timer independently. |
| Can the deployed release return work to its predecessor? | On isolated Linux fixtures, one accepted transfer produced two files, zero duplicate adds and zero losses. The first restored file was verified in 2.23 seconds. Return boot verification took 6.11 seconds. | Controlled return passed for the fixture. Preserve the current four-language subtitle intake separately if reverting to an older worker. |

The deployed Linux binary also passed authenticated targeted rescans, replay after restart and changed-inode rejection. The scheduled movie rehearsal used two disposable qBittorrent 5.0.4 clients. It held an unreleased film, previewed without adding, then acquired the missing quality on the intended client only. Both editions survived. The trial recovered an interrupted pack, preserved seeds, held uncertain notification delivery and reopened the isolated libraries. The live client reports 5.2.3. Repeat the client-specific trial on the intended version before assigning it new duties.

Seven independent changes to disposable inputs were refused. They covered the trusted digest, file identity, a competing root, live processing, a conflicting transfer selection, a superseded file and uncertain Plex matching. The original backup and all media stayed read-only during the tests.

## Procedure for the first change

1. **Freeze the proposal.** Choose one movie owner. Record the current and proposed service identities, exact build and configuration digests, credential versions, library and download roots, category, caller list and each timer. Capture accepted jobs, attempts, selected file indexes, hashes, seeding rules and pending deliveries. Give this proposal a new generation. A changed input cancels admission.
2. **Separate the paths.** Create a new, empty download directory and category for the trial under an approved download root. Do not redirect the existing shared category. Verify the actual client path after mapping, including temporary directories, symlinks, parent paths, hardlinks and aliases. Restrict the trial process to one dedicated root and category. Keep cleanup locked in preview. Prevent cross-seeding, automatic imports, feeds and other callers from writing to this scope. Leave all other owners running.
3. **Prove scope before switching.** The transition API applies to whole domains. Never pass an individual movie to a domain-wide apply. Use an independently isolated installation or implement equivalent end-to-end scope enforcement first. Refresh the backup, restore it privately, verify the vault and return binary and take a recoverable filesystem checkpoint. Confirm the chosen revision through the normal verified-file path. Reconcile the candidate's queue, including unrelated holds that could touch either folder. Rehearse a full scheduled cycle with outbound writes suppressed and compare the exact decisions.
4. **Pause only the outgoing writer.** After approval for that installation, drain or explicitly account for accepted jobs. Record the last accepted work at the client. Stop the old scheduler and retry paths, prevent automatic restart and independently verify zero writers for this scope. A missing or stale observation blocks the change. Bind the observer proof to the preview digest and generation. Keep observing after startup.
5. **Start one successor.** Require one accepted acquisition, one expected import per output, unchanged seeds, one downstream update and successful Plex play, seek and resume. Verify a delayed retry, interrupted reply and restart without duplicate effects. Check the same balances after one full cycle of every relevant timer. Do not wait for a daily quota to expire to prove retry logic in a disposable test. Expand one independent scope at a time. Keep cleanup last.
6. **Stop on the first unexplained difference.** Block further claims and stop the successor. Preserve all files and capture the queue, accepted work and delivery records since the checkpoint. Reconcile every uncertain remote action before retrying. Restore only the affected configuration and routes from the explicit pre-change snapshot. Check that the prior owner can see the merged state before restoring its write access. Verify one full cycle. If either writer or any accepted work is uncertain, keep both fenced for the affected scope.

Zero lost work, unauthorized deletes, duplicate accepts and duplicate deliveries are the success conditions. Measure interruption from the outgoing writer's last verified action to a working return. Agree the maximum interruption and observation period for the live change before scheduling it. The short fixture timings above are measurements only.

## Repeatable local checks

Run [the candidate verifier](../../../scripts/verify_cutover_candidate.py) in an offline, read-only Python 3.12 container. Supply the completed ledger at `/ledger`, the reviewed record at `/candidate`, the manual backup directory at `/detached`, the library at `/live`, and private disposable storage at `/tmp`. Pin the candidate and ledger digests and snapshot identity before launch. Supply `--backup-sha256` and `--category` explicitly. It opens only the restored copy and rehashes one movie. Its output never grants live authority. Keep the private identifiers and manifests outside version control.

Use [the rescan driver](../../../scripts/verify_video_rescan.py), [the scheduled movie fixture](../../../scripts/verify_first_library.py) with `--movie-scheduled --wanted-backlog`, and [the return driver](../../../scripts/verify_restored_transfer.py) on synthetic data. For the return trial use the intended Linux binaries and the following flags.

```sh
python3 -B verify_restored_transfer.py --binary /current --return-binary /prior \
  --shadow --restore-fault --lost-notification --preserve-duties --changed-source --cold-return
```

The local changes tighten transition checks. Release and verify them on the target before relying on them. Never promote a rehearsal database or start a saved container whose mounts still point at production.
