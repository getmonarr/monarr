# Collect two rescue observations

Use this step between the [independent witnesses](mycelium-witness.md) and [issuer review](mycelium-review.md). The collector checks evidence for one interval under the current policy. By default it works offline. An explicit [mutual TLS fetch](#fetch-both-reports-over-mutual-tls) connects to two approved witnesses. Neither mode has the issuer key, broker, wallet or budget journal. A successful collection leaves all balances unchanged. The issuer must still verify the service history, edition quality and actor.

## Prepare one private inbox

Use a dedicated account with a trusted parent directory. Set `umask 077`. Create an empty, absolute, canonical directory with mode 0700 outside the storage pool and all other roles. Keep single-link, owner-only regular files with mode 0600. The collector takes an exclusive directory lock, including during preview. Use an authenticated delivery channel. Stage each full input privately on the same filesystem outside the inbox, then rename it into place without replacing an earlier delivery. Do not copy a profile, key, payload, database or witness directory here.

Choose a new 32-character lowercase hexadecimal **award ID** for each interval. Reuse the same ID on retries. The two **job IDs** identify the observations. They differ from each other. The **reservation ID** refers to the original rescue grant and can span several awards.

Provision these three files from trusted operator records before starting the collector.

| Input | Details |
|---|---|
| `reward-trust.json` | 4 KiB. Pin the swarm, issuer, authority and daily limit independently. Both `require_assignments` and `require_bound_review` must be true. Follow the [review schema](mycelium-review.md#stage-private-evidence). |
| `rewards-policy.json` | 16 KiB. Use the same signed policy as both jobs. It must still be valid. Shadow collection is supported. |
| `collection-<award-id>.json` | 72 KiB. A JSON object with `opening` and `closing`, each the complete original signed job object from the issuer's archive. Include `reservation_id` as a string whenever it differs from the award ID. If omitted it defaults to that ID. Do not wrap the jobs in receipts or supply a decision. |

## Offline intake

For **each** job, deliver the following files from the assigned witness, preserving the original bytes. Four files complete the seven inputs. A receipt by itself does not establish a completed observation.

| Input | Details |
|---|---|
| `receipt-<job-id>.json` | Up to 16 KiB. The witness signature binds the job and the exact check bytes. |
| `check-<job-id>.json` | Up to 96 KiB. The canonical signed check published by the worker. Do not reformat or add a newline. |

### Check and publish offline

```sh
myceliumd collect-rescue --collector "$COLLECTOR" --id "$AWARD_ID"
myceliumd collect-rescue --collector "$COLLECTOR" --id "$AWARD_ID" --execute
```

Preview requires all seven files and writes nothing. To start before the last reports have arrived, use the following execution form. Only missing witness files can wait. The optional wait lasts 1–300 seconds. It gives no extra time to the original challenge and cannot extend the review window.

```sh
myceliumd collect-rescue --collector "$COLLECTOR" --id "$AWARD_ID" \
  --execute --wait-seconds 30
```

## Fetch both reports over mutual TLS

Use this optional path for a supervised handoff between three authorized operators. Keep only the three trusted inputs above in the collector inbox. A separate private directory holds the transport configuration. The collector refuses an inbox that mixes local reports with a fetch, even if a single receipt is present. Preview and `--wait-seconds` are available only for offline intake.

Each operator needs an absolute, canonical private directory outside the managed storage pool and the other roles. Use mode 0700 for directories and 0600 for single-link files. Keep six files on each witness through confirmation and any retry. These are `public.json`, `job-<id>.json`, `claim-<id>.sha256`, `snapshot-<id>.json`, `receipt-<id>.json` and `check-<id>.json`. Keep the separate TLS identity and current collector pin available. Once the check commits, the witness can rotate `trust.json` and take its measurement keys offline. Sending the report requires neither the old live configuration nor the measurement keys.

The [signed snapshot](../../crates/monarr-swarm/src/bin/myceliumd/witness/snapshot.rs) stays private to the witness. The server verifies the recorded approvals at the observation time and rechecks the files before sending. A missing, altered or swapped snapshot blocks delivery. Never recreate the snapshot from today's policy or reset the claim. For a known legacy job that predates snapshots, use the seven original inputs for offline review. Quarantine incomplete new jobs. The collector and issuer still apply their own current policies.

Initialize one **new** identity on each witness and a third on the collector. Set `umask 077` on all three. Create the private parent directories first, letting the command create each identity directory.

```sh
# On each witness
myceliumd tls-init --identity "$DELIVERY" --observation-only

# On the collector
myceliumd tls-init --identity "$ROUTES/identity" --observation-only
```

Exchange **only** the public `cert.der` files through an authenticated channel. Independently match each SHA-256 fingerprint to the one printed by its owner. On each witness install the collector certificate as `$COLLECTOR_CERT` outside the witness state. On the collector install the two witness certificates as `opening.der` and `closing.der` under `$ROUTES`. The three keys must differ. The delivery protocol uses pinned mutual TLS 1.3 and a dedicated protocol identifier. An observation identity has no export signer. Its `pair.owner` file binds the identity to this purpose. Preserve that file and never reuse a member transfer identity.

On each witness, start the following command for its own completed job. Both processes must be available together.

```sh
myceliumd serve-observation --state "$WITNESS" --id "$JOB_ID" \
  --identity "$DELIVERY" --collector-cert "$COLLECTOR_CERT" \
  --listen "$ADDRESS" --wait-seconds 120 --execute
```

Use a numeric loopback, RFC 1918 or unscoped IPv6 unique-local address with a port. A zero port requests an available port. Use the actual address in the readiness response. Default lifetime is 60 seconds, configurable from 1 to 300. The server stops after a confirmed delivery, 16 connection attempts or the deadline. It only releases the signed receipt and check for the specified job. It never runs another challenge.

On the collector, put the two approved job IDs and their separate private endpoints in `$ROUTES/routes.json` (maximum 4 KiB). Replace both illustrative addresses and IDs below with records verified independently by the operator.

```json
{
  "opening": {"id":"11111111111111111111111111111111","endpoint":"10.10.0.2:8601"},
  "closing": {"id":"22222222222222222222222222222222","endpoint":"10.10.0.3:8602"}
}
```

The four entries in `$ROUTES` must be exactly `identity/`, `opening.der`, `closing.der` and `routes.json`. Use a separate tree from `$COLLECTOR`.

```sh
myceliumd collect-rescue --collector "$COLLECTOR" --id "$AWARD_ID" \
  --fetch-from "$ROUTES" --execute
```

The [delivery client](../../crates/monarr-swarm/src/bin/myceliumd/collection/delivery.rs) checks the original assignments against local policy before dialing. It has ten seconds to receive both reports in parallel. Each [server](../../crates/monarr-swarm/src/bin/myceliumd/witness/report.rs) checks the original one-use claim, signatures, historical approvals, report age and local pins. Even an expired job needs valid authorization at the sample time. The collector applies the exact joint review window and publishes the same three files as offline collection. Only after a complete, synced publication does it acknowledge both witnesses. Expect `fetched: 2` on success.

A lost acknowledgment can leave a complete bundle in the inbox. Preserve it. Restart any exited report servers for the same jobs, verify any new ports and retry the same award ID. The collector compares the retrieved evidence byte for byte with the existing bundle. Never turn a network failure into a second observation or a second award. Neither delivery nor acknowledgment signs a review, authorizes a transfer or spends points.

## Verify and publish the pair

The [collector](../../crates/monarr-swarm/src/bin/myceliumd/collection.rs) pins input bytes and checks the original directory identity. The [verifier](../../crates/monarr-swarm/src/rewards/allocation.rs) matches the member, lease, swarm, grant, policy, selected edition, manifest, governance digest and revocation sequence. It checks the signed jobs and receipts at the service times. An expired job can document an earlier valid sample. The observations need distinct challenges and witnesses. The interval must be positive, at most one hour, within one UTC accounting day and still inside the 48-hour review window. Separate operator control and continuous service remain independent findings.

On success the command reports `observed_seconds`, `preview`, `collected` and `replayed` alongside `ok`. The time is the distance between verified observations. It is not a credit amount.

Execution publishes a single `evidence-<award-id>/` directory by exclusive rename on a supported filesystem. Privately deliver exactly its three files to the separate [reviewer](mycelium-review.md#stage-private-evidence). Keep the original inputs for reconciliation.

- `opening-<award-id>.json` and `closing-<award-id>.json` contain the original signed checks.
- `assignments-<award-id>.json` contains each archived job paired with its signed receipt.

## Recover after interruption

| State | Action |
|---|---|
| A report is late, no output or staging residue | Confirm the original signed bytes with that witness. Finish delivery and retry the same interval. Never rerun a consumed challenge. |
| All three published files are present | Retry by the original method with current trust and the same inputs. An exact match reports a replay without replacement. If the policy has expired, preserve the archive for review. |
| A hidden `.collect-*` directory remains | Stop the competing process if still running under your control. Preserve the inbox and reconcile the ID with the reviewer and authority. If neither a published bundle nor a downstream decision exists, provision a fresh private inbox from the original trusted inputs and retry the same ID by the original method. Never submit the staging directory. |
| Partial, extra, altered or conflicting output, changed pins or uncertain downstream state | Hold the interval for reconciliation. Preserve the original material. Never overwrite evidence, reset the ledger or use another award ID to bypass the hold. |

The collector cannot establish that an operator supplied the latest revocations or that a prior interval remains unpaid. The issuer verifies current standing. Only the single [budget writer](mycelium-rewards.md#reserve-once-across-installations) decides whether funds are available and prevents overlapping service or repeated credit.
