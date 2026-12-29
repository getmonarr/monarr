# Closing Monarr’s architecture gaps

[Documentation](README.md) · [Architecture](arr-ecosystem-architecture.md) · [Execution log](arr-rebuild/EXECUTION.md) · [Release review](MONARR_RELIABILITY_PLAN.md#release-and-rollout)

**Scope of this plan.** The 14 December 2026 review grouped changes into 20 work packages (W01–W20). The [service phases](arr-rebuild/README.md) describe the outcomes users need. The [Rust workstreams](arr-rebuild/DELIVERY.md#close-the-rust-workstreams) identify the shared code that supplies them. The execution log records which checks ran on each build.

The registry mismatch and bundle measurements below belong to the original review. The [registry test](../crates/monarr-core/src/config.rs) now checks 27 IDs, including Swarm. Check the build's [actual module profile](MONARR_RELIABILITY_PLAN.md#release-and-rollout) before interpreting a count.

Start with three failures that can cause lasting harm. A removal can lose its protection, two producers can submit the same release, and two schedulers can believe they own the same library. Fix those boundaries first. Then prove one TV and movie acquisition through restart and playback before extending the same contracts to other catalogs.

[Order and dependencies](#order-and-dependencies) · [Protect existing state](#protect-existing-state) · [Unify decisions and recovery](#unify-decisions-and-recovery) · [Prove the first library](#prove-the-first-library) · [Complete service workflows](#complete-service-workflows) · [Qualify a release and rehearse return](#qualify-a-release-and-rehearse-return) · [Verification and closure](#verification-and-closure)

## Scope and starting evidence

The baseline is the [original six-archetype design](https://github.com/getmonarr/monarr/blob/2d031be08a6e975b412f1fcacefd9e0a07e78c1d/docs/arr-ecosystem-architecture.md) evaluated against the working tree based on `4ef2e47`, source SHA-256 `d61fdfe40bafaebf3d0e9625a87bcb2d33932045eccfd2b1e86998855834320e`, schema through `0067`. The source includes untracked crates, migrations, scripts and UI assets. A checkout of the base commit alone cannot reproduce it.

| Observation at review | What still needs proof |
|---|---|
| Local Cargo checks passed with warnings for default, minimal, `nas-mediacenter` and `arr-ecosystem`. A core registry test expected 24 IDs and observed 26. | Fix the stale contract and verify behavior with features absent, disabled and active. Check the packaged Linux builds separately. |
| Startup assets measured 1,045,550 of 1,048,576 compressed bytes. The lazy globe used 27,642 of 65,536. | The startup margin is 3,026 bytes. Measure the served bundle after each relevant UI change and keep optional functionality lazy. |
| [95 workflows](arr-rebuild/evidence/workflows.csv) have 808 fixture links. 24 still carry the disposition `uncovered`. | Each of those 24 keys appears below with a positive outcome and a failure case. Linked tests alone cannot change disposition. |
| [876 of 1,015 HTTP operations](arr-rebuild/evidence/consumer-scope.md) match static paths and methods. The unmatched set contains 35 intentional denials and 104 unresolved Seerr operations. | Verify actual callers, permissions, payloads, effects and recovery. A matched route can still reject the required command. |
| The [December 13 records](arr-rebuild/README.md#delivery-sequence) include earlier binaries, focused test executables and a Linux daemon identified by `800abfa8…`. | Reuse unchanged scoped results. Keep earlier repair and backup successes as regression controls. Qualify the actual release artifact against the affected cases. |

### Principles that determine the design

1. **A write needs a current owner.** Check the principal, resource, instance, generation and policy at the last reversible point. A stale claim, ambiguous identity or unavailable inventory puts the action on hold.
2. **A remote reply can disappear after success.** Commit the intent first. Reconcile with the remote owner before another send. A timeout alone never authorizes a replacement, retry or deletion.
3. **Available means the intended bytes are readable.** A completed transfer, a pathname, an event or a plan cannot establish availability. Bind verified content to the exact target and revision. Preserve the last good copy until the replacement is verified.
4. **One decision must survive every interface.** UI, REST, compatibility routes, MCP, CLI and scheduled tasks use the same policy and receipts. An event wakes a worker. Durable state determines its next action.
5. **Replacement is specific to a workflow and installation.** Prove the requested outcome, refusal, disruption, restart and reversal on matching inputs. Leave unsupported routes with their existing owner. A local rehearsal grants no production authority.

Keep the existing Rust control plane, SQLite actor, transfer adapters, importer, processing queue and event bus. Keep high-frequency samples in `telemetry.db` and authoritative decisions in `monarr.db`. Retain official qBittorrent and Transmission, the standalone status of MonarrBT, native-only outbound Usenet, and optional inbound compatibility. Keep invitations within Requests, illustrated media together, and playback history shared with Plex. Preserve the embedded dashboard without a Node.js runtime. Track functional coverage separately from the original count of 32 capabilities.

## Order and dependencies

The work packages below group fixes by failure mode. The [92-task dependency register](arr-rebuild/delivery.csv) remains authoritative for service acceptance. Apply its `requires` and the relevant `if_in_scope` edges per route. A package dependency means the named contract must be available to integrate that work. Independent reproductions, fixtures and read-only inventories can start sooner. No unrelated catalog blocks a narrowly scoped TV trial.

| Package | Risk or purpose | Depends on for integration | Lead and existing work |
|---|---|---|---|
| [W01](#w01-pin-what-is-being-compared) | Reproducible scope and evidence | Start here | Verification, P00-A–C, P17-A |
| [W02](#w02-make-deletion-and-retention-use-one-decision) | Critical · file loss and tracker obligations | W01 | Storage and runtime, P01-A–D, P04-D |
| [W03](#w03-show-the-actual-verdict-and-runtime-capabilities) | Critical · misleading operator decisions | W01, W02 verdict | Web, UI and MCP, P01-D, P10-B, P17-B |
| [W04](#w04-build-the-writer-fence-before-using-it) | Critical · competing writers | W02 authority | Transition, P18-A, P18-B after P00-D |
| [W05](#w05-bound-aggregate-work-and-preserve-interactive-capacity) | High · exhaustion and starvation | W01 | Kernel, P05-C, P09-E, P17-D |
| [W06](#w06-give-each-acquisition-one-durable-owner) | Critical · duplicate or forbidden submission | W01, W02 authority | DB, clients and Racer, P02-A–C, P04-A, P04-B, P04-E |
| [W07](#w07-charge-real-provider-requests-and-preserve-search-intent) | High · quota and provider correctness | W06 dispatch identity, W05 limits | Indexers, P03-A–C |
| [W08](#w08-apply-exactly-the-policy-that-was-reviewed) | High · incorrect or partial policy activation | W07 provider contract | Scoring and Arr, P03-D |
| [W09](#w09-commit-publication-and-downstream-work-together) | High · lost effects and false completion | W02, W06 | Media, DB and processing, P02-D, P09-A, P14-A–C |
| [W10](#w10-qualify-torrent-control-one-client-at-a-time) | High · torrent identity and seeding | W06, W07, W08, W09 for imports | Clients and Guardian, P04-A–F |
| [W11](#w11-qualify-native-usenet-without-restoring-retired-routing) | High · Usenet integrity and isolation | W05, W06, W09, W08 for acquisition | Usenet and archive, P05-A–F, P06-A–D |
| [W12](#w12-demonstrate-the-entire-tv-and-movie-workflow) | High · first complete library | W03, W07–09, selected W10 or W11 route | Media, P07-A–E |
| [W13](#w13-verify-the-requesting-user-and-the-actual-consumer) | High · incorrect principal or fulfillment | W02, W09, W12 for video fulfillment | Requests and web, P08-A–F, P16-C |
| [W14](#w14-finish-the-worker-pipeline) | High · media damage or abandoned jobs | W05, W09, W12 for video inputs | Postprocess, P09-A–E |
| [W15](#w15-share-catalog-behavior-before-widening-automation) | Catalog breadth and isolation | W08, W13 fulfillment, W14 claim contract | Media and Arr, P10-A–E, P11-A–D, P12-A–D, P13-A–E |
| [W16](#w16-complete-feed-delivery-and-reversible-retention) | Feed delivery and retention | W02, W09, W14 where used | Feeds, P14-A–E |
| [W17](#w17-connect-playback-recording-and-virtual-channels) | Playback, recording and playout | W05, W13 principal, W14 claim contract | Mediaserver, Live TV and UI, P15-A–F |
| [W18](#w18-close-operations-and-make-cleanup-the-last-write) | History, remote effects and cleanup | W09, W13, W17 and relevant source owners | Operations, P16-A–E |
| [W19](#w19-prove-the-selected-installation-can-recover) | Release qualification | W01 scope, applicable W02–18 results | Verification and operations, P00-D, P17-A–E |
| [W20](#w20-switch-one-writer-and-prove-handback-on-copies) | Critical · handover and return | W04, W19 | Transition and operations, P18-C–E |

### Parallel work and handoffs

- After W01, start the W02 storage decision, W03 response fixture, W05 pressure measurements and W06 competing-submission reproduction. Start W04 with a disposable former writer once the resource identity is agreed. W07/W08 can progress alongside W09.
- Use the verified submission and completion subset of W10 for the first W12 trial with qBittorrent. Test native NNTP and Transmission independently. Finish W10 cleanup against W12’s seeded files. Add archived input and request fulfillment once W14 and W13 are ready.
- W15 restricted viewing and sports recording consume W17 playback and tuner proofs. W18 destructive eligibility comes last. These late checks never become prerequisites for creating their own test inputs.
- Collect the W19 installation inventory and P00-D decision as soon as observations are available. They feed W04 eligibility, while the W19 release decision waits for the selected service checks. A route that has no installation data can still complete its disposable trials.

## Protect existing state

### W01 Pin what is being compared

- Capture the candidate with [the evaluator](../scripts/arr_coverage.py), including untracked inputs, lockfiles, compiler, features, schema, helper versions, UI digest and executable hashes. Verify a clean reconstruction from a local source manifest. List omissions explicitly. Preserve unrelated edits and private data.
- For each selected route, record the caller and version, active modules, policy, provider, client instance, root, category, mount identity, current writer, scheduled jobs, secret **slot names** and accepted differences. Use the [private overlay](arr-rebuild/evidence/README.md#local-observations) for installation-specific observations.
- Reproduce the failed registry test and the smallest disputed behavior before editing. Separate code defects, intentional exclusions and missing evidence. Reuse a passing comparison when the inputs and relevant paths match.

**Exit.** Another local checkout can identify the same source and explain every dependency of the selected route. Unresolved site facts remain open for P00-D. They do not delay isolated corrections.

### W02 Make deletion and retention use one decision

**Start in** [manual controls](../bin/monarr/src/runtime/control_transfers.rs), [safe removal](../crates/monarr-clients/src/safe_remove.rs), [Guardian](../crates/monarr-guardian/src/share_limits.rs), [retention](../crates/monarr-arr/src/ops/maintainerr.rs) and [publication](../crates/monarr-storage/src/publication.rs).

1. Define one typed decision in core with separate permissions for detach, unlink, stage, replace and in-place conversion. Distinguish known safe, protected and unknown. Collect facts in the owning services. Include instance, hash, attempt generation, current file identity and revision, siblings, mount, active readers, writer lease, tracker rule and evidence time.
2. Separate private metainfo from outstanding seeding duty. Treat old ambiguous protection flags conservatively. Refresh from the authoritative client and tracker rules. A disabled Guardian, failed stat, missing file list, offline sibling, or stale observation cannot establish a satisfied duty. Share the decision across Media, Guardian and Arr.
3. Default single and batch destructive actions to preview. Require an explicit apply bound to the reviewed targets and policy. Preserve compatible request shapes, report preview versus execution accurately and reject stale reviews. Route force requests through the same protection checks. Make all targets pass preflight before the first detach.
4. Recheck authority before each remote call, confirm absence on the selected instance, then recheck local identity immediately before any file action. Record each result. On partial remote failure, stop local deletion, reconcile completed detaches and surface an actionable hold. Prefer reversible same-mount staging with a durable restore receipt. Keep irreversible purge disabled.

**Exit.** Exercise REST, MCP, scheduled Guardian and retention on the same fixtures. Include a bad second target, a mirrored hash, a new link after preview, a revoked claim, a new viewer, a mount disappearing, Guardian offline and a verified completed duty. Preview changes no files or client state. Denials leave protected content intact. Interrupt each staging step and restore exactly once with matching bytes, links and ownership.

### W03 Show the actual verdict and runtime capabilities

- Make [the drawer](../crates/monarr-ui/src/components/modals.rs) consume [the serialized provenance contract](../crates/monarr-core/src/arr.rs). Read `overall_safety`, `transfers[].binding`, `live_transfer`, per-file safety and reasons. Display unavailable or stale evidence as unknown. Disable unsafe actions and keep server-side checks authoritative.
- Use [backend metadata](../crates/monarr-arr/src/lib.rs) to render the six searchable groups, including music, books and illustrated media. Derive names, aliases, availability and counts from the live registry. Test set equality, serialization, alias round trips and missing entries. Remove stale 24-module assertions and descriptions in core, MCP and the README.
- Reconcile the [architecture page](arr-ecosystem-architecture.md), feature table and help text with runtime behavior. Distinguish compiled, enabled, healthy, operationally qualified and restart-required. Exercise toggle, patch, restart and rollback through the same module lifecycle. Keep web shutdown and static route or credential changes explicit where restart is required.
- Separate optional client dependencies from catalog-only capabilities in [the feature graph](../bin/monarr/Cargo.toml). Where a workflow necessarily needs another module, expose that dependency in the registry. Verify that disabling it stops pending dispatch, preserves ownership and leaves unrelated modules running. Disable unavailable controls consistently in REST, UI and MCP.

**Exit.** Serve the real handler response to the compiled UI for a protected seed, an ambiguous mirror, an unavailable inventory and a safe file. Assert labels, release names, live state, links and permitted actions. Check keyboard and touch navigation, search, filtering, theme contrast, sensitive-field masking and CSP. Enforce both bundle budgets. A failed contract check leaves destructive actions unavailable.

### W04 Build the writer fence before using it

Extend [transition eligibility](../crates/monarr-transition/src/eligibility.rs), [patch planning](../crates/monarr-transition/src/cutover.rs) and [runtime apply and reversal](../bin/monarr/src/transition.rs). Identify the protected resource by instance, canonical root, category and effect. Include overlapping paths, external schedulers, hooks and clients. A module toggle or readiness score alone cannot prove exclusivity.

Persist the plan digest, expected prior values, intended owner, generation, actor, observed fence, external high-water mark and step outcomes. Require independent evidence that the former scheduler cannot write before granting the successor authority. Revalidate after restart and before writes. Invalidate stale evidence on config, mount, owner or schedule changes. Preserve unrelated settings. Read back active modules, effective routes and persisted patches after applying or reversing.

**Exit.** Use two disposable schedulers and an independent observer. A still-active, restarting or unverifiable former writer blocks the switch. Interrupt before and after each authority change. At every point at most one writer can commit. Leave both stopped when ownership is unresolved. W20 tests the complete return on the release candidate.

## Unify decisions and recovery

### W05 Bound aggregate work and preserve interactive capacity

- Inventory permits held by playback, DVR, verification, downloads, repair, transcoding, subtitles, artwork, probing, password hashing and policy fetches. Wire the [shared admission controller](../crates/monarr-kernel/src/admission.rs) into [authentication](../crates/monarr-arr/src/ops/seerr/auth.rs), [cross-seed verification](../crates/monarr-crossseed/src/lib.rs) and [policy downloads](../crates/monarr-arr/src/policy/trash_client.rs). Keep local limits where a provider or device also needs one.
- Assign one permit owner per operation. Define acquisition order and cancellation for nested device, scratch and kernel limits. Bound waiting requests, child processes, memory and scratch reservations. Expose wait, rejection, pressure and recovery counts by work class. Protect live playback and recording, tracker deadlines and interactive work. Ensure background work eventually advances.
- Exercise a constrained 256 MiB profile and the intended installation budget separately. Run password checks, verification and sync together, then overlap HLS, recording, PAR2 and offline FFmpeg. Cancel waiting and active jobs, kill a child and restart.

**Exit.** Observe bounded concurrency and queue growth, released permits, no orphaned helpers, no lost accepted jobs and no missed agreed playback or tracker limits. On pressure, stop new background work and preserve resumable jobs. Measure again with the complete W14/W17 workload for P17-D.

### W06 Give each acquisition one durable owner

**Start in** [attempts](../crates/monarr-db/src/torrent_attempts.rs), [bindings and history](../crates/monarr-db/src/transfers.rs), [Racer actions](../crates/monarr-racer/src/actions.rs), [Racer store](../crates/monarr-racer/src/store.rs) and [bootstrap](../bin/monarr/src/runtime/bootstrap.rs).

1. Trace manual, catalog, RSS, IRC, backlog, replacement and compatibility submission to the last call before the client. Reuse the existing reservation and attempt transaction. Share a canonical release key across producers, then bind it to driver, instance, content hash and generation. Keep target selection separate from client identity. Preserve explicitly reviewed mirror and cross-seed cases.
2. Wire the production Racer executor to the shared decision. For hashless announcements, reserve the source release identity, fetch metadata under quota, then atomically reconcile the resolved hash before sending. If the gate is missing or ambiguous, hold dispatch. Recheck listen-only mode, automation policy, blocklist, route and cancellation after waiting. Leave manual transfers unbound unless a catalog target was explicitly verified.
3. Commit an attempt before submission. Distinguish definitive rejection from unknown acceptance. On loss of a response, query the same instance and generation, adopt only a verified match, and withhold blind retries. A lease expiry permits reconciliation, never an assumption of failure. Fence stale completions and worker commits with the claim revision.
4. Record a valid unbound blocklist request in a durable scope checked by every producer. If the scope cannot be established, reject it visibly. Commit the block decision, affected bindings, history and eligible repair intent together. Emit the event after commit. A repeat must return the same disposition without duplicating work.
5. Route Transmission completion edges into the same reconciliation path as qBittorrent. Establish a quiet initial snapshot, handle session rotation and remote ID reuse, retain the periodic recovery sweep and suppress duplicate webhook, poll and restart effects.

**Exit.** Race real runtime IRC actions against RSS, manual and retry submissions using known and initially unknown hashes. Drop the add response, restart twice, replay an old generation and inject a block while the action is waiting. Count exactly one client acceptance per allowed intent, zero after a prior block, one binding where applicable and no change to a paused mirror. Reopen an unbound block and prove it defeats the next grab. The existing [test with an injected gate](../crates/monarr-racer/src/admission_tests.rs) remains a component check.

### W07 Charge real provider requests and preserve search intent

- Propagate explicit intent through [catalog automation](../crates/monarr-media/src/music_automation.rs), [catalog review](../crates/monarr-media/src/sonarr_radarr/catalog_review.rs), import lists, movie and TV backlog, Racer, RSS, Horizon, Guardian and cross-seed. Keep scoring's user-invoked flag separate. Persist per-target cooldowns and resume deferred work fairly. Handle import-list results and errors explicitly.
- In the [indexer hub](../crates/monarr-indexers/src/lib.rs) and [hourly budget](../crates/monarr-db/src/quota.rs), arbitrate interactive, announce, RSS and backlog work in that order with the configured reserve. Account for pagination, retries and alternate requests at the actual send boundary. Avoid spending short-term capacity on a rejected hourly admission. Keep tracker-specific caps shared across callers and restarts.
- Verify provider selection, categories, capability negotiation, cancellation, duplicate pages, credential scope and managed app configuration readback. For Jackett and NZBHydra consumers, map required filters, grouping, paging and download behavior to direct providers. Add verified aliases only for actual protocol obligations. Hold unsupported requests explicitly.

**Exit.** With a controllable clock and a counting provider, exhaust the background allowance while an interactive request and RSS are queued. Check exact request counts, ordering, reserve, circuit-breaker behavior, disabled hunting, cooldowns and recovery after restart. Repeat with a multi-page Cardigann response. Measure IRC matching and announce-to-client latency under the same workload.

### W08 Apply exactly the policy that was reviewed

1. Make [legacy bundles](../crates/monarr-arr/src/policy/recyclarr.rs) and [supplied snapshots](../crates/monarr-arr/src/policy/bundle.rs) resolve to the existing canonical policy model. Record source, content digest, revision, ordered groups, cutoffs, format rules, target tags and the local revision used for the preview. Pin upstream content separately from active policy.
2. A 304 may reuse only the matching materialized content. If unavailable, refetch unconditionally or hold. Reject silent preset substitution, changed upstream content, invalid references and concurrent local edits. Keep user-owned formats intact. Expand Dictionarry and Configarr/Profilarr mappings for supported targets and report any unrepresentable fields.
3. Resolve the effective preview flag once before checking write authority, including omitted values on MCP, REST and scheduled requests. Revalidate before commit. Activate formats, profile, bundle, settings and revision in one DB transaction. Reload caches after commit. Preserve the prior revision for reversal.
4. Use one tag source and best-matching delay profile for TV, movies, music and reading. Keep domain-specific grading. Recheck revision, identity, availability, minimum requirements, blocklist and target coverage on delayed delivery and forced selection.

**Exit.** Extend `recyclarr_upstream_etag_304_diff_and_db_sync` to compare the exact reviewed revision and custom formats after a 200 preview followed by a 304 apply. Inject a mid-write failure and verify the prior policy remains active after restart. Compare tagged and untagged decisions on every domain and prove read-only callers cannot activate a change.

### W09 Commit publication and downstream work together

- Use [verified publication](../crates/monarr-storage/src/publication.rs), [import effects](../crates/monarr-db/src/import_effects.rs) and the existing processing queue. Reserve file identity before filesystem work. After placement, verify the installed revision and claim, then commit mapping, coverage, import effect and required jobs in one actor transaction. If a step crosses a process boundary, persist a pending effect first. Never hold SQLite open across network calls or long reads.
- Move RSS and YouTube onto this path. Preserve feed, channel, playlist occurrence and revision identities, including repeated videos. Stop ignoring insertion errors. Recover a placed file without re-downloading it. Repair historical gaps only when ownership and missing effects can be proved.
- Align [transcode planning](../crates/monarr-arr/src/postops/tdarr.rs) with [worker claims](../crates/monarr-postprocess/src/worker.rs). Separate preview, blocked and execution mode from job status. A live approved job enters `queued`; a plan emits no completion. A failed stat produces unknown safety. Emit completion after verified output and committed success. Do not mass-activate legacy planned rows.
- Deduplicate work by source revision, operation and policy or recipe revision. Enforce lease ownership at commit. Keep accepted work discoverable after broadcast lag. Reconcile uncertain downstream deliveries separately per recipient.

**Exit.** Interrupt after file placement, before job insert, after commit and before notification acknowledgement. Repeat with duplicate completion, an expired worker and the same path containing different bytes. Reopen twice. Require one current mapping, one effect per intended action, no false completion, no duplicate delivery and an explicit hold where the remote result remains unknowable.

## Prove the first library

### W10 Qualify torrent control one client at a time

- Pin qBittorrent and Transmission instance, endpoint, credentials, path mapping and capabilities. For a strict private route require verified private metadata as well as the allowed client and version. Hold unknown privacy before submission. Test mismatched metadata, unavailable verification, reconnect, token rotation, reuse of a numeric ID, incomplete inventory and short rechecks between polls.
- Exercise stopped client handoff, readback, interrupted hardlink rollback and recheck before releasing a seed. Verify V1 pieces and links first. Extend [cross-seed injection](../crates/monarr-crossseed/src/injection.rs) to V2, hybrid and padded layouts only after proof of file mapping, piece roots, padding, client support and complete recheck. Preserve existing links on every failed attempt.
- Expose the verified Maker V2 and editing functions through the same CLI and control contracts as V1. Round-trip independent metainfo fixtures, preserve untouched fields and reject unsupported changes. Evaluate adaptive tuning against fixed settings under demand and disk pressure. Restore original settings on regression or ownership change.
- Keep [Guardian](../crates/monarr-guardian/src/lib.rs) automation in preview until W02 and the W12 seeded pack pass together. Check tracker duty, ratio, hardlinks, stalled and duplicate classification, quarantine and restoration with a fresh inventory. Keep legacy MonarrBT migration detached and preserve paused state.

**Additional clients, P04-F.** Preserve current inspection-only behavior until a selected adapter passes paused submission, selected-file readback, lost-response recovery and reversible handoff. For `deluge.transfer`, resume only the selected instance and leave ambiguous matches untouched. For `rtorrent.transfer`, verify file slots and state and refuse unknown identity. For `aria2.transfer`, verify the payload manifest and explicitly reject unsupported controls. Record each retained dependency independently.

**Exit.** For each qualified client, compare control results, selected files and tracker state before interruption and after two starts. Verify handoff never runs both clients for the same protected seed, rollback removes only links created by that attempt and a missed recheck never grants permission to resume. A failed optional capability leaves the current client and settings intact.

### W11 Qualify native Usenet without restoring retired routing

- Verify intake, duplicate handling, provider TLS and quota, failover, per-article progress, continuity, cancellation and disk reservations using [provider fixtures](../scripts/verify_native_provider.py). Interrupt download, PAR2 repair and promotion. Match all output bytes and avoid refetching confirmed articles.
- Exercise the isolated worker and direct Linux `bwrap` path separately. Include stored RAR, RAR5, encrypted and split inputs, damaged archives, missing recovery data and a timed-out completion hook. If a format or isolation facility is unavailable, leave the job held with its inputs and report the unsupported case.
- Run [retired-client checks](../scripts/verify_retired_clients.py) on fresh and upgraded configurations, startup, reload, dispatch, recovery and shutdown. Reject outbound SABnzbd/NZBGet routes, quarantine historical jobs, preserve offline exports and accept no late ownership transfer. Verify incoming SABnzbd/NZBGet consumers and optional peer operations separately via P08-F.

**Exit.** One native owner survives two restarts, verified output imports once, damaged bytes stay quarantined and the outbound recorder sees zero predecessor calls. Keep live NNTP, helper isolation and real consumer certification distinct from loopback evidence.

### W12 Demonstrate the entire TV and movie workflow

Use [the existing first-library harness](../scripts/verify_first_library.py) on disposable Linux roots. First verify qBittorrent, then repeat the affected cases for native NNTP and the explicit Transmission route. Keep Sonarr, Radarr and retired queue managers absent from the native workflow.

1. Import a populated detached catalog twice. Compare provider IDs, year, episode maps, edition, monitoring, profiles, tags, overrides, root mapping and file IDs. Change the source digest and show a stale reviewed migration cannot overwrite a local edit.
2. Request a two-episode pack and separate HD and UHD copies of a film. Include duplicate titles, an unaired target, an unapproved request, a paused sibling, an unrelated file and a protected seed. Pin the decision revision. Exercise missing and cutoff searches, monitored backlog, deferred searches and manual selection.
3. Lose an add reply, block E02, restart after E01 placement, clear the obstruction and restart after commit. Upgrade E01 while repeatedly reading E02. Inject an obsolete completion and a late downgrade. Force a corrupt input through detection, blocklisting, bounded alternative search and replacement. Distinguish irreparable bytes from temporary helper or mount failure.
4. Exercise rename, rescan, history, command status and [compatibility backups](../scripts/verify_arr_backup.py). Verify the restored command reaches a terminal state with independent configuration. Check a full offline snapshot separately in W19. Repeat for archived input after W14 and the requester after W13.

**Exit.** Count one accepted submission per intended acquisition, one active mapping per output and no duplicate repair after [interruption](../scripts/verify_p07_repair_interruptions.py). Compare full and range reads, original links and seed status. Both film editions and E02 survive. Only eligible requests advance. A missing prerequisite leaves the affected route open.

## Complete service workflows

### W13 Verify the requesting user and the actual consumer

- In [Requests](../crates/monarr-arr/src/ops/seerr.rs) and [the compatibility controller](../bin/monarr/src/runtime/control_seerr_ext.rs), bind identity to server and immutable subject. Wire supported external authentication and grant transports through explicit runtime configuration. Scope invites to permitted roles, server, expiry and redemption count. Exercise expiry, revocation, lost grant acknowledgements and concurrent redemption against a disposable receiver.
- Complete password recovery through a configured delivery channel. Keep the public response uniform, persist only a token digest, prevent plaintext logging, expire and consume once, revoke existing sessions and expose delivery failure privately. Validate with a local sink. Verify that replay, expiration and incorrect recipients fail.
- Carry quotas, approval, selected seasons, edition, requester and local identity through restart. Race two requests for the final slot and interrupt provisioning. Read the W12 output through the requester’s account. For `ombi.request`, import a moderated request and preserve the original actor and decision. An unmapped user receives no grants.
- Resolve user preferences, opt-out, authorization and channel ownership before [availability dispatch](../crates/monarr-arr/src/ops/notifiarr/availability.rs). Persist per-recipient outcomes. A changed preference or revoked identity stops pending delivery. Preserve uncertain acknowledgements for reconciliation.
- Exercise Seerr, Overseerr, Jellyseerr, Ombi, supported bots, mobile clients and inbound downloader consumers at their actual HTTP or RPC boundary. Test permission, request, moderation, status readback and recovery. Include malformed input and expired credentials.

**Exit.** A real client can complete the chosen workflow using only the supported protocol. Each quota, approval, grant, publication and notification has one observable outcome. A refused operation produces no unintended downstream effect.

### W14 Finish the worker pipeline

Start with W09’s claim protocol. Separate torrent archive support from enabling a native Usenet queue. Share the existing archive library and confinement code. Verify the intended NAS profile can process selected torrent archives with NNTP disabled, and that a build without extraction reports the missing capability.

| Owner | Implementation and acceptance |
|---|---|
| Archives · P09-B | For `unpackerr.extract`, reserve bounded scratch, validate member paths and expected output, extract selected members and publish through Media. Interrupt extraction and promotion. Preserve original seeds and pre-existing links. Reject malformed and escaping inputs. Compare torrent and NNTP archive outcomes. |
| Subtitles · P09-C | Compare provider ranking, language, forced and hearing-impaired tracks, encodings and native timing against pinned `alass` and `ffsubsync` cases. Verify cues in playback. Preserve the prior sidecar on mismatch, cancellation or concurrent edits. |
| Conversion · P09-D | For `unmanic.convert`, pin the profile, probe and decode actual output streams before replacement. For `fileflows.recipe`, persist a versioned branch graph, step inputs, outcomes and dependencies. Reject cycles. Stop children of a failed step. Exercise copy-on-write for shared or protected files, corruption, claim loss and restart. |
| Integrity · P09-D | Verify a damaged file by content and decoder evidence. Recheck revision before submitting one W06 repair. Keep inaccessible mounts and missing tools on hold. Recover a verified replacement without damaging a healthy sibling. |
| Capacity · P09-E | Repeat W05 with real helpers. Compare software and selected GPU output, device loss, remote worker disconnect, stale completion and cancellation. Keep unqualified workers disabled. |

**Exit.** For each supported job, prove one verified output or a durable explanation for the hold. Reopening a completed recipe performs no additional publication. Reversing an owned change restores the previous digest and reader mapping.

### W15 Share catalog behavior before widening automation

Use [the domain contracts](../crates/monarr-core/src/traits.rs), [registry](../crates/monarr-arr/src/domains/mod.rs) and [media runtime](../crates/monarr-media/src/catalog_runtime.rs). Map every query, evaluation, release gate, upgrade and import-path call site. Pass a common immutable decision context to domain implementations. Keep DB access, admission, dispatch, verification and file placement in their existing owners. Compare new and legacy decisions on the same inputs without sending twice. Migrate one domain at a time. Remove duplicate branches only after matching behavior or recording the intended correction.

Prove P08-D and P09-A before P10-A/B. Use the music occurrence model to exercise shared registration and recovery first. Then books and illustrated media can proceed independently. Expand beyond explicit canary IDs only after each domain passes bounded paging, fair persisted cursors, cooldowns, cancellation, scope changes and safe opt-out. A restart resumes missing targets without rescanning or reissuing completed work.

| Existing task | Workflow acceptance |
|---|---|
| P10-C–E · Music | For `lidarr.album`, preserve artist, release group, selected edition, disc, track and recording identity through migration, partial album, retag and upgrade. Reject a wrong edition. For `soularr.match`, match recording and edition, hold duplicate titles and verify the selected slskd job and output independently. Exercise commands beyond the current `RescanFolders` subset where required by callers. |
| P11-A–D · Reading | For `readarr.migrate`, import detached source IDs and monitoring twice without merging homonyms. For `shelfmark.search`, require the selected medium and language. For `chaptarr.acquire`, fulfill ebook and audio independently. For `listenarr.narration`, preserve narrator, chapters and ordered parts. Missing audio blocks completion. Confirm Calibre readback and Audiobookshelf progress after restart without editing externally managed files. |
| P12-A–D · Illustrated media | Map vendor exports into scoped identities. For `mylar3.issue`, distinguish decimal issues and annuals. For `kapowarr.coverage`, require verified trade coverage and preserve unrelated issues. For `suwayomi.archive`, bind every page to a language and revision. A missing page blocks publication. For `kaizoku.chapter`, failed translation upgrades retain the prior revision. Verify CBZ, confined CBR, PDF rendering, page order, progress and one Komga refresh per new revision. |
| P13-A/B · Restricted catalog | Keep denial as the default. Exercise ordinary UI, search, calendar, API, MCP, events, exports and caches with synthetic identifiers. For `whisparr.isolate`, positive acceptance additionally requires P10-B, P13-A and P15-A, explicit isolated scope, independent grants, roots and caches, and revocation during a job and stream. Record the pilot as disabled until separately selected and qualified. |
| P13-C–E · Sports | For `sportarr.calendar`, preserve event identity across doubleheaders, time-zone changes, rescheduling and cancellation. Verify replay matching after P10-B. After P15-D, arbitrate a shared tuner and refuse a conflicting recording without consuming the adjacent fixture. |

**Exit.** Each enabled domain can rebuild coverage from verified revisions after two starts. The same item, target and policy yield the same decision through UI, API and scheduler for the same intent. A domain can be disabled without abandoning existing accepted jobs or enabling another domain.

### W16 Complete feed delivery and reversible retention

- Reuse W09 receipts across [RSS](../crates/monarr-arr/src/domains/feeds.rs) and [YouTube](../crates/monarr-arr/src/domains/youtube.rs). Preserve stable GUIDs, channel IDs, repeats, playlist order, metadata, artwork and captions. Keep occurrence-to-file provenance visible in the catalog even when source tables differ.
- Test OPML import/export twice, changed enclosure URLs, partial media, validator changes and interrupted resume. Reconcile authoritative subscription pages only when complete and unique. Treat incomplete browse results as additive. Compare native format selection, extraction, remux and fallback against permitted pinned examples and an offline reference version of yt-dlp.
- Keep timer pruning in preview until an explicit retention policy passes W02 and W18. Verify the last good revision remains playable through an update. Revoke active sessions on loss of access. Restore a staged episode and show that replay or a changed playlist cannot delete another occurrence.

**Exit.** Use [feed playback](../scripts/verify_feed_playback.py), [OPML transfer](../scripts/verify_opml_transfer.py) and the browser workflow with a restart and an interrupted delivery. Compare media bytes, progress, jobs and notifications. Record live provider availability separately.

### W17 Connect playback, recording and virtual channels

1. Bind direct, subtitle, range and HLS reads to the intended viewer and file revision. Validate 206 and 416 responses, token renewal, revocation during seek, file substitution and progress isolation. Exercise the served [library player](../crates/monarr-web/src/ui/player.js) across native HLS, browsers without native HLS and direct-only formats.
2. Negotiate direct play, remux, audio conversion and video conversion from measured client capabilities. Provide a lazy compatible streaming path where native HLS is unavailable. Report unsupported combinations before playback. Test first frame, seek, captions, alternate audio, encoder failure, device loss, cleanup and fallback. Preserve the bundle and CSP constraints.
3. Reconcile Plex, Jellyfin and Emby by server, account and revision. Cover equal remote IDs, lost refresh, truncated inventory and progress conflicts with reference instances. Verify a tuner lease, interrupted DVR, failed remux, VOD retry and idempotent registration. Keep the original transport stream available for recovery.
4. Route [virtual-channel publication and tuning](../crates/monarr-livetv/src/playout.rs) through runtime, API and UI. For `tunarr.playout`, use the same published revision for the served guide and stream. Decode the expected program and offset through restart, DST change and source loss. Reject stale revisions and conceal inaccessible metadata.
5. Inventory remaining JavaScript decisions in the player, globe and workflow handlers. Move shared state and policy decisions into Rust/WASM incrementally, retaining browser and graphics bindings where required. Compare events, visuals, startup weight and input latency before retiring each implementation. Confirm optional code loads on demand. Test concurrent recording, playback, repair and WebGL context loss. Verify frame, heap, callback and session recovery after closing the views.

**Exit.** Record results by browser, codec, device, server and recording mode. A stopped or revoked session releases its resources and cannot read new bytes. The actual guide, player and recorder agree on identity and time.

### W18 Close operations and make cleanup the last write

| Task | Implementation and failure proof |
|---|---|
| P16-A | Wire [history reconciliation](../crates/monarr-web/src/plex_history.rs) and [role-scoped dashboard projections](../crates/monarr-web/src/dashboard.rs) into the actual reads. For `tracearr.history`, merge duplicate updates within one server, principal, session and event. Preserve simultaneous stops and hold cursors on incomplete pages. Compare widgets, exports and totals under admin and member credentials. Unknown counts stay unknown. |
| P16-B | For `pulsarr.watchlist`, admit one authorized request and recheck consent before sending. For `suggestarr.recommend`, preview personalized results and suppress dispatch after opt-out. For Kometa collections and overlays, capture original artwork and field digests. Apply only owned changes, read back the result and preserve intervening user edits on rollback. |
| P16-C/D | Verify W13 notification and invitation receipts across restart. Keep incident diagnosis read-only by default. Compare the Rust and optional assistant paths with mock providers. Exercise approval expiry, concurrency, cancellation and auth-breaker stops. Automated Antigravity work must use `agy-guard` and stop on exit 78 or `AGY_AUTH_BREAKER_OPEN`. Keep repair changes local. |
| P16-E | For `janitorr.retention`, invalidate a proposal on new watch activity, stale history, active playback, missing ownership or an unsatisfied obligation. Verify Plex and non-Plex sources separately. Stage on disposable storage, interrupt at each boundary and restore the exact identities and bytes once. Leave Plex preview restrictions and permanent purge protections in place until their respective conditions are independently satisfied. |

**Exit.** Feed the resulting history into a real retention evaluation. Demonstrate an eligible reversible move on a qualified fixture and refusal when evidence changes. Retain preview for every unqualified source. No background deletion or external messaging is enabled by this plan.

## Qualify a release and rehearse return

### W19 Prove the selected installation can recover

**Consumer scope, P00-D.** Map each caller and version to the [pinned API matrix](arr-rebuild/evidence/API-matrix.csv) and its non-HTTP workflows. Exercise each required method through the production router with real request shapes, scopes, paging, error codes, side effects and readback after restart. Include matched paths with limited behavior such as Lidarr commands, Seerr password recovery, and Sonarr and Radarr backup commands.

Resolve the 104 unknown Seerr operations from observed callers, configuration and versioned fixtures. Record required, unused with evidence, intentionally denied, or still unknown in the scope review. For a required missing behavior, implement the native action and adapter or retain that application's ownership. Preserve the 35 intentional denials including shutdown, restore, updater and retired coupling. A legitimate consumer of a denied operation needs a qualified alternative. Keep unobserved installations unqualified.

| Gate | Required work | Pass condition |
|---|---|---|
| P17-A · Installation manifest | Pin OS, architecture, device access, profiles, helper versions, clients, mounts, proxy, scheduler, vault slots, quotas and current writer. Agree on observation window, maximum recovery time, acceptable loss and resource ceilings before running. | Every selected effect has an owner, budget, supported dependency and reversal path. |
| P17-B · Package | Check default, minimal, `nas-mediacenter`, `arr-ecosystem` and changed feature combinations. Compare [Cargo features](../bin/monarr/Cargo.toml), bootstrap, advertised modules and behavior. Decouple pure catalog work from mandatory torrent polling. Verify independent archive capability, optional worker and absent helpers. | Exercise packaged musl startup, both Compose configurations, read-only filesystem, non-root access, disabled transports, CLI socket, health, bind failure and graceful WAL shutdown. Verify current UI from source twice on the same toolchain, served bytes and browser behavior. |
| P17-C · Upgrade and restore | Upgrade a populated prior schema and a fresh DB, then run integrity, foreign-key and critical query-plan checks. Restore the DB, independent configuration, protected vault, matching media snapshot and pending receipts onto isolated roots. Verify telemetry loss cannot change authority. | Two starts preserve permissions, IDs, reading progress, file digests, pending jobs and delivery uncertainty. A wrong key or changed mount blocks writes. Observe and record actual loss and elapsed recovery. |
| P17-D · Load | Alternate incumbent and candidate cold and warm trials with identical fixtures, topology and caps. Include helpers, playback, verification, queue pressure, DVR, tracker calls, conversion, cancellation and disk pressure. | Compare RSS, CPU and I/O per verified GiB, queue delay, p50/p95 latency, throughput, first frame, dropped frames, startup and missed deadlines. Meet the recorded installation budgets. Report [performance targets](RUST_CONSOLIDATION.md#performance-qualification) separately from measured results. |
| P17-E · Decision | Gather P00-D, P01-D, P17-A–D and every applicable dependency in the register. Review the [release record](arr-rebuild/evidence/p17-candidate-2026-12-13.md). | Every required behavior has matching evidence. Unverified optional routes stay off. Unresolved required behavior keeps the incumbent in place. |

**Candidate replays.** Close outstanding P01, P02 and P06 replays on the selected final binary and finish P18 in W20. Recheck W12 repair, request and consumer trials, post-processing, feed playback and other affected scopes where the recorded builds differ materially. Do not transfer a previous binary's result to a changed code path. Local macOS Cargo checks cannot close a Linux packaging or helper gate.

### W20 Switch one writer and prove handback on copies

Execute [P18](arr-rebuild/18-cutover.md) only on an isolated restored copy for this qualification. Extend [the return harness](../scripts/verify_restored_transfer.py) with the independent scheduler observer from W04. A sequential stop and restart of Monarr alone does not exercise the former writer.

1. **Prepare.** Select one instance, root, category and action. Freeze the plan digest and take a validated snapshot of the database, vault, files, settings, routes, schedules and effect high-water marks. Reject overlapping or unresolved ownership.
2. **Shadow.** Run discovery and comparisons with Monarr writes suppressed. Reconcile differences in proposed grabs, coverage, requests, seeding and retention. Show the recorder receives no mutations from the shadow.
3. **Switch.** Quiesce the old scheduler. Independently observe the fence, persist the new generation, change only reviewed routes and verify the effective configuration. Submit one controlled job. Simulate a former scheduler restart and lost client reply.
4. **Interrupt and return.** Interrupt before fencing, after fencing, after activation and after client acceptance. Stop the successor, inventory the delta, preserve new files and accepted work, restore prior routes and reconcile receipts before returning authority. A DB restore cannot undo an external action.
5. **Decide.** Verify both queues, permissions, file digests, history, seeding and pending notifications. Count owners and submissions independently. Record elapsed return time, loss, retained services, limitations and per-instance decision in P18-E.

**Stop immediately** on concurrent writers, unexplained bytes, duplicate actions, unresolved remote ownership, revoked permissions, failed restoration or an exceeded budget. Keep the affected test writers stopped, preserve evidence, and resume from the last verified journal step. A successful rehearsal supports a separate rollout decision. It does not deploy, authorize retirement or enable cleanup.

## Verification and closure

### First local checks

Run from the repository root using the populated shared Cargo cache. Select the filters for the work being changed. The first test caught the registry mismatch on the original baseline. Keep it as a regression check alongside the others. Extend them through production entry points where the review identified missing wiring.

```sh
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
cargo run --frozen -p xtask -- coverage --candidate
cargo run --frozen -p xtask -- bundle

cargo test --frozen -p monarr-core --lib module_id_as_str_matches_serde_kebab_case_and_aliases

cargo test --frozen -p monarr-clients -p monarr-db -p monarr-media -p monarr-racer \
  --lib -- \
  removal_with_authority_aborts_before_client_removal_on_late_revocation \
  safe_removal_skips_unlink_when_hardlink_appears_between_detach_and_unlink \
  binding_claim_fences_ordinary_sibling_and_stale_handles_until_release \
  record_import_event_tx_participates_in_caller_transaction \
  deep_grab_provenance_auto_import_and_blocklist_work \
  action_executor_transfer_client_reconciles_reservation_gate_and_torrent_attempts

cargo test --frozen -p monarr --bin monarr batch_remove_preserves_hnr_while_hiding_restricted_from_absent
cargo test --frozen -p monarr-arr --test ecosystem_tests -- \
  recyclarr_upstream_etag_304_diff_and_db_sync \
  tdarr_hardlink_cow_and_checkrr_work \
  p09d_claimed_recipe_transcode_rejects_truncated_output_and_preserves_seed
```

Verify the expected test names actually ran. A zero-match filter, skipped helper or disabled feature provides no passing evidence. Use [the existing verification scripts](../scripts/) for integration checks with throwaway roots, credentials and loopback providers. On macOS, any direct headless Chrome launch must include `--use-mock-keychain` and `--password-store=basic`. Keep verification local. Do not add or trigger hosted workflows.

### Change and evidence rules

- Assign a single editor to each shared type, migration and runtime wiring change. Reuse claims, receipts and indexes first. If a durable invariant needs a new migration, take the next free number at implementation time. Preserve ambiguous legacy rows on hold and test the populated upgrade. Never rewrite an applied migration.
- Deliver the smallest complete path from owner through caller. Include a focused regression for consequential new behavior, an interruption case where effects persist, and a documented reversal. On regression, stop new work for that route and restore the previous verified owner only after reconciling outstanding effects. Avoid destructive down-migrations.
- Cover the [Rust workstreams](arr-rebuild/DELIVERY.md#close-the-rust-workstreams) through their consumers. R01 maps to W05/W14, R02 to W12/W14/W15, R03 to W11/W14/W15, R04 to W11/W13, R05 to W06/W10, R06 to W14, R07 to W16, R08 to W18, R09 to W03/W17, R10 to W01/W03/W19 and R11 to W04/W19/W20.
- Append redacted observations to [the execution record](arr-rebuild/EXECUTION.md) and link actual fixture functions in [fixtures.csv](arr-rebuild/evidence/fixtures.csv). Preserve historical checkpoints. Store private observations outside the repository. Reopen downstream evidence only when its inputs change.
- For each work package, record the W ID, P task, workflow key, candidate and artifact hashes, feature set, consumer version, fixture digest, owner, command, expected and observed effects, restart and rollback results, remaining limitation and next decision. Keep the workflow disposition separate from the verification result.

**Completion rule.** A defect closes when its failing case and consuming interface pass. A service closes when the positive workflow, negative controls, restart and reversal pass for its declared scope. A retained or disabled capability stays visible with its owner and reason. Release and handover require their own W19 and W20 evidence.
