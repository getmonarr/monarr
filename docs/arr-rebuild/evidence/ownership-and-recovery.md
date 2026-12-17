# Local library and transfer qualification

[Execution record](../EXECUTION.md) · [Library safety](../01-safety.md) · [Durable jobs](../02-durable-jobs.md)

These cases use disposable SQLite databases, generated files and counted clients. They do not authorize migrating an installation. A failure during a SQLite transaction, a cancelled future, a clean database reopen and killing a daemon are distinct fault models. Keep their results separate.

## Revocation and renewal timing

**P01.** A retention rule can be disabled while a move waits for a worker. The [worker](../../../crates/monarr-arr/src/ops/maintainerr.rs) now acquires its slot before asking the database to revalidate the original approval. It rechecks the file and live execution controls before moving it. The database actor performs no file I/O. The [controlled revocation test](../../../crates/monarr-arr/tests/ecosystem_tests.rs) disables the rule while the worker waits. All eleven retention tests passed. The original retained its identity, catalog path and bytes, no recycling directory appeared and the same staging receipt remained blocked after reopen. A database read and a filesystem rename still cannot be atomic. Keep the receipt for reconciliation if permission changes in that interval.

**P02.** The [recovery loop](../../../crates/monarr-media/src/recovery.rs) gives a ready import result priority over a lost renewal. The [counted-client test](../../../crates/monarr-media/src/torrent_recovery_tests.rs) delivers a real actor commit during the renewal tick. Renewal sees the consumed claim. The pending caller receives exactly one imported file and one notification record. A genuinely unfinished observation stops. A new sweep imports zero files, with one add on the owner and none on its sibling. An earlier test implementation failed the event loop's thread-safety check. A second exposed a debug stack overflow. The current selector polls the timer directly and puts the import future on the heap. All five focused recovery cases passed on the default stack.

## Storage and coverage

| Check | What the fixture compares |
|---|---|
| [Publication](../../../crates/monarr-storage/src/publication.rs) | The library path stays absent during preparation. The installer refuses a different file at that path and a swapped parent. The seed still contains `original` with two links. The separate-volume move retains the source until publication and refuses to retire a substituted source. On a single volume the same fixture takes its copy branch. |
| [Catalog revisions](../../../crates/monarr-db/src/catalog_coverage.rs) | A replacement on the same inode and an unchanged hardlink have different outcomes. A changed revision loses availability and cached evidence across reopen. A pre-0042 file requires independent SHA-256 evidence through `verify_legacy_media_file`. Preserve the source and the database when evidence is unavailable. |
| [Playback](../../../crates/monarr-mediaserver/src/lib.rs) and [worker](../../../crates/monarr-postprocess/src/worker.rs) | Playback verifies the opened file before streaming. An invalidated processing lease cannot report success. Bytes already streamed cannot be withdrawn. |
| [Movies](../../../crates/monarr-media/src/domain_automation.rs) and [TV](../../../crates/monarr-media/tests/sonarr_radarr_fidelity.rs) | HD and UHD survive both import orders. A late lower quality release cannot remove the higher quality version. E01 alone cannot retire the shared E01–E02 file. The original and required subtitles survive a failed publication. Unknown ownership requires review. |
| [Retention](../../../crates/monarr-arr/tests/ecosystem_tests.rs) | The targeted cases include preview, automatic revocation, same-inode edits, changes while Guardian is awaited, and recovery from a failed commit. The queue cannot override a revoked rule. A blocked destination is a hold. |
| [Requests](../../../crates/monarr-arr/src/ops/seerr.rs) and commands | Repeated reconciliation preserves pending and declined rows. HD cannot fulfill a UHD request. Commands without a supported effect cannot report a created backup or a renamed file. |

### Holds before removal

[Runtime retention](../../../bin/monarr/src/runtime/adapters/retention_owner.rs) compares a fresh downloader inventory with the binding, instance, marker and attempt generation. A missing owner or uncertain observation blocks the action. The [Plex observer](../../../crates/monarr-plex/src/lib.rs) and [local media server](../../../crates/monarr-mediaserver/src/lib.rs) supply playback guards. An enabled Plex observer must supply a fresh idle result. Missing, stale and failed samples hold retention. A new external stream can still start after the last check. Keep automatic retirement in preview.

