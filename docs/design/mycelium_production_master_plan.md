# Mycelium production master plan

**Decision at `6cc61fe` · Hold production activation.** Keep `[modules].swarm = false` in [Monarr](../../monarr.example.toml). The standalone service runs with that embedded module off. No milestone in this plan enables it, authorizes a live tracker, opens publication or makes points spendable.

**First end-to-end milestone.** Use three independent test installations. The publisher (A) supplies a film and season to a helper (B). Take A offline. An empty recipient (C) must discover, retrieve and verify the exact releases from B. Keep B’s two incumbent tracker jobs serving their original files throughout. Repeat from zero sources using an approved local match. Show a private receipt, a verified role and a safe exit. Do this with a fixed approved catalog, no new spendable points and no automatic household import.

**Next engineering work.** The [M0 baseline](../operations/mycelium-m0.md) has passed locally on macOS. Confirm the candidate on hosted Linux. Both [M1 readers](../operations/mycelium-m1.md) use one owner for readiness and active releases. [Private follows](../operations/mycelium-m1-follows.md) exercise a separately paired local operator, preview, confirmed commit, operation lookup and event replay. The [embedded owner](../operations/mycelium-m1.md#embedded-user-identity) binds manual reviews to the administrator and tracks the origin and revision of recurring scans. A [paired web administrator](../operations/mycelium-m1-web.md) can use a dedicated read-only grant on loopback. Standalone automation and the remaining compatibility adapters still need work. Prove the existing-file route before qualifying missing-file writes. Preserve the current transfer and journal paths as comparison cases throughout migration.

The [operating guide](../OPERATIONS.md#mycelium-verification-in-an-isolated-installation) and [live acceptance procedure](../operations/mycelium-qualification.md#live-acceptance-in-order) control activation. The [standalone plan](mycelium-standalone-plan.md#8-delivery-sequence), [cutover contract](mycelium-standalone-cutover.md) and [rescue gates](mycelium-rescue-plan.md#6-delivery-and-release-gates) define the target. Below, **recorded** means the repository contains evidence for the stated environment. **Required** means evidence is needed before exposing that capability. **Trial** means a design choice to evaluate in isolation. An empty or inconclusive result leaves the capability off.

[Findings](#review-of-the-fourteen-original-findings) · [Roadmap](#2-delivery-order-and-acceptance) · [Trust and catalog](#3-ownership-trust-and-catalog-admission) · [Storage and recovery](#4-storage-handoff-and-recovery) · [First rescue](#5-the-first-rescue-and-its-receipt) · [Rewards](#6-rewards-and-settlement) · [Optional features](#7-separate-feature-decisions) · [Release decision](#8-production-decision-and-rollback)

## 1. What the repository establishes

The [current status](../operations/mycelium-status.md) describes the standalone services. Use it and the executable checks for what exists today. Earlier design documents describe a proposed migration from an embedded runtime.

The [January 1 qualification record](../operations/mycelium-qualification.md#signed-wallet-audits-dormant-integrity-and-storage-guards) and [machine-readable results](../operations/mycelium-local-wallet-audit.json) report 946 Rust tests passed and 17 ignored across selected targets, plus 120 Python tests passed and one skipped. Those figures describe that build. Reproduce the relevant scenarios on each candidate.

| Recorded result | What remains to prove |
|---|---|
| One Mac ran the [independent services](../MYCELIUM_LOCAL_SERVICES.md) with synthetic memberships, mailboxes and trackers. The unsigned bundle passed six startup orders. Two members renewed twice through same-day revisions. | Signed install, removal and recovery on the advertised systems. Native Linux execution. Live renewal, governance changes and UTC rollover on the original members. |
| A ten-episode pack reused episodes 4 and 9, received eight, transferred zero retry bytes and left ten physical files. Both original jobs served reads. | Continuous observation of every participating writer and reader, including transient files, interrupted writes, quota exhaustion and a separately authorized tracker. |
| A [two-host rehearsal](../operations/mycelium-qualification.md#earlier-two-host-rehearsal) resumed a generated transfer with temporary identities. The installed identities lacked current authority. | Repeat with valid original enrollments, no isolated overrides and a clean third machine after source loss. |
| Two witnesses measured one episode. The local wallet received one practice milli-BP. Delivery, reversal, restoration and signed audits were exercised. | Recurring independent measurement, funded commitments, reconciliation, recovery and an authorized spend across installations. An audit signature alone grants no spending rights. |

### Local recheck at `6cc61fe`

The [M0 reports](../operations/mycelium-local-m0.json) cover generated files and loopback peers on macOS with the pending changes. All nine migration and recovery tests, 39 storage-owner tests and 11 economy library tests passed. The standalone exercise resumed at 94%, fetched three remaining blocks across concurrent retries and retained ten files under eleven names. In the separate season-pack exercise, episodes 4 and 9 were reused, 393,512 bytes arrived once, and each original tracker job served 27 peer reads. A one-byte change in episode 9 stopped that pack before transfer or announcement. Live tracker credit remains unverified.

### Review of the fourteen original findings

The numbers retain the draft’s review order. Each row names the earliest decision it affects. Correctness gates stay in force even if an optimization or feature is dropped.

| ID | Evidence and correction | Required action |
|---|---|---|
| 1 | [Embedded CLI](../../bin/monarr/src/swarm_cli.rs), [standalone control](../../crates/monarr-swarm/src/bin/myceliumd/local.rs) and [peer transport](../../crates/monarr-swarm/src/peer_transport.rs) have different lifecycles. The [compatibility relay](../operations/mycelium-m1.md#embedded-monarr-compatibility) routes eight operator reads to the existing embedded owner. | **M1** Keep other legacy commands exclusive until each has a scoped adapter and parity tests. |
| 2 | [Standalone mailbox verification](../../crates/monarr-swarm/src/capmail_access.rs) checks login. The [embedded V2 bridge](../operations/mycelium-capmail-privacy.md) carries signed messages. The Monarr envelope intentionally permits listing offers while withholding sensitive actions. | **M1–M2** Keep permissions narrow. Measure setup burdens and automate approved steps without delegating acceptance, settlement or signing by default. |
| 3 | Both [incoming announcements](../../crates/monarr-swarm/src/capmail_bridge.rs#L1605) and [local announcements](../../crates/monarr-swarm/src/control.rs#L657) check identity and signatures. Both can write a catalog entry before verifying optional metainfo. A signed publisher identity alone cannot establish upload permission. | **M2** Admit only approved records. Keep incomplete submissions private. Require receiver enforcement before new publishing. |
| 4 | [Prefix guards](../../crates/monarr-storage/src/payload/store/prefix.rs) prevent an interrupted append from creating an existing shorter file. A matching complete prefix is a valid hold. | **M3–M5** Retain both guards. Test genuine collisions and harmless shared headers separately. |
| 5 | A new signed, funded [reservation](../../crates/monarr-swarm/src/rewards/allocation.rs#L370) can replay the funding book three times. [Slot](../../crates/monarr-swarm/src/rewards.rs#L526) and [account](../../crates/monarr-swarm/src/db.rs#L216) indexes already exist. Matching histories can still grow. | **Economy trial** Profile lock time, rows visited and verification cost. Require parity with full replay before switching reads. |
| 6 | [Authority staging](../operations/mycelium-renewal.md#stage-the-next-utc-epoch) exists. [Paired permits](../../crates/monarr-swarm/src/profile_issue/permit.rs#L199) deliberately expire by UTC midnight. | **M2, M7** Measure safe renewal and resume. Test multi-member issuer isolation separately before consolidation. |
| 7 | The [binding journal](../../crates/monarr-swarm/src/bin/myceliumd/journal.rs#L189) checks the directory and signer on open. This protects against accidental reuse after a move. | **M6** Add an explicitly authorized restore procedure that fences the old owner, including a disconnected clone. |
| 8 | [Ingest](../../crates/monarr-swarm/src/ingest.rs) and [mailbox screening](../../crates/monarr-swarm/src/capmail_privacy.rs) cannot certify the media bytes safe to share. | **M2–M4** Enforce private holds before exposure, including cached and resumed transfers. |
| 9 | [Daily mint caps](../../crates/monarr-swarm-econ/src/mint.rs#L763) allocate remaining prefix capacity in member order. The [funded batch allocator](../../crates/monarr-swarm/src/rewards/allocation/funding/batch/division.rs) has separate rules. | **Economy trial** Test proportional allocation and rotating ties on uncommitted claims. No retrospective reduction. |
| 10 | The [embedded timer](../../crates/monarr-swarm/src/lib.rs#L586) expires requests. [Standalone renewal](../operations/mycelium-profile-renewal.md) already schedules work. Neither proves recurring reward settlement. | **M2, economy trial** Assign one owner per recurring job. Missing proof keeps a claim pending until review or refund. |
| 11 | [Flag resolution](../../crates/monarr-swarm/src/flagging.rs#L915) accepts attributed earnings as input. End-to-end receipt retention and enforcement of returned sanctions need evidence. | **Before publication or paid claims** Derive amounts from settled records, preserve both parties’ evidence and reconcile each consequence once. |
| 12 | [Embedded dispatch](../../bin/monarr/src/runtime/control.rs#L8831) checks the caller and binds sharing approvals, manual backfill and scheduled scans to the reviewed policy. The [identity store](../../crates/monarr-swarm/src/db.rs#L50) holds one enrollment. | **M1** Carry the authenticated actor into the remaining operations and standalone automation. Keep separate profiles and stores per swarm until switching passes isolation tests. |
| 13 | [Cache eviction](../../crates/monarr-swarm/src/catalog.rs#L1463) can leave a zero-source release without original metainfo. | **M2** Preserve approved originals independently before loss. Prove restoration after eviction or show a truthful hold. |
| 14 | [Workspace CI](../../.github/workflows/ci.yml) runs Rust and Python tests. The [M0 workflow](../../.github/workflows/mycelium.yml) adds smoke coverage and scheduled local service exercises. | **M0, M7** Confirm hosted results and required checks. Record skipped cases individually and retain a separate live gate. |

## 2. Delivery order and acceptance

Use the repository’s M0–M7 numbering. M1–M2 and M3 can proceed in parallel after M0. M4 joins them. Run all development tests on synthetic material. Before any live rescue, pass [storage gate 1a](mycelium-rescue-plan.md#6-delivery-and-release-gates) for **every** participating sender, receiver and verifier, plus the relevant installation and recovery tests.

| Stage and owner | Deliverable | Evidence required to advance |
|---|---|---|
| M0 · QA and operations | Preserve the [migration fixture](../../crates/monarr-swarm/src/tests.rs#L537) for the [current schemas](../../crates/monarr-swarm/src/db.rs#L25) and inventory the actual binaries, profiles, mounts, privileges, external writers, jobs, budgets, permissions and peer reads. Define workload, limits and rollback owner. | Independent observers detect a deliberately transient copy, interrupted original reader and private field in a synthetic trace. Missing observations fail qualification. |
| M1 · API and runtime | Versioned local service contract, scoped pairing, readiness, catalog, preview, operation lookup and event replay. Read-only first. | Compare both clients on the same fixtures. Wrong actor, stale generation, revoked pairing, disabled feature, replay and lost reply cannot cause an extra effect. |
| M2 · Runtime, privacy and UI | Install separately, enroll and renew, browse a fixed catalog, enforce approval and holds, provide a private UI and CLI. | Boot without the Monarr binary or DB. Restart clients without changing identity. Reject unapproved records, enforce withdrawal and show correct states for offline, unknown and blocked. |
| M3 · Storage and QA | One effective writer authority per enrolled pool. Reconcile ownership across all local roots, containers and clients. | Competing brokers, stale mounts, unknown aliases, restored journals and late workers cannot create another writer or object. Existing valid readers continue. |
| M4 · Storage and private transfer | Adopt a verified, permitted file by reference. Restore from zero with no new local payload allocation. | Two original trackers serve continuously through broker loss, restart and detach. A bounded memory verifier checks the full release. It adds no retained replica or member delivery. |
| M5 · Mycelium and MonarrBT | Qualify each proposed writer independently. Keep unqualified external clients read-only or held. Run the season race and the first unpaid rescue. | Three independent pools pass the film, season and zero-source cases. Verify one acquisition and private receipt per accepted job across retries, no accidental import, unchanged seeds and a stop that survives restart. |
| M6 · Release engineering | Signed packaging, exclusive profile handoff, metadata recovery and independent uninstall. | All six installation orders, different removal orders, mixed supported versions and crashes at each barrier preserve one owner and every remaining obligation. Unsupported installations stay with their incumbent. |
| M7 · Release owner and governance | Qualify each claimed configuration. Run the live acceptance sequence under separate approval, then decide on each capability. | Publish the evidence matrix, outstanding holds, operator results and recovery drill. Record explicit decisions for product, storage, privacy, governance and funding. |

### Start with existing tests

Run the [M0 driver](../../scripts/verify_mycelium_m0.py) with `python3 -B scripts/verify_mycelium_m0.py` for the combined smoke gate. It runs the checks below, the migration fixtures and the three [observer controls](../operations/mycelium-m0.md#workload-and-limits). The [workflow](../../.github/workflows/mycelium.yml) also defines separate extended exercises. A passing local baseline applies only to its synthetic configuration. Keep live and unobserved routes on hold.

From the repository root, use `~/bin/cargo-turn` for Rust builds, checks, tests and lints. Give each worktree its own target directory. Run timing-sensitive failures again in isolation. The [ecosystem script](../../scripts/verify_mycelium_ecosystem.sh) uses the wrapper internally.

```sh
umask 077
~/bin/cargo-turn test --offline --locked -p monarr-storage --test storage_owner
~/bin/cargo-turn test --offline --locked -p monarr-swarm-econ --lib
scripts/verify_mycelium_ecosystem.sh
```

Run the storage, standalone and season checks on relevant pull requests. Use the existing [handoff](../../scripts/verify_mycelium_handoff.py), [storage startup](../../scripts/verify_mycelium_storage_startup.py), [quorum](../../scripts/verify_mycelium_quorum.py), [rewards](../../scripts/verify_mycelium_rewards.py) and [combined service](../../scripts/verify_mycelium_services.py) drivers for longer jobs. Follow their [prerequisites](../MYCELIUM_LOCAL_SERVICES.md), including the real-clock midnight window. Report each scenario, revision, executable digest and platform. A skipped case cannot satisfy a gate.

## 3. Ownership, trust and catalog admission

### One owner per profile and one broker per pool

```mermaid
flowchart TB
    Browser["Standalone browser"] --> Web["Same-origin Mycelium web host"]
    Web --> Control["Scoped local control API"]
    CLI["Mycelium CLI"] --> Control
    Monarr["Monarr operator UI, CLI, MCP and indexer"] --> Control
    BT["MonarrBT tracker sessions"] -->|Optional binding inspection| Control
    Control --> Owner["myceliumd · one owner per profile"]
    Owner --> State["Private identity, catalog, jobs, receipts and journals"]
    Owner --> Peers["Authorized private peers"]
    Owner --> Trust["Mailbox, issuer and independent witnesses"]
    Owner --> Storage["monarr-storaged · one writer authority per pool"]
    Monarr -->|Reviewed import| Storage
    BT -->|Verified read pins| Storage
    Storage --> Files["Inventoried files, aliases and incomplete claims"]
```

- **Mycelium** owns private membership, discovery, transfer, proof and receipts. Monarr owns requests, quality, library and import decisions. MonarrBT or the incumbent client retains each external tracker session. Closing a browser, restarting Monarr or uninstalling an optional client must leave independent duties intact. Support independently managed services first. A bundled supervisor must demonstrate the same failure boundaries.
- **Control API.** Introduce versioned `mycelium-api` and `mycelium-client` contracts incrementally. Start with `Hello`, `GetReadiness`, `ListReleases`, preview and replayable events. Negotiate capabilities and pin the expected service, profile and pool. Use private Unix sockets, check peer credentials and confirm a short-lived pairing challenge on both sides. Start with `status.read` only. Require separate scopes for each action. Revocation invalidates previews, event streams and cached private views. A shared OS account cannot identify the operator. Test client-only builds separately from compatibility builds. Measure build cost and latency before promising savings.
- **Browser and automation.** Serve the standalone browser through its own authenticated web host. Require single-use local bootstrap, protected session cookies, origin and CSRF checks. Keep credentials out of URLs and replace the [embedded browser’s local and session storage lookup](../../crates/monarr-ui/src/bin/monarr-swarm/main.rs#L575). Preserve administrator checks, scoped confirmations, redaction and untrusted-data handling on [web](../../crates/monarr-web/src/swarm_routes.rs) and [MCP](../../crates/monarr-mcp/src/swarm_tools.rs). Keep swarm tools opt-in. Test requester denial without private assets, search hits, notifications or public Globe data.
- **Attribution and retries.** Bind the authenticated human or scheduled policy, client, membership, profile generation, audience, exact terms, expiry and operation ID to each mutation. Record who authorized, executed and stopped it. A retry returns the prior outcome. Reuse of an ID with different terms fails. Serialize one active acquisition per profile and exact release across tabs, clients and request IDs. Persist stops and revocations before acknowledgement. Recheck them on replay.
- **Independent commits.** Use the [three-authority sequence](mycelium-standalone-plan.md#one-gesture-across-three-authorities). Preview without side effects. Record local intent, reserve any scarce place or funding at the coordinator, then submit the full file set to the broker. Confirm both decisions and recheck stops and limits before dispatch. Release unused provisional holds on confirmed failure. Query ambiguous outcomes by ID. Keep unresolved claims fenced. Use a transactional outbox and replay cursor per owner for downstream effects. A SQLite transaction cannot commit across services. No missing reply may start a second transfer or spend.

**Recover before accepting work.** Run one process per active profile for the pilot. Isolate keys, settings, stores, sockets, jobs and replay cursors. A status probe must never start listeners or migrate a database. Report catalog, membership, mailbox, transport, storage reads, storage writes and settlement separately. A usable catalog can coexist with expired access. Protect existing jobs when a client disconnects.

### Transport and renewal

Keep the existing pinned, mutually authenticated TLS path, signed per-file permissions, receipts and separately approved onward handoff as the reference. The existing [SwarmNoise transport](../../crates/monarr-swarm/src/peer_transport.rs) uses TCP. Compare a persistent multiparty listener against that reference for peer, direction, file, expiry, consent, revocation, restart, proof and network policy. Require mixed-version tests and an explicit cutover before retiring the reference. A new CAPMail envelope, uTP, new wire codes, fixed ports, merged databases and a particular worker count are optional proposals. No silent protocol downgrade.

If testing CAPMail V3, negotiate it explicitly between approved contacts. Retain V2 compatibility until both ends migrate. Use bounded durable queues, deduplication, retry limits and private inspection of undeliverable messages. Verify signatures, expiry, authorization and ordering again after delayed delivery. Test provider loss, reordering and replay across restart. Mirrors may distribute signed metadata only. They cannot decide admission, authorize a transfer or advance a client past an unverified gap.

Keep the storage broker off the network. Restrict payload writes to the broker and deny direct filesystem access to paired private clients. Preserve the [private build assertion](../../crates/monarr-swarm/src/backend.rs#L52), `#![forbid(unsafe_code)]`, [source exclusions](../../crates/monarr-swarm/src/ingest.rs#L65) for BTN, PTP, exclusive and opted-out material, configured proxy and bind rules, authenticated endpoints and local search. Test permitted destinations with independent captures. Keep tracker metainfo, mailbox routes, node keys, local profile signing credentials and billing credentials in their respective scopes. Never publish membership, usernames, holdings or balances into billing or voucher records.

| Condition | Required behavior |
|---|---|
| Mailbox unavailable or renewal fails | A mailbox login cannot issue a lease. A failed authentication check holds privileged operations. After a failed renewal, an existing credential works only while all current checks pass. Preserve approved contacts, pins and replay state. Retry with bounded backoff. |
| UTC rollover | Stage tomorrow’s approved material at the authorities. Keep today’s access limits. A paired permit ends at the earliest of signed expiry, one hour from issuance or midnight UTC. Require current standing, a new permit and a fresh handshake. Resume only missing bytes in the original claim. |
| Clock skew, new revision or loss of quorum | Apply the [same-day timing checks](../../crates/monarr-swarm/src/live/timing.rs). Never start early, add grace, reuse superseded authority or invent a degraded lease. Enforce verified revocation locally on receipt. Measure propagation and the last valid old and first valid new exchange separately. Missing evidence cannot create a penalty. |
| More members per authority | First prove isolation of policy, keys, nonce journals, capacity and failures between members. Load-test a 100-member trial before proposing a larger deployment. Retain the configured quorum and independent witness roles. |

### Admission and media privacy

1. **Start from approved originals.** Preserve the signed manifest, exact original metainfo and review revision on independently authorized installations before the last source disappears. Test cache pressure, restart, quota failure and withdrawal. Show **Original metadata needed** if recovery is impossible. A rebuilt torrent or alternate cut cannot replace the original.
2. **Check every path.** Cover local manual announcements, incoming CAPMail, ingest and backfill, mirror and delta import, existing checkpoints, revisions and [assignment admission](../../crates/monarr-swarm/src/catalog/rescue.rs). Quarantine unverified legacy rows. An assignment can pin one release without advancing the feed or granting general publication rights.
3. **Validate before exposure.** Verify bounded input, signatures, swarm, authorized lineage, exact revision and [torrent parity](../../crates/monarr-swarm/src/catalog.rs#L655). Require the approved baseline or a reviewed [publication decision](mycelium-uploader-permissions.md#reuse-one-catalog-decision) valid at commit. A later uploader grant expiry blocks new publications. Recheck current release restrictions separately. Missing metainfo waits privately for verified retrieval. Recheck the governing revision at commit. Atomically update the approved catalog, search visibility and applicable cursor within its store. Preserve denial and replay records. Invalid input must never reach search, serving caches, outgoing announcements or payment.
4. **Review the bytes without changing them.** Apply [media privacy policy](mycelium-media-privacy.md#recommended-pilot) per source and household consent. Bind reusable review to the exact files, revision, swarm, scan coverage and policy. Bound inspection of Matroska tags, chapters and attachments, MP4 purchase atoms, FLAC comments and ID3 private fields. Hold sensitive, unsupported or inconclusive cases for private review. Test normal fonts and structural IDs as controls. Never log raw findings or promise detection of every watermark.
5. **Propagate a hold.** Suppress affected discovery, transfers, cached reads, reannouncements, repairs and retries, including after restart. Separate a local source restriction from an authorized release-wide ruling. Preserve outside seeds. Resume only after fresh clearance. A hold alone creates no strike, debt or bounty.

## 4. Storage, handoff and recovery

### One physical file throughout the operation

Follow [single-copy storage](single-copy-torrent-storage.md) and [independent verification](torrent-storage-verification.md#measure-the-entire-operation). Inventory all participating local roots, including hidden files and partials. Require a complete, stable view across roots before allocating. Separate brokers cannot independently infer absence elsewhere. If overlap, ownership, mount identity or write exclusion is uncertain, hold the new action. Independent remote members may each hold a copy.

- Verify content and layout through pinned handles. Device and inode identify an observed local object. Confirm bytes, file length, owner and generation separately. Use read-only descriptors or same-inode hardlinks on approved filesystems. No copy, reflink, clone, second staging file, scratch piece tree or cross-device fallback, including playback and repair. Keep existing bytes, permissions, names, trackers, priorities and owners intact. Never pause, force a recheck or evict an existing seed to make room.
- Retain [writer protections](../../crates/monarr-storage/src/payload/store/writer.rs#L287) and [interruption tests](../../crates/monarr-storage/tests/storage_owner/prefix_races.rs). Record authenticated identities and durable allocation intent before creation. Allow one writer per incomplete file. Keep the partial visible to inventory and unavailable to ordinary readers. Validate the writer generation on every append. Close writable handles before publishing the verified object. Check every exposed length, including short writes, against complete and interrupted claims. Recheck the committed prefix before the final append. Verify and sync ranges before recording progress. Resume that same object after a crash.
- **Regression case.** If the first 32 KiB of a longer release equal a protected 32 KiB episode, hold before the append can expose a duplicate. Keeping the partial in a private directory cannot make this safe. A common header with different bytes must pass when otherwise eligible. Preserve `guard_shorter_files` and `guard_partial_sources` until an alternative passes every existing guard and independent negative control.
- Verify v1 spanning pieces across the ordered virtual layout, v2 roots per file and both for hybrids. Represent padding virtually. Before writing v1 data, require authoritative per-file proofs or [proof of absence and exclusion of competing claims at the same length](single-copy-torrent-storage.md#the-difficult-case-is-a-v1-torrent). A mismatched boundary piece cannot rule out an existing file. Hold unsupported or ambiguous cases. A matching name, size or layout digest alone grants no permission. Pack registration and starting a tracker session are separate decisions.
- **Combined acceptance.** Use [one season, two trackers and a restoration](mycelium-rescue-plan.md#one-season-two-trackers-and-a-restoration). Reuse one of ten distinct episodes, race the other nine against an individual request, pause at 94%, lose an acknowledgement and restart. Require ten physical files, no duplicate writes and independent piece reads on both original jobs throughout. Repeat with episodes 4 and 9 present, a changed byte, full disk, wrong pool, failed link, cancellation and a late writer.
- Trace allocation, writes, clones, unlink and handle lifetimes across descendants, temporary locations and container layers. Compare bytes, peak allocation and incumbent peer latency with the baseline. A clean final inventory cannot establish continuity. During a 70-second broker outage, [pinned readers](../operations/seed-reader-pins.md) continue and new work waits. A restarted reader needs fresh verification and restart permission.

### Cutover and restore

Use the [six durable phases](mycelium-standalone-cutover.md#4-rehearse-ownership-transfer) separately for storage enrollment and profile ownership. Rehearse on disposable installations. Keep a restricted operation record outside both application directories. Require both launchers, scheduled tasks and maintenance tools to respect the fence.

| Phase | Safe transition and response to interruption |
|---|---|
| Planned | Inspect through the authorized owner. Record generations, pending work, stops, permissions, pins and compatibility. Defer indefinitely if any active duty would be interrupted. |
| Quiescent | Refuse new work and wait for an agreed idle point. Cancel before shutdown if continuity cannot be proven. Never force a drain. |
| Fenced | Exclude old signers, launchers, writers and outstanding writable handles. Obtain consistent metadata and journal snapshots across stores. Preserve payloads in place. |
| Prepared | Validate identity, schema compatibility, inventory, grants, revocations and high-water marks with new signing and transport disabled. Before commitment, return to a compatible old owner only after fencing the destination and verifying the old state. |
| Committed | Advance the authoritative generation atomically. Resolve a lost reply from that record. Only the current owner may recover. Never restore stale state or restart a legacy writer. |
| Verified | Confirm one active signer, listener and job per intended scope, independent retrieval, existing tracker reads, unchanged credits and working stops. Retain recovery state and defer credential retirement. |

Retain the separate binding journal while testing any schema change. Verify stepwise and direct upgrades to the current swarm and catalog schemas (8 and 1 at this revision), private backups, integrity, interrupted recovery and refusal of newer unsupported versions.

The older cutover checklist names six secrets. The [current vault](../../crates/monarr-core/src/vault.rs#L335) recognizes seven `swarm.*` slots including `renewal_source`. Reconcile actual configured references. Re-seal only required approved values locally. Hold unresolved custom references, keep optional billing separate and preserve the [transition denylist](../../bin/monarr/src/transition.rs). Never export an entire profile or move payloads as metadata.

**Restore starts on hold.** A local file lock or incremented counter cannot fence a copied host with its own disk. Require independently confirmed retirement or revocation of the previous authority, a current externally verified generation and reconciliation of original inodes, grants, stops, replay counters, commitments and wallet history. If the old signer might still operate, remain held. Exercise simultaneous old and restored starts. Neither may recover stale privileges.

## 5. The first rescue and its receipt

Build **Needs seeders** and **My contributions** first. Add **Picks & requests**, **Members & publishing** and **Status & rules** as their actions qualify. Share decisions across the standalone UI, Monarr operator surface, CLI and MCP. Keep scope explicit, offer keyboard and screen-reader access, and test plain mode, narrow screens and reduced motion. Measure the proposed 128 KiB compressed UI budget separately from household routes, which should load no swarm assets.

**On one screen**, show the selected swarm, current authority, exact edition, verified count, pending help, age of evidence, reusable and new bytes, retained space, upload limit, end time and effect on existing jobs. Recommend up to three feasible actions for urgency, local reuse and collection coverage. Offer **Seed existing files**, **Grab & seed** or **Follow**. Default to `rescue_only`. Following never starts a transfer. Import, publishing, tracker announcement and downstream handoff each require their own permission. Keep **Stop rescue** available offline and independent of **Find a replacement**.

### Health, consent and restoration

Use the [health rules](mycelium-rescue-plan.md#2-one-definition-of-health) below as pilot settings. Health measures an exact release. Reward overlap uses a reviewed edition. A collection is a versioned set of required editions.

| State | Decision |
|---|---|
| Verified | Count distinct serving memberships in `H` after complete local verification, authorization and independent service evidence. Allow one counted claim per managed pool, swarm and release. Report network concentration separately. Try 60-minute holder records, five-minute snapshots and a 15-minute expiry. Stops and revocation take precedence. |
| Unknown | Missing coverage, unsupported proof, stale snapshots or a partition cannot establish zero. Suspend new scarcity promises. Preserve accepted terms. Restricted releases remain blocked. |
| Zero | Offer an exact permitted local return immediately. Open one restoration request per previously verified release and outage after six continuous hours at zero. A return or observation gap resets the pre-opening clock. Keep unfunded requests visible. Never auto-download an alternative. |
| One to four | Offer eligible rescue freeleech at acceptance. Require a reachable complete source for a remote grab. With one source, start one remote transfer at a time until a second source works. |
| Five or more | Close new scarcity offers immediately. Confirm recovery after 24 continuous hours at five or more. A drop or unknown interval breaks that run. Preserve the same incident and previous service when testing 4 → 5 → 4 → 5. |

Bind freeleech to the stable acquisition across retries, pauses and worker generations. Enforce zero download factor, no new ordinary seeding debt and no debit, with unchanged real traffic counters and prior obligations. Test [ordinary and waived liability](mycelium-rescue-plan.md#the-promise-made-before-any-bytes-move) in both orders. At 9% ordinary plus 2% waived, ordinary liability stays at 9%. One more ordinary point reaches 10%. Label any unenforced benefit as simulated. Never change external tracker terms.

Record proof of intent, verified bytes, service, recipient completion and independent follow-up separately. A sampled check cannot establish a full delivery. Count an exact local restore only after an authorized independent check. For 1 GiB reused plus 9 GiB supplied, record one verified 10 GiB completion, 9 GiB assisted and no full single-source delivery. Attribute the original publisher, helper, recipient and operator only within authorized views. Keep earned history through a stop. A file still in use frees zero bytes.

## 6. Rewards and settlement

**Shadow by default.** Calculate simulated bonus points (BP) separately from all spendable balances. Use the [incentive analysis](mycelium-incentives.md), [reference schedule](mycelium-rescue-plan.md#tiered-seeding-bonuses) and [settlement procedure](../operations/mycelium-rewards.md). Keep ordinary accrual, freeleech, hourly supplements, restoration bounties, escrow, recognition and billing separate. A local simulation cannot mint or authorize a spend.

### Offers and capacity

1. Let `P` count unexpired reservations for prospective holders outside `H`. With a fresh health snapshot, `max(0, 5 − H − P)` bounds new paid places. Enforce source capacity, storage feasibility, eligibility and funding as additional checks. At 4/5, two eligible simultaneous acceptances competing for one funded place must yield one winner. The other starts nothing without new consent. Move a qualifying helper from P to H atomically. An incumbent’s maintenance offer adds no place.
2. Start within 15 minutes, renew on measured progress, allow 30 minutes stalled and cap acquisition at 72 hours. Expiry releases a bonus place while keeping accepted freeleech, claims and partials intact. Require an explicit choice to continue on changed terms.
3. Lock the tier using H at acceptance. For H of 0 or 1, 2, 3, 4 and 5+, use 5×, 4×, 3×, 2× and standard respectively. The [size curve](../../crates/monarr-swarm-econ/src/mint.rs#L545) uses floating-point arithmetic. Round the supplement once per edition to integer milli-BP (1 BP = 1,000 mBP), then use checked arithmetic for all ledger entries. At 10 GiB the hourly extras are 4,467, 3,350, 2,233, 1,117 and 0 mBP. Apply the 50 MiB floor, 5 MiB for audio and ebooks. Split by real bytes with largest remainders and canonical episode ID ties. Exclude padding, alias duplication and the legacy rescue multiplier.
4. Reserve the signed maximum before service across all affected UTC days. Enforce the funded allocation, 6,000 BP per member and 9,000 BP per attested IPv4 /24 or IPv6 /48 per day, and the rolling edition ceiling of five maximum seven-day terms. For 10 GiB that is 3,752.28 BP before bounties. Hold missing attestations. Use [proportional batches](../operations/mycelium-rewards.md#divide-a-limited-budget-among-volunteers) with rotating ties. Test reordering, split packs and repeated rounds. Compare max-min allocation only in shadow. Never reduce a previous commitment.
5. Count only continuously authorized service between two successful independent checks at most 60 minutes apart under one lease. Split at day and authority changes, carry fractions and count overlapping service once. Stable recovery can end the premium after a protected first 24 clock hours from qualification. Stop, lost authorization, the signed maximum or seven-day limit still wins. Renewal requires fresh consent. Preserve zero-credit intervals and require fresh observations after lease changes.

### Restoration bounty

Follow the [funding and refund rules](mycelium-rescue-plan.md#funding-and-settling-a-restoration). Reserve at most one 250 BP system award per outage with a 30-day rolling paid cooldown per equivalent edition. Accept optional confirmed pledges of at least 250 BP only when eligible. Reserve the bounty and service offer together for one eligible claimant. Freeze the pledged amount. Other helpers may explicitly accept hourly-only terms. Recheck exact identity, eligibility, independence, prior payouts and self-funding at reservation and settlement.

```mermaid
flowchart TD
    Open["Open request"] -->|Eligible funded claim| Hold["Hour 0 qualification, then 72 hourly slots"]
    Open -->|Returned without a claimant or expired unfilled| Refund["Refund pledges in full and release funding"]
    Hold -->|At least 69 passes including 1 and 72| Proof{"Independent full retrieval from this claimant?"}
    Hold -->|Stop or failed hold| Check{"Still eligible, absent and unexpired?"}
    Proof -->|Verified and cleared| Pay["Settle once"]
    Proof -->|Failed retrieval or invalid proof| Check
    Proof -->|Inconclusive| Review["Review evidence within 48 hours"]
    Proof -->|Disputed| Dispute["Freeze settlement for independent review"]
    Review -->|All conditions verified| Pay
    Review -->|Invalid proof| Check
    Review -->|Unresolved| Dispute
    Dispute -->|All conditions verified| Pay
    Dispute -->|Invalid proof| Check
    Dispute -->|Unresolved at 72 hours| Refund
    Check -->|Yes| Open
    Check -->|No| Refund
```

A timeout cannot prove delivery. Require a separate empty recipient or authorized bounded streaming verifier. Only an actual recipient establishes member delivery. Reopen the same request only after releasing the failed claim. Preserve its original deadline, supporters and system reservation. Keep legitimate service hours after a failed hold. Allow withdrawal of uncommitted pledges. Expire unfilled requests after 90 days and finish timely holds. A non-claimant’s return updates H immediately while the accepted claim retains its original conditions. The first qualifying Restorer and the paid claimant can differ.

**Reconciliation fixture.** In the [five-helper example](mycelium-rescue-plan.md#one-rescue-from-first-request-to-lasting-credit), supplements total 415.418 BP. A 250 BP system award plus a 250 BP ordinary pledge pays 487.5 BP after a 12.5 BP burn. Apply the member fee only on settlement, 5% normally or 0% for Vanguard at pledge time. Issue 665.418 BP, transfer 237.5 BP net and increase outstanding supply by 652.918 BP. Require balanced legs per transaction including issuance and sinks. Reconcile available plus locked balances separately from future liabilities.

### Performance and spending gate

- Benchmark preview, reservation, settlement, balance reads, corrections and replay separately. Capture lock time, query plans, rows, proof cost and p50/p95/p99 on a declared disk and concurrency profile. Compare one million claims with a ten-million stress run. Treat a 2 ms p99 as a candidate target for a specified operation, never an assumed constant-time guarantee.
- Prototype indexed interval, daily budget, rolling commitment, balance and correction projections alongside the append-only journals. Update atomically in the owning store. Backfill, compare against full replay, interrupt every transition and rebuild on mismatch. Preserve exact seconds, fractional carry, overlapping coverage and [grouped file limits](../operations/mycelium-rewards.md#paying-for-a-reviewed-season). A 240-hour bitmap loses partial intervals. Test 38 mBP/hour for 90 then 5 seconds yielding 0 then 1 mBP. One proven episode can earn credit while whole-season coverage remains zero.
- Require independently reviewed evidence, dedicated funding, a posting-enabled policy and explicit authorization. Prove one reservation, a lost response, one balanced posting, acknowledgement, [correction and restoration](../operations/mycelium-rewards.md#correct-an-acknowledged-award) and [wallet audit](../operations/mycelium-rewards.md#audit-a-wallet-against-a-progress-card). Preserve gross budget and original evidence. The current correction path permits one full reversal and one full restoration per award. Keep shortfalls pending.
- Before spending, reconcile with an independently controlled authoritative record. Serialize spends against the last confirmed state and a unique operation ID. Reject a replay, stale checkpoint, conflicting clone or unavailable authority. Demonstrate a legitimate cross-installation spend without test credit. Leave paid issuance off if reconciliation or the [delay and coalition trials](mycelium-rescue-plan.md#profitable-deviations-to-test-before-release) fail. Keep ordinary 1,000 BP escrow distinct from a trial free basic request. Any paid visibility experiment runs separately from member picks.

## 7. Separate feature decisions

The first rescue needs private attribution, a safe report, an honest failure, one correction and a verified role. Evaluate the following additions independently after that path works. A disabled feature cannot block a stop, restore a revoked permission or change an accepted term.

### Publishing, reporting and governance

- **Publishing.** Keep new publications and automatic backfill off for the fixed catalog. An ordinary permitted member can restore the exact original. New releases and revisions require a private proposal, an authorized publisher and independent review of the final revision. Record the grant, scope, operator, reviewer, policy and commit time. Keep human identifiers local. Trial a seven-day single-release permission, then a 90-day named scope with one open submission and one admission per rolling 24 hours for the first 30 days. Apply [receiver enforcement](mycelium-uploader-permissions.md#how-to-decide-whether-to-expand-access) first. Prove an administrator without a grant cannot publish through any client and a reviewed revision arrives once across independent stores.
- **Reporting.** Allow immediate local stop and a free safety tip. Preserve the [formal flag rules](../../crates/monarr-swarm-econ/src/flagging.rs) for qualifying transfer receipts, ordinary 100 BP bonds, exemptions, corroboration and self-retraction. Persist verifiable evidence for both downloader and uploader. A tip carries no vote. Respect release quarantine separately from account standing.
- **Decision.** Use the [existing two-of-three ruling](mycelium-rescue-plan.md#one-ruling-for-a-bad-upload). Missing quorum remains pending. Preserve the distinct rejected, honest-defect, deceptive-fraud and malware outcomes, including [collection limits and shortfalls](../../crates/monarr-swarm-econ/src/ledger.rs). Compute release earnings from settled entries. Test short balances, repeat incidents and combined incentives instead of assuming a fixed loss to a coalition. Seed-only standing permits only otherwise authorized service.
- **Correction.** Commit a decision reference with an outbox for catalog, standing, freeze, wallet and recognition. Deduplicate by swarm, underlying offense, affected member, consequence and decision revision. Interrupt execution after each effect and demonstrate convergence. Reverse only invalidated consequences with an authorized correction. Preserve unrelated restrictions, refunds, stops and withdrawn names. The draft’s seven-day, three-of-five appeal panel would require separate governance approval. Keep the existing review path and wallet procedure independent.

### Member picks and invite growth

Use the [growth specification](mycelium-member-growth.md). Trial one nonbanking turn per rolling 30 days for a clean, active member after 30 days and 24 hours of verified service. Require an independently checked holder and exclude the selector’s and sponsor’s own publications. Atomically recheck consent, health, eligibility and capacity at launch. Close new acceptances if the selector stops and preserve granted waivers. Limit to one campaign per equivalent edition per 30 days. Rotate up to three picks separately from urgent rescues.

At zero, direct the member to restoration. At one to four, offer an explicit recommendation. At five or more, distinguish a discovery-only pick from an enforceable 24-hour waiver. Unknown or blocked states preserve the turn. Start with discovery and test waivers only after liability isolation. A pick starts no job and supplies no organic demand proof.

A qualified inviter may entrust a turn to a consenting newcomer in their branch or donate it to the rotating pool. A guest must accept within their first 30 days of membership after 24 hours of verified service. Hold the offer for 72 hours and allow seven days after acceptance to launch. Charge only the donor’s turn at launch. A guest receives one early use and no borrowed authority.

Apply identical evidence to direct and sponsored invite review. Respect standing, ancestry, quota, invite-only freezes, independent witnesses and certificate continuity. Depth four remains a leaf. Prove one admission at most per allocation, including reissue and expiry. Measure independently useful members at day 90 per 100 allocated opportunities, including unused ones. Supernode practice confers no authority.

### Private recognition, names and standings

Keep the [ribbon catalog](mycelium-rescue-plan.md#ribbons-and-verified-contributions) and [honors study](mycelium-honors-study.md) as the detailed design. Preserve the three-wide case and accessible text. Display nothing publicly by default.

| Distinction | Evidence for the pilot |
|---|---|
| 01–04 · Star of Mycelium, Distinguished Stewardship, Preservation Commendation, Swarm Citation | Review exceptional cases in shadow. For a Star require prior stakes, decisive intervention, two other sources and complete collection retrieval without the nominee at days 30 and 90, two blinded reviewers with an independent third on disagreement, and a private citation. Test collective coverage separately. |
| 05–09 · Restorer, Lifeline, Relay, Keeper, Reinforcement | Respectively, the first qualifying return with full retrieval and 69/72 including both endpoints, a second copy for seven days ending with at least two, an overlapping replacement still serving after 24 hours, 30 verified days for the edition, or 24 hours in a new third through fifth place. Use 10/25/50/100 clasps for these roles only. |
| 10–12 · Campaign Service, Long Service, First Watch | Require 24 verified hours on a designated campaign gap, twelve qualifying months of 24 hours each, or the first 24 cumulative hours. Union overlapping member time across devices. |

Test the [eleven journal entries](mycelium-rescue-plan.md#an-achievement-journal-you-can-finish), Monday UTC service weeks and [four combinations](mycelium-rescue-plan.md#combos-that-change-what-you-can-do-next) separately. Freeze open chapters. Secret, unlisted, private and later additions cannot increase a completed chapter’s denominator. Count 24 verified hours or a qualifying handoff once per week. No-duty weeks and safe stops are neutral. Keep gaps in observation pending until reconciled. A receipt can support several descriptions of one outcome without multiplying points, roles or votes.

Use random [swarm-scoped profiles](mycelium-rescue-plan.md#a-username-in-each-swarm). Require explicit confirmation for names matching `[A-Za-z][A-Za-z0-9_]{2,23}`. Enforce case-insensitive uniqueness per swarm and hold retired names for 90 days. Require separate consent for listing, shared membership attribution and live marks. Withdraw locally immediately. Show remote synchronization pending until signed withdrawal or expiry. Resolve historical displays against current consent.

Suppress [rankings](mycelium-rescue-plan.md#standings-and-annual-honors) below ten distinct eligible memberships with positive results for the metric and window. Preserve ties. Close the prior year provisionally on January 1 and finalize after reconciliation. In the [Mycelium-only peer view](mycelium-rescue-plan.md#recognition-inside-monarrbt), require ten distinct current, consenting memberships displaying the same common role on that surface. Suppress identifying combinations even above ten. Otherwise show aggregate coverage or a collection pennant. Never decorate external tracker peers. Trial 30-day diagnostic and 120-day restricted incident retention with explicit dispute holds, compaction and separate settlement retention.

## 8. Production decision and rollback

### Evidence required in order

Run the [live acceptance procedure](../operations/mycelium-qualification.md#live-acceptance-in-order) only for an explicitly authorized cohort. Reuse prior evidence only for the exact tested configuration. The [bundle tool](../../scripts/release/mycelium_bundle.md) currently assembles unsigned directories. Require separate signature, provenance, compatibility and install verification for every advertised Linux, container or macOS route.

1. **Inventory and storage.** Establish independent reads and throughput before enrollment. Require complete traces, negative controls and M3–M6 evidence for all participating routes. Keep unsupported combinations read-only or held.
2. **Live trust.** On both original identities verify live mailboxes, current witness leases, subnet attestations, epoch material, pinned endpoints and profile grants. Observe initial installation and two scheduled renewals without manual intervention or isolated flags. Exercise same-day revision, real UTC rollover, governance synchronization, expiry, revocation and cross-swarm denial.
3. **Tracker.** Use an approved HTTPS test origin, permitted client and independent reader. Verify started, periodic and stopped responses, counters, restart backoff, withdrawn restart permission, continuous service on the other tracker and absence of excluded traffic.
4. **Rewards.** Record shadow results first. Require separate approval before testing any real budget, posting or spend. Prove the complete settlement and correction sequence across original installations. Unqualified rewards stay disabled. Document every outstanding live gate.
5. **Operations.** Run the 25-node failure exercise and a separate continuous 24-hour soak on the candidate. Verify a clean third machine after publisher loss, cold boot, compatibility and metadata-only restore on original inodes. Maintain coverage across actual UTC midnight.

### Fault exercise and performance

| Faults to inject on approved fixtures | Required observation |
|---|---|
| Interrupted enrollment, mixed versions, revoked access, stale mirror or bad announcement | No extra admission, cross-swarm disclosure, unauthorized release or downgrade. Preserve current policy and replay state. |
| Concurrent season and episode, interrupted append, full disk, broker death, duplicate owner and restored clone | One physical instance per distinct local file, one writer at most, truthful held states, no interruption caused to existing valid seeds. |
| Four-hour mailbox outage, ±45 seconds of skew, same-day revision, midnight and a five-node witness group partitioned to three, then two, then restored | No early or expired access, unsafe issuance or false penalties. Measure recovery gaps. Resume permitted work from the same verified offset. |
| Cold disk, unavailable observer, partial service, correction during restart and delayed withdrawal | Separate missing evidence from actual failure. No false strike, duplicate credit, stale display after expiry or lost confirmed terms. |

Before testing, specify data size, warm and cold caches, concurrency, storage class, hardware and sampling windows. Measure search at 100,000 releases, local control latency, time to first useful match and first piece, verified throughput, incumbent latency, p99 settlement time, peak memory per process and time to recovery. Register budgets against the M0 baseline. Restart the full soak after any safety failure or material build change. Never average away a safety failure. Archive a redacted report per package digest, protocol, OS, filesystem, mount, client version and action, with owner, test ID, result, trace location, gaps and recovery drill.

### Product decision

Observe 6–10 operators for comprehension, voluntary follow-up and safe exit. Run a separate [controlled comparison](mycelium-rescue-plan.md#measure-additional-availability) before making effectiveness claims. Preassign eligible editions, group shared failure domains, include nonparticipants and bound missing outcomes. Compare the best unpaid version with baseline, then funded variants at equal budgets. Have an independent client verify the whole edition without the preselected original source. For zero-source restorations, exclude the first returning source. The proposed goal is ten additional independently retrievable editions per 100 assigned at day seven, a positive residual at day 30 and no material displacement or household harm. Report uncertainty, cost and operator burden. Treat a result whose uncertainty spans the target as inconclusive. A 24-hour soak cannot establish that outcome.

### Stop and recovery

**Stop on any identity, storage, privacy, continuity or accounting failure.** Freeze new grants, downloads, allocations, imports and affected publication or spending paths across all clients. Isolate unsafe traffic. Preserve valid readers, accepted terms, evidence, stops and unused funds. Stop only the affected tracker job with `unseed` when needed, verify restart permission and tracker response, and revoke an affected Mycelium export by its own ID.

Reconcile open writers, partials, receipts, aliases and pending operations against the authoritative journals. Roll back only to a compatible four-binary set, retaining a compatible renewal relay and replay journal. Keep the allocation marker and protection seal together. A v4-sealed journal requires a v4-capable broker. If no compatible build exists, preserve safe reads and repair forward. Never reset a journal, restore copy fallbacks or promise a fixed rollback time.

Require a named owner to reproduce the failure, show that the negative control detects it and rerun qualification before resuming the affected capability. Keep independent switches for health, new rescues, freeleech, restoration creation, quotes, reservations, pledges, spending, picks, publishing, invitations, directory, rankings and live marks. Storage enforcement and accepted stops remain in force. **Production remains on hold until the responsible owners review and approve the evidence.**
