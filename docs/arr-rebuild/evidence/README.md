# Reading the rebuild evidence

[Current task results](../README.md#delivery-sequence) · [Open checks](../DELIVERY.md#open-checks) · [Execution history](../EXECUTION.md) · [Usenet contracts](usenet-contracts.md)

## Choose the right record

| Decision | Evidence to use |
| --- | --- |
| Does the checkout still reference real test functions? | [Rebuild the inventory](#reproduce-the-inventory) from the current [workflow list](workflows.csv) and [fixture links](fixtures.csv). |
| Did the scenario actually run? | Read the [execution record](../EXECUTION.md) and the [phase table](../README.md#delivery-sequence). Check the original build, selected features, failures and reruns. |
| Will a specific installation work? | Match its private [observation overlay](#local-observations) to the tested inputs. Review the [restore](../17-release-readiness.md) and [handover](../18-cutover.md) requirements. |
| Why do counts differ between reports? | [Compare earlier snapshots](#preserving-the-local-inventory) at their recorded revisions. A changed fixture or source file changes its fingerprint. |

The CSV inventory evolves with the source. Dated reports, input manifests and saved JSON snapshots retain their original results. A fixture link can point to a refusal test, a partial case or a recovery check. It cannot establish a passing result.

## Reading the 12 December results

| Question | Record to use |
|---|---|
| What passed on a common build? | The [integrated replay](delivery-2026-12-12.md#integrated-replay-after-the-tv-and-movie-changes) identifies the Linux executable, features, routes and restore scope. Browser and consumer records identify their own environments. |
| Which tasks moved? | The [handoff register](handoff-2026-12-12.json) classifies all 92 tasks at that checkpoint. Apply the [14 subsequent partial results](delivery-2026-12-12.md#component-evidence-and-remaining-gaps) to read the [current index](../README.md#delivery-sequence). Each new report should preserve the inputs behind its decisions. |
| Which comparisons failed? | See the [backup and listing comparison](backup-replay-2026-12-12.md) and the [real client observations](delivery-2026-12-12.md#real-consumer-checks). Preserve a failed automated run separately from a successful manual observation. |
| Which checks ran? | [Recovery](recovery-checks-2026-12-12.txt), [safety](safety-checks-2026-12-12.txt), [admission](admission-checks-2026-12-12.txt), [queue](handoff-checks-2026-12-12.txt), [media](media-checks-2026-12-12.txt) and [consumer](consumer-checks-2026-12-12.txt) lists contain 362 distinct passing names across incremental runs. The [fixture index](fixtures.csv) maps checks to workflows independently of execution. |

The [consolidation snapshot](consolidation-2026-12-12.json) and [audit](../CONSOLIDATION_AUDIT.md#what-was-measured) describe the original baseline. Earlier registers and check lists below remain historical records. Keep private installation observations separate.

[First register](delivery-2026-12-12.json) · [Neon](neon-2026-12-12.json) · [Native library](first-library-2026-12-12.json) · [Official downloaders](official-library-2026-12-12.json) · [Approval and policy](approval-and-policy-2026-12-12.json) · [Timing](p01-06-inspection-checks.csv) · [Policy and queue](p03-06-policy-checks.csv) · [Independent clients](p01-06-recovery-checks.csv) · [Controls](p01-06-controls-checks.csv) · [Service checks](p01-06-checks.csv)

## Reproduce the inventory

The [13 December repository audit](status-2026-12-13.md#api-and-workflow-inventory) reconciles 661 links to 599 distinct file and test pairs across all 95 workflows. The [operation groups](status-2026-12-13.md#operation-groups) assign all 1,015 pinned operations, including 237 route candidates and 778 static misses. The [631-link checkpoint](execution-2026-12-12.md#inventory-after-usenet-retirement) is historical. Retain its original counts.

Run from the repository root with the workspace toolchain and locked dependencies cached locally. The first command prints summary counts. The second emits every capability. Use the third only when you have prepared a local observations file. These commands read the checkout and make no requests to upstream services.

```sh
cargo run --offline --locked -p xtask -- coverage
cargo run --offline --locked -p xtask -- coverage --json
cargo run --offline --locked -p xtask -- coverage --overlay "$HOME/.config/monarr/observations.json"
```

For a second implementation of the inventory, run `python3 scripts/arr_coverage.py --json` from the same checkout. Compare parsed JSON values. Key order and whitespace can differ. If a test was moved or replaced, inspect its assertions before updating the [live fixture index](fixtures.csv). Keep earlier snapshots intact.

[The manifest](specs.json) pins the upstream revisions and their original digests. [The API matrix](API-matrix.csv) is the historical comparison against those revisions. Its line numbers belong to the initial snapshot. The Rust evaluator checks product totals, version references, duplicate keys and observations. It separately scans current literal Axum routes and chained verbs in the service routers. It checks the Prowlarr mount and normalizes path parameter names and trailing slashes. The Seerr server prefix is already present in the matrix. Both a case-sensitive and a case-folded result are reported. Static analysis cannot establish that a route is enabled, authorized or compatible at runtime. A changed router structure requires checking the extractor.

[Workflows](workflows.csv) cover non-HTTP behavior, command variants, clients and installation dependencies. A workflow's disposition describes its intended owner or an uncovered capability. The declared native scope can include incomplete work. [Fixture links](fixtures.csv) identify relevant checks, including tests of refusal and partial behavior. The evaluator parses the Rust source and checks for a test attribute on each named function, including those in inline modules. It cannot establish whether the test was compiled or executed. Only the execution record describes the checks actually run. Adding a test name cannot promote evidence.

Each HTTP fingerprint includes the declared `spec_sha256` from the manifest. The evaluator does not fetch the upstream document. A linked workflow includes the path, function and SHA-256 of the entire source file for each check. Links are sorted by path and function before hashing. Reordering the CSV preserves evidence. Changing a shared test file invalidates every row linked to it, including when the edit was to a helper. Older fingerprints for HTTP rows and linked workflows predate these inputs. Preserve historical reports and verify affected observations again before using the new fingerprints.

## Local observations

An overlay is an array of observations. Keep it outside this checkout. Use opaque IDs for the instance and consumer. Copy the capability fingerprint from the materialized JSON. Include the relevant permission, profile, helper, feature, root, identity and dependency revisions in a local input digest. Use separate digests for independent observations. Do not store credentials, personal media data, request payloads or real roots in the overlay. This synthetic example intentionally has an invalid fingerprint and therefore produces unknown evidence.

```json
[
  {
    "instance": "fixture-a",
    "consumer": "reader-a",
    "key": "seerr.fulfillment",
    "inventory": "complete",
    "version": "fixture-1",
    "tested_version": "fixture-1",
    "inputs_digest": "synthetic-A",
    "tested_inputs_digest": "synthetic-A",
    "fingerprint": "copy-current-fingerprint-here",
    "verified_revision": "fixture-revision",
    "evidence": "fixture",
    "outcome": "passed"
  }
]
```

- Each instance, consumer and key tuple must be unique. Refresh `version` and `inputs_digest` from current inputs. Preserve the tested values and fingerprint from the actual run. Drift or a missing verification revision invalidates the observation. Include external fixture data, helper versions, sidecars, effective configuration and image identity in the digest where relevant. The evaluator cannot discover omitted inputs.
- Inventory can be `complete`, `empty`, `disabled`, `missing_root`, `partial`, `unavailable`, `denied` or `unknown`. Incomplete reads cannot support a passing observation. A verified empty inventory retains its evidence and revision with an unknown workflow outcome.
- Evidence can be `unknown`, `observed`, `fixture`, `isolated` or `target`. A separate outcome records `passed`, `failed`, `unsupported` or `unknown`. A pass requires at least fixture evidence and a complete inventory. These are operator-provided claims. No value in this file authorizes a cutover.
- The runtime derives instance capabilities independently from discovery and registered modules. Saved reports can be stale. Check the live instance, verify the recovery plan and keep adapters operating.

### Dependent observations

1. Verify each prerequisite first. Each passing result exposes `observation_sha256`, which binds the instance, consumer, capability fingerprint, version, tested inputs, verification revision, evidence scope and any backup or prerequisite evidence.
2. When testing a dependent workflow, record the prerequisite hashes in its optional `depends_on` array. Use unique lowercase SHA-256 strings. For example, bind an import check to the exact storage and queue checks it exercised. Include all those observations in the same external file. Row order is immaterial.
3. A missing, failed or changed prerequisite invalidates dependent passes transitively. A passing retest under a new version still changes the hash. Recheck affected consumers before updating their pins. Independent observations remain usable. The evaluator checks only declared dependencies and cannot infer the installation graph.

### Backup commands

Use a fresh disposable destination for `sonarr.v3.command.backup` or `radarr.v3.command.backup`. Record the following lowercase SHA-256 values in a `backup` object on the observation.

| Field | Measurement |
|---|---|
| `before_sha256` | Original artifact bytes, or explicit `null` for an absent artifact |
| `after_sha256` | Artifact bytes after completion, or `null` if absent |
| `source_sha256` | Canonical database and configuration manifest from the source snapshot |
| `restored_sha256` | Same manifest after an independent restore, or `null` if restore failed |

A claimed pass becomes failed for an absent or unchanged artifact, failed restore or mismatched manifests. Incomplete proof leaves the claim unverified. The evaluator compares submitted measurements. It never runs backup or restore commands. Retain the isolated transcript with the observation.

## Preserving the local inventory

Use the [inventory commands](#reproduce-the-inventory) for the active checkout. The following comparisons are historical snapshots and retain their original fixture counts.

The [timing and delivery inventory](p01-06-inspection-candidate.json) adds nine fixture links, reaching 278 across 49 workflows. It preserves the 207 literal API matches. Check the [92 inputs](p01-06-inspection-inputs.sha256) with `shasum -a 256 -c docs/arr-rebuild/evidence/p01-06-inspection-inputs.sha256`. The [eight batches](../EXECUTION.md#timing-and-independent-delivery) produced 86 distinct test and binary pairs, including five native archive checks. Interrupted processes and independent client trials are recorded separately.

The [previous 0051 inventory](p03-06-activity-candidate.json) links 269 fixture entries to 49 workflows, including 26 of 29 in P01–06. Rust and Python agreed on every field, with 207 literal method and path matches and 808 unmatched. The three new operations are [history reads](indexer-routing.md#history-by-provider-and-date). The older API matrix remains the pinned baseline. Check the [90 local inputs](p03-06-activity-inputs.sha256) from the workspace root with `shasum -a 256 -c docs/arr-rebuild/evidence/p03-06-activity-inputs.sha256`. The [test register](p03-06-activity-checks.csv) separates each test binary and case from the route inventory. Link counts include refusals and partial paths.

The [P00 snapshot](p00-candidate.json) is separate from the historical service run. The [input manifest](p00-inputs.sha256) pins the four source inventories and every linked Rust fixture file. From the repository root run `shasum -a 256 -c docs/arr-rebuild/evidence/p00-inputs.sha256`. A mismatch calls for reviewing the affected capabilities and their dependents. Refresh a historical baseline only by saving a new snapshot alongside it. These checks supply no installation sign-off.

The [0045 source snapshot](p01-02-candidate.json) and [its inputs](p01-02-inputs.sha256) capture 88 named fixture links across 35 workflows. Both evaluators agreed on this snapshot. All 46 input checksums matched when recorded. Later work can invalidate a fixture fingerprint. Use the [library and recovery record](ownership-and-recovery.md) to distinguish the specific cases exercised from the inventory itself.

The [0046 snapshot](p03-06-candidate.json) adds 48 fixture references for 136 in total across 42 of 95 workflows. The [input manifest](p03-06-inputs.sha256) has 60 entries. Check it with `shasum -a 256 -c docs/arr-rebuild/evidence/p03-06-inputs.sha256`. Rust and Python agreed on all fields including 202 static candidates and 813 unmatched operations. This records a changing checkout. A match for a linked test file cannot attest to unlinked dependencies or the earlier Linux binary.

- [Indexers and policy](indexer-routing.md) covers scoped delivery, search, dispatch and revision conflicts.
- [Torrent handoff](torrent-handoff.md) describes stopped copies, manual submissions and client-side limits.
- [Native scheduling](native-scheduling.md) records provider selection, quotas, watches and the local tool gate.
- [Remote queues](remote-queues.md) separates outbound downloaders, peer mode and incoming consumer evidence.

The [recovery and control snapshot](p01-06-controls-candidate.json) contains 171 fixture references across 42 of 95 workflows. The extra cases strengthen tests of existing workflows. Rust and Python agreed on every field. The route counts remained 202 candidates and 813 unmatched. Run `shasum -a 256 -c docs/arr-rebuild/evidence/p01-06-controls-inputs.sha256` against the [69 recorded inputs](p01-06-controls-inputs.sha256). The separate [check register](p01-06-controls-checks.csv) reports actual local results and preserves failed observations alongside corrective reruns. See [the limits of each check](../EXECUTION.md#recovery-and-queue-controls-on-0046).

The [0049 delivery snapshot](p03-06-delivery-candidate.json) links 263 fixtures to 49 workflows. Rust and Python agree on 204 literal method and path matches out of 1,015 reference operations. The two added matches are client discovery reads. [90 inputs](p03-06-delivery-inputs.sha256) identify the four inventories and linked test sources. [79 named checks](p03-06-delivery-checks.csv) record the last result and earlier failures in this round. Review [delivery and ownership](../EXECUTION.md#delivery-and-ownership-checks) for limitations and the independent deployment boundary.

The [0048 client snapshot](p03-06-consumers-candidate.json) links 249 fixtures to 48 workflows. Rust and Python agreed on the complete inventory. The [88 input digests](p03-06-consumers-inputs.sha256) identify the exact inventories and test source files. The [103 named checks](p03-06-consumers-checks.csv) include earlier failures and their reruns. See [the execution record](../EXECUTION.md#client-and-recovery-checks) for scope, separate Linux trials and remaining qualification.

The [0047 development snapshot](p03-06-policy-candidate.json) contains 226 fixture links spanning 48 of 95 workflows. The [82 inputs](p03-06-policy-inputs.sha256) include every referenced Rust test file and the four inventories. Verify with `shasum -a 256 -c docs/arr-rebuild/evidence/p03-06-policy-inputs.sha256` at the recorded source revision. Rust and Python agreed on all fields. [The 68 named checks](p03-06-policy-checks.csv) are historical observations across focused batches. The [execution record](../EXECUTION.md#policy-and-queue-verification) identifies the two fixture corrections and separates daemon, UI, native and independent runs.

The [recovery snapshot](p01-06-recovery-candidate.json) links 194 fixtures to 43 workflows. Both evaluators still report 202 literal route matches among 1,015 pinned operations. The [75 inputs](p01-06-recovery-inputs.sha256) cover the inventory and files named in the fixture list. Verify with `shasum -a 256 -c docs/arr-rebuild/evidence/p01-06-recovery-inputs.sha256` from the repository root. Earlier manifests describe earlier revisions. The [execution record](../EXECUTION.md#recovery-and-independent-clients) distinguishes the 104 local test names from the separate Linux binaries.

## Identifying the code under test

`cargo run --offline --locked -p xtask -- coverage --candidate` uses Git and rustc to add the base revision, dirty flag, selected source and lockfile SHA-256, compiler host and locally declared feature closures. See [the execution snapshot](local-candidate.json). The input set includes tracked and non-ignored Rust, SQL, Cargo manifests and UI source/bundles under the workspace crates, binaries and Usenet worker, plus the root manifests, Dockerfile, Compose definitions, UI build script and Rust packaging helpers. It deliberately excludes instance data, private configuration, external helper binaries and generated target directories. A matching input digest identifies a source snapshot only. It cannot replace an image digest, build attestation, effective runtime configuration, output checks or proof of deployment.