[Sonarr](../../../crates/monarr-media/src/tv_automation.rs) and [Radarr](../../../crates/monarr-media/src/domain_automation.rs) queue listings record a selection for each bound torrent. A removal checks the recorded client, generation, job, binding and live owner before detaching. Stale IDs, private torrents and incomplete inventories cause a hold. A blocklist write requires the appropriate binding. An actual detachment also requires readback of absence. No payload deletion is requested. A bulk command rejects malformed IDs before dispatch. If a later remote action fails, earlier successful actions may already have taken effect. Re-read each row before retry.

The [interrupted two-file retention test](../../../crates/monarr-arr/tests/ecosystem_tests.rs) cancelled execution after the first verified move. After SQLite reopen, the staging record and both catalog rows remained. Preview moved nothing. An unrelated file at the second destination blocked execution and remained unchanged. After the test moved that file aside, the same operation staged both original identities exactly once and a further run had no work. This test covers cancellation and reopen. It does not simulate loss of power.

### Restore a recycled item

Use the [operator endpoint](../../../crates/monarr-web/src/handlers_media.rs) `POST /api/v1/retention/queue/{operation}/restore`. Read the exact UUID from `verdict_json.proposal.operation` or use its full `rq:<uuid>` queue ID. An empty body, `{}` or omitted dry-run flag requests a preview. A write requires the named field `{"dry_run":false}`, enabled retention, writable runtime and compatible rule and global settings. The [engine](../../../crates/monarr-arr/src/ops/maintainerr.rs) chooses the original and recycle paths from the durable operation. The API rejects path overrides, positional arrays and invalid field types. Leave purge disabled.

For an interrupted move or completed recycle, preview the same operation first. The engine validates the item, episode coverage, current file revisions, directory identities and any files already back in place. A conflict leaves both copies for inspection. It records `restoring` before the first [exclusive move](../../../crates/monarr-storage/src/lib.rs) and commits catalog visibility only after every file matches. A crash or failed final transaction can leave files at their original names while the record still needs recovery. Recheck the same operation. A completed retry moves nothing. Restored items opt out of automatic retention. A legacy receipt without a prior catalog snapshot leaves the item unmonitored in `restored_hold` for review.

[Local cases](../../../crates/monarr-arr/tests/ecosystem_tests.rs) passed for partial staging, interruption after the first reverse move, failed final SQL, replay, changed coverage, a replaced parent, same-inode edits, symlinks, collisions and older receipts. [Operator tests](../../../crates/monarr-web/src/parity_tests.rs) and [runtime tests](../../../bin/monarr/src/runtime/tests.rs) check authority, preview and the mutation lock. Validate filesystem behavior on the intended mount before use. This test cannot exclude power loss or a concurrent external writer during the final move.

## Importer exit and automatic recovery

The [process exit fixture](../../../crates/monarr-media/src/usenet_tests.rs) launches the test executable as an isolated importer with a private SQLite database. Five test-only checkpoints in [publication](../../../crates/monarr-media/src/sonarr_radarr/publication.rs) stop the child with exit code 86, bypassing normal Rust cleanup. Every run begins with a two-episode completion and one required subtitle. The queue has no matching job and refuses further submissions.

| Stop point | Installed subtitle | Installed first video | Committed media rows | Runnable notifications |
|---|---|---|---|---|
| Intent persisted | No | No | 0 | 0 |
| Subtitle published | Yes | No | 0 | 0 |
| Video published | Yes | Yes | 0 | 0 |
| SQLite transaction after media insert | Yes | Yes | 0 after reopen | 0 |
| Transaction committed before coverage | Yes | Yes | 1 with a reserved notification | 0 |

All five runs passed. The startup timer completed the pack without another event or a manual retry. Every previously installed file kept its inode. Both source identity and the unrelated file's bytes were unchanged. Each run ended with two exact episode mappings, one imported binding, one grab and two distinct pending notifications. A further database reopen and explicit reconciliation left those IDs unchanged and produced no more files. The fixture exercises abrupt process exit on a local filesystem. Physical power loss, a kernel crash, storage disconnection mid-write and cross-host durability need separate evidence.

