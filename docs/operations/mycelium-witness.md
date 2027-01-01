# Running an independent rescue witness

**Use synthetic data or a separately approved shadow pilot.** A witness reports that a particular member answered a challenge for a particular file. Two reports can support a service interval. They cannot establish content quality, continuous availability, who owns the machines or whether the proposed amount is funded.

[Qualification results](mycelium-qualification.md) · [Settlement and accounting](mycelium-rewards.md) · [Assignment format](../../crates/monarr-swarm/src/rewards/assignment.rs) · [Seeder setup](mycelium-responder.md) · [Worker](../../crates/monarr-swarm/src/bin/myceliumd/witness/mod.rs)

## Key custody

Run each witness under its own operator account outside the recipient, reviewer and budget authority. The operator creates an empty private directory with mode 0700. Use an absolute canonical path outside all storage pools and profiles. Keep the directory and all its parents under trusted control. Accept only owner-only regular files with one link. No passwords, signing keys, membership tokens or epoch keys go on the command line.

```sh
umask 077
myceliumd init-witness --state "$STATE"
myceliumd init-witness --state "$STATE" --execute
```

The first command checks the directory. The second creates `observer.pk8` for the SwarmNoise member and `witness.pk8` for signing observations. Supply only `public.json` to the enrollment operator over an authenticated channel. Each witness needs a distinct member ID, lease, member key and roster signing key. The public keys alone confer no standing. Never replace a key to fix a partial initialization or reuse another node's standing token.

For a previously enrolled operator, start with a private directory containing only the authorized `witness.pk8` under that operator’s control. Pass `--use-existing-signer` to both initialization commands. This path checks that key, leaves it in place, creates a new observer identity and exports the pair of public keys. A missing key, a linked file or an existing observer causes a hold. Keep the roster key on its authorized host.

The observer member needs current enrollment under the same signed genesis as the seeder. The separate signing key must already be an eligible active supernode certified in the roster and named by the reward policy. Initialization cannot add a new roster entry to a running swarm. Keep an existing swarm on hold if the intended operator lacks an approved roster signing key.

## What the operator must provision

Use independent operator records for the trust snapshot. **Never install trust, standing or epoch material from the member requesting points.** A supplied job cannot update these pins. The [worker schema](../../crates/monarr-swarm/src/bin/myceliumd/witness/mod.rs) defines the exact field names. Use private delivery, mode 0600, and stage the complete set before starting a job.

| Local file | Contents and checks |
|---|---|
| `trust.json` | Pin `swarm_id`, `root_key`, `issuer_key`, `authority_key`, one literal `endpoint` including port, `target_id` and `target_key`. Include the observer’s `membership` with signed genesis, certificate and subnet attestations. |
| In that same snapshot | Supply `governance_generation`, full signed `governance` history, `governance_digest` from `VerifiedRoster::digest()`, `revocation_delta_seq` and the complete current `revoked` list. Provide `epoch_day`, `epoch_revision`, `epoch_sha256` and UTC Unix seconds `checked_at` and `expires_at`. The snapshot may last at most 300 seconds. |
| `standing.scap` | The observer’s active quorum-signed lease for its own certificate and the current epoch. Both observer and seeder leases must meet the verified governance cutoff. |
| `epoch.key` | Exactly 32 raw secret bytes from authorized local epoch provisioning. The worker checks the operator-pinned SHA-256 and uses the current secret only. Keep this file off public and peer-facing channels. |
| `metainfo.torrent` | Private Mycelium hybrid metainfo only, up to 16 MiB. The issuer binds the complete metadata digest and both info hashes. The worker checks the selected file and pack geometry. No tracker torrent, URL or payload path is needed. |
| `job-<id>.json` | A bounded, signed [assignment](../../crates/monarr-swarm/src/rewards/assignment.rs). The ID is 32 lowercase hex characters. |

The worker checks the signed enrollment, current roster, policy, issuer approval, epoch and locally pinned revocations. It relies on an operator who has reconciled the latest checkpoint and revocation feed. A five-minute validity limit bounds the lifetime of a stale snapshot. The worker does not discover newer records, poll CAPMail, establish the freshness of a restored directory or renew its own lease. Withdraw access immediately on loss of authoritative state. Keep the operational renewal service and membership store separate.

