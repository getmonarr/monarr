# First controlled movie acquisition

16 December 2026 · UTC · [Phase 18](../18-cutover.md) · [Previous catalog deployment](catalog-cutover-2026-12-16.md)

## Decision

**Current installation.** The [live handoff](#live-handoff-complete-for-this-installation) replaced the prior Monarr process for existing TV, movie and import work. The following decision describes the original one-film trial.

One movie moved from normal automation to an exclusive, one-use acquisition route. The service accepted one job. Keep its owner configuration, download, marker and seed in place. No transition domain was applied. Other movies and TV retain their normal routes. Automatic cleanup remains locked in preview.

## Admission

The earlier verified movie already met its quality cutoff. None of 28 potential upgrades passed all ownership checks. Two otherwise promising files had pending subtitle work, no published revision and unknown audio languages. An existing published alternative shared a live download inode. We left all profiles and jobs unchanged.

We examined 93 monitored missing films. Nine had potentially usable dedicated locations. We chose one with a released home edition, unique title, matching TMDB and IMDb identities, a configured quality profile and no prior file, request, transfer or background job. The two Plex movie sections contained 436 movies and 439 parts before the change. None matched its IDs, title aliases or path.

The [missing movie verifier](../../../scripts/verify_cutover_missing_movie.py) checks the selected film against a restored manual backup. It requires independent empty library and download directories on the same filesystem. The server verified the physical folders, watch settings, temporary paths, 1,649 client transfers, media paths and 1,087 historical file references before and after enrollment. No matching route or conflicting file was observed. The four absent historical hashes were unchanged. A shared administrator or an external application with write access can still change the underlying filesystem. This ownership contract governs Monarr callers.

## Enforcement

The daemon reads a single `MONARR_MOVIE_OWNER` JSON object at startup. It holds the selection mode (`missing` or `cutoff`), catalog item, canonical library path, client instance, category, save path and a unique generation. Preserve the complete deployed value privately. The durable enrollment in `movie_owner:scope:v1` prevents an ordinary restart without the same owner. An open competing acquisition prevents enrollment.

The normal wanted search must return the exact item in a one-result preview. Its revision includes the owner configuration. Live submission uses the same cursor, limit, mode and revision. Availability, quality, score, monitoring, mutation policy and client checks still apply. The selected job acquires `movie_owner:claim:v1` in the same transaction as the torrent attempt. The claim is single use, including after ambiguous client replies. Recovery must match the recorded client, category, job marker, hash and path. A failed or missing receipt never authorizes a second grab.

Manual and scheduled callers cannot claim the reserved item or redirect another transfer into its route. Publication requires one complete matching video and an accepted binding. Discovery, untracking, deletion, Requests detach, cross-seeding, retention and transcode operations have separate guards. The hardlink staging helper now removes only its own redundant temporary link when a concurrent publisher already installed the same inode. Existing aliases were left intact.

## Deployment evidence

| UTC | Evidence |
|---|---|
| 13:41:32 | A registered backup restored with the expected schema, integrity, foreign keys and all 398 historical holds. |
| 13:46:29–13:46:31 | Playback and postprocessing were idle. The predecessor stopped with automatic restart disabled. No competing writable database mount or open handle remained. A filesystem checkpoint and a separate cold copy protected data, settings, secrets and mail routing. |
| 13:47:12–13:47:19 | The cold copy passed integrity, foreign key, profile and item checks. A second observer check found zero writers. Only the dedicated download directory and category were added to their respective lists. |
| 13:47:29 | Build `4ef2e47ca4af-1a8edddff6dc` passed three successive health checks. All 18 enabled modules ran, anonymous MCP was denied and exactly one process owned the databases. |
| 13:48:08 | A restored backup proved the exact new generation, no prior claim, no competing obligation and unchanged holds. The preview revision changed as expected. |
| 13:48:37–13:49:07 | One approved missing-movie search returned `grabbed`. The client reported one transfer on the designated route. |
| 13:50:55 | The client reached seeding with zero bytes left. One 7,994,949,632-byte MKV and its temporary library link shared an inode. |
| 13:57:51 | A restored post-download backup contained one claim and one accepted remote job matching the observed hash and marker. Publication was still in progress. |
| 14:26:36 | The installed file and the download pointed to the same inode with two links. The original process continued to read the file after installing it. |
| 16:12:16 | qBittorrent recovered from 21 consecutive polling failures. The transfer remained on its original route. |
| 16:17:28 | Plex accepted a scan of the pilot folder. One movie matched both external IDs and the exact file size. |
| 16:19:47–16:19:52 | All 11,893,844 bytes in 16 Plex stream ranges matched the library file. Audio and video decoded at the start, middle and near the end. A separate decoder resumed with matching frame checksums. This sampled playback. |
| 16:41:11 | A registered backup showed one accepted job, one imported file and one seeding slot. The email receipt had one uncertain attempt, held with `smtp_unconfirmed`. There was no queued retry. |

Keep the mail receipt separate from the file result. An uncertain response cannot tell us whether a message arrived. The [label worker](../../../bin/monarr/src/runtime/checked/labels.rs) can reconsider the published file on restart when the held email belongs to the same item, revision, import time and media kind and has a recorded policy. It never updates the receipt. A restart test verifies that the same file remains eligible and the delivery queue stays empty.

## Cost of checking the same file

The original process read the source, staging link and installed file in sequence. After the fourth pass ended at 15:10 UTC, two workers were reading the same installed inode concurrently. This accounted for a substantial part of the delay after the client finished downloading.

We compared the production executable with `4ef2e47ca4af-3481329a38c4` using two disposable Matroska files differing by exactly 16 MiB. We measured Linux process counters through the first import and acknowledged notification, then subtracted the smaller run from the larger. Each run used private storage and two offline qBittorrent 5.2.3 clients.

| Additional work for 16 MiB of video | Original | Revised |
|---|---:|---:|
| Logical bytes read | 167,772,199 | 50,331,655 |
| Equivalent full reads | 10 | 3 |
| Read calls | 6,592 | 48 |

This measures a 70% reduction in data read for these imports. The test used memory-backed storage. Elapsed time on the NAS also depends on drive contention and other jobs.

The [inventory test](../../../crates/monarr-db/src/catalog/revision.rs) populated 101 files and reopened the database. Rediscovering and listing them read zero video bytes. Rewriting one file at the same size and restoring its modification time caused only that file to be read and held. A passive inventory cannot establish a legacy file's first checksum or clear a hold. Playback still requires independent verification.

For immediate follow-up work, [Linux file watches](../../../crates/monarr-db/src/catalog/revision/recent.rs) cover up to 32 recently checked files for 15 minutes. Reuse requires the same stored checksum, exact file identity, timestamps, current owner and a clean watch. Changes through another hard link invalidate the entry. A missing watch forces fresh verification. These checks assume completed media on local storage. File notifications alone cannot detect every write through a shared memory mapping.

Automatic subtitle work now consults the same provider availability rules as the search itself before reading the video. If all eligible providers are cooling down, the worker defers the search. Manual submissions, interrupted publications and local repairs retain their verification path. Nine focused checks passed, including an unavailable volume during a cooldown.

## What the green shield means

**Monarr Verified** means that a previous full checksum check still matches the file's recorded identity and timestamps. The shield belongs to the individual file. Completion percentage, a filename, a client tag and a playable trailer cannot establish this. A blank space means current proof is unavailable. It says nothing about whether the file is damaged.

The [badge lookup](../../../crates/monarr-db/src/catalog/revision.rs) checks ownership, visibility, device, inode, size and precise change and modification times. It checks both the open file and the current path. On a mismatch the shield disappears at the next lookup. Display reads no video bytes and grants no authority to play, import, delete or release a held file. A checksum cannot establish the correct episode, language or absence of decoder errors.

Monarr returns `monarr_verified` on native file records and `monarrVerified` on compatible file responses. Only a positive file result earns a shield. Opening transfer details checks each selected file against the owned transfer and library link. The optional external projection uses `✓ Monarr Verified` on individual Plex movies or episodes and on whole qBittorrent transfers. A projection requires every relevant part to qualify. The exclusive acquisition route blocks changes to its torrent tags, including verification tags. The file shield remains available in Monarr.

The label worker is off by default. Set `MONARR_VERIFIED_LABELS` to `preview` to assess without writes, `pilot` for the enrolled movie only, or `live` for eligible movie and TV revisions. Only a current native revision can qualify a new external label. Projection preserves unrelated labels. Missing ownership, an ambiguous reply or a subsequent external edit can leave a stale label in a client. Monarr never relies on client text for a green shield.

### Prior library checks

The [offline exporter](../../../scripts/export_verified_inventory.py) produced a private 1,159,760-byte index from three completed audits. There were 13,539 primary matches, 363 supplemental matches and 595 historical matches. The 14,497 paths represented 14,368 physical videos. Those counts describe the audit inputs. Each badge still depends on the current catalog and file. The other 4,066 original paths received no evidence from this index.

The optional [read-only lookup](../../../crates/monarr-db/src/catalog/revision/audit.rs) requires a read-only mount at `/run/monarr-verified.bin` and the approved digest in `MONARR_VERIFIED_INVENTORY_SHA256`. Validate the exported digest and retain the private inputs before enabling it. The file contains hashed identities, timestamps and checksums. Replacing it requires a new pin and restart. An invalid index disables this fallback. It cannot override any native revision, clear a hold or backfill the live database.

## Verified display rollout

Build `4ef2e47ca4af-9b43456256b5` passed 36 checkpoints on two isolated qBittorrent instances through five starts. The owned file, transfer, provenance, Radarr response and library entry agreed. The unowned copy stayed unmarked. The reserved route rejected tag edits and category changes. The UI passed the mandatory 1 MiB bundle and content security checks, with a warning for the 900 KiB headroom target.

| UTC | Evidence |
|---|---|
| 17:00:08–17:01:42 | The last observed video read ended. The replacement was created with automatic restart disabled. Playback and postprocessing were idle, the exact seed was healthy and the owner configuration matched. |
| 17:01:45–17:02:49 | The old service exited cleanly. A filesystem checkpoint and a separate cold backup passed verification. Two checks found no competing writer. The file, held receipt, seeding slot, profile and 398 historical holds matched. |
| 17:03:00 | The new service passed three consecutive health checks with 18 modules running, one writer and the same seeding transfer. The predecessor remains stopped with automatic restart disabled. |
| 17:03:11–17:03:42 | Live MCP reported a verified transfer, file and matching slot. The library returned positive results for the pilot and sampled historical movie and TV files. A movie without proof returned false. Plex showed the label on the one matching movie. No pilot torrent tag changed. |
| 17:03:26–17:03:32 | The mail certificate was refreshed after the trusted container, IMAPS and SMTP STARTTLS agreed. The address and hostname were unchanged. The next mailbox poll succeeded. No test message or retry was sent. |
| 17:04:01 | A new registered backup confirmed one persisted Plex label receipt, one accepted acquisition, one file, one seeding slot, one unchanged uncertain email attempt and no queued retry. Both databases passed the integrity checks in the cold backup. The restored post-start application database passed integrity and foreign key checks. |

The automatic label worker remains restricted to the pilot with `MONARR_VERIFIED_LABELS=pilot`. Local file shields are available across the library wherever current evidence qualifies. The separately authorized manual label pass below leaves acquisition ownership unchanged.

## Rehearsal and return

The staged build passed 12 routing and recovery tests and 68 checks across three disposable qBittorrent 5.2.3 runs. These covered an empty movie with normal automation enabled, an existing active seed that prevented enrollment, and an upgrade that preserved the prior edition. Competing requests, wrong modes, old previews, interrupted responses, changed ownership configuration and restarts produced no second acquisition. The independent return rehearsal restored two files with one attempt, zero duplicate adds and zero losses. It tested the prior binary on disposable data only.

All 57 older bindings and 341 file selections remain held. The previously unproved replacement matched 216 torrent pieces. Two crossed TV associations had byte-identical payloads across their alternate downloads. Neither fact establishes the correct episode assignment, original authority or satisfied tracker obligations. No legacy record was promoted or discarded.

Preserve the newest accepted state. The earlier database backups predate this job. On a discrepancy, stop expansion and inspect the claim, transfer, marker, temporary and final files, delivery and tracker duties. Keep the source seeding. Do not replay the search, manually rename staging files, bypass the generation check or start the predecessor against current data. Before recovery, stop automatic restart, drain and fence the writer, capture a new cold copy and rehearse an ownership-aware return offline. Never revert the shared dataset to recover an individual file.

## Historical labels and cutover decision

At 19:20 UTC the deployed V4.2 and previous V2 binaries completed an isolated TV handback with a lost notification reply and a simulated restore fault. The first file was verified 2.211 seconds after restore began. Verification on the second boot took 6.106 seconds. One attempt and both files survived, with zero duplicate submissions or lost files. These times describe a disposable fixture. Production retained its single writer throughout.

The [file verifier](../../../scripts/verified_backfill.py) matched the pinned audit with current file identities and catalog records. The live file interfaces confirmed 14,095 TV and 402 movie paths. All five existing failed integrity jobs were outside this set. The operation reused earlier checksums and current file evidence. It did not repeat a full playback or checksum pass.

The [Plex helper](../../../scripts/verified_plex.py) applied and confirmed 14,423 individual labels covering 13,990 paths. An episode entry can share its file with another episode. The last movie was labeled at 20:11:17 UTC after playback ended. For 104 entries without an edit timestamp we retained independent observations without granting automatic rollback. The [qBittorrent helper](../../../scripts/verified_qbit.py) confirmed 1,467 whole-transfer tags covering 12,866 paths. No held download or reserved pilot transfer received a tag. Both journals have zero pending writes. The tools passed 26 focused tests.

| Confirmed client marks | Distinct checked paths |
|---|---:|
| Both clients | 12,607 |
| Plex only | 1,383 |
| qBittorrent only | 259 |
| Neither client | 248 |
| Total | 14,497 |

Of the 248 paths without an eligible transfer or Plex entry, 222 lacked an exact indexed Plex path, 18 shared an entry with an unverified part and eight had conflicting episode assignments. Historical download links on hold affected 239 checked paths, including 14 of these 248. Preserve the original private plans, journals, readbacks and per-path report. These are point-in-time client marks. Only current file evidence can establish Monarr's verification status.

At 20:11:39 UTC a registered application backup preserved the exact accepted job, one seeding slot, two links to one file, one uncertain mail attempt with no retry, and all 398 original holds. The detached application database and the previously captured cold telemetry database passed their consistency and foreign key checks. Three health checks passed with all 18 enabled modules. The host confirmed a single database writer and the predecessor remained stopped with restart disabled. Live MCP inspection verified the pilot transfer, its file and the library association. The client reported zero bytes left and no tracker errors.

**Decision at 20:12 UTC.** Retain the one-use claim and current routes. Six readiness checks passed. Pending duties still block expansion. Of 57 protected bindings, 52 TV downloads and one movie were seeding. Four TV downloads were absent from the client. All 341 held file selections belonged to the 53 visible downloads. Separately, 17,974 blocked subtitle jobs account for the rest of the 18,372 holds reported by triage. Cleanup remains locked in preview and the transition session is idle with zero transferred domains. Reconcile each affected owner, file and seeding duty before any wider change. Keep the mail hold until delivery can be established independently.

## Retained downloads and subtitle separation

At 20:36 UTC build `4ef2e47ca4af-dc5bf57c89f1` entered service. qBittorrent keeps the seeding work and Monarr records recovery responsibility. The [client guard](../../../crates/monarr-clients/src/retained.rs) protects the 57 reviewed hashes, including absent ones if they return. [Startup](../../../bin/monarr/src/runtime/bootstrap.rs) checks the pinned list against the database and its holds. The list grants no write access. The original acquisition history and tracker obligations remain intact.

| Group | Downloads | Live decision |
|---|---:|---|
| Single file | 18 | Keep seeding. Five recovered assignments join 13 existing matches. |
| Existing file selections | 32 | Keep seeding. Preserve prior versions and shared files. Two alternate seeds had references to a different physical copy. |
| No proven selection | 3 | Keep seeding without publishing. Two seeds have no proven matching library file. The remaining 13-file pack covers 24 episode numbers against 18 catalog entries with conflicting titles. |
| Absent from qBittorrent | 4 | Preserve the originals and their known replacements. No independent evidence closes the original seeding obligations. |

The [group review](../../../scripts/verify_legacy_groups.py), [episode review](../../../scripts/verify_legacy_episodes.py) and [missing selection review](../../../scripts/verify_legacy_missing_slots.py) used a detached catalog, file identities and earlier piece evidence. The changes fixed six reversed season and episode references, filled nine missing episode references, detached two incorrect links and recovered five file selections. The 398 original holds survived. Five new selections received the same protection, for 57 downloads plus 346 file selections. The 361 files selected in the client and the 346 database selections describe different sets. Keep the private per-download report and evidence with the recovery records.

| UTC | Verification |
|---|---|
| Before deployment | The disposable acquisition run passed 36 checkpoints over five starts. An isolated copy booted with all 403 protections and rejected a match with an unavailable client. Focused checks covered queue classification, indirect tag and category changes, generation drift and a returning hash. |
| 20:34:46–20:34:49 | The previous writer stopped. After checking for competing writers we took a filesystem checkpoint and cold copy. |
| 20:36:00–20:36:32 | Verified the proposed changes offline, compared the live client again, installed the staged database and started one writer. All 18 enabled modules ran. The previous container stayed stopped with automatic restart disabled. |
| 20:37:01 | A restored post-start backup matched all reviewed changes and holds. Integrity and foreign key checks passed. The original job, seeding file, hardlinks and held mail attempt survived. The import, attempt, binding and tracker history checks found no unexpected changes. |
| 20:39 | Fresh observer and operator MCP sessions confirmed the build and idle transition with zero transferred domains. The operator verified the pilot transfer, file and library association. MCP and web readiness agreed on 53 seeding, four protected absences and zero drift. A direct client read checked all 53 identities and 361 selected files. |

The [queue check](../../../bin/monarr/src/runtime/control/job_metrics.rs) now counts independent waiting or blocked subtitle requests separately. At the operator observation 17,964 blocked and 109 waiting requests were separate from 403 acquisition holds. These counts change as workers run. Running, leased, conflicting or unfinished publication work still counts toward handoff safety. No subtitle request was cleared to pass a check.

**Decision at 20:39 UTC.** Six of seven readiness checks passed. Outstanding duties still block wider acquisition. Only the single movie has an accepted acquisition on the dedicated route. Keep cleanup locked in preview. For the next scope, prove file and route isolation, account for accepted work, verify the old writer is fenced and rehearse the return before granting writes. Leave the protected seeds and uncertain mail receipt untouched.

## Series isolation and power recovery

The power interruption caused the NAS to restart without mounting the private configuration dataset. Docker created temporary directories at the mount location. The original media dataset was mounted. The previous media checkpoint covered media, while the private database and service settings live on a separate dataset.

We took a snapshot of the unmounted private dataset, preserved the temporary directories separately and mounted the original dataset. We copied the stopped application and telemetry databases with both write-ahead logs, recovered them on detached copies and checked integrity and foreign keys. The only tracker differences from the last backup were seeding time and upload counters. The pilot, file selections, held mail and all transfer protections survived. Plex and qBittorrent returned to healthy status on the original private storage.

At 21:34 UTC build `4ef2e47ca4af-44567da2181a` became the sole writer. The [reservation check](../../../crates/monarr-db/src/video_reservations.rs) blocks acquisition for the whole catalog item when a held download has no proven selection in an installation with retained custody. A different hash, explicit target, replacement request or switch to Usenet cannot bypass the check on these routes. The TV code also checks the item before importing, renaming or removing files. The existing hash and label safeguards remain in place. The database regression test, 20 media tests and 36 isolated acquisition checkpoints over five starts passed.

| Scope | Observed result |
|---|---|
| Five isolated series | Seven exceptions share catalog items with 23 more downloads. Existing seeds keep running. The four absences each have a replacement. Their original tracker obligations are unconfirmed. |
| Two of the three unlinked seeds | A full comparison of 3,960,761,968 bytes confirmed both standalone episodes match the respective files in the active season pack. Each pair had equal SHA-256 digests and separate physical files. This establishes content equivalence only. Keep the original seeds. |
| Remaining pack | Its 13 files cover 24 episode numbers. The catalog has 18 entries. Match the exact release order before changing any episode assignment. |
| Other 13 monitored titles | 27 downloads and 103 selected files checked. No selected file shared a physical identity with the isolated series. No overlapping catalog roots or matching external identifiers were found across the two sets. Existing automation continues. One superseded file in this group had a stale catalog identity. |

The remount changed the device number used by backup receipts. All 13 prior backups matched their recorded checksums, snapshot identities, inode numbers, sizes and change times. We retained the old receipts and replaced only the device field in the active receipts. The backup API listed all 13 again. A new backup at 21:49:59 UTC passed a detached consistency and foreign key check. The original attempt, binding, selection, import effect and hold tables matched the recovered database.

**Decision at 21:50 UTC.** Keep the pilot and current automation assignments. The exclusive claim remains consumed. No transition domain changed hands. At this point the NAS startup sequence still required a manual storage check.

## Recovery after the power interruption

The previous Monarr already handled scheduled TV and movie acquisition and completed imports. The change on this installation replaces that process while preserving those assignments. Plex serves viewers and qBittorrent handles transfers. No separate Sonarr or Radarr process was identified for transfer. The external migration session stayed idle.

| UTC | Evidence |
|---|---|
| 21:34–22:41 | The guarded build ran without a container restart. TV and movie schedules completed live runs at 21:49 and 22:34. Movie sync also ran at 22:04 and 22:19. No additional grab appeared. One of the TV sources rejected the server address, so a completed schedule alone cannot establish coverage of that source. |
| 22:05–22:17 | Both storage datasets were snapshotted before restoring six services from temporary paths to the original storage. Five other affected services started again. Temporary data was preserved separately. All 15 running services using the private volume had the expected mounts. The last old Monarr container with automatic restart enabled was fenced. |
| 22:16 | The Container Station startup path now checks the expected storage identities and the private mount before launch. It refuses to cover a populated directory or start without the service data. The simulated startup cases and both live check-only entry points passed. The NAS was left running. Recheck the startup path after a package upgrade. |
| 22:18 | An isolated return from the deployed binary to its immediate predecessor preserved the one attempt and both outputs through a failed restore and lost acknowledgement. A fresh Plex check matched 73,669,029 bytes across 16 ranges. Audio and video decoded at three positions and a new decoder resumed with matching frames. |
| 22:19–22:41 | The local mail endpoint had changed. Its new certificate matched the server's own certificate on both mail protocols. The corrected route passed incoming login and inbox checks. The earlier uncertain notification stayed held. |
| 22:41 | Backup 4538 passed SQLite and foreign key checks offline. Both directions of the table comparison with the recovered database matched for attempts, transfer bindings, file selections, holds, import effects and notification claims. All 99 waiting jobs and 17,945 blocked jobs were subtitle requests. No incomplete subtitle publication was present. |

The database had 478 monitored movies and 410 monitored series. Five of those series were isolated. The 13 other reviewed titles were 12 series and one movie. These are monitoring counts. A grab still requires an eligible release, availability, quality, ownership and all ordinary safety checks. The one-use movie route stays closed to further claims.

The [feed client](../../../crates/monarr-horizon/src/http.rs) had been treating HTTP 304 responses from two feeds as redirects missing a destination. The [indexer](../../../crates/monarr-indexers/src/lib.rs) had treated BTN's explicit IP approval refusal as a temporary failure. Five focused checks passed on the release inputs, including repeated unchanged feeds, unsafe redirects, provider IP refusals, rate limits and misleading server descriptions. BTN requires the account holder to approve the server's stable public address. Verify this with a later successful scheduled query to that source. Preserve its tracker duties in the meantime.

## Live handoff complete for this installation

**Scope.** Build `4ef2e47ca4af-faba0f365425` now runs the existing movie, TV and import schedules. Both media searches are live with no canary limit. Their configured base interval is 15 minutes, with adaptive 10- and 45-minute windows. The reserved movie still has exactly one accepted attempt. No additional owner or external transition was enabled.

| UTC | Observation |
|---|---|
| 22:51:45 | The candidate and actual predecessor passed a network-isolated return test with a restored pending transfer, restore fault, lost acknowledgement, changed source and cold return. One attempt, two files, no duplicate adds, no loss. First restored file verified in 2.22 s. Return boot verified in 6.11 s. |
| 22:52:33–22:52:44 | Playback was idle. The previous writer stopped cleanly. Two checks found no competing writable database mount or open handle. Both storage datasets were snapshotted. Stopped databases, settings, keys and mail route were copied privately. The original owner, claim, download protections and import records matched backup 4538. No running job or unfinished subtitle publication was found. |
| 22:52:44–22:52:54 | The successor started and passed three consecutive health checks. It retained the same runtime settings, mounts, TV and movie schedules, 18 running modules, authenticated MCP boundary and pilot seed. Automatic restart was enabled for that process only. All 13 predecessor containers with the database mount were stopped with restart disabled. |
| 22:52:59–22:53:08 | Fresh observer and operator sessions identified the new build. All 1,650 current transfers were accounted for, with zero client errors, missing-file states or unconfirmed submissions. The 53 retained seeds matched 361 selected files directly. Four protected absences remained. No active acquisition conflict was reported. |
| 22:53:31–22:53:48 | Backup 4539 passed detached consistency and foreign key checks. Both directions of the comparison against the stopped database matched for attempts, transfer and file bindings, holds, import effects and notification claims. The retained settings and movie generation were unchanged. The only queued work in the backup was 99 waiting subtitle jobs, with 17,939 blocked separately. Plex decoded and resumed the movie. All 74,783,141 sampled bytes in 16 ranges matched the file. |

**Keep the protections.** All 403 holds remain. The global check still blocks reassignment of these obligations and retirement of their recovery records. The seven exceptions remain isolated with 23 related downloads. Keep cleanup in preview. No files were deleted, replaced or downloaded again for this change. The prior outgoing notification remains uncertain and was never replayed.

**At the 22:53 check.** BTN approval and a fresh successful scheduled lookup were still outstanding. The HTTP and backoff fixes passed local tests. The scheduled BTN result below supersedes that observation. One transient memory-pressure pause on the predecessor cleared. Watch memory under scheduled work. No full NAS reboot was performed.

**Return.** The local handoff record contains the image digests, backup hashes and snapshot identities. Preserve the stopped predecessor and protected storage. Before any return, stop and fence the active writer, save and reconcile changes since the checkpoint, recheck ownership and start exactly one compatible process. Never restore an earlier database over accepted work.

## Seven historical assignments

On December 16 at 23:07:49 UTC the scheduled BTN feed succeeded with zero consecutive failures. Feed access and tracker account history have different limits. A successful feed lookup does not establish that a torrent has met its seeding obligations.

The December 4 Guardian history, client logs, live inventory, publication records and disk identities agreed for four prior removals. The record for each now says held. Their replacements were already present. Two independent episode seeds matched the library copies byte for byte, while the season pack owned the library files. A further thirteen-file pack had conflicting episode references. Monarr retained the guide identifiers separately and kept the item isolated.

The staged reconciliation rolled back on interruption and rejected duplicate application. The writer restarted at 23:24:54 UTC. Backup 4540 passed consistency and foreign key checks. The seven recorded roles, 403 holds, file slots, import and notification claims, retained client plan and movie claim survived the restart. No replacement acquisition, tracker clearance, file move or new removal was needed for these records.

## Tracker withdrawals

The scheduled policy operates on an accepted, single-file qBittorrent acquisition for a monitored movie or episode. It checks the current instance, client generation, slot, release target, published file and tracker obligations. Private seeds with an outstanding protection flag need a matching satisfied receipt and a fresh duty check. Conflicting or incomplete evidence leaves the original in place. Legacy holds never authorize cleanup.

1. Wait through the grace period. A fresh tracker response must confirm withdrawal on every route. A working mirror, tracker outage, protected tag, bonus rule, active reader, writer fence or ambiguous owner stops the action.
2. Keep the current file available. Submit a bounded upgrade search only when the regular TV or movie automation permits it. Recheck the published source, target, permissions and 15-minute search window at claim and reservation. A failed search or a release below the upgrade threshold leaves the original intact.
3. Recheck on a later audit. Only an independently published and verified upgrade can authorize retirement. Check the replacement digest once and revalidate the same file revision at each subsequent step. Skip redundant downloads when the verified replacement already exists.
4. Record the intended recovery destinations. Request a torrent-only detach and confirm absence. Check the remaining transfers through each client's path mappings. A second download may reference the same file through a different directory without adding a hard link. A matching device and inode, an incomplete inventory or an unreadable file stops the move. Recheck the replacement, ownership and readers before moving the exact obsolete names into private sibling recovery directories. Retain both links when they are the proven download and library names of the same obsolete inode. Extra links, active sidecars or changed identities stop the move.
5. Review any uncertain detach or interrupted move before further action. The journal records the attempt generation, source identities and destinations. The scheduler never repeats an uncertain removal or purges the recovery directory.

The feature defaults off. It requires an explicit withdrawal policy, general auto-prune disabled, exhaustive audits, enforceable sharing limits and safe hardlink handling. Both dry-run controls still stop withdrawal actions. General prune, orphan disposal, automated transfer changes and Cleanuperr remain locked when the scoped policy is selected. The separate media switch controls acquisition. Cutover readiness reports the effective switches in `withdrawal_repair`.

### Withdrawal safety checks

The scheduler holds the transition lock and checks live authority again after verifying the file, before detaching the torrent and before moving data. The loopback qBittorrent tests exercise an upgrade, a writer losing authority before removal, a reader opening the original during removal and a second torrent using a directory alias after removal. The client received no removal request after authority was revoked. Both late conflicts left the original file names intact and a review record. The normal case moved both old names into recovery storage and retained the verified upgrade.

The TV and movie search tests use disposable indexer and download clients. A timing test uncovered a rounding mismatch between the stored claim time and SQLite's current time. Both comparisons now use the same precision. The scheduled cleanup and restart scenario initially exceeded the default test stack. Moving nested removal futures to the heap fixed it. The final runtime tests passed on the default stack.

## Live withdrawal policy

At 23:58:01 UTC on December 16, Monarr stopped V4.7. V4.8 started at 23:58:12 and passed the final checks at 23:58:22. The single writer runs build `4ef2e47ca4af-71a13dd3ecdc` with `/config/monarr-withdrawals.toml`. The predecessor has automatic restart disabled. Both the private service dataset and the media dataset have stopped-state checkpoints.

This installation reviews withdrawals hourly with a one-hour grace period and a limit of one case per pass. The search and withdrawal switches are on. General cleanup is locked and auto-prune is off. Only an eligible monitored single-file movie or episode with an accepted qBittorrent acquisition and a verified upgrade can reach retirement. If a replacement is unavailable or sharing duties are unresolved, the original stays. Recovery storage has no automatic purge.

- All 37 tests in the final runtime, client and Guardian run passed. The exact release and predecessor passed a two-boot isolated return drill with one accepted attempt, one import, two verified files, no loss and no duplicate submission.
- Both Codex connections reported 18 running modules and zero unconfirmed submissions. The operator confirmed the live policy. The website passed three startup health checks. The host had one writer and 14 stopped predecessors. Plex decoded the opening, middle and end of the pilot and resumed with matching frames. All 16 sampled ranges matched the verified file.
- qBittorrent reported 1,650 transfers, zero errors and zero missing-file entries. The retained inventory matched 53 live seeds and 361 selected files with four protected absences and zero drift. The BTN feed search succeeded.
- Backup 4541 passed database integrity and foreign key checks. Both directions of the comparison against the stopped database matched for attempts, transfers, files, reservations, repairs, imports, notification claims and all 403 protections. No new live acquisition or removal occurred in the check window. The first live qualifying withdrawal remains unobserved.
- The first scheduled review recorded eight season packs with conflicting episode assignments across two series. All eight already had binding holds. Five were in an isolated series, including the original disputed pack. The other three paused acquisition for one additional series. V4.8 isolated six series covering 33 historical bindings and 308 file slots. No new deletion or reimport rights were granted.

## Reviewed episode orders

On December 17 UTC (December 16 in Bogotá), V4.9 restored normal monitoring and eligibility for new episodes on all six series. The eight conflicts involved two series. The other four had protected downloads without individual file assignments. Monarr now reserves the specific episodes covered by those records. All 403 existing holds remain in force. Reassignment and general cleanup remain blocked.

| Reviewed series | Seasons | Files | Unique episodes |
|---|---|---:|---:|
| PAW Patrol | 1, 2, 4, 10, 13 | 118 | 214 |
| Masha and the Bear | 2, 3, 4 | 65 | 65 |
| Total | 8 packs | 183 | 279 |

The parser could read a single number such as `S03E19` as two episodes. Some releases also used a different order from the guide or combined several stories in one file. The correction changed 98 file assignments and 53 primary episode links, restored 46 files incorrectly marked as superseded and added six missing season 13 entries. The eight original conflict records were archived. Library and download paths matched on file identity and size. The correction left video files, Plex metadata and watch history untouched. Plex can display a different episode order.

- **Before activation.** A trial on backup 4541 rolled back and reapplied the correction. Removing the independent `MONARR_EPISODE_SCOPE_SHA256` value in the isolated check blocked acquisition for all six series. The two-boot return drill preserved the accepted attempt and single import. V4.8 stopped at 00:12:39. Both storage datasets have a stopped-state snapshot named `monarr_handoff_20261217_v48`. The corrected copy passed validation before installation.
- **Live checks.** Build `4ef2e47ca4af-4d85e6f7c8c4` started at 00:13:08 and passed health checks at 00:13:17. One writer ran with 15 predecessors stopped. Both MCP connections reported 18 running modules and zero unconfirmed submissions. The website API confirmed every assignment and all six monitored series, including Tulsa King, Percy Jackson and the Olympians, Elsbeth and Dexter: Resurrection. The Plex pilot decoded at three positions and resumed with matching frames.
- **After the first scheduled review.** Guardian completed its automation pass at 00:13:25 across 1,650 transfers. No conflict returned. The client inventory matched all 53 seeds, 361 selections and four protected absences. Backup 4542 at 00:14:53 passed integrity and foreign key checks. Attempts, holds, repairs, reservations, imports and notification claims matched the stopped database. An independent check using the deployed reservation logic confirmed 284 distinct protected episodes across the reviewed records. One missing episode in each of five series and a simulated future episode in the sixth were eligible under the reservation check. No live download was forced.

Keep the reviewed scope digest `b9cc765c5b974ae124b98e0fc199193cf90baad026b77a2ed99172b5180d2865` with the deployment configuration. Backup 4542 has SHA-256 `64d27ccea16ef3b4f219784f57eb09ba41192693de2fafe83444abc3d1d2e1ac`. If the evidence changes, review the affected assignments before replacing the digest. Preserve later activity before any return to the stopped copy.
