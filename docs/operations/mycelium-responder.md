# Answering a rescue witness with myceliumd

**Shadow qualification only.** One approved observer can request a proof for a single file in one existing torrent. A successful answer means the daemon returned the requested proof. A witness must still check it and sign a receipt. The wallet and budget authority make separate decisions.

[Worker setup](mycelium-witness.md) · [Approval schema](mycelium-broker-seeding.md#configure-an-embedded-reader) · [Control service](../MYCELIUM_LOCAL_SERVICES.md) · [Qualification](mycelium-qualification.md)

## Preconditions

Use an enrolled Unix profile with a current CAPMail session, the reward scope, active standing, current governance and an issuer-approved manifest. A new private catalog can import that single release through the command below. Each non-padding file must already have an approved Mycelium owner in one storage pool. Leave MonarrBT jobs and their owners in place. A paired transfer grant, an ordinary local binding or a wallet balance alone cannot enable this listener.

Prepare an absolute canonical directory `RESPONSES` outside storage. Make it private to the service account, mode 0700. Keep it stable for this profile. The durable claims in it prevent retrying a consumed job. Start the daemon with these explicit options.

```sh
myceliumd --socket "$CONTROL" serve --profile "$PROFILE" \
  --capmail --storage-socket "$STORAGE" --rescue-dir "$RESPONSES"
```

The rescue listener remains closed until a local operator executes a specific job. Check `status` for `rescue_responder_configured`. Only the control socket accepts commands. It takes a 32-character lowercase hexadecimal ID. A caller cannot choose an input directory, storage path, network destination, witness key or piece range through the command.

## Prepare one job

The issuer and operator coordinate with the [independent witness](mycelium-witness.md). Create `$RESPONSES/$ID` as a private directory. Stage each input as an owner-only regular file with a single name and mode 0600. Use authenticated private provisioning. Reject stale or conflicting approvals.

| File | Source and checks |
| --- | --- |
| `job.json` | The same complete, signed assignment delivered to the witness. Its target must match the current wallet profile, swarm, issuer, member key, member ID and lease. |
| `manifest.json` | The original publisher-signed release manifest. The issuer must verify publication rights, uploader identity, content review and active status before committing to the exact signed manifest in `manifest_sha256`. Both assignments must use the same commitment. |
| `approvals.json` | Exactly one [broker approval](mycelium-broker-seeding.md#configure-an-embedded-reader). A season requires the full ordered list of real files, even when the reward covers just one episode. |
| `<info_hash_v1>.torrent` | The private hybrid metainfo already approved for that swarm. The signed job commits to its complete SHA-256. |
| `epoch.key` | Omit this file for a [renewed member](mycelium-profile-renewal.md) using the authenticated profile key. Legacy profiles require the current 32 raw epoch bytes from the approved control plane. Any supplied key must match the signed renewal when present. Keep it out of logs and command arguments. |
| `consent.json` | Independent local authorization. Obtain pins from the approved routing, governance and storage records. Never accept a consent file supplied by a remote peer. |

The [consent schema](../../crates/monarr-swarm/src/bin/myceliumd/responder/mod.rs) rejects unknown fields.

| Fields | Meaning |
| --- | --- |
| `job_sha256`, `approvals_sha256`, `epoch_sha256` | Lowercase SHA-256 in hex of the complete canonical signed assignment, exact approval file bytes and raw epoch bytes respectively. Verify the selected episode, observer, route and holdings before approving the digests. |
| `authority_key` | Independently trusted settlement public key matching the signed policy. |
| `listen` | The exact private IPv4, unique local IPv6 or loopback socket in the approved assignment. The test relay can forward to an ephemeral port on the same loopback IP. Wildcard and public addresses are refused. |
| `governance_generation`, `governance` | Current generation and the complete ordered checkpoint chain after genesis. At genesis use 0 and an empty array. The profile history, signed job and session must agree. |
| `revocation_delta_seq`, `revoked` | Exact current sequence and the full set of denied identifiers. Omitting a recorded revocation holds the proof. |
| `epoch_revision` | Current revision for the UTC day on the standing lease. |
| `checked_at`, `expires_at` | UTC seconds. The snapshot is valid for at most 300 seconds and must cover the end of the assignment. |

## Check the member's receipts

Use the enrolled profile's local control socket. Compare its profile and storage pool IDs with the trusted enrollment and the broker before continuing. For **each real file** in catalog order, check for an existing signed binding. If it is missing, bind the verified object using the ID and digest obtained from storage. This adds a reference to existing bytes. Preserve all original paths and tracker owners.

```sh
myceliumd --socket "$CONTROL" status
myceliumd --socket "$CONTROL" bindings
myceliumd --socket "$CONTROL" bind --object-id "$OBJECT_ID" --sha256 "$FILE_SHA256"
myceliumd --socket "$CONTROL" inspect --id "$BINDING_ID"
```

Use the returned binding ID with the `mycelium:` prefix as the owner in the approval. Verify the complete ordered approval again and regenerate local consent if any owner changes. A different profile's valid reference to the same object cannot authorize this member. Do not copy a signing key, edit a journal or detach another owner's reference to fix an error.

Both commands below, including their previews, require [active signed receipts](../../crates/monarr-swarm/src/bin/myceliumd/responder/bindings.rs) for the entire pack. The daemon checks the storage pin, signer, binding ID, object ID, size, full-file digest and file root. It skips virtual padding. A mismatch at admission returns `rescue_binding_held` before inserting a record or consuming the assignment. Check the original profile, pool and receipts. An incomplete or released binding cannot count.

While answering, the daemon checks for journal changes before committing the claim, while waiting for the peer and at proof checks. A change triggers another receipt check. Releasing any included episode stops eligibility even if another tracker can still serve it. An unrelated binding can change without cancelling the proof. A spent claim stays spent if a later check fails. The journal attests to local authorization. The live broker and witness independently check the actual service.

## Admit one release

```sh
myceliumd --socket "$CONTROL" import-rescue-manifest --id "$ID"
myceliumd --socket "$CONTROL" import-rescue-manifest --id "$ID" --execute
```

Preview reports whether the exact active record already exists. Execution can insert a missing record and its ordered real files into the **local** catalog. It preserves the original publisher signature and uploader attribution. It confers no publishing permission, sends no announcement, creates no payload and earns no points. An exact retry succeeds without another insertion. A signed job lacking the manifest commitment remains readable for historical evidence and cannot admit a release or enable this responder.

A conflicting release, mismatched file order, old sequence covered by the feed, existing tombstone or quarantine blocks a new insertion. Investigate the catalog before proceeding. An isolated record proves nothing about intervening catalog events. The `status` field `catalog_sync_cursor` reports the actual feed position separately from `catalog_sequence`, which can reflect a local release. A missing cursor on a healthy, empty feed starts at zero.

## Preview, execute and recover

```sh
myceliumd --socket "$CONTROL" answer-rescue --id "$ID"
myceliumd --socket "$CONTROL" answer-rescue --id "$ID" --execute
```

Preview checks the session, issuer, approval scope, metainfo, profile history and catalog record. It opens no listener and needs no live broker connection. Execution checks the live catalog and each existing binding, rechecks the torrent through storage descriptors and opens one listener. The transfer journal and staged torrent metadata live in temporary private state. It never asks storage to acquire, write, duplicate, repair, move or detach a payload. A failed recheck leaves existing tracker sessions alone.

The command allows 90 seconds overall. A large or slow pack may exceed that limit. The connection and exchange have at most 30 seconds combined, bounded by the assignment expiry. The observer must use the current epoch, exact active lease and key. The only allowed exchange is one wake followed by one challenge for eight distinct pieces of the selected file. Other frames are rejected. The witness receives sample data in memory and retains only hashes and signatures as evidence.

The [responder](../../crates/monarr-swarm/src/peer_transport/observation/responder.rs) starts a monotonic timer when it receives a complete request. The 15-second wake includes checking the current pack and waiting for the challenge. The signed 500–1,200 ms burst includes live authorization, reading the selected pieces, generating and signing the proof, writing the response and flushing the stream. Every write or flush checks both members against the in-memory trust state. A blocked send cannot resume under an expired, withdrawn or replaced managed credential. The daemon still checks external authorization separately before each reply. The reported seeder time is sampled before signing. The [witness](mycelium-witness.md) enforces its own full exchange time independently.

A pack recheck still reads the actual file through the broker. During the challenge, the [verified digest records](seed-reader-pins.md#checking-a-season-pack) allow the broker to inspect adjacent files without repeatedly reading every byte of an unchanged episode. The proof still requires bytes from the selected pieces.

A private `answered-<id>.sha256` records consumption before the first handshake. After the claim is durable, `bound-<id>.json` records the local address and job digest. This is a historical marker. It cannot confirm a live listener, completed response, receipt or award. For an [armed witness](mycelium-witness.md#arm-one-observation), confirm the fresh binding, current authorization and live process. Deliver the matching job digest through an authenticated channel to the witness operator. Keep the local address private. Have the observer connect promptly. Only one job can be active per daemon. The transport rechecks authorization before responding.

### When the mailbox refreshes

The daemon normally checks CAPMail every 60 seconds. A pending proof waits for a check in progress. If the original session remains valid and the same credentials, grant, lease, governance and epoch still apply, the attempt can continue under the same ID. Before committing the claim and before each reply the daemon checks the owning profile for revocation, a freeze or a changed approval. The mailbox check never issues a new lease or distributes an epoch key.

A failed or cancelled check discards the pending authorization. So do session expiry, a replacement token or grant, and a governance change. A later successful login cannot recover a consumed ID. The command and witness deadlines keep running while checks are pending. The live profile database check has a two-second deadline. A slow CAPMail check can still exceed a witness deadline. The rehearsal forces a refresh after binding. Test actual background timing and full pack rechecks on the deployment hardware before rollout.

### Retrying after an interruption

If the command fails before a claim exists, correct the cause and repeat preview while the job is valid. If either marker exists, preserve both the evidence and the storage bindings. Reconcile with the witness. Obtain a new approved ID if a new measurement is needed. Never clear claims to retry, restore an older claim directory or run separate copies of this profile. The operator must retain a single trustworthy claim history. There is no cross-host lock over replicated state.

## Local rehearsal

Run `python3 -B scripts/verify_mycelium_rewards.py --independent`. The real control client talks to the daemon handler in a test-enrolled recipient with an empty catalog. The test imports one signed record, checks that the feed cursor stays at zero, then verifies refusal of an altered manifest. Each of two independent observers waits for the seeder to reauthenticate after binding. The test verifies that the original claim and endpoint survive the refresh. It revokes the test mailbox during a separate idle connection and requires the socket to close before the next proof. An opaque loopback relay records incoming witness connections. Each independent worker retains its own signing keys. The [issuer review](mycelium-review.md) runs separately from the recipient under the same test account. The production CAPMail provider, live distributed key delivery and independent funded operator accounts are outside this exercise.

