# Phase 00 · Establish what must be replaced

[Phase index](README.md#delivery-sequence) · [Remaining work](#remaining-work) · [Recorded checks](#recorded-checks) · [December evidence](evidence/p00-candidate-2026-12-13.md)

**Can the same request be traced from a specific caller through permissions and storage to the result after restart?**

Transition and compatibility maintainers · Establish scope before evaluating a replacement

A manager earns retirement when its users can obtain the same outcomes and recover from the same failures with the old process absent. Ordinary use, automation, historical data and recovery are separate obligations. Build this inventory first so a working happy path cannot hide missing functionality.

## Execution sequence

[Delivery plan](DELIVERY.md) · R10 packaging and R11 qualification. Compare the [current inventory](README.md#evidence-and-execution) with the [original snapshot](evidence/consolidation-2026-12-12.json). An approval must identify both the behavior and the inputs that made it safe. Treat an unknown caller as an open dependency.

**Next check.** Rebuild the [local inventory](evidence/README.md#reproduce-the-inventory) for the proposed binary and identify the consumers affected by each difference from the [13 December audit](evidence/status-2026-12-13.md).

## Remaining work

1. **P00-A · Freeze the inputs.** Record the working-tree and lock digests, schema, profile, UI, executable, native worker and enabled routes together. Compare [both materialized inventories](evidence/README.md#reproduce-the-inventory) by key and fingerprint. Explain each new, removed or changed route. Never use the base commit alone to identify this checkout.
2. **P00-B · Map a whole call.** Take one consumer from discovery through credentials, route, owner, database, output, notification and recovery. Include CLI, MCP, browser, jobs, proxy probes and the [48 additional operations](evidence/consumer-scope.md). Assign each required method in the [API groups](evidence/status-2026-12-13.md#operation-groups) to an actual caller or mark its use unknown.
3. **P00-C · Establish the comparison.** Pin expected responses and side effects from detached fixtures, recordings or specifications. Use an independent reader and a negative control. Keep the historical backup failure and later successful restore attached to their own builds. Invalidate stale evidence when a relevant policy, caller, file, helper, feature or permission changes.
4. **P00-D · Decide installation scope before P17.** Complete the private [observation overlay](evidence/README.md#local-observations) for every instance, consumer and retained dependency. Account for manual tools and timers. Unknown use holds that route. Do not infer a live topology from discovery fixtures.

**Exit.** Each selected path has an owner, one success, one rejection, one restart outcome and explicit dependencies. Only P00-D can establish site scope. Repository trials can proceed on a declared synthetic graph.

### Recorded checks

| Task | Recorded evidence · 12–13 Dec 2026 | Action | Exit proof |
|---|---|---|---|
| P00-A | **[Scoped pass](evidence/status-2026-12-13.md#api-and-workflow-inventory)** · Both evaluators agree on 661 links, 95 workflows and 237 route candidates. No installation overlay was supplied. | Identify one local candidate. Run the [two evaluators](evidence/README.md) on the same source, flags and lockfile. Capture the daemon, worker, assets, scripted drivers and references separately as they become available. List missing inputs. | Both reports agree by key, scope, method and fingerprint. Explain any change from 1,015 HTTP operations and 95 workflow keys. Preserve the previous snapshot. This unlocks isolated work without a live inventory. |
| P00-B | **[Partial](evidence/consumer-scope.md)** · Reviewed 59 links across 14 changed workflows and grouped 48 operations outside the matrix. Installation callers are unknown. | Review the 14 workflows with changed linked inputs first. Connect each required consumer to a workflow or method, required authority, owning instance and retained dependency. Include the 48 operations outside the versioned matrix. Resolve aliases before adding keys. | A redacted scope table distinguishes unknown, unused, denied, observed and separately proven behavior. Account for automation, proxies, client profiles, mount roles and recovery objectives. A missing version cannot pass. |
| P00-C | **[Partial](evidence/execution-2026-12-12.md#compatibility-backups)** · The earlier backup failures have a two-boot recovery result for the tested build. Other consumers, configuration recovery and installation inputs still require evidence. | Build the smallest reproducible reference for each path. Compare a detached recording, known bytes or pinned specification against Monarr with the predecessor absent. Bind failure, replay and independent readback to the [observation format](evidence/README.md#local-observations). | Changing one input invalidates that proof and dependent decisions. A no-op backup, missing receiver or unreachable inventory cannot appear qualified. Reproduce one positive and one rejection in both evaluators. |
| P00-D | **No new evidence** | Repeat B and C against the selected installation's authorized inventory before release review. Compare detected instances with declared clients, schedules, helpers and unresolved paths. | Every required edge has a consumer, version, owner and acceptance case. P17 receives the exact list of open blockers. No discovery action changes the source service. |

B and C may progress for different workflows in parallel. Keep the last valid evidence on disagreement and investigate only the affected keys. Never replace an old failure with an unexecuted test link.

## Baseline and boundaries

Start from [the discovery enum](../../crates/monarr-transition/src/types.rs), [build profiles](../../bin/monarr/Cargo.toml), [domain registry](../../crates/monarr-arr/src/domains/mod.rs), [runtime descriptors](../../crates/monarr-core/src/types.rs), [architecture](../arr-ecosystem-architecture.md) and [Transition Studio](../../crates/monarr-ui/src/views/transition.rs). The December 11 working tree based on `4ef2e47` recognized 25 upstream kinds, exposed 23 runtime IDs and registered three catalog domains. Transition Studio now consumes backend choices and capability data. Compare the running profile with the actual consumer inventory. Discovery alone cannot determine eligibility.

The initial table below recorded 196 route candidates. The [later service snapshot](evidence/local-candidate.json) raised Prowlarr from 26 to 30, for 200 candidates. Both precede the [consolidated source review](README.md#evidence-and-execution). Keep those comparisons dated. Refresh only observations whose inputs change.

Use the [ecosystem directory](https://github.com/Ravencentric/awesome-arr) as a discovery aid. Check each candidate against maintainer documentation and the installed version. A fork with identical jobs can share tests. A new outcome needs an explicit row. Retired apps still need import and export paths. Record software outside the detector, including cron jobs, scripts, bots, mobile clients, proxies, metadata sources, downloaders and storage helpers.

Reuse the [workflow keys](evidence/workflows.csv) and [fixture links](evidence/fixtures.csv). Run the [Rust inventory evaluator](../../bin/xtask/src/coverage.rs) from the workspace root. The [Python evaluator](../../scripts/arr_coverage.py) remains an independent reference for comparisons on the same positive, missing, denied, partial and stale inputs. Keep one inventory and one installation overlay format.

The [Phase 9 inventory comparison](../RUST_CONSOLIDATION.md#other-compatibility-checks) matched 1,110 entries and 17 simulated overlay decisions. At that checkpoint there were 200 potential route matches and 815 unclassified operations across 1,015 HTTP entries. Of 95 other workflows, 31 had fixture links. Preserve both measures. Neither establishes runtime parity. Keep [verification and recovery checks](../../bin/xtask/src/verify.rs) local.

The [candidate manifest](../../bin/xtask/src/coverage.rs) hashes the Rust CSS, JavaScript and Wasm packaging tools. Compare digests even when the reported dirty flag is false. The Rust status check includes packaging helpers and the Usenet worker directory. The manifest now includes the [UI workspace lockfile and globe data](17-release-readiness.md#ui-packaging-evidence). Bind actual fixture bytes, helper versions, sidecar inputs, configuration and runtime image to the relevant observation. A stable workflow key alone cannot detect changes to those inputs. The Monarr peer extension belongs in the [Usenet checklist](evidence/usenet-contracts.md) with its own evidence. It cannot close a standard SABnzbd or NZBGet operation.

## Current local checks

The [consolidation audit](CONSOLIDATION_AUDIT.md#what-was-measured) verified all five specification hashes and found 48 operations outside the versioned matrix. Assign real consumers to these before retirement. The [current inventory](README.md#evidence-and-execution) has 237 matching method and path templates out of 1,015 and 661 fixture links across all 95 workflows. The figures below describe earlier checkpoints.

The [inventory evaluators](evidence/README.md) bind the declared specification digest to each operation and the source bytes of each linked fixture to its workflow. At the earlier P00 checkpoint the [ledger](evidence/fixtures.csv) included 65 links for 32 of 95 workflows. A link identifies a relevant check, including a negative test. Record its execution and the conditions separately. Keep the original 31-workflow snapshot for comparison.

Use the [observation format](evidence/README.md#dependent-observations) to pin upstream passes by consumer. Missing or changed prerequisites invalidate dependent passes transitively. A backup needs a new artifact and a matching independent restore. Preserve explicit failed and unsupported results. Compare these synthetic decisions to the signed installation inventory before changing ownership.

## 00.1 · Build the capability ledger

1. Seed from the [coverage map](README.md#coverage-map) and [pinned API inventory](evidence/API-matrix.csv). Give every operation a stable key such as `sonarr.v3.command.backup`. Split overloaded command endpoints by action. Create independent rows for UI, scheduled and background work that has no HTTP operation.
2. Store the product ledger as reviewable, versioned data in this directory. Keep an installation overlay outside Git with one row per instance and consumer. Store opaque IDs, capability, upstream version, source, required result, preconditions, negative case, replacement owner and phase, test location, last verified revision, evidence scope and disposition. Use synthetic examples in the repo.
3. Record disposition separately from evidence. Choose native replacement, external adapter, retained dependency or uncovered. Track evidence as unknown, observed, fixture verified, isolated upstream verified or target verified. Record unsupported and failed outcomes explicitly. A route match starts at observed. An adapter can verify integrated operation while its engine remains required. An unsupported operation remains an open parity gap even if no current user calls it.
4. Capture configured permissions, root roles, identity aliases, quality policy, language, downstream API versions, feature flags and scheduled actions. Record empty, unavailable, permission denied and partially paginated inventories separately. Do not record secrets, provider payloads, personal titles or actual filesystem roots in Git.

## 00.2 · Establish an independent reference

The [specification manifest](evidence/specs.json) pins five development snapshots and SHA-256 digests. It gives a reproducible starting comparison. Replace or supplement each with a pinned deployed version before asserting compatibility. Read the [OpenAPI operation and response model](https://spec.openapis.org/oas/v3.1.0.html) when defining contracts.

| Initial snapshot | Same method and normalized path | Unmatched |
|---|---:|---:|
| Sonarr v3 | 81 / 226 | 145 |
| Radarr v3 | 72 / 228 | 156 |
| Prowlarr v1 | 26 / 118 | 92 |
| Seerr v1 | 17 / 217 | 200 |
| Lidarr v1 | 0 / 226 | 226 |
| Total | 196 / 1,015 | 819 |

The CSV uses literal Axum routes and chained verbs in [monarr-web](../../crates/monarr-web/src/lib.rs), removes the corresponding service mount, restores Seerr's server prefix, lowercases templates, strips trailing slashes and normalizes parameter names. The old comparison found no Lidarr router. Re-discover all routers on refresh. Recalculate case-sensitive matches separately, including enabled mounts and reverse-proxy bases. Only HTTP methods under the specified version count. Matching paths still require authentication, payload validation, pagination, errors, asynchronous status, persistence and side effects. A missing compatibility path can coexist with working native behavior.

For each workflow, create a synthetic initial state, a sequence of user actions and failures, and an expected final state. Run the reference application in isolation on disposable storage. Compare canonical IDs, decisions, bytes, links, remote actions and visible responses. Normalize random IDs and timestamps without dropping ordering or time-zone meaning. Keep explicit safer deviations, such as refusing an ambiguous delete, visible in the ledger.

## 00.3 · Make scope visible to operators

Generate backend, transition and UI choices from one capability registry. Each row reports compiled, enabled, configured, reachable, writable, verified and dependencies with evidence age. Keep discovery independent from actual ownership. Report missing helpers and module toggles without enabling them. Display unknown downstream usage and unsupported commands. Reconcile the profile in use with the operator's intended stack before proposing a migration.

## Exit and reversal

- Every discovery kind maps to an owner and at least one positive and negative workflow. Every additional role has a disposition. CSV rows have a unique product, method and versioned path. The totals above reconcile or an explicit version diff explains the change.
- A disabled module, incomplete inventory, missing root and empty verified library produce distinct states. A successful no-op backup fails its behavioral test. Changing a version invalidates only affected evidence and dependents.
- Preserve the signed-off inventory revision, scoped exceptions and fixture hashes for [P01](01-safety.md) and [P18](18-cutover.md). This phase can start from synthetic data. Missing installation evidence blocks retirement, never local implementation.
- Roll back by selecting the prior immutable inventory and invalidating decisions based on the newer one. Discovery must leave external state unchanged.