## Issue a funded observation job

Use [`myceliumd issue-rescue-job`](../../crates/monarr-swarm/src/bin/myceliumd/review/job.rs) in the offline [reviewer directory](mycelium-review.md#stage-private-evidence) after the member has [accepted the offer and received its budget commitment](mycelium-rewards.md#fund-an-offer-before-service). Use a new job ID for each observation. A job authorizes one witness to check one file. It creates no network connection or payment.

1. Independently confirm the active member, current lease, wallet, reward scope, route ownership, observer and signing keys, governance and revocations. Verify uploader rights, the full edition, the publisher-signed manifest and the metainfo. Check the current budget statement, open reservation and recovery or stop decisions. A historical commitment on disk cannot tell the issuer whether service should still continue.
2. Keep the issuer's pinned `reward-trust.json` and `rewards-policy.json` separate from the applicant. Stage the original `acceptance-<slot>.json` (32 KiB maximum) and `commitment-<slot>.json` (4 KiB maximum) under the reservation ID. Only a consent signature bound to this exact authority configuration is accepted. Leave the authority key and funding database with the budget operator.
3. Stage `draft-<job-id>.json` under a fresh 32-character lowercase hexadecimal ID. Use the strict [draft type](../../crates/monarr-swarm/src/rewards/assignment/funded.rs). It has the [assignment fields](../../crates/monarr-swarm/src/rewards/assignment.rs) with the unsigned reviewed grant in `approval`. Use the exact signed policy in `policy`. The draft and the resulting signed job each have a 16 KiB limit. Use UTC seconds for `issued_at` and `expires_at`. Start after funding and qualification, within a window of at most 300 seconds. Include the metainfo and signed manifest digests. The endpoint must be a literal approved IP address and port.
4. Preview before execution. Inspect the private draft and the returned deadline, maximum commitment and lease-change flag. Recheck standing if the lease changed. Copy the confirmed digest only after those checks.

```sh
umask 077
myceliumd issue-rescue-job --reviewer "$REVIEWER" --id "$ID"
myceliumd issue-rescue-job --reviewer "$REVIEWER" --id "$ID" \
  --execute --confirm "$CONFIRMATION_SHA256"
```

Preview requires no issuer key. During execution the command rereads the inputs, checks `issuer.pk8`, signs the grant and the enclosing job, then publishes `job-<job-id>.json` without overwriting an existing file. A matching retry during the authorized window verifies the saved output. An expired job requires a fresh decision. Never delete a claim or reuse an old job ID to repeat a measurement.

If signing stops before publication, leave any `pending-job-<job-id>.json` private. The same rule applies to `pending-offer-<slot>.json` and `pending-nomination-<slot>.json`. A matching retry under current authorization can publish the complete staged document after rechecking the inputs. A torn or different document holds that ID for manual review without blocking unrelated requests. Never distribute pending documents. Unknown files, including temporary files from an older release, still require a directory review.

Send only the signed job to the approved witness and [responder](mycelium-responder.md) over their authorized routes. Retain the original job for [collection](mycelium-collection.md). The opening and closing jobs must use different observer identities, observer leases, observer keys and witness signing keys. Keep the target lease, policy, episode, signed manifest, governance and revocation state consistent across an interval. After a target renewal, start a fresh pair. A historical offer may have expired after acceptance. Its signed commitment must prove timely funding and the service window must still be open.

The command supports repeated, individually confirmed issuance. Scheduling future jobs, checking live eligibility and transporting them remain operator responsibilities. The independent witnesses and responder validate their own current permissions before service. Use the [received season exercise](mycelium-rewards.md#follow-the-helper-from-receipt-to-reward) to test this path locally.

## Issue one observation

An external issuer can also use the Rust `Assignment::issue` API with a separately approved route, member, wallet profile, exact target lease and a short UTC validity window within the grant. Supply the observer ID, lease and keys, job ID, active governance digest and revocation sequence, metainfo SHA-256, canonical signed manifest SHA-256, deadline in milliseconds, signed policy and signed probe approval. For the one-use responder, verify uploader authorization and release status first. Both jobs must pin the same manifest. The witness needs only its commitment. The seeder receives the signed manifest through its own approved channel. Issue a different job for each boundary. The issuer must independently confirm route ownership and the target profile. The operator still selects the schedule, issues each assignment and arranges authenticated delivery.

```sh
myceliumd observe-rescue --state "$STATE" --id "$ID"
myceliumd observe-rescue --state "$STATE" --id "$ID" --execute
```

Preview checks local inputs without contacting a peer or creating a claim. Both modes use disposable protocol metadata under the private directory. The worker has no incoming listener and takes no broker socket, seed path or wallet. A live handshake is necessary to verify the remote lease.

Execution durably claims the complete signed job before opening the connection. It challenges eight distinct pieces within the selected file over authenticated SwarmNoise. The network timeout is the lesser of 15 seconds and the remaining assignment lifetime. The worker checks its inputs again before exposing a result.

The [witness timer](../../crates/monarr-swarm/src/peer_transport/observation/timing.rs) includes writes, flushes and receiving the response. A slow wake or an authorization hold cannot restart the wake window. The challenge must leave within that window. The worker checks both members and the reward roles again on each write and flush. A socket becoming writable cannot revive an expired lease or a withdrawn grant in the local snapshot. The burst gets the signed 500–1,200 ms limit. Elapsed time is checked before rounding to wire milliseconds. The service timestamp is taken when the response arrives, before evidence verification and journal work. A check still needs current membership, revocation and policy approval before signing. A missed deadline produces no payable observation. Ordinary journaled peer checks retain their separate strike rules.

On success the worker saves a private [snapshot](../../crates/monarr-swarm/src/bin/myceliumd/witness/snapshot.rs) in `snapshot-<id>.json` with mode 0600. It signs a commitment to the job, check and verified approvals. The record includes sensitive enrollment and governance history, revocations, public pins, endpoint, validity window and epoch coordinates. It omits subnet attestations, operational key and its digest, standing lease, mailbox credentials and private keys. The approval data is limited to 384 KiB and the whole record to 400 KiB. Keep it local.

The worker syncs the snapshot and receipt before publishing the check. It rechecks active authorization and the saved inputs at publication. Wait for the committed check before rotating measurement settings.

| Result | Operator action |
|---|---|
| Signed result | Use [serve-observation](mycelium-collection.md#fetch-both-reports-over-mutual-tls) for one authorized collector or privately deliver `receipt-<id>.json` and `check-<id>.json` to the [collector](mycelium-collection.md). The receipt binds the SHA-256 of the canonical signed job and the exact canonical check bytes. The check contains hashes, proof paths and signatures. |
| Successful replay | Retrying `observe-rescue` still requires valid live inputs. It verifies the committed snapshot, receipt and check. It makes no second connection. A concurrent caller may see a hold before the first caller finishes writing. |
| Claim present and output missing or invalid | Quarantine the partial job. Retain the claim, reconcile with the issuer and use a new authorized job for a new measurement. Never delete the marker to repeat a failed challenge. |
| Job expired | No further dial is authorized. Retain completed evidence and send it for review. A later measurement needs fresh authorization. |

## Arm one observation

For an approved manifest-bound job, start the worker inside the signed validity window. Use the existing preview first. The following execution form waits up to 30 seconds for the seeder to become ready.

```sh
myceliumd observe-rescue --state "$STATE" --id "$ID" --execute --wait-ready-seconds 30
```

The optional wait accepts 1–300 seconds only with `--execute`. It covers readiness and the start of the connection. The job, trust, lease and proof deadlines still apply. The [worker](../../crates/monarr-swarm/src/bin/myceliumd/witness/schedule.rs) pins the original directory, credentials, metainfo and assignment. It rejects a missing manifest commitment before consuming a scheduled job.

1. Confirm the [responder](mycelium-responder.md) has just bound for this assignment, is still running and has current authorization. An old binding record alone cannot prove this.
2. Privately deliver only the matching `job_sha256` from its new `bound-<id>.json` to the witness operator. Compare it to the SHA-256 of the entire canonical signed job envelope. This digest identifies a job. It authenticates neither the sender nor the remote member. Use a trusted channel.
3. Publish those 64 lowercase ASCII hexadecimal characters without a newline in `ready-<id>.sha256` under the witness state. Stage the complete private file and rename it into place without replacing an earlier marker. Keep it unchanged through completion. Supply no address in this file. The signed, independently pinned endpoint remains the only permitted destination.

A missing or mismatched marker before the claim causes a hold without contacting the seeder. SIGINT or SIGTERM cancels the waiter. After claiming, an interrupted observation stays consumed. On success the worker writes the signed receipt, stages the complete check privately, revalidates the inputs and atomically publishes the check. Wait for both files before forwarding the result. If the command loses its response, verify the existing pair by replay while authorized. A receipt without a check is incomplete.

## Collect two reports

Use [collect-rescue](mycelium-collection.md) with the two original issuer assignments and independent signed responses. It can wait for delayed files or retrieve both reports over separate authenticated connections. Preserve the six [report files](mycelium-collection.md#fetch-both-reports-over-mutual-tls) including the signed snapshot until delivery and retries are complete. To retry after changing the live inputs, run `serve-observation`. The reviewer supplies the service decision separately. A job, ready marker or receipt cannot release funds.

## Require both receipts for funding

For a **new** dedicated budget, set both `require_assignments` and `require_bound_review` to `true` in `reward-trust.json` before initializing the ledger. The ledger commits this setting. Removing it later fails the journal check. Historical journals without the field retain their original commitments and accept legacy evidence. Never initialize a second budget against the same funds to change the setting. Reconcile existing obligations and prepare a separately authorized cutover.

Have the [offline issuer](mycelium-review.md) review the service and sign the award together with both assignments. Provide the resulting signed review and `assignments-<award-id>.json` to the [offline authority](mycelium-rewards.md#reserve-once-across-installations). The bundle has `opening` and `closing` objects. Each contains the original signed `job` and its signed `receipt` as JSON objects. No local credentials or epoch secrets belong in this bundle. The signed review already contains the two checks.

The authority matches both jobs to the reviewed grant, target, profile, lease and policy. It verifies each job at the signed time of service. Timely checks can be reviewed after their jobs expire while the overall award and policy remain valid. The two assignments need distinct IDs, observer identities and signing keys and must cover the same metainfo. The journal includes the pair in its evidence digest. Preview, allocation and recovery need the same verified evidence. The resulting wallet claim uses the existing format.

## Rehearse locally

```sh
python3 -B scripts/verify_mycelium_rewards.py --independent
```

The [verifier](../../scripts/verify_mycelium_rewards.py) starts two real worker installations with private directories and sanitized environments. The harness first exercises an absent and a mismatched readiness marker. Two processes then race to execute each job after a synthetic CAPMail refresh. The collector waits for a delayed receipt, then repeats the exercise in a fresh inbox using two pinned connections. Only the retrieved evidence goes to review after matching the offline result. An opaque loopback relay accepts one connection per job and checks that none remain queued after all retries. The [synthetic roster](../../crates/monarr-swarm/src/bin/myceliumd/auth_fixture.rs) uses the witnesses’ public keys. A [separate issuer](../../crates/monarr-swarm/src/bin/myceliumd/service_probe/operator.rs) signs the enrollment, policy, probe and jobs. The recipient checks each returned signature against its original job and a conflicting job. The real control client invokes the [one-use seeder command](mycelium-responder.md) in the test-enrolled recipient. An interruption after binding checks that withdrawal of mailbox access closes an idle peer. The separate budget process verifies both receipts before reserving the award.

All processes share one host and operating-system account. Directory separation tests the data flow. It provides no isolation against a malicious process with the same OS permissions. The harness controls the roster, test service history and decision. The issuer key stays with the issuer and its offline review command. Independent live operators, live mailbox access, external tracker authorization and a dedicated funded ledger remain release gates.

