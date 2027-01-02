# Mycelium M0 · Local baseline and failure checks

M0 answers a narrow question. Can the test rig see lost reads, a short-lived second copy and a private field in a tracker request? It runs the current binaries on generated files and loopback connections. A pass lets engineering compare later changes on the same fixtures. **Production remains on hold.** Keep `[modules].swarm = false` and leave existing jobs with their owners.

## Run the checks

Use a local macOS or Linux filesystem, Python 3.9 or later with assertions enabled, Git, the repository toolchain and `~/bin/cargo-turn`. Populate the locked dependency cache before an offline run. The local services need private Unix sockets and loopback TCP. Run from the repository root as the test account.

```sh
umask 077
export CARGO_TARGET_DIR="$PWD/target/mycelium-m0"
reports="$(mktemp -d)"
python3 -B -m unittest discover -s scripts -p 'test_mycelium_m0.py' -v
python3 -B scripts/verify_mycelium_m0.py --report "$reports/smoke.json"
python3 -B scripts/verify_mycelium_m0.py --suite extended --report "$reports/extended.json"
```

Omit `--report` for JSON on stdout. The [driver](../../scripts/verify_mycelium_m0.py) creates a new 0600 file and refuses to replace an earlier report. It builds offline and uses Cargo’s reported executable paths.

**Reserve the target directory for one run at a time.** The driver defaults to `target/mycelium-m0` in this worktree and respects an explicit `CARGO_TARGET_DIR`. Rust integration tests can replace a service executable with a different build, even while the old process keeps running. Smoke builds the four services after its Rust tests. Each service scenario checks the executable hashes again. If the report says `executables_changed`, finish other builds in that directory and rerun the affected suite with a fresh report name.

| Suite | Cases | Conditions |
|---|---|---|
| Smoke | Migration and recovery, storage ownership, economy, the three observer controls, standalone services, season restart, exact pack reuse and the conflicting ninth episode | Runs on pull requests and pushes to main in the [M0 workflow](../../.github/workflows/mycelium.yml). The storage and economy suites must each run at least one test with no ignored cases. Every named migration test must pass. |
| Extended | Standalone renewal, two 70-second storage outages, governance rotation, shorter-file protection, direct and integrated handoff, same-lease measurement, wallet renewal and received-season corrections | Weekly on Tuesday at 06:17 UTC and by manual dispatch. Start with more than an hour left in the UTC day. Uses the five local executables and their matching test helpers. Allow the real service timers to run. |

The hosted Ubuntu job installs a runner-local build turnstile when missing. After the selected suite builds the binaries, the workflow runs all Mycelium Python tests, including the member panel against that build of `myceliumd`. A skipped test fails that step. The workflow retains only the suite summary as an artifact for 14 days. Check the entire job result as well as the report. The repository owner controls required checks.

Each report covers **only the named suite**. Check the exit status, `ok`, every `cases.*.status`, revision, dirty flag, platform and executable digests. Compare `source.drivers_sha256` across suites to ensure the same harness ran. A failure stops that run and marks later cases `skipped`. Missing, failed, skipped or interrupted results block qualification. Compare a clean revision and the same executable set before making release claims. Repeat timing-sensitive failures in isolation. Keep private fixture state, paths, tracker data, local identities and raw logs out of published evidence.

### Local rehearsal on 2027-01-02 UTC

The [redacted reports](mycelium-local-m0.json) cover the macOS arm64 worktree based on `6cc61fe` with uncommitted M0 changes. **All eight smoke cases and all nine extended cases passed** on the final run. The driver digest and all four shared service hashes matched. The smoke run included nine migration and recovery tests, 39 storage tests and 11 economy tests. The exact pack received 393,512 bytes for eight episodes. The preview with the conflicting ninth episode received zero. Both handoff paths replayed zero film and season bytes.

