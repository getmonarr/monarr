# Torrent storage audit and verification plan

Companion to [One physical file across Monarr, MonarrBT and Mycelium](single-copy-torrent-storage.md). Baseline `a8dda7f`. The code links identify implementation sites at that revision. The observations and baseline runs describe current behavior. The recovery and release sections specify work still to do.

## Change map

### Monarr and external owners

| Code reviewed | What the implementation needs to change |
|---|---|
| [External registration](../../bin/monarr/src/runtime/bootstrap.rs#L715) and [Mycelium registration](../../bin/monarr/src/runtime/bootstrap.rs#L810) | Install one storage authority before either path can schedule work. Require it at the lowest writer. Keep the [private database boundary](../../bin/monarr/src/runtime/control_transfers.rs#L1246) on replay, logging and failure. |
| [Transfer ownership](../../crates/monarr-db/migrations/0043_transfer_ownership.sql), [recovery](../../crates/monarr-db/migrations/0045_transfer_recovery.sql) and [acquisition reservations](../../crates/monarr-db/migrations/0068_w06_acquisition_ownership.sql#L22) | Preserve job idempotency and owner selection. Add a separate physical reservation. A movie torrent and a pack can be different valid jobs competing for one file. |
| [Manual add](../../bin/monarr/src/runtime/control_transfers.rs#L1645), [media dispatch](../../crates/monarr-media/src/lib.rs#L1887), [racer dispatch](../../crates/monarr-racer/src/actions.rs#L1974) and [second submission](../../crates/monarr-racer/src/actions.rs#L2058) | Put the same preflight ahead of every dispatch. Bind the approval to the plan, owner and resolved metainfo. Reconcile an unknown result through [submission evidence](../../crates/monarr-clients/src/submission.rs#L52) before any retry. |
| [Transmission add](../../crates/monarr-clients/src/lib.rs#L5437), [qBittorrent location](../../crates/monarr-clients/src/qbit_control.rs#L1697), [category](../../crates/monarr-clients/src/qbit_control.rs#L2724), [batch](../../crates/monarr-clients/src/qbit_control.rs#L2947), [session](../../crates/monarr-clients/src/qbit_control.rs#L4316) and [migration](../../crates/monarr-clients/src/migrate.rs#L597) | Require proven path and write restrictions at the adapter. Include side effects of category and session changes. Reject unsafe batches before the first action. Exclude active protected sources from migrations that pause or [remove them](../../crates/monarr-clients/src/migrate.rs#L799). |
| [Import default](../../crates/monarr-core/src/config.rs#L1422), [move branches](../../crates/monarr-storage/src/lib.rs#L2146), [copy fallback](../../crates/monarr-storage/src/lib.rs#L2207), [prepared publication](../../crates/monarr-storage/src/publication.rs#L469) and [source retirement](../../crates/monarr-storage/src/publication.rs#L934) | Both import implementations can create independent payloads. Intercept before preparation, including [companion files](../../crates/monarr-media/src/sonarr_radarr/publication.rs#L1199) and [replayed retirement](../../crates/monarr-media/src/sonarr_radarr/publication.rs#L772). Extend [confined strict linking](../../crates/monarr-storage/src/lib.rs#L3250) with object identity and ownership checks. |
| [Cross-seed default](../../crates/monarr-core/src/config.rs#L2320), [validation](../../crates/monarr-crossseed/src/injection.rs#L794), [matching](../../crates/monarr-crossseed/src/matcher.rs#L775), [link audit](../../crates/monarr-crossseed/src/injection.rs#L1840), [replay](../../crates/monarr-crossseed/src/injection.rs#L1964) and [rollback](../../crates/monarr-crossseed/src/matcher.rs#L979) | The strict default still leaves selectable alternatives. Reject reflink for managed data at validation and execution. Audit all new names per object together, including repeated slots. Keep pre-existing names and stopped-target safeguards. |
| [Archive scratch space](../../bin/monarr/src/runtime/bootstrap/torrent_archive/owned.rs#L1139), [subtitle backup](../../crates/monarr-postprocess/src/postprocess.rs#L564), [sidecar copy](../../crates/monarr-postprocess/src/subtitles.rs#L2173), [transcode eligibility](../../crates/monarr-arr/src/postops/tdarr.rs#L1242) and [replacement](../../crates/monarr-arr/src/postops/tdarr/publication.rs#L1649) | Prevent scratch copies and in-place replacement, even for an object with a single path. Require a confined reader or hold the worker. Cover replay and cancellation. |
| [Scoped inventory](../../crates/monarr-clients/src/safe_remove.rs#L1430), [path checks](../../crates/monarr-clients/src/safe_remove.rs#L1732), [batch removal](../../crates/monarr-clients/src/safe_remove.rs#L2701), [Guardian](../../crates/monarr-guardian/src/withdrawal.rs#L324) and [purge](../../crates/monarr-storage/src/superseded.rs#L181) | Retain complete owner checks and [detach-only semantics](../../crates/monarr-clients/src/safe_remove.rs#L388). Include virtual bindings and stale writer generations. A [general transfer listing](../../crates/monarr-clients/src/lib.rs#L7550) cannot approve deletion. |

### MonarrBT

| Code reviewed | What the implementation needs to change |
|---|---|
| [Torrent lookup](../../crates/monarr-bt/src/lib.rs#L2168), [preallocation](../../crates/monarr-bt/src/lib.rs#L2329), [skip check](../../crates/monarr-bt/src/lib.rs#L2354), [entry insertion](../../crates/monarr-bt/src/lib.rs#L2523) and [magnet resolution](../../crates/monarr-bt/src/swarm.rs#L6338) | Reserve before any preallocation. A check at insertion misses earlier file creation. Resolve magnets into the same plan. Deny unverified completion on the protected path. |
| [Mapping](../../crates/monarr-bt/src/storage_io.rs#L320), [piece validation](../../crates/monarr-bt/src/storage_io.rs#L2936), [scatter](../../crates/monarr-bt/src/storage_io.rs#L3102), [partfile writes](../../crates/monarr-bt/src/partfile.rs#L275) and [materialization](../../crates/monarr-bt/src/storage_io.rs#L3296) | Carry object IDs and ranges through the mapping. Retain the piece verifier. Split protected reads and authorized writes. Legacy skipped ranges can be read in place. A selection that would spill or copy bytes is held. Track real lengths separately from [padded totals](../../crates/monarr-metainfo/src/metainfo.rs#L607). |
| [Hardlink protection](../../crates/monarr-bt/src/storage_io.rs#L1397), [cache path](../../crates/monarr-bt/src/storage_io.rs#L1531), [writable allocation](../../crates/monarr-bt/src/storage_io.rs#L2642) and [secondary check](../../crates/monarr-bt/src/storage_io.rs#L3235) | Legacy piece writes now refuse shared inodes on fresh and cached handles. Keep these checks when transitioning to owner-managed writes. |
| [Epoch capture](../../crates/monarr-bt/src/swarm.rs#L5930), [later epoch check](../../crates/monarr-bt/src/swarm.rs#L6385), [completion sync](../../crates/monarr-bt/src/swarm.rs#L6947), [fast resume](../../crates/monarr-bt/src/lib.rs#L4443), [relocation](../../crates/monarr-bt/src/lib.rs#L4622) and [remove](../../crates/monarr-bt/src/lib.rs#L3855) | Fence inside the disk worker before mutation. Make sync failure block promotion. Legacy relocation now refuses cross-device moves. Replace stat-only authorization and deferred path-only deletion with verified object operations. |

### Mycelium

| Code reviewed | What the implementation needs to change |
|---|---|
| [Season staging](../../crates/monarr-swarm/src/ingest/season.rs#L18), [pre-match materialization](../../crates/monarr-swarm/src/ingest/season.rs#L47), [maker reads](../../crates/monarr-maker/src/lib.rs#L823), [lookup](../../crates/monarr-swarm/src/ingest.rs#L1943) and [seed placement](../../crates/monarr-swarm/src/ingest.rs#L1294) | Resolve the intended manifest and hash pinned handles first. Today a regular destination can be returned without proving it is the source object. [Any hardlink error](../../crates/monarr-swarm/src/ingest.rs#L1304) enters a copy branch. Replace both outcomes with checked reuse or a hold. |
| [Local preparation](../../crates/monarr-swarm/src/ingest.rs#L2110), [final verification](../../crates/monarr-swarm/src/control.rs#L1055), [raw add](../../crates/monarr-swarm/src/backend.rs#L881), [bound add](../../crates/monarr-swarm/src/backend.rs#L951) and [resume](../../crates/monarr-swarm/src/backend.rs#L1003) | Keep preparation private until the complete signed layout verifies and all references are durable. Reject a stale generation or revoked authorization on every entry point. |
| [Hybrid verification](../../crates/monarr-bt/src/mycelium.rs#L39), [download persistence](../../crates/monarr-swarm/src/peer_transport.rs#L1912), [completion](../../crates/monarr-swarm/src/peer_transport.rs#L1994), [assembly](../../crates/monarr-swarm/src/peer_transport/assembly.rs#L140) and [web-triggered rebuild](../../crates/monarr-swarm/src/backend/repairs.rs#L176) | Today disk pieces and a new assembled file can coexist. Validate v2 file slices even when the v1 piece touches padding. Write once at the final offset and turn rebuild into in-place verification. |
| [Availability](../../crates/monarr-swarm/src/peer_transport.rs#L1244), [proof](../../crates/monarr-swarm/src/peer_transport.rs#L1484), [read fallback](../../crates/monarr-swarm/src/peer_transport.rs#L2522), [inventory](../../crates/monarr-swarm/src/backend/files.rs#L231), [removal](../../crates/monarr-swarm/src/backend.rs#L1066) and [startup](../../crates/monarr-swarm/src/lib.rs#L107) | Read verified ranges with fresh permission and integrity checks. Preserve full safety enumeration beyond the display limit. Keep interrupted work paused for reconciliation. Record release of a binding separately from deletion. |

## Baseline experiments

**19 existing tests passed** in three focused runs. Run these from the worktree root to reproduce the baseline. The first run covers two storage, five MonarrBT, three cross-seed and one swarm library test. The next exercises four [loopback transfers](../../crates/monarr-swarm/tests/swarm_live_transfer_e2e.rs#L159), including recheck after incomplete assembly. The last covers four removal scenarios with client test doubles.

```sh
~/bin/cargo-turn test -p monarr-storage -p monarr-bt -p monarr-crossseed -p monarr-swarm --lib -- \
  repeated_hardlink_import_keeps_only_the_source_and_destination \
  link_file_strict_and_move_enforce_confinement_and_exdev_only \
  hardlink_writes_refused_preserving_cross_seeds \
  disk_io_writes_verifies_and_reads_spanning_multifile_pieces \
  bep47_padding_files_virtual_zeros_never_touch_disk_or_partfile \
  set_file_priority_holds_legacy_partfile_and_stays_seeding \
  set_location_and_auto_tmm_preserve_hardlinks_and_content_layouts \
  verifies_pieces_hardlinks_and_injects_cross_seed_with_different_piece_size \
  durable_crossseed_interrupted_linking_recovers_partial_hardlinks_and_rejects_tampered_link \
  w10_crossseed_v1_first_then_v2_hybrid_padded_and_rollback_preserves_existing_links \
  exact_pieces_root_cross_seeds_zero_download_and_cow_protects_library_inode

~/bin/cargo-turn test -p monarr-swarm --test swarm_live_transfer_e2e

~/bin/cargo-turn test -p monarr-clients --lib -- \
  mixed_clients_hold_the_whole_review_and_name_the_missing_inventory \
  removal_rechecks_other_seeders_before_detach_even_with_force \
  safe_removal_skips_unlink_when_hardlink_appears_between_detach_and_unlink \
  batch_remove_aborts_before_first_detach_when_second_target_blocked
```

**A passing baseline still permits duplicates.** The [MonarrBT cached writer test](../../crates/monarr-bt/src/storage_io.rs#L4458) and [Mycelium local match test](../../crates/monarr-swarm/src/ingest.rs#L2497) expect a split on write. The latter [directly exercises a repair helper](../../crates/monarr-swarm/src/ingest.rs#L2568). Its use in a test does not establish an automatic live repair. For managed files require refusal before any writable open, zero additional object creations, the same original file ID, unchanged bytes and two independently readable views. Preserve confinement and corrupt-resume coverage. Also update the [private tracker gate](../../crates/monarr-bt/tests/private_tracker_release_gate.rs#L1051), [chaos case](../../crates/monarr-swarm/tests/swarm_chaos_e2e.rs#L1430) and [distinct reflink test](../../crates/monarr-crossseed/src/lib.rs#L8121). Those three were reviewed separately and were outside these focused runs.

**Disposable concurrency experiment.** On macOS arm64 with SQLite 3.51.0, an independent Python model used a 1 MiB synthetic file. Sixteen synchronized connections used WAL, full sync and immediate transactions to claim the same SHA-256 key via unique insert. Only the successful claimant could create an exclusive file and sync it. One won. A child created a hardlink after a committed intent and exited with code 73 before acknowledgment. A reopened connection saw the pending intent and the expected device and inode. Four additional links brought the total to six names on one object. Replacing one name with different data of the same size and restoring its modification time was detectable by physical identity. The other five names still matched the original identity and digest.

This experiment tests a reservation and identity pattern. It does not exercise the proposed Rust coordinator or prove crash durability. No live user library, external torrent client, remote mount or power-cut test was used. The production implementation must pass the following independent checks.

## Crash recovery matrix

Inject a process kill immediately before and after each journal commit, I/O barrier, rename, link, unlink, remote call and receipt write. Restart twice and repeat the original request. Repeat with a full disk or I/O error. Use disposable VMs for forced power loss between flushes. Existing external seeds must continue while the coordinator restarts. A terminated in-process reader must return without reacquiring data once its state is verified.

| Last possible effect | Required restart behavior |
|---|---|
| Grant obtained, local reservation absent | Reconcile the original operation and release or expire its provisional grant. No payload dispatch. |
| Reservation durable, file creation uncertain | Reopen the exact private slot under the locked parent. Adopt only with ownership evidence. If absent and the prior writer is fenced, resume the same intent. Never pick another filename. |
| Bytes written, sync failed or range commit missing | Treat affected ranges as unverified. Read, verify and commit them in place or request missing ranges into this same private file. No announcement of uncertain pieces. |
| Ranges committed, owner DB behind or file absent | Reconcile both journals with the actual object. Hold missing, swapped, shortened or remounted objects. Never trust a stale completion bit. |
| Frozen, verification or publication interrupted | Drain old workers, verify again, reconcile each alias by physical ID and parent. Continue missing work only under a current grant. No partially published pack. |
| Target add or resume timed out | Resolve the exact owner, marker, job generation and actual mapping. Do not retry blindly, remove an unidentified job or issue session-wide commands. |
| Catalog or tracker visible, acknowledgment missing | Look up accepted revision and owner outcome. Record it once or withhold the new service until resolved. Never double-count awards, traffic or seeding. |
| Detach recorded, name still present or unlink uncertain | Recheck every current obligation and the name's current identity. Finish only previously authorized cleanup on the precise old generation. Preserve replacements. |
| Lost key, stale backup, absent volume or incompatible binary | Freeze conflicting mutations. Retain all claims. Restore owner evidence and inventory before reopening. Never initialize over an existing store. |

## Release tests

Run the [standalone installation and failure matrix](mycelium-standalone-cutover.md#5-acceptance-suite) alongside these tests. Include independent clients and service processes, all installation orders, loss of a running component, mixed versions and removal of the product that first installed the storage service.

### Measure the entire operation

Build a deterministic test harness around the storage interface and run an independent filesystem trace around the daemon, clients and their children. Include incomplete, scratch, recycle, library and remote mapped roots. Use synthetic data with known full-file digests, repeated files, distinct same-length files, short terminal pieces and identifiable ranges. Separate independent test peers from the measured local pool.

- Record opens and flags, preallocation, truncation, writes and offsets, writable mappings, clones, kernel copies, anonymous temporary files, links, renames, unlinks, directory changes, flushes, descriptor lifetime and worker generation. Include files unlinked while still open. Keep raw paths and hashes inside the isolated fixture. A missing trace segment makes the run inconclusive.
- Reconstruct the physical objects and intended file ranges after **every event**. For existing content permit zero new payload objects. For each distinct missing file allow one destination, reused across retries. A single observed second instance, side cache containing already stored ranges or independently writable clone fails, even if deleted immediately. Multiple names for the same object pass. Sparse allocation, filesystem compression, inode counts at exit and disk usage alone cannot certify this.
- Keep a local tracker and independent requesting peers active on the original swarms. At controlled barriers request known pieces and compare them against the source. Check paths, IDs, bytes, original tracker lists, status, priorities and announce history. A new operation must never initiate an original-source stop, recheck, relocation or deletion. Verify the target independently with its own layout. Simulate an actual process outage separately from a failed new operation.
- Prove the harness detects intentionally introduced copy-then-delete, private clone, stale cached write, wrong-content alias and unintended tracker pause. Run the same fixtures through every route. Fail qualification if the harness misses any negative control.

### Required cases

| Suite | Exercise and pass condition |
|---|---|
| Shared file | Two trackers, a library path and Mycelium use different names and piece lengths for one file. Import, verify, seed to independent peers, detach each owner in turn and restart. Every remaining use stays valid. |
| Season and duplicates | Reuse an episode in a larger pack with a repeated slot, identical sidecars, empty file, virtual padding and a real file beyond index 1,000. Only distinct absent files allocate. Every required occurrence verifies before completion. |
| v1 uncertainty | Race two unknown same-length files, a known v2 root and a renamed v1 pack. Hold ambiguous work before allocation. Include an identical prefix with a different last byte. Verify mixed existing and missing boundary spans. No write lands on the existing file. |
| v2 and hybrid | Exercise pure v2, hybrid, short last blocks, padding, missing or inconsistent layers and a valid v1 piece with an invalid v2 slice. Reject invalid file evidence before persistence. A shortened wire identifier cannot merge distinct jobs. |
| Contention | Race independent actors, duplicate operations, conflicting budgets, overlapping packs in reverse order, paused jobs, two daemons and a delayed worker after remove and re-add. One live writer per missing file. No deadlock, mistaken takeover or orphaned reservation. |
| Retained file | Cancel and retry with a pending grant, a paused writer and a retained partial file. Expire the bonus, detach a reader, and delay the last close after authorized unlink in a fault fixture. No replacement object until every old handle is gone and final removal is durable. Resume the same object whenever retained. |
| Mutation | Try to write through a hot descriptor, mapped buffer, alternate hardlink or single-link seed. Swap a name preserving size and time. Separately change bytes in place. Detect drift, invalidate affected service and forbid automatic repair. No second object or corrupted upload. |
| Mount and path | Force cross-device link failure, permission denial, link limit, low space, read-only media, symlink or parent substitution, case and normalization conflicts, bind mounts, disconnected volumes and changed mount IDs. Use a proven direct map or hold. No copied fallback. |
| Same torrent ID | Have two private trackers use the same info dictionary. Try concurrent adds, a duplicate-success reply and cancellation on a shared client. Require independent authorized sessions or hold the second add. Verify no tracker-list mutation, no duplicate ownership and no rollback against the first job. |
| External adapters | Test actual supported client versions with isolated trackers. Cover stopped add, failed verification, missing path, incomplete directory, category move, client restart, session resume, lost RPC result and a client requiring a writable handle. Each unsafe combination remains unavailable. |
| Full seed queue | Saturate active slots and confirm another target would displace a healthy source. Refuse dispatch before the client can reshuffle jobs. Repeat with isolated spare capacity. Existing peers continue receiving data during successful admission, stop, restart of the new worker and rollback. |
| Bypass routes | Exercise manual, scheduled, racer, CLI, web, batch, MCP, archive, subtitle, transcoder, Guardian, superseded cleanup, legacy queues and downgrade. No caller can enable a clone, copy, skip-check, uncontrolled write or original deletion. |
| Recovery | Run every row in the crash matrix with disk faults, cancelled requests, stale state, old part caches and pre-existing duplicates. A verified old source remains readable. No automatic duplicate cleanup. Recovery converges to one committed result or an explicit hold. |
| Privacy and recognition | Use two isolated swarms with different names and rights for one local member. Revoke one grant during reuse and again with a warm cache. No unauthorized service, grant leakage, cross-swarm discovery, duplicate supply, synthetic downloads or repeated reward. |

**Release decision.** Require zero extra payload instances at any time, zero writes to sealed objects, zero source interruptions caused by a new operation, zero unverified advertisements or unauthorized removals and zero disclosure or double credit. Require positive successful transfers for every advertised configuration. Blocking every request is a failed implementation. Publish the exact platform, mount layout, client versions, supported operations and exclusions with the trace results. A failed gate disables the affected new route while preserving proven existing service.
