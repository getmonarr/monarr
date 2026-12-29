# Phase 04 · Qualify torrent engines and seed-safe automation

[Phase index](README.md#delivery-sequence) · [Remaining work](#remaining-work) · [Recorded checks](#recorded-checks) · [December evidence](evidence/p04-candidate-2026-12-13.md)

**If two clients hold the same torrent hash, can Monarr change one without interrupting the other or breaking a seed?**

Depends on [P02](02-durable-jobs.md) · Shares transfer safeguards with P05 and P06 · Transfer, Guardian and tracker maintainers

A torrent can be imported, seeding and subject to tracker obligations simultaneously. Two clients can hold the same hash with different files selected. Every mutation needs an instance, generation and verified ownership. An import never authorizes removal.

## Execution sequence

[Delivery plan](DELIVERY.md) · [Roadmap](../ROADMAP.md#first-work-to-schedule) · [Reload result](evidence/delivery-2026-12-12.md#experiments) · [Paired timing trials](evidence/delivery-2026-12-12.md#linux-replay-on-one-build)

Use P00's pinned clients and P01–02's file and attempt identities. Keep qBittorrent and Transmission as permanent protocol owners on separate routes. Private tracker downloads stay with qBittorrent. MonarrBT owns Mycelium. R05 owns qBittorrent observations and tuning. R10 records each independent trial. An endpoint change under a familiar name can send the previous login or a destructive command to another client.

**Next check.** Preserve the tested qBittorrent route. Close the wider client and tracker duties after the P07, P03 and P09 integrations.

## Remaining work

1. **P04-A and P04-B · Reuse the endpoint controls.** Repeat [credential rotation](../../scripts/verify_downloader_rotation.py) and session renewal on selected client versions. Reuse a hash on two instances and a numeric ID after reconnect. Compare exact file priorities, paths, categories and origin. No token or mutation may reach the sibling.
2. **P04-C · Bound the handoff.** Reconcile one stopped copy after an accepted add loses its reply. Exercise both observed and missed verification windows in the [handoff trial](../../scripts/verify_torrent_handoff.py). Separately classify pure v2, hybrid, magnet-only, private and incomplete inputs by supported proof. A missed check never authorizes a resume.
3. **P04-D and P04-E · Verify ongoing duties.** Combine active readers, extraction, upgrades, cross-seeding, announcements, tracker deadlines and ratio or seed-time rules. Compare the maker output, permitted slots and tracker totals before permitting a cleanup decision. Keep tuning in preview until matched workloads show a benefit without lost duties.
4. **P04-F · Account for other clients.** Start with [inspection](../../scripts/verify_transfer_check.py). Record Deluge, rTorrent, aria2 and legacy standalone MonarrBT state separately. For each requested write capability prove add, selected slots, pause, reconciliation, failure and safe removal on a disposable instance. Preserve unsupported configurations inactive.

**Exit.** Publish a versioned client-by-action matrix. Require one accepted add for each intent, intact seeds, no stale-owner mutation and no waived tracker obligation. Keep qBittorrent as the user's selected client.

### Recorded checks

| Task | Recorded evidence · 12–13 Dec 2026 | Action | Exit proof |
|---|---|---|---|
| P04-A | **[Scoped pass](evidence/delivery-2026-12-12.md#experiments)** · The full named Transmission test passed, including redaction, reorder, removal and restart. | Preserve the [daemon reload regression](../../bin/monarr/src/runtime/tests/transmission_instances.rs). Check exact synthetic passwords, redacted fields, reorder, removal and restart. Review named vault rotation separately. | Neither password appears in the response. Only writable routes are advertised. Removed routes stay absent and surviving IDs and credentials match after reopening. Keep the failure recorded until the whole test passes. |
| P04-B | **[Scoped pass](evidence/delivery-2026-12-12.md#downloader-admission-and-replay)** · Primary credential rebinding and failed persistence were rejected. Both RPC dialects isolated reused IDs on loopback. | Verify [credential binding](../../crates/monarr-core/src/config/transmission.rs) on the primary route. Test changed endpoint, user, cleared vault value, failed persistence and conflicting explicit driver and instance in [routing](../../crates/monarr-clients/src/lib.rs). | Two loopback peers receive zero misplaced credentials or commands. Rejected patches leave configuration, overlay and routed clients unchanged. Reuse a numeric ID and rotate sessions under both RPC dialects. |
| P04-C | **[Scoped pass](evidence/delivery-2026-12-12.md#linux-replay-on-one-build)** · Both paired runs passed. Missed verification stayed held and observed verification survived restart. Both destinations stayed stopped. | Bind [handoff](../../crates/monarr-clients/src/migrate.rs) to the reviewed endpoints. Change the target after pause. Repeat the [paired trial](../../scripts/verify_torrent_handoff.py) with `--qbit-pair-default` and `--qbit-pair-hold` in separate sandboxes. | An unwritable target prevents pause. Replacement blocks replay. At 1,500 ms refresh, actual checking permits verified staging. A missed observation retains `rechecking` across restart. Require one add and one check each. Exit 3 leaves the control open. |
| P04-D | **[Scoped pass](evidence/execution-2026-12-12.md#protected-seeds-and-active-viewers)** · The policy race rejected a stale removal while a verified range read stayed open. Separate qBittorrent and Transmission upgrades preserved seed links and paused siblings. | Race Guardian, cross-seeding and a late removal against a mirrored hash and a protected seed. Repeat the P07 pack import with a paused sibling under R01 resource pressure and R09 playback. | Compare selected slots, seed links, tracker counters and active generations. Zero sibling mutations or retirement. Preserve unsupported client exports read-only. |
| P04-E | **[Scoped pass](evidence/delivery-2026-12-12.md#downloader-admission-and-replay)** · Racer admission, Maker readback, tracker accounting and stopped-copy rules passed locally. Tuning benefit remains unmeasured. | With the ordinary route pinned, replay stored Racer announcements, duplicate arrivals and a rejected tracker. Compare Maker output by reading back metainfo. Exercise category and tag rules on a stopped copy before any tuning trial. | Filter and tracker decisions agree. Each accepted release creates one intent. No external announcement is sent. Tracker accounting and manual settings survive an interrupted preview. |
| P04-F | **[Scoped pass](evidence/execution-2026-12-12.md#independent-aria2-inspection)** · A real aria2 job remained paused with the expected manifest. Deluge and rTorrent passed protocol fixtures. Write access stays disabled. The [two exports](evidence/delivery-2026-12-12.md#queue-ownership-and-recovery) preserved unknown slots. | Independently inventory MonarrBT exports, Deluge, rTorrent and aria2. Export and reopen a paused transfer twice with incomplete ownership data. | Preserve paths, slots, pause and unknown state. These clients stay disabled for writes. Record unsupported operations as open even when preservation passes. |

A tests Transmission independently. B applies per engine. Run E after B and F from the inventory. D waits for the selected P07 route. C is necessary for a handoff claim, while ordinary acquisition uses B. Keep tuning in preview. On uncertainty fence commands, preserve both copies and reconcile the journal. R11 requires a separate owner-switch and handback rehearsal before retirement.

## Current staging boundary

The [downloader trials](evidence/delivery-2026-12-12.md#downloader-admission-and-replay) record the P04-B and P04-E local checks. The [policy trials](evidence/torrent-handoff.md#client-policy-and-admission-trials) describe the limits of replay and cancellation.

**Partially implemented.** The [handoff qualification record](evidence/torrent-handoff.md) separates local checks from release criteria. A verified stopped copy is the current handoff limit. Active cutover, source retirement and live tracker qualification remain open.

The [compact resume reader](evidence/torrent-handoff.md#compact-resume-files) preserves historical pause evidence from explicit read-only exports. A [seventh handoff interruption](evidence/torrent-handoff.md#process-exit-during-handoff) checked the interval between confirmed source pause and destination submission. The same interruption then [passed with two independent daemons](evidence/torrent-handoff.md#confirmed-pause-with-two-daemons) on isolated Linux.

The [early qBittorrent trials](evidence/torrent-handoff.md#two-qbittorrent-instances) needed a faster refresh to observe verification. The [later 1,500 ms controls](evidence/delivery-2026-12-12.md#linux-replay-on-one-build) each made one stop, one add and one check. A missed check stayed in `rechecking` across restart. A check observed with a constrained destination preserved verification. Neither trial resumed or retired a client.

## 04.1 · Define the engine matrix

The [initial reload failure](CONSOLIDATION_AUDIT.md#local-verification-and-handoff) was resolved for [named Transmission instances](../../crates/monarr-core/src/config/transmission.rs). The [rerun](evidence/delivery-2026-12-12.md#experiments) verified exact secret redaction, removal and restart. [Primary credential checks](evidence/delivery-2026-12-12.md#downloader-admission-and-replay) covered endpoint changes and failed persistence. Review old vault records without an endpoint binding before accepting an installation.

[Client adapters](../../crates/monarr-clients/src/lib.rs) negotiate qBittorrent capabilities and select Transmission RPC per session. [Manual adds with or without custom options](../../bin/monarr/src/runtime/control_transfers.rs) and catalog grabs use [durable reservations](../../crates/monarr-db/src/torrent_attempts.rs). Manual jobs have zero automatic targets. A lost reply retains the original reservation. [Controls](../../bin/monarr/src/runtime/control.rs) require the matching client, reference and marker for a managed job. A handoff or cross-seed journal blocks new reservations and legacy hash writes. Rehearse every interactive interface and tracker action against this contract.

1. Make qBittorrent and Transmission first-class named instances with independently tested inventory, write, recheck, export, location, selection, label, limits and removal capabilities. Return a reason for every unsupported operation. Isolate polling, retries and credentials per instance.
2. Treat exports from the old standalone `monarr-bt` as a historical migration source. The [embedded engine](../../crates/monarr-bt) serves Mycelium separately. Its separate checkout at commit `9c8a810` marks the engine deprecated and archived in its README. Preserve any legacy exports for read-only reconciliation. Follow the [current qBittorrent integration](../QBITTORRENT_INTEGRATION.md) for managed, sidecar and external operation. Require an unmodified client approved for the target tracker. Do not revive the archived engine or claim Monarr can seed without a qualified torrent client.
3. Inventory [Deluge RPC](https://deluge.readthedocs.io/en/latest/reference/rpc.html), [rTorrent XML-RPC](https://rtorrent-docs.readthedocs.io/en/latest/scripting.html) and [aria2](https://aria2.github.io/manual/en/html/aria2c.html) as optional adapters. Preserve unsupported source entries disabled with a migration report. Qualify each through read-only snapshots, paused writes and the handoff tests below if selected for replacement. Keep its existing service for uncovered workflows through P18.

[Held migration reports](evidence/torrent-handoff.md#preserving-unsupported-clients-and-paused-jobs) passed seven local cases. An explicitly selected read-only SQLite export or compact resume file can preserve recorded pauses. Deluge, rTorrent and aria2 appear as disabled evidence. Their live control workflows remain open.

## 04.2 · Establish trustworthy observations

Retain the [qBittorrent integration](../QBITTORRENT_INTEGRATION.md), [sync cache](../../crates/monarr-clients/src/qbit_sync.rs) and [hook](../../crates/monarr-clients/src/qbit_hook.rs). Exercise both [4.x](https://github.com/qbittorrent/qBittorrent/wiki/WebUI-API-%28qBittorrent-4.1%29) pause/resume and [5.x](https://github.com/qbittorrent/qBittorrent/wiki/WebUI-API-%28qBittorrent-5.0%29) stop/start, add flags, response variants and seed-mode capability changes. On stale revision, logout or restart, request a full baseline. Merge partial rows and removals only into their originating instance. Treat hook notifications as refresh requests. Preserve supervisor and database safeguards, requiring explicit management authority for restarts or tuning.

Keep [adaptive trials](../../crates/monarr-clients/src/qbit_tuner.rs) in consolidation workstream 5. The [runtime](../../bin/monarr/src/runtime/control_transfers.rs) persists endpoint-specific undo state. [Loopback tests](../RUST_CONSOLIDATION.md#second-verification-record) covered lost responses, restoration, restart without resuming live mode, manual drift and endpoint replacement. [Phase 9](../RUST_CONSOLIDATION.md#other-compatibility-checks) added fresh counter checks. Interrupt each database and WebAPI boundary by terminating the process. Verify restoration happens once and preserves operator changes. Replay resets, disk pressure and rate limits against equal recorded demand before claiming gains. Live performance and tracker compliance remain unverified.

[Transmission negotiation](../../crates/monarr-clients/src/transmission_rpc.rs) begins with [legacy RPC](https://github.com/transmission/transmission/blob/4.0.6/docs/rpc-spec.md). RPC 6 advertised in a session challenge or session metadata selects [JSON-RPC 2.0 with snake_case keys](https://github.com/transmission/transmission/blob/main/docs/rpc-spec.md). Permit a single retry on a renewed session challenge. A mismatched reply ID or ambiguous result holds a bound add. [Label and file controls](../../crates/monarr-clients/src/transmission_controls.rs) read back category, markers and ordered slots. Reject an empty file selection because Transmission applies it to all files.

[qBittorrent inspection](../../crates/monarr-clients/src/qbit_control.rs) discards a synthesized content path without file evidence. [Media enumeration](../../crates/monarr-media/src/lib.rs) checks selected slots, progress, lengths and disk paths. A missing live manifest cannot authorize scanning the save directory. An explicitly bound legacy slot can still name an individual file.

Qualify both protocols against actual daemons. Exercise recently active deltas, removals, full baselines, exact low-priority round-trips and independent polling across several named clients. Require no-overwrite proof before enabling Transmission path moves. Replay numeric ID reuse, remapping errors, incomplete moves, metadata loss and contradictory counters before publishing.

## 04.3 · Make handoff reversible

The [durable migration path](../../crates/monarr-clients/src/migrate.rs) requires explicit live hashes and distinct named instances. It checks the exported v1 payload and complete original layout, pauses the source, records a submission marker in SQLite and adds a stopped copy with checking enabled. Success requires observing active checking followed by verified stopped completion. Reconcile interrupted adds and rechecks from the receipt without repeating either command. Missing evidence holds the operation. A confirmed failure can restore an originally active source only with a matching durable stage and a verified stopped target or proof of non-submission. Reused IDs with changed creation times block rollback. [Delayed resume confirmation](evidence/torrent-handoff.md#active-source-rollback) polls the source after one start command and verifies the destination again before recording rollback. Successful staging leaves both clients stopped.

The [local handoff fixture](../../crates/monarr-clients/src/lib.rs) now covers seven child exits, including a lost pause reply, confirmed stop, add, recheck, observed checking, final verification and rollback. Successful recovery observed one add, one recheck and zero source removals. Interrupted rollback remained held after one resume. The qBittorrent source was a loopback API. The destination simulated Transmission. The [independent Linux rehearsal](evidence/torrent-handoff.md#independent-stopped-handoff) also verified a stopped 72 MiB v1 payload from qBittorrent 5.0.4 to Transmission 4.0.6, replay after Monarr restart, and a separate private torrent refusal. Only an exactly empty v2 field counts as absent. A [regenerated creation timestamp](evidence/torrent-handoff.md#interrupted-add-with-a-regenerated-timestamp) exposed a second replay failure. The corrected Linux build recovered after a forced exit before the add reply. Three 1.2-second delays changed the export timestamp across recovery and replay without a repeated add or recheck. A separate [active source trial](evidence/torrent-handoff.md#active-source-rollback) forced a file priority mismatch after the stopped target verified. After the fix, qBittorrent resumed once, Transmission remained stopped and the receipt survived replay. Preserve unversioned receipts and the original export when rolling back.

1. Exercise two real instances of one driver and each supported direction. Verify activity, categories, save layout, selections, tracker tiers, time and ratio obligations. Source counters preserved for review grant no seeding credit on a target.
2. Keep managed jobs, private or restricted trackers, [v2 and hybrid identities](https://www.bittorrent.org/beps/bep_0052.html), padding, renamed and partial layouts blocked until independently qualified against [metainfo](../../crates/monarr-metainfo/src/metainfo.rs), [P01](01-safety.md) and [private tracker restrictions](https://www.bittorrent.org/beps/bep_0027.html).
3. Before enabling cutover, acknowledge obligations and switch the active binding atomically. Resume according to original intent. Keep the stopped source through an observation window. Separate, explicit torrent-only retirement requires fresh proof and a recoverable export.

## 04.4 · Coordinate racing, cross-seeding and creation

Match [autobrr actions](https://autobrr.com/filters/actions) against [Racer](../../crates/monarr-racer/src/actions.rs) with saved announcement replays. Preserve filter order, exclusions, freeleech, delay, queue priority and per-tracker budgets. Persist action identity, retries and outcomes across reconnects. Route acquisition through [P03](03-indexers-and-policy.md) and the shared reservation so an IRC announcement and RSS hit cannot double-grab. Redact passkeys in previews and restrict outbound actions.

[Cross-seed injection](../../crates/monarr-crossseed/src/injection.rs) reserves a dedicated root and candidate hash, adds stopped and checks the observed marker, slots and recheck. Resume requires complete verified pieces and applicable policy permission. Partial results stay stopped with missing slots disabled. Preserve uncertain links for inspection. Qualify interrupted [linking](https://www.cross-seed.org/docs/tutorials/linking), long rechecks, [season packs](../../crates/monarr-crossseed/src/season_pack.rs), renamed files and independent missing-data storage before enabling any write into a partial tree. Retain [matcher](../../crates/monarr-crossseed/src/matcher.rs) coverage across strict and flexible modes.

Keep [Maker](../../crates/monarr-maker/src/lib.rs) private v1 output supported. Compare creation, inspection, tracker presets, season warnings and edits against [mkbrr](https://github.com/autobrr/mkbrr). Preserve the raw info dictionary for announce-only edits. Show any changed content key before publishing. Gate hybrid and v2 creation on deterministic piece and Merkle verification against independent clients.

## 04.5 · Constrain Guardian

[Stalled job review](evidence/torrent-handoff.md#stalled-job-review) now preserves ordinary stalled sources while checking an explicitly selected, already imported alternative. Keep automatic acquisition and switching disabled. Prove owner transition, approval expiry and rollback before introducing a writer.

The [duplicate review](evidence/torrent-handoff.md#duplicate-output-review) identifies identical, currently verified outputs without choosing a winner. Rerun on the intended library and keep deletion disabled.

The [category rule check](evidence/torrent-handoff.md#category-rules-and-ownership-tags) applied two ordinary tags once, refused ownership changes and left the unrelated category intact. Verify these rules with the selected daemon before unattended use.

Compare [qbit_manage](https://github.com/StuffAnThings/qbit_manage), [Cleanuparr](https://github.com/Cleanuparr/Cleanuparr) and [qui](https://github.com/autobrr/qui) rules for tags, stalled items, unwanted files, share limits, orphan handling and multiple instances. Replay [Decluttarr](https://github.com/ManiMatter/decluttarr) obsolete requests and [Swaparr](https://github.com/ThijmenGThN/Swaparr) repeated stall checks. A resolved target can share a transfer with an outstanding target. Consult all bindings before proposing removal.

[Cleanuperr](../../crates/monarr-guardian/src/cleanuperr.rs) scopes strikes to a pending job and generation and resets on progress. NZBs, stale observations and unowned rows cannot spend strikes. [Guardian ownership](../../crates/monarr-guardian/src/store.rs) rejects handoff and cross-seed receipts during preview and execution. Require confirmed detachment or protected tracker tags before blocklisting. [Safe removal](../../crates/monarr-clients/src/safe_remove.rs) verifies absence across the batch before payload cleanup. Still exercise tracker exemptions, outage recovery, stale approvals, unavailable siblings, orphan handling and library dependencies under dry-run locks.

## Qualification and rollback

Run focused local checks with generated content and isolated clients.

```sh
cargo test --locked -p monarr-clients --test qbit_531_contract
cargo test --locked -p monarr-clients --lib transmission
cargo test --locked -p monarr-guardian --lib cleanuperr
cargo test --locked -p monarr-crossseed --lib partial_match
cargo test --locked -p monarr-racer --lib action_pipeline
cargo test --locked -p monarr-maker --lib builds_valid_private
```

Follow the [focused checks and rollback procedure](evidence/torrent-handoff.md). Preserve the [independent interruption cases](evidence/torrent-handoff.md#interruptions-during-and-after-verification) at source pause, observed checking and final verification. A separate [lost rollback reply](evidence/torrent-handoff.md#lost-reply-during-rollback) also passed with the source active, the destination stopped and replay blocked. Exercise corrupt same-sized pieces, lost responses, identical hashes, mixed NZB polling, private tracker holds and offline siblings. Require zero wrong-client writes and zero deleted payloads. A future managed cutover must yield one active owner and one verified import. Archive redacted traces, file identities, tracker decisions and restart counts for [P07](07-tv-and-movies.md). Tracker exceptions and optional engine demand remain installation-specific.
