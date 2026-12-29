# Phase 18 · Transfer ownership one instance at a time

[Phase index](README.md#delivery-sequence) · [Remaining work](#remaining-work) · [Recorded checks](#recorded-checks) · [December evidence](evidence/p18-candidate-2026-12-13.md)

**Can the old writer hand over its work and take it back after interruption without duplicate jobs or missing files?**

Depends on [P17](17-release-readiness.md) for each candidate · Transition and operations maintainers

Discovery shows what exists. Retirement requires proof that every obligation of a specific instance has another verified owner. Preserve one writer per resource throughout migration. These are implementation and rehearsal instructions. Applying them to a live deployment requires separate authorization.

## Execution sequence

[Delivery plan](DELIVERY.md) · R11 qualification, with R04 and R05 for client routing. The safety property is at most one writer per resource and no missing accepted job. A short pause with zero writers is safe if the queue survives. Test the runtime path early on disposable fixtures. The full handback rehearsal follows P17-E.

**Current installation decision.** The [live Monarr handoff](evidence/acquisition-cutover-2026-12-16.md#live-handoff-complete-for-this-installation) is complete for existing TV, movie and import work. One successor runs the existing schedules. Retain the consumed movie claim, 53 seeds, four protected absences and [episode reservations for six monitored series](evidence/acquisition-cutover-2026-12-16.md#reviewed-episode-orders). Outstanding duties still block reassignment and retirement. The [seven historical assignments](evidence/acquisition-cutover-2026-12-16.md#seven-historical-assignments) are reconciled and the scheduled BTN feed has succeeded. Keep general cleanup locked. Only the scoped withdrawal policy may retire a proven obsolete copy. The remaining project-wide work below is independent of that installation decision. See the [operating plan](evidence/cutover-rehearsal-2026-12-16.md) for the limits of that decision.

## Remaining work

1. **P18-A · Align runtime changes.** Compare [transition apply and rollback](../../bin/monarr/src/transition.rs) with [runtime toggles](../../bin/monarr/src/runtime/control_core.rs). Observe effective routes, vault references, workers, scheduled jobs and poller counts. Inject failure after each step. Reopen twice with no orphan owner or background work.
2. **P18-B · Admit one scope.** Select one installation, root, category and writer from P00-D. Verify [outstanding duties](../../scripts/verify_transfer_duties.py), inbound callers, existing jobs and the P17-E decision. Expire the plan by rotating credentials or changing policy. Require a fresh decision before any switch.
3. **P18-C · Compare then fence.** On a detached copy, run [shadow comparison](../../scripts/verify_transfer_shadow.py) with writes suppressed. Verify the old writer has stopped independently. Admit exactly one successor on the copy and enable its test timers. Submit, interrupt and observe remote acceptance, files, history and notifications.
4. **P18-D · Return under failure.** Interrupt before and after each durable boundary using the [interruption](../../scripts/verify_transfer_interruption.py) and [return](../../scripts/verify_transfer_return.py) cases. Stop the successor, preserve the delta, reconcile uncertain actions, restore and verify the prior owner on the copy. Measure elapsed time and lost work against P17-A. If ownership is uncertain, leave both stopped.
5. **P18-E · Record disposition.** Hand over the tested scope, exact writer, schedules, return point, elapsed recovery, observation interval, unresolved dependencies and any intentional differences. Retain a recovery copy. Distinguish readiness to propose a change from authorization to make it.

**Exit.** One independently observed writer during each active interval and none during the fence. Require zero unapproved effects, duplicate adds, missing targets, replayed notifications or lost duties. Stop after the rehearsal report.

### Recorded checks

| Task | Recorded evidence · 12–13 Dec 2026 | Action | Exit proof |
|---|---|---|---|
| P18-A | **[Partial](evidence/execution-2026-12-12.md#interrupted-history-and-rollback-writes)** · Local rollback faults preserved side tables, settings and shared credentials. Verify actual running workers through configuration changes, rollback and restart. | Compare [application and reversal](../../bin/monarr/src/transition.rs) with [module toggling](../../bin/monarr/src/runtime/shutdown.rs). Use a disabled module, two same-kind routes and one pending job. Force failure after each registry, overlay and routing change. Reuse a single reconciliation path where they diverge. | Compare the live route list, credentials by opaque identity, running workers and configuration before change, during rollback and after restart. No mutation reaches a sibling or survives a rejected patch. |
| P18-B | **[Partial](evidence/execution-2026-12-12.md#installation-decisions-remain-local)** · Route identity checks and scoped dependency holds passed. A complete graph of the intended installation remains outstanding. | Build an exact per-instance ownership graph from P00-D. Exercise [eligibility](../../crates/monarr-transition/src/eligibility.rs) on a stale plan, empty inventory, missing dependency, cyclic route and retained external client. | Every required action has a verified owner. Each negative case produces an explicit blocker, zero shutdown suggestions and no patch outside the selected scope. |
| P18-C | **[Partial](evidence/execution-2026-12-12.md#tracker-state-across-two-restores)** · Shadow comparison made no writes. One acceptance and two publications survived the return with the tracker rule and strike record intact. Timers were disabled and still need an active-owner test. | On the P17-E restored copy, compare decisions using identical releases, clocks and pending work. Test a single category and root. Stop the previous scheduler and verify the fence independently before opening one candidate writer. | Shadow traffic creates zero external writes. The isolated switch preserves pending timers and tracker obligations. Each test acquisition has one acceptance and one publication per output. |
| P18-D | **[Partial](evidence/execution-2026-12-12.md#cold-return-with-delivery-holds)** · An earlier build reopened a second restored copy with both uncertain notifications still held. No duplicate submissions or alerts appeared. Changed bytes, more writers and installation budgets remain open. | Interrupt before and after admission, then rehearse return with a changed file, lost remote reply and outstanding notification. Pause dispatch, save the delta and reconcile accepted work against the remote owner before restoring scoped configuration. | The returning writer sees all acknowledged work and the correct files. No duplicate dispatch or unexplained loss. Compare actual interruption and data loss with the agreed budgets. A failed restore keeps both writers fenced. |
| P18-E | **[Partial](evidence/execution-2026-12-12.md#installation-decisions-remain-local)** · Local recommendations never authorize a switch. The operator, duties, validated return point and observation period still need per-instance evidence. | Record the final owner, return point, unresolved duties, retained tools, observation period and allowed actions per instance. Review cleanup last. | Produce a local decision to retain, continue shadowing or propose a separate live switch. No proof from another instance or aggregate score can authorize retirement. |

A and B are independent. If either fails, repeat only the affected scope after correcting the discrepancy. Keep original service data recoverable throughout.

## 18.1 · Replace the score as the admission decision

Keep [parity estimates](../../crates/monarr-transition/src/parity.rs) for diagnostics. Build a dependency graph in [transition planning](../../crates/monarr-transition/src/plan.rs) with nodes for each source instance, Monarr capability, path role, proxy route, client, helper, consumer and active job. Annotate every edge with owner, allowed actions, verification revision and unresolved obligations. Check the effective graph after flags and settings are filtered by [cutover](../../crates/monarr-transition/src/cutover.rs). Identify cycles such as a Monarr proxy routed back to itself.

| Decision | Evidence required |
|---|---|
| Observe | Discovery source, version and authority recorded. Incomplete reads remain unknown. |
| Shadow | Restorable snapshot, isolated target namespace, read-only inputs, independent writer fence and mapped roots. |
| Can write | Required workflows qualified, complete reconciled inventory, explicit instance scope, fresh rollback checkpoint, previous writer fenced and no unsupported active obligations. |
| Can retire | All consumers redirected and verified, no pending dependency on that process, no unowned queue or tracker duty, observation window completed, reversible handback rehearsed. |
| Must retain | External engine, active obligation, unverified operation, unsupported module, unknown count, unresolved conflict, failed backup, unavailable path or stale configuration. |

Evaluate independently for every instance. A missing denominator cannot pass. A verified empty library still needs configuration, active-queue and synthetic lifecycle proof. Record blocker details. Absence of blockers alone is insufficient without the positive evidence above. Require an exact reviewed plan revision at apply. Reject drift in binary, policy, inventory, credentials, mount identities or selected targets.

## 18.2 · Harden snapshots, patching and handback

The [service record](EXECUTION.md) includes missing backup, failed restore, scoped permissions and database rollback cases. Keep the [eligibility checks](../../crates/monarr-transition/src/eligibility.rs) and [suppression of shutdown commands](../../crates/monarr-transition/src/cutover.rs). Confirm that a stale saved plan cannot change unrelated instances.

**Resolve runtime routing first.** [Apply and rollback](../../bin/monarr/src/transition.rs) set registry flags directly. The [runtime toggle](../../bin/monarr/src/runtime/shutdown.rs) also registers or removes Usenet backends. Reuse the runtime reconciliation path in both directions. In an isolated rehearsal, observe the enabled flags, effective configuration, live route, poller count, scheduler fence and external write count before and after each transition and restart. Fail closed on disagreement. A restored database alone cannot prove which instance can still submit work. Reconcile any pending qBittorrent undo state before enabling controls. Confirm restored native queue IDs still identify the same attempts, and reject stale client requests from the interval after the backup.

For [peer handoff](06-remote-usenet.md#verified-peer-handoff), record the downloader and importer separately. Rehearse revocation after download and before import. A pending manifest must stay held without directory scanning or reassignment. On restore, verify the same generation, category, mount, content and catalog binding before resuming only the missing publications. Keep ordinary downloader routes independent.

**Downgrade with paused inputs.** [Phase 9 recovery](../RUST_CONSOLIDATION.md#file-controls-and-recovery) reopened a paused checkpoint under Phase 8 and restored the individual holds on return. Keep the group paused under the older binary. A manual resume there can ignore individual holds. Verify held inputs, authorized generation, file order and remaining bytes before permitting further work on the current owner. If the earlier version cannot enforce the restrictions, leave the job frozen. The completed-movie reopen demonstrates data readability only. A live handback still requires external fencing and a timed reconciliation of new effects.

Workstream 11 owns dependency removal. P18 owns the installation decision. Verify a reference-free workflow and a recoverable older release before removing a qualified fallback. Keep intentionally retained engines and explicitly selected adapters in the dependency graph.

1. Quiesce relevant workers. Capture a consistent [database snapshot](https://www.sqlite.org/backup.html), redacted configuration diff, separate protected vault backup, original source exports, scheduled tasks, proxy rules, mount identities and file snapshot. Record a high-water mark for external effects. Verify integrity and restore to an isolated destination before mutation. Any missing component prevents apply.
2. Persist a transition journal with plan hash, actor, intended patch, prior values, selected instance IDs, external effects and per-step result. Apply only explicit variable changes. Preserve unrelated config, active read-only flags and skipped modules. Record the effective domains after successful readback. A failure must be visible even when compensation also fails.
3. Reconcile the backup, restored records, running subsystems, permissions and remote queues after handback. A partial restore stays blocked with a resumable checklist. Never infer a client reversal from a local database rollback. Preserve newly accepted jobs and imported files until merged into the returning owner's inventory.

## 18.3 · Rehearse with a production-shaped copy

- **Snapshot and compare.** Reconcile exact source and target identities, variants, monitored flags, profiles, path mappings, permissions, exclusions, lists, blocklists, request and watch states, pending timers and jobs, per-file coverage and history. Export every difference as explained, corrected or unresolved. Counts only support this diff.
- **Shadow decisions.** Replay identical sanitized releases and clocks. Compare winner, rejection reasons, delays, paths, queue actions and notifications. Disable outbound writes, duplicate grabs, cleanup and live announcements. Include a restart and at least one full cycle of every applicable action. Use controlled time for long grace periods.
- **Transfer a narrow scope.** Start with an isolated root and a dedicated category. Drain or explicitly adopt in-flight jobs using P02 identities. Fence the old scheduler and verify the fence from outside it. Enable only the selected writer. Check a new acquisition, delayed retry, blocked path recovery, request, playback and downstream update. A failed canary stops expansion.
- **Expand in dependency order.** Qualify transports and providers first while keeping required engines available. Transfer one TV or movie instance, then request routing, post-processing and other independently qualified catalogs. Transfer cleanup last and keep it in preview through handback testing. Use the actual graph to order exceptions. Never issue global stop commands.

## 18.4 · Exercise rollback and close the record

Trigger rollback on an unauthorized change, data or permission mismatch, duplicate submission, unexplained drift, unknown owner, failed restore or breached target budget. Freeze new claims, save the post-switch delta, inspect remote jobs and protect both file sets. Reconcile accepted effects. Restore only the affected routing and settings. Verify the returning owner can see the reconciled state before granting its write access. Observe a full successful cycle. Record recovery time, unresolved conflicts and all compensations.

Extend `runtime_transition_lifecycle_discover_shadow_parity_cutover_and_rollback` and `transition_cutover_preflight_progressive_domains_and_true_db_rollback` with the P01 empty and mixed fixtures, two same-kind instances, missing module, absent backup, invalid vault key, stale plan, interrupted patch and restoration error. Assert zero unrelated flag changes, no false completion and one active writer after recovery.

Publish the decision **locally** as a per-instance record of verified workflows, retained dependencies, rollback reference and outstanding gaps. Keep source configuration recoverable until independently authorized retirement. An installation can finish its scoped migration while the global ledger still shows open parity work. Claim full replacement only after the complete target ledger passes.