Standalone renewal timed out once and passed in isolation. The relay [reserves a request before rechecking the bundle](../../crates/monarr-swarm/src/bin/mycelium-renewald/service.rs#L252). Rotating on reservation alone could replace the bundle before delivery. The [fixture](../../scripts/verify_mycelium_renewal.py) now waits for the member to observe revision zero with transport ready. It passed twice in isolation and again in the extended suite. The production relay and renewal policy are unchanged.

Both original jobs served fresh reads. The observer caught one transient duplicate, one service-side interruption and one deliberately added private field per tracker. Two additional runs suppressed periodic events and then all tracker observations. Both failed as required. The account could still write directly to the file. Host-wide writer exclusion, hosted Linux execution and live qualification remain open.

An overlapping Rust integration build replaced two service binaries during a storage outage. The verifier rejected that run at the executable hash check and marked the remaining cases skipped. The rerun used the same target exclusively for M0. The Python suite passed 123 tests with one Linux-only inotify check skipped. The separate swarm library and live-transfer test command passed 228 tests with six ignored.

## Workload and limits

The [independent baseline](../../scripts/mycelium_baseline.py) uses one fresh local temporary pool, one 49,189-byte generated file, two distinct private torrents, two loopback trackers and two persistent peer connections. A single broker adopts the file with writes disabled. The two jobs must refer to the same object. There is no new payload allocation or spending budget in this read-only exercise. The separate copy control and the other transfer fixtures have their own disposable roots.

- **Before attaching clients**, measure from each seed request to the first verified 16 KiB block. With both jobs active, read the whole file three times per job, including the 37-byte tail. Record the median and maximum request latency, elapsed time and verified bytes per second.
- **During attachment**, request a piece from each job every quarter second. Require fresh reads after startup of each client and after inventory. A checkpoint expires after 14 seconds. Never use an earlier success for a later checkpoint.
- **With both clients attached**, repeat the three complete reads per job. Require started, periodic and acknowledged stopped tracker events with matching totals. The separate interruption test runs after the clean interval.
- **For comparison**, use the platform, architecture, CPU count, filesystem block size and available capacity in the report. These are warm-cache, single-host observations. They provide no cold-cache, multi-machine, continuous-uptime or production throughput guarantee.

| Negative control | Independent observation required |
|---|---|
| Create a second file with identical bytes and remove it between end scans | The [pool auditor](../../scripts/audit_mycelium_pool.py) observes two physical files during the control, then the original alone. A kqueue or inotify watch must also see the transient change. |
| Stop one original job through MonarrBT after the clean interval | With both observer sockets still open, the stopped job must fail the next read with a connection error or EOF. A new, byte-verified block must still arrive on the other connection. Timeouts and unrelated errors fail the test. |
| Insert a synthetic private profile field into a copy of the first observed announce on each route | The receiver must reject both copies and accept the real requests. It checks the peer ID against the client version, verifies the requested peer count for each event and requires distinct tracker origins, peer IDs and listener ports. Missing events, duplicate headers and incomplete observations fail the run. The report retains only counts and flags for tracker traffic. |

The watches cover the fixture pool, library, marker and original file. They cannot establish system-wide absence of writes, clones, open unlinked files, bind mounts, snapshot copies or temporary data elsewhere. The HTTP observer sees requests received by the two test trackers. It cannot certify all outbound traffic. Broader tracing and storage authority tests remain required by the [storage verification plan](../design/torrent-storage-verification.md#measure-the-entire-operation).

## Owners and inventory

The inspector reads service status, file metadata and the generated configuration. It checks private ownership, directory and file modes, the local device, active and pending jobs, external client settings, profile capabilities, broker bindings and writer counts. It compares identifiers locally and emits counts and flags. No live installation is discovered or modified.

| Route | Current owner and evidence | Hold outside the fixture |
|---|---|---|
| Profile, catalog, binding journal and private handoff | [myceliumd](../../crates/monarr-swarm/src/bin/myceliumd/local.rs) owns the profile. Check local-only authority and a shared pool before and after the household joins. | Embedded and standalone owners must never share a live profile. Check actual enrollments, renewal, grants, expiry and recovery separately. |
| Broker, root marker and payload | [monarr-storaged](../../crates/monarr-storage/src/payload) reports one object, two bindings and zero writers. Check the independent file identity and peer bytes. | The fixture account may still be able to write directly. `host_writer_exclusion_verified` remains false. Inventory every account, mount alias, external writer and outstanding handle before qualifying a writable pool. |
| Original jobs, tracker sessions and pins | [MonarrBT](../../crates/monarr-bt/src/bin/monarrbt) owns the two sessions. The independent endpoints verify requests, acknowledgements and pieces. | A loopback response supplies no live tracker credit. Verify permissions, stopped jobs, retry state and obligations per actual client. |
| Library, imports and alternate transfer routes | [Monarr](../../bin/monarr/src/ecosystem.rs) is a client. Embedded swarm, native downloads and external downloads are disabled in the fixture. The separate season tests exercise import, restart and retry. | Reconcile [other clients, import, cross-seed, archive, removal and cache routes](../design/torrent-storage-verification.md#change-map), retained partials and pending receipts before enrollment. An unavailable owner remains unknown. |
| Issuance, renewal, witnesses and spending | The extended suite uses a temporary relay and synthetic authorities. It checks handoff and practice accounting. | Record actual policy owners, quotas, commitments, correction state and funding separately. No production spending, trust or publication capability follows from these checks. |

## Recovery and advancement

QA owns the test workload and the evidence. The operations lead owns rollback. On failure, stop the affected experiment, leave incumbent jobs and payloads in place, keep new allocations and activation disabled, and reproduce the fault before retrying. The driver tears down only its own disposable processes and directories. A live trial needs a named operator and compatible rollback set before it starts.

The [metadata recovery test](../../crates/monarr-swarm/src/tests/migration_recovery.rs) exercises v5 → v6, interruption, retry and an independent restore. The [original migration fixture](../../crates/monarr-swarm/src/tests.rs#L537) retains the v4 → v5 and v4 → current paths. The selected tests also cover dirty WAL recovery, backup failure, broker reservations, mailbox privacy and catalog identity. The current [schema versions](../../crates/monarr-swarm/src/db.rs#L25) are 8 and 1. Never restore an old identity or journal over an active owner.

The [real UTC rollover](../MYCELIUM_LOCAL_SERVICES.md#hand-a-film-and-season-to-a-third-member), independent hosts, signed packages, a full host inventory, the 25-node fault run and the 24-hour soak remain separate. Use the [master plan](../design/mycelium_production_master_plan.md#8-production-decision-and-rollback) and [live acceptance sequence](mycelium-qualification.md#live-acceptance-in-order) for those gates.
