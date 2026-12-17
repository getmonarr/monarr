# Torrent handoff qualification

[Phase 04](../04-bittorrent.md) · [Official downloader library trials](delivery-2026-12-12.md#official-downloader-library-trials) · [Ownership and recovery](ownership-and-recovery.md) · [Execution record](../EXECUTION.md)

This record covers local qualification with disposable payloads, SQLite, isolated client doubles and a [separate Linux run](#independent-stopped-handoff) with both daemons. The live operation in [migrate.rs](../../../crates/monarr-clients/src/migrate.rs) stages a second **stopped** torrent. A `migrated` item means that the staged copy passed verification. The source remains present, tracker routing stays unchanged and Monarr does not transfer a catalog binding or give the target credit for historical seeding.

## Client policy and admission trials

On 12 December the following local checks exercised synthetic announcements, disposable SQLite and loopback peers. None submitted a release to a public tracker.

| Component | Evidence | Limit |
|---|---|---|
| [Racer](../../../crates/monarr-racer/src/lib.rs) | A matched release with an attached store now reaches the action queue or catalog only after its row is durable. Explicit actions record pending summaries. An insert failure prevented dispatch. Simultaneous duplicate arrivals produced one match. Removing the action pipeline prevented fallback to an implicit grab. | A match returned to the synchronous caller still precedes durable dispatch. The operator must check the stored result. |
| [History](../../../crates/monarr-racer/src/store.rs) | Pending explicit intents survived pruning. A full set of pending rows refused new matched work. Terminal rows became eligible for pruning. Fresh boot used accepted and pending rows within the configured window. Failed, malformed and old rows could not crowd out valid entries in the limited result. | The history and in-memory cache are bounded. Uncertain outcomes stay pending for review. There is no automatic replay of uncertain external side effects. Filter rate counters still reside in memory. |
| [Cancellation](../../../crates/monarr-racer/src/lib.rs) | Turning on listen-only mode or the emergency stop during admission prevented release events and actions. A known cancellation recorded a generic rejection, released its queue slot and allowed a fresh match after reload. | Delivery already in progress has a different outcome boundary. |
| [Maker](../../../crates/monarr-maker/src/lib.rs) | A private two-file torrent was written and read back. The layout, tracker tier, private flag, identity and three piece hashes matched. Changing the second file without changing its length invalidated the shared boundary piece and the final piece. | Local v1 readback. Independent predecessor comparison and other formats remain open. |
| [Guardian](../../../crates/monarr-guardian/src/lib.rs) | A stopped copy gained two tags and a category once. A second pass proposed no changes. The other transfer, ownership and manual tags, tracker balance, ratio, limits and paused state survived. No resume, removal or announcement occurred. | Recording client with real database rows. |
| [Tuning](../../../bin/monarr/src/runtime/tests.rs) | Cancelling a loopback preference read during preview and opening the same database preserved the account, traffic counters and manual thread setting. There were no writes, trials or undo records. A repeated preview returned the same proposal. | The interruption used future cancellation and runtime restart. Verify in the target client before enabling automated tuning. |

## Support and refusal matrix

| Operation | Required evidence | Hold or refusal |
|---|---|---|
| Runtime preview | Unique clients, fresh source identity, exported v1 metainfo, original layout, complete normal-priority slots, destination path round-trip, stable file identities and every piece verified. Tracker filter matches the exact domain. | Missing export, ambiguous instances, private or restricted tracker, managed job, existing receipt, occupied destination, aliases, partial or renamed files, padding, hybrid or v2 layout. An earlier preview confers no authority to write. |
| Checked staging | Supply distinct instance IDs, explicit hashes, `dry_run=false` and `start_paused=true`. The source must already be stopped or confirm its pause. The target must return the receipt marker, category, tags and mapped root. Observe checking followed by stopped completion and revalidate the payload. | Skip checking, automatic retirement, route changes, lost ownership, missing evidence and an unobserved recheck cannot report successful staging. Two named instances of the same driver are permitted. A driver that cannot export can only be a destination. |
| [Transmission](../../../crates/monarr-clients/src/transmission_rpc.rs) | Legacy RPC and advertised RPC 6, one session renewal, correlated JSON-RPC replies, hash addressing and labels. Category uses a reserved reversible label. File indices follow the ordered files and fileStats arrays. Cross-check completion counts, wanted flags, metadata, unchecked bytes, total and individual lengths. | An incomplete selected file or conflicting observation suspends [media enumeration](../../../crates/monarr-media/src/lib.rs). An empty Transmission manifest cannot authorize a shared-directory scan. Numeric client IDs grant no ownership. |
| [Transmission controls](../../../crates/monarr-clients/src/transmission_controls.rs) | Update category or tags with marker preservation. Select known slots for normal, high or unwanted priority. Read back the resulting labels or file manifest and check transfer identity. | Refuse empty, duplicate, out-of-bounds and unsupported priority requests. Do not infer completion from an acknowledged recheck or reannounce. Server-side moves, export and mixed tuning requests remain unsupported. |
| [Cross-seed](../../../crates/monarr-crossseed/src/injection.rs) | Reserve the link tree, use the selected client, add stopped with checking enabled and verify the marker, slots, paths and recheck. Resuming requires complete matching pieces, intact links and permission in the configured policy. | Previous acquisition attempts, bound jobs and unresolved owners block dispatch. Missing slots stay unselected and partial matches stay stopped. Preserve uncertain links. Private torrents require explicit verified auto-resume permission. |
| [Guardian](../../../crates/monarr-guardian/src/store.rs) | Prune and automation decisions check the same owner in preview and execution. [Hash-only controls](../../../crates/monarr-db/src/torrent_attempts.rs) and new acquisitions check reserved hashes too. | A handoff or cross-seed journal blocks these operations even when only one client reports the torrent. This hold lasts while the key exists, including after verification. |
| [Cleanuperr](../../../crates/monarr-guardian/src/cleanuperr.rs) | One verified, pending acquisition owner. Persist strikes by job and generation. Changed progress resets them. Ordinary stalled jobs are held for review. Other eligible cleanup cases require confirmed detachment or tracker protection before blocklisting. | Exclude NZBs, unowned or stale observations and competing targets. Degraded hydration forces preview. [Safe removal](../../../crates/monarr-clients/src/safe_remove.rs) checks every original client's inventory before unlinking any payload. |

## Preserving unsupported clients and paused jobs

The [transition classifier](../../../crates/monarr-transition/src/client_inventory.rs) keeps unsupported or historical downloaders in `preserved_download_clients`. An implementation or recognized container image takes precedence over a misleading display name. Source evidence has an opaque reference and a disposition. It carries no client URL, password, writable configuration or runnable adapter. Active or uncertain unsupported Servarr rows prevent activation of the affected application. An explicitly disabled row remains visible. A disjoint supported instance keeps its own eligibility.

For historical jobs, pass the **file itself** in the existing `search_roots` array. Choose a standalone read-only export ending in `.monarr-bt.sqlite`. The [offline reader](../../../crates/monarr-transition/src/client_inventory/offline.rs) never searches directories for these databases. It opens a private copy, refuses linked sources and companion journals, and reads the current `transfers` table. The default discovery options can still inspect other configured sources. Disable those options for a snapshot-only rehearsal.

The two database fixtures cover the initial table and a migrated backup with a retained older table. They verify an unchanged export, one recorded pause, no duplicated rows from the old table, no exposed private values and no client, stop or cutover action. A conflicting hash under another driver makes the observation ambiguous. Neither the legacy display alias nor a more recent state chooses an owner. The fixture also checks a repeated input path, unknown state and refusals for incomplete or unsafe inputs.

The other three tests cover Servarr settings, older serialized plans, explicit configuration evidence and misleading deployment names. This qualifies read-only reporting. Two more tests cover read-only compact resume JSON. Live snapshots from Deluge, rTorrent and aria2 and migration of active seeding obligations remain open. Keep the original writer and any existing exports.

### Compact resume files

The [offline reader](../../../crates/monarr-transition/src/client_inventory/offline.rs) also accepts explicitly selected read-only copies of the archived `a78e0e4` resume format. Use the original 40- or 64-digit hexadecimal filename and `.json` extension, schema version 1 and at most 16 MiB per file. An observed pause and a request to pause after metadata are different evidence. Two [fixture cases](../../../crates/monarr-transition/src/client_inventory/offline.rs) exercised both, conflicting ownership across JSON and SQLite, malformed identity, unsupported version and unsafe inputs. The reader follows no embedded path, establishes no payload integrity and starts no client.

## Independent stopped handoff

The Rust owner ran qBittorrent 5.0.4 and Transmission 4.0.6 (38c164933e) in a disposable Linux container with loopback as its only interface. The input was a generated 75,497,472-byte single-file v1 torrent under a shared temporary root. No trackers, web seeds, external peers or existing downloads participated.

1. Binary `ce4782331a8c60cd458a76f446566aa06d738cbc666d664d5f74d3731433cdde` refused the preview despite an exact v1 export. qBittorrent's listing and properties both returned an empty string for the v2 hash. The [adapter](../../../crates/monarr-clients/src/lib.rs) now treats only the empty string as absent and checks the [properties response](../../../crates/monarr-clients/src/qbit_control.rs) too. Whitespace, malformed and real v2 values still block staging. The v1 verification rules stayed in place.
2. Binary `2fcc669243dc307d77105191c8521e8a209a10e58be01b69054f2db5a462b401` verified the file and zero tracker tiers in preview. Transmission stayed empty and SQLite had no receipt. The isolated test closed its read-only SQLite connection before each daemon restart.
3. Explicit stopped staging produced one verified receipt. Repeating the same request after restart kept Transmission ID 1, the original label, status 0, progress 1 and error 0. The source remained stopped with the same hash. Both clients reported zero uploaded and downloaded bytes. The file's device, inode, length, link count and SHA-256 were unchanged. The control plane reported no routing changes.
4. The same build refused a second synthetic torrent with its private flag set in preview and live mode. The source remained in place. No target or receipt appeared.

The successful harness digests were `79b3e54df333c7ea5091432e7e8d2834d3147e0f3a3b134918700b76105995a0` for public v1 and `eb06a361dfc7a33ed5083b18588f885888ab97ed4a6376339c6adf3883292e61` for the private hold. These runs qualify one stopped staging direction. They give no authority to resume either client, move a managed binding, claim seeding credit or retire a writer.

### Interrupted add with a regenerated timestamp

A separate relay interrupted Monarr as soon as Transmission accepted the stopped add, before returning its reply. On `2fcc6692` the receipt correctly stayed in `submitting`, but a delayed replay held even with the original source and marker. Repeated qBittorrent exports of the generated fixture without a creation date showed only one difference. The outer creation timestamp advanced by one second. The encoded info dictionary was identical. A control with a fixed creation date passed recovery and replay on the same binary.

[New qBittorrent receipts](../../../crates/monarr-clients/src/migrate.rs) prefix the fingerprint with `qbt-export-v2:`. This identifies the proof format. BitTorrent v2 remains unsupported for migration. The fingerprint normalizes one nonnegative integer at the root key `creation date` in a canonical export. The destination receives the original bytes. The tests vary the timestamp on every export and verify that tracker URLs, tier order, web seeds, an unknown extension, a nested date, field removal or changed info remain significant. Malformed or duplicate fields and trailing bytes are refused. Other clients and unversioned receipts retain byte-exact comparison. A changed export with an older receipt must stay held for review. Preserve the receipt and both stopped copies if rolling back to an older binary.

**Independent interrupted run passed.** The owner ran binary `75a8e91c4067591150329f4391842d1ee75324051c6bd12c56bf27985be4e43f` with harness `c536959684e3949435b1921bcab169e2423b9ea7f0ff80399373fa3b6f37c431`. The only client source changes recorded during compilation were test additions and formatting. The same 72 MiB fixture, qBittorrent 5.0.4 and Transmission 4.0.6 were isolated as above.

1. Wait 1.2 seconds before the add, before recovery and before replay. The relay verified that only the outer timestamp advanced and the exact info dictionary stayed unchanged. It killed Monarr after the accepted add and before sending any response bytes.
2. Check the stopped source directly. Check the single stopped target, its ID, marker, added time, file identity and bytes. The SQLite receipt had the new prefix and stage `submitting` with no remote ID yet.
3. Restart and reconcile the identical intent. The relay observed Transmission actively checking (2) and stopped again (0). The receipt advanced to `verified` with the original marker. A further restart and replay left the same receipt, one accepted add, one accepted verification command, no source removal and zero payload bytes transferred over the network.
4. A separate private fixture on this binary was again refused in preview and live mode without a target or receipt. The interrupted control with a fixed timestamp also passed.

### Active source rollback

The Linux rehearsal used the same generated 72 MiB payload, qBittorrent 5.0.4 and Transmission 4.0.6. An isolated relay permitted one stop, one stopped add, one verification and one start on the original hash. At the verified stopped destination it changed only the file priority shown to Monarr. Direct client reads still saw the original values. The first probe could not read Monarr's exclusively locked database. Subsequent probes paused just the disposable Monarr process at relay barriers, copied the database and WAL, resumed it and opened a separate copy to check the durable stage.

On binary `e65d82e77c5089374ff66428762b736df3ada76b915d1370bee6d0a90db4f6c7`, qBittorrent accepted the start request. Monarr read the inventory before qBittorrent reported its new state. The source returned to seeding, but the receipt remained at `restoring`. This run failed the acceptance check.

The [handoff code](../../../crates/monarr-clients/src/migrate.rs) now waits for matching source activity after a single resume. It polls at 50 ms intervals for the configured settle period, bounded to 0.5–30 seconds. Before recording `rolled_back` it checks the destination again. A timeout or an ambiguous response leaves the receipt fenced. No repeated handoff can issue another resume from this stage. The [local fixture](../../../crates/monarr-clients/src/lib.rs) observed two stale stopped responses, then seeding. Both the delayed case and a separate abrupt exit during rollback passed. The interrupted case stayed fenced.

**Independent retest passed.** Linux build `11c8a9ef578eb549e0fafcc3ac12235611554775bfdf03c4ad81801aadb78a64` recorded `rolled_back` after the forced mismatch. The origin was seeding, the destination was stopped and verified, and the original bytes were unchanged. A fresh daemon refused the same handoff and preserved the receipt. In total there was one pause, one resume, one stopped add and one recheck. Neither client removed the transfer or exchanged payload bytes. The disposable harness had SHA-256 `6c4cb33d8a26fe6464bfe058be9739e609a2df281905639d80faed0bc76e9103`. The same fault on the [priority build](native-scheduling.md#group-priority) `58c8378cc8419c3bd87aa6f9c16128302f7eced997d3b6dc3a23b528a46ab731` produced the same receipt, action counts and successful restart fence. This proves rollback of the staged copy under the tested fault. It does not qualify a change of writer, tracker handback or source removal.

### Category rules and ownership tags

The [shared ownership check](../../../crates/monarr-core/src/arr.rs) recognizes the reserved `monarr-` prefix in a comma-separated field, regardless of case or surrounding whitespace. The [Guardian planner](../../../crates/monarr-guardian/src/tagging.rs) excludes reserved additions and removals. The final tuning step refuses a patch containing one. The same rule applies to manual control, Transmission labels and recognition of an already managed source during migration.

The [stored rule fixture](../../../crates/monarr-guardian/src/lib.rs) used a recording qBittorrent backend and two transfers. Preview produced zero writes. Applying the matching category added `Series` and `Selected` with one write. Replay produced no changes. The manual tag, ownership marker and unrelated movie tags remained unchanged. A direct attempt to alter an owner tag was refused. The six focused tag checks include the manual admission, both Transmission RPC modes, interrupted migration and three Guardian cases. The independent Linux binary above predates this shared tag guard. Verify policy changes with actual client versions before enabling unattended tuning.

### Duplicate output review

Use `GET /api/v1/guardian/duplicates?limit=10` with operator authorization. Follow `next_after` as the next `after` value or supply one `catalog_item_id` alone. The [review](../../../crates/monarr-guardian/src/duplicates.rs) considers available TV and movie items, limits each page to 25 items and checks up to 128 candidate files per item. A page can verify at most 8 GiB. A single-item request can verify up to 128 GiB. Larger candidates stay held.

The local tests separated quality tiers, editions and episode sets even when file bytes matched. A group requires equal recorded digests, current full-file verification and equal quality, edition, language, format, score and node evidence. Linked or changed outputs and busy publication work stay held. A same-inode edit preserving size and modification time failed verification after reopening the database. The response exposes relative paths for review and always returns `can_delete: false`. Duplicate status grants no client or file action.

### Stalled job review

Request `GET /api/v1/guardian/replacement?source=<hash>&alternate=<hash>` as the current operator. Both values must be distinct 40-hex torrent hashes. [Guardian](../../../crates/monarr-guardian/src/cleanuperr/replacement.rs) requires one active first-generation owner for each, the same allowed category, matching catalog and episode targets, and a single selected video no larger than 16 GiB per transfer. The stalled job needs a persisted strike history without progress. The alternate must already have verified bytes, a seeding binding, a committed import and the exact download and library hardlink pair. Quality, edition and score evidence cannot degrade. Two fresh observations bracket the file check.

[The test](../../../crates/monarr-guardian/src/tests/swaparr.rs) checked absent strikes, an insufficient count, a missing receipt and a receipt owned by another writer. The matching pair verified after SQLite reopen. A private source, a missing verified byte and changed file contents blocked verification. Review preserved the original bytes, strike count and both bindings. There were zero client mutations, failure events or blocklist entries.

An ordinary public stall now produces `held_for_replacement` instead of removing the stalled source. The response always carries `can_switch: false`. The existing private and hit-and-run policies remain separate. No automatic search, switch, cleanup of the original, multi-file substitution or new acquisition is authorized by a review. An actual switch still needs a coordinated writer transition, fresh eligibility and rollback checks.

## Evidence by acceptance gate

The [execution record](../EXECUTION.md) tracks local runs. Each check below covers only its fixture. No gate has live tracker qualification.

The local client batch passed the three [Transmission loopbacks](../../../crates/monarr-clients/src/transmission_tests.rs) and the extended `lossless_migration` fixture. The checks used generated data and simulated session rotation. They distinguish stale or conflicting JSON-RPC responses from confirmed duplicate submissions. This local batch used no independent daemon or private tracker.

| Gate | Local evidence | Still required |
|---|---|---|
| 04.1 · Engine matrix | [Scoped grabs](../../../crates/monarr-media/src/torrent_recovery_tests.rs) exercise independent owners and stale re-adds. [Bound submission](../../../crates/monarr-clients/src/submission.rs) covers lost replies, duplicates and the Transmission marker. | Qualify each interactive interface and tracker action. Exercise two actual endpoints per driver, aliases and disabled adapters. Distinct IDs alone cannot establish physical independence. |
| 04.2 · Observations | [Client fixtures](../../../crates/monarr-clients/src/lib.rs) exercise qBittorrent 4.x and 5.x capabilities. [Transmission loopbacks](../../../crates/monarr-clients/src/transmission_tests.rs) cover both protocols, session rotation, file selection, tag changes, stale reply IDs and conflicting results. The media fixture rejects incomplete or contradictory wanted slots. | Replay logout, client restart, ID reuse and incomplete moves. Qualify live daemons, full and delta reconciliation, exact priority preservation and tuning under comparable loads. Transmission low priority projects to normal. |
| 04.3 · Handoff | The `lossless_migration` fixture passed cancellation and seven abrupt exits. A real stopped v1 staging and replay passed with both daemons. It also exercises equal-size corruption, refusal, disappeared targets, missed checks and rollback refusal for a replaced target. | Exercise real client restarts, changed endpoints and per-instance authorization. The [interrupted rollback](#lost-reply-during-rollback) passed with both clients running. Managed cutover, obligation transfer and retirement stay disabled. |
| 04.4 · Racing, cross-seed and creation | [Cross-seed fixtures](../../../crates/monarr-crossseed/src/lib.rs) cover concurrent triggers, partial selection, aliases, same-sized files and hardlink verification. | Prove durable Racer deduplication, quota recovery, link recovery and Maker compatibility independently. The three-second cross-seed observation window can expire before checking finishes. A held journal requires review. |
| 04.5 · Guardian | [Guardian fixtures](../../../crates/monarr-guardian/src/lib.rs) exercise ownership collisions, approval, strike recovery, tracker protection, degraded hydration and refusal to blocklist on failed detachment. | Replay stale approvals and unavailable siblings under real client latency. Verify tracking exemptions and orphan cleanup independently of transfer detach. |

## Entry points and authority

The [manual admission loopback](../../../bin/monarr/src/runtime/tests.rs) passed with qBittorrent custom options. After the client received an add and dropped the response, retries through both runtime entry points sent zero additional adds. A different accepted hash had one receipt and zero catalog targets. The [database restart fixture](../../../crates/monarr-db/src/torrent_attempts.rs) passed with a pending manual Transmission job, wrong-instance refusal and a new generation after removal. The runtime also rejected stale controls and duplicate observations of a single hash. Manual callers cannot supply or remove reserved `monarr-` tags. Use the current attempt reference after re-add.

The [CLI](../../../bin/monarr/src/main.rs) previews with `bt-migrate`. Execution requires `--execute`, named endpoints and one or more `--hash` arguments. The [web handler](../../../crates/monarr-web/src/handlers_transfers.rs) checks authentication for `POST /api/v1/transfers/migrate`. The [MCP tool](../../../crates/monarr-mcp/src/tools.rs) is `monarr_transfer_migrate`. All three converge on [runtime admission](../../../bin/monarr/src/runtime/control_transfers.rs). Neither changing the default client nor importing a movie authorizes handoff. A successful HTTP response can contain failed items. Inspect every status and detail.

Before qualifying interactive writes, replay missing credentials, non-admin access, read-only sessions, mutation locks, changed hashes after preview, re-used confirmations and direct resume of a held copy. Require zero client writes on denial. Check that explicit authorization is bound to the exact clients and hashes in each interface. A routing smoke test with a mocked control plane only proves dispatch.

### Process exit during handoff

The [migration fixture](../../../crates/monarr-clients/src/lib.rs) passed locally in 7.81 seconds with `cargo test --locked -p monarr-clients --lib -- lossless_migration`. It retained the cancellation cases and added two child processes. Each exited with code 86 inside the simulated Transmission client before replying or closing SQLite normally. The parent kept the qBittorrent loopback running, loaded the simulated destination observation from a separate file and reopened SQLite. The stopped add left a `submitting` receipt. The active recheck left `rechecking`.

Each recovered to `verified` with one source pause, one add, one recheck, zero source removals and unchanged payload bytes. Repeating the request preserved the stopped copy. This checks recovery of a Monarr process against simulated client state. Machine power loss and live tracker behavior remain untested.

The expanded fixture passed all 13 cases in the [client batch](p01-06-recovery-checks.csv). Its six process exits covered a lost reply to the source pause (`reserved`), accepted destination add (`submitting`), accepted recheck (`rechecking`), observed active check (`checking_seen`), verified result (`verified`) and accepted source resume during rollback (`restoring`). The last case remains fenced for review after a lost reply. The test compares the destination marker, ID and added time when present, retained source, exact command counts, unchanged routing, original payload and receipt after a refused replay.

A seventh child now exits **after** the source acknowledged its pause and a readback confirmed it stopped, before the destination submission. The parent recovered the `reserved` row from disk. At that point the destination had received no add or recheck. Recovery and replay together used one pause, one add and one recheck, with unchanged data, no removal and no routing change. The [focused run](../../../crates/monarr-clients/src/lib.rs) used counted client doubles. A separate Linux trial then passed this interruption with both daemons.

#### Confirmed pause with two daemons

The Rust owner ran schema 0050 build `162703b48b78e758fcaf9bd1d66b13d907cfe01f093e2dc3d77cf6929d35e777` and a pause-only harness with SHA-256 `36131beed74d5026ff1f562a98d1557b7960aa4b7969affa09355ef38ea2eda9`. The nonroot Linux container had only loopback networking, fresh temporary data and a generated 72 MiB trackerless v1 payload. qBittorrent 5.0.4 started active. Transmission 4.0.6 started empty.

1. Preview left both clients alone. The relay delivered a successful stop reply and the stopped source readback. It killed only the disposable Monarr process while the destination was still empty.
2. SQLite retained the original `reserved` receipt, no remote ID, no destination timestamp and no destination add or verification.
3. Restart preserved the same marker, issued one stopped add, observed checking and reached a verified stopped copy. The next restart preserved the receipt, time and destination. Across all attempts the relay counted one stop, one add and one verification. No source resume, retirement, payload transfer or routing change occurred.

#### Interruptions during and after verification

A second rehearsal extended the confirmed pause case to three process exits using the same Linux binary and generated trackerless payload. The [harness](../../../scripts/verify_torrent_handoff.py) at SHA-256 `00f14bd8a8ec6adf4f72f63bbb71a6c5df06ffd95eac23670fdeef0172c31be8` ran with `--interrupt-verification`. Only the disposable Monarr process was terminated. Both reference daemons stayed online.

| Last durable stage | Interruption | Evidence after restart |
|---|---|---|
| `reserved` | Acknowledged source pause and stopped readback, before add | Original marker, empty destination, no recheck |
| `checking_seen` | Transmission had finished its check. The relay withheld the stopped readback from Monarr. | Same marker and target timestamp. Recovery finished without a second check. |
| `verified` | The relay read the final durable receipt before terminating Monarr again. | Another replay left the same verified, stopped copy and unchanged original. |

The whole run counted one source stop, one destination add and one verification. No resume, removal or payload transfer occurred. Reproduce with `python3 -Bu /work/verify_torrent_handoff.py --interrupt-verification` using the two versions above, nonroot Linux, empty temporary `/config` and `/jobs`, an isolated `/work`, and no network beyond loopback. The fixture protects one direction, single-file layout and stopped staging. It grants no authority for automatic retirement.

#### Lost reply during rollback

A separate, fresh run used `python3 -Bu /work/verify_torrent_handoff.py --interrupt-rollback` in the same isolated schema 0050 environment. [Harness](../../../scripts/verify_torrent_handoff.py) SHA-256 was `e36647d9d8c8d05c6a12345e3d1a887f104805a17e1262f6534f6065535b7837`. After Transmission verified a stopped copy, the relay changed only the reported file priority in one response. It confirmed the original, unmodified destination independently. Monarr saved `restoring` and asked qBittorrent to resume the original. The relay withheld the successful response and killed Monarr before the reply reached it.

Reopen found the source active and the destination still verified and stopped. The journal remained in `restoring`. Monarr refused to repeat the handoff. Exactly one stop, one add, one recheck and one start occurred, with zero retirements and zero payload traffic. The client effect happened, but its acknowledgement was lost. A repeated request cannot convert this uncertainty into a confirmed rollback. Keep the journal and compare both live clients before any ownership change.

#### Two qBittorrent instances

The [paired rehearsal](../../../scripts/verify_torrent_handoff.py) uses two independent qBittorrent 5.0.4 profiles, credentials and sessions. Use the [confirmed pause environment](#confirmed-pause-with-two-daemons) with a fresh 320 MiB `/jobs`, a second qBittorrent in place of Transmission, and `python3 -Bu /work/verify_torrent_handoff.py --qbit-pair`. The fixture allows generated trackerless bytes only. It checks instance-specific cookies, the exact exported torrent, the destination marker and path, and every write before forwarding.

| Trial | Observation | Decision |
|---|---|---|
| Initial harness | A repeat login succeeded without a fresh cookie. | Fixture stopped during preview. A reused cookie must already belong to that exact client. |
| Default refresh, 72 MiB and 288 MiB, 256 KiB pieces | Both runs with binary `3f5e3630` advanced directly from stopped incomplete to stopped complete in the observed polls. | Both held with one add and one recheck. No verification inferred from completion. |
| Destination refresh 20 ms, 288 MiB, 18,432 pieces of 16 KiB | The new trial observed `checkingResumeData` before the explicit recheck, then `stoppedDL → checkingDL → stoppedUP` after it. | Passed with a verified stopped destination. Restart retained the original marker, one stop, one add and one recheck. Neither instance resumed. No payload traffic or retirement. |

The final isolated Linux trial used schema 0051, binary SHA-256 `68cd1c9697ddc78405001357cd7d6ca95593cb42584bf4c1d156ddf3e3049b6d` and script `4eb7389da098fcc290f142ef2bf3f69830e69fa257b2449d1893c340c32e2010`. [qBittorrent defaults to 1,500 ms](https://github.com/qbittorrent/qBittorrent/blob/release-5.0.4/src/base/bittorrent/sessionimpl.cpp#L449) between [session refreshes](https://github.com/qbittorrent/qBittorrent/blob/release-5.0.4/src/base/bittorrent/sessionimpl.cpp#L5068-L5084). The successful trial changed both refresh and piece size. It cannot isolate either as the cause. No existing client setting was changed. The following trials address the default interval. Live ownership transfer remains open.

**December 12, 2026 follow-up.** Two fresh isolated runs used the same schema 0051 Linux binary above with driver SHA-256 `2a82561473285bcb4765b591a95579fde7632c05044874e050b4128c862d699f`. Each ran two official 5.0.4 instances with a 1,500 ms destination refresh and a generated 288 MiB payload. The preview left both untouched. Both runs stopped the active origin, interrupted after stopped inspection with a reserved receipt and zero destination writes, then replayed. Each exited 0.

| Driver mode | Observed after the single recheck | Result after daemon restart |
|---|---|---|
| `--qbit-pair-hold` | Unthrottled destination went from `stoppedDL` to `stoppedUP` in the observed polls at 0 and 1,532 ms. | Held in `rechecking` despite the complete file. |
| `--qbit-pair-default` | The fixture gave the destination 40 CPU time slices. It observed `checkingDL` at 1,607 ms and `stoppedUP` at 4,529 ms. | Verified and stopped with the original marker. |

Each run recorded one stop, one add, one check and zero resumes, retirements or payload traffic across restart. This demonstrates the distinction between observed and missed checking. The positive control deliberately prolonged checking. Neither result qualifies a replacement endpoint, the current source build or live migration.

### Client-side cleanup

Sonarr and Radarr expose the observed client instance in `downloadClientInstance` and the driver name in `downloadClient`. External Usenet labels require a matching submission generation and fall back to `Usenet` when the driver is unknown. Use scoped transfer controls for Usenet and unbound rows. The compatibility queue keeps earlier aliases in SQLite to prevent ID reuse.

The local `catalog_transfer_removal_requires_current_owner_and_confirmed_absence` fixture passed with qBittorrent and Transmission test doubles. It checked the displayed labels, rejected a stale queue selection after a re-add, left the same-hash sibling alone and kept local records when the client still listed an acknowledged removal.

[Catalog removal and Sonarr queue controls](../../../crates/monarr-media/src/tv_automation.rs) and [Radarr queue controls](../../../crates/monarr-media/src/domain_automation.rs) serialize removals with publication. Queue IDs reference a specific binding, client, remote ID, hash and observed creation time. Refresh old queue views after upgrading. A hash-only selection cannot authorize a new generation. The media path requests torrent-only detachment, preserves downloaded payloads and requires confirmed absence from the original client before closing the attempt. A separate catalog file deletion still requires the configured roots and verified library identity. Inspect any held, private, shared, unowned or unconfirmed transfer using the scoped transfer controls.

qBittorrent can enforce share limits independently. An explicit `RemoveWithContent` action supplied during [add](../../../crates/monarr-clients/src/lib.rs), [category setup or tuning](../../../crates/monarr-clients/src/qbit_control.rs) delegates later deletion to the client. Monarr cannot recheck file identity, library links, other clients or seeding obligations at the moment of that deletion. Existing client settings are unchanged. Audit inherited and explicit actions on each instance before cutover. Qualify automatic cleanup separately with disposable files, including changes to library links after the limit was set.

## Recovery and rollback

1. Stop scheduling new activity for the hash. Preserve the database, original export and both download trees. Protect tracker credentials and never paste announce URLs or raw metainfo into diagnostics.
2. Compare the original clients' fresh inventories with the persisted `bt.handoff.v1.<hash>` receipt. Check the source identity, marker, destination reference, timestamps, mapped roots and payload proof. Re-submit the identical stopped staging request only to reconcile a matching in-flight receipt. A recorded submission cannot issue another add. A receipt in `rechecking` waits for observed active checking and never redispatches a check. A vanished target, changed owner or missing recheck transition requires inspection.
3. If a confirmed failure left the source stopped, verify the exact target is stopped or definitively rejected. A copied marker with a changed creation time or remote reference is insufficient. Check the source bytes and original activity before restoring it. A previously paused source stays paused. If either client is unreachable, preserve both copies and keep the hold.
4. For `bt.crossseed.v1.<hash>`, preserve any uncertain links and inspect missing slots independently. Do not clear journal keys to force another add. Retiring a source, binding cutover and downloading into partial hardlinks remain outside this operation.

### December 14, 2026 Mega-Batch A (`W10` Gate 1 & Gate 2 remediation — Partial / Deferred)

1. **Pre-fix Linux Gate 2 observations (`#249`, `source_sha256 = 3a580a4d...`, Linux `monarr` ELF `3e5b7b67...`):**
   - Against offline `qBittorrent v5.0.4` (`0559e046...`) and `Transmission 4.0.6` (`3088e06b...`), `default`, `--interrupt-verification`, and `--interrupt-rollback` passed `before_interruption` and `after_start_1` `GATE2_SNAPSHOT`s (`dest_adds=1`, `dest_checks=1`, `dest_resumes=0`), then failed (`exit=1`) on Start 2 with `KeyError: 'labels'` at `scripts/verify_torrent_handoff.py:677` because `transmission_sync.rs:413-428` polls `torrent-get` without `"labels"`.
   - `--qbit-pair-default` and `--qbit-pair-hold` passed `before_interruption` and `reserved` SIGKILL (`stage 0 0 1`), then failed (`exit=1`) on `recover` (`HELD existing handoff fenced`) because `QbittorrentBackend::handoff_route` hashed lazy mutable `route_caps_tag` (`None` at cold boot vs `Some(...)` after `observe`).
2. **Post-fix code & Rust-unit verification (`#255`, `--locked`; multi-container re-run DEFERRED / `partial`):**
   - `crates/monarr-clients/src/lib.rs`: added `prepare_handoff_route` (`ensure_capabilities().await.map(|_| ())` at `:2868` and `:4232`), preserved `route_caps_tag` inside `handoff_route` (`:2872`, `:4236`), and added mock `/api/v2/app/{version,webapiVersion,buildInfo}` routes (`:7984`).
   - `crates/monarr-clients/src/migrate.rs`: wired `client.prepare_handoff_route().await?` at `:374` inside `current_route` before `handoff_route(category)`, and added `handoff_qbit_pair_cold_restart_preserves_fingerprint_and_holds_version_drift` (confirming cold restart completes `verified` with `adds=1, rechecks=1, resumes=0` while `v5.0.5` capability drift holds `existing handoff fenced` with `0` adds/checks/resumes), alongside `handoff_multifile_selective_priority_rejected_and_tracker_tiers_preserved_across_two_reopens` (`#242`).
   - `scripts/verify_torrent_handoff.py:677`: guarded `'labels' not in args['fields']` while preserving unconditional `t['downloadDir'] == '/jobs'`.
   - **Observed post-edit checks (`#255`):** `rustfmt --edition 2021 --check` exit `0`, `0` `unsafe` statements in `lib.rs` & `migrate.rs`, `python3 -m py_compile scripts/verify_torrent_handoff.py` exit `0`, `cargo clippy --locked --no-deps -p monarr-clients --all-targets -- -D warnings` exit `0`, `cargo test --locked -p monarr-clients --lib` **`161 passed; 0 failed`**, `cargo test --locked -p monarr-clients --test qbit_531_contract` **`8 passed; 0 failed`**.
   - **Disposition & open gates:** **`partial` / `open`** — code is fixed and Rust-unit-verified (`161/0`, `8/0`), while the post-fix Gate 2 multi-container `verify_torrent_handoff.py` re-run (`qBit 5.0.4` + `Transmission 4.0.6` and `qBit` pairs) and the `W12` Guardian seeded-pack deletion check remain deferred per Option 3 (`#263`).

### December 15, 2026 Final External Gate 2 Qualification (`source_sha256 = 13d5b243...` — 5/5 Modes PASS)

1. **Verified Snapshot A (`#340`, `qual-linux-nas`, strict snapshot provenance):**
   - `source_sha256`: `13d5b243c09f0d1705b25c384ce9f90c3685ccd8eac5f282e67245bb6b19f9ab` (`lock_sha256`: `f1af3f7c24f7778d8ef0004c8373d22dbe0b63336d77a05ac29063cbe30404a2`).
   - Static musl ELFs (`x86_64-unknown-linux-musl`, `--locked`, `ldd: statically linked`, NAS==Mac SHA-256): `monarr` (`full`: `cad472a1619a94d989ffc627f87090ceb007a0aaeff04a7b1a3b742f1afdb412`, `92,577,624` B), `monarr_nas_mediacenter` (`nas-mediacenter`: `6fd44951573cc4715254c23177ae654e34dddf7041097d87d3e9daf5f546b234`, `85,900,312` B), `xtask` (`9f4285b296419462508ffa2d9488fa02fcde2d621f0ec2e6a76b9de7438a5528`, `4,358,880` B).
2. **`W10` Gate 2 Multi-Container Verification (`monarr-w10-handoff-env:local`, `scripts/verify_torrent_handoff.py` — `5/5` modes `rc=0`):**
   - `default`: `rc=0`
   - `--interrupt-verification`: `rc=0`
   - `--interrupt-rollback`: `rc=0`
   - `--qbit-pair-default`: `rc=0` (`checkingDL` observed at `1608ms`)
   - `--qbit-pair-hold`: `rc=0` (held at `rechecking`, `observed False`)
3. **Provenance & remaining open boundary:**
   - Gate 2 `5/5` ran against Snapshot A (`13d5b243...`, `monarr` ELF `cad472a1...`); Snapshot B (`8e6f9ade...`, `#343`/`#353`) changed only `globe.js`/`dist/globe.min.js`/`first_library.rs` and Snapshot C (`5ea33092...`, `#349`/`#356`) changed only `scripts/build_ui_wasm.sh:152`/`dist/monarr_boot.js`, with both later snapshots rebuilding musl ELFs and passing `xtask coverage` parity + `alpine:3.21` `init-config && check` without re-running `monarr-w10-handoff-env:local`.
   - Live production NAS cutover, private `P00-D` site overlay, and unattended writer retirement remain explicitly **`open` / unrun** (see [EXECUTION.md](../EXECUTION.md#final-external-qualification-ledgers--2026-12-15-three-snapshot-provenance-seal)).

## Local checks and remaining gates

Use the existing shared Cargo target. These commands describe the acceptance checks. Record outcomes against the exact tested revision in the execution record.

```sh
cargo test --locked -p monarr --bin monarr -- manual_torrent_admission control_transfer_safe_hardlink qbit_531_managed_hook
cargo test --locked -p monarr-clients -p monarr-db -p monarr-guardian -p monarr-crossseed -p monarr-media --lib -- \
  manual_torrent_receipt bound_submission lossless_migration transmission validate_btn_external_client read_only_qbittorrent \
  safe_removal_requires_confirmed_absence ownership_keeps \
  cleanuperr guardian_owner hydration_timeout prune_selected prune_preview_and_commit \
  partial_match verifies_pieces_hardlinks strict_vs_flexible concurrent_announce \
  release_announced deduplicated_size deep_grab_provenance scoped_grabs \
  provenance_graph_maps unbound_movie_completion unbound_tv_completion \
  catalog_transfer_removal unified_delete_option_b sonarr_compat_series_delete
cargo test --locked -p monarr-media --test sonarr_radarr_fidelity season_pack_import
cargo test --locked -p monarr-web --lib bt_control_routing_and_migration_endpoints
```

Record cancellation, SQLite reopen, process termination and client restart separately. Check [Transmission legacy RPC](https://github.com/transmission/transmission/blob/4.0.6/docs/rpc-spec.md) and [current RPC](https://github.com/transmission/transmission/blob/main/docs/rpc-spec.md) independently. These checks establish no live tracker compliance, throughput improvement or deployment.
