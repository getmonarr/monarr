# Service delivery and acceptance

[Documentation](../README.md) · [Roadmap](../ROADMAP.md#replacement-order) · [Service phases](README.md) · [Open checks](#open-checks) · [Verification record](EXECUTION.md)

Use this plan to decide when a result is strong enough to carry forward. Start with the [dependency table](delivery.csv), identify who owns the effect and choose a failure case from the table below. The [13 December audit](evidence/status-2026-12-13.md) supplies the original baseline. Check the later [phase records](README.md#delivery-sequence) before treating an older failure as unresolved.

For example, a lost download reply touches three owners. P02 preserves the original request. P04 or P05 checks whether the client accepted it. P07 verifies that the right file reached the library. Keep the same request and build identifiers across all three observations.

## How the plans fit together

Use the existing P00–P18 task IDs for service behavior and R01–R11 for the shared engines. The numbers on historical Rust verification runs are dates in the development sequence. They do not grant acceptance to a service. The [original requirements](CONSOLIDATION_AUDIT.md#original-plans) still apply except where an outgoing application has been retired. Verify the same outcome through Monarr in that case.

| Index field | How to use it |
|---|---|
| `task`, `output`, `plan` | Find the corresponding row under `Execution sequence` in the linked phase. The output is the decision or artifact to produce. |
| `lead`, `rust` | The lead owns the change and evidence. The R rows supply shared contracts. Route an engine defect to one owner and reference the fix in every affected service trial. |
| `milestone` | Groups related outcomes. A qualification task such as defining budgets may begin early. |
| `requires` | Space-separated IDs whose evidence is needed to accept this task. Independent read-only investigation, fixture preparation and safe reproduction may start sooner. |
| `if_in_scope` | Add every dependency used by the selected service, route, feature and consumer. Use the route table below for native and optional routes. Independent original apps are historical or optional for native acceptance. |
| `primary_workflows` | Space-separated keys for tracing coverage. Each primary assignment points to a starting task. Full coverage also requires all applicable child cases, variants, negative controls and release gates. |

A task is reviewable for one tuple of candidate, workflow, instance, version, consumer and relevant inputs. Repeat it for materially different tuples. Preserve evidence from older builds with their original identities. The index is a proposed work order and grants no authority to publish, deploy, spend live provider quota, switch services or delete data.

## Derive the order from failure cost

| Fact that must remain true | Smallest useful experiment | Owner if it fails |
|---|---|---|
| A request has one authorized intent. | Race two users for the last quota slot. Restart after provisioning and replay approval. | P08 records the decision. P02 reconciles the effect. |
| A remote write can succeed before its reply is lost. | Drop the reply after acceptance. Compare client history, marker and generation before allowing another send. | P02 owns the receipt. P04–06 own the remote observations. |
| A file can change without changing its name. | Replace it between observation and action, including a same-size rewrite. Keep an unrelated sidecar and a seed link as controls. | P01 verifies ownership. P06, P09, P14 and P15 check it at use. |
| One file can satisfy several targets. | Upgrade E01 from a shared E01–E02 file, then reopen and play E02. | P07 and P10 retain explicit coverage for each occurrence. |
| A successful effect can precede the catalog commit. | Kill the worker after installing bytes and before recording the mapping. Redeliver the event under a competing lease. | P02 and media reconcile the verified original output. |
| Two schedulers can claim one job during migration. | Interrupt routing changes, inspect both client lists and hand work back with a remote action still unresolved. | P17 validates the restore. P18 fences each writer and reconciles accepted work. |

These facts drive the implementation boundaries. Keep one [control plane](../../crates/monarr-kernel/src/control.rs), [database actor](../../crates/monarr-db/src/actor.rs), [admission controller](../../crates/monarr-kernel/src/admission.rs) and [publication path](../../crates/monarr-media/src/lib.rs). Protocol adapters report observations. Policy selects an action. Domain services own its intent and outcome. Workers receive bounded scratch inputs. No compatibility endpoint gets an independent scheduler or a second copy of catalog state.

## First implementation batch

The [earlier safety and timing trials](evidence/delivery-2026-12-12.md#linux-replay-on-one-build) and [retirement trials](evidence/execution-2026-12-12.md#no-outbound-usenet-routing) are reusable controls. The original P07 batch split the work across queue and worker checks, catalog recovery, and migration and command tests. Compare the integrated result on one frozen executable. For later changes, select the affected phases from the [roadmap](../ROADMAP.md#first-work-to-schedule).

## Open checks

**Choose the next unchecked outcome in the active phase.** Review the evidence before changing code. Confirm an actual omission or failed behavior, repair its owner, verify at the consuming interface and record the result. If a check cannot run, name the missing input and keep that result open. A local refusal earns only its negative case.

| Decision | Evidence needed before advancing |
|---|---|
| Can P07 accept a repair failure? | Repeat the [later recovery trial](evidence/p07-candidate-2026-12-13.md) and compare it with the [original failure](evidence/status-2026-12-13.md#failures-to-reproduce-first). Prove an eligible alternative is acquired and imported once. A recoverable operational problem stays on hold. |
| Can P07 accept a populated library? | Preserve item and file identity, edition, profile, monitoring and override state through two detached imports, two boots, a restore and a changed source. Verify command status against actual files and artifacts. |
| Did removal succeed? | Verify fresh and upgraded profiles with the retired apps absent. Observe zero outgoing requests at startup, reload, search, dispatch, recovery and shutdown. Keep prior records inert. Test the supported inbound contract separately. |
| Is each subsequent replacement usable? | Use the phase's remaining work and the [application map](README.md#coverage-map). Exercise a fresh start, migration, operation, disruption, recovery and rollback with the predecessor absent. Prove the positive action as well as refusal. |
| Can an app be called compatible? | Resolve every required method, behavior, version and client in its [operation groups](evidence/status-2026-12-13.md#operation-groups) and [other caller roles](evidence/consumer-scope.md). Count unsupported and untested behavior explicitly. |
| Can an installation switch? | P00-D defines its complete scope. P17 verifies the package, performance and restore. P18 rehearses return. Neither the test nor a plan authorizes production changes. |

**Shared changes.** Assign one owner per schema migration, actor guard, runtime patch path and shared type. Reuse existing claim and receipt tables. If an invariant truly requires a new migration, reserve the next free number at implementation time and exercise a populated upgrade. Preserve ambiguous rows on hold. Keep network requests and long file reads outside transactions. Recheck authority at commit.

## Deliver the first library

Use the [common fixture](../ROADMAP.md#first-library-acceptance) on a frozen candidate with separate roots and databases per route. Record TV and movies separately. Never combine the old five-route measurements into a new pass. Retain a working, protected seed and an unrelated paused sibling throughout.

| Trial | Applicable tasks | What distinguishes a pass |
|---|---|---|
| qBittorrent | P07-C, P04-B, P02-D | Authenticate to the selected instance. Inspect exact slots, mirrored hashes, interrupted submission, hardlinks and verified reads. P04-C separately proves stopped handoff. |
| Native NNTP | P07-C, P05-D/E, P06-D | Prove direct article retrieval, restart, verified manifest and one bounded alternative after proven exhaustion. Hold a corrupt archive without publishing. |
| Optional Transmission | P07-D, P04-A/B/C | Preserve the [existing replay](evidence/execution-2026-12-12.md#alternate-route-without-the-managers). Recheck session rotation, reused numeric IDs and stale events when affected. |
| Retired routes | P06-A–D, P07-A/E | Run the [recorder](../../scripts/verify_retired_clients.py) alongside the equivalent scenarios. No call to a predecessor, credential reuse, unowned file or adopted job. |
| Later integrations | P08-D/E/F, P09-A/B | Attach exact request fulfillment, client replay and archived torrent processing to the qualified publication path. Their evidence is owned by P08 and P09. |


| Interruption | Observe before restart | Expected after reconciliation |
|---|---|---|
| Accepted remotely, response missing | One acceptance, one durable intent, no invented local success | Recover the observed attempt or hold an uncertain one. No second send. |
| E01 installed, E02 blocked | Identify the original source, installed bytes, pending receipt and uncovered E02 | Reuse E01 by verified identity. Restore E02 access and publish only missing work. |
| Mapping committed, notification unacknowledged | Identify each mapping, history row and per-recipient receipt | Acknowledged work stays complete. An uncertain delivery remains visible pending reconciliation. |
| E01 replaced, delayed lower-quality film arrives | Record both film variants, shared source and seed identity | Full reads and byte ranges match the intended edition. E02 still plays. The lower-quality arrival cannot displace an eligible copy. |
| Old generation completes after re-add | Capture the active generation and a stale event | No old callback changes the new job, paused sibling or unrelated request. |
| Repair claim committed, search not yet started | Capture the exact failed generation, blocklist and budget, then terminate the worker | Either one revalidated search resumes or a visible, recoverable hold explains the reason. An eligible, unchanged target must ultimately recover once without a second charge. |

**Avoid a dependency cycle.** P07 closes the plain library and native recovery path first. P09-B then repeats the pack as an archive and P08-D joins the requester. A failure that invalidates the original owner or file proof reopens P07. A missing archive or requester feature stays with its own phase.

## Expand from a proven route

| Phase handoff | Input to reuse | New proof required |
|---|---|---|
| P07 → P03 → P09 | A direct source, current release revision and verified file | Remove remaining live app sync and qualify direct providers, then prove sidecar and archive changes against those files. |
| P04 → P05 → P08 | Working transfer subsets and exact target coverage | Extend client and provider behavior. Join requests, quota, progress and incoming protocols to durable receipts. |
| P10 → P11 → P12 | P08 permission and P09 processing, then P10-A/B occurrence coverage | Supply independent identities and loss cases for music, book editions, narration, issues and translations. |
| P14 → P15 → P13 | Recovery receipts, authorized active media and P15-D tuner ownership | Check feed playback and DVR before sports arbitration. Keep P13-A mandatory for mixed data and P13-B conditional on isolated access proof. |
| P16 → P00-D → P17 → P18 | Actual readers, grants, history, retained tools and ownership | Prove reversible maintenance, then qualify only observed installations and rehearse a timed return on copies. |

**All 24 workflows marked uncovered in the inventory remain in scope.** Route them to the owners below. A successful local test may supply part of the proof. Confirm the full behavior before revising the inventory designation.

| Owner | Uncovered workflow keys | Distinguish partial support from completion |
|---|---|---|
| P04-F | `deluge.transfer`, `rtorrent.transfer`, `aria2.transfer` | Inspection versus authorized submission, selected files, reconciliation and safe controls |
| P08-C/E | `ombi.request` | Imported rows versus an actual requester, moderator and fulfillment round trip |
| P09-B/D | `unpackerr.extract`, `unmanic.convert`, `fileflows.recipe` | Component output versus unattended execution, versioned recipes and rollback |
| P10-D/E | `lidarr.album`, `soularr.match` | Exact release, track ordering and upgrade through the selected source and client |
| P11-A/C | `readarr.migrate`, `chaptarr.acquire`, `listenarr.narration`, `shelfmark.search` | Detached migration, edition-aware discovery, multipart acquisition and verified delivery |
| P12-A/C | `kapowarr.coverage`, `suwayomi.archive`, `mylar3.issue`, `kaizoku.chapter` | Separate issue and translation identities, replacement and reading order |
| P13-A–E | `whisparr.isolate`, `sportarr.calendar` | Denial and opt-in isolation versus event and recorder ownership |
| P15-E | `tunarr.playout` | Matching scheduled guide and decoded playout after restart and source loss |
| P16-A/B/E | `janitorr.retention`, `tracearr.history`, `pulsarr.watchlist`, `suggestarr.recommend` | Independent ownership and readback for history, watchlists, suggestions and reversible retention |

## Close the Rust workstreams

A passing service case covers only the engine behavior it observes. For each proposed dependency change, identify the remaining operational or performance obligation in the [Rust crosswalk](CONSOLIDATION_AUDIT.md#rust-workstream-crosswalk). These comparisons apply before claiming replacement of the relevant component.

| Workstream | Recorded local evidence | Work still required | Retain until proven |
|---|---|---|---|
| [R01 admission](evidence/delivery-2026-12-12.md#component-evidence-and-remaining-gaps) | Permit recovery after panic and timeout, plus live TV admission under pressure. | P05-C, P09-E, P17-D. Cancel a repair during playback, encoding and a tracker deadline. Measure resource pressure and permit release. | Conservative limits and isolated worker |
| [R02 inspection](evidence/delivery-2026-12-12.md#component-evidence-and-remaining-gaps) | Selected audio fields matched pinned versions. Real FFmpeg outputs decoded and preserved seeds. | P07-B, P09-D, P10-D. Compare fields, errors, chapters and decoded media. Invalidate cache on identity, version or profile change. | [Native inspection](../NATIVE_MEDIA.md) with unknown fields left unresolved. Optional FFmpeg for unsupported processing |
| [R03 archive and PAR2](evidence/delivery-2026-12-12.md#queue-ownership-and-recovery) | Interrupted repair and extraction recovered two outputs and rejected damaged inputs. | P05-D, P09-B, P12-B. Compare exact output sets, damaged input refusal and interruption recovery under fixed scratch limits. | [Confined Rust workers](../USENET_AND_RUNTIME_PLAN.md) with unsupported jobs held for review |
| [R04 Usenet](evidence/delivery-2026-12-12.md#integrated-replay-after-the-tv-and-movie-changes) | P06 passed four local retirement checks. Native recovery and incoming compatibility have different owners. | P05-E/F, P06-A–D and P08-F. Keep outgoing routes disabled. Close P07 repair, native queue recovery, old-row isolation and versioned incoming behavior. | Built-in NNTP and inbound compatibility endpoints |
| [R05 BitTorrent](evidence/execution-2026-12-12.md#concurrent-downloads-and-playback) | Both downloader pairs kept the protected episode readable through replacement. [The policy race](evidence/execution-2026-12-12.md#protected-seeds-and-active-viewers) preserved the seed. | Preserve the P07-D Transmission result. Recheck stale owners and interrupted operation under the selected installation’s load. | qBittorrent for the private tracker routes, permanent [Transmission](../TRANSMISSION_INTEGRATION.md) support and MonarrBT for Mycelium |
| [R06 subtitles](evidence/delivery-2026-12-12.md#what-the-local-checks-established) | A current claim installed a subtitle. An obsolete worker could not overwrite it. | P09-C. Verify zero outgoing Bazarr dependence, then prove native cue text, timing, language, silence and nonlinear edits. | [Native subtitle timing](../NATIVE_SUBTITLE_SYNC.md) and original sidecars on uncertainty |
| [R07 feeds](evidence/delivery-2026-12-12.md#component-evidence-and-remaining-gaps) | Preset resolution and a nine-channel import preserved known archive IDs. | P14-E. Match selection, permitted extraction, post-processing and archive replay with fallback counts. | [Rust downloader](../NATIVE_MEDIA.md) with explicit failures on unsupported sources. yt-dlp is an offline reference only |
| [R08 assistant](evidence/delivery-2026-12-12.md#component-evidence-and-remaining-gaps) | The test router refused unauthenticated incident and repair calls. | P16-D. Compare diagnosis against recorded stubs. Verify provider failures, approval drift and terminal auth errors without repair. | [Built-in diagnosis](../NATIVE_ASSISTANT.md) or guarded providers. Automated Antigravity calls use `agy-guard` only. |
| [R09 browser](evidence/execution-2026-12-12.md#browser-hls-and-independent-libraries) | Both real WebKit HLS playback flows passed. [Globe testing](evidence/execution-2026-12-12.md#selection-and-recovery-under-load) covered keyboard, touch, context loss, recovery and pending frames. | Measure long-running memory and playback under repair pressure on intended devices. | Browser bindings and existing playback routes |
| [R10 tooling](evidence/execution-2026-12-12.md#startup-assets-on-13-december) | Both inventory tools agreed. The startup bundle passed with 2,075 bytes of headroom. | P00-A/C, P17-B. Compare evaluator decisions, package bytes, Wasm validity and exit behavior. | Independent reference checks and compiler toolchain |
| [R11 qualification](evidence/backup-replay-2026-12-12.md) | [Restored media and configuration](evidence/execution-2026-12-12.md#independent-media-copies) survived two isolated starts. [Two-boot restoration](evidence/execution-2026-12-12.md#compatibility-backups) closed stale commands. Compatibility copies still need separate configuration. | P17-E, P18-C/D/E. Remove predecessors on isolated disposable rehearsals, measure effects and prove return while production remains untouched. | Recoverable offline state and artifacts |


## Verify and hand back

P17-E reviews the selected scope and every applicable dependency. P18 exercises the writer change on an isolated restored copy. Keep live accounts, activation, deployment, publication and deletion out of the rehearsal.

Before the rehearsal, record the recovery time objective, allowable data loss, observation period, budgets and the independently observable writer fence. Run P18-C with one root and category. Interrupt with a pending job, capture the delta and restore the prior owner in P18-D. A failed restore keeps both writers stopped on the disposable copy. P18-E reports which scope can be proposed for a live decision. Keep cleanup in preview. Production, publishing, hosted CI and retirement remain separate decisions.

### Evidence for each task

1. Record the ID, scope, candidate and prerequisite results. Pin the fixture digest, reference identity, environment and command. Match the positive and negative cases from the linked phase.
2. Reproduce a suspected gap on a disposable copy. When existing behavior passes, attach the evidence and skip implementation. Otherwise change only the owning component, replay the failure and test the affected integration.
3. Compare expected and observed remote calls, file identities and bytes, state transitions, consumer output and restart counts. Record failures and interrupted runs as such. An expected refusal proves only that protection.
4. Keep private observations in the [existing overlay format](evidence/README.md#local-observations). Store redacted results with the [execution record](EXECUTION.md) and link verified fixture functions in [fixtures.csv](evidence/fixtures.csv). Leave previous checkpoints immutable.
5. Reopen dependent decisions when a relevant input changes. Report verified paths, outstanding trials, observed test durations and actual restore time. Estimate remaining execution from completed comparable trials, keeping unknown installation work separate.

### First local checks for a future implementation pass

These are future commands. Use disposable loopback providers, a shared target cache, a confined helper and a local `par2` generator. Run the focused tests explicitly because the real-tool cases are ignored by default. Confirm both names ran. A filtered or skipped case supplies no evidence.

```sh
export CARGO_TARGET_DIR="$PWD/target"
cargo build --offline --locked -p monarr --bin monarr
export MONARR_TEST_WORKER_BIN="$CARGO_TARGET_DIR/debug/monarr"
cargo test --offline --locked --no-fail-fast -p monarr -p monarr-usenet -p monarr-db -p monarr-media \
  --lib --bin monarr -- --include-ignored --test-threads=3 \
  native_par2_insufficient_recovery_persists_queue_error \
  native_repair_exhaustion_reopens_and_imports_one_alternative \
  repair_exhausted_ exhausted_video_ repair_replacement_
cargo test --offline --locked -p monarr-media --test sonarr_radarr_fidelity
```

Follow with the [P07 route checks](07-tv-and-movies.md#remaining-work) on the frozen application profile. Keep the external fixture generator and the native verifier separately identified. A local result does not imply a Linux package or target-device result.
