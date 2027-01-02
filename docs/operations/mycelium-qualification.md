# Mycelium release qualification

**Release decision — hold production activation.** The independent services exchanged a generated file across two Fly.io hosts and preserved a single file per enrolled pool. The installed lab clients had expired standing leases and no current epoch keys. The rehearsal used isolated transport identities, disposable trackers and test awards. It did not enroll a new live member, announce to an external private tracker or issue spendable points.

[Machine-readable results and executable SHA-256 digests](mycelium-lab-evidence.json) · [Local operation](../MYCELIUM_LOCAL_SERVICES.md) · [Full release gates](../design/mycelium-standalone-cutover.md#6-release-decision)

## M0 local baseline and observer checks

The [January 2 reports](mycelium-local-m0.json) cover eight smoke cases and nine extended cases on one Mac. The [M0 procedure](mycelium-m0.md) detected a temporary duplicate, a stopped reader and a private field in each synthetic tracker trace. Both handoff routes resumed the final 34,771 bytes and transferred zero bytes on replay. Replaying a reward added no practice credit. The test account could still write directly to the file. Host-wide writer exclusion, hosted Linux results and live acceptance remain open.

## Signed wallet audits, dormant integrity, and storage guards

[January 1 test results](mycelium-local-wallet-audit.json) come from a fresh consistent native build pinned under `target/mycelium-native-set-v0rDVpKW` and an unsigned macOS bundle (`monarr-v0.1.4-darwin-arm64`, `manifest_sha256` `52f2f77c86ee0a2773687bbcabfff0185e5531167989a841f15f3cbf1a1a9afd`). All seven native digests stayed unchanged across all three local rehearsals. Linux `x86_64-unknown-linux-musl` artifacts (eight binaries and test helpers) were cross-compiled only (`executed: false`). Production remains on hold.

- **Signed wallet audits.** Members can now bind their local rescue ledger to a current progress card with `rewards audit-wallet` (preview) and `--execute` (writes private `wallet-audit-<sha256>.json`, mode 0600), and the authority can check it offline read-only with `verify-wallet`. See [Audit a wallet against a progress card](mycelium-rewards.md#audit-a-wallet-against-a-progress-card). Three new integration tests in [wallet_audit.rs](../../crates/monarr-swarm/tests/reward_checks/coordinator/correction_wallet/wallet_audit.rs) exercise preview, idempotent execution, reversal/restoration lifecycle, stray cancelling rescue legs, pending/unscoped awards, revoked sessions, wrong signers, expired cards, and tampered or newline-appended bytes.
- **Reward rehearsal (`--received --corrections`).** Both synthetic handoff hops carried 68,160,547 bytes with zero replay bytes. Two independent witnesses measured 56 seconds on episode 2 for 1 practice milli-BP (whole-season rate 167 milli-BP/h across 68,160,547 bytes, with 0 full-coverage seconds because only 1 of 3 files had evidence). Across 9 wallet launches and 9 verified logins, `wallet_audits_verified` reached 3 and `stale_wallet_audits_denied` reached 5; `signed_progress` recorded `[56, 0, 56]` verified seconds with 2 pending orders held, 2 revoked sessions denied, 2 stale cards denied, 1 tampered card denied, `initial_revision_replay_denied: true`, and `ledger_unchanged: true`. Reversal and restoration left 6 balanced legs, `restored_mbp: 1`, `additional_issued_mbp: 0`, and 3 physical files (3 broker objects, 4 names, 10 bindings, 0 writers, 0 unexpected pool directory changes).
- **Renewed pack and packaged checks.** With automatic renewal (`--quorum --via-monarr --recipient-pack`), two members completed 4 automatic renewals across revisions 1 and 2 (`seconds_to_all_documents: [12.08, 9.41]`), resumed 34,771 bytes (`replay_bytes: 0`), and served all 200,419 bytes (13 verified blocks, 0 bytes left, 0 tracker-downloaded, 0 completed events). The unsigned bundle passed all 6 startup orders (`unexpected_pool_changes: 0`, `writers: 0`). In the packaged ten-episode pack, episodes 4 and 9 were reused, 8 missing files (393,512 bytes) were fetched with `retry_bytes: 0`, a reader verified 491,890 bytes (10 physical files, 0 bytes left, 0 completed events, 0 rejected pack announces, `changed_route_and_wrong_pool_refused: true`), and both original jobs served 30 reads each. With a different episode 9, preview stopped with 49,189 reusable bytes, 442,701 remaining, 0 received, and 0 pack announces.
- **Dormant integrity, offline damage, and manual renewal failure.** The [dormant integrity tests](../../crates/monarr-bt/tests/support/dormant_integrity.rs) verify dormant `monarrbt` revocation across `piece`, `pack_proof`, and `peer` paths. In storage, `adopted_episode_guards_two_longer_writers_after_offline_damage` ([season_identities.rs](../../crates/monarr-storage/tests/storage_owner/season_identities.rs)) confirms an adopted episode blocks two longer writers after offline byte damage while keeping an unrelated cross-seed intact. In auth renewal, `manual_failure_notifies_worker_and_replaces_last_pass_start` ([rotation.rs](../../crates/monarr-swarm/src/bin/myceliumd/auth/rotation.rs)) confirms a failed manual refresh notifies the worker and updates the last pass start.
- **Recorded checks.** 946 Rust tests passed and 17 were ignored across the recorded targets: `monarr-swarm --lib` 220 (4 ignored), `myceliumd` 162 (12 ignored), `monarr-storage` lib 71 / bin 0 / `storage_owner` 39, `monarr-bt` lib 336 / bin 11 / `standalone` 32, and `monarr-arr --lib` 75 (1 ignored). Python unit tests passed 120 with 1 skipped (78 + 1 skipped in `scripts/test_mycelium*.py`, 11 in `scripts.release.test_mycelium_bundle`, 19 in `test_audit_mycelium*.py`, 12 in `test_verify*.py`). Strict Clippy (`-D warnings`) passed.

All roles, mailboxes, trackers, and awards in this run were synthetic on one Mac. Separate-host Linux execution, live CAPMail access, real tracker credit, and recurring scheduling remain release gates.

## Signing the two observations and preserving existing seeds

[January 1 test results](mycelium-local-funded-jobs.json) cover three separate local exercises with the same five programs. The macOS packages were unsigned and explicitly trusted for the test. The Linux binaries were cross-compiled only.

- **Who earned the credit?** A helper received three episodes from the publisher and served them to a third member after the publisher went offline. Both hops carried 68,160,547 bytes. Retrying either hop transferred zero. The helper served two local tracker jobs from the same three files. Adding a library name left three physical files.
- **What did the witnesses prove?** The test operator ran [the shipped job command](mycelium-witness.md#issue-a-funded-observation-job) separately for each observation of episode 2. Both wrong confirmations failed. Both authorized retries reproduced the same job. The two witnesses checked the same episode and the test reviewer credited 53 seconds for that episode. The original helper received one practice milli-BP after renewal. The exercise reversed and restored that award without a second payment. It gave no full-season service credit.
- **Can a partial transfer survive renewal?** Two members installed two revisions from three local signers. Monarr resumed the same files and served all 200,419 bytes of a different three-episode fixture. A separate [renewal test](../../crates/monarr-swarm/src/live/tests/skew.rs) covers a stale pending package after a credential change. A newer signed hint now triggers a request even while the current lease still works. The listener keeps serving under its valid revision if the issuer cannot be reached.
- **Can an existing seed stay online?** All six launch orders preserved the test file. The [search test](../../crates/monarr-arr/src/domains/sonarr.rs) grouped eight missing episodes into one search and resolved the full release to all ten. The packaged [ten-episode exercise](mycelium-season-packs.md) served the whole pack while the original episode 4 and 9 jobs kept working. A [separate replay test](../../crates/monarr-bt/tests/support/pack_replay.rs) resubmitted the same private v1 pack under the same job ID using the exact stored objects in order. The original path registration survived a storage connection loss and a cold restart. The retry caused no extra start. A changed tracker envelope, reordered files and an invalid episode were each refused.

The [issuer tests](../../crates/monarr-swarm/src/bin/myceliumd/review/offer_tests.rs) also cover interrupted publication. A matching staged signature survives a restart. Torn state for one request cannot block unrelated jobs. A changed route cannot replace the staged job, even after a new confirmation. The [accounting tests](../../crates/monarr-swarm/tests/reward_checks/coordinator/correction_wallet.rs) require the earlier signed service history even for grants without a per-grant cap. A missing zero-credit interval holds replay and correction until the evidence is restored.

The issuer, budget authority, member, mail service, witnesses and tracker accounts in these checks were test roles. Current standing, budget and route checks still require an operator. Recurring scheduling, the original installations and live credit remain release gates.

## Sharing a received season after automatic renewal

[Saved local results](mycelium-local-renewed-pack.json) cover two separate rehearsals with generated episodes. All programs and trackers ran on one Mac. No live member, tracker account or spendable credit was involved.

### Three members and two key revisions

1. Alex sent Blair three episodes and went offline. Blair shared them on two trackers throughout the test. Casey had a separate storage pool, Monarr and MonarrBT.
2. Both renewing members waited when a signature was missing. After three independent signer processes approved the first revision, the members installed it automatically. Casey asked Monarr to check a pack with different filenames. An incorrect source proof stopped the request before any write or announcement.
3. With the correct proof, Casey received 165,648 bytes. Two episodes were complete and the third had one 16 KiB block. MonarrBT had no registered pack and sent no announcement. Both members installed revision two on their normal timers. The same Monarr process resumed using the same partial file and received only the last 34,771 bytes.
4. MonarrBT verified all 13 pieces, including the two crossing file boundaries. Registration added one reader per episode. Repeating the request downloaded zero bytes. Casey explicitly started seeding. A third local tracker saw zero bytes left and zero downloaded through that tracker. A test peer checked all 200,419 bytes. The tracker received a start, an update and a stop with no synthetic completion event.
5. Blair revoked the final source grant. Monarr refused another transfer. Detaching Casey’s tracker job removed its three reader references. The original three signed receipts still matched and all three files kept their identities. The two tracker jobs at Blair continued serving.

The [runner](../../scripts/verify_mycelium_daily.py) uses a simulated CAPMail provider and short local tracker intervals. The [recipient checks](../../scripts/mycelium_recipient_pack.py) compare the bytes a peer actually reads with the tracker report. This exercises two revisions on one UTC date. A day change, the installed pair, real tracker acceptance and reward settlement have separate release gates.

### Ten episodes with two already seeding

In the separate packaged run the receiver already seeded 4 and 9. It received 393,512 bytes for the missing eight. With the source offline, a reader fetched all 491,890 bytes from ten files. A preview against a different edition of 9 reused only 4, left the other nine outstanding and made no announcement. Both original jobs kept serving. See [the step-by-step example](mycelium-season-packs.md).

### Lost replies and reserved filenames

An execution reply keeps the original plan in `files` and reports current per-file state in `progress`. Count unique content once. The sum of `reusable_bytes`, `received_bytes`, `reconciled_bytes` and `remaining_bytes` must equal `total_bytes`. If storage committed a block before the reply was lost, reconciliation advances local progress. It earns no extra transfer credit.

The [broker recovery tests](../../crates/monarr-storage/src/payload/store/measurement_tests.rs) interrupt a link or a new file reservation before the destination exists. A missing name has no known filesystem spelling. To prevent a competing file or directory from taking it, the broker records the parent directory inode with the intent. Until the original job retries, new names in that directory wait. Readers, existing files and operations in other existing directories remain available. A legacy intent with no recorded parent conservatively delays new names across the pool. Replay the original owner, path and content. Never clear the journal to resolve a hold. Moving or replacing managed directories outside the broker requires operator reconciliation.

## Checking saved seeds and tracker reports

[January 1 test results](mycelium-local-restart-reconciliation.json) · [Walk through episodes 4 and 9](mycelium-season-packs.md) · [Restart and pause regressions](../../crates/monarr-bt/src/tests/resume_integrity.rs)

The embedded engine used to accept a well-formed list of verified pieces after a file changed. In a two-episode fixture we changed one byte of episode 9, preserved file identity and length and restored the modification time. Before the fix the pack showed zero left. A separate test reproduced the same fault on Resume after a pause without a restart.

Both tests now hold the pack with 16,384 bytes left. In the restart case two healthy jobs on episode 4 each served a verified block to a local peer. The pack made no tracker announcement. In the pause case an ordinary save could not certify the edit, and restarting and pressing Resume again still left it on hold. Restoring the original byte and explicitly rechecking let the pack resume. The [resume loader](../../crates/monarr-bt/src/resume.rs) also gives the current saved record priority over an older full-length v2 alias so a pause survives a restart.

On Unix, a successful full check can record the torrent identity, ordered file layout, file identities, sizes and high-resolution change and modification times. A matching fingerprint on an unchanged full seed allows fast resume. Other jobs require reading claimed pieces in place. A hybrid full seed must pass both versions. Starting with older records can be expensive. A new fingerprint is included in the next normal save. If the job stays idle, the next boot may need to read the files again. This assumes a trusted local state directory and a filesystem that reports file changes accurately. It cannot guarantee integrity against a privileged writer or a filesystem that hides changes.

The [10,000-seed test](../../crates/monarr-bt/tests/chaos_conformance.rs) initially spent eight seconds shutting down, including when repeated alone. Treating every new fingerprint as an urgent change queued a save for every idle job. After deferring cache-only updates, the same test reported 245 ms for shutdown and 1.56 ms for the summary. A lost piece still marks the job for saving. This test uses one shared 16 KiB file and measures idle shutdown. It does not measure hashing ten thousand different large files or stopping ten thousand active tracker sessions.

The separate packaged rehearsal tested all six startup orders and a ten-episode season. The receiver reused episodes 4 and 9, received 393,512 bytes and delivered all 491,890 bytes to a reader with the original sender offline. Both existing seeds served 57 reads each. We deliberately stopped at preview when the ninth episode differed. That left two files and zero pack announcements. Attempts to register the wrong bytes or an incomplete map independently failed.

The [local tracker rehearsal](../../scripts/verify_mycelium_lab_tracker.py) used two private loopback tracker routes and one physical payload. After a storage outage and recovery both recorded 49,152 uploaded bytes at the one-minute update. Only B had permission to resume after a forced restart. Its second session reported 16,384 uploaded bytes after another full minute. Four command-line reads, the peer payloads, local session counters and acknowledged stops agreed. The [two-host runner](../../scripts/mycelium_lab_node.sh) now checks the same tracker history. That updated Linux sequence still needs to run on both hosts.

A separate three-member practice award followed a 68,160,547-byte season through two transfers. Two independent witnesses established 55 seconds of service for episode 2 alone. The member earned one thousandth of a practice point. After a reversal and restoration the system recovered both missing confirmations without a new posting policy. Replays issued nothing extra. A changed receipt stayed intact. A simulated mailbox and three signers exercised an automatic member renewal and key publication. This run establishes neither live CAPMail access nor real tracker credit.

## Season packs after a restart

[January 1 results and program fingerprints](mycelium-local-season-resume.json) · [How the ten episodes fit](mycelium-season-packs.md) · [Embedded resume code](../../crates/monarr-bt/src/resume.rs)

A saved job can be marked as seeding because its selected episodes finished. In a two-file test with the earlier embedded code, an old record with no piece evidence and a same-sized, damaged episode 9 produced a zero-byte remainder. A failed piece check could also leave a new snapshot empty and make it look like an old full seed on restart.

The embedded client now verifies old claims in place when saved piece data is missing or malformed. That can slow startup for affected jobs. At this stage well-formed piece records still used normal fast resume. The [subsequent restart checks](#checking-saved-seeds-and-tracker-reports) supersede that behavior. In both saved formats, the test recovered the intact episode 4 and held the damaged job with 16,384 bytes left. Past upload totals and original file identities survived. Both intact files resumed as a seed. Separate tests exercised a conflicting hybrid root, a genuine partial selection and failure of the in-memory piece tracker. The latter saves a held state with explicit missing pieces.

With the refreshed standalone programs a third peer read the complete ten-file pack. Existing jobs each served 51 reads during the matching run and nine in the preview with a different edition. The preview identified only episode 4 as reusable and made no transfer or pack announcement. The separate [pair inspection](../../scripts/inspect_mycelium_fly.py) now checks the active peer transport’s day, key revision and governance generation. A live handshake is still required.

The follow-up checks passed 327 MonarrBT library tests, 215 Mycelium library tests, five grouping and scoring tests and 96 Python tests. Four Rust cases were ignored and one Python check skipped. Strict Clippy passed on the selected targets. These runs overlap the [earlier package checks](#automatic-key-publication-and-membership). The refreshed build repeated the season exercise only. The live release remains on hold.

## Automatic key publication and membership

[January 1 evidence and program fingerprints](mycelium-local-published-renewal.json) · [Publisher rehearsal](mycelium-epoch-publisher.md#rehearse-locally) · [Issuer checks](mycelium-profile-renewal.md#member) · [Reward rehearsal](mycelium-rewards.md#rehearse-locally)

**Both test members automatically installed two successive keys on the same UTC day.** These were separate processes on one Mac with a local mailbox, generated identities, private test trackers and practice points. The two-host and live acceptance tests remain outstanding.

**When clocks differ.** We reproduced a refusal over HTTPS when a valid lease reached the profile issuer just before its signed start. The issuer now waits at most three seconds within the same UTC day, then checks consent, credentials and time again. Withdrawing consent during that wait stopped the grant. We also tested a publisher clock moving backward after a signed decision. The publisher checks earlier decisions on every signer before recording the next one. An existing conflicting decision requires an authorized later revision or the next day. These are local failure cases. We have yet to diagnose either installed lab host.

**Through Monarr.** Starting without today’s key held both members. The publisher waited for the missing approval and three independent signing processes produced the two revisions. The members installed each revision in about a minute. No manual logins or process restarts were needed. Monarr resumed the same partial file, received 34,771 bytes and received zero on retry. A revoked permission stopped another attempt. The two existing MonarrBT jobs each served 719 successful reads. The earlier standalone run served 705 per job. All five application hashes agree across runs. The final test helper also supports the reward trial below.

**From service to recognition.** A separate three-episode test passed 68,160,547 bytes from the publisher to a helper and then from the helper to another member with the publisher offline. Two witnesses measured 57 seconds on episode 2. After measurement the authority generated a new key and the helper renewed automatically in 60 seconds. The same helper received one thousandth of a practice point. Reversal removed the verified time. Confirmation of the appeal restored 57 seconds and the original amount. Replaying settlement added zero. No whole-season time accrued.

**Ten-episode package.** The unsigned Mac package passed six startup orders, storage upgrade, tracker restart, damage and recovery tests. The [season example](mycelium-season-packs.md) reused 4 and 9. All ten episodes reached a third peer. The pack began complete, reported zero bytes left and sent no completion event. The original two jobs each served 52 reads. When local episode 9 differed, the preview counted nine gaps. We stopped before transfer or announcement. The two original jobs each served eight reads in that case.

**Test scope.** The recorded build passed 566 focused Rust tests, 92 Python tests and strict Clippy on the selected targets. Standard runs ignored 16 Rust lab cases and skipped one Python check. The Monarr test target with default features disabled produced 14 warnings. Linux programs were cross-compiled and fingerprinted only. A real UTC boundary with automatic publication and all [live checks](#live-acceptance-in-order) are separate gates.

## Storage upgrade and tracker claims

[January 1 results and program fingerprints](mycelium-local-upgrade-integrity.json) · [Upgrade rehearsal](../../scripts/release/mycelium_bundle.md#exercise-an-upgrade) · [Auditing a legacy pool](seed-reader-pins.md#upgrade-an-audited-v3-pool) · [Availability checks](seed-reader-pins.md#before-reporting-a-complete-seed)

**This earlier local run passed all six startup orders. Production remains on hold.** These tests used separate processes on one Apple silicon Mac, generated files and test accounts. They cannot certify live tracker credit or independent machines.

**Ten episodes.** The receiver already had 4 and 9. It fetched the other eight, 393,512 bytes, resumed the same partial file and finished with ten physical files. With the publisher offline, a peer read all 491,890 bytes of the pack. The two existing tracker jobs each served 60 verified reads. The pack reported zero bytes left, zero downloaded through that tracker and no completion event. One wrong byte or a missing episode prevented a pack announcement. When a member had a different episode 9 and a matching alternative was available, we stopped at preview. Only episode 4 matched. The preview received zero bytes and started no tracker session.

**After registration.** We reproduced a stale ordinary update on the previous build by changing an unrequested episode, restoring its modification time and taking the broker offline. The current job sent a stop and no further availability updates. It stayed held through restart. Both original jobs served 11 reads each. A separate five-job check held two damaged jobs and resumed a healthy one after 61 seconds. The two unaffected jobs each served 247 reads. These checks depend on reliable filesystem change times and exclusive managed writes.

**Storage.** In a stopped synthetic pool we removed a protection row without changing the allocation marker. The earlier implementation allowed writes. The new broker holds writes on a damaged v4 journal. In a separate upgrade run the old v3 broker paused a season at 16,384 bytes. The new broker refused writes until we compared both expected entries with a separate snapshot and explicitly approved that test pool. Wrong-pool approval, replay and downgrade failed. After another restart the same file advanced by 16,384 bytes. Removing one future episode's record then held the partial at 32,768 bytes and prevented resealing. The two original readers each completed eight requests. No second physical file appeared for either payload. A separate prefix collision stopped all three receive paths at 16,384 bytes with the seal unchanged and no active writer.

**Membership.** A coordinator slightly ahead of the member can return a fresh lease that starts in the future on every retry. We tested a two-second difference over HTTPS and the [bounded wait](mycelium-profile-renewal.md#member) for leases and permits. This is one reproducible failure mode. The cause on the remote machines remains unconfirmed. On an unaccelerated clock with a local mailbox, two members both renewed after 61 seconds and again 59 seconds later. Recovery after a mailbox refusal took 16 seconds. The 49,194-byte transfer resumed in place and replay received zero. Both original tracker jobs served 764 verified reads each. The exercise used test epoch keys.

**Recognition.** A helper passed all three episodes of a different season to a third member with the publisher offline. The helper kept three files, served two tracker jobs and earned one thousandth of a practice point for 54 seconds of service on episode 2. Only that episode had two witnesses. The whole season earned zero seconds. Reversal and appeal restored exactly the original 54 seconds. Replay issued nothing extra.

**Coverage.** The focused run passed 560 Rust tests and 84 Python tests. Standard runs ignored 16 Rust lab cases and skipped one Python check. Strict Clippy passed on the selected targets. The Monarr test build with default features disabled reported 14 warnings. The Linux binaries were cross-compiled and fingerprinted. The remaining [live gates](#live-acceptance-in-order) include executing them on separate machines.

## Tracker integrity after a pause

[January 1 results and program fingerprints](mycelium-local-tracker-integrity.json) · [Five-job rehearsal](../../scripts/verify_mycelium_tracker_integrity.py) · [Recovery procedure](seed-reader-pins.md#recovering-after-a-tracker-wait) · [Package options](../../scripts/release/mycelium_bundle.md)

**The prior build kept two damaged test files marked verified.** During a real-time HTTP 429 wait, changing one byte of the final piece caused a stale availability update when the wait ended. Separately, a fresh pack proof failed on a changed file while the active registration still reported success. No peer requested the damaged pieces during these checks.

The final unsigned Mac packages passed the same test with five jobs, four files and five local tracker services. The damaged paused job made no further announcement. The damaged proof job withdrew. Both remained held after a forced restart. Repair and recheck alone sent no new announcements. A healthy job resumed with the same identity after 61.051 seconds. Two other peers each completed 248 verified reads of one unchanged file. All original file identities survived.

In a separate run, MonarrBT restarted four times. The test tracker saw the first retry after 61.097 seconds and none after opt-out. The second tracker served 494 verified reads across five processes. Both package runs checked all six startup orders against the same executable hashes. The [season case](#checking-a-pack-before-downloading) still fetched eight files, reused two and delivered all ten. The storage exercise kept an existing episode and its two readers active while the competing transfer stopped at 16,384 bytes, before recreating the 32,768-byte episode.

In the [second season run](../../scripts/verify_mycelium_season_pack.py), the sender had the exact release but the local episode 9 differed by one byte. Both the inventory and tracker-specific preview identified only 49,189 reusable bytes. The remaining nine files totaled 442,701 bytes. We chose to stop at preview. Both original jobs served eight fresh reads apiece, with two physical files, no registration, zero pack announcements and zero bytes received. Executing a request for the other edition could store two different versions of episode 9.

Two generated members each renewed twice on a real clock through a local HTTPS mailbox. The first renewals took 60 and 61 seconds, the next took 60 seconds each. Automatic recovery from a refusal took 16 seconds. The transfer resumed in place, finished with 49,194 bytes and transferred zero on replay. Two tracker jobs sharing one object each served 762 verified reads. This exercise used operator-provisioned epoch keys.

In the separate three-episode reward test, a helper received 68,160,547 bytes and served all of them to a third member after the publisher went offline. Both retries transferred zero. Two witnesses checked episode 2. The practice wallet credited the helper 0.001 bonus point once for 55 verified seconds. Reversal removed all 55 seconds and the appeal restored exactly 55. Neither replay nor appeal issued extra points. The whole season earned **zero seconds** because only one file had service evidence. Both original tracker jobs each served 5,187 verified reads.

The focused run passed 545 Rust and 77 Python tests. Sixteen Rust lab cases were ignored in the standard suites. One Python check was skipped on macOS. Strict Clippy passed. Monarr's test build with default features disabled reported 14 unused items. The five Linux programs were cross-compiled and fingerprinted. Execution on Linux, live CAPMail renewal, external tracker accounting and a production reward authority remain open.

### Comparing many complete files

The [broker test](../../crates/monarr-storage/src/payload/store/prefix.rs) uses 100 distinct file lengths inside one potential append. All 100 suffixes match and one earlier byte differs per file. The existing prefix has 262,181 bytes. The test counts bytes requested by the comparison helper for both the writer and the original files. Totals exclude filesystem caching, inventory and the rest of the transfer.

| Byte changed in the prefix | Previous comparison bytes | Current comparison bytes | Reduction |
|---|---:|---:|---:|
| Last byte | 52,441,250 | 3,707,834 | 92.9% |
| First byte | 3,281,850 | 1,856,442 | 43.4% |
| Just before the final 16 KiB | 52,433,850 | 29,631,503 | 43.5% |

The broker checks the first and last parts early and reads the writer once per batch of at most eight candidates. Long identical sections can still require many full reads from the originals. [Interrupted append tests](../../crates/monarr-storage/tests/storage_owner/prefix_races.rs) cover an actual match late in the list, altered bytes on the original inode and a harmless retry. A historical hash alone never rules out a duplicate.

## Checking a pack before downloading

[January 1 test evidence](mycelium-local-season-preflight.json) · [Ten-episode walkthrough](mycelium-season-packs.md) · [Commands](../MYCELIUM_LOCAL_SERVICES.md#check-the-torrent-before-receiving-a-season) · [Packaged rehearsal](../../scripts/release/mycelium_bundle.md)

**A tracker-specific preview now precedes the transfer in `monarr ecosystem season-pack`.** Monarr compares the recipient's torrent with the approved sender's signed file descriptions. Mycelium repeats the ordered comparison before changing storage. MonarrBT independently checks every piece before registration. The existing `season` action still works without a tracker. This is an explicit local workflow. Search ranking, automatic grabs and tracker consent remain separate.

| Check | Observed result |
|---|---|
| v1 pack with two reusable singles | The holder reverified a job with a different name and tracker. Its trusted layout digest matched the recipient's release. A one-block pause transferred 16,384 bytes and created no pack job. Completion brought the total to 393,512 bytes. The exact retry transferred zero. |
| No v1 reference, reordered list, omitted final file or wrong hash | The guarded command refused each before the first download. The aggregate v1 digest alone could not locate the bad byte. |
| v2 and hybrid with one byte changed | The preview identified slot 10 in v2 and slot 9 in the hybrid. Neither transfer started. Both correct layouts reused the same ten files. A hybrid with valid roots and a corrupt final v1 piece failed registration. |
| Change the tracker address or storage identity | The original .torrent digest and pool checks prevented admission. The two original peer connections continued reading. |
| Start seeding after the sender stopped | A separate authorized tracker session reported zero missing, zero downloaded through that tracker and no completion event. The third peer read all 491,890 bytes. Both original single-episode seeds remained available. |
| Download selected files in the embedded engine | A [separate tracker test](../../crates/monarr-bt/tests/private_tracker_release_gate.rs) saw positive bytes left and no completion event. A full download within its own session sent one completion event. |

The [standalone test](../../scripts/verify_mycelium_season_pack.py) and [packaged run](../../scripts/verify_mycelium_coexistence.py) used the same executable hashes. The verified unsigned packages passed all six startup orders. A separate package run honored a tracker pause, resumed after 60.11 seconds and sent zero announcements after withdrawal. Focused suites passed 540 Rust and 77 Python tests. Sixteen Rust lab cases were ignored and one Python check was skipped on macOS. Strict Clippy passed. The Linux builds were cross-compiled and fingerprinted, with execution still pending.

**Limits.** The v1 comparison needs a trusted reference from a separately verified job. A digest supplied by an arbitrary peer cannot establish possession. The test used generated files and independent storage pools on one machine. It observed ten physical files, preserved both original file identities and saw no writes during refusal checks. That observation cannot rule out every transient filesystem operation. External tracker credit, live membership renewal and production rewards remain unverified.

## Season packs and tracker recovery

[January 1 evidence](mycelium-local-tracker-recovery.json) · [Season test](../../scripts/verify_mycelium_season_pack.py) · [Tracker test](../../scripts/mycelium_tracker_wait.py)

**A member who already had episodes 4 and 9 supplied a verified ten-episode pack.** The test used separate local sender and receiver pools and generated equal-length files. Two active tracker jobs each served an existing episode. The pack used different file names and v1 pieces spanning episode boundaries. Monarr and Mycelium fetched episodes 1, 2, 3, 5, 6, 7, 8 and 10. This transferred 393,512 bytes. A retry fetched zero. The two original file identities remained intact and the receiver finished with ten physical files.

With the sender offline, the test explicitly registered and activated the pack in MonarrBT. A third peer read all 491,890 bytes while the two earlier jobs continued serving. The test tracker saw a start with zero left and zero downloaded in this new session, a regular update with the full upload and an acknowledged stop. There was no completed event because this session began with a verified pack. No external tracker awarded credit in this rehearsal.

| Test | Outcome |
|---|---|
| Submit just nine file references | MonarrBT refused the incomplete map. No pack announce. |
| Supply all ten with the wrong byte in the specification for episode 9 | The check failed on a v1 piece. Neither original job stopped. No pack announce. |
| Start a separate member with a different edition of episode 9 | The equal-length file differed by one byte. Preview counted only episode 4 as reusable and showed nine files missing. The test stopped at preview. Both local files stayed intact. |
| Compare a full season with a more popular single | An approved pack with ten seeders beat an otherwise equal approved single with 1,000 seeders. In the catalog, a matching pack survived a one-result limit. A specific episode filter still returned the single. |
| Interrupt an append after bytes reached disk | [Storage](seed-reader-pins.md#when-a-download-would-recreate-a-shorter-file) checked the interval between the committed and visible lengths. It blocked a match among 100 candidate lengths and allowed different content. Two original readers stayed usable. |
| Pause one tracker and restart MonarrBT | The tracker received the next request after 61.101 seconds, 0.630 seconds after the saved deadline. Withdrawing consent during a second wait prevented all subsequent announcements for that job. The other job served 493 verified reads over five running processes. Sharing paused during MonarrBT downtime. |
| Try to acknowledge a reward with a lost, changed or revoked login | The wallet rejected eight faults and retained the original balanced posting. A valid session could acknowledge it. |

All six startup orders passed again. The separate focused suites passed 529 Rust and 77 Python tests. Sixteen Rust lab cases remained excluded and one Python check required Linux. These selections overlap prior runs. Do not add them to earlier totals. Strict Clippy passed for the selected services and Monarr. The rebuilt Linux executables passed header checks only. Release remains on hold for the [live acceptance tests](#live-acceptance-in-order).

## Separate packages and private service records

[January 1 local evidence](mycelium-local-private-progress.json) · [Package assembly and verification](../../scripts/release/mycelium_bundle.md) · [Member progress](mycelium-rewards.md#show-a-member-their-own-progress)

**The release is still on hold.** The following exercises used one Apple silicon Mac, generated files and isolated test identities. The five debug executables in the packages matched the hashes from the local service exercises. The packages are unsigned. The Linux x86-64 build passed compilation and executable header checks. Executing those Linux binaries remains outstanding.

| Exercise | Result |
|---|---|
| Start each product first and last with one storage service | All six permutations passed from the separate package directories. Six pools each retained one physical file under two names, four bindings and no writers at completion. |
| Kill and restart each process once per permutation | Two peers completed 74 verified reads during the 18 interruptions of Monarr, Mycelium or storage. Seeding paused during six MonarrBT interruptions. All 12 saved jobs resumed with fresh tracker identities. Both stops were acknowledged in every run. |
| Request a previously unseen episode that matches a paused download | Both direct and season execution protected the episode across a restart. Preview and a malformed final entry left storage unchanged. A simulated older broker could not resume a partial without the protection operation. |
| Rotate governance during a transfer | The approved roster changed from five witnesses to four. Both members installed matching epoch material before lease half-life. The receiver resumed with 42 bytes left and fetched zero bytes on retry. |
| Keep the roster stable | The unchanged hint triggered zero renewals. Two members rejected rollback when restoring signed state from a prior UTC day. This last test did not require a midnight wait. |
| Use the real timers, restart the member services and interrupt the mailbox | Each member renewed twice. Mailbox access recovered automatically after 15 seconds. Each tracker job recorded 765 successful peer reads and 197 periodic announces. Neither restart produced a duplicate grant. |

**Service and corrections.** The six local service scenarios passed. In one scenario Monarr resumed a season with 34,771 bytes left. In another the original uploader went offline and a helper passed the season to a third member. Each leg transferred 68,160,547 bytes and zero bytes on retry. Three files in the helper's pool had four names and zero extra payload copies at the final inspection. Each tracker job served 5,133 successful reads. Two witnesses checked the middle episode. The wallet posted one thousandth of a practice point exactly once. This confirms service on one episode only.

The member's [private progress view](mycelium-rewards.md#show-a-member-their-own-progress) showed 56 seconds, then zero after a reversal, then 56 again after a confirmed appeal. It refused a modified record, both superseded records, the original positive record after restoration and two revoked sessions. The authority withheld new signed records during both pending orders. Reading progress changed no ledger entries. Public recognition remains outside this exercise.

**Verification.** Across selected suites 792 Rust tests and 77 Python tests passed. Ordinary test runs left 16 Rust lab cases ignored and one Linux-specific Python check skipped on macOS. A fixture needed to close the catalog actor before injecting invalid metadata. Its isolated rerun and the larger unit suite passed. The Monarr test build reported 14 unused items or imports with default features disabled. Strict Clippy passed for the selected services and the Monarr binary.

**Storage limits.** The checks cover verified file identities and one exclusive broker per managed pool. Observed file events, inode checks, journal checks and peer reads complement one another. They cannot prove an absolute guarantee outside the managed writer or rule out every transient filesystem event.

## Automatic recovery and storage protection

[January 1 local test results](mycelium-local-automatic-recovery.json) · [How renewal works](mycelium-profile-renewal.md#renew-a-handoff) · [Storage upgrade](seed-reader-pins.md#when-a-download-would-recreate-a-shorter-file)

**The middle member recovered sharing permission on the same daily key.** The five programs completed all six scenarios with generated profiles, a local mail provider and private loopback trackers on one Mac. The test helper recorded six installed leases with three witness signatures each. The issuer signed seven grants across eight witnessed requests. One request encountered the planned outage. One signed retry still lacked the approved route and left the active reward lease untouched.

| Failure or change | Observed behavior |
|---|---|
| The issuer changed the order of the same two permissions. | Renewal passed. Separate tests rejected duplicate or changed permissions. |
| The issuer went offline, then returned without the downstream route. | The scheduled check renewed membership after 57 seconds. The helper retained reward access. Export was held. |
| The first early repair still lacked approval. | The installed grant stayed unchanged. An immediate second check polled governance without asking for another lease. |
| The issuer restored the original recipient. | A scheduled check restored sharing 60 seconds after the restricted renewal. Revision 2, the daily key, listener and original enrollment stayed the same. A later approval for a different recipient failed to open that route. |
| Two releases began with the same complete episode. | The broker remembered the episode even when its direct reservation failed. The restarted Mycelium service blocked the second release before the duplicate block, then finished all three distinct files in place. |
| A protected identity could not be saved. | An injected database failure left no pending transfer, writer or new payload. A read-only pool declined a missing file without creating a pending transfer. |

**Cross-seeding.** In the local prefix check the partial stayed at 16,384 bytes. Its next block would have recreated a 32,768-byte episode. Both tracker jobs continued serving the original files. In the separate membership recovery run, each job served 490 verified reads and sent 126 periodic announcements. Both trackers acknowledged shutdown. The first writable direct receive already recorded version 3 protection. Subsequent previews, retries and the season request preserved the same storage marker and file identities. This supersedes the earlier expectation of a first upgrade during season execution. [Review the broker compatibility requirement](../MYCELIUM_LOCAL_SERVICES.md#storage-and-failure-behavior) before receiving.

**Transfer and rewards.** Monarr resumed the interrupted season with 34,771 bytes left and downloaded zero on replay. The separate received-season scenario transferred 68,160,547 bytes on each leg. Each replay transferred zero. The wallet confirmed 55 seconds of measured service for the helper and posted one thousandth of a practice point. Four names referred to three physical files in that pool. Replaying a payment or a correction added zero. The test used practice units.

**Tracker delays.** MonarrBT now recognizes plain HTTP 429 or 503 responses beginning with words such as “deferred”. The earlier parser could mistake the first two letters for a tracker dictionary and permanently stop the job. The restart tests checked the requested wait, continued service on an independent tracker and refusal to restart after authorization was withdrawn. Malformed tracker data and explicit refusals still stop the affected job.

**Checks.** 213 Rust tests passed across storage, Mycelium, Monarr and MonarrBT, with 12 ignored in the ordinary Mycelium run. The Python suite passed 64 with one platform skip. Clippy passed with warnings denied for the selected targets. The separate Monarr test build reported 14 unused runtime items or imports with optional features disabled.

**Limits.** The broker guards known file identities under an exclusive writer. External writes and unregistered file boundaries remain outside that guarantee. A directory event monitor can miss events on macOS. The tests also check the pre-write refusal, byte lengths, timestamps, file identifiers and committed journal. The live release decision still requires renewed original members on separate machines and approved external tracker and reward authorities.

## From a received season to a confirmed reward

[Recorded results and executable hashes](mycelium-local-received-reward.json) · [How to repeat the run](mycelium-rewards.md#follow-the-helper-from-receipt-to-reward) · [Transfer checks](../../scripts/mycelium_received_rewards.py)

One member received a season, passed it on and earned a practice reward for serving its second episode. The check followed the same member, profile and files through all three steps. The publisher was a different member. An earlier set of tests had used separate accounts and media to demonstrate delivery and payment.

| First run on December 31 | Observed result |
|---|---|
| A sent the signed season to B | B received 68,160,547 bytes in 33 steps. A went offline. |
| B shared those files with C | C received 68,160,547 bytes in 33 steps. Retrying each transfer fetched zero bytes. Both receiving pools contained three physical files at completion. |
| Two trackers read B's files | The jobs each passed 4,269 peer reads. Each had three successful reads while storage was offline. The trackers accepted 200 and 199 periodic updates and both stops. |
| Monarr imported episode two | The library added a fourth name for the three physical files. The original files kept their identities. Both sharing jobs stayed active through import and restart. |
| Two witnesses sampled episode two | The authority credited 53 seconds on one of three episodes. Full-season credit remained zero. B's reward membership renewed in 60 seconds. |
| B redeemed the claim after renewal | The wallet posted 0.001 practice points. A retry added zero. Reversal removed the payment and 53 seconds. An appeal restored the same payment and exactly 53 seconds. |

**What the payment means.** Two separate witness processes checked the published episode at the beginning and end of the service interval. The test authority accepted that interval. Those two observations cannot establish uninterrupted service for every second in between. The reward certifies neither C's completion nor service of the entire season. The signed hybrid publication and the private tracker jobs describe the same files through different torrent metadata.

**Operational limits.** The helper received fresh reward-only permission on its original lease before measurement. The renewal service then replaced that lease. The exercise preserved attribution through renewal. It did not renew all transfer and reward permissions simultaneously. One Mac hosted the five programs, synthetic issuer, test mailboxes, measurement helper, witnesses and loopback trackers. No live budget or member was used. During each download the driver checked physical file identities at batch boundaries. Watches on an established pool also checked for namespace changes. A system can merge events while an expected file is being created. No conclusion extends to an unmanaged writer or every possible instant on another machine.

**Storage regression check.** The broader run first stopped on a changed storage marker. Running the case separately reproduced it. An ordinary partial had become a season request. Protection of that file advanced the journal generation before the broker refused the next block. The test now compares the marker with the committed version 3 journal and requires the protected entry to match the one open claim. It also checks the same pool ID, marker inode, original files, partial contents and tracker reads. Preview and replay must leave the generation unchanged. In the [isolated retry](mycelium-local-received-reward.json) the partial stayed at 16,384 bytes, below the 32,768 bytes that would have duplicated an existing episode. No storage behavior was relaxed.

**Combined rerun at 23:03 local time.** All six [scenarios](../MYCELIUM_LOCAL_SERVICES.md#check-the-five-programs-together) passed on the same prebuilt executables. They covered the short-file conflict, direct handoff, integration through Monarr, an award using one lease, a renewed standalone wallet and the full received-season test with corrections. In the last scenario both tracker jobs passed 4,182 peer reads apiece. Both stopped with acknowledgment. C received `peer_refused` for the revoked offer and successfully reused the adjacent episode. The check verified the same file identities and storage marker. B again received 0.001 practice points for 53 seconds on episode two. Replay added zero. The [report](mycelium-local-received-reward.json) retains the six completed scenario names and the detailed results for storage and the received season.

The daemon suite passed 146 tests with 12 ignored. The Python suite passed 63 tests with the Linux file notification check skipped on macOS. The scoped Clippy check passed with warnings treated as errors.

## Receiving an episode that is already bound

[Local rehearsal](mycelium-local-bound-handoff.json) · [Run the approved reuse case](../MYCELIUM_LOCAL_SERVICES.md#hand-a-film-and-season-to-a-third-member) · [Journal validation](../../crates/monarr-swarm/src/bin/myceliumd/journal/reuse.rs)

The first episode already belonged to B's local library. A manual bind alone did not authorize a handoff. B accepted a signed offer for the same episode. After checking both the live storage object and the current recipient, Mycelium added the sender and recipient to the signed journal. The original source field, binding signature, owner and physical file stayed unchanged. The transfer list keeps `received=false` for that file. Keep the updated Mycelium version when reopening this journal. Older readers cannot validate the additional evidence.

In the test harness, B reused 66,567 bytes and received 133,852 bytes for the two other episodes. The original publisher went offline. With a separate downstream grant, B served C while continuing to seed on both local trackers. C finished the remaining 34,771 bytes after restart and fetched zero on retry. Both trackers acknowledged shutdown. Four files remained in each pool.

The same scenario ran again with ordinary debug binaries, a separate local test provider and Monarr on C. Both tracker jobs served 21 verified reads apiece, sent six periodic updates each and acknowledged shutdown. The monitored directory showed no extra entries. Monarr preserved the partial file identity, completed exactly the remaining bytes and rejected an export after revocation. Repeating the documented command with a rebuilt helper also passed. None of these checks used external accounts or machines.

The Mycelium daemon suite passed 146 tests with 12 ignored. The Python suite passed 52 tests with one skipped. The [responder tests](../../crates/monarr-swarm/src/bin/myceliumd/responder/bindings.rs) checked the original recipient across lease replacement and refused a different member, issuer, swarm or key. A missing pin or changed receipt stopped the proof. A successful handoff alone earns no credit. That particular reuse test used different fixtures from the payment exercise. The [received-season run](#from-a-received-season-to-a-confirmed-reward) covers payment on a newly received episode.

## Restart and cross-seed protection

[Recorded local checks](mycelium-local-restart-protection.json) · [Storage recovery](seed-reader-pins.md) · [Tracker restart permission](../../crates/monarr-bt/README.md#optional-restart-permission)

Four programs ran on one Mac. The receivers read a generated file through two loopback trackers. Monarr reused the file under a library name and Mycelium kept its verified binding. The executable identities were unchanged throughout the test.

| Interruption | What the independent clients observed |
|---|---|
| Stop storage for 70.154 seconds | Each tracker job served 271 verified reads. Existing readers continued. A new library import was refused. |
| Restart MonarrBT with storage still missing for 70.057 seconds | Both jobs waited without announcing. After the correct broker became healthy, both served fresh peers in 2.632 seconds. Each had a new peer identity. |
| Import again, then stop both trackers | The same one physical file and two names remained, with four bindings and no writers. Both trackers acknowledged shutdown. A fresh start had zero saved grants. |

The programs ran once with `--help` before the exercise. Cold executable launch delays on a busy Mac are a separate issue. The monitored folder showed no extra files. These measurements do not certify every possible filesystem transition or a cross-machine deployment.

### Related restart and storage tests

The final serial runs passed 451 tests. These comprised 350 MonarrBT tests, 93 storage tests and eight Mycelium service tests. A further 12 selected checks passed with public discovery enabled, including two magnet cases. The second group overlaps the first. Strict Clippy, the Linux cross-build and the Linux full-feature check passed. The Linux executables have yet to run on the intended machines.

- Delaying one healthy check left the other tracker available. Withdrawing permission cancelled 30 pending starts before the delayed check completed. Local verification could still finish. Separate exercises filled all 32 local peer slots and stalled two raw reads.
- The [ordered season test](../../crates/monarr-swarm/tests/myceliumd.rs) paused the first file at exactly the size and contents of the next. The original order resumed safely. Reversing the order was held. Retrying the completed season fetched zero bytes.
- The [storage tests](../../crates/monarr-storage/tests/storage_owner/season_identities.rs) checked batch rejection, preservation across restart and recovery with a stale journal. The [native engine tests](../../crates/monarr-bt/src/tests/shared_paths.rs) checked conflicting imports, moves, renames, removal and a contradictory writer restored from old state.

Earlier parallel runs missed process startup deadlines. The in-process broker fixture also raced a closing database worker. It now waits for the prior owner to release the journal. The final reruns used one test thread per suite and previously launched executables. No startup threshold was relaxed. Keep cold machine boot on the release checklist.

## Correcting one confirmed reward

[Rehearsal results](mycelium-local-corrections.json) · [Operator procedure](mycelium-rewards.md#correct-an-acknowledged-award) · [Independent test checks](../../scripts/mycelium_correction_checks.py)

On one Mac, two witnesses observed service of the middle episode of a three-file season. The signed, capped award posted one thousandth of a practice point. The authority had no unused budget. The reviewer and budget authority then approved a reversal and an appeal. The member authenticated six times through a local test provider during these two actions.

| Stage | Practice credit in the wallet | Eligible seconds | Eligible episodes |
|---|---:|---:|---:|
| Original confirmed | 0.001 | 54 | 1 of 3 |
| Reversal ordered, before wallet action | 0.001 | 0 | 0 of 3 |
| Reversal confirmed | 0 | 0 | 0 of 3 |
| Appeal approved, before wallet action | 0 | 0 | 0 of 3 |
| Restoration confirmed | 0.001 | 54 | 1 of 3 |

Each order and each confirmation was deliberately lost once and recovered. Changed decisions, orders and confirmations failed. Two attempts after losing mailbox access failed. No extra points were created. The original gross commitment and full-season coverage stayed unchanged. A signed profile receipt is an assertion by the holder of that key. The rehearsal separately checked the stopped wallet's accounting records, including committed entries in its write-ahead log.

Both tracker jobs served 2,982 verified reads each. Each rose from 2,883 at original reconciliation to 2,922 after reversal and 2,967 after restoration. Monarr reused one physical episode under a second name. The monitored pool retained three physical files and no active writers at those checkpoints. This does not establish a universal guarantee about unobserved directories or other writers.

The focused suite passed 370 Rust tests with 16 ignored and 52 Python tests with one Linux-only skip. Strict Clippy and the Linux cross-build passed. The two discarded attempts and their causes are recorded with the results. Live trust, independent multi-host confirmation, participant refusal, whole-journal rollback and real spending remain outside this rehearsal.

## Automatic publication by separate witnesses

[Operator instructions](mycelium-epoch-publisher.md) · [Measured results for both routes](mycelium-local-epoch-publisher.json) · [Independent witness exercise](../../scripts/mycelium_daily_quorum.py)

Three separate signer processes generated a common key using the existing two-round exchange. A fourth process coordinated publication without any long-term signing key. Each of the four supplied its own local file to two independent member roles. Each member still needed a signed request, three approvals for its particular lease and key, a profile permit and CAPMail authentication. The test service created the identities and pinned TLS configuration in a disposable local environment.

| Stage | Observed result |
|---|---|
| One signer withheld approval | Two available approvals were insufficient. The preflight wrote no decision. Neither member could renew despite working test mailboxes. |
| Third operator joined later | The new authorization started after the first unsuccessful request. All four daily files agreed in 12.90 s. Both members installed the same key with distinct leases in 59.76 s from that approval. |
| Explicitly authorize a higher revision | All four files agreed in 13.06 s. Both members installed the replacement in 59.60 s from authorization. Their enrollment and member policies stayed unchanged. Across both rounds the exercise observed four leases and twelve member key signatures. |
| Original source offline | After the second rotation the recipient resumed episode three from the middle member, receiving 34,771 bytes. Repeating the operation transferred zero. The same three physical files remained in each active managed pool. |
| Keep two trackers running | Each job served 701 verified reads, reported 182 periodic announces and acknowledged shutdown. The monitored source reported no extra directory entries. |
| Restart publisher and a signer after publication | A fresh single attempt returned the same decision. File identities and modification times of all four dated files were unchanged. |

**Failure cases.** The daily publisher waits for overlapping authorization windows before it records a new time. It checks authorization again before replacing a dated file. A witness that loses its ephemeral keys after signing a summary and before recording its derived key holds the revision. It needs a newly approved higher revision that day or a valid next day. Completed decisions survive restart. The operator must preserve the publisher and signer journals.

**Verification.** All 25 renewal service tests passed. These included controlled clocks across four days and rejection on expiry, duplicate and changed proofs, clock differences, restart after a vote, cancellation before rename and attempts to substitute an inline schedule for the shared directory. Across the Mycelium library and the two binaries 362 tests passed, including those 25, with 16 ignored. The related Python checks passed 52 tests with one Linux-only skip. Strict Clippy, cross-compilation and the Linux full-feature check passed.

**Compatibility.** Repeating the exercise on the same executables with supplied daily files passed. The two measured installation times were 60.24 and 58.75 seconds. Each job served 700 verified reads. The file identities stayed the same, and the retry fetched zero bytes.

**Limits.** This exercised two revisions on one UTC day on one Mac. The four-day test advanced injected clocks. The [earlier midnight exercise](mycelium-local-handoff-renewal.json) used prepared material. Neither establishes that the real signer operators can generate and deploy a fresh key across a live UTC boundary. The tests used local accounts and trackers, generated payloads and no reward settlement. File observations cover managed paths and intervals on this machine. The [production checklist](#live-acceptance-in-order) remains open.

## Late delivery of a daily key

[Redacted measurements and executable hashes](mycelium-local-daily.json) · [Dated authority files](mycelium-renewal.md#use-dated-epoch-files) · [Repeat the exercise](mycelium-profile-renewal.md#verify-late-delivery)

Two ordinary Mycelium services polled temporary CAPMail providers on one Mac. Each had its own coordinator, three witnesses and a profile issuer. We withheld today's key from every coordinator and witness, while leaving a valid file for tomorrow. The policy, member credentials, listeners and authority processes stayed in place during recovery.

| Stage | Observed result |
|---|---|
| Establish the source | An initial attempt to start a handoff with only local files lacked the signed receipts. The test now transfers three episodes from the original member first. That member shuts down. The receiver changes once to its approved export role before the timed checks. |
| Missing current key | Both members could check mail. The renewal requests stopped at the quorum step. Neither obtained a new lease from tomorrow's key. |
| Approved material arrives | Both members obtained new leases and the same approved key in 59.75 seconds. The recipient paused partway through episode three. |
| Replacement on the same UTC day | Both renewed again within 59.77 seconds. The four leases had twelve observed key signatures in total. The clients needed no manual sign-in or restart during recovery. |
| Finish without recreating files | The last 34,771 bytes arrived over the original route. A retry fetched zero. The same three physical files remained in each pool. The observer saw no extra directory entries in the monitored source or during destination resume. |
| Cross-seeding | Each tracker job served 700 verified reads, reported 182 periodic updates and acknowledged shutdown. Both continued serving across the missing-key interval. |

The focused Rust run passed 349 tests with 16 ignored. A separate [test using controlled dates](../../crates/monarr-swarm/src/control/renewal/issuance/tests/daily.rs) exercised four UTC days under one unchanged authorization and refused the fifth after expiry. Another check rejected a changed or removed file during approval. Strict Clippy, Linux compilation and the full-feature check passed.

**Limits.** The fixture supplied approved material separately to each service. The new selector does not create quorum authority or distribute secrets between hosts. The two measured changes happened on one UTC day. The [earlier midnight exercise](mycelium-local-handoff-renewal.json) used inline slots. These tests used local trackers, generated episodes and test accounts. No reward was issued in this exercise. Real enrollment, independent key publication, Linux operation and [live acceptance](#live-acceptance-in-order) remain open.

## Private offers and service time

[Local test results and executable hashes](mycelium-local-member-offers.json) · [Browse offers](mycelium-rewards.md#browse-delivered-offers) · [Check progress](mycelium-rewards.md#check-service-ribbon-progress)

Five exercises ran on one Mac using the same five programs and test helper. The accounts, generated files, mail providers, trackers and points were for testing. We kept production on hold.

| Question | What the programs did |
|---|---|
| Can Monarr show what a member agreed to? | Monarr displayed the accepted offer through a responder with no transfer peer. The old offer disappeared on renewal. Unavailable or revoked access held the list. The wallet could still acknowledge earlier service. |
| Can reading an offer sign it? | The terminal discarded an unfinished confirmation on browsing. A separate API test listed two pages without replacing an explicit review. Altered documents stayed hidden. Monarr received no confirmation token. |
| What did the helper earn? | Two independent witnesses checked one episode 57 seconds apart. The standalone wallet credited one thousandth of a practice point. Four wallet launches and five ledger checks included a refused posting and a retry that added zero. |
| When did the time count? | The operator saw one pending interval and zero eligible seconds. Once the profile acknowledged the posting, the same report showed 57 seconds and zero pending. Neither service threshold was reached. An unknown claim, damaged acknowledgment, changed end time, replaced claim and missing funding record all failed closed. |
| Did the trackers keep working? | During this reward test each job served 2,727 verified reads. Both jobs served requests across episode boundaries and acknowledged shutdown. The three episodes stayed in three files, including after Monarr added the library link. |
| Could a new download create a temporary duplicate? | The short-file test stopped at 16 KiB, before a second copy of the complete 32 KiB file could exist. Both trackers kept serving. The two handoffs each resumed the last 34,771 bytes and fetched zero on retry. Four physical media files remained per member. |

A separate test on the same executables checked an earlier consent format. The wallet still honored 35 seconds of reviewed work once. Because the member had signed the offer without binding it to this authority, the report separated that interval from ribbon progress. That conservative rule is a design choice pending review.

**Checks.** The focused Rust runs passed 351 Mycelium tests and three Monarr tests. Eighteen Rust cases were ignored in the standard run. The Mac linker warned about possible exception handling performance for the large Monarr test executable. The [earlier isolated storage run](#preventing-a-temporary-copy) covered another 86 tests. Of 53 Python tests, 52 passed and one required Linux. The focused Mycelium Clippy run passed with warnings denied. All five Linux programs compiled and the full-feature compilation check passed.

**Limits.** The issuer supplied the historical holder count. This exercise cannot substantiate current swarm health. The private statement is an operator report on acknowledged service, with no public honors or rankings. The file observer covered the managed test folders. It cannot certify every filesystem or independent writer. The [live checklist](#live-acceptance-in-order) remains open.

## Preventing a temporary copy

[Five local exercises and executable hashes](mycelium-local-prefix-sessions.json) · [Storage limits](seed-reader-pins.md#when-a-download-would-recreate-a-shorter-file) · [Reward login history](mycelium-rewards.md#lease-changes-and-older-evidence) · [How to repeat](../MYCELIUM_LOCAL_SERVICES.md#check-the-five-programs-together) · [December 31 recap](mycelium-dec31-recap.md)

**A partial download stayed at 16 KiB while both original jobs kept serving.** The next block of a 49,189-byte release would have completed a second copy of an existing 32 KiB episode. Mycelium refused it. I stopped the receiver abruptly and restarted it. Monarr then refused both a single-file retry and a season retry with the duplicate warning. Both previews downloaded zero bytes. The two complete episodes and one partial kept their original file identities. The partial kept its bytes and modification times. No writer remained. Each tracker job served nine verified reads during the exercise, including requests while Mycelium was offline.

The driver checked the hashes of five programs and the test helper before and after each exercise. All names, member accounts, tracker endpoints, witness teams and points were for testing. Both trackers acknowledged shutdown in every exercise.

| Further exercise | Result |
|---|---|
| Direct handoff | With A offline, C finished from B after a restart. Each tracker job served 16 verified reads. |
| Handoff with Monarr | B recovered permission automatically 57 seconds after an induced failure. Each tracker job served 257 verified reads and reported 67 periodic updates. In both handoffs C fetched 34,771 remaining bytes and zero on replay. Each member retained four physical media files. |
| Same membership throughout | Two observations 24 seconds apart covered one episode. The wallet ran inside the test process. Each tracker job served 780 verified reads including 520 spanning an episode boundary. |
| Renewed before payment | Two observations 56 seconds apart covered one episode. The standalone wallet refused a payment after loss of access. Four wallet launches and five ledger checks verified the final result. Each tracker job served 2,757 verified reads. |

Each reward exercise booked one thousandth of a practice point for its own helper, with no pending balance and zero additional credit on retry. The transfer exercises awarded nothing. Separate checks rejected missing, mismatched and late reward logins. A fresh login could acknowledge a past posting without recreating evidence for another claim.

**Test reliability.** The first storage run had 15 startup timeouts and one failed refusal check. The refusal test assumed that any process still running after about five seconds had accepted ownership. It did not establish that the service was listening. Launching the storage program with `--help` took 11.51 seconds during other builds. After the builds finished, that command took 0.53 seconds. All 86 storage tests passed in isolation, including the refusal test, without changing their deadlines. This leaves cold startup under load to measure.

The focused Mycelium run passed 342 tests with 18 ignored. The Python checks passed 51 tests with one Linux-only skip. The scoped Clippy run passed with warnings denied. The Linux build and full-feature compilation check passed.

**Scope.** These programs ran on one Mac. The broker must control writes to each managed pool. File notifications can coalesce. A legitimate longer edition that begins with an existing file can remain on hold. Keep the existing seeds intact. Live CAPMail, authorized trackers, actual membership authorities, Linux runtime testing and the [operational release checks](#live-acceptance-in-order) remain open.

## Standalone programs on one Mac

[Local results and commands](mycelium-local-binary-services.json) · [Run the five programs](../MYCELIUM_LOCAL_SERVICES.md#check-the-five-programs-together) · [Private CAPMail gateway](../../crates/monarr-swarm/README.md#authenticate-the-member) · [Wallet checks](mycelium-rewards.md#rehearse-locally)

**Ordinary Mycelium processes transferred files and settled a separate practice award.** One Mac ran the local debug programs. A test executable created disposable profiles and provided separate HTTPS mailboxes. The ordinary member services used the same mailbox checks as a normal login. These exercises involved no live accounts, external tracker, production authority or spendable credit.

### Combined check

The [combined driver](../../scripts/verify_mycelium_services.py) ran the three scenarios below in sequence. It verified that the five programs and the test helper had the same hashes before and after each exercise. Every scenario started with fresh accounts, directories and permissions. The reward exercise measured a separate episode. Neither handoff earned that payment.

| Scenario | Observations |
|---|---|
| Direct Mycelium | The original sender went offline. The replacement served from the same pool. Both tracker jobs served 16 verified reads each and sent five periodic updates each. |
| Monarr and automatic renewal | The middle member recovered automatically 58 seconds after an induced issuer failure. Five leases were observed with three signatures per installed key. A signed permission naming the wrong recipient stopped sharing. Restoring the recipient allowed recovery. Withdrawing permission then blocked the existing export. Both tracker jobs served 258 verified reads each, with 67 periodic updates each. |
| Recovery in both handoffs | Each recipient restarted with 34,771 bytes left and fetched exactly that amount. Preview and replay downloaded zero. Each pool held four physical files. The monitored middle directories showed no changes. Original tracker jobs continued while the Mycelium download paused. |
| Measured service and wallet | Observations were 56 seconds apart. The member renewed at 60 seconds. A denied login prevented posting. One authorized credit of one thousandth of a practice point was acknowledged, with no second payment on replay. The recorded maximum applied only to the middle episode. The two jobs served 2,916 reads each including three each during storage downtime. Their trackers received 151 and 148 periodic updates. Sixteen checkpoints found three physical files and no writers. |

Both trackers acknowledged shutdown in every exercise. This same-day run does not repeat the [earlier midnight exercise](#renewing-the-middle-member).

### Individual checks

| Test | Result |
|---|---|
| Mailbox selection | Three profiles each refused a wrong TLS certificate, a mismatched discovery key and a different mailbox. The discovery key mismatch stopped before either authenticated folder call. All three correct logins passed. |
| Handoff through Monarr | A went offline. B used the same signed identity and files to serve C under a separate grant. C and its storage service restarted. Monarr verified the paired member, previewed zero bytes of traffic, fetched exactly 34,771 missing bytes and replayed with zero bytes. Revoking the final grant blocked a subsequent attempt. Four verified files retained their identities per pool on recovery. |
| Concurrent cross-seeding | Each MonarrBT job served 19 verified reads and sent five periodic updates. Both local trackers acknowledged shutdown. The middle member's monitored pool showed no directory changes. No writer remained. |
| Separate reward measurement | The witness observations of the middle episode were 55 seconds apart. The member renewed at 60 seconds. Two thousandths of a practice point were earned before applying the agreed limit of one thousandth. One episode had evidence. Whole-season credit stayed zero. |
| Ordinary wallet | Four launches and five stopped-wallet checks covered the opening balance, preview and refused post, authorized post, replay and acknowledgment. One transaction credited the original member after renewal. Its matching debit, signed acknowledgment and empty pending list survived reconciliation. |
| Storage during rewards | Both jobs served 3,027 verified reads each, including three during the storage outage. They sent 147 and 145 periodic announcements and both stops were acknowledged. All 16 checkpoints kept three physical files. Monarr added a fourth name by hard link. No unexpected directory change was observed. |

The focused Rust run passed 340 tests with 18 ignored. The strict lint check passed. Python passed 45 tests with one Linux-only skip. The Linux compilation check covered all five programs. Runtime testing on Linux remains open.

**Reliability and scope.** An earlier run stopped at the first wallet preview. A concurrent build replaced executables mid-run and the original assertion omitted the refusal code. The cause remains unconfirmed. The subsequent individual wallet run checked identical executable hashes before and after, with the original award deadlines. Diagnostics now record only a restricted error category and remaining time. Changes to mailbox trust take effect on refresh or expiry. The test measurement process still uses synthetic observers and membership authorities. The directory watcher covers the tested paths and macOS can combine events. See the [outstanding live checks](#live-acceptance-in-order).

## Renewing the middle member

[Local results and commands](mycelium-local-handoff-renewal.json) · [Automatic renewal setup](mycelium-profile-renewal.md#renew-a-handoff) · [Run the checks](../MYCELIUM_LOCAL_SERVICES.md#hand-a-film-and-season-to-a-third-member) · [Plain-English status](mycelium-status.md)

**A member can now renew permission to help the same recipient.** A sent a film and three episodes to B and then went offline. B switched from receiving to serving C with the original profile and storage. MonarrBT kept both tracker jobs running. An issuer can sign an additional export permit with each new receive permit. B must have approved that exact route locally. The two permissions share a deadline and neither extends a file grant.

| Test | Result |
|---|---|
| Offline approval, no automatic worker | The original handoff still worked. Each tracker job served 15 verified reads and sent four periodic updates. |
| Issuer outage | The first run recovered in 57 seconds from the failed check. The expanded run recovered in 58 seconds. An operator triggered the failed check. After issuer recovery B's normal timer replaced the still-valid grant without a manual login. |
| Wrong recipient | With the same issuer, listener and member, a correctly signed renewal named another recipient. B stayed authenticated and the service refused to share. Restoring the original recipient let C preview the same remaining bytes. The local approval stayed unchanged. |
| Withdrawal | Removing the extra permission at the issuer and activating a fresh lease stopped an existing export. B could still reopen its original receive configuration. A stayed offline. |
| Expanded run | Three witnesses signed each of five installed keys. The operator triggered the recipient changes and withdrawal. Each tracker job served 251 verified reads and sent 65 periodic updates. Both trackers acknowledged shutdown. |
| UTC midnight, 31 December 2026 to 1 January 2027 | B and C installed fresh leases, the same new epoch key and fresh paired permits during the first second of the UTC day. B also received a new handoff permit. Both workers recorded an installation offset of zero whole seconds. There were no observed failed passes or manual logins after the boundary. Each tracker job served 2,993 verified reads and sent 769 periodic updates. Both trackers acknowledged shutdown. |

The [midnight test](../../scripts/mycelium_handoff_midnight.py) started its wait 766 seconds before the real day change. The authorities already held both approved days. B and C kept their original membership identities, and B kept its listener. C's initial enrollment was established before midnight. The test checked the same remaining byte count on either side of midnight before forcing the receiver restart. A timestamp accurate to one second cannot measure a shorter authorization gap. This proves retrieval of a prepared key across one boundary. The authorities still need a supply of approved future keys.

In each run C paused with **34,771 bytes left**. After restarting C and its storage service, C received exactly the missing bytes. Retrying the film and season received zero additional payload bytes. Each of three pools ended with four physical files. Destination file identities survived recovery. The watcher recorded no changes to B's payload directory during the switch. New allocations on initial receipt were expected.

**Scope.** The scheduled tests use the service loop in a test executable, synthetic HTTPS mailboxes, temporary test members and local issuer and witness processes. MonarrBT and storage run as separate applications. These tests exercise a paused Mycelium transfer alongside active cross-seeding. They cannot establish uninterrupted Mycelium traffic, independent operators or every filesystem write. macOS can combine directory events. No live CAPMail credentials, external trackers or payments took part.

The focused suite passed 338 Rust tests with 15 ignored. Strict Clippy passed for the selected targets. The Python checks passed 41 tests with one Linux-only skip. The five Linux binaries passed compiler checks. Keep production on hold pending [live acceptance](#live-acceptance-in-order).

## Passing a season to another member

[Local results and commands](mycelium-local-handoff.json) · [Repeat the exercise](../MYCELIUM_LOCAL_SERVICES.md#hand-a-film-and-season-to-a-third-member) · [Operator guide](../../crates/monarr-swarm/README.md#hand-a-verified-receipt-to-a-new-member)

**The original member went offline. The second member served a third from the same account and files.** This [exercise](../../scripts/verify_mycelium_handoff.py) used three temporary members on one Mac. Mycelium ran its service loop in separate test processes with synthetic HTTPS mailboxes. The offline issuer signed four directional approvals. Each member had its own storage broker. The middle member kept its identity, lease, profile, pool and four verified receipts across a switch to a separately approved listener.

| Check | What happened |
|---|---|
| Loss of the original sender | We killed the publisher and its broker after the middle member had received one film and three episodes. The middle member served all four files without the publisher. It later reopened the original receive settings. The grants to the third member were inactive on that route. |
| Permission checks | A receive approval supplied in place of the new export approval and a forged signature both blocked delivery. A bad final episode grant stopped a new season before allocation. A synthetic mailbox denial prevented progress on the partial season. A revoked file grant stopped a repeat request. |
| Recovery | We restored approval and killed the third member and its storage service during the last episode. After restarting both, it needed exactly 34,771 more bytes. The four files retained their identities. Repeating the film and the season transferred zero payload bytes. |
| Existing cross-seeds | Each of two local tracker jobs served all 13 pieces and 15 further verified reads, including pieces spanning episode boundaries. Both were still serving across nine checkpoints. Each tracker saw startup, four periodic updates and acknowledged shutdown. |
| Physical storage | Four physical files remained per pool. Ten references on the middle member pointed to its four files. There were no unexpected folder changes there, no new allocation during the third member’s recovery and no remaining writers. |

The first run incorrectly required the allocation record to stay unchanged during initial downloads. The storage service deliberately [changes its generation before allocating a file](../../crates/monarr-storage/src/payload/store/writer.rs). The corrected test checks the pool identity from the start, requires a generation change on initial receipt and checks the entire record after recovery. Two terminal tests timed out during concurrent builds and passed alone. The focused Rust rerun passed 324 tests with 15 ignored. Strict linting and five Linux compilation checks passed. The Python checks passed 41 tests with one platform skip.

**Release remains on hold.** These tests cover specific storage paths. macOS may combine events. The [restart test](../../crates/monarr-swarm/src/bin/myceliumd/pair_handoff_tests.rs) separately checks that a previously bound listener with automatic renewal can reopen during an outage while withholding transfers. This run used offline approvals. The [renewal exercise](#renewing-the-middle-member) covers automatic delivery for an approved recipient. No live account, external tracker, independently operated host or payment took part in the handoff.

## Member approval and funding receipt

[Local results and commands](mycelium-local-member-consent.json) · [Review an offer](mycelium-rewards.md#review-an-offer-and-confirm-the-maximum) · [Plain-English status](mycelium-status.md)

**A helper can see the most they can earn before agreeing.** The [issuer](../../crates/monarr-swarm/src/bin/myceliumd/review/offer.rs) and [member](../../crates/monarr-swarm/src/bin/myceliumd/rewards/consent.rs) sign separate decisions. The member verifies a third signature from the funding authority. Reviewing terms, accepting them and checking the receipt grant no transfer permission and post no rewards. The member's public nickname plays no role.

| Exercise | What happened |
|---|---|
| [Individual and shared offers](../../crates/monarr-swarm/tests/reward_checks/coordinator/strict/member_offer.rs) | Separate directories held each role's key. Two individual offers committed 76 units with zero issued. A shared offer requested 38, committed 19 after fresh approval and issued zero. The member rejected a nomination, changed terms, a changed login, a lost session after restart and a different receipt. All three wallet audits found zero entries. |
| [Interactive panel](../../scripts/test_mycelium_offer_panel.py) | The built terminal client used a simulated service socket. It displayed the second of three files, a 167-unit hourly rate and a one-unit cap. A different slot, intervening status command or piped input could not submit consent. An immediate matching confirmation reached the test socket. |
| Member commands against the running local service | A test issuer requested eight units. The member reviewed and accepted a maximum of one. An altered policy, blind confirmation, changed authority settings, superseded preview, missing receipt and three altered receipts were refused. Retrying left the original acceptance intact and all three transfer records unchanged. |
| Witnesses, renewal and wallet | The two observations were 53 seconds apart. The service earned two thousandths of a practice point before the agreed limit reduced the reward to one thousandth. The same member renewed after 60 seconds. One credit matched one debit, one claim was acknowledged and none remained pending. Two wallet restarts added zero. One episode had evidence, so whole-season acknowledgment stayed at zero seconds. |
| Monarr, MonarrBT and storage | Both local trackers acknowledged shutdown. Each job served 2,979 verified reads, including three during the storage outage. Job A made 141 periodic announcements and job B made 139. All 14 checkpoints retained three physical files with zero writers. Monarr added a library name by hard link. The monitor observed no unexpected directory change. |

The three initial audits tried to open an exclusive database while a test login still held it. Releasing the login before the read-only audit fixed the test setup. The focused rerun passed 318 Rust tests with 14 ignored. Strict linting passed for the selected targets. The Python checks passed 41 tests with one Linux-only skip. Five Linux programs passed compilation checks.

**Limits.** These were separate exercises on one Mac with synthetic identities and a practice budget. The application run automated the choices. No human decision, external tracker, independent host, production funds or live membership was tested. The issuer still selects participants. Two observations cannot establish continuous uptime or editorial quality. The monitor covers the tested storage paths and macOS can combine events. Keep production on hold.

## Sharing a limited budget

[Local results and reproduction commands](mycelium-local-batch-funding.json) · [Private funding guide](mycelium-rewards.md#divide-a-limited-budget-among-volunteers) · [Plain-English status](mycelium-status.md)

**Two separate exercises tested fairness and delivery.** In the [multi-member tests](../../crates/monarr-swarm/tests/reward_checks/coordinator/strict/batch.rs) two equal requests shared a five-unit daily budget. They received maximums of three and two, then two and three on a new day after restart. Reversing the inputs gave identical terms. A different group could take a turn between two one-unit decisions without changing the tied pair’s turn. A double-length request shared five units with a shorter request in a three-to-two split. Replacing an approval, withholding one, altering the journal and interrupting the final write all prevented new commitments. The [allocator checks](../../crates/monarr-swarm/src/rewards/allocation/funding/batch/tests.rs) also covered 512 sets of simultaneous ceilings and splitting one member’s demand across episode rows.

**One member then ran through the applications on one Mac.** The test issuer proposed eight thousandths of a practice point. Only one thousandth was available. A keyless planning step left the budget untouched. The test issuer and member signed the smaller maximum. A lost commitment was recovered before measurement. The original nomination, changed maximum and a switch to the single-offer path could not substitute for consent.

| Observation | Result |
|---|---|
| Witnesses checked the middle episode 53 seconds apart | The rate of 167 milli-BP per hour would pay two milli-BP. The signed limit reduced this to one. The other two files earned nothing. Whole-season credit remained zero. |
| Membership renewal after 60 seconds, delivery and two wallet restarts | One matching debit and credit, one acknowledged claim, nothing pending, no second payment. |
| Two MonarrBT tracker jobs | Each served 2,877 verified reads including three during the storage outage. The loopback trackers saw 140 and 138 periodic announcements and acknowledged both stops. |
| Monarr import and storage restart | All 14 checkpoints kept three physical files and zero writers. The library added one name. The original identity and contents were preserved. No monitored directory changes indicated a temporary duplicate. macOS can combine events. |

Focused checks passed 194 library, 106 daemon and five transfer tests. Fourteen cases were ignored in the standard run. The application rehearsal ran its helpers separately. The private plan publication test first ran without the required asynchronous runtime and passed after correcting the test setup. Strict linting passed. Python passed 39 checks with one Linux-only skip. Five Linux executables passed compilation checks. The issuer still selects participants. Human consent, live roster and health checks, external announcements, real budget backing and recovery after a full journal rollback need separate evidence.

## Funding before service

[Results and reproduction commands](mycelium-local-advance-funding.json) · [Funding guide](mycelium-rewards.md#fund-an-offer-before-service) · [Capacity and concurrency tests](../../crates/monarr-swarm/src/rewards/allocation/funding/book/limits/tests.rs)

One Mac ran the separate member, issuer, budget, observer and renewal processes with a generated season, test mailbox and two local trackers. Each unit below is **one thousandth of a practice point**. The member checked the signed commitment against the original key before the first witness job. Preview, an altered rate and a substituted signature created zero commitments. A retry returned the identical commitment.

| Stage | Dedicated fund | Still held for service | Issued | Available for offers |
|---|---:|---:|---:|---:|
| Before measurement | 100 | 8 | 0 | 92 |
| After a reviewed 32-second interval | 100 | 7 | 1 | 92 |
| After wallet restart, retry and acknowledgment | 100 | 7 | 1 | 92 |

The authority recorded one confirmed delivery and no undelivered claims. The seven units remaining are service capacity. One episode had evidence, giving zero whole-season seconds. The same member renewed after 60 seconds, and two wallet restarts added zero to the award. The two tracker jobs each served 2,424 verified reads, including three during the storage outage. Their trackers saw 118 and 116 periodic updates and acknowledged both stops. Across 14 checkpoints three physical files retained their identities and contents, and Monarr added one library name. The monitored seed directories showed no unexpected change. macOS may combine events.

**Separate tests** covered competing writers for the last 912 units, a missing commitment after reopening the database, the first zero-credit interval before midnight, a later qualification, a protected recovery followed by a stop, a stale receipt and a reviewed award with no hold. The sliding seven-day check matched 128 deterministic comparisons with exhaustive grid calculations. The first draft of a midnight test incorrectly put one interval on both dates. The final test records two intervals split at midnight, with zero and 19 units respectively.

Focused suites passed 185 library, 97 daemon and 5 transfer tests. Fourteen entries were ignored in that run. The combined rehearsal invoked its laboratory helpers separately. Strict linting passed. Python passed 39 tests with one Linux-only skip. All five Linux binaries passed compilation checks. This does not qualify native execution, a distributed treasury or a real member. Live consent, eligibility and health decisions, fair batching, authority backup reconciliation, other funding sources, payment corrections and spending remain open.

## What a season earns

[Local evidence and commands](mycelium-local-edition-rewards.json) · [Review and pay for a season](mycelium-rewards.md#paying-for-a-reviewed-season) · [Plain-English status](mycelium-status.md)

The same member can now earn separate shares for different files in one reviewed season. The allocator prices the real bytes once. A second name or torrent for the same episode cannot add another overlapping share. The statement counts only the time common to every required episode. It reports wallet acknowledgments separately.

| Local exercise | Observed result |
|---|---|
| Two files on one managed pool | Two observers checked both files over authenticated connections, with four signed jobs and 32 independently verified samples. The two intervals overlapped for 73 seconds. The in-memory authority reserved 3 milli-BP. Both retries recovered the original reservations. No wallet was used. The same two file identities remained with zero writers. |
| Separate wallet exercise with a simulated hour | A 38 milli-BP allowance paid 19 per episode. Restarting the two journals and replaying the awards added zero. The first acknowledgment left whole-season confirmation at zero seconds. The second brought it to 3,600 seconds. With the allowance lowered to 37, the second award was held. |
| Combined run with Monarr, Mycelium, MonarrBT and shared storage | Only the middle file of three had observations, 32 seconds apart. The two small files rounded down to zero. Both revoked-budget attempts failed. The member renewed after 60 seconds. One debit and one credit of 1 milli-BP reconciled with zero pending. Two wallet restarts added nothing. Full coverage remained at zero seconds. |
| Cross-seeding during the combined run | Each local tracker job served 2,436 verified reads including 3 while storage was offline. The trackers received 119 and 117 periodic announcements and acknowledged both stops. All 14 checkpoints showed three physical files and zero writers. Monarr added a fourth name with a hard link. The identities and contents matched. No unexpected directory change was observed. |

The selected Rust suites passed 270 Mycelium tests and 11 economics tests. Fourteen entries were ignored in the normal run. The timed two-file test above ran separately. Strict linting passed for the selected targets. The Python suites passed 39 tests with one Linux-specific skip. The five Linux programs passed compilation checks only.

These local tests use practice budgets and independent test keys on one host. Point-in-time observations cannot establish continuous availability. An issuer still has to review which releases count as the same edition. The first combined rehearsal timed out at the five-second collector deadline while other work ran. The updated version passed in isolation with the same deadline. The cause of the earlier delay remains unconfirmed. The monitored files and directories cover only the tested paths. macOS can combine events.

## Storage startup and tracker recovery

[Local results and commands](mycelium-local-storage-startup.json) · [Repeat the test](../MYCELIUM_LOCAL_SERVICES.md#exercise-delayed-storage-startup) · [Reader behavior](seed-reader-pins.md)

An older boot path could show storage as ready after it returned while leaving saved jobs idle. The updated MonarrBT waits if the broker socket is missing or refuses connections at boot. This requires the per-job and per-boot [restart permissions](../../crates/monarr-bt/README.md#optional-restart-permission). Check `waiting_for_storage` on MonarrBT status or Monarr's ecosystem jobs view. Confirm actual service with a new peer read on each route.

| Local fault on one Mac | Measured result |
|---|---|
| Kill storage only | During a 70.084-second hold, each already-connected reader verified 275 reads and each loopback tracker saw 70 periodic updates. A new import attempt failed. Both readers continued after storage returned. |
| Kill both processes and start MonarrBT first | Both jobs waited for 70.082 seconds with zero announcements. Restarting MonarrBT disconnected the old peers. Both new sessions used fresh identities and served verified reads within 2.602 seconds of the broker health response. Each tracker acknowledged the stop. Neither job resumed on another boot after withdrawal. |
| Recheck original storage | Four bindings continued using one physical file with two names and zero writers. The member receipt and library import still worked. No changes were observed in the monitored pool during recovery. Folder event coalescing and outside writers limit the evidence. |
| Separate process tests | A withdrawal during the outage persisted after restart. A different pool, a changed final byte and a disallowed tracker each prevented the affected job from announcing. |

The optional `monarr-storaged --startup-timing` service flag reports parsing, opening the store and elapsed time from main to listener binding on stderr. The test separately times process launch through the first successful health reply. The first launch took 6.369 seconds externally, with 25.693 ms measured from main to binding and 24.197 ms opening the store. Later launches took about 26 and 15 ms externally. The first gap lies outside the measured pool open. This does not explain the earlier 66-second help delay. The two deliberate holds were imposed before launching storage. Repeat on cold release hosts.

The scoped runs passed 25 MonarrBT tests, 82 storage tests and strict Clippy for the selected targets. Python passed 39 tests with one platform skip. The Linux build was checked only. This test used generated files and private loopback trackers. Production remains on hold.

## Mailbox privacy during upgrade

[Upgrade both contacts together](mycelium-capmail-privacy.md). New peer messages omit delivery addresses. The provider and recipient still see mail headers. Keep schema 8 rollback snapshots private. Check the approved routes on each node, then prove a new signed reply and uninterrupted service before continuing.

In the local upgrade test both peers already held signed certificates. They reopened version 7 databases, sent a V2 ping and received a verified reply before exchanging another beacon. Revoking that contact stopped outbound traffic. A separate test held an address with two valid identities and resumed once only one remained current. The full Monarr test passed a library announcement through a local mailbox and completed authenticated transfer and import. These used generated identities. They do not establish live provider acceptance.

The first Monarr test command selected only `swarm,indexers`. Its binary test target also compiled tests that require omitted media and transfer modules. That configuration failed to compile. The default full configuration passed the selected library test with a macOS linker warning about the size of the unwind information.

[Local mailbox checks and standalone rescue results](mycelium-local-capmail-privacy.json) · [Repeat a rescue](mycelium-rewards.md#library-import-during-renewal)

A **separate standalone rehearsal** verified three signed episode bindings, one additional library hard link and three physical files across fourteen checkpoints. Each of two loopback tracker jobs served 2,487 verified reads, announced periodically and received a stop acknowledgement. The timer renewed the same profile after 60 seconds. Two witnesses observed a 33-second interval. One test credit of 1 milli-BP matched one debit and an acknowledged reservation. Retrying after two wallet restarts added zero. No external tracker, live membership or spendable budget was involved.

The latest focused suites passed 284 Mycelium tests, 10 CAPMail tests and the full-feature Monarr library test. Thirteen Rust entries were ignored. The separate rehearsal invokes laboratory tests explicitly. Python passed 39 tests with one Linux-only skip. Strict linting passed for the selected Mycelium and CAPMail targets. The five Linux binaries passed compilation checks only.

**Startup remains open.** Before the standalone rehearsal, the debug storage binary took 66.183 seconds to return help while compilation ran. After the rehearsal and builds finished, a second run took 0.007 seconds. Both used disposable home directories. Neither measures storage readiness. The rehearsal used warmed binaries. Check first launch and readiness after a cold boot on the release hosts before relying on any service deadline. The cause of the first delay is unconfirmed.

## Signed receipts through payment

[Results and commands](mycelium-local-bound-reward.json) · [Check a member's receipts](mycelium-responder.md#check-the-members-receipts) · [Repeat the exercise](mycelium-rewards.md#library-import-during-renewal)

**Local test only.** An earlier run used temporary storage owners during measurement and a member's own signed reference only after it. This run used the same three signed member receipts from before the first observation through two wallet restarts. One Mac hosted the separate processes, generated data, test membership authorities, two loopback trackers and practice budget.

| Question | Observed result |
|---|---|
| Whose files did the responder serve? | The recipient's daemon bound three verified files before measurement. Once each new reference was checked, the test retired the three temporary references. The enrolled profile, the job target, the library user and the credit recipient matched. |
| Could a changed approval redirect credit? | At each observation the test substituted another episode's active owner for each of the three files and updated the approval digest in local consent. Six attempted answers, four previews and two catalog imports failed. The catalog and claim records stayed unchanged. A unit test separately refused a different profile's genuine signed reference for identical bytes. |
| Did the library need another file? | Preview reused the original receipt. Committing the hard link took 839 ms. References went from nine to ten only when the library name appeared. Physical files stayed at three as names went from three to four. Both offers reused the binding. |
| Did the original jobs keep working? | Each of 14 checkpoints required new verified reads on both connections. A served 2412 reads and B served 2412. Their trackers acknowledged 118 and 116 periodic announcements respectively and both stops. Both existing readers also served during a storage outage. |
| What earned credit? | Two independent test witnesses checked episode two 32 seconds apart. A timer renewed the membership after 60 seconds. After a denied login and recovery, the original helper received 1 milli-BP once. One matching debit and one acknowledgment left zero pending. A restart and retry added zero. |
| What survived? | The original receipts matched after each wallet restart without broker access. Monarr reopened the same library entry with Mycelium offline. A new import remained on hold. |

The focused Rust suites passed 273 tests with 13 ignored entries. The Python suites passed 39 tests with one Linux-specific skip. Strict Mycelium linting and compilation checks for all five Linux programs passed. No Linux runtime was tested here. An initial combined run exceeded the storage status command's 40-second deadline before enrollment. An isolated retry retained the same deadlines. A separate local timing check found one MonarrBT help invocation took 20.5 seconds. The cause of the earlier storage delay remains unresolved.

These checks cover the tested managed paths. Direct hard-link creation, file inventories, file identities, watches and digests agreed. macOS can combine directory events. Two signed observations support the tested service interval. They cannot establish uninterrupted service, a correct title or independent physical operators. Live authentication, real tracker behavior, real budget approval and longer cross-machine runs remain open.

## Library import during membership renewal

[Measurements and commands](mycelium-local-integrated-reward.json) · [Run the combined exercise](mycelium-rewards.md#library-import-during-renewal) · [Connect Monarr](../MYCELIUM_LOCAL_SERVICES.md#optional-network-connections)

**Keep production on hold.** The same temporary member answered rescue checks, connected Monarr to an existing episode, renewed and received credit once. The control socket used the actual Mycelium daemon inside a test process with a synthetic CAPMail mailbox. Monarr, MonarrBT, storage, witnesses, renewal services and the practice budget ran on one Mac.

| Question | Observed result |
|---|---|
| Can Monarr use a rescue responder without a transfer partner? | It verified the enrolled profile and shared pool. Four incorrect identities or modes failed before binding. Episode and season transfers failed through both interfaces before and after renewal. |
| Did import make a copy? | The three original files kept their identities and digests. Preview added no name. Import added one name to the middle file. The link command took 826 ms for a 68,157,513 byte episode in this run. Repeated imports and two offers reused the original. |
| Did both jobs serve through the changes? | 14 checkpoints required a new round of verified reads on each connection. A served 2481 reads and B served 2481. They made 119 and 117 periodic announcements and both received stop acknowledgments from their loopback trackers. |
| Did the helper keep the original credit? | The two service observations were 32 seconds apart. After 60 seconds on the renewal timer, three witnesses and one profile issuer approved the same account. The test wallet posted 1 milli-BP once. A second wallet restart and login added zero. One matching debit and one acknowledgment left zero pending. |
| What survived a restart? | Monarr reopened its verified library entry after a forced restart while the Mycelium control socket was unavailable. A fresh import required the service. The storage outage also left both existing tracker readers operational. |

The initial service used fixture owners. The recipient created its own signed local binding after measurement. It earned no additional credit for the new name or the new binding. macOS can combine several folder events during the link. The test combines the watch with path inventories, exact file identity and digest checks. The broker uses a direct hard link. This evidence covers only the managed paths and exercised operations.

The first combined attempt passed import and renewal, then missed the 15-second startup deadline for the first wallet process while other builds ran. The separate repeat used the same deadline. The cause of the delay remains unconfirmed.

The standalone rerun passed 18 checks, including a ten-episode season resumed at 94% with three blocks fetched once under a concurrent episode request. Each tracker served 61 reads during that exercise. A separate local relay run started the first transfer through Monarr. The replacement supplied 23 test households while the publisher was offline. Twelve receivers restarted. Each of the 25 local pools contained one physical file. That exercise used isolated identities on one computer.

The focused suites passed 272 Rust tests with 13 ignored entries, plus 32 Python tests with one Linux-only case skipped. The reduced Monarr build emitted unused-code warnings outside the changed module. Strict Mycelium linting and compilation checks for five Linux programs passed. Native Linux runtime checks and the [live acceptance sequence](#live-acceptance-in-order) remain open.

## Automatic renewal and delayed payment on the same member

[Results and commands](mycelium-local-scheduled-reward.json) · [Run the exercise](mycelium-rewards.md#automatic-renewal-before-settlement) · [Authorization checks](../../crates/monarr-swarm/src/bin/myceliumd/auth.rs)

**Production remains on hold.** The scheduled run combined automatically renewed membership, a delayed service award and two MonarrBT jobs sharing one three-episode season. It used the real service timer and authority binaries on one computer with a synthetic HTTPS mailbox. The scheduled member was authorized for rewards only. The [paired transfer exercise](#paying-for-work-completed-before-renewal) covers both Monarr clients separately.

| Check | Scheduled run | Operator-issued comparison |
|---|---|---|
| Service | Two witnesses sampled episode two 35 seconds apart. | Two witnesses sampled episode two 37 seconds apart. |
| Renewal | After 60 seconds one governance poll, three witness approvals and a separate issuer grant installed revision 1. The original enrollment files stayed unchanged. | A test operator signed the replacement and requested a second grant. |
| Authorization | The old grant failed. A payment queued before mailbox denial failed even after the same account signed back in. | Both refusals also held here. |
| Settlement | A new login credited 1 milli-BP. A second wallet restart and login added zero on retry. One acknowledgment cleared the reservation. | The same sequence posted 1 milli-BP once and cleared the reservation. |
| Seeding | Both jobs served 2,478 verified reads each. Jobs A and B sent 130 and 127 periodic announcements respectively. | Each job served 1,323 reads. Jobs A and B sent 74 and 71 periodic announcements. |
| Storage | Nine checkpoints each found three filenames, three physical files, nine bindings and zero writers. | Eight checkpoints confirmed the same counts. |

Each checkpoint required a complete new round of peer requests on both original connections. For the scheduled run each job advanced from 1,182 reads before renewal to 2,370 after it. The peers also read while the measurement process was offline, between the first posting and the replay login, and after reconciliation. Each job served three reads during a storage outage. Both trackers acknowledged their final counters and stops. File identities, digests and link counts were unchanged. The monitors saw no temporary changes in the enrolled season or legacy seeds directory. The root watch began after the storage service created its enrollment marker.

The focused run passed 269 Rust tests with 13 ignored entries. The integration scripts call selected ignored helpers separately. Strict Clippy and 27 Python tests passed on macOS, including a write followed by restoration of the original bytes between scans. The five-program Linux compilation check passed. The Linux file watcher still needs native execution.

The test fixture generated the membership witness keys and supplied a same-day key revision. Separate services handled approval, issuance, collection and payment on the same host and OS account. The rehearsal cannot establish independent custody, a live CAPMail login, a real midnight, public network behavior, continuous service between samples, release quality or a funded reward. Keep the [live checks](#live-acceptance-in-order) open.

## Paying for work completed before renewal

[Redacted results and commands](mycelium-local-renewed-wallet.json) · [Lease history and limits](mycelium-rewards.md#lease-changes-and-older-evidence) · [Recovery tests](../../crates/monarr-swarm/tests/reward_checks/renewal.rs)

**Release remains on hold.** Two separate local rehearsals used test identities, mailboxes, trackers and peers on one host. The payment run used a controlled change of lease after measurement. The second run exercised automatic renewal on service timers. The combined live case still needs independent machines, the original memberships and an approved budget.

| Check | Result |
|---|---|
| Evidence before renewal | Two witnesses sampled the middle episode of a three-file pack 36 seconds apart. Both signed reports survived a trust change, withdrawal of the measurement signing keys and repeat delivery. All eight invalid collection attempts failed without publishing partial evidence. |
| Identity after renewal | After the second observation a separate test issuer approved the same member's replacement grant. The previous grant failed while its original expiry was still in the future. Withdrawing mailbox access and changing the episode record each prevented settlement. The measurement process exited with zero credit. |
| Delayed payment | One new wallet process signed in, checked both lease records, previewed the claim and posted 1 milli-BP. A second process signed in again and replayed the same claim before acknowledgment. Credit increased by zero on replay. The budget recorded one reservation, one acknowledgment and no outstanding amount. The award still names the original service lease. |
| Shared season | Nine bindings used three original files. Each tracker job served 1,278 verified reads, including 852 across episode boundaries and three during the storage service outage. The observer saw no seed directory changes and the broker reported zero writers. |
| Automatic renewal | With two Monarr clients connected, both members renewed twice. Service recovered 15 seconds after the mailbox refusal. The transfer resumed in place and replay sent zero bytes. Each tracker job served 768 verified reads, including during Mycelium downtime. Both trackers accepted 197 periodic announces apiece and acknowledged shutdown. |

The focused Rust run passed 257 tests with 13 ignored entries. The rehearsals invoke selected process helpers separately. These checks cover concurrent claims after two renewals, fractional credit, missing or revoked history, a subnet change and rollback of a failed membership update. Strict Clippy for the selected targets, 25 Python tests and the five-program Linux compilation check passed. The Linux binaries were not deployed.

The service interval must close under one lease. Missing history requires reconciliation. These exercises do not establish uninterrupted availability, content quality, cross-host independence or a universal guarantee against copies outside the monitored pool.

## Renewal across days and delivery after settings change

[Redacted results and commands](mycelium-local-rollover.json) · [Embedded renewal](mycelium-renewal.md#test-locally-without-access-to-the-hosts) · [Standalone timing](mycelium-profile-renewal.md) · [Witness records](mycelium-witness.md)

**Release remains on hold.** Four separate local runs used synthetic members on one host. The rollover run restored historical signed state. A real midnight with live CAPMail, independent operators and uninterrupted cross-machine seeding remains a release requirement.

| Exercise | Result |
|---|---|
| Recovery from yesterday | Two embedded members started with expired standing and yesterday’s revision 7. Missing next-day approvals and a reused key each blocked renewal. Both coordinators preserved their denial records on restart. After the approved slots were restored, the members installed today’s revision 0 and then 1. Four grants, eight governance polls and four authenticated peer exchanges succeeded with the original listener addresses. |
| Same-day comparison | With unchanged genesis and current six-hour leases, the higher revision advanced both members ahead of half-life. A repeated hint caused zero additional renewals. Both quorum runs used operator-provisioned material and no mailbox. |
| Integrated timers | With both Monarr clients connected, the members renewed four times in total. Mailbox withdrawal blocked transfer. Automatic recovery took 15 seconds. The clients resumed in place and verified receipts. Replay sent zero bytes. Tracker jobs A and B each served 759 verified reads, including during Mycelium downtime. Each sent 196 periodic announces and received a stop acknowledgment. |
| Witness delivery | Two witnesses committed private signed snapshots. Six retries with missing, changed or exchanged snapshots failed. Both reports reached the collector twice after the active settings changed and the measurement signing keys went offline. Eight collection attempts failed, including one where a snapshot was withdrawn during service. No partial result was published. |
| Reward and storage | Two witnesses checked the middle episode of a three-file pack 65 seconds apart. The member received 3 milli-BP in the synthetic ledger. A repeat added zero. The budget recorded one matching acknowledgment. Nine bindings shared three files. Each tracker job served 1,779 verified reads, including 1,186 across episode boundaries and three during the storage outage. All original file identities were preserved. No payload writes or directory changes were observed in the monitored seed pool. |

The focused Rust run passed 253 tests with 12 ignored entries. The tests cover the UTC cutoff of older permits, refusal to issue a fresh permit from prior-day standing, and the suspension of all privileges under a stale mixed grant while waiting to renew. Reward-only offline grants retain their separate lease limits. Strict Clippy, 25 Python tests and the five-binary Linux compilation check passed. The Linux check did not run these binaries on Fly.

## Authenticated delivery of witness reports

[Local results and commands](mycelium-local-delivery.json) · [Witness handoff](mycelium-collection.md#fetch-both-reports-over-mutual-tls) · [Independent review](mycelium-review.md)

The reward rehearsal used real processes with synthetic identities, mailboxes, trackers and money on one host. The fixture supplied the assignments, trust, public certificate pins and the operator's decision about continuous service. Both signed reports went to the collector over separate mutually authenticated TLS connections. The offline result served as a byte-for-byte comparison. Only the fetched evidence went to review.

| Check | Observation |
|---|---|
| Delivery | Two distinct witnesses measured one episode 35 seconds apart. Their proof bursts took 35 ms and 42 ms within the original 1,200 ms deadline. A job with a trailing newline matched its original signed assignment. A fresh collector inbox needed only three local inputs. Both deliveries succeeded again after restarting the report servers. The proof files and witness state were unchanged. |
| Refusals | Both malformed reports failed before listener readiness. Seven collection attempts failed without partial publication. These covered a wrong collector, withdrawn collector pin, mixed local evidence, swapped job IDs, one wrong server pin, swapped pins, and matching pins with the wrong job at each endpoint. |
| Accounting | Eight offline collection cases, eleven review cases and five allocation cases were refused. Invalid allocations reserved zero. The test account received 1 milli-BP once for the middle episode. The budget recorded one matching acknowledgment, no pending amount and no extra payment on replay. |
| Storage | Nine bindings shared three physical files. Each tracker served 1,227 verified reads, including 818 spanning episode boundaries and three during the storage outage. Both stops were acknowledged. File identities and digests matched, with no writes to the legacy seed area or observed changes in the payload directory. |

A separate integrated [timer run](#automatic-renewal-on-normal-service-timers) exercised the shared transport changes with both Monarr clients connected. Both members renewed after 60 seconds and again after another 60 seconds. The receiver recovered after 15 seconds. Each tracker served 766 verified reads and reported 196 periodic announces and a confirmed stop. Both kept serving with the Mycelium services offline. The original file on each side survived the exercise. Monarr verified the receipts and replay received zero bytes. The two exercises used separate fixtures.

Two concurrent attempts timed out on the 40-second storage status check before reaching witness collection. The separate repeat passed without relaxing any deadline. A test missing its asynchronous runtime was corrected. The final focused run passed 248 Rust tests with 12 ignored entries. The role-specific rehearsals are recorded separately. All 25 Python checks, strict Clippy and compilation checks for five Linux binaries passed.

These tests do not establish live membership, independently administered hosts, real tracking or funded service. This earlier run kept the original live witness settings through retries. Recurring assignments, operator decisions, release quality and live settlement remain separate responsibilities. Follow the [live acceptance steps](#live-acceptance-in-order).

## Automatic renewal on normal service timers

[Plain-English status](mycelium-status.md) · [Local evidence and commands](mycelium-local-timers.json) · [Renewal diagnostics](mycelium-profile-renewal.md#find-the-point-of-failure)

The standalone rehearsal ran the normal daemon loop in two separate test processes. Each used a synthetic HTTPS mailbox on the same host. The test operator supplied the next authorized key to the active witnesses and the coordinator. The members learned about the revision on their own schedules. Neither received a manual login or a direct replacement file.

| Check | Standalone result |
|---|---|
| Scheduled renewal | The sender renewed after 60 and 61 seconds. The receiver renewed after 61 and 60 seconds. Four fresh permits required eight witness approvals. Both profiles retained their keys and listeners. |
| Two failures | With coordinator policy unavailable, the sender reported `governance_request` and retained valid access. A mailbox denial withdrew the receiver's authorization. The failed receive left the partial file and writer count unchanged. |
| Recovery | The receiver recovered after 16 seconds. Both services restarted with their original profiles. They obtained no extra grants on startup. |
| File identity | The receiver resumed the 49,194-byte transfer on its original partial file. Each pool had one object and one payload name. The export deadline stayed fixed and replay transferred zero bytes. |

The integrated repeat ran Monarr for both households, Mycelium for both members and MonarrBT for the existing sender. Both members renewed after 61 seconds and again 59 seconds later. The receiver recovered from denial in 15 seconds. Monarr saw the loss of authorization, verified the signed receipts and resumed the standalone transfer through the original pool after restart.

Two independent tracker jobs remained attached to the sender's sole physical file. Each performed 758 verified background reads on its original peer connection. Each checkpoint required new reads, including during mailbox denial and while both Mycelium services were stopped. The loopback trackers received 195 periodic announces each and acknowledged both stops. Their totals differed by exactly one deliberately added 16 KiB read. Four bindings referenced the sender's file, one referenced the receiver's file and replay transferred zero bytes. No award was requested.

Directory watches cover the original source and the destination from the empty file barrier through replay. This checks the observed pools during the test. It cannot certify unobserved writes or real membership, and it does not cross a UTC day boundary. A separate [accelerated transfer](#transfer-continuity-and-storage-pool-identity) checks a short permit and a denial between committed blocks. The focused run passed 251 Rust tests with 12 ignored entries. The 25 Python checks, strict Clippy and the compile check of five Linux binaries passed.

## Witness readiness and automatic evidence collection

[Local results and commands](mycelium-local-collection.json) · [Arm an approved job](mycelium-witness.md#arm-one-observation) · [Collect the reports](mycelium-collection.md) · [Review service](mycelium-review.md)

The local rehearsal used two witnesses, separate issuer and budget processes, the Mycelium service, MonarrBT, the storage broker and two loopback trackers on one host. The fixture handled job delivery and the operator’s service decision. All credentials and balances were synthetic.

| Check | Observed outcome |
|---|---|
| Wait for a seeder | Each witness rejected a missing and a wrong readiness marker without claiming its job. Two test mailbox refreshes completed on bound responders. Four competing calls produced two connections, one per job. Two retries reused the original evidence. Proof bursts took 59 and 72 ms within the signed 1,200 ms limit. |
| Collect evidence | A late receipt delayed publication. Preview left the inbox unchanged. The collector published three files matching the independent reconstruction and verified an exact retry. Eight invalid collection attempts, eleven review cases and five allocation cases were held. |
| Attribute credit | Two checks 35 seconds apart covered only the middle episode. The issuer process signed the test decision. The authority reserved and reconciled 1 milli-BP once. Replay added zero. No balance remained pending. |
| Preserve the cross-seeds | Nine bindings shared three physical files. Each tracker job served 1,122 reads during the exercise, including 748 spanning episode boundaries. Three reads per job succeeded while the broker was offline. Both trackers acknowledged stop. The original identities and digests remained intact. The observers saw no payload directory changes, extra writer, legacy seed or witness payload. |

The first attempt timed out after 40 seconds on storage status during concurrent builds, before witness operation. Three isolated empty-pool starts with a second status query took 676, 120 and 32 ms. The full rerun passed with unchanged deadlines. The focused run passed 234 Rust tests with 11 ignored entries. The 25 Python checks, strict Clippy and a compile check of five Linux binaries also passed. The separate compatibility exercise reconciled one 38 milli-BP test payment.

This verifies one approved interval and the recorded filesystem activity. It cannot certify independent operators, live delivery or a continuously healthy swarm. The [newer delivery rehearsal](#authenticated-delivery-of-witness-reports) exercises the authenticated handoff on loopback. Recurring assignments and live cross-host delivery still require operator participation. The [live acceptance steps](#live-acceptance-in-order) still apply.

## Membership rotation and private tracker recovery

[Local evidence and commands](mycelium-local-rotation.json) · [Preapprove a UTC transition](mycelium-renewal.md#stage-the-next-utc-epoch) · [Standalone enrollment](mycelium-profile-renewal.md) · [Tracker permissions](../../crates/monarr-bt/README.md#authorize-a-tracker-session)

CAPMail authenticates a mailbox. A coordinator collects independent witness approvals for a lease and its operational key. Standalone Mycelium also needs an issuer-approved profile. The latest local checks exercised all three paths with generated credentials and loopback endpoints on one host. No operational authority or live balance changed.

| Exercise | What the check established |
|---|---|
| Unchanged roster | Two members held fresh six-hour leases. Eight authenticated governance polls led to four grants across revisions zero and one. Repeating the same revision caused zero extra renewals. Both listeners stayed bound through four authenticated peer exchanges. |
| Next UTC day | A fixed clock advanced through midnight with the next signed summary and key already staged. The first grant omitted the future key. Fresh approval was required after midnight. Requests for the previous day, replayed or mismatched approvals, rollback and an unstaged third day failed. |
| Roster change and transfer | The retired witness remained online as the roster shrank from five to four. Both standalone members renewed mid-transfer. The receiver kept one writer and its original inode, finished 49,194 bytes and wrote zero replay bytes. Revocation blocked the next block. |
| Tracker opt-out | A malformed reply could not open peer access. A stop racing a refresh closed peers and preserved the late refusal or wait. Tests covered successful replies with a wait, a failed wait journal, multiple delays on boot, opt-out during sleep and modified content before retry. A separate tracker kept serving the same file. |
| Four local binaries | After a simulated crash at 94%, concurrent season retries fetched three blocks total. The pack and library shared ten physical episode files through eleven names. The observer detected a transient file in its negative control. |
| Independent settlement | Two tracker identities served one three-episode pack through a broker restart. Nine bindings shared three original objects. The proof covered only the middle episode. The test account received 1 milli-BP once. Replay added zero. No extra entry appeared in the observed payload directory. |

The focused Rust runs passed 572 tests with 12 ignored entries. The counts exclude repeated runs and separately invoked harnesses. The 25 Python checks, strict Clippy and the five-binary x86-64 Linux musl compile check passed. The Linux check did not run the binaries. The harness allows 30 seconds for an issuer process to announce readiness after an initial eight-second startup timeout. Request and proof deadlines stayed in force.

A preapproved schedule covers only the supplied days. Issuance can pause during a deployment, at a late effective time, on loss of quorum or when a credential expires. The [live checks](#live-acceptance-in-order) still require original member identities, an approved tracker, funded settlement and independent machines. The local observation covers the managed pools and exercised paths only.

## Proof timing and cross-seeding under broker restart

[Local measurements](mycelium-local-rescue-timing.json) · [Reader verification](seed-reader-pins.md#checking-a-season-pack) · [Witness procedure](mycelium-witness.md) · [Responder procedure](mycelium-responder.md)

Each new run used a fresh synthetic season pack, two loopback trackers, two witness processes and a separate issuer and settler. The tracked file was the middle episode, approximately 65 MiB. Both witnesses used the original 1,200 ms proof deadline. Opening and closing times appear in that order. Margin is the deadline minus the slower recorded burst, rounded to the precision of the wire fields.

| Trial | Wake (ms) | Burst (ms) | Smallest reported margin (ms) |
|---|---:|---:|---:|
| Previous repeat | 850 / 868 | 935 / 924 | 265 |
| Run 1 | 10 / 16 | 49 / 63 | 1137 |
| Run 2 | 7 / 18 | 34 / 92 | 1108 |

The witness times the request through receipt of the response. The responder includes authorization, proof construction, signing and delivery in its own deadline. A blocked write or flush must still have current membership when it resumes. A late response cannot earn a receipt even if its rounded time would fit. The witness retains the original 15-second network ceiling and checks the signed assignment expiry separately. A timely reply still needs a verified signature, matching piece proofs and valid authorization.

The storage broker can reuse a verified measurement on inspection and pinning. In the [store test](../../crates/monarr-storage/src/payload/store/measurement_tests.rs), four inspections and ten pins across three unchanged files required three full measurements after restart. Each lookup still checked the live pool, owner binding, file identity, size, change and modification timestamps, and journal commitment. The cache holds digests and file stamps. It is valid only for a trusted single-writer pool with reliable filesystem metadata. Serving a piece still requires reading and checking its bytes.

| Run | Interval (s) | Cross-episode reads A / B | Announces A / B | Reads while broker down A / B | Test milli-BP |
|---|---:|---:|---:|---:|---:|
| 1 | 33 | 758 / 758 | 61 / 58 | 3 / 3 | 1 |
| 2 | 31 | 732 / 732 | 56 / 54 | 3 / 3 | 1 |

Both jobs received periodic replies and acknowledged stops in both runs. Three original files served nine bindings. Monitors observed zero payload directory changes, zero new legacy seed entries and no additional writer. The original inode and content checks passed. These observations cover the monitored paths. They cannot exclude independent external writers.

Each run required two successful mailbox refreshes after binding and refused eleven invalid review attempts and five invalid allocations. The approved recipient received exactly the recorded test amount. Replay added zero, padding earned nothing and reconciliation left no pending balance.

The existing pack workflow also ran with embedded test signers. It verified the selected episode and credited 1 test milli-BP after 24 seconds. Replaying the claim added zero.

**Regression checks.** The focused suites passed 229 Mycelium tests, 82 storage tests, six MonarrBT standalone tests and 25 Python cases. Twelve Rust cases were ignored by default. The separate rehearsals explicitly invoke selected lab fixtures. Strict Clippy and the Linux musl compile check for five binaries passed. No Linux executable was run here.

**Failures and limits.** The first timed run on this change overflowed the debug recipient's stack. The challenge, response and long-running test measurement now use heap-allocated futures. The repeats used the original stack limit. Storage and MonarrBT each had a service startup timeout during concurrent builds. Both affected tests passed alone and in their full suites. All measurements used one machine and one OS account under uncontrolled load. Four local checks cannot establish production latency or identify the cause of the earlier responder failure. The [live gates](#live-acceptance-in-order) remain open.

## Separate issuer review and budget authority

[Review procedure](mycelium-review.md) · [Local measurements](mycelium-local-review.json) · [Witness handoff](mycelium-witness.md#require-both-receipts-for-funding)

The independent rehearsal runs the synthetic issuer separately from the recipient. The issuer retains its own signing key and the signed jobs. Each witness retains its original signed check and receipt. The harness reconstructs the operator decision from the enrollment, approved test data and those records. The offline issuer command verifies the proposed amount and signs the award together with both assignments. The budget service obtains the assignment pair separately. The recipient receives only the resulting claim for settlement.

With both journal requirements enabled, the witnesses measured the middle episode 42 seconds apart. Eleven invalid issuer operations and five invalid allocation attempts were refused. Removing the signature requirement failed even with a complete and valid pair. An exact issuer retry preserved the original signed file. The wallet posted one test milli-BP, replay added zero and reconciliation left zero pending. A separate restart test preserved 90 seconds of zero-credit service. Five additional seconds at 38 milli-BP per hour brought the total to one milli-BP.

Two local tracker jobs each served 1,088 reads across episode boundaries, including continued service through a broker restart. Each served three reads during broker downtime. The two trackers received 91 and 88 announcements respectively, including acknowledged stops. The three original files supported nine bindings. The observer saw no payload directory changes, new legacy seed entries or extra writer.

The earlier pack workflow also ran on the current binaries. Its embedded test signers measured 28 seconds of service and the wallet settled one test milli-BP with no additional credit on retry. Its three original files also remained in place.

**Reliability remains open.** The first run with the new budget pin stopped during a witness exchange, before allocation. The responder command failed without a specific cause in the original assertion. The harness now includes the boundary, elapsed time and a restricted error category on failure. Two subsequent runs passed in isolation with the same deadlines. In the repeat, the witnesses recorded bursts of 935 and 924 ms against a 1,200 ms limit. Those observations leave 265 and 276 ms of margin in a local debug build. They do not establish why the earlier response failed. The repeated test settled one milli-BP after 41 seconds, and each tracker job served another 1,070 cross-episode reads in that run. Investigate any recurrence and measure failure rates under load before deployment. An earlier separate-issuer run used the prior journal settings.

The focused suite passed 219 Rust tests with 12 ignored by default. Separate process exercises explicitly invoked some ignored lab cases. Strict Clippy, 25 Python cases and Linux musl compile checks for five binaries passed. The Linux binaries were not executed here.

**Scope.** These processes share a local OS account. The test supplies synthetic roster, membership, epoch and service decisions. Two boundary checks cannot establish uninterrupted service or the quality of an edition. The earlier two-machine award exercise used a different, embedded test issuer. Independent live administrators, renewed production credentials, an approved external tracker, a funded journal and the [cohort and soak tests](#live-acceptance-in-order) remain required.

## Transfer continuity and storage pool identity

[Local procedure](../MYCELIUM_LOCAL_SERVICES.md#verify-the-shared-pool-before-receiving) · [Scheduled renewal](mycelium-profile-renewal.md) · [Rehearsal data](mycelium-local-transfer-continuity.json)

An active transfer must keep its approved member, sender, TLS endpoints, file identity, destination pool and original export deadline. A continuous renewal may change a lease, permit or connection. The broker owns one writer for the destination. A change to the authorized identity holds the partial for review. A failed mailbox check prevents an idle channel from regaining access when the mailbox becomes valid again.

In the two-member rehearsal the sender renewed after one 16 KiB block and the receiver after two. Each replacement triggered one fresh TLS handshake. The same receive committed a third block on the original writer. Withdrawing the sender's mailbox access blocked the next block. The old idle stream stayed invalid after reauthentication. A new connection delivered the remaining 42 bytes. One 49,194-byte file remained in each pool. Replay delivered zero bytes. The parent observed the destination from the empty inode before the first block request through both permit changes, revocation, completion and replay. No unexpected directory changes were observed.

Each member used two accelerated timer passes, a four-minute first lease, and a replacement under the six-hour policy. Six signed governance polls on the sender and four on the receiver included two recovery probes per profile. Four new grants required eight witness approvals. The test rejected altered epoch material and superseded standing. Two earlier attempts timed out on the first member process. The harness now loads each executable and checks required cases before the original timed steps. It kept the protocol deadlines unchanged.

The independent service rehearsal passed 18 checks. With 47 of 50 blocks written, the receiving daemon and broker were killed. A different writable broker occupied the same socket before the receiver restarted. The new pool stayed empty, with zero objects, writers or bindings and an unchanged allocation marker. Restoring the original broker let the same process finish the original file with three blocks. A second request transferred zero bytes. In a separate season exercise, a ten-episode pack and an individual library entry used ten inodes with eleven names. Both original tracker jobs continued serving during broker downtime.

The source-loss test ran with `--via-monarr`. A local request, a different isolation setting and two changed certificate pins were each refused before allocation. Monarr then authorized the first six blocks of a 131,091-byte file. After the original publisher stopped, the verified replacement supplied the remaining 23 recipients. All 25 local pools held one file each. Twelve receiver and broker restarts preserved the profile, both TLS certificate pins and the pool identity. The relay used isolated TLS on one machine with up to four concurrent recipients. The two-host script now checks those identities too. The new checks have only run locally.

In a separate three-episode test, two witnesses observed service 42 seconds apart. The correct member received one test milli-BP. Replay added zero and reconciliation left no outstanding entries. Two tracker jobs each served 1,102 cross-episode reads and three reads during broker downtime. Both exchanged periodic announcements and received stop acknowledgments. The three original files backed nine bindings with no new payload entries. The first attempt reached the settlement process startup deadline. Its retry kept the same deadline.

The focused suites passed 213 Mycelium tests and 84 storage and MonarrBT tests. Eleven Rust tests were ignored in the default run. Separate lab scripts invoke selected ignored scenarios. Strict Clippy passed for those three packages and the Linux musl compile check passed for all five binaries. A compile check does not exercise the Linux runtime. The 25 Python cases covered baseline inventory, transient entries, early writes, identity changes and renewal status.

**Release remains on hold.** All new measurements used one machine, test authorities and loopback services. The transfer, tracker and award checks were separate exercises. The test operator supplied two epoch revisions. A live mailbox, production signer, UTC rollover, external tracker, funded settlement, independent hosts and a sustained cohort run remain [open gates](#live-acceptance-in-order). The directory observers cover the named test paths. They cannot exclude independent external writers or certify untested filesystems.

## Standalone membership renewal

This earlier measurement used a shorter transfer with both renewals before the first block. The current [transfer rehearsal](#transfer-continuity-and-storage-pool-identity) replaces both permits during the receive.

[Setup and recovery](mycelium-profile-renewal.md) · [Local measurements](mycelium-local-profile-renewal.json) · [Proof jobs](mycelium-responder.md)

Run `umask 077` and then `python3 -B scripts/verify_mycelium_quorum.py --governance`. The two embedded workers obtained four signed grants across two epoch revisions. A retired witness remained online through the roster change. Its journal recorded no new approvals after removal.

The same two member keys were enrolled in standalone profiles using two offline approvals. Each profile then obtained two fresh signed leases, operational keys for the current epoch and matching online permits. The first grant lasted four minutes. That put the permit inside the five-minute renewal window before the lease reached half its lifetime. Both members replaced it with a grant under the normal six-hour policy. The test accelerated the initial wait for each timer pass. The sender and receiver made six and eight signed governance polls respectively, including two recovery checks per profile. Only four of those fourteen polls led to lease requests. Two independent witness approvals and a separate issuer grant backed each successful replacement.

With the previous lease and epoch still in a reconstructed database, a failed mailbox probe held activation. A subsequent valid probe installed the staged successor. Both members rejected the superseded standing and altered epoch material. Withdrawing mailbox access interrupted the transfer before the next block. Reauthentication allowed completion on the same inode. The 32,810-byte test transfer ended with one file per pool, two source bindings, one receiving binding, zero replay bytes and no unexpected directory events in the monitored intervals.

The focused Rust suite passed 208 tests with 11 ignored. Separate scripts ran selected lab scenarios explicitly. Strict Clippy and the Linux musl compile check passed. All 15 standalone service checks passed. In a separate proof run, the two checks were 42 seconds apart. The member earned one test milli-BP with zero additional credit on replay. Each tracker served 1,110 cross-episode reads and three reads during broker downtime. The three original files supported nine bindings.

These exercises used loopback HTTPS test mailboxes, temporary profiles and synthetic authorities under one operating system account. An operator supplied both signed epoch revisions. This run does not establish live renewal, unattended epoch creation, a real midnight cutover, crash durability under power loss or a continuous production transfer. Any online use of an issuer signing key needs explicit authorization and separate host protection. The [live checks](#live-acceptance-in-order) remain open.

## Standalone proof responder and catalog admission

[Rehearsal report](mycelium-local-responder.json) · [Seeder procedure](mycelium-responder.md) · [Witness procedure](mycelium-witness.md)

Run `python3 -B scripts/verify_mycelium_rewards.py --independent`. The recipient now starts with an empty catalog. Its separate general transport performs the outage and arbitrary piece tests in an auxiliary profile. Both independent witnesses reach the one-use handler through an opaque loopback relay. The production control client talks to that handler over a private Unix socket. The test host supplies synthetic enrollment and the loopback HTTPS mailbox authority. The recipient, issuer and reviewer share that test process.

The first answer failed until the operator explicitly installed the signed release. Two previews left the catalog unchanged. One admission and three exact retries produced one active record. Two altered manifests failed and the feed cursor stayed at zero. Fourteen additional invalid inputs failed before the daemon opened a proof endpoint. After each listener bound, the test required a successful CAPMail refresh with the same credentials before the observer could connect. Both checks completed with the same claims and endpoints. During a separate interruption, withdrawing mailbox access closed an idle connection without releasing any data. Restoring access left the old ID consumed.

The [evidence](mycelium-local-responder.json) summarizes two signed checks 41 seconds apart. The recipient earned one test milli-BP. Replay added zero and reconciliation left no outstanding balance. Three original files backed nine bindings. Both tracker jobs served cross-episode reads through the rehearsal and returned fresh blocks while the broker was offline. Each tracker route served 1,124 cross-episode reads during the test and three reads while the broker was offline. Directory monitors recorded zero changes in the watched pool, season and legacy seed directories.

The serial Rust suite passed 664 tests across seven packages with 11 ignored. Strict Clippy and the Linux musl compile check passed. The original parallel runs hit four storage startup timeouts and one Mycelium status timeout while other builds were active. The 13 storage tests and 15 focused tests then passed in isolation, with no increase in timeouts. The first run with forced refresh missed the settlement process startup deadline. Its isolated rerun completed within the original limits.

Full rechecks have a time limit. Large production packs, independent hosts, real enrollment and automated delivery of issuer approvals still need qualification. The local report cannot establish continuous service, eliminate external writes beyond the monitored directories or authorize a live reward.

## Separate rescue witness processes

[Local measurements](mycelium-local-witnesses.json) · [Witness setup](mycelium-witness.md) · [Budget checks](mycelium-rewards.md#reserve-once-across-installations)

This earlier shared pack run used two private witness installations and an embedded responder. The current command also exercises the standalone responder described above. Each one runs the normal daemon commands with its own observer key and signing key. The test issuer receives the four public keys and never receives their private counterparts. Each challenge uses eight pieces from the middle episode. The verifier races two callers per job and checks the relay for additional connections after preview, rejection and replay.

Four execution attempts produced two witness connections. The checks were 29 seconds apart, earning one milli-BP for the test wallet. Repeating the posting added zero and reconciliation left no pending balance.

A strict budget journal requires both original signed jobs and the receipts that bind them to those exact checks. Four invalid funding attempts reserved zero milli-BP. These covered missing evidence, exchanged receipts, an altered destination and removing the journal’s receipt requirement. A retry without the proofs after reservation also failed. Restoring the exact pair allowed ordinary delivery and reconciliation.

Both tracker jobs served cross-episode reads and continued to serve while storage was offline. Three physical files backed nine bindings and no writers. Directory monitoring recorded no changes to the pool, season directory or legacy seed directory during the measured interval. A separate four-service test resumed a ten-episode acquisition with just three missing blocks and imported episode six through a hardlink.

The seven-package run passed 650 tests with 11 ignored. A later focused run exposed a flaky test that tried to reach a released port. The [outage drill](../../crates/monarr-swarm/tests/swarm_chaos_e2e.rs) now observes closure of an established connection and verifies failed reconnection to a reserved, non-listening port. It passed alone and in the 187-test Mycelium rerun. Two overlapping rehearsals hit a startup timeout. Both the strict and legacy pack scenarios passed when run sequentially. Strict Clippy and a Linux musl compile check passed.

In this earlier run the processes shared one local account and the synthetic issuer and reviewer shared the recipient process. The witness operator supplies a current trust snapshot. Live renewal, independent administration, external announcements and a production budget remain unverified for this configuration.

## Episode service from a shared season pack

[Recorded measurements](mycelium-local-pack-service.json) · [Reader setup](mycelium-broker-seeding.md#approve-all-files-of-a-season) · [Episode selection](mycelium-rewards.md#episode-selection)

Run `python3 -B scripts/verify_mycelium_rewards.py --pack`. The two MonarrBT jobs serve a contiguous three-file torrent. Mycelium serves a separate hybrid torrent over the same files using virtual alignment padding. This tests two layouts for one set of bytes. Each tracker peer read across file boundaries. Both received data during the temporary storage outage. After restart the broker reported three objects, nine owner bindings and no writers. The original identities and digests remained intact. The verifier observed no new or removed entries in the pool, season folder or recipient legacy seeds folder.

The wallet measured only the middle file, which contained 68,157,513 of the season's 68,160,547 real bytes. The two witnesses sampled eight pieces each, using the original pack indices. A separate Python check rebuilt the episode root directly from the file and compared each reported leaf. The supplement excluded padding and neighboring files. An additional out-of-order challenge covered all three episodes without adding payment. Swapping the first and last bindings failed admission. A signed selection pointing one piece early also failed.

The [ledger tests](../../crates/monarr-swarm/tests/reward_checks/pack.rs) exercise one complete file per grant, single-file aliases, catalog changes, replays and overlapping intervals. The one-place limit applies to legacy awards. [Reviewed shares](mycelium-rewards.md#paying-for-a-reviewed-season) can cover distinct episodes concurrently. Restoration and reward settlement remain separate operations.

The seven-package run passed 638 tests, with 11 ignored. The pack, managed single-file and ordinary measured scenarios have separate evidence. Strict Clippy and the Linux musl compile check passed. The managed pack run used synthetic authorization, three completed objects and a test wallet on one host. It cannot certify independent remote operation or a funded reward service.

## Shared seed, tracker continuity and reward recovery

[Local evidence](mycelium-local-managed-service.json) · [Reader setup and failure behavior](mycelium-broker-seeding.md) · [Wallet checks](mycelium-rewards.md#rehearse-locally)

Run `python3 -B scripts/verify_mycelium_rewards.py --managed` in a disposable local workspace. The test starts the storage and MonarrBT programs and two loopback trackers. Each tracker authorizes one peer. The embedded Mycelium transport in the recipient test process serves the same object. There is one payload name, one original inode, three owner bindings at settlement and zero active writers. Directory monitoring saw no transient entries in the pool or the recipient's legacy seed directory. The end-of-run SHA-256 matched the original.

When the storage process was killed, both tracker peers continued to retrieve blocks on existing sessions. Mycelium refused requests and paused until a complete recheck. Removing only its owner binding produced the same hold. Rebinding alone could not resume service, and an unapproved transport could not borrow the persisted approval. Both trackers acknowledged their final counters and stopped cleanly.

The two witness identities each sampled eight pieces over SwarmNoise. The test ledger posted one balanced award and replay added nothing. A separate local governance rehearsal renewed both members, changed the roster and verified that withdrawal stopped a transfer before another block arrived. The independent program rehearsal passed all 15 checks, including season-pack recovery. The seven-package test selection passed 630 tests with 11 ignored. The managed exchange, ordinary measured exchange, fixed-value exchange and governance rehearsal ran separately. Strict swarm Clippy and the Linux musl compile check passed.

**Qualification boundary.** These tests use a single host. The managed exchange exercises one file. The season-pack checks exercise the existing separate standalone path. An operator provides epoch material in the local renewal exercise. Independent observers, the live provider, a production tracker and a funded reward authority still require external verification.

## Measured service and reward attribution

[Local results](mycelium-local-service.json) · [Rehearsal and upgrade procedure](mycelium-rewards.md#lease-changes-and-older-evidence) · [Run the verifier](../../scripts/verify_mycelium_rewards.py)

One synthetic member used the same standing lease and member key for an HTTPS-authenticated reward session and a SwarmNoise seed. Two observers sampled eight pieces each, 24 seconds apart. The member held one 68,157,513-byte file through two hard links. The original descriptor, path and seed still identified the same file with an unchanged digest after measurement. Both observer seed directories stayed empty at inspection.

The verifier attempted posting while the mailbox denied access and again with a conflicting file root. Both attempts failed. With valid access and matching catalog data, the CLI credited the enrolled account exactly 1 milli-BP and debited the treasury by 1. The separate allocation process accepted one acknowledgment and reported zero pending. Retrying allocation, posting and reconciliation made no additional payment.

The [transfer lifecycle regression](../../crates/monarr-swarm/src/peer_transport/membership/tests.rs) rejected expired, paused, replaced and frozen proof requests. The same bytes remained available under a fresh request after resume. Paused and frozen transfers refused both piece reads and availability queries. Only the two successful reads incremented the upload counter.

The seven-package rerun passed 621 tests with 11 ignored entries. The measured exchange, fixed-value wallet exchange and timed witness test ran separately. Strict Clippy passed for the swarm library, binaries and tests with dependency linting disabled. A Linux musl compile check covered Monarr, myceliumd and mycelium-renewald. The local renewal exercise also passed with two members, four new grants, a change from five witnesses to four and a resumed transfer that received zero bytes on retry.

**Limits.** This run used one host, local HTTPS, disposable keys and test funds. The observer identities and review issuer shared the test recipient process. Sampling two boundaries cannot prove continuous availability. The verified holder count and independent review were test inputs. This run used the embedded SwarmNoise seed path outside the broker pool. The separate broker continuity tests cover enrolled storage. Production still requires independent operators, live membership, an authorized tracker and a dedicated budget.

## Mailbox verification and withdrawal

[Offline verification results](mycelium-local-mailbox.json) · [Provider contract](mycelium-renewal.md#what-capmail-proves) · [Test scenario](../../crates/monarr-swarm/src/bin/myceliumd/pair_lab.rs)

Run `python3 -B scripts/verify_mycelium_quorum.py --governance` on one machine. The two members use different credentials at a synthetic HTTPS server. The real client performs discovery and two folder selections. The wrong discovery key receives zero bearer requests. The correct server rejects the other member's token, a domain-wide token and a revoked token. No messages are read or sent by the standalone probe.

The test explicitly refreshes access after the first block. The sender loses authorization and refuses the next request on its existing connection. After authorization returns, the receiver completes the transfer on the same inode. The sender keeps its original cross-seed and open reader throughout. The test proves refusal after refresh. It does not measure live provider propagation or imply immediate push revocation.

The [pool observer](../../scripts/verify_mycelium_quorum.py) listens for directory changes from adoption through replay on the sender. It watches the receiver during refusals and again after the first block through revocation, recovery and replay. No entry changed in those windows. The expected initial allocation is checked separately by the broker marker, inventory and inode assertions. Five [observer tests](../../scripts/test_mycelium_pool_observer.py) check clean allocation and the detection of transient entries on the source, before receiver allocation, during permit renewal and during resume. This result is limited to the monitored paths and intervals on this machine.

In a separate Monarr test, both peers enroll under one signed genesis, exchange a signed beacon through a local mailbox and transfer existing library content. Additional tests cover expired peer credentials, invalidated Vault access and renewal status during a promotion. The offline checks passed 615 package tests with 10 skipped by default, 25 Monarr tests, 15 service checks, 13 pool audit tests and five status checks. The separate synthetic award rehearsal recorded one 38 milli-BP reservation and one acknowledgment with zero pending. The macOS linker warned about the compact unwind table size. Strict Mycelium Clippy and the Linux cross-compile check passed. The mailing service, signers and tracker fixtures run locally. Recheck the deployed mailbox selection rules and both installed identities before activating production.

## Signed roster changes and standalone transfers

[Local results and commands](mycelium-local-governance.json) · [Coordinator setup and authorization limits](mycelium-renewal.md#synchronize-a-roster-change) · [Standalone delivery](../../crates/monarr-swarm/README.md#apply-a-signed-roster-update)

Two synthetic members recovered from expired standing through separate coordinator and witness processes on one host. Each worker learned generation one, obtained a six-hour lease through three witnesses and exchanged authenticated frames. A root-signed second checkpoint removed one of the five supernodes. The retired signer stayed online, with its endpoint still configured. Both members picked up the change before half-life. The retained two eligible witnesses approved fresh leases and the next operational key. Both listeners stayed open. A replayed poll and attempts to use a signed poll as an issuance request or vice versa failed. Operators supplied both approved epoch revisions. This test exercises automatic retrieval and activation of authorized material.

The two members used their final standing leases, keys and subnet proofs to obtain separate export and receive permits from the standalone issuer. Both swapped applications failed. The original run injected a successful mailbox response. The [subsequent run](#mailbox-verification-and-withdrawal) exercised the verifier over HTTPS. The remaining grant, governance and member checks ran against fresh profiles. A dedicated regression also injected a database write failure and found no partially enrolled identity or signed history.

The [paired transfer](../../crates/monarr-swarm/src/bin/myceliumd/pair_lab.rs) used the member protocol over mutual TLS. It authenticated both directions, denied the opposite scopes and verified a 32,810-byte payload across two independent storage pools. The source retained its original open reader, device and inode. Its two owners shared one object. The receiver paused after one block, finished into that same file and fetched zero bytes when asked again. The broker allocation markers showed one initial receiver allocation and no additional allocation during resume or replay. The filesystem checks also compared file names, digests and inode identities. This evidence covers the exercised brokers and supported paths. It cannot certify unobserved external writers or every filesystem.

The seven-package rerun passed 608 tests. The ten entries skipped by default comprise the crash subprocess, four renewal fixtures, two standalone transfer fixtures, two reward helpers and the timed observer test. Those paths ran through their callers or separate rehearsals. The Monarr selection passed 25 tests. The macOS linker warned that the test binary's unwind table exceeded its compact representation. The three Linux executables passed a cross-compile check. The checks did not execute those binaries on Linux.

Separate runs passed 15 service checks, 13 pool audit tests and the original relay and quorum scenarios. With the publisher offline a replacement served 23 further recipients in a 25-pool test with 12 forced restarts. Each pool retained one physical file. The timed service test and synthetic wallet test ran separately from the transfer. Reconciliation recorded one reservation and one acknowledgment of 38 milli-BP with zero pending. No live CAPMail credentials, external private tracker, production award or remote deployment were used in this follow-up.

## Earlier local follow-up after the two-host run

[Local issuance results and commands](mycelium-local-issuance.json) · [Coordinator setup and authorization limits](mycelium-renewal.md#issue-fresh-leases-using-separate-witnesses)

Two synthetic members of the same network each began with expired standing. The new coordinator and witness modes issued four fresh grants on loopback. A single witness could not authorize a grant. Two signatures over different durations also failed. Replaying a failed request after coordinator restart was denied. With matching approvals, both members recovered, exchanged authenticated SwarmNoise frames, renewed on schedule, rotated keys and exchanged fresh frames on their original listener addresses. An offline operator supplied the two approved epoch revisions. Separate processes on the same host do not demonstrate independent administration.

The standalone `myceliumd issue-access` command rejected swapped applications, verified the final standing leases and issued two reciprocal test permits, one for export and one for receipt. The harness used synthetic profile and transport pins. The test stops before external mailbox login or standalone transfer with these credentials. The earlier isolated transfer and signed award drills remain separate.

The seven-package rerun passed 594 tests with eight helper or timed entries ignored. After additional crash-recovery coverage, the overlapping swarm library and renewal binary run passed 94 tests with four harness entries ignored. The rehearsal scripts exercise those helpers separately. The Monarr selection passed 25 tests and all 15 local service checks passed. The Linux target passed a compile check. Strict Clippy passed for the swarm crate with dependency linting disabled. No additional remote activity was used to obtain these results. The earlier machine digests and service telemetry below refer to the earlier build.

## Earlier two-host rehearsal

The two-host rehearsal used five Linux musl binaries built with default features disabled, including the new renewal relay. The full Monarr application passed separate compiler checks on macOS and for the Linux target. The two installed services stayed in place. At 11:14:49 and 11:14:50 UTC on December 31, 2026 both clients had advanced their CAPMail poll times since the initial 11:11:06 UTC check. Both still reported expired leases and zero epoch lifetime. Neither reported the new renewal status field. The [renewal guide](mycelium-renewal.md) explains the missing worker, the independent issuing authority and rollout.

The seven-package Rust run passed 581 tests with two test threads. Seven ignored entries cover a crash subprocess, two test-only reward processes, three renewal fixture processes and the timed observer test. Those paths ran through their callers or separately. One MSE test initially encountered a shared permit limit under parallel load. It passed alone and in the full rerun. The full-feature Monarr binary passed all 25 tests selected by the swarm, ecosystem and transition secret filters. The dedicated Vault test passed separately. The Fly host ran 20 daemon and 31 library tests. Some suites overlap. The evidence file includes local commands, binary digests, peer block digests and filtered client status before and after the rehearsal.

Earlier runs passed seven web tests and 467 media library tests with five optional FFmpeg fixture tests skipped. Strict Clippy for the swarm crate with dependency linting disabled passed. A separate dependency-inclusive run stopped at an existing redundant conversion in `crates/monarr-kernel/src/youtube.rs`. The coverage counts here describe scoped tests.

All 15 local service checks passed, alongside 13 inventory tests from the earlier run. The service run exercised a directory watcher with a transient file, two independent tracker jobs, interrupted receipt and a ten-episode season. Monarr now checks the member protocol version and local receive authorization before requesting a member transfer. Both endpoints need matching v2 permits when upgrading a live pair. Existing isolated profiles use a separate protocol.

The additional MonarrBT conformance run passed 26 tests. Initially the corrupt-peer drill detected two corrupt pieces before completion when it required at least three. The drill passed alone and the full rerun passed with the same assertions. Four benchmarks and a separate 10,000-entry exercise were excluded from that command.

All eight extended fault tests passed with `bt-chaos-hooks`, including simulated disk exhaustion, permission loss, a stalled network mount and the 10,000-entry exercise. That exercise starts the native engine with 10,000 references to one 16 KiB file and checks scheduling, startup counts and shutdown. It does not measure 10,000 simultaneous peer connections or replace the 24-hour soak.

Three Monarr tests initially treated separately written files as aliases. The backfill timeout reproduced in isolation. Their successful cases now represent a second tracker name, a restarted backfill and a season with an overlapping episode using hard links. The qBittorrent import test checks both paths against the original device, inode and contents. Existing distinct physical files still require review. The macOS test linker also warned that the full binary's unwind table exceeded its compact encoding limit, which may affect exception handling performance.

| Boundary | Observation on the test build | Limits |
|---|---|---|
| Two Fly.io x86-64 Linux machines | Monarr requested the file from Mycelium on the receiving machine. Mycelium used pinned TLS 1.3 over the Fly private network. Each member used its own broker and a temporary directory on its own data volume. | One fixed partner per isolated profile. Its transfer and the embedded renewal exercise used separate credentials. |
| Interrupted download | A preview transferred nothing. The test stopped at 983,040 of 1,048,576 bytes, killed the receiver and storage processes, restarted them and received the last 65,536 bytes. Replay received zero. | The interruption was at a known committed block boundary. |
| Physical file identity | A Linux directory watcher observed the one payload name and one library hard link. Device, inode and size checks, final SHA-256 and one broker object agreed. Zero writers remained. | The watcher measures namespace events in the test directories. It cannot certify hidden writes, unmonitored volumes, snapshots or external clients. |
| Independent local inventory | The [read-only inventory comparison](seed-reader-pins.md#compare-the-original-seeds-before-and-after-a-change) retained every original name, identity and content digest across enrollment and library import. The season test retained the original episode, added nine missing files and ended with 11 names for ten physical files. Both episode jobs continued verified reads. | The tool reads each distinct file once and checks the namespace twice per scan. Use it at steady points alongside the continuous observer. Keep its reports private and outside the payload pool. |
| Fresh profiles during active seeding | After both peers read their first piece, a new pair of profiles exchanged a new grant. The recipient began with zero verified bindings. Its new receipt named the same storage object. It received zero payload bytes. A file watcher observed no writes through the end of the session. | The watcher first detected a deliberate write on a separate probe. These profiles shared the two existing test storage pools. A second profile adds no physical replica and earns no credit. |
| Two private tracker jobs | Job A used a library path and B used the same storage object. Each tracker saw a start. Each TCP peer kept its connection and verified three different 16,384-byte pieces. Piece 0 came before the storage process was killed, piece 1 while the socket was unavailable, and piece 2 after restart. The two peers' digests agreed at each step. | The disposable HTTP trackers and peers ran on the receiving host's loopback interface. No external tracker, public NAT or sustained load was tested. |
| HTTPS announces | Separate local TLS tests exercised start, periodic and stop counters, rejection of an untrusted or mismatched certificate and refusal of a redirect to another origin. | The tests use a private trust root and an in-process server. Production endpoint checks remain enabled. |
| Tracker recovery and withdrawal | Separate process tests canceled a delayed start, withdrew another job during the delay and exercised temporary HTTP 429 and 503 responses. The service cleared stale peers, kept its session identity on refresh and enforced the retry deadline after job rename and restart. | The route journal now uses schema version 3. Check migration with the exact installed version before rollout. |
| Concurrent tracker withdrawal | The [stalled detach test](../../crates/monarr-bt/tests/support/seed_sessions.rs) held a storage check on one job while another withdrew restart permission and received a stop acknowledgment. The original implementation missed the four-second deadline. The revised service passed without relaxing it. | The stalled job cannot activate or detach again until its first operation returns. Its original file remains intact. |
| Native seed enrollment | The original native reader survived file-handle eviction and the addition of a pool marker and hard link. A compacted job retained its seeding state. A replacement reader could not inherit the original permission. | The [read-only reopening path](seed-reader-pins.md#legacy-native-readers-during-enrollment) verifies a whole piece on a cache miss. This is a Unix test with a simulated enrollment marker. A legacy cold start remains held. |
| Incomplete pool or altered partial | The broker held new acquisitions when it could not account for every physical file. It held a resumed writer whose old partial had moved and rejected a changed prefix before the final write. | Final append requires an extra sequential prefix read. Keep general documents, state and temporary files outside the managed payload root. |
| Credential replacement | A separate test changed scopes, replaced a token and withdrew required configuration during an in-flight mailbox check. The old authorization could not activate. | A controlled probe replaced the mailbox in that test. The installed clients still require valid leases and the new profiles require their own credentials. |
| Scheduled membership renewal across the two hosts | A private HTTPS relay on node 1 rejected a wrong token. The production worker running inside the node 2 test harness recovered from expired standing. On its next scheduled check it installed a second grant before expiry and rotated the epoch from revision 0 to 1 without rebinding the listener. Exactly two requests succeeded. The local rehearsal also passed. | The harness used synthetic witnesses and preissued packages. The relay cannot mint a replacement. No mailbox was used for this exchange. The installed clients still need the updated worker, a live issuer and a dedicated credential. |
| Reciprocal member approval | With two signed synthetic memberships and a real TLS connection, the sender refused a pinned client that omitted a permit, reflected the sender's permit or changed its role. Matching approvals allowed a transfer. Losing the sender session held the next block on that connection. Separate cases covered generation, swarm, issuer, direction and deadline mismatches. | Member protocol v2 requires [fresh permits](../../crates/monarr-swarm/README.md#authorize-both-endpoints) on both sides. The membership test uses loopback. The Fly.io inter-machine file test uses the separate isolated protocol. The offline permit can remain valid for up to an hour without a delivered revocation. |
| Wallet commit | A regression test withdrew the mailbox session while the wallet operation was queued. It found zero committed legs. An authorized retry succeeded once. The acknowledgment signer also checks the active member and scope. | The membership fixtures are synthetic. A live deployment still needs separate, authorized witnesses, settlement authority and budget. |
| Cold MonarrBT restart | A was explicitly stopped. After killing MonarrBT and restarting it with permission to resume, only B reannounced and delivered a verified block. Both trackers acknowledged their respective stops. No restart permission remained. | A process restart interrupts that process. Existing installed clients stayed outside the test. |
| Separate source-loss drill | In a local run with 25 distinct pools, a verified replacement supplied 23 further recipients after the publisher stopped. Twelve receiving processes and their brokers were killed and restarted. Each pool retained one file. | One host with up to four recipients in parallel. Each new relationship used a dedicated pinned test profile sharing the replacement's storage owner. |
| Separate journal restore | A disposable broker recovered three owners, the same object and the existing hard links. A stale allocation journal or torn allocation record blocked new writes while verified reads remained available. | The original marker must survive. See [recovery limits](seed-reader-pins.md) for old pools and coordinated rollbacks. |
| Revocation | The source revoked its export. A new preview failed and the received file still verified. | Revocation cannot recall delivered bytes or an open local file descriptor. |
| Separate Linux tests | Signed synthetic identities and a funded test policy exercised membership, [roster removal and replay rejection](../../crates/monarr-swarm/README.md#apply-a-signed-roster-update), evidence, budget reservation, failed delivery, replay and balanced wallet entries. | These are separate fixtures. The isolated file transfer earned zero. |
| Signed award delivery across the two hosts | Node 1 reserved 38 milli-BP. Node 2 verified the claim, posted one credit and a matching debit through the wallet socket and signed a receipt. Node 1 reconciled it. Replaying all three operations left one reservation, one acknowledgment and zero pending. Only the public verification material, review, claim and receipt crossed hosts. | The operator used an isolated test key. A test harness supplied the member session, witnesses and service history. The production commands and wallet code ran against a separate synthetic budget. No actual points were issued for the file transfer. |
| Timed local witness test | Two synthetic members observed a 65 MiB file with a 73-byte tail over authenticated SwarmNoise. Each observer verified eight random pieces. The second observation began at least 24 seconds later. The issuer reviewed the evidence in the fixture. The allocation journal returned the same signed claim twice and recorded one reservation. The request bounty journal retained only its own challenge. | This [test](mycelium-rewards.md#review-and-limitations) ran locally with separate observer transports and signing keys. It did not establish independent operators, a production budget or a live wallet payment. |
| Existing lab | Both installed Monarr clients reported recent CAPMail polls before and after the rehearsal. After cleanup both showed expired standing and zero seconds of epoch validity. | An installed client's last poll cannot prove a new standalone profile can authenticate or has permission to transfer. |

## Repeat safely

Use only the two approved lab apps `monarr-mycelium-node1` and `monarr-mycelium-node2`. Authenticate Fly CLI through its usual account on the workstation. Leave production credentials out of the test profiles. Use a short private path on a filesystem with stable device and inode identities. The project requires the Rust turnstile, the locked dependency cache, Python 3.9 or later and shell utilities. For the cross-build install the Rust `x86_64-unknown-linux-musl` target, the host Rust linker and Zig. The macOS run used Zig 0.14.1. Set `ZIG_BIN` to an existing executable if needed.

1. Run the independent and combined services locally. This also exercises a ten-episode season, an overlapping individual episode, a conflicting manifest, an interrupted receipt and a library alias.

   ```sh
   umask 077
   python3 -B scripts/test_audit_mycelium_pool.py -v
   python3 -B scripts/test_mycelium_pool_observer.py -v
   python3 -B scripts/test_mycelium_status.py -v
   scripts/verify_mycelium_ecosystem.sh
   python3 -B scripts/verify_mycelium_relay.py --via-monarr
   python3 -B scripts/verify_mycelium_rewards.py
   python3 -B scripts/verify_mycelium_rewards.py --measured
   python3 -B scripts/verify_mycelium_renewal.py
   python3 -B scripts/verify_mycelium_quorum.py
   python3 -B scripts/verify_mycelium_quorum.py --governance
   python3 -B scripts/verify_mycelium_quorum.py --epoch-hint
   python3 -B scripts/verify_mycelium_quorum.py --utc-rollover
   python3 -B scripts/verify_mycelium_quorum.py --integrated-timers
   python3 -B scripts/verify_mycelium_rewards.py --independent
   python3 -B scripts/verify_mycelium_rewards.py --integrated
   ~/bin/cargo-turn test --offline --locked -p monarr-storage --test storage_owner
   ~/bin/cargo-turn test --offline --locked -p monarr-swarm --test swarm_live_transfer_e2e timed_witness_checks_to_single_reservation -- --ignored --exact --test-threads=1
   ```

2. Build the lab targets. The [build script](../../scripts/build_mycelium_lab.sh) uses a separate target directory. It prints the matching Linux test executables on success and makes no connection to Fly.

   ```sh
   suites=$(scripts/build_mycelium_lab.sh) || exit 1
   suite=$(printf '%s\n' "$suites" | head -n 1)
   lib_suite=$(printf '%s\n' "$suites" | tail -n 1)
   bin_dir="${MYCELIUM_LAB_TARGET:-$PWD/target/linux-lab}/x86_64-unknown-linux-musl/debug"
   python3 -B scripts/verify_mycelium_fly.py --bin-dir "$bin_dir" --suite "$suite" --lib-suite "$lib_suite" --volume
   ```

3. With authorization for temporary SSH staging and private listeners, run the [two-host test](../../scripts/verify_mycelium_fly.py). Without `--execute` it only reports the intended targets. The lab nodes need SSH/SFTP, BusyBox with `inotifyd`, `setsid`, `su` and the existing unprivileged user. The SSH bootstrap creates private random directories, checks uploaded executable hashes, then launches the services with a clean environment. `--volume` runs in a newly created `/config/myc-test.*` directory as the lab service user. Omit it for a temporary memory filesystem as `nobody`. Never substitute an installed profile or point the test at media.

   ```sh
   python3 -B scripts/verify_mycelium_fly.py --bin-dir "$bin_dir" --suite "$suite" --lib-suite "$lib_suite" --volume --execute
   ```

4. Retain the output digests and confirm cleanup. The [status check](../../scripts/inspect_mycelium_fly.py) reads only the installed client's on-host status and filters it locally. The token stays on its machine. Exit 2 means at least one prerequisite is missing. Exit 1 means the observation failed. Exit 0 still requires the separate live acceptance tests. If SSH failed during cleanup, inspect the run-specific processes and directories before trying again. Never remove directories by wildcard. Both hosts must report a configured source, current standing, usable transport, no freeze and a clean rehearsal directory. The active transports must agree on UTC day, revision and governance generation. The latter must match the worker on each host. Older builds missing these values hold the check. The inbox, worker and governance poll must each be under 90 seconds old at the joint decision, including a three-second clock allowance. Both credentials must still be valid then. An unreadable cleanup directory fails the observation. During a pass, `renewing` holds the gate. Matching generation numbers alone cannot prove a common signed roster. Run `python3 -B scripts/test_mycelium_status.py -v` to test these decisions offline.

   ```sh
   python3 -B scripts/inspect_mycelium_fly.py --execute
   ```

5. To check three previously saved, trusted inspection reports without connecting to the lab, run the following locally.

   ```sh
   python3 -B scripts/inspect_mycelium_fly.py --verify-renewals baseline.json first.json second.json
   ```

   Each later report must show a fresh automatic issuer activation for each host after the preceding observation. The installed transport must match the signed lease. The check rejects replayed observations, stale mailbox checks and backwards movement in governance or epoch. Renewals may reuse a current key. Exit 0 means both transitions passed, 2 means the reports are insufficient, and 1 signals an input error. These summaries alone cannot establish distinct member identities, a working peer handshake or successful publication of tomorrow’s key. Keep the original captures private.

The root filesystem in the initial lab attempt reported device 21 for a directory and 22 for its file. The broker refused admission. [Linux OverlayFS](https://docs.kernel.org/filesystems/overlayfs.html) describes when these identities can differ. The successful run used a new synthetic file on a supported volume. Preserve the refusal on mixed mounts. Never copy a file to make a test pass.

## Compatibility holds

The broker is the only supported writer for an enrolled pool. A version 1 pool remains readable. Check `write_hold` and preserve its original marker, journal and key. Do not initialize a new pool over the originals. New cross-seeds require the same underlying file. Legacy paths that previously detached hard links, created clones or staged a second file on a different device now hold those operations. Check pending imports and configured link modes before an upgrade.

An existing skipped-file fragment can continue serving verified reads. A new selection requiring secondary storage, or a request that would copy that fragment back into a file, can be held. Old Mycelium fragments requiring concatenation remain in place. A whole matching file can be linked after verification. Hold unsupported filesystems and non-Unix installations outside this rollout. Files independently created or changed by another writer fall outside the controlled pool.

## Live acceptance in order

1. **Inventory and storage.** Record original jobs, owners, bindings, tracker obligations, file identities and verified peer reads before enrollment. Require one broker and one writable authority for a complete pool. Hold existing duplicates, external hard links, unsupported mounts, unresolved provenance, incomplete ownership and concurrent writers for review. Keep working seeders on their original paths. A hard link adds a name on the same filesystem. Clones, reflinks, cross-device copy fallback, staging a second file and temporary import copies are outside the approved route. Check [reader pinning](seed-reader-pins.md) and [Unix descriptor passing](https://man7.org/linux/man-pages/man7/unix.7.html). The same operating system account is a trust boundary.
2. **Live trust.** Obtain a current witness-signed lease and subnet attestations for each member, the operational epoch for the installed swarm, verified peer certificate pins and a separately authorized profile grant. Configure [scheduled membership renewal](mycelium-renewal.md) with an approved witness publisher. Confirm an initial installation and a second automatic renewal on each original identity. Follow the [enrollment procedure](../../crates/monarr-swarm/README.md#issue-a-signed-access-grant-offline). Verify both live mailboxes with `myceliumd check-mailbox --credentials "$PROFILE"`. After explicit approval for online signing, configure [standalone renewal](mycelium-profile-renewal.md) and run paired profiles with `--capmail --auto-renew`. On each deployed service observe a second scheduled lease and permit replacement without manual intervention. Disable all isolated-pair flags. Verify the grant scopes and transfer a new generated fixture. [Stage a preapproved next day](mycelium-renewal.md#stage-the-next-utc-epoch) on the authorities. Test both a same-day revision with unchanged governance and the UTC day transition. Record the last valid exchange under each old epoch and the first verified exchange under its successor. Record any gap. Never include secret material in evidence. Demonstrate renewal, epoch rollover, governance synchronization, denial on expiry or revocation and no transfer between swarms.
3. **Tracker.** Obtain an approved HTTPS origin, a private test torrent, a permitted client identity and an independent test peer. Follow [MonarrBT activation](../../crates/monarr-bt/README.md#authorize-a-tracker-session). Check started, periodic and stopped responses, correct counters and verified data at the other peer. Coordinate a planned wait with the test tracker. Confirm there is no early reannounce after restart. Check that the other tracker keeps serving the original inode, a withdrawn permission stays withdrawn and the still-permitted job resumes after the delay. Check captures for excluded destinations and discovery leakage. Preserve the discovery restrictions in [BEP 27](https://www.bittorrent.org/beps/bep_0027.html) and the event semantics in [BEP 3](https://www.bittorrent.org/beps/bep_0003.html). Never use a real user's unapproved swarm to test this.
4. **Rewards.** Require the [independently reviewed evidence and dedicated budget](mycelium-rewards.md). Run shadow settlement first. Prove a reservation, delivery retry, one balanced posting, reconciliation and a legitimate cross-installation spend only after authorization. Prove rejection of duplicate coverage and invalid, revoked or self-issued service. Recurring job issuance, live qualification of authenticated report delivery across hosts, live verification of grouped episode credits and [advance funding with rolling limits](mycelium-rewards.md#fund-an-offer-before-service), [correction and appeal on the original installations](mycelium-rewards.md#correct-an-acknowledged-award) and a reconciled spending network remain separate work.
5. **Operations.** Complete the [25-node failure exercise and 24-hour soak](../design/mycelium-rescue-plan.md#6-delivery-and-release-gates) in an approved cohort. Include a clean third machine with the publisher offline, network partitions, clock changes, quota exhaustion, cold boot, incompatible versions and an owner journal restore. Restore only metadata and journals. Reconcile against original inodes in place. Compare peer latency, verified throughput and first-piece time against each incumbent's baseline.

## Stop and rollback

On any identity, budget, privacy or continuity failure, freeze new grants, downloads, allocations and imports. Keep existing authorized readers open. Stop only the affected network job with `unseed`, check its restart permission and tracker response, and preserve the incident evidence. Revoke a faulty Mycelium export by its own ID. Reconcile every open writer, partial file, receipt and alias against the same broker journal. Never delete or recreate a journal to escape a hold. Upgrade or roll back all four product binaries as a compatible set. Keep the optional renewal relay compatible and preserve its replay journal. Do not start a legacy writer on an enrolled pool. A journal with a v4 protection seal requires a v4-capable broker even after rollback. Preserve the current allocation marker and seal together. An earlier broker reporting the same product version can still be incompatible. No production service was replaced in this rehearsal.
