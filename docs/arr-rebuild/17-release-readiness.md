# Phase 17 · Qualify a reproducible installation and restore

[Phase index](README.md#delivery-sequence) · [Remaining work](#remaining-work) · [Recorded checks](#recorded-checks) · [December evidence](evidence/p17-candidate-2026-12-13.md)

**Can a second installation restore the exact package, protected credentials and library state within the agreed limits?**

Depends on P00–P02 and the capability phases in the candidate · Runtime, storage and packaging maintainers

A healthy process proves very little about whether a particular job can run. Qualify a specific build, configuration, dependency set and filesystem. A limited installation may be useful while whole-stack parity stays open. Run the checks below incrementally when a dependency changes and assemble existing valid evidence at this gate.

See [current runtime requirements](../RUST_CONSOLIDATION.md#software-needed-by-feature) before reproducing an older comparison with external tools.

## Execution sequence

[Delivery plan](DELIVERY.md) · R01 admission, R09 browser, R10 packaging and R11 qualification. A release claim belongs to a particular installation. A daemon that starts might still lack the worker, permission or storage semantics required for its first job. Begin A and restore design with P00. Admit the installation only after testing its selected paths.

**Next check.** Use the [release and rollback review](../MONARR_RELIABILITY_PLAN.md#release-and-rollout) to select the version pair. Start installation checks only after P00-D. Keep release, deployment and production changes outside this plan.

## Remaining work

1. **P17-A · Define success before measuring.** Identify required workflows, accepted clients, real data sizes, mounted roots, permissions, provider obligations, credential sources and schedules. Agree maximum data loss, recovery time, resource limits, response latency and playback tolerances. [Fixture profiles](../../scripts/verify_installation_profile.py) cannot supply these values.
2. **P17-B · Verify the deliverable.** Pin daemon, workers, UI and Wasm hashes, lockfile, enabled features and helpers. Check the minimal and selected profiles locally. Exercise the packaged upgrade from a populated prior schema through the current migrations, prefix routing, service identity, writable paths, vault rotation and denied requests. Compare actual startup bytes against the existing cap.
3. **P17-C · Restore independently.** Recover the [offline snapshot](../../scripts/verify_offline_snapshot.py) with original state inaccessible. Include configuration, protected key material, active database, matched files, queue identities, pending work, approved schedules and held deliveries. Verify integrity and foreign keys, identities, permissions and two clean starts before allowing disposable effects. Measure recovery with representative storage.
4. **P17-D · Compare matched workloads.** Alternate baseline and candidate cold and warm trials. Include active repair, encoding, playback, pending notifications, scans, tracker deadlines and cancellation. Record tail latency, memory, disk, network, hardware fallback, queue depth and released permits. Tie each threshold to the selected site. Synthetic timings establish method only.
5. **P17-E · Issue a decision.** Join the [observed inventory](../../scripts/verify_observed_installation.py), task results, package digests, restore report, performance budgets and exceptions. Explicitly list every missing or stale dependency and its effect. Select retain, blocked, shadow-only or ready for an isolated rehearsal per instance.

**Exit.** Only a matched and recoverable instance may proceed to P18-C on a copy. A failure preserves the prior artifacts and configuration. An unknown caller, unmeasured limit or failed restore holds that instance.

### Recorded checks

| Task | Recorded evidence · 12–13 Dec 2026 | Action | Exit proof |
|---|---|---|---|
| P17-A | **[Partial](evidence/execution-2026-12-12.md#restored-routing-and-installation-checks)** · Fourteen profile scenarios isolated dependent failures. Verify the actual installation’s versions, clients and resource limits. | Turn P00's scope into an installation manifest. For each required workflow specify the build and feature flags, module toggles, helper versions, image and UI digests, service accounts, scheduler and fallback policy. Identify each mount by role. Agree tolerable interruption, data loss and workload budgets before testing. | A disabled helper blocks exactly its dependents. No silent fallback earns native credit. The original and candidate can be compared under the same limits. |
| P17-B | **[Partial](evidence/execution-2026-12-12.md#local-installation-and-credential-recovery)** · The 25-stage restart rehearsal covered prefix routing, stored credential rotation and revocation. A schema 45 upgrade passed separately. A packaged upgrade remains. | Use the [packager](../../bin/xtask/src/bundle.rs) and the profile matrix below. Verify the served bytes, browser behavior, ingress prefix, CLI, MCP, session revocation, vault rotation and one scheduler per effect. Compare clean install with a populated upgrade. | Startup assets stay within 1 MiB compressed. Unsupported profiles report missing capabilities. A denied actor and an expired secret produce zero writes. No unexpected timer starts after upgrade. |
| P17-C | **[Partial](evidence/execution-2026-12-12.md#changed-input-on-cold-return)** · Changing a seed between boots preserved verified files, tracker state and two held notifications. Active schedules and recovery budgets remain open. | Rehearse independent restore with a pending job, committed file, paused input, staged move, live claim and uncertain delivery. Interrupt backup and try an invalid vault key before using the verified copy. Replace a media mount under load. | Failed attempts leave the original untouched. The restored copy passes database integrity and foreign-key checks, file digests, owner and hold comparisons. Resuming creates no duplicate acceptance. Measure elapsed recovery and actual loss. If the service uses remote media, verify storage recovery on a disposable mount of the intended type. |
| P17-D | **[Partial](evidence/execution-2026-12-12.md#pilot-and-installation-checks)** · Three alternating local pairs measured fresh and reopened databases. Matched services, playback pressure, device measurements and budgets remain. | Alternate matched cold and warm trials across original and candidate. Combine playback, capture, checking, downloads, peak repair and cancellation. Record helper costs, delays and leaked resources using the [performance protocol](../RUST_CONSOLIDATION.md#performance-qualification). | Report sample counts and spread, missed deadlines, queue recovery and verified throughput. Missing measurements and budget violations block only the affected claims. |
| P17-E | **[Partial](evidence/execution-2026-12-12.md#installation-decisions-remain-local)** · The local report can express retention and a shadow-only recommendation. No real installation has the required scope, budgets and recovery evidence. | Assemble the exact P00-D scope, applicable service results, dependency graph and B–D evidence. Refresh only stale inputs. | Deliver a redacted release decision per instance, including blocked capabilities and the tested return point for P18. No image publication or change to a live host. |

B and C can use independent disposable copies. Repeat D on the intended topology before E. On failure isolate the candidate and preserve every unresolved effect.

**Current restore boundary.** The [five outbound trials](evidence/delivery-2026-12-12.md#five-outbound-routes) played media after ten private database restores. The [backup comparison](evidence/backup-replay-2026-12-12.md) then tested both compatibility routes without relying on a saved profile. Both require separate configuration and leave a copied command in `started`. Preserve these failures until an independent restore passes. No recovery time has been established for an installation.

**Earlier build evidence.** The [consolidation run](../RUST_CONSOLIDATION.md#initial-verification-record) qualified a specific musl worker binary in an isolated Alpine container. The test included repair, restart, output comparison and rejection of unrecoverable input. Keep the helper memory ceiling and verify the allocator setting remains helper-scoped. Qualify the [Debian worker image](../../Dockerfile) and daemon together with private scratch, actual identities, socket recovery, no library mount in the worker and no worker network. Compose rendering alone cannot satisfy this case.

The [Phase 9 build](../RUST_CONSOLIDATION.md#reference-comparisons-on-the-final-build) subsequently passed two [isolated NAS layouts](../RUST_CONSOLIDATION.md#nas-repair-and-playback) with co-located and separate workers. The two generated movie imports kept their IDs and original bytes. Playback continued while a separate worker was suspended. Completion survived restart without new article requests. The earlier binary reopened completed imports in the shared layout. Retain the exact profile, image and scope for this result. The first-segment observations are single runs. Qualify the final deployment topology, live account limits, sustained mixed load, hardware acceleration and timed handback separately.

The [second run](../RUST_CONSOLIDATION.md#second-verification-record) exercised the HTTP interfaces, ZIP64, FLAC and tuner recovery locally on macOS. Shutdown now releases registry references and avoids cycles through Guardian and Racer. Both restart workflows reopened SQLite with exclusive locking, WAL and full synchronization preserved. Confirm clean release in the selected Linux build under active load and abrupt interruption. Require restart with the existing locking and durability settings intact.

Use the [performance protocol](../RUST_CONSOLIDATION.md#performance-qualification) for matched cold, warm and mixed-load comparisons. Include live playback, tracker deadlines, cancellation, a full download queue and recovery under pressure. Include a peer verifying a large media set while another job requests cancellation. Measure verification throughput and queue delay. Report remaining external processes and peak resources across the group. Workstream 10 owns [Rust comparison tooling](../../bin/xtask/src/main.rs), [CSS packaging](../../scripts/monarr_css.rs), [JavaScript and shader processing](../../scripts/monarr_js.rs), [Wasm import rewriting](../../scripts/monarr_wasm.rs) and future verification ports. Keep existing checks until the new tools agree on success and failure cases.

### UI packaging evidence

The [latest bundle measurement](evidence/execution-2026-12-12.md#startup-assets-on-13-december) was 1,046,501 compressed bytes at startup against 1,048,576. It triggered the advisory warning. The on-demand module used 26,805 of 65,536 bytes. The [browser and MCP checks](evidence/delivery-2026-12-12.md#browser-and-mcp-controls) covered retry, identity checks and replay. Clean install, upgrade and session rotation still need served-asset comparisons.

The [third run](../RUST_CONSOLIDATION.md#phase-3-verification-record) verified the packaging port against cached files. [Rust xtask](../../bin/xtask/src/main.rs) now handles bundle, probe and coverage checks, [change-scoped verification and recovery exercises](../../bin/xtask/src/verify.rs). Keep those gates local. Python remains a reference for inventory comparison. The [build script](../../scripts/build_ui_wasm.sh) invokes Cargo, wasm-bindgen and Binaryen. P15 owns browser behavior. Consolidation workstream 9 owns the remaining globe rendering and player controls.

These inputs were recorded separately during the third handoff. The [current Rust manifest](../../bin/xtask/src/coverage.rs) includes the UI lockfile and three binary maps. Preserve the historical values below for comparison and capture the aggregate for each actual candidate.

| Input at the third handoff | SHA-256 |
|---|---|
| `crates/monarr-ui/Cargo.lock` | `3a4ebc130b9c58f323857cd8d56bbe76f5725dac8ffd94681eae37049247394d` |
| `crates/monarr-web/src/ui/world_land.bin` | `6299c934d14cbd70047dd0c91c6b763cc96d4170880a6cfdc62783ef6dd88569` |
| `crates/monarr-web/src/ui/world_borders.bin` | `0f485a7f74b99bb0920c930245cd1e399aac713302736db2e968dd0998e61079` |
| `crates/monarr-web/src/ui/world_fiber.bin` | `ff68f593cf658420cd00b71f9234b39972e216a9115b74443bc0741cad543eed` |

## 17.1 · Identify the binary and required services

Resolve the [feature graph](../../bin/monarr/Cargo.toml), [configuration](../../monarr.example.toml), [bootstrap](../../bin/monarr/src/runtime/bootstrap.rs) and [image](../../Dockerfile) into the P00 inventory. Record commit plus dirty source digest where applicable, lockfile, compiler, feature set, target architecture, image digest, database schema, helper versions, redacted config hash and mount roles. Check each enabled module has a real worker and each disabled module lacks writers.

| Candidate | Required observation |
|---|---|
| Default `full` | Usenet code present. Disabled queues and modules remain inactive. Required dependencies reported separately from optional integrations. |
| `nas-mediacenter` | No implicit Usenet. Check the requested additions explicitly. Compare the previously exercised `nas-mediacenter,usenet,mediaserver,transcode` profile when relevant. |
| `arr-ecosystem` alone | The limited profile must compile and accurately report absent primary managers and transport. Never infer whole-stack readiness from this profile. |
| Minimal or new domain build | Test omission and inclusion of changed features, web and MCP disabled states, dependency closure and config errors. Verify that TV and movie builds pulling in BT code can run with BT polling off. |

Use the existing shared Cargo target cache. Batch packages for the same feature set. Run separate feature checks where [Cargo feature unification](https://doc.rust-lang.org/cargo/reference/features.html) would mask an omission. Prefer locked focused checks. Reuse prior passing results for unchanged inputs. Only build the release artifact when qualifying that candidate. Reuse [BuildKit caches](https://docs.docker.com/build/cache/optimize/) and an already qualified compatible binary for container iterations. Keep verification local.

## 17.2 · Verify the deployment contract

1. Compare [base Compose](../../docker-compose.yml) and [the optional worker](../../docker-compose.usenet.yml). Render with disposable values and run `docker compose -f docker-compose.yml -f docker-compose.usenet.yml config -q` when the worker is selected. Simulate a missing socket, wrong user, unwritable scratch, isolation failure and restart. A [healthy startup dependency](https://docs.docker.com/compose/how-tos/startup-order/) still needs a runtime failure test.
2. Confirm same-host SQLite storage, exclusive writer and a durable configuration directory. Keep the database off network shares per [SQLite WAL constraints](https://www.sqlite.org/wal.html). Test remote media mounts separately. Check ownership, case behavior, directory sync, link counts, rename capabilities, cross-device fallback policy, available bytes, inode limits, scratch bounds, mount replacement and concurrent seeding. Missing storage must suspend writers before any path recreation.
3. Run [native media checks](../NATIVE_MEDIA.md) and archive and PAR2 checks with generated fixtures. Exercise installed compatibility tools, selected media providers and the [FFmpeg comparison](../MEDIA_BENCHMARK.md) separately. Verify thread, connection, disk and memory budgets under simultaneous download, extraction, DVR and playback. Measure queue age, p95 actor wait, search latency, startup recovery, peak scratch and stream interruptions. Set target budgets from the current host and workload before the run. A failed budget is an explicit blocker for that workload.
4. Test [web routes](../../crates/monarr-web/src/lib.rs), CLI socket, proxy prefixes, [MCP](../MCP_AND_API_AGENT_GUIDE.md), health probes, permission denial, session expiry, webhook validation and credential rotation. Exercise the loopback media exception through the real proxy topology. Ensure no unauthorized access on any supported path. Protect config, vault and bootstrap tokens. Verify log and export redaction. An occupied port must exit before announcing readiness.
5. Keep the [1 MiB startup limit](../../scripts/build_ui_wasm.sh), 900 KiB advisory threshold and separate 65,536-byte on-demand limit. Compare the [current measurement](#ui-packaging-evidence) with the historical [Phase 9](../RUST_CONSOLIDATION.md#other-compatibility-checks) and [P06 retry UI](evidence/remote-queues.md#browser-and-mcp-clients) results only for equivalent profiles. Qualify a fresh locked build using the shared cache, record tool versions and compare hashes with the served assets. Check HTML, the lazy player and globe data separately from that gate. Reclaim space and defer optional views before adding domain screens. Validate keyboard navigation, accessible holds and previews, playback seek and narrow layouts. Use `--use-mock-keychain` and `--password-store=basic` for direct headless Chromium on macOS.

## 17.3 · Prove recovery before promotion

Exercise a clean install, an upgrade from a populated legacy snapshot, an interruption after one successful import and a restore into another isolated directory. Use a consistent [SQLite backup](https://www.sqlite.org/backup.html) plus configuration, vault material, effect journal, path mappings and a coordinated file snapshot. Test restoration with writers fenced. Verify integrity and foreign keys separately, sample byte digests, resolve all outstanding attempts against the test clients and play an imported file. A wrong key must fail without replacing it. Measure recovery time and any divergence against the agreed recovery targets.

The [existing validation record](../USENET_AND_RUNTIME_PLAN.md#implementation-and-validation) covers valuable Linux AMD64, FFmpeg, restored playback, PAR2 and local client smoke results. Preserve that evidence. Other architectures, compressed RAR5, hardware acceleration, provider acquisition and real target conditions require distinct qualification if claimed.

## Exit and rollback

Produce a redacted installation manifest, per-capability health evidence, before/after resource measurements, restore transcript and outstanding failures. No accepted job may disappear. No unverified route may be selected automatically. Admit only verified capabilities to [P18](18-cutover.md). On failure keep the prior installation active, isolate the candidate and reconcile outstanding effects before reverting any schema or file changes. No publishing, hosted checks or target changes are part of this plan.
