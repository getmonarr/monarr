# Mycelium membership renewal

## Why a polling mailbox could coexist with an expired membership

The installed Fly.io clients ran an older embedded Monarr swarm. Their CAPMail bridge handled beacons, direct pings, replies and catalog announcements. No handler requested a new standing lease or daily operational key. The [handoff](../design/monarr-swarm-handoff.md) recorded that expiry before these changes. Manual lease installation wrote a fingerprint and the operational epoch route wrote a Vault reference. Boot opened the bearer and key once. A later change to those rows could leave a listener using old material.

The old status also allowed discovery to report connectivity, treated some malformed inbox replies as empty, and could mark a message seen before its effects completed. A recent poll on an installed client establishes neither a successful standalone mailbox login nor a witness decision. The old handoff mentions 24-hour lab leases. The current [lease policy](../../crates/monarr-swarm-crypto/src/certs.rs) caps an ordinary lease at six hours. The [quorum coordinator](../../crates/monarr-swarm/src/quorum.rs) restricts a three-supernode network to seed-only service. Fewer than three cannot issue. The number of member machines says nothing about the number of eligible witnesses.

See the [mailbox upgrade procedure](mycelium-capmail-privacy.md) before changing versions. Discovery and catalog messages now require approved routes on both sides. Membership renewal has its own authority checks.

## What CAPMail proves

The [embedded bridge](../../crates/monarr-swarm/src/capmail_bridge.rs) first matches the configured mailbox to this node's witnessed certificate and its current swarm identity. Before an inbox poll or send, it verifies the server endpoint and identity, then asks for the folder list twice with the same credential. A token must work without specifying a mailbox and with the enrolled address specified. See the [provider selection contract](../../crates/monarr-swarm/README.md#authorize-both-endpoints). A rejected selection stops message access. A signed peer beacon supplies a candidate identity. Later catalog and ping messages require a current certificate or a current supernode, a matching signing key and a revocation check. The signed return address on a ping must match the sender's commitment.

For a new embedded installation set `MONARR_SWARM_CAPMAIL_URL`, `MONARR_SWARM_CAPMAIL_ADDRESS` and `MONARR_SWARM_CAPMAIL_SERVER_KEY` before starting Monarr. Obtain the base64 Ed25519 public key through an independent trusted channel. The last setting adds a check on the first discovery. Leaving it unset preserves earlier deployments' trust on first use. A blank, malformed or conflicting key prevents mailbox use. Once stored, the canonical endpoint including its base path, domain and public key must all continue to match. The environment key cannot replace an existing pin. Investigate a mismatch before migrating trust. Never put the mailbox credential in the public key field.

On the next reconciliation, loss of a readable Vault or the enrolled signer withdraws cached mailbox credentials. Rotation invalidates in-flight selections. A missing mailbox credential alone permits the separate lease worker to continue. A healthy mailbox can still poll with an expired standing lease. A connected indicator requires a recent successful authenticated poll and a matching current identity. Check the lease, epoch and transport fields separately.

## What runs automatically

When the embedded swarm is enabled in a background runtime, [Monarr](../../bin/monarr/src/runtime/bootstrap.rs) starts a [membership worker](../../crates/monarr-swarm/src/live.rs). It runs at startup and normally wakes 30 seconds after a completed check. It wakes earlier for the signed lease midpoint or UTC midnight, rechecks if a pass spans the boundary and shortens the retry delay when an active lease is near expiry. See `membership_renewal.next_check` for the scheduled time. Lock contention, clock drift and network latency can delay installation. It respects the runtime mutation lock, transition guard and shutdown token. It reads Vault again, recovers pending work, verifies the enrolled node key, tries the current peer credentials, and asks the configured issuer for help if needed. A configured CAPMail bridge can start from the enrolled node key and mailbox token while both peer credentials are missing or expired. A mailbox outage alone does not block renewal.

