# Native Usenet scheduling and intake

[Program](../README.md) · [P05](../05-native-usenet.md) · [Contract inventory](usenet-contracts.md)

## Scope and controls

These settings apply to Monarr's [native queue](../../../crates/monarr-usenet/src/lib.rs). External SABnzbd and NZBGet instances retain their own scheduling, bandwidth and quota settings. The [example configuration](../../../monarr.example.toml) leaves native intake, processing and daily quotas opt-in. Keep the existing route and secrets. Restart after changing the settings.

```toml
[usenet]
max_active_downloads = 4
# daily_quota_bytes = 107374182400
# speed_limit_bytes_per_second = 5242880
# min_free_space_bytes = 1073741824
# propagation_delay_secs = 600
# pause_until = "2027-01-01T00:00:00Z"
# watch_dir = "/data/incoming-nzb"
# watch_category = "movies"
# watch_require_sha256 = true
```

- **Dispatch** accepts 1–16 simultaneous network jobs. The default is four. One independent processing slot can continue while network work starts. A backlog of waiting repairs still counts against the bounded worker pool. The shared ceiling of 16 article permits includes decoded data waiting for a disk checkpoint. Existing per-server connection limits still apply. Explicit front insertions precede ordinary jobs. Higher numeric group priority runs first within each class. Ties use original submission time and job ID, with newest first for front insertions and oldest first for ordinary jobs.
- **Providers** use ascending numeric priority. The [selector](../../../crates/monarr-usenet/src/providers.rs) races capacity among untried peers at the same priority. Only the selected peer receives a BODY command. Saturation alone cannot spend fill capacity. Missing articles and corrupt yEnc data can fall through to peers and then fill. An authentication rejection latches until the provider pool is rebuilt. The [NNTP reader](../../../crates/monarr-usenet/src/nntp.rs) checks [status framing](https://www.rfc-editor.org/rfc/rfc3977.html#section-3.2), the exact case-sensitive [message ID](https://www.rfc-editor.org/rfc/rfc3977.html#section-3.6) and the [BODY response](https://www.rfc-editor.org/rfc/rfc3977.html#section-6.2.3). A missing terminator cannot complete an article.
- **Daily quota** requires SQLite and at least 16 MiB. The [ledger](../../../crates/monarr-usenet/src/quota.rs) reserves 16 MiB before each BODY. It charges encoded lines, CRLF, dot stuffing and the final dot line, including bytes read from corrupt articles. Commands, status lines, connection overhead and TLS traffic are excluded. The normal refund returns unused credit. Interrupted requests can retain the entire reservation. Less than 16 MiB of remaining credit blocks new requests. Daily accounting follows the UTC date of admission. The scheduler checks rollover at least once per minute when idle. A clock rewind cannot grant fresh credit. The quota status includes reservations. Per-provider wire bytes, misses and corrupt counts are process-local.
- **Watched folder** requires an explicitly configured absolute Unix directory, a native provider and SQLite. Select the native default when mixing clients. Use a dedicated private directory separate from downloads, worker scratch, external completion roots and consumer exports. Publish by closing a temporary file under another extension and atomically renaming it to a visible `.nzb` name. A producer writing directly to that name can present a stable prefix. Use `watch_require_sha256 = true` to require a sibling `.nzb.sha256` containing the plain hex digest. [Scanning](../../../crates/monarr-usenet/src/watch.rs) compares two observations, uses shared advisory locks and rejects redirected roots, linked inputs and nonregular files. It scans every five seconds after the previous pass, with at most 1,024 directory entries, eight candidates and 32 MiB of NZB data per pass. The root identity and receipt by content digest survive restart. A change to the pinned root device or inode blocks scanning. This check cannot detect a wrong mount already present at first enrollment. The scanner never writes, renames or deletes inbox files. Remove acknowledged originals through the producer. A manual queue removal does not erase a recorded watch receipt.

## Scheduling and capacity

The [scheduler](../../../crates/monarr-usenet/src/scheduler.rs) applies the following controls only to native work. The defaults leave all four controls off. Each database must have a single native queue owner.

- **Time gates.** `pause_until` applies an absolute UTC admission deadline. `propagation_delay_secs` accepts zero through 31,536,000 seconds. Count the delay from the newest posted input. A missing or future date uses the original intake time. A group already ready for verification skips this posting wait. Dispatch uses the latest applicable deadline. The next wake is bounded by one minute and responds to queue changes. Clock corrections can affect deadlines.
- **Group edits.** Read the native group by hash, then submit its original `added_at` generation, signed 32-bit `priority` and optional UTC `resume_at` together. A null deadline clears the time gate. The [runtime](../../../bin/monarr/src/runtime/usenet.rs) uses the generation to fence stale changes after removal and re-addition. Only inactive queued or paused groups can be scheduled. Verification and publication holds reject edits. The priority and deadline are stored in the checkpoint. Time eligibility alone cannot release a manual group pause or an individual file hold. To delay an active group, pause it, wait for its worker to drain, set the schedule and clear the manual pause.
- **Speed.** Set a positive `speed_limit_bytes_per_second` to serialize BODY commands across all native providers. The engine prepays the maximum 16 MiB response in SQLite before sending, then sets the next admission time from actual encoded bytes when the request ends. A single response can arrive at line speed. The sustained rate can be lower than configured due to transfer latency and storage. The same-process clock also uses monotonic time. An interrupted command can leave a full 16 MiB wait on disk, even across a change of rate. A malformed deadline stops admission. Use the same exclusions as the daily quota when comparing counters.
- **Space.** Set `min_free_space_bytes` on Unix to reserve remaining raw input, staging and scratch by device, with a minimum floor of 16 MiB. Space checks combine active jobs and recompute from checkpoints and current free space on restart. When processing may be needed, allow one `processing.max_output_bytes` for staging on the download device and one for input copies on the worker device. Double the scratch estimate for enabled PAR2 repair and double it again for an external archive helper that can join volumes. Add all amounts when the devices coincide. The conservative reservation can defer a job that would ultimately need no extraction.
- **Space recovery.** Admission checks storage before claiming work, before writing decoded data and before preparing scratch. A larger yEnc size can increase the estimate. An unavailable directory or failed space check leaves work queued for a later pass, normally within 15 seconds. This is process-local accounting. Other writers, filesystem metadata, consumer exports, storage pools shared across device IDs and unexpected helper allocations can consume more space. Maintain operating headroom. An actual write failure can still require manual recovery.

## Article recovery

[Migration 47](../../../crates/monarr-db/migrations/0047_usenet_article_progress.sql) adds a per-article table to the same SQLite database. The [downloader](../../../crates/monarr-usenet/src/lib.rs) records the decoded filename and expected length before creating a partial file. After each disk sync, [one insert](../../../crates/monarr-db/src/usenet/article.rs) records the original NZB file and segment indices, range, CRC and any whole-file CRC. The queue generation and the private directory generation must both match. An interrupted first write has a known destination and earns no credit until verified.

On startup the downloader combines these checks with the base snapshot, verifies bytes on disk and recalculates progress. A missing or damaged range is eligible for refetch. Overlap or a conflicting identity stops recovery. Full saves at control changes, before and after publication, and on completion absorb the rows transactionally. A file-order edit leaves the journal in place. Raw checkpoint counters alone can lag during a download. Read the live queue for current progress.

**Rollback.** Pause active groups and let workers stop before switching versions. Keep a consistent backup of the database and private job directories. An older writer has the base file identity but cannot read the incremental records. Its next full save invalidates outstanding rows and can cause another download of those pieces. Older versions also lack duplicate promotion. Do not run two queue owners on one database.

The [local failure fixtures](../../../crates/monarr-usenet/src/provider_tests.rs) deny the first or second article insert after a disk sync, deny the rename checkpoint, truncate a range and change a different range in place. Recovery requests only the missing or untrusted articles and retains a whole-file CRC learned on the last piece. The two-group [scheduler fixture](../../../crates/monarr-usenet/src/scheduler_tests.rs) made 88 BODY requests, 88 article inserts and 22 full saves totaling 163,725 JSON bytes in one run. JSON bytes exclude row storage, the WAL and downloaded data.

## Duplicate selection

Ordinary named uploads through the [NZBGet append parser](../../../crates/monarr-web/src/usenet_compat.rs) accept a signed 32-bit score, an optional key of up to 256 bytes and an uppercase mode. Use a stable key for each wanted item. Matching is ASCII case-insensitive within one category. An empty key selects the upload title as a fallback. The native queue keeps the title private and returns the supplied duplicate key, score and mode to authorized NZBGet callers. Keep secrets out of those fields.

- `SCORE` prefers the higher score. An equal or higher successful download blocks a new one. A live winner can leave another upload in history as `DELETED/DUPE`. Replacing untouched work and creating the new winner commit together. Started files and active processors cannot be displaced.
- `ALL` bypasses scoring on arrival. A later `SCORE` request can still displace a lower-scoring, untouched `ALL` upload. Failure of an `ALL` upload does not trigger automatic promotion.
- `FORCE` opts out in both directions. Exact content still has one owner. Replaying a request requires the same destination, category and duplicate policy. A changed score or mode cannot silently take over an existing upload.
- A committed terminal failure of a `SCORE` upload can [select one backup](../../../crates/monarr-usenet/src/duplicate.rs). An authentication outage, capacity hold, pause or cancellation cannot trigger promotion. The [transaction](../../../crates/monarr-db/src/usenet.rs) consumes the exact target generation while restoring its original manual pause and retaining file holds and IDs. A restart can finish an interrupted promotion. Removing the promoted job cannot reuse the failure.

Peer handoff tokens, Sonarr and Radarr consumer tickets, and catalog-bound submissions retain separate ownership checks. The duplicate rules do not authorize deleting media, importing a backup or starting a second copy of identical content.

## NAS verification with schema 47

The Linux amd64 build used `nas-mediacenter,usenet,mediaserver,transcode` and had SHA-256 `45c0627a88b2abd68d001e546a871e4a337e824a7af0e0d4302b0cef4a783565`. The source inventories matched before and after the build. Containers ran as an unprivileged user with a read-only root, isolated temporary storage and loopback networking only.

The comparison used one connection, a 92,885-byte synthetic NZB and 1,399 pieces of 128 bytes each. The server withheld reply 701, then the harness killed the daemon, checked every persisted range, restarted the daemon and released the remaining data. Both versions first requested 701 after recovery. Both delivered exactly 1,399 distinct pieces and produced the same 179,072-byte file with SHA-256 `8bb180df2fab333946dadc92eeb02beba8c2d2dc287d718ed8cf79b5f0aa5be9`. The extra request was the interrupted one. Schema 47 had 700 article rows at interruption and zero after completion.

| Single run in temporary memory-backed storage | [Previous build](../../RUST_CONSOLIDATION.md#native-article-processing-cost) | Schema 47 |
| --- | ---: | ---: |
| Daemon write bytes during the two download intervals | 252,622,277 | 10,610,837 |
| Combined active time in milliseconds | 2,947.553 | 112.029 |
| Restart to ready in milliseconds | 48.712 | 36.943 |

The Linux process counter `/proc/<pid>/io` field `wchar` covers all writes by the process. This small-piece stress case measures bookkeeping overhead. It does not establish physical disk writes, production throughput or resilience to loss of power.

- Sonarr 4.0.20.3014 imported the 11,582,254-byte episode once after an interruption with eight of sixteen pieces committed. A second fixture with valid part CRCs and swapped middle offsets stayed unpublished after restart.
- A schema 41 upgrade retained the external NZBGet submission and two episode bindings across three restarts. Both full streams and range reads matched. The paused sibling stayed paused. The isolated qBittorrent 5.2.3 WebAPI saw nine successful sync polls and zero mutation requests.
- A new ordinary NZBGet upload displaced a lower score without changing its IDs. After an abrupt stop, replay returned the same IDs. A bad part CRC failed the winner. The highest eligible backup retained its manual pause and the other backup stayed in history. Different category, invalid metadata and conflicting replay checks passed.

### Mixed duplicate modes and handback

The follow-up executable had SHA-256 `e65d82e77c5089374ff66428762b736df3ada76b915d1370bee6d0a90db4f6c7`. Its downloader, database and queue protocol sources were stable during compilation. Three Guardian files changed concurrently, so this identifies the tested executable without claiming a reproducible release snapshot.

| Uploaded in this order | NZBGet 26.3 and native result within one category |
| --- | --- |
| Lower `SCORE`, higher `SCORE`, lower `SCORE` | Only the highest is active. Other IDs appear in duplicate history. |
| Lower `ALL`, higher `SCORE` | The higher score parks the untouched `ALL` upload. Terminal failure of the winner brings the paused backup back. |
| Higher `ALL`, lower `SCORE` | The lower score stays in duplicate history even after failure of the `ALL` job. |
| Higher `FORCE`, lower `SCORE` | The forced upload sits outside score comparisons. |

The reference used a missing article and Monarr used a bad part CRC to exercise terminal failure. These tests compare queue membership and retained holds. The error labels differ. NZBGet also displaced an upload in a different category with the same key. Monarr deliberately keeps the caller's category boundary and protects active work. That run did not exercise manual marks. See the [later history tests](#history-controls-and-schema-48). Fuzzy matching remains open.

For handback, the new daemon paused an ordinary 1,399-piece group while reply 701 was withheld. All 700 ranges appeared in the base and the journal was empty. The previous executable (SHA-256 `75a8e91c4067591150329f4391842d1ee75324051c6bd12c56bf27985be4e43f`) reopened the group and resumed at 701. In a second run the old daemon also preserved an independent file hold. Resuming the group sent no request until the file was explicitly released. The new daemon reopened both completed runs with the original history and matching file digest. This verifies a clean pause on these builds. Quiesce duplicate-managed jobs before downgrade because the older writer lacks their policy fields.

## Group priority

The [native queue API](../../USENET_AND_RUNTIME_PLAN.md#nzbget-group-priority) uses the same [scheduler](../../../crates/monarr-usenet/src/scheduler.rs) as administrative edits. A change leaves the time gate and all holds in place. SQLite checks that the group still has its original generation and no local catalog owner. The initial priority stays with the upload identity. Only the current schedule determines dispatch. Omitting the initial zero on disk preserves older duplicate checkpoints.

NZBGet 26.3 on isolated NAS accepted a paused upload with priority 43 and retained it on reopen. In a separate 32-case probe, group and file readbacks agreed on signed integers including `+27`, `-101` and `999`. The last rank of −37 survived restart with both IDs and the pause unchanged. NZBGet also accepted an empty string as zero and ignored trailing text in `27tail`. Monarr requires a complete signed decimal string that fits in 32 bits. This prevents an accidental reset or truncation. The explicitly configured outbound client retains its own narrower range.

The [SQLite reopen test](../../../crates/monarr-usenet/src/scheduler_tests.rs) raised a later job from 3 to 50. It took the first dispatch slot ahead of an earlier job at 4. Another job at 100 kept its deadline and manual pause. The test refused a read-only caller, a different category, a duplicate backup, a verified peer and an already running group. A replay of the original upload preserved the new priority.

The final Linux run used Monarr SHA-256 `58c8378cc8419c3bd87aa6f9c16128302f7eced997d3b6dc3a23b528a46ab731`. The source inventory digest before and after compilation was `56eccd6f27d7a31814e53bbfd86b29ce86eb41a33bbc8231c3c832be4b9b3277`. The ordinary upload started at 43. All 23 valid signed edit cases produced the expected group and file readbacks on the NAS. The paused group, its file hold and the final priority of −37 survived restart. The server rejected a changed replay and preserved the latest rank on an exact replay.

## Group moves

[Schema 49](../../../crates/monarr-db/migrations/0049_usenet_group_order.sql) adds one optional slot to each queue generation. Untouched groups use their intake position. [Queue edits](../../../crates/monarr-usenet/src/compat/groups.rs) calculate a stable permutation under the engine lock. [SQLite](../../../crates/monarr-db/src/usenet/group_order.rs) checks the generation, marker, prior slot and absence of catalog claims for every participant before commit. A failed check rolls back the whole move. Only committed changes reach the scheduler. A pure move leaves the NZB checkpoint, file identities and article journal alone.

### NZBGet comparison

On the NAS, NZBGet 26.3 and native Monarr ran separately as non-root processes in disposable containers with no external network. Synthetic inputs used loopback only. The reference binary SHA-256 was `ad1f6777d0d10d6acdcfb00c5caa301eea33c961b633a5ce8cdaaead604d3499`.

The [native groups test](../../../crates/monarr-usenet/src/compat/groups/tests.rs) includes reversed selections, category isolation, immutable append replay and rollback after a partial slot write. The isolated upgrade started six paused jobs on the [schema 48 build](#group-priority), then reopened them with no position overrides. Queue IDs, file IDs, holds and generation timestamps survived. Adding G at the front and issuing 24 edits produced 32 matching group, file and priority snapshots including reopen. The final order was `CEGBFAD` and neither run requested an article. Monarr rejects a malformed offset and three unsupported `GroupReorder` requests with HTTP 400. NZBGet treated the malformed value as no movement and returned RPC errors for the other three.

For each dispatch trial A through D had one article each. One connection and one active download made the observed request order unambiguous. The native fixture restarted between arranging the queue and releasing the time gate. The reference and native results agreed, including all 24 request positions. Native output had 24 verified completion proofs.

| Scenario | Listed order | BODY order |
| --- | --- | --- |
| Priorities 0, 50, −50, 50 | ABCD | BDAC |
| D added to the top at −50, B at 50 and C at −50 | DABC | BADC |
| D added to the top with all ranks equal | DABC | DABC |
| C to top, B to bottom, D up one, equal ranks | CDAB | CDAB |
| Same moves with ranks 0, 50, −50, 50 | CDAB | DBAC |
| D to top, B and C to 50, D to −50, B to bottom | DACB | CBAD |

### SABnzbd comparison

SABnzbd 5.1.3 held four jobs with two files each under a global pause. B and D also had individual holds. Moving the second file of B first changed its member order. Passing a file ID to the group pause command got a positive reply but no observable hold. Thirteen in-range numeric switches included two repeats, movement in both directions and crossing priority bands. The final `CADB` order, ranks, group IDs, member IDs and manual holds survived restart. In a separate run, moving B by the IDs of A and C adopted High and then Low. No articles were requested.

There are deliberate safety differences. Invalid positive destinations leave the queue unchanged. SAB accepted −1, temporarily producing `CDBA`, then returned to `CADB` on restart. Monarr refuses negative indices. Explicitly raising a paused B to High released its manual hold in SAB. [Native scheduling](../../../crates/monarr-usenet/src/compat/groups/sab_tests.rs) preserves that hold. Force still obeys operator limits. An edit requiring a priority change and a move commits both together. It refuses a rank change while the target has uncheckpointed journal rows. Earlier or peer uploads without explicit SAB provenance remain outside these controls.

### Isolated move checks on the NAS

Monarr SHA-256 `24e2dacc95f49c3dddd274dab8e022e0ce3fb5efd67c4aa6e01cded5f543943c` passed the upgrade, six NZBGet dispatch comparisons and these SAB cases. The source inventory digest was `c6d7954e7cace9a72d3d2882d413e6d1374ef0504b4f51e881e32ef10959856c` before and after this Linux build. Every run used disposable storage and generated inputs.

- Native SAB matched the 13 numeric switch replies and the observed orders, ranks, file order and holds. Four invalid destinations did not modify the queue. Extending the queue to seven groups and fourteen file IDs preserved identities and manual holds through two restarts. A separate ID-based comparison reproduced the two reference moves and kept B paused when raised to High.
- Two jobs in each priority class started in `HGCEADBF` order, including two Force uploads. Two index switches, two ID switches and a priority change produced `HGABDCFE`. No article was fetched while time-gated. After reopen and release, the single connection requested those eight articles in order. All eight outputs retained verified proofs through another restart.
- An independent list model using seed 4891 checked 48 rank edits, 48 ID switches and 48 index switches, including 50 changes of rank on a switch. The disposable daemon was killed immediately after replies to cross-rank switches 2, 14 and 27. All three restarts recovered the acknowledged order, member IDs, priorities and holds. The final SQLite integrity and foreign key checks passed. This exercise interrupted the process after commit.
- The external MCP comparison against NZBGet needed one append, one local processing retry and one article to verify output. A replay after restart was rejected. The separate SAB comparison retained one individually paused job after one upload, 25 reads, no further writes and no article requests. No production service was changed.

### SABnzbd bulk sorting

The [native sorter](../../../crates/monarr-usenet/src/compat/groups/sort.rs) computes each job’s sort value once. The selected field breaks ties within each priority. Equal values keep the last manual order even when descending. The SQLite transaction changes queue slots alone. The [API](../../USENET_AND_RUNTIME_PLAN.md#sabnzbd-queue-order) requires an explicit field and refuses unknown directions, filtered requests and additional arguments.

SABnzbd 5.1.3 on the NAS received six synthetic jobs. C and D were High, B and F individually paused. Twenty-one probes covered all six field spellings in both directions, ties, case, defaults and invalid arguments. The server acknowledged an unknown field without moving anything and used ascending order for an invalid direction. It refused a missing field. Its last order, priorities, individual pauses and all job and file IDs survived restart. No articles were requested.

Native names are the opaque names returned by the queue. The reference uses submitted display titles, so name order is assessed against each server’s own displayed names. Progress follows the same verified remaining and total sizes used by native queue reads. After yEnc length correction or a failed article these can differ from SAB’s estimated wire sizes and attempted bytes. Ordering by fraction compares integer products to avoid rounding two different percentages into a tie.

#### Linux results

Monarr SHA-256 `8a3cc1f0c97be70983f45ead000011e54f2a8831f4b64bd307f861e0cdb81b0e` passed these sorting cases on isolated NAS. The native queue, API and schema inputs were stable. External adapter, import, publication and migration-planning files changed during compilation. These results cover the tested artifact and do not establish a release for the entire checkout.

- Six waiting groups retained IDs, holds, ranks and checkpoint contents over three restarts. Nineteen sort commands matched the model, including aliases, case, omitted and empty directions. Five ambiguous requests were rejected without mutation. No connection to the article server occurred.
- Three groups each had a completed file and a paused second file. The table gives sizes in 4 KiB units. Ascending `remaining` produced ACB, `remaining_bytes` produced ABC and `size` produced BAC. All descending orders were the reverse. The last sort left CAB. After restart the original files retained their identities and timestamps. Resuming the remaining files fetched C2, A2 and B2 in order. All six file payloads and three completion proofs matched, with exactly six article requests overall.
- Ten alternating size sorts of 300 individually paused jobs took 4.68 ms median and 61.57 ms maximum as measured by the local HTTP client. Reopen preserved every group ID, file ID and checkpoint. There were no provider requests. These temporary-storage measurements are a functional smoke check. They do not measure performance on the production volume.

| Group | Completed | Remaining | Total | Fraction remaining |
| --- | ---: | ---: | ---: | ---: |
| A | 6 | 1 | 7 | 1/7 |
| B | 1 | 2 | 3 | 2/3 |
| C | 5 | 3 | 8 | 3/8 |

### Ownership and rollback

[Submission replay](../../../crates/monarr-db/src/usenet/replay.rs) checks the original catalog binding and the current live generation together. A matching content hash cannot confer ownership. The [native reservation test](../../../crates/monarr-usenet/src/reservation_tests.rs) reopens a paused job, repeats a same-owner request and rejects missing, wrong, replaced, blocked and deleted owners. Bound jobs from older writers without original-owner evidence remain available for normal processing, but a repeat add cannot prove ownership.

Run the group scheduling, API and reservation regression cases from the repository root.

```sh
cargo test --locked -p monarr-db -p monarr-usenet -p monarr-web --lib -- usenet_group_order_ usenet_group_priority_ usenet_compat_sab_ reservation_tests:: consumer_replay_preserves
```

A follow-up [SQLite regression](../../../crates/monarr-usenet/src/compat/groups/sab_tests.rs) changed a stored job from Normal to High while the engine still had Normal in memory. A request to set Normal and a same-priority switch were both refused. The later High rank was intact on reopen. This checks the source rank even when the requested change appears to be a no-op.

#### Combined upgrade to schema 50

The isolated NAS run used Linux Monarr SHA-256 `162703b48b78e758fcaf9bd1d66b13d907cfe01f093e2dc3d77cf6929d35e777`. The source inventory digest was `498c4d09f924afbaeac81abc6c74cc9a1faeafb47ecdcd734cb93402bcfd4cac` before and after compilation.

- The schema 49 sorting build saved four ordinary SAB groups and eight member identities after changes to rank, job order and member order. The [schema 50 migration](../../../crates/monarr-db/migrations/0050_indexer_history.sql) preserved every queue row, parsed checkpoint, hold and identity. Indexer history remained empty. Subsequent edits, sorting and restart retained seven jobs and fourteen member IDs. No provider was contacted.
- A temporary SQLite trigger simulated a competing writer on the disposable queue. Both stale commands were refused. After restart the changed job retained High priority and both jobs were paused. This does not qualify multiple active queue writers.
- The partial-download sort trial repeated on this build. The six generated files needed exactly six article requests. Three output proofs survived. The [external SAB failure test](../../../scripts/verify_sab_paused.py) with `--disposable --failed-unpack` verified a checksum failure on a generated archive and refusal of a processing retry over REST and MCP before and after restart. The independent SAB server saw one upload, one article and no additional write.

#### Combined upgrade to schema 51

The [schema 51 migration](../../../crates/monarr-db/migrations/0051_recovery_claims.sql) ran on the NAS in a disposable networkless container. The source was the schema 50 executable above. The new [Linux executable](../../RUST_CONSOLIDATION.md#par2-name-recovery-and-resource-limits) had SHA-256 beginning `03570190`.

- Four SAB groups and eight file identities retained their queue rows and parsed checkpoints, including order, priority and pause state. The fixture also seeded three synthetic pending imports with revisions 7, 2 and 5 and future lease deadlines. All three leases and revisions survived, and the new claim clock started at 7.
- Across the full run, 16 switches and four refusals left seven groups and fourteen member identities after three restarts. The provider recorded zero connections and zero article requests. This checks persistence. The synthetic leases were deliberately ineligible for dispatch.

#### Downgrade precautions

Before downgrade, quiesce the queue and save a consistent backup of the database and private job directories. Older writers ignore position slots and can discard top-placement, SAB and catalog ownership metadata on save. Restore the matching backup to undo a rollout. The verification covers upgrades and restarts, not a round trip through an older writer. Mixed queues under sustained load, interruption during commit on the target filesystem and automatic sorting still need qualification.

## History controls and schema 48

Use the [operator commands](../../USENET_AND_RUNTIME_PLAN.md#nzbget-history-actions) for ordinary, unbound NZBGet uploads in an authorized category. One writable call addresses a single group. An operator mark changes duplicate selection and the displayed label. Only a verified result can authorize import. The [engine](../../../crates/monarr-usenet/src/history.rs) rechecks the generation, state and previous mark after proof lookup. The [database](../../../crates/monarr-db/src/usenet/history.rs) commits the mark and any sibling changes together.

### Reference behavior

The NAS ran NZBGet 26.3, SHA-256 `ad1f6777d0d10d6acdcfb00c5caa301eea33c961b633a5ce8cdaaead604d3499`, with a loopback provider and generated data in disposable, network-isolated containers. Eighteen mark trials covered a duplicate backup, a completed job with a standby and a terminal failure. Nine further trials compared return, processing and redownload with no parked data files. Separate probes checked hidden history.

| Scenario | Observation |
| --- | --- |
| Equal or lower score after a successful job | A positive group ID appears as `DELETED/DUPE`. A higher score is eligible. |
| Good mark | The result becomes `SUCCESS/GOOD`. Standby backups disappear from ordinary history. Even a later higher score enters history as `DELETED/GOOD`. |
| Bad mark on a completed winner | The result becomes `FAILURE/BAD`. A matching eligible backup can return to the queue. |
| Success mark | The wire result is `SUCCESS/MARK`. A failed transfer still lacks a verified output. |
| Hidden backup via `history [true]` | The compact `DUP` record has 13 fields. Bad, success and good marks give `FAILURE/BAD`, `SUCCESS/HIDDEN` and `SUCCESS/GOOD`. Normal history still omits it. |
| No parked data | Return and processing acknowledged the request without starting a transfer. Explicit redownload of a visible backup or failed job retained its group ID and assigned fresh file IDs. |

### Native checks

The Linux binary with SHA-256 `11c8a9ef578eb549e0fafcc3ac12235611554775bfdf03c4ad81801aadb78a64` had matching source inventories before and after compilation. On the NAS, marking the winner bad promoted only the highest eligible manually paused backup. A good mark hid two siblings while both sentinel files survived. The compact hidden history had the reference field set and all three observed mark results. Marking a failed job successful produced no manifest. The redownload kept group 8, changed its file ID from 8 to 11, cleared its individual hold and fetched one article. Repeating the request during download was refused. Three proofs and one retired revision survived restart. SQLite integrity and foreign keys passed.

The [final priority build](#group-priority) repeated the history cases and upgraded a separate queue from schema 47 (`e65d82e77c5089374ff66428762b736df3ada76b915d1370bee6d0a90db4f6c7`) to 48. A completed output, paused job and duplicate backup survived without refetch. [Redownloading](../../../crates/monarr-db/src/usenet/reacquire.rs) the completed job kept its original inode, bytes and proof. No live proof existed until the single new article was verified in a fresh directory. Both proofs survived restart.

The [local retry test](../../../crates/monarr-usenet/src/history/tests.rs) uses a simulated archive worker. The worker first returned an unsafe output path. A later processing attempt published the verified movie using the original ZIP with one total article request. Same-size substitution failed the SHA-256 check during staging. [Safe removal](../../../crates/monarr-clients/src/safe_remove.rs) refused a replacement between inventory and deletion. An injected database failure rolled back both retirement and ID changes.

```sh
cargo test --locked -p monarr-usenet -p monarr-db -p monarr-web -p monarr-clients --lib -- usenet_history_ usenet_reacquire_ usenet_compat_history_ removal_keeps_the_generation duplicate_backup_survives usenet_group_priority_
```

**Limits and rollback.** [Migration 48](../../../crates/monarr-db/migrations/0048_usenet_native_revisions.sql) retains superseded checkpoints and manifests. Their old directories consume space until reviewed. Keep the database and private directories together. Restore a consistent pre-upgrade backup for rollback. An older writer can lose marks and suppression state. Do not point it at the live upgraded queue. The protocol has no generation field on history edits. An ID-only request first received after a replacement finishes can refer to the new result. Partially parked data restoration, multi-ID edits, history deletion, expiry and automatic cleanup remain open.

## Reading status

The [runtime](../../../bin/monarr/src/runtime/usenet.rs) reports the native engine separately from external instances. Compare queued, active and completed jobs with the quota and watch fields in the native object.

Use authenticated `GET /api/v1/transfers/{hash}/usenet/usenet` for the native group. The [operator route](../../../crates/monarr-web/src/lib.rs) returns `generation`, `schedule` and available `actions`. When `schedule.editable` is true and `schedule` is listed in the actions, use POST on the same URL with this [request shape](../../../crates/monarr-core/src/queue_control.rs). Replace the generation with the exact returned timestamp, retaining its precision. Omit `remote_id`. Retrieve the schedule again after a timeout or stale edit.

```json
{
  "generation": "2026-12-12T02:00:00.123456Z",
  "operation": {
    "action": "schedule",
    "priority": 10,
    "resume_at": "2026-12-12T03:00:00Z"
  }
}
```

- `bandwidth_limit` indicates configured native pacing. For a single group compare `schedule.priority`, `schedule.resume_at`, `schedule.eligible_at` and `schedule.space_blocked` with its transfer state. An elapsed deadline can remain visible. The space flag describes the last admission check for this process.
- `daily_quota.blocked` can be temporary while outstanding BODY requests hold reservations. Compare `charged_bytes`, `limit_bytes`, `reservation_bytes` and `day_utc` before interpreting the remaining allowance. A replay after clock rewind cannot spend yesterday's credit. The documented date applies to the request as a whole.
- `watch.scanned` marks a completed scan attempt. `blocked` means the scanner could not safely process its root or route. Check directory permissions, device and inode, configured output roots, provider selection and database access. The watcher rejects roots writable by group or world. A disabled watcher has no watch status.
- `pending`, `receipted` and `refused` describe the latest batch. Existing receipts count on repeated scans. The counters contain no filenames or credentials. A receipt confirms intake only. It grants neither ownership of source files nor permission to mark a catalog item available. Confirm the receipt for the specific input before removing it through the producer.

## Provider failures

The [provider tests](../../../crates/monarr-usenet/src/provider_tests.rs) distinguish a temporary 400 or 403 login failure from a credential rejection. A temporary failure allowed a fill provider to complete the article and the original provider recovered without reloading credentials. For transport failures Monarr tries an available equal-priority peer before retrying and then using fill. A stale pooled connection that returned a partial article was discarded. Reconnection preserved the measured byte counts. The [BODY reader](../../../crates/monarr-usenet/src/nntp.rs) keeps the 30-second idle limit and adds a five-minute total deadline. A shorter test deadline exercises a partial response.

**TLS identity.** The [loopback tests](../../../crates/monarr-usenet/src/provider_tests.rs) make the native NNTP client read a greeting using a generated certificate trusted only by the current test future. After that scope ends, the same listener fails trust validation. A plaintext listener also failed. With the test issuer trusted, one expired leaf and one leaf for `127.0.0.2` presented at `127.0.0.1` failed for their respective certificate errors. The scheduler recorded a TLS failure and zero BODY bytes at each rejected endpoint. The backup served the requested piece once. The [scoped trust configuration](../../../crates/monarr-usenet/src/nntp.rs) is compiled only in tests. DNS names, intermediate chains and time-based retry behavior across outages need additional evidence.

**Provider failover on the NAS.** Repeat the [five archive jobs](../../RUST_CONSOLIDATION.md#bzip2-on-the-nas) with two local NNTP listeners, one connection each, and a 64 MiB daily limit on build `802cb370`. For each four-part download have the primary serve part one, return 430 for part two, corrupt the part CRC for part three and disconnect after the first 4,096 bytes of each BODY attempt for part four. Require each part to reach the backup only after its primary failures. A pooled disconnect permits one immediate fresh connection. The normal transport retry waits 250 ms.

The primary received 30 requests, including five reconnects and five scheduled retries. The backup received exactly 15. All 20 parts arrived successfully once. The database recorded 5,007,052 BODY bytes, exactly matching the fixture tally including the bad checksums, 15 partial responses and dot terminators. The count excludes status lines. All five original files, eight verified outputs, four manifests and one hold survived the restart. No further article was requested. This is a local byte-accounting result. A commercial provider may calculate usage differently.

## Local verification

The [operator route fixture](../../../bin/monarr/src/runtime/tests/prowlarr_grab.rs) checks the native generation, the runtime lock and a manually paused group across restart. The [operator protocol](remote-queues.md#operator-controls) shares the same authenticated entry point with the external clients. Only the native engine owns the native timer.

The following commands select the relevant cases from a checkout with the shared Cargo cache. Fixtures use temporary SQLite databases, generated content and loopback services. The daemon fixture needs the default web and Usenet features. No provider account, external downloader, archive helper or production mount is required.

```sh
cargo test --locked -p monarr-usenet -p monarr-db -p monarr-web --lib -- duplicate_decision:: duplicate_backup_survives usenet_winner usenet_backup_promotion usenet_articles_follow usenet_compat_nzbget_duplicate_policy
cargo test --locked -p monarr-usenet --lib -- scheduler_ --nocapture
cargo test --locked -p monarr-usenet --lib -- provider_ nntp::tests fails_over downloads_multipart pause_resume namespaces_part live_file_order file_pauses_survive respects_per_server usenet_jobs_persist
cargo test --locked -p monarr-usenet --lib -- watch::tests parse_nzb parses_nzb parses_non_utf8 nzb_file_dates
cargo test --locked -p monarr-media --lib usenet_tests
cargo test --locked -p monarr --bin monarr native_queue_verified_pack_recovers_with_peer_offline
```

| Gate | Observed in local macOS development runs | Remaining evidence |
| --- | --- | --- |
| 05.1 and 05.5 · Import ownership | Both [media recovery fixtures](../../../crates/monarr-media/src/usenet_tests.rs) passed in copy and hardlink modes. The separate [daemon case](../../../bin/monarr/src/runtime/tests/verified_pack.rs) passed with both Monarr protocol adapters. | Repeat on the target mounts with an unrelated job, concurrent work, real process interruption and revocation during verification. |
| 05.2 · Intake | Eight native parser and watcher tests passed. They exercised size and field caps, XML structure, CDATA, Latin-1 and date handling. The [watch tests](../../../crates/monarr-usenet/src/watch.rs) simulated a missing receipt after a committed add, reopened the database, verified one job and confirmed that the receipt prevented requeue from the retained source after manual removal. They rejected changed proof, linked files, a replaced root, overlap and external routing. | Exercise the timed scan loop, advisory lock behavior on the chosen filesystem, interrupted producers, a full directory and deliberate reintake. No automatic deletion or archival was exercised. |
| 05.3 · Admission and quota | The [dispatch fixture](../../../crates/monarr-usenet/src/provider_tests.rs) held provider capacity across two active jobs with 128 segments each and one waiting job. Exactly 16 tasks entered the network stage. Cancellation returned all permits. Separate checks restored front order and group holds. One quota-limited part survived restart. An increased allowance completed the file with exactly two BODY requests overall. [Virtual-date tests](../../../crates/monarr-usenet/src/quota.rs) covered late settlement, abandoned debit, rollover, clock rewind and malformed storage. | The contention case transferred no payload. Measure sustained large downloads, memory, checkpoint traffic and mixed playback with a blocked worker. Check real midnight scheduling and per-device free-space reserves. |
| 05.4 · Providers | Two equally ranked primaries and a fill server produced zero fill reads while a primary was only busy. A missing article and bad CRC produced one fill read. [Framing tests](../../../crates/monarr-usenet/src/nntp.rs) rejected a changed ID, malformed number, invalid CRLF, unescaped dot and premature EOF. Authentication rejection stayed latched. | The [transport cases](#provider-failures) cover a stale connection, untrusted issuer and temporary outages. Live retention, extended outages, durable retry deadlines and provider billing comparisons remain open. |

A focused macOS library run passed all 19 selected cases in 8.77 seconds, including eight scheduler cases. The [scheduler fixtures](../../../crates/monarr-usenet/src/scheduler_tests.rs) exercise invalid inputs, reused generations, changed rank after reopen, timer wake, concurrent providers, retained pacing debt, low-space rejection and a missing worker directory. The [device and interruption fixtures](../../../crates/monarr-usenet/src/scheduler.rs) use synthetic capacities and a dropped prepaid request. For release qualification, reproduce disk pressure on a disposable volume with concurrent writes and an actual worker. Measure peak allocation and sustained rate separately from these functional cases.

The `scheduler_load_` fixture requests 88 distinct 128 KiB articles across two groups and five files on a loopback provider with four connections. Its initial allowance admits 53 replies. The unrelated group finished while the pack retained 37 of 72 articles. After reopening the database and increasing the allowance, the fixture confirmed exactly 88 BODY requests in total, equal wire accounting, the original unrelated completion time and all five SHA-256 digests. SQLite triggers count committed checkpoint values and their logical JSON byte lengths, including initial claims and restart rewrites. The metric excludes database pages, transaction logs, filesystem metadata and the quota ledger. The connection count samples the mock provider while the test also tracks the maximum simultaneous permits in use.

Before migration 47 a separate capture of the native load case passed in 3.75 seconds on the macOS development build. This duration includes fixture generation, verification and teardown. It provides no production throughput estimate.

| Measurement | Observed |
| --- | ---: |
| Decoded bytes | 11,534,336 |
| Encoded BODY bytes including framing | 11,727,046 |
| Peak provider permits in use | 4 |
| Sampled peak provider connections | 4 |
| Committed checkpoint writes | 104 |
| Cumulative checkpoint JSON bytes | 876,602 |
| Largest checkpoint JSON value in bytes | 11,830 |

The earlier provider and dispatch batch passed 23 selected native checks, including nine new cases. The eight intake tests ran in a later batch after the XML and watcher changes. The media and daemon results are separate from both counts.

An earlier full native test executable passed 88 distinct cases before the scheduling additions. Eight intake cases ran in the shared batch and 81 ran with ignored tool cases included. One date parser test overlapped. The latter run took 18.18 seconds with a maximum resident set size of 46,366,720 bytes reported by macOS time. This is the test process measurement under concurrent work. It cannot establish peak memory of the complete service and its workers. The local helper run used par2cmdline 2.0.0, system bsdtar, ZIP and a prebuilt macOS ARM64 debug worker with SHA-256 `b9f6f6f4ccccb047adbbfca8aa73b82920718406aefb7b385596b8460e320adf`. Later reservation changes received a focused rerun. Version-specific archive and provider limits still apply.

The daemon case submitted once through each protocol to an isolated Monarr peer. It lost the completion notification, reopened the producer database and stopped the peer. The startup timer invoked [the reconciliation routine](../../../crates/monarr-media/src/recovery.rs) and imported E01 around a conflicting E02 destination. After reopening, explicit reconciliation rejected changed E02 bytes with the original inode, length and modification time. Restoring the bytes published E02 once. A final reopen retained both episode slots, the original E01 identity, one grab and one imported binding. Only the approved season became available. The two runnable notifications still need a delivery check. The [independent Sonarr and Radarr exercises](usenet-contracts.md#writable-nzbget-consumer-profile) use a separate consumer interface.

## PAR2 staging and recovery

The [processor](../../../crates/monarr-usenet/src/processing.rs) records the actual verification and extraction outcomes with the staging directory and digests. The [consumer](../../../crates/monarr-usenet/src/consumer.rs) carries those outcomes into its publication record. [NAS checks](../../RUST_CONSOLIDATION.md#par2-name-recovery-and-resource-limits) cover the native worker and [local reference cases](../../../crates/monarr-usenet/src/real_tools_test.rs) exercise the external verifier too.

The ordinary staging cases need only the shared development cache. For the second command, use an isolated host with par2cmdline, bsdtar, a supported sandbox and a matching Usenet-enabled Monarr binary at the specified absolute path.

```sh
cargo test --locked -p monarr-usenet --lib processing::aliases
MONARR_TEST_WORKER_BIN="${CARGO_TARGET_DIR:-$PWD/target}/debug/monarr" cargo test --locked -p monarr-usenet --lib -- --ignored real_tools_test::native_par2 real_tools_test::real_par2
```

## Rollback

Stop new inbox publication, pause active jobs and let current requests checkpoint. Disable `watch_dir` before restarting. Preserve the original files, database, quota and pacing ledgers, watch receipts, group deadlines, file holds and private scratch. Restore the previous job cap if needed. Removing a quota, pacing limit, time gate or space reserve can admit new traffic. Keep affected groups manually paused before rolling back to a binary that lacks these controls. Confirm eligibility, remaining allowance and file order before resuming. Never resend existing jobs to another client as a recovery action.


## Interrupted segment checkpoint

The [provider fixture](../../../crates/monarr-usenet/src/provider_tests.rs) `provider_reopens_after_durable_write_without_segment_checkpoint` refused a checkpoint after the first segment reached disk and, in a separate run, after the second. It changed the uncommitted bytes, reopened the database and offered only the articles missing from durable progress. The test passed with one verified output and no publication of the uncommitted bytes. This is a failed checkpoint, distinct from the importer process-exit test.