The [two-process fixture](../../../bin/monarr/src/runtime/tests/verified_pack.rs) now starts a native producer and an importer separately for each of the SABnzbd and NZBGet peer protocols. After the importer saves the handoff, the supervisor kills both children and checks their unsuccessful exits. Reopening the producer without a provider or listener shows one completed job with two files. The receiver reopens with the producer offline. Startup recovers episode one. An occupied path blocks episode two. A same-size rewrite with its old timestamp also fails. After the correct bytes return, 65 unrelated events on a 64-slot channel force a missed event. The lag sweep completes the second mapping while the original delay is still in force. A final reopen finds one grab, one imported binding and two exact slots.

[Request reconciliation](../../../crates/monarr-arr/src/ops/seerr.rs) subscribes before its startup sweep, pages through 64 IDs at a time and repeats on import, lag and a five-minute timer. In the paging fixture 67 requests were examined and 65 changed. In the two-process fixture only the approved season progressed from partial to available. Pending and declined requests kept their states. For each protocol, two local webhook destinations each acknowledged both episodes with HTTP 204. The four distinct deliveries and four history rows survived replay without a repeat send. These are actual local HTTP exchanges with test receivers. Independent downloaders, actual recipient behavior and mounted storage still need qualification together on a selected binary.

The [lost webhook response fixture](../../../crates/monarr-arr/src/ops/notifiarr.rs) complements the importer test. A loopback receiver accepted the POST and closed without replying. A temporary SQLite trigger interrupted the final hold. After reopening the database, the notification worker retained the uncertain claim, moved the effect into review and sent no second POST. The fixture checked the outbound request and stored history for private values. An operator must reconcile a real destination before retrying an uncertain delivery.

### Discovery during an interrupted publication

The [exit test](../../../crates/monarr-media/src/usenet_tests.rs) interrupts preparation, sidecar installation, video installation, the transaction and the committed state. An ordinary scan could previously register the installed file under a different owner before startup recovery ran. The [scanner](../../../crates/monarr-media/src/lib.rs) now excludes the exact destination of an open import or rename and the old source of a committed move awaiting retirement. The [registration transaction](../../../crates/monarr-db/src/catalog.rs) checks again in case a reservation appeared during hashing. Retry the scan after reconciliation if the batch is stale. Do not delete the receipt.

| Interruption | Observed result |
|---|---|
| Video present with the source temporarily unavailable | Preview and live scans, including the Unix library alias, left the reserved file invisible. Direct registration failed. |
| Same files hardlinked into a replacement source directory | The [last source check](../../../crates/monarr-storage/src/publication.rs) refused commit. No media row or import effect appeared. The receipt remained available. |
| Transaction interrupted with a similarly named independent edition | The sibling remained readable with its own verified row. The pending video stayed reserved. |
| Original directory restored and startup resumed | Two episode mappings and their two effects survived another reopen. The follow-up sweep claimed nothing and no reservation still hid a completed file. |

This is a process-exit test with generated data and SQLite. Abrupt power loss and a real network mount disappearing after the last observation remain separate trials.

### Which request can reuse a queue receipt

The [database check](../../../crates/monarr-db/src/usenet/replay.rs) verifies the same instance, generation and current owner. A standalone add has no catalog binding. A bound add must carry its original live, unblocked binding. A second owner or a disappeared binding prevents reuse. The native queue also needs the original queue identity. The external adapter needs the accepted submission, matching marker, driver, digest, remote ID and unchanged checkpoint.

[Native](../../../crates/monarr-usenet/src/reservation_tests.rs) and [external](../../../crates/monarr-clients/src/usenet_queue/tests.rs) cases exercise the rule separately. Preserve a held job if ownership is uncertain. Reconcile it against its original records before allowing any more writes.

## Replay witnesses

The [pack fixture](../../../crates/monarr-media/src/usenet_tests.rs) compares exact bytes before and after interruption, the original media ID, per-slot device and inode, one node per mapped file and the original source paths. These SHA-256 values are calculated from the literal bytes asserted in the test.