* At half the signed lifetime, normally three hours, the worker requests a successor. Missing, rejected, expired or wrong-day credentials trigger a request immediately at the next check. A current pair stays usable if the issuer is unreachable. The worker does not reset a deadline when it sees the same grant.
* A signed lease alone does not authenticate the bytes supplied as the new operational key. The [package verifier](../../crates/monarr-swarm/src/control/renewal.rs) checks the pinned genesis, membership, current roster, subnet attestations, witness signatures, UTC day, revision, quorum-signed epoch summary and another quorum signature set binding the lease to that specific key. It rejects a member acting as its own witness, revoked identities, stale certificates, a forked revision, reused rotation keys and an active renewal during Cryo-Freeze.
* A previously enrolled revision-zero installation can still load its legacy pair against its original Vault slot, matching bearer fingerprint and current epoch interval until a signed key binding is installed. Legacy metadata cannot establish the key fingerprint. A conflicting legacy beacon is held. After a successful bound renewal, an unbound substitute cannot reopen transport.
* Monarr stages the verified response encrypted under the internal Vault slot `swarm.renewal_pending`. It commits the lease and epoch metadata together in the swarm database. One Vault transaction then replaces both active credentials and clears the exact staged ciphertext. A restart on either side of the swarm commit revalidates the package. The encrypted candidate records the exact Vault versions of the node key, source, lease and operational key. A change during the request or crash recovery invalidates that candidate. An expired or rejected candidate never grants access. Treat pending data as sensitive.
* The peer listener and address book survive renewal. New handshakes check the actual signed day and revision on both ends. Existing sessions cannot inherit broader authority. A key, roster or trust change requires a fresh handshake. Local validity ends no later than UTC midnight. An ordinary peer connection must reauthenticate on expiry. Existing seed-only rights are bounded by the protocol and local validity. No renewal moves, reads, rewrites or duplicates a torrent payload.
* The worker recovers after a UTC boundary when a current signed package arrives. There can be a gap around midnight. A relay that only receives a new file does not send an immediate eviction notice to already connected clients. Distribute urgent revocations through the governance channel and verify enforcement. A missing or invalid roster still requires administrator action.

### Scope

This worker renews the embedded swarm's standing lease and SwarmNoise operational key. The [standalone service](../../crates/monarr-swarm/README.md#authorize-both-endpoints) additionally requires an independent CAPMail login and issuer-approved profile and peer permits. Installing a member lease cannot create these or authorize a reward. The default relay serves previously issued packages. The [coordinator and witness roles](#issue-fresh-leases-using-separate-witnesses) can issue fresh ones. Neither a relay, a mailbox nor a member has authority to invent the next quorum.

For standalone profiles, [opt-in automatic renewal](mycelium-profile-renewal.md) uses the same coordinator and a separate, explicitly authorized profile issuer. It requires a match on the existing actor, scopes and peer pins. Never put a private profile issuer key on the member.

## Provision a member and a relay

