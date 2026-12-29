# Phase 02 · Give every job one durable owner

[Phase index](README.md#delivery-sequence) · [Remaining work](#remaining-work) · [Recorded checks](#recorded-checks) · [December evidence](evidence/ownership-and-recovery.md)

**If a client accepts a submission but its reply disappears, how does recovery avoid a second download?**

Depends on [P01](01-safety.md) · Core, database, kernel and runtime maintainers

SQLite, the filesystem and a remote downloader cannot share one commit. A response can disappear after a successful add. A process can die after installing a file. Persist intent before the external effect, then reconcile observed facts before retrying. Aim for one logical outcome under repeat delivery.

## Execution sequence

[Delivery plan](DELIVERY.md) · R01 admission and R04/R05 transfers. A completion event may be repeated or lost. Durable state must decide whether the exact binding, attempt and output can still commit. P00-A supplied the local fixtures. P01 identified the writers to check again on the intended installation.

**Next check.** Interrupt the [P07 repair workflow](07-tv-and-movies.md#remaining-work) after it records a claim and before it starts a replacement search. Retain the four existing claim and receipt results.

## Remaining work

1. **P02-A and P02-B · Reproduce loss of ownership.** Pause after acquiring a lease. Expire or replace the generation and let a second actor proceed. The stale actor cannot commit, emit an event or remove a file. Reopen the populated database and inspect owner, generation and output rows.
2. **P02-C · Distinguish pending from accepted.** Drop an add reply after the remote side accepts. Reconcile via instance, immutable caller intent and client identity. A new explicit add needs a different generation. An unknown reply stays visible for review. Never recover a job by hash alone.
3. **P02-D · Finish missing effects.** At the [repair claim](../../crates/monarr-db/src/usenet/video_retry.rs), publication and per-recipient acknowledgement boundaries, terminate and reopen twice. Require one attempt debit, one verified mapping per target and one recorded effect per recipient. Test cancellation before and after each durable transition.

**Exit.** Compare the independent client journal, database and files against [ownership and recovery](evidence/ownership-and-recovery.md). Repair a missing durable intent in its existing owner. Do not add a second queue or rely on a timer as evidence of completion.

### Recorded checks

| Task | Recorded evidence · 12–13 Dec 2026 | Action | Exit proof |
|---|---|---|---|
| P02-A | **[Scoped pass](evidence/delivery-2026-12-12.md#first-checkpoint)** · Both completion subscribers honored an existing recovery claim after the duplicate-publication fix. | Extend the [pack fixture](../../crates/monarr-media/src/usenet_tests.rs) and [torrent fixture](../../crates/monarr-media/src/torrent_recovery_tests.rs). Create an eligible pending binding with a live claim. Reopen the database and deliver `TransferAttemptReady` for the torrent and `TransferCompleted` on each applicable path through the normal event subscriber. | Collect exact file, mapping, history and effect counts before release. Observe zero new publications during the foreign lease. After release and repeated delivery require one publication per selected output. Record a reproducible failure or a passing control. |
| P02-B | **[Scoped pass](evidence/delivery-2026-12-12.md#recovery-and-approval-interruption)** · Competing workers produced one publication. The startup timer recovered five interrupted import points. | Race the [sweep](../../crates/monarr-media/src/recovery.rs) and event handler at selection and publication using a controlled barrier. Inspect `claim_transfer_work`, `claim_receipted_import` and [actor checks](../../crates/monarr-db/src/actor.rs). If needed, serialize acquisition with completion and verify binding, hash, generation and live authority again at the durable write. | Exactly one worker may commit. A stopped or replaced claim cannot publish through an ordinary handle. Preserve renewal after final commit, hold and reactivation behavior, and prompt restart recovery at all five abrupt exits. |
| P02-C | **[Scoped pass](evidence/delivery-2026-12-12.md#recovery-and-approval-interruption)** · Cancellation sent nothing. A lost reply produced one add. Re-adding rejected the prior receipt. | Interrupt dispatch before sending, after remote acceptance and before recording the reply. Inject duplicate events, channel lag, re-add and sibling outage. Exercise both bound and manual transfers against the [receipt transaction](../../crates/monarr-db/src/torrent_attempts.rs). | One remote acceptance per intent. An explicit re-add gets a fresh generation. Ambiguous replies stay held. No old event controls the new job or an unrelated instance. |
| P02-D | **[Scoped pass](evidence/delivery-2026-12-12.md#recovery-and-approval-interruption)** · Only missing outputs retried. Acknowledged and uncertain delivery receipts stayed distinct after restart. | Interrupt after file installation, catalog commit and remote notification acceptance. Recover [per-output effects](../../crates/monarr-db/src/import_effects.rs) with one reachable recipient and another losing its acknowledgement. | Preserve committed files. Retry missing work only. Acknowledged recipients see one effect, uncertain sends remain visible and blocked from blind retry. A manual unbound job cannot grant automatic import. |

C can run alongside A and B. D consumes both results and P01-C. Stop only the affected executor on conflict. Preserve the live lease and original files for reconciliation. Never clear the journal to make replay succeed.

## Current recovery boundary

**Local acceptance.** The [December recovery trial](evidence/delivery-2026-12-12.md#recovery-and-approval-interruption) held back both ordinary completion events during a foreign claim and proved one publication after release. It covered both winners of the race, manual transfers, the five abrupt exits and two notification recipients. The remaining integration work includes auditing every writer and checking a representative upgrade for missing owners, held mappings and foreign-key violations.

A [renewal after commit](evidence/ownership-and-recovery.md#revocation-and-renewal-timing) can see its own claim disappear. Report the queued result once and stop any unfinished observation. The deterministic test also verifies that a second sweep produces no duplicate effect.

The [discovery race](evidence/ownership-and-recovery.md#discovery-during-an-interrupted-publication) now shares the importer's durable reservation. At the downloader boundary, [post-read confirmation](evidence/remote-queues.md#checks-before-saving-a-completion) verifies the same output is still authorized before creating an offline receipt.

The [torrent fixture](../../crates/monarr-media/src/torrent_recovery_tests.rs) uses two counted clients and a file-backed database. [Migration 0043](../../crates/monarr-db/migrations/0043_transfer_ownership.sql) scopes ownership to instance, driver and generation. An explicit instance can independently own the same content. Automatic selection still holds a duplicate. A new generation requires an ended predecessor and keeps the old receipt. A hash alone cannot drive a later generation. Definite refusal and uncertain submission have separate outcomes.

[Import notifications](../../crates/monarr-db/src/import_effects.rs) have durable per-file and per-channel records. [The recovery sweep](../../crates/monarr-media/src/recovery.rs) now uses [indexed claims](../../crates/monarr-db/src/transfer_recovery.rs) on startup, lag and timer ticks. Receipt recovery only observes remote work. Acceptance creates a separate import obligation. See [local qualification](evidence/ownership-and-recovery.md) for the exact limits and rollback procedure. The sections below retain the original development sequence.

The [verified peer check](../../crates/monarr-clients/src/verified_output.rs) reconstructs the existing ordered proof from the declared files. A peer with missing proof cannot fall back to a directory scan. The check runs outside the SQLite actor on a blocking worker and checks the generation again after reading. A busy admission controller leaves the binding pending. The ordinary SABnzbd, NZBGet and local native paths do not acquire a peer digest by inference. A long read still serializes completion handling, and blocked packs may incur a full reread on retry. Measure that cost on a large mounted pack before release.

[Manual torrent admission](../../bin/monarr/src/runtime/control_transfers.rs) now uses the same [attempts](../../crates/monarr-db/src/torrent_attempts.rs) with no catalog target. A lost add reply cannot authorize a second send. A later generation requires a fresh reference. A definitive rejection or confirmed removal retains the old receipt. The [external queue ledger](evidence/remote-queues.md) keeps the immutable submission marker independent from the binding. A direct upload cannot take a pending catalog claim. Target deployment, verification of external client policies and process-kill tests on actual mounts remain separate release gates.

[Five abrupt importer exits](evidence/ownership-and-recovery.md#importer-exit-and-automatic-recovery) now exercise the actual startup timer with the original downloader offline. After each child exit the parent reopened the database, recovered one two-episode binding, preserved already installed identities and exposed exactly two notification effects only after coverage was recorded. This closes the local process-exit check. Use the separate storage and notification results when qualifying an installation.

The [peer recovery fixture](../../bin/monarr/src/runtime/tests/verified_pack.rs) now kills the producer and importer after handoff. Startup and channel lag recovered one two-episode grab for each protocol. Only the approved season advanced. Two local recipients each received both episodes once. The [request worker](../../crates/monarr-arr/src/ops/seerr.rs) now reconciles on startup, import, channel lag and a five-minute interval in pages of 64 IDs. A separate 67-row case crossed the page boundary.

[Migration 0051](evidence/ownership-and-recovery.md#claim-identity-across-a-hold) protects a restored job from an earlier worker holding a recycled claim number. The receipt can transfer its claim to one newly created import. A later release from hold must obtain a new claim. The [Linux upgrade](evidence/ownership-and-recovery.md#linux-upgrade-with-live-claim-records) retained three leases and all eight queue members while initializing the counter from the highest existing revision.

[Playlist occurrences](../../crates/monarr-db/migrations/0052_playlist_occurrences.sql) now have stored identity. The [request reservation](../../crates/monarr-db/migrations/0053_request_reservations.sql), [approval](../../crates/monarr-db/migrations/0054_request_approvals.sql), [provisioning receipt](../../crates/monarr-db/migrations/0055_request_provision_receipts.sql) and [job link](../../crates/monarr-db/migrations/0056_request_provision_jobs.sql) migrations support the [P08-B recovery case](08-requests-and-compatibility.md#execution-sequence). Preserve those records across upgrades.

## 02.1 · Define identities at the crate boundary

[Initial transfers](../../crates/monarr-db/migrations/0001_initial.sql) key by hash. [Bindings](../../crates/monarr-db/migrations/0002_arr_ecosystem.sql) add an item. [File bindings](../../crates/monarr-db/migrations/0032_audit_timing_bindings_and_indexes.sql) key by hash and slot. The same torrent can belong to two instances. [Usenet jobs](../../crates/monarr-db/migrations/0035_usenet_jobs.sql) already have ownership, generation and manifest checks worth reusing.

Start from [migration 0036](../../crates/monarr-db/migrations/0036_torrent_attempts.sql) and the [receipt transaction](../../crates/monarr-db/src/torrent_attempts.rs). For bound grabs, the job UUID fences one submission and acceptance commits the binding and history together. The original migration enforced global uniqueness. The replacement preserves one automatic claim and uses separate immutable binding IDs for slots. Qualify both a legitimate same-hash re-add and simultaneous distinct clients.

[Migration 0037](../../crates/monarr-db/migrations/0037_usenet_queue_ids.sql) adds durable native queue IDs. A removed job's ID cannot control a later submission of the same NZB. Reuse these IDs for the [live HTTP interfaces](../../crates/monarr-web/src/usenet_compat.rs). Keep the offline views confined to inspection. Retain the link to the [database generation](../../crates/monarr-db/src/usenet.rs) during migration and distinguish it from the engine's in-memory counter. Verify that the same ownership check holds through import, history expiry and restore. These IDs do not solve torrent collisions or establish a catalog binding.

[Migration 0038](../../crates/monarr-db/migrations/0038_usenet_file_ids.sql) assigns durable IDs to individual inputs. [Migration 0039](../../crates/monarr-db/migrations/0039_usenet_file_holds.sql) persists holds with the checkpoint. Preserve these identifiers when a queue is reordered. The input's current position must never confer permission to resume or import it. Exercise revoked scope, mixed generations and stale IDs against the final ordering contract. The Rust queue owner handles schema changes.

[Migration 0040](../../crates/monarr-db/migrations/0040_usenet_file_order.sql) separates native dispatch order from file identity. After the Rust Phase 10 handoff, [0041](../../crates/monarr-db/migrations/0041_pending_imports.sql) added a partial index on unblocked, pending bindings for the [existing import sweep](../../crates/monarr-db/src/transfers.rs). It preserves the oldest pending target per hash and leaves ownership keys unchanged. That earlier query sorts grouped results and returns the entire pending set. Keep it for comparison with the bounded scheduler. The [local comparison](EXECUTION.md#independent-verification) establishes an index benefit on a mostly completed queue. The [later comparison](evidence/delivery-2026-12-12.md#recovery-and-approval-interruption) measured 50,200 active hashes and a bounded 32-job page. Verify retry and batch limits on the selected workload.

The independent service case uses existing [media fixtures](../../crates/monarr-media/src/usenet_tests.rs) first. Check one owner per effect and recovery without changing queue storage. The original collision was reproduced locally. [Slot writes](../../crates/monarr-db/src/transfers.rs) now check the target and its active attempt. Legacy rows without an established owner stay held.

For [verified peer handoff](06-remote-usenet.md#verified-peer-handoff), keep the downloader's ID, generation, marker and digest associated with the importing instance's attempt. The downloader must refuse a handoff when its own catalog already holds the binding. Reuse the existing completion manifest and importer. Preserve a hold when the extension is revoked, identities disagree or the receiver lacks a target. Never infer an import intent from a matching filename.

The following logical records define the contract to verify. Map them to existing durable records before proposing any new storage.

| Record | Identity and required behavior |
|---|---|
| Job | Opaque `job_id`, driver, immutable configured `instance_id`, active `generation`, content key, category, action policy revision, actor and release provenance. Separate torrent v1/v2 identifiers and NZB digest. Never infer owner from a title. |
| Attempt | `(job_id, generation)`, opaque `remote_id` when known, submission marker, phase, failure class, retry time, lease and revision. Enforce uniqueness of a live remote reference within driver and instance. A cancelled generation remains tombstoned. |
| Target | Binding ID, catalog item, set of nodes, edition, language, quality, intent fingerprint and monitoring policy. A job may serve several targets. A manual unbound transfer has zero automatic targets. |
| Output and coverage | One manifest entry per attempt and stable output slot, with relative path, role, size, identity and verification evidence. Join outputs, media files and targets many-to-many. One file may cover two episodes. One audiobook may require several files. |
| Effect | Unique key from job, generation, effect kind and target or slot, plus claim revision, durable result, retry class and next attempt. Record safe restoration information for P01 file actions. |

Add typed references to [core data](../../crates/monarr-core/src/arr.rs), [backend traits](../../crates/monarr-core/src/traits.rs) and [events](../../crates/monarr-core/src/events.rs). Expose a capability query and typed operations through [ControlPlane](../../crates/monarr-kernel/src/control.rs). The runtime composes clients, media services and workers. Keep transport code independent of catalog implementations. Preserve legacy hash lookups for unique read results. Return an explicit conflict on ambiguity and require instance-scoped mutation.

## 02.2 · Migrate without inventing owners

1. Capture and restore a consistent copy through the existing database actor. Verify the structures and indexes for active content, scoped remote identity, pending effects by due time, held reasons and target coverage. For a demonstrated gap, use the next available migration in [schema registration](../../crates/monarr-db/src/schema.rs). Preserve old records for comparison.
2. Backfill by exact evidence from [Usenet checkpoints](../../crates/monarr-db/src/usenet.rs), transfer provenance and current inventory. Preserve paused state, paths, removed markers and old file IDs. Never split a single previously collapsed hash into fictional copies. Put missing, conflicting or malformed evidence in an explicit unresolved set with the original row reference.
3. Change [transfer persistence](../../crates/monarr-db/src/transfers.rs) and acquisition, blocklist, file-slot, history and queue reads together. Old uniqueness constraints cannot represent the new cardinality. Use additive replacement tables and explicit migration mappings, consistent with [SQLite schema-change guidance](https://www.sqlite.org/lang_altertable.html). Keep one authoritative writer. Legacy projections must flag collisions.
4. Compare fresh, upgraded, interrupted and twice-opened databases. Require every original link accounted for as migrated or held, no foreign-key violations and no accidental submissions. Remove legacy writes only after parity checks. Delay destructive schema cleanup beyond rollback qualification.

## 02.3 · Separate state machines

| Observation | Job or action | Binding and availability |
|---|---|---|
| Policy allows dispatch | Reserve one active content intent per instance and compatible options in a short transaction. Attach equivalent targets or hold conflicts. | Record selected targets before sending. No availability. |
| Explicit accept, definite reject or lost reply | Save remote reference and accepted history once, release a rejected reservation with reason, or hold uncertain submission and reconcile exact marker. | Accepted can advance to downloading. Unknown cannot trigger a second add. |
| Bytes present | Verify plain files or enter verification, repair and extraction. Preserve pause and cancellation. | Pending processing until manifest validation. Seeding is an independent transport fact. |
| Manifest committed | Publish repeatable work for eligible outputs. Run P01 checks per destination. | Only proven mappings count. A partial job retries missing outputs only. |
| Permanent failure | Record failed history once. Apply class-specific replacement budget, current approval and blocklist policy. | Preserve valid partial results. Credentials, missing mounts and ambiguous ownership need remediation before retry. |
| Removed or replaced | Advance generation on explicit re-add and retain old identifiers for stale-event rejection. | No old callback may update a new generation. |

## 02.4 · Reconcile every entry point

Commit state, deduplicated history and pending effects together. A bounded [Tokio broadcast](https://docs.rs/tokio/latest/tokio/sync/broadcast/index.html) can lose messages. Use it to wake consumers of the durable work list, following the [transactional outbox pattern](https://docs.aws.amazon.com/prescriptive-guidance/latest/cloud-design-patterns/transactional-outbox.html). Poll, webhook, manual retry, startup and the existing periodic [media reconciler](../../crates/monarr-media/src/lib.rs) call the same implementation.

Claim due work in bounded batches with generation and revision checks. Perform network, media and filesystem work outside the database actor. Renew leases for long effects. Recheck ownership before committing. A stale lease alone never proves that the prior external action failed. Reinspect uncertain outcomes before retry. Preserve ordered dependencies per target and use capped backoff with a visible next action. Log opaque job references, latency, oldest due work and failure class.

Use the [existing scheduler](../../crates/monarr-kernel/src/scheduler.rs) and [shared admission controller](../../crates/monarr-kernel/src/admission.rs). A lease fences a durable effect. A permit budgets the running operation and expires with the process. Recheck generation after admission, avoid nested acquisition of the same slot, and release capacity on cancellation. Test cancellation while queued and after a remote effect but before its receipt. In both cases restart from observed facts.

## Exit and rollback

Extend [migration rollback tests](../../crates/monarr-db/src/tests.rs) and [interrupted import tests](../../crates/monarr-media/src/usenet_tests.rs). Replay the same hash on two instances, concurrent equivalent adds, accepted add with lost response, stale completion after removal, full event channel, crashed post-copy transaction and blocked second destination. Assert one accepted dispatch per intent, no cross-client effects, exact mappings and bounded retry. Inspect query plans with a representative queue and compare actor latency to the pre-change baseline.

Disable new claims on failure. Save the attempt ledger and reconcile remote effects while the old writer is stopped. Return to an earlier database only after proving all newer operations are replayable or explicitly held. Unresolved collisions stay read-only. P03–P06 and P14 can now build independently against the same contracts.