| Witness | Before | After recovery | SHA-256 |
|---|---|---|---|
| E01 | published | original ID and bytes | `6eea669bf3561ac9bf504b7683d5222675181e4c356a1d15f9b857c2ed30c5b1` |
| E02 | pending | separate ID with E02 only | `d2a81b0b3d1ea58bbafcd5e3e10e6ec1ac4c0f7e901ecc7cffdcd5a30a1f416a` |
| Occupied E02 path | unrelated bytes | unchanged until fixture explicitly frees the path | `1c30ebcc6fa662d88aa21d3b4ede114fc010943e4dd3b11def2ce866ab9d94ad` |
| [Single torrent owner](../../../crates/monarr-media/src/torrent_recovery_tests.rs) | one source | two links, one mapping and one accepted history row | `3cd0c3995154e80a85740a062aa1abfdc2438ccb63f28d0776d94fb26c2afc7e` |

The counted sibling has one link and no accepted add in the lost-response case. The explicit two-owner case instead expects a separate slot for each client. A manual unbound transfer grants no automatic target.

## Recovery boundary

- Freeze admission and stop the writer before restoring an earlier snapshot. Preserve the active ledger and both file sets. Reconcile every unknown outcome with the configured client and the original marker before allowing another submission.
- [0043](../../../crates/monarr-db/migrations/0043_transfer_ownership.sql) preserves the previous tables. Inspect `transfer_resolution_holds` by source and original row key. Never assign a collapsed snapshot to a client just because a name matches. An ended generation remains tombstoned.
- [0044](../../../crates/monarr-db/migrations/0044_import_effects.sql) records notification obligations separately from downloaded bytes. Inspect uncertain deliveries before retrying. A pruned history row cannot rearm an already completed effect.
- [0045](../../../crates/monarr-db/migrations/0045_transfer_recovery.sql) orders pending observations by due time. A page has at most 32 entries. A claim lasts 90 seconds and renewal runs every 25 seconds. Explicit retries may bypass backoff and cannot take a live claim. Failed observations back off up to 15 minutes. Expiry only permits another observation.

## Claim identity across a hold

[Migration 0045](../../../crates/monarr-db/migrations/0045_transfer_recovery.sql) removes an import obligation on hold. Releasing the hold creates a new row for the same binding. Previously the first claim on both rows could be revision 1. A delayed worker could renew the second worker's claim, defer it or publish against it.

[Migration 0051](../../../crates/monarr-db/migrations/0051_recovery_claims.sql) seeds a single counter from the highest surviving revision. [Both claim paths](../../../crates/monarr-db/src/transfer_recovery.rs) advance it in the same transaction that takes the row. A failed comparison rolls back the increment. The [torrent receipt](../../../crates/monarr-db/src/torrent_attempts.rs) stamps its immediate import with the accepted claim in the receipt transaction. Only that receipt can request immediate handoff. After a hold a normal claimant must obtain a fresh revision.

The [worker](../../../crates/monarr-media/src/recovery.rs) uses a scoped database handle for each observation. The single [database writer](../../../crates/monarr-db/src/actor.rs) checks the live revision, expiry, kind, ID, content, attempt and creation time when it takes each scoped job. Renewal and release use the original handle. An already completed observation gets its result even when the final state change consumed the lease. The [file installer](../../../crates/monarr-media/src/sonarr_radarr/publication.rs) checks again on the blocking thread before publishing a missing name. File work stays off the database actor. SQLite cannot make a subsequent operating system call atomic. If ownership changes after that check, an installed file can still need reconciliation. Keep the receipt and do not grant coverage on that basis.

| Case | Observed result |
|---|---|
| Upgrade, failed migration and competing claims | The injected migration error left no clock or applied marker. A previous revision of 41 led to 42. A rejected claim did not consume the following number. A reopened database denied stale renewal, deferral, handoff and writes after hold and release. |
| [Two-episode recovery](../../../crates/monarr-media/src/usenet_tests.rs) | A database operation prepared before a hold and a stale publisher both failed after a new claim. Both TV episodes stayed downloading with zero files and no effects. The next sweep imported two files to their exact episode slots and produced two effects. Replay imported zero. |
| Exit after catalog commit | Another database owner placed the job on hold before the publishing process restarted. The stale publisher could neither add episode credit nor promote the pending notification. Release and startup completed only the original set. |
| [Storage](../../../crates/monarr-storage/src/publication.rs) | A refused final check left the destination free and the staged inode available. A separate transfer between device IDs 16777230 and 16777244 preserved the original across installation and refused to remove a different occupant. |
| Two independent owners, lag and cancellation | All three [torrent recovery cases](../../../crates/monarr-media/src/torrent_recovery_tests.rs) passed, including receipt loss and a later generation with the same content. |

