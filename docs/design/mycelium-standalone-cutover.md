# Mycelium installation, migration and release qualification

Companion to the [standalone implementation plan](mycelium-standalone-plan.md) · Source baseline `a8dda7f` · Design and disposable tests only

**Release rule.** Installing, pairing, upgrading or removing an application must never move payload, create a second physical instance, interrupt an existing cross-seed, duplicate a private identity or reopen a legacy write path. If any step depends on an unsafe handoff, defer that step and show the incumbent owner. The current [production hold](../../README.md#L93) stays in place. Only the baseline commands below describe work already run.

## 1. Confirm the baseline

**Current check.** The measurements below describe the historical `a8dda7f` baseline. Run the [M0 checks](../operations/mycelium-m0.md) on the candidate build. The current [migration test](../../crates/monarr-swarm/src/tests.rs#L537) opens v5 explicitly and separately upgrades v4 to the current schema. [Recovery coverage](../../crates/monarr-swarm/src/tests/migration_recovery.rs) now checks an interrupted v5 → v6 upgrade and metadata-only restore. Live installation and identity handoff remain separate gates.

At `a8dda7f`, the workspace contained `monarr-swarm`, `monarr-bt` and an offline root tool. The UI built separately. The embedded CLI started a Monarr runtime and required exclusive access. The [standalone services](../MYCELIUM_LOCAL_SERVICES.md) now have separate local exercises.

Run from the worktree root with the repository's Rust turnstile. Use separate build targets for different worktrees. Loopback sockets are needed for the isolated fixtures.

```sh
~/bin/cargo-turn tree --locked --offline -p monarr-swarm --edges normal --prefix none
~/bin/cargo-turn tree --locked --offline -p monarr-swarm --edges normal --invert monarr-db --depth 3
~/bin/cargo-turn tree --locked --offline -p monarr-swarm --edges normal --invert monarr-kernel --depth 3
~/bin/cargo-turn tree --locked --offline -p monarr-swarm --edges features --invert monarr-bt --depth 2
~/bin/cargo-turn test --locked --offline -p monarr-swarm --lib --test swarm_live_transfer_e2e --no-fail-fast
~/bin/cargo-turn test --locked --offline -p monarr-swarm --lib -- tests::premigration_backup_snapshot_created_on_upgrade --exact
```

| Measured result | Meaning for the extraction |
|---|---|
| 12 distinct `monarr-*` packages in the normal tree including `monarr-swarm`. `monarr-db` also arrives through storage and BT. `monarr-kernel` also arrives through BT. No public-discovery feature appeared in this private tree. | Track transitive paths and file opens separately. This dependency shape does not establish that the database is accessed at runtime. |
| 51 of 52 library tests passed with loopback available, including disabled mode, exclusive WAL crash recovery, isolation, restart of repair receipts, CAPMail and ledger checks. One failure reproduced alone. | The migration failure blocked qualification at that revision. Keep these fixtures and rerun the current checks on each candidate. |
| All four [authenticated loopback transfer tests](../../crates/monarr-swarm/tests/swarm_live_transfer_e2e.rs#L159) passed, covering transfer and receipts, partial-peer fallback, stalled peer cancellation and incomplete final files. | Extend to separately installed processes. Existing tests permit legacy staging and cannot prove zero temporary copies or cross-seed continuity. |

**Historical failure and regression checklist.** The original test opened the default database after v4 and expected 5 when the schema had reached 6. The migrator names snapshots by destination version. Keep the explicit version steps below as the [schema](../../crates/monarr-swarm/src/db.rs#L25) advances.

- Preserve a targeted v4 → v5 step using the existing explicit migration helper. Assert the original generation, verified-map behavior, the v4 snapshot, file permissions and integrity.
- Add a v5 → v6 step. Check [`submission_marker`](../../crates/monarr-swarm/src/db.rs#L997), legacy nulls, previous generations, request and lease rows and a valid `pre-v6` snapshot containing v5.
- Add a separate direct v4 → current case. Check the target-named snapshot contains v4, all intermediate migrations ran, the database reopens without another migration, and a newer unsupported schema is refused. Rehearse restore on disposable metadata. Include old, current, dirty-WAL and interrupted-backup fixtures.
- A stale assertion does not establish data loss. It also leaves later assertions untested. Resolve and rerun before trusting an installer with an enrolled identity.

## 2. Package an independent application

**Proposed first target.** Linux on a qualified local filesystem, with native service packages first and a separate container qualification. Validate on macOS and Windows before enabling protected writes there. This ordering limits the initial permission and mount combinations. Publish a support matrix for actual releases. Existing supported readers and original clients stay under their current owners.

| Artifact | Contents and responsibility |
|---|---|
| Mycelium application | `myceliumd`, `mycelium` CLI, versioned web assets, example configuration, local setup, profile inspection, export of redacted diagnostics and metadata recovery guide. Include the strict MonarrBT library. No general torrent process, full Monarr bootstrap, production swarm credentials or root authority. |
| Shared storage package | `monarr-storaged`, its own service account, service definition, protected registry, storage diagnostics and minimum compatible reader and writer manifest. Every product installer can provision the same package. Exactly one installed owner per pool. |
| Optional integrations | Monarr connector plus shared UI panel, MonarrBT inspector and storage client. Ship each inside its product's own artifact. Keep all private runtime keys and job ownership in Mycelium. |
| Build and release | Add separate targets alongside [current release packaging](../../.github/workflows/release.yml#L105) and [container entrypoint](../../Dockerfile#L287). Version and verify each binary, image and UI digest. Include checksums, per-artifact dependency inventory, signed provenance, migration ranges, rollback floor, clean-install smoke test and signed compatibility manifest. Keep existing stripped builds and [module gates](../../scripts/release/module_gate.py#L66) intact. |

A single installer resolves compatible components under an exclusive host-install lock. Discover the protected service registration by owner identity and enrolled volumes. Validate the installed version and permitted range for **every** attached consumer before changing anything. Reuse an existing compatible service even when another installer originally supplied it. If incompatible, install only an inert client or stage a compatible upgrade. No side-by-side writable broker, socket replacement, surprise restart or private fallback. Persist consumer registrations and pending upgrade status outside app directories. Reconcile against live references after crashes. A registration count alone never permits teardown.

**Proposed native layout**

| Area | Visibility |
|---|---|
| `/etc/mycelium/mycelium.toml` | Administrator settings and opaque references. No embedded tokens. |
| `/var/lib/mycelium/profiles/<id>/` | Profile-owned private DBs, sealed vault, metainfo, grants and owner-to-locator mapping. Distinct from payload. Legacy locations may remain in place through a mapped state root. |
| `/var/lib/monarr-storage/` | Storage-owned installation identity, `payload.db`, protected registration and root registry. No product can open it as a client. |
| `/run/mycelium/<id>/control.sock` and `/run/monarr-storage/control.sock` | Separate restricted local endpoints. Map product-specific principals and scopes. Loss of a socket does not release an owner. |
| Existing data volumes | Preserve names and filesystem identity. The broker owns protected mutations. Existing readers see only approved objects and must keep serving. |

Use service supervision independent of sign-in where continuous seeding was chosen. [Syncthing documents the distinction](https://docs.syncthing.net/users/autostart.html) between user and system service lifetimes. With [systemd readiness notification](https://www.freedesktop.org/software/systemd/man/latest/systemd.service.html), signal process readiness after safe local recovery. Report unavailable capabilities separately. Avoid stop propagation from a web frontend to a serving process. Test shutdown order, logout, mounted-volume delay, reboot, failed activation and partial upgrades.

For containers provide one managed storage service per host with stable private state. A second Compose project must attach to that service. Mount its authenticated socket into permitted clients, never its database or the Docker socket. Prevent payload writes from application and client containers, including submounts. [Docker's recursive read-only behavior](https://docs.docker.com/engine/storage/bind-mounts/#recursive-mounts) depends on host support. Test each effective mount from the client namespace. [Cross-seed documents mount-sensitive links](https://www.cross-seed.org/docs/tutorials/linking). Use a common verified mount for link operations inside the broker. [Compose readiness](https://docs.docker.com/compose/how-tos/startup-order/) can order startup, but owner and permission checks still run on every reconnect. Remote NAS, mixed native and container ownership, or a separately mounted pool from another host remain observation-only until exclusivity and durability are demonstrable.

## 3. Fresh installation and coexistence

1. **Discover.** Lock installer state. Detect active Monarr owners, storage service, enrolled roots, supported filesystems, offline mounts, overlapping namespaces and managed external clients. Never initialize over an unknown existing profile or restore state as an empty pool. Inspect through the active owner. A stopped legacy profile with ambiguous ownership remains untouched.
2. **Provision.** Reuse or install the shared package. Enroll the complete managed scope. Capture read-only inventory and classify as observed, eligible for verified reads, eligible for verified writes or held. Require proof for each capability. Existing duplicates remain a visible conflict. The installer cannot delete or consolidate them.
3. **Configure.** Create a fresh private profile only on an explicit new enrollment. Set a local administrator, verify invitation, membership, signing key, lease, epoch and network restrictions. Test catalog permission independently of transport. Confirm storage limits, peer exposure and sharing choices. Skip unrelated Monarr setup.
4. **Pair.** Show the selected profile, service identity, integration permissions, search and automation impact. Save only accepted settings. Issue a scoped grant and start a cursor from a scoped snapshot. Unpaired Monarr or MonarrBT remains functional on its own.
5. **Observe.** Offer an existing-file match before any acquisition. Show actual reuse, unmet bytes, pending claims, pinned storage and any unsupported path. Keep historical sources and tracker metadata private.

If an existing Monarr runtime owns a profile, the standalone shell can attach through a compatible authenticated bridge **only for capabilities actually supported**. Legacy versions without a safe bridge remain the sole owner. Running the new installer never opens their databases. Offer separate setup on a genuinely independent scope only when it cannot duplicate an existing identity or bypass shared storage.

## 4. Rehearse ownership transfer

There are two independent transfers of authority. Storage enrollment controls file mutations. Profile migration controls one private identity, its databases and peer sessions. Either can remain pending while the existing owner serves. Run the following sequence on a disposable installation before offering the migration to any operator.

### Preflight without mutation

Use a status call to a running compatible owner or a dedicated offline inspection helper after exclusive access is proven. Never open the same live exclusive SQLite databases from another runtime. Avoid creation, migration, permission changes, recovery, secrets import, worker startup, publishing and payload operations. [SQLite's immutable flag](https://www.sqlite.org/uri.html) skips locking and change detection. It is unsafe for a changing source. If an offline DB needs journal recovery, hand it back to the authorized owner for a separately recorded recovery before inspection.

Record the proposed owner, profile and pool generations, schema/application IDs, enrollment and governance versions, active sessions, pending network commitments, job generations, submission markers, outstanding stops, queue duties, file pins, aliases, offline volumes, current source restrictions and consent. Compare actual file identity through the owner. Never include these private details in general diagnostics.

Classify each installation before taking a lock for handoff.

| Observation | Safe action |
|---|---|
| A legacy private job or sole active reader would lose service | Remain attached to the incumbent where supported. Defer the handoff indefinitely if necessary. No forced drain, automatic stop, takeover on timeout or second live identity. |
| Existing external seeder serves independently and the new binding can be read-only | Keep it running. Verify service while adopting the existing file by reference. Decline the binding if isolation requires disrupting it. |
| Legacy `.parts`, duplicate materialized files, uncertain boundary data or incomplete writes | Keep the old claims pinned. Do not assemble, redownload or delete. A proven single incomplete object can be adopted in place after fencing and recheck. Otherwise defer that migration. |
| Existing copies on different physical objects, unknown mount or unrestricted writer | Record the conflict and hold affected new work. No automatic cleanup. A person can resolve the pre-existing condition outside the installer under separate review. |
| Incompatible peer policy, unresolved grants, custom key reference, pending ledger ambiguity or missing vault | Preserve current state. Resolve the specific authority before enabling the affected capability. Never replace the identity to get past the check. |

### Durable handoff

Persist a restricted handoff record outside both application directories. Include operation, source and destination installation IDs, profile reference, expected old and new generations, storage epoch, metadata snapshot IDs, validated configuration digest and phase. Advance phases by compare-and-set. Require both launchers, scheduled tasks, maintenance tools and the OS service policy to honor the owner fence. An unpatched executable with residual write or signing access blocks cutover.

| Phase | Action and barrier | Crash or refusal |
|---|---|---|
| `planned` | Obtain operator approval for the specific change. Recheck preflight, deploy launcher guards and validate the inactive new package. Legacy remains sole owner. | Discard an unused plan. No runtime change. |
| `quiescent` | Admit no new private jobs through any entry point while checking the agreed idle boundary. Wait for old writes, listeners, authenticated peer work, callback tasks, pending announcements and commitments to be safely resolved. Join and close the old owner only where continuity is proven. | If obligations would be interrupted, cancel the handoff before shutdown. Never stop unrelated Monarr or tracker jobs. |
| `fenced` | Hold the exclusive profile lock and deny old service activation. Recheck every writer and descriptor. Record the inactive state. Obtain consistent metadata snapshots and verify integrity. | No automatic owner election. Preserve both packages and all claims. Resume this operation by ID. |
| `prepared` | Re-seal the approved credentials locally. Preserve existing file paths and adopt approved references. Validate identity, counts, schema migrations, stops, permissions, policy and ability to re-resolve every active object. Destination transport and signing remain disabled. | Before irreversible changes, return to a compatible old owner only after fencing the destination and verifying the old state. Otherwise recover forward. |
| `committed` | Atomically advance the authoritative owner record. Activate only the new profile generation. Deny old access to profile files, vault slots and protected mutations. Revise Monarr to client mode. Reconcile business and storage effects by their original IDs. | A lost acknowledgment reads the owner record. New generation recovers. No dual startup, stale database restore or legacy fallback. |
| `verified` | Validate one active signer, listener and job per intended scope, unchanged enrollment and credits, independent peer retrieval, working integrations and both original seeds. Record protected recovery state. | Disable new admissions on failure. Preserve valid reads and obligations. Remove obsolete credentials only under separately verified retirement policy. |

Keep installed metadata where safe. If a separate state directory is necessary, migrate **only positively identified metadata** while owners are fenced. [Current profile layout](../../crates/monarr-swarm/src/backend.rs#L86) puts `seeds` beside `keys`, `torrents` and the databases. Never copy or relocate the entire directory. Validate metainfo and permitted blobs, exclude payload, piece stores, caches of uncertain provenance and links, and preserve owner-private state. Use [SQLite backup](https://www.sqlite.org/backup.html), integrity checks and one quiescent cut across the separate stores. Never [rename or alias a live database](https://sqlite.org/howtocorrupt.html#_unlinking_or_renaming_a_database_file_while_in_use). Preserve ledger and outbox high-water marks. A restored locator or counter cannot overrule newer stops or revocations.

### Credential handoff

Keep [the normal transition denylist](../../bin/monarr/src/transition.rs#L235) intact. A dedicated, locally authorized offline helper may open only the [six recognized slots](../../crates/monarr-core/src/vault.rs#L335) in the source trust boundary and re-seal required values directly for the new profile. No generic export or network transfer, temporary plaintext, master-key sharing, command-line secrets, browser forwarding or logging. Hold unknown slot references for explicit resolution. Disable the old service's access before granting the new owner live authority.

| Slot under `swarm.` | Required check |
|---|---|
| `node_ed25519_pkcs8` | Match the public member key and certificate chain, including approved rotations. Preserve membership, attribution and existing swarm-scoped names. |
| `standing_lease` | Reconcile the full lease with the [fingerprint computation](../../crates/monarr-swarm/src/control/membership.rs#L530) and [database write](../../crates/monarr-swarm/src/control/membership.rs#L587). The misleading `raw_token` column holds a digest. If unavailable, renew privately. Verify current roster, signature, time, standing and revocation separately. |
| `epoch_psk` | Resolve the [actual configured reference](../../crates/monarr-swarm/src/control.rs#L499), validity interval and approved epoch. A maximum stored day is insufficient. Refuse an unresolved custom reference. |
| `capmail_token` | Confirm the intended mailbox and scope for onboarding and renewal. Keep separate from browser identity. Check [reciprocal contact approval and the V2 upgrade](../operations/mycelium-capmail-privacy.md). Protect historical logs and snapshots. |
| `billing_token` | Keep the [billing-only operations](../../bin/monarr/src/runtime/control.rs#L8835) and approved origin separate. Missing optional billing disables the affected operations. |
| `voucher_blinding_seed` | Keep the seed local. Re-seal only in the trusted local helper. Reconcile pending voucher operations before any retry. Never regenerate to resolve uncertainty. |

### Upgrades, rollback and removal

- **Upgrade one component at a time.** Verify release signatures, compatibility ranges and rollback floor before staging. Follow [The Update Framework's rollback and expiration checks](https://theupdateframework.github.io/specification/latest/) for update metadata if an automatic updater is introduced. Test oldest supported clients against the new service. Use additive schema changes first. Remove old fields only after incompatible writers cannot run. A pending update cannot force an active owner to restart.
- **Roll back safely.** Before activation, restore a compatible package under exclusive fencing. After any accepted mutation, permit only a build that understands current ownership, journal, storage and policy. Otherwise keep known-safe reads, disable new work and repair forward. Never revert a database independently of live objects, network evidence and the vault. Metadata restore always starts in reconciliation mode.
- **Disconnect an integration.** Revoke only its delegation, cancel future scheduled submissions, discard derived caches and unregister the adapter. Keep accepted independent jobs and duties visible to their remaining owner. Pre-provision each continuing owner with its own scoped locator for shared objects so it can resolve them after reboot. Test without the original resolver before removing it. If that fails, retain the necessary protected state and hold removal.
- **Remove a product.** Removing Monarr leaves Mycelium and the storage service available. Removing a general BT interface leaves private jobs alone. Removing Mycelium requires reviewed disposition of its own active obligations and identity. The UI can be removed while the service remains installed. Never turn removal into a torrent or media deletion. Keep a required owner installed if removal would break service.
- **Last consumer.** A separate maintenance action can retire the storage service only after all duties, references, handles, pending operations, stale generations and recovery dependencies are accounted for. Preserve storage state and data by default. A missing heartbeat or empty application registration list cannot prove safety.

## 5. Acceptance suite

Create a separate-process test harness under `scripts/verify_mycelium_standalone/`. Drive the real packaged application, CLI, web shells, installer, storage service, two independent authorized tracker fixtures, a private peer and an independent observer. Start with deterministic disposable material. Never test destructive controls on a member's files. Extend [the current UI checks](../../scripts/verify_swarm_ui.cjs#L158), [runtime tests](../../bin/monarr/src/runtime/tests.rs#L11926), [backfill tests](../../bin/monarr/src/runtime/swarm_bridge/tests/library_backfill.rs) and [storage trace](torrent-storage-verification.md#measure-the-entire-operation).

Repeat each applicable test with just Mycelium, then with each other product and all three. Test all six installation orders, disconnect each product independently, uninstall in reverse and different orders, and reboot with each owner absent. Cover the disabled and legacy profiles, current and previous compatible versions, a newer unsupported schema, revoked pairing and separately installed services contending for the same roots.

| Suite | Fault or interaction | Required observation |
|---|---|---|
| Fresh host | Empty configuration, no Monarr files or general BT process. Enroll, renew, close browser, restart, restore and stop. | Only authorized profile state and service-owned storage. No `monarr.db` open, dependency on Monarr's port, public discovery or duplicate signer. |
| Side-by-side integration | Search, monitor, Torznab, speed controls, import, pause, recheck, detach, backfill, MCP, profile and role changes. Deny a source, lose the connector, replay every event. | Same accepted terms and terminal state across surfaces. No double import, automatic publication, private history leak or unintended household change. |
| Authorization | Substitute principal, client, profile, generation, request key, terms or grant. Revoke during work. Test inactive, expired, frozen and seed-only membership. | No elevation or unintended continuation. Stops win after reconnect. Denied actions cannot sign, spend, write or earn. Test with two profiles and different names. |
| Existing-file restoration | Keep two legitimate tracker owners serving while a zero-source approved release is restored from one object. Fetch from an independent peer. | Zero extra local payload allocation. Both original peers answer continuously. A remote claim counts only on separate approved evidence. No self-award. |
| Season and contention | Execute [the season race](mycelium-standalone-plan.md#7-a-season-pack-through-the-entire-system), repeat with v1 ambiguity, hardlink failure, partial coverage, missing sidecars, malformed layers, duplicate files, different layouts and a full target queue. | Ten objects for ten distinct completed files. One writer maximum per new file. Unsafe alternatives stop before allocation. Prove each torrent's target checks and service independently. |
| Storage isolation | Two brokers, stale mount, lost registry, unobserved submount, writable old process, second installer, external auto-management, missing resolver and revived worker. | One effective owner, no uncontrolled payload writes, no second object, no false protected status. No old daemon can regain authority on a timeout. |
| Process death and power loss | Kill before and after each durable transition, file creation, range sync, alias creation, job acknowledgment, outbox commit, release and credential fence. Replay old snapshots. | Recover the original operation once or show a held state. No file recreation, forgotten claim, revived job, second signer or replicated award. |
| Lifecycle | Uninstall the original supplier of the shared package. Lose a broker during existing reads. Roll back a UI separately. Block a dangerous daemon restart. | Authorized pinned readers survive planned transitions. Other clients still work after reboot. Missing permissions fail safely. A required service cannot disappear with the UI. |
| Privacy and network | Inspect allowed packet destinations, browser history and storage, search caches, traces, crash output, CLI errors, logs, metrics, support bundles and old backups. | No shared credentials, member graph, unrelated file inventory, private hashes in Monarr attempts, public peer locations or unauthorized tracker traffic. Only approved projections cross boundaries. |
| Economics and governance | Race two accepts for the last place. Lose a grant reply. Try two profiles on one physical backing. Revoke an upload and withdraw a ribbon. Disconnect the network coordinator. | One grant at most, truthful health, no extra restoration from aliases, no public listing after withdrawal and no new unfunded commitment. Live safety controls remain available. |

**Evidence for each run.** Collect a scoped timeline of command and receipt IDs, owner generations, service and connection probes, actual create, clone, allocate, write, rename, unlink, handle and mapping lifetime, content verification and peak physical allocation. Trace children, spools, system temporary locations, container layers and hidden or unlinked objects. Use independent checks outside the service under test. Trace only synthetic fixtures. A clean final directory or stable disk usage alone proves nothing.

For each original seed compare the initial and final names, volume and file IDs, content, priorities, tracker lists, limits and duties. Issue independent piece requests continuously and at each barrier. Compare service under equivalent load with and without the new operation. Test deliberate temporary copy, detached clone, duplicate physical file, stale writer, queue eviction and original announce interruption on throwaway fixtures. Every negative control must fail the harness. A gap in observation leaves the route unqualified. Distinguish an injected death of an original owner from damage caused by the new operation.

## 6. Release decision

- **Zero allowed** new duplicate payload objects, temporary payload copies, competing authorized writers, interruptions caused to incumbent seeds, unsafe automatic fallbacks, double grants, forged attribution, lost confirmed terms, accidental imports or disclosures. Existing conflicts stay visible and outside certification.
- **Measure independently** cold start, time to first useful match, local control p50 and p95, time to first piece, verified throughput, original peer latency, peak memory, bytes reused and allocated, disk reads, recovery time and operations held by reason. Establish reference workloads in M0. Set per-platform budgets before comparing builds. A faster implementation cannot compensate for a safety failure.
- **Publish tested combinations** of package, protocol, OS, filesystem, mount arrangement, client and version, supported reads, acquisitions, aliases, repair and recovery. Default unknown combinations to observation or a hold. Require a release owner, recorded traces and a rollback drill for each promoted route.
- **Preserve separate release gates.** An independent catalog build can be evaluated before writes. An isolated read-only sender can be tested using a verifying receiver that discards bytes in memory and earns no service claim. A live rescue requires qualification of every sending and receiving path. Repeat the [25-node failure exercise, 24-hour soak and trust prerequisites](mycelium-rescue-plan.md#6-delivery-and-release-gates) across independently installed nodes, plus renewal, revocation, source loss, restore and selected mixed versions. Run the operator pilot. Keep pricing in shadow and production disabled until the separate product, storage, privacy, governance and funding decisions are approved.

**Stop conditions.** A violation freezes the affected new actions across all entry points. Preserve known-good authorized service, unexpired accepted terms, pins and evidence. Isolate unsafe traffic. Give the operator a private reason and recovery action. Require reproduction, a passing negative control and a fresh qualification run before restoring that capability.