1. Preserve the existing enrollment, root pins, private keys, live seeds and original journals. For first enrollment follow the [operator guide](../OPERATIONS.md#check-membership-and-enrollment). Never replace an expired network with a fresh genesis. Keep the member signing key on its own host.
2. Arrange an independent witness publisher for the pinned network. It must provision the member with a signed certificate and lease-bound subnet proofs, and issue a fresh package no later than half-life and at UTC rollover. For an ordinary active network of four supernodes the threshold is two. At five or more it is three. Exclude the anchor and sponsor from lease and key approval. The serving relay must be approved to handle sensitive membership material for that one member.
3. Build the receiver and relay with the locked workspace toolchain. The relay is optional when an existing issuer provides the same HTTPS contract.

```sh
~/bin/cargo-turn build --locked -p monarr --bin monarr --features swarm
~/bin/cargo-turn build --locked -p monarr-swarm --bin mycelium-renewald
```

On the authorized relay host, create a private directory with mode 0700 owned by its service account. Provision the following single-link files with mode 0600. The relay is a single writer. Its address must be explicit and access should be confined to the intended private network.

| File | Contents |
|---|---|
| `config.json` | `swarm_id`, `member_id`, `node_pubkey_b64`, `governance_generation` and a dedicated random `token` of at least 32 printable ASCII characters without spaces. Obtain the public key from independently pinned enrollment. |
| `cert.der`, `key.der` | TLS leaf certificate for this address and its PKCS#8 private key. The supplied relay serves one certificate. Use a matching explicit trust anchor. |
| `bundle.json` | Current approved member package described below. Publish updates by syncing and renaming a new metadata file within this directory. Sync the directory. |
| `nonces.json` | Created by the relay. Keep its replay journal across restarts. Changes to static configuration and TLS identity require a coordinated restart. |

```sh
mycelium-renewald --credentials "$PRIVATE_DIR" --listen "$PRIVATE_ADDR"
```

On the member, import a separate protected JSON document through stdin. It has `url` (absolute HTTPS, including `/renew`, no user information, query or fragment), `token` (the dedicated relay token) and optionally `tls_root_der` (standard Base64 DER trust anchor). If set, this replaces built-in trust roots for this route. Hostname checks remain enabled. Do not reuse a mailbox token, a web password, a node key, a lease or an epoch secret. No automatic discovery from messages, proxies or redirects occurs.

```sh
monarr secrets set swarm.renewal_source --from-stdin < "$PRIVATE_MEMBER_CONFIG"
```

### Issuer contract

The worker sends a bounded HTTPS POST with dedicated Bearer authorization and JSON fields `payload` and `signature`. It signs the canonical JSON payload using the enrolled node key. The payload fields are `domain` (`monarr.swarm.renewal.request.v1`), `swarm_id`, `member_id`, `previous_lease_id` (nullable), `governance_generation`, `epoch_day`, `issued_at` (Unix seconds), and a random UUIDv4 `nonce`. No mailbox secret, old bearer, node private key, torrent or reward data is sent. The [relay](../../crates/monarr-swarm/src/bin/mycelium-renewald/service.rs) enforces member, generation, current UTC day and a 60-second skew limit. It reserves a nonce durably before responding. Rate limits include eight simultaneous connections and 512 accepted nonces per 120 seconds.

A 200 response contains at most 256 KiB. It has exactly six top-level fields.

| Field | Verified content |
|---|---|
| `swarm_id` | Previously enrolled network |
| `membership` | Signed genesis, member certificate and subnet attestations for the new lease |
| `lease` | Active signed `scap1.` bearer |
| `epoch` | Signed `SwarmOperationalEpochSummary` for the same day and revision |
| `epoch_psk` | 32 bytes encoded in padded standard Base64. The all-zero key is rejected |
| `key_signatures` | Independent `WitnessSignature` records over the [lease and key binding](../../crates/monarr-swarm/src/control/renewal.rs) for the installed history |

## Issue fresh leases using separate witnesses

This is an alternative to publishing a new `bundle.json` for every renewal. A member can keep the same HTTPS client configuration. Set the member URL to a coordinator's `/renew` endpoint. A Muddle host can run the coordinator as a separate service with its own address, credentials and storage. No changes to the mail server or billing database are needed. Do not copy mailbox tokens into this service.

**Scope and prerequisites.** Use an existing signed enrollment, a current approved subnet observation and a quorum-signed operational epoch with its corresponding secret. The [issuer](../../crates/monarr-swarm/src/control/renewal/issuance.rs) and each witness start from signed genesis and independently check the full root-signed history through the generation in their own configuration. Each checkpoint can retain or remove existing certificate IDs. This distribution path cannot authorize new keys, restore removed IDs or change the swarm root. Keep the existing identity and journal when a roster changes.

Two enrolled members can renew through a four-supernode roster. The members themselves cannot serve as that roster. With four active supernodes each lease needs two eligible signers. With five or more it needs three. Exclude the anchor and sponsor from signing. A member must have a different identity and key from every supernode. Three supernodes only support the separate degraded service policy. This route cannot grant active standing in that case.

### Prepare each role

Use a separate service account, private directory and HTTPS credentials for each role and member. Use the same ownership and mode rules as the relay. Place each independent witness under its own operator's control. Keep the member signing key on the member host. Keep each witness signing key on its own host. The coordinator handles sensitive epoch material and must be approved for that access.

| Role | Files in addition to `config.json`, `cert.der` and `key.der` | Endpoint |
|---|---|---|
| `relay` (default) | Current `bundle.json` supplied separately | `POST /renew` |
| `coordinator` | `policy.json` and `witnesses.json` | `POST /renew` |
| `witness` | `policy.json`, `identity.json` with just its `id` (certificate UUID) and `witness.der` (that witness's own PKCS#8 signing key) | `POST /approve` |

1. On each host pin the same swarm, member ID, enrolled public key and governance generation in `config.json`. Use a unique random token for each link. A witness token only authorizes the coordinator's connection to that witness. Do not reuse the member token. The witness signing key must be independent of the TLS key.
2. On each host provision the same independently validated authorization in `policy.json` using the table below. The operator is responsible for current eligibility, network observations, revocations and epoch distribution. No network request can supply any of these inputs. Never place this file in a public directory or include it in support logs.
3. On the coordinator, `witnesses.json` contains one array named `witnesses` with two to eight objects. Each has `id` (canonical UUIDv4 of the signing certificate), `url` (absolute HTTPS address ending in `/approve`), `token` and `tls_root_der` (standard Base64 DER trust anchor). Configure enough eligible endpoints to meet quorum, including spares when available. Use separate endpoint origins, trust keys and tokens. The [client](../../crates/monarr-swarm/src/bin/mycelium-renewald/collect.rs) permits only the explicitly pinned root for each endpoint, checks the hostname and disables redirects and proxies.
4. Start witnesses first. Start the coordinator separately. Bind only the intended private interface. The coordinator contacts eligible witnesses concurrently and waits up to four seconds for a complete set. Starting a process verifies its static setup. A positive issuance test is still required.

```sh
# On each witness host
mycelium-renewald --role witness --credentials "$WITNESS_DIR" --listen "$WITNESS_ADDR"

# On the coordinator host
mycelium-renewald --role coordinator --credentials "$COORDINATOR_DIR" --listen "$COORDINATOR_ADDR"
```

| Exact field in `policy.json` | Required value |
|---|---|
| `swarm_id`, `governance_generation` | Pinned network ID and expected integer generation, starting at zero |
| `governance` | Array of signed checkpoint envelopes from generation 1 through the expected generation. May be omitted only at zero. |
| `genesis`, `certificate` | Existing signed genesis envelope and current signed member certificate |
| `subnet` | Independently observed public network prefix serialized as `SubnetPrefix` (IPv4 /24 or IPv6 /48). Never infer it from the coordinator's address |
| `epoch_source` | Omit for an inline schedule. Set to `daily` for [dated files](#use-dated-epoch-files) and omit the two inline rows below |
| `epoch`, `epoch_psk` | Signed summary for the current UTC day and approved revision, plus the same 32-byte key encoded as in the issuer contract |
| `next_epoch` | Optional object containing exactly `epoch` and `epoch_psk` for the following UTC day. Use a distinct random key. |
| `valid_from`, `valid_until` | Unix seconds bounding the authorization. The entire requested lease must fit this window and the certificates' lifetimes |
| `lease_seconds` | Positive integer up to 21,600. Agree on the same duration across all signers |

If authorization ends at midnight and the requested lease lasts six hours, new grants cannot start after 18:00 UTC. Set an appropriate duration within the authorization actually granted. Peer access with the old epoch key still ends at midnight. This release can sign new leases automatically while the authorization is valid. The [automatic publisher and independent witnesses](mycelium-epoch-publisher.md) can generate the next approved operational epoch. Operators can also supply previously issued material. The software cannot generate new witness authority when the original signers are unavailable.

### Stage the next UTC epoch

Use this option on a coordinator and its witnesses when the same roster is authorized for both days. A CAPMail login, a relay or a member alone cannot issue either credential. This procedure lets an operator prepare tomorrow's approved material before the cutover. It provides one day of lookahead.

1. Upgrade the coordinator and all participating witnesses first. Older strict policy readers reject the additional field. Preserve every role's private directory, enrollment pins and `nonces.json`. Check clocks, authorization windows, member and signer certificate lifetimes and the standalone issuer policy. A six-hour lease issued just after midnight requires coverage until just after 06:00 UTC.
2. Keep today's signed summary and key in the top-level fields. Put the authorized next summary and its own 32-byte key in `next_epoch` using the same encodings. The day must be exactly the base day plus one. The timestamp must fall on that day and follow the applicable governance history. Each summary needs a valid quorum. The next revision may start at zero on a new day. Never send these policies through the mailbox or expose the keys in diagnostics.
3. Validate both slots before rollout. Atomically replace each private policy on the same filesystem, witnesses first and coordinator last. A malformed future slot blocks issuance even for today. If needed before the transition, restore the authorized single-day policy while keeping the journals. A live policy change during collection can reject that round. The member must submit a fresh signed request.
4. At midnight each authority [selects the current slot](../../crates/monarr-swarm/src/control/renewal/issuance.rs). It will not issue early, use yesterday's key, skip a day or reuse a key across these slots. A later effective timestamp delays issuance. Verify the new day, revision, remaining lifetime and a fresh peer exchange on both members. The listener can stay bound during a gap in permission to exchange data.
5. For the next cycle, promote the accepted slot unchanged to the top level and supply the following day's newly approved slot when available. Keep all replay and epoch pins. For a roster change prepare new approvals against the new roster. If the next day has no approved slot, the member must wait for one.

### Use dated epoch files

Use this option when the same member authorization covers several days and the approved epoch arrives independently. A publisher can deliver each day's material to the coordinator and every independent witness without rewriting the member's policy. Each service picks the file on the next request. The member still needs automatic renewal enabled, current authorization and a working profile issuer.

1. Upgrade the coordinator and the witnesses. Preserve each private directory, enrollment, roster, issuer policy, witness keys and nonce journal. Use the same signed roster and approved epoch for all members of this swarm. Keep separate operational credentials on separate hosts.
2. In the **coordinator and witness** copies of `policy.json`, remove `epoch`, `epoch_psk` and `next_epoch` completely. Add `"epoch_source": "daily"`. Keep every other field. Mixing the two formats, including an explicit null inline entry, holds issuance. The profile issuer and relay use their original configurations.
3. The authorized publisher supplies `epoch-<day>.json` in each role directory or the local [shared daily directory](mycelium-epoch-publisher.md#provision-one-group) pinned by `--daily-directory`. The decimal day is the Unix timestamp divided by 86,400, rounded down in UTC. For example, for day 21000 the filename is `epoch-21000.json`. Its complete contents are the two fields `epoch` and `epoch_psk`, in the same format as a single approved inline slot. There are no member permissions, paths or lease durations in this file. Keep policy and dated material together within 256 KiB.
4. Use the directory owner's private 0700 directory and single-link regular 0600 files outside all managed media pools. Deliver the material through the approved private channel. Write a new protected file in that same directory, flush it, rename atomically and sync the directory. Stage witnesses before the coordinator. Avoid printing the key in commands or logs. Keep future key exposure to the minimum needed. Retire obsolete files under the authority's retention policy.
5. The [local selector](../../crates/monarr-swarm/src/bin/mycelium-renewald/service/epoch.rs) uses the authority clock. The member cannot request another filename. A missing, inaccessible or invalid file holds new issuance. The governance endpoint can still deliver a signed removal. Installing today's authorized file permits another automatic attempt. At midnight there is no fallback to yesterday. Replacing or withdrawing the dated file in flight invalidates the pending decision if the second read detects the change.
6. Verify fresh lease IDs, matching UTC days, revisions, distinct eligible witness signatures and successful peer reads. For an emergency revision publish a fresh approved key with a higher revision for today. If participants already pinned conflicting material for one revision, move to a new authorized revision. Never delete or reset nonce journals to force agreement. Removing a dated file prevents new grants. Follow the signed withdrawal procedure for existing grants.

**Authority boundary.** The signed summary covers the public beacon. The independent witness approvals also bind the actual key, lease and roster. This mode automates selection and retry. The authorized quorum can [produce and deliver each day's matching material](mycelium-epoch-publisher.md#decision-and-recovery) with the built-in exchange. It cannot be supplied by a CAPMail login. The [issuer](../../crates/monarr-swarm/src/control/renewal/issuance.rs) enforces the original lease, certificate and policy limits throughout. A new daily file cannot extend them.

### Learn about a same-day revision

A successful authenticated coordinator governance poll can include `x-mycelium-epoch` with decimal UTC day and revision separated by a period. The body remains the signed checkpoint array. With `sync_governance` and a pinned `tls_root_der`, embedded and standalone members can request a successor when the revision on their current UTC day advances, even with hours remaining on a lease. An unchanged revision causes no extra issuance request. Missing, malformed, duplicate, unpinned and other-day hints give no early trigger.

The hint contains no key, does not update a trust pin and cannot revoke or authorize anything. The client must still validate the history and obtain the full signed package. Standalone activation also requires the matching profile grant and mailbox check. A refused offer leaves only the rights still valid under the verified history. An unusable hint cannot hide a valid removal in that history. The coordinator can withhold an update, so verify urgent cutovers independently.

### Synchronize a roster change

1. Confirm the latest root-signed checkpoint and current eligibility independently. Use a contiguous chain of at most 64 checkpoints and a policy of at most 256 KiB. Check time ordering, signing root, retained IDs, protocol and any sunset. All clients and approvers need support for the same history before cutover.
2. On the embedded member, enable `"sync_governance": true` in the protected `swarm.renewal_source` JSON and use the exact HTTPS path `/renew`. This option defaults to false for compatibility with preissued relays. The coordinator is the only role serving `POST /governance`. The [worker](../../crates/monarr-swarm/src/live/governance.rs) polls on every pass using the same origin and TLS settings. Each poll signs a fresh request with domain `monarr.swarm.governance.request.v1` and the locally installed generation. The coordinator accepts a current or older generation and reserves the nonce. A poll cannot authorize a lease. Its body contains only the checkpoint array. The optional revision header is advisory.
3. Obtain an approved operational epoch with a higher day or revision and fresh key for the retained roster. Its issuance time and the next lease issuance time must be at or after the latest checkpoint. Update `config.json` and `policy.json` on each retained witness and restart those processes. Update the coordinator last, including the witness list and generation pin. Preserve each `nonces.json`. Remove retired signers from operator configuration and revoke access to retired credentials. The collector also filters out retired signers using the signed roster.
4. Verify `membership_renewal.governance_generation`, `last_governance_sync`, `last_installed`, both TTLs and fresh peer handshakes at both endpoints. A successful poll proves the installed prefix was verified. A coordinator can withhold an update. Compare with the authority's independently observed head. Local checks cannot prove global freshness. A removal takes effect on receipt, so there can be a service gap until a new grant arrives.
5. For standalone profiles, separately deliver the [signed history and updated access grant](../../crates/monarr-swarm/README.md#apply-a-signed-roster-update). CAPMail and independently authorized exports keep their own checks. Changes to membership never request payload operations or modify independent BT jobs.

The [member database](../../crates/monarr-swarm/src/control/renewal/synchronization.rs) verifies the complete response, including the already committed prefix, before appending checkpoints in order. A valid signed sunset remains installed even when the running protocol must upgrade. Interrupted updates resume at the durable prefix. A failed poll prevents a new installation on that pass. The worker retries while retaining any pair that is still valid under the locally committed rules.

Generation zero preserves the original signing format. Later key bindings add `governance_digest`, the final [history digest](../../crates/monarr-swarm/src/control/renewal/governance.rs) over signed genesis and every checkpoint in order. An approval from another history fails even with the same roster, epoch, generation and key. Issuer journals reject conflicting or shorter prefixes on subsequent signing requests. Peer activation checks the binding against the committed generation. A change to the head retires the previous session even when the set of witnesses is unchanged.

### What gets signed and how to stop it

The coordinator authenticates a fresh member request and proposes a random lease ID and issuance time. Each witness authenticates the original signed request against its own pin, checks its own policy and reconstructs the proposed lease. A witness returns signed lease, subnet and key-binding proofs in an envelope bound to the request and member certificate. The coordinator validates every response and the complete package before release. Missing, mismatched and duplicate approvals fail to count. The member independently verifies the result before activation.

Keep clocks synchronized. Proposal freshness is ten seconds. Each process persists the nonce before voting or collecting. An unsuccessful round still consumes the nonce. Allow the worker to make a new signed request. The private `nonces.json` journal also binds that directory to its member, swarm and accepted epoch. It rejects lower revisions, conflicting material at the same revision and reuse of the immediately previous key across an advance. A single directory cannot detect conflicts across separate operators or protect against rollback of the entire host. Preserve this journal across upgrades, restarts and recovery.

Withdraw `policy.json` on the coordinator and witnesses to stop new approvals. Replace policy files by a synced atomic rename. Restart for static configuration changes. A change during collection can incur a failed round. Existing grants remain bounded by their deadlines. For immediate removal, separately distribute and verify governance revocations and rotate affected keys. There is no automatic fetch of revocations from Muddle.

### Test locally without access to the hosts

Run `python3 -B scripts/verify_mycelium_quorum.py --epoch-hint` with `umask 077` to exercise two fresh six-hour leases on an unchanged roster. The harness checks a repeated identical poll, a revision increase, fresh quorum approvals, stable listener addresses and authenticated peer traffic. Run `~/bin/cargo-turn test --offline --locked -p monarr-swarm --lib renewal::issuance` for fixed-clock tests across UTC midnight, including rejection of unapproved or stale inputs.

Run `python3 -B scripts/verify_mycelium_quorum.py --utc-rollover` to exercise recovery from yesterday's expired signed state at revision 7. Two embedded members use today's preapproved second slot at revision 0 and advance to revision 1. The harness checks missing and reused keys, restarts the coordinator, retries recorded requests and verifies the recovered state and peer exchanges. It uses synthetic identities on one host. It does not change the system clock, wait through a real midnight or contact CAPMail. See [standalone permit timing](mycelium-profile-renewal.md) for the separate paired transfer rules.

Run `python3 -B scripts/verify_mycelium_quorum.py --governance` to test a five-to-four roster change. Two embedded workers recover from expired standing, activate a six-hour lease and advance from generation one to two before half-life. The removed signer stays online. The test checks the change from three signatures to two, retained listener addresses, reciprocal peer traffic, replay rejection and fresh standalone permit issuance.

The same rehearsal uses the two final embedded grants to bootstrap new [standalone profiles](../../crates/monarr-swarm/src/bin/myceliumd/pair_lab.rs). It generates local profile keys and mutual TLS identities, obtains reciprocal permits through the issuer CLI and runs the normal CAPMail verification and session refresh against a [test-only HTTPS provider](../../crates/monarr-swarm/src/bin/myceliumd/mail_lab.rs). The fixture supplies an ephemeral TLS root and a loopback address for the fixed test hostname. The profiles have distinct synthetic mailbox credentials. A changed discovery key receives no bearer. A domain-wide token and a swapped token both fail before destination allocation.

Before transferring, each profile obtains a fresh lease, bound epoch and matching short permit. The initial timer wait is accelerated. During a single receive, the sender renews after the first committed block and the receiver after the second. Each new permit requires a fresh TLS handshake. The signed export deadline stays fixed. The receiver continues with the original writer and inode. A [recovery rehearsal](mycelium-profile-renewal.md#verify-locally) repeats activation after an interrupted credential update. The sender keeps its original cross-seed open. After three blocks, the test provider revokes the sender's token. A forced refresh withdraws authorization and the existing channel refuses the next block. Restoring access requires a successful refresh and a fresh handshake. An idle connection opened before revocation remains unusable. The test checks hashes, piece roots, broker allocations, binding counts and zero additional bytes on replay. A separate process watches both directories for temporary entries during refused operations and resume. Run `python3 -B scripts/test_mycelium_pool_observer.py -v` to check the observer itself on macOS or Linux. A real provider may have different selector behavior. Validate the deployed revision independently.

Run `python3 -B scripts/verify_mycelium_quorum.py` for the original failure and recovery cases. The [test](../../scripts/verify_mycelium_quorum.py) creates two distinct member keys, an expired enrollment for each and a synthetic four-supernode roster. The fixture generator exits before the services issue any fresh grant. Real coordinator and witness binaries run in distinct local processes. The test removes quorum, introduces a disagreement about duration, restarts the coordinators, replays the rejected requests and then obtains fresh grants with one eligible witness offline. Both members exchange authenticated SwarmNoise frames in each direction on two revisions. A test operator publishes the independently prepared next revision. The harness presents the final two leases and their subnet proofs to the [standalone offline issuer](../../crates/monarr-swarm/README.md#issue-a-signed-access-grant-offline). It checks rejection of swapped applicants and verifies reciprocal export and receive approvals using test pins. The test does not distribute payloads, require a mailbox or demonstrate independent administration on separate machines.

## Diagnose without revealing credentials

Read `membership_renewal` from the authenticated running service's `/api/v1/swarm/status` or `/api/v1/swarm/diagnostics`. Use `checked_at`, `last_attempt`, `last_installed`, `transport_ready` and both TTLs together. A stale check can indicate a stopped, locked or transitioning runtime. During a worker pass, status, standing and diagnostics report `renewing`, withhold the generation and report transport unavailable. This transient state keeps the previous pass from appearing to validate a new lease. A retained listener can still exist in a held state. A readiness flag alone cannot establish successful peer reads.

| State | Operator action |
|---|---|
| `renewing` | A pass is active. Check again after it completes. Existing authorized transfers can continue subject to their own grants. |
| `current` | Verify positive TTLs, live peer reads and a second successful renewal. |
| `not_started`, `node_key_missing`, `not_enrolled_or_held` | Check module startup, original node key, enrollment, revocations and Cryo-Freeze. |
| `source_missing`, `current_no_source`, `source_invalid` | Check the dedicated Vault source. Active credentials alone will expire. |
| `governance_unavailable` | Check the coordinator role, endpoint, dedicated credentials, TLS, local clock and generation pin. |
| `governance_rejected` | Compare signed history with the committed prefix and check sunset times. Preserve the member database. |
| `issuer_unavailable`, `configuration_changed` | Check relay availability, TLS, token, host clocks, generation, and whether credentials changed during the request. |
| `bundle_rejected`, `pending_rejected`, `newer_bundle_needed` | Check fresh witness material, roster, binding and UTC window. Do not extend timestamps. |
| `activation_held`, `pending_changed`, `storage_unavailable` | Inspect listener availability and both databases. Preserve journals and holds. |

### Rehearse without live credentials

Run `python3 -B scripts/verify_mycelium_renewal.py` from the workspace. Its dedicated test harness builds synthetic membership, tries a wrong token and exercises the production scheduler against the actual relay on loopback. The first grant is deliberately short. The next one changes both lease and key. The [two-host procedure](mycelium-qualification.md#repeat-safely) repeats that exchange over Fly.io private IPv6. Only test binaries contain this synthetic authority. These rehearsals cannot establish that the real witness operators are online.