Stop claimants before rolling back. Preserve the current database including its journal, staged paths and both copies. Reconcile each outstanding job and receipt on one writer. Older claim code can reuse revisions and must not resume against in-flight 0051 work. A process interruption on a disposable filesystem does not establish power-loss durability on an operator mount.

### Linux upgrade with live claim records

The Rust owner upgraded a disposable Linux database from schema 0050 to 0051 using the exact builds below. An initial launch stopped before opening SQLite because the launcher expected an earlier binary fingerprint. After pinning the intended pair the run exited successfully.

| Input | SHA-256 |
|---|---|
| 0050 executable | `162703b48b78e758fcaf9bd1d66b13d907cfe01f093e2dc3d77cf6929d35e777` |
| 0051 executable | `0357019069b78c2a84942a81b81c68c5d9f783df77e8451a8bd4ca4b5867dc2f` |
| 0051 source inventory before and after compilation | `ed623aafca7bff02710437597017a71b335e8b5ac660f047c15b54ef21f829b8` |

Three synthetic import obligations had future leases and revisions 7, 2 and 5. The upgrade retained all three and seeded the counter at 7. Four queue groups and eight file identities retained their exact parsed checkpoints. Further operations completed with seven groups, fourteen member IDs, sixteen switches, four refused requests and three restarts. No provider connection or article request occurred. The future leases demonstrate preservation, while the separate claim tests above cover reactivation and ownership.

## Measured checks on schema 0045

[The actor comparison](../../../crates/monarr-db/src/transfers.rs) uses a temporary file-backed database with 50,200 unique hashes, one extra target and one blocked binding. Each timing row contains 31 observations on macOS ARM64 under concurrent build load. These measure the read call, excluding API traffic, publication and the rest of a sweep.

| Workload | Query | Returned | Median | p95 |
|---|---|---:|---:|---:|
| 50,000 completed | Original hash index and temporary sort | 200 hashes | 79.870 ms | 186.885 ms |
| 50,000 completed | 0041 partial index and temporary sort | 200 hashes | 0.259 ms | 0.307 ms |
| All active | 0041 grouped query | 50,200 hashes | 216.880 ms | 336.796 ms |
| All active | 0045 due index, one page | 32 targets | 0.424 ms | 1.257 ms |

The last two rows return different amounts of work. They measure how long the actor is occupied before another caller can run. They cannot establish total drain time. The [5,000-target case](../../../crates/monarr-db/src/transfer_recovery.rs) separately requires use of the due index without a temporary sort, one winning claim, lease expiry after restart, stale revision rejection, and a bounded retry delay.

The [migration fixture](../../../crates/monarr-db/src/torrent_attempts.rs) interrupts schema replacement with a naming conflict and checks the rollback marker. After retry and a second application, one verified row retains its file slot. Four unresolved records cover two invalid attempts, one binding and a paused snapshot with its original path. Foreign key violations total zero. A backup taken through the actor restores two separate owners, two history rows and no outstanding submission.

The [transition fixture](../../../bin/monarr/src/transition.rs) compares the complete configuration and SQLite overlay before and after refused TV, cross-seed, compatibility and transfer cutovers. The diff is empty. The existing pair of qBittorrent read-only flags remains `[false, true]`. The reloaded zero-count plan returns `stop_commands = []`, no enabled modules and an empty proxy snippet, including after insertion of a stale shutdown recommendation.

The [notification fixtures](../../../crates/monarr-arr/src/ops/notifiarr.rs) exercise lost broadcasts, independent sibling outputs, partial fanout, pruning, preview, restricted scope and a stale revision. The [two-adapter peer fixture](../../../bin/monarr/src/runtime/tests/verified_pack.rs) now exercises process termination, startup, channel lag, changed bytes, restoration and loopback delivery. See [external submission and recovery](remote-queues.md) for the 0046 ledger and Linux checks. These separate fixtures do not demonstrate end-to-end delivery through a live notification provider.
