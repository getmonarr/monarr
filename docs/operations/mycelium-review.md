# Review a rescue before reserving points

A member can serve data and submit a claim. Only the swarm issuer can approve that service. A separate authority owns the budget. The [review command](../../crates/monarr-swarm/src/bin/myceliumd/review.rs) runs offline on the issuer's system. It cannot change a wallet, issue a lease, contact a tracker or write a payload. Leave the pilot unfunded until the [release gates](mycelium-qualification.md#live-acceptance-in-order) pass.

To issue an observation against a funded offer, follow [the issuer procedure](mycelium-witness.md#issue-a-funded-observation-job). Keep those original jobs for the independent review below.

## Establish who did what

1. Confirm the member ID and member key on the swarm roster. Match the wallet profile, lease and reward scope to the authenticated grant. Use the original private enrollment records and current revocation history. A display name, upload description or tracker count cannot establish the actor.
2. Check the original approved manifest and metainfo against the catalog and the full edition review. For a pack, verify the specific episode, root, size and file position. Reuse the canonical edition ID across trackers. Do not stage media in the review directory.
3. Retrieve the two issued jobs from the issuer's archive and the original signed checks and receipts from the [witnesses](mycelium-witness.md). Confirm both routes, witness operators and observation times against the assignments. Split service at UTC midnight, lease replacement or a governance or revocation change. Use fresh observations for the next eligible interval.
4. Verify the service and authorization history between observations. Two samples establish service at two instants. They cannot establish uninterrupted service or the quality of the full edition. Hold the decision if either is uncertain. Check the grant's acceptance health, rescue window and any recovery cutoff before approval.
5. Obtain the prior qualified seconds on this reservation from the single budget writer. Include zero-credit intervals. Recompute the amount in integer milli-BP with the [approved rate](mycelium-rewards.md#inspect-without-issuing-points). At 38 milli-BP an hour, the first 90 seconds earn zero and the next five earn one. The writer will independently compare the prior seconds, overlaps and daily limits inside its transaction.

If the member renewed after closing, use the original service lease throughout review and allocation. Keep the original target in both assignments. The wallet verifies [successive approvals](mycelium-rewards.md#lease-changes-and-older-evidence) locally before a delayed payment. A renewal during an open interval requires a new pair of checks.

## Stage private evidence

Use an absolute, canonical directory outside all profiles, pools and the budget journal. Reserve it for the reviewer, with mode 0700. Use regular single-link files owned by that account with mode 0600. The command rejects aliases, unknown entries and mixed roles. Keep the issuer key on the issuer's system. Never include a bearer, membership key, epoch key, witness secret, budget signer or media file. Use a fresh 32-character lowercase hexadecimal award ID for each interval. Reuse that ID on retry.

| File | Input and limit |
|---|---|
| `reward-trust.json` | Independently pin `swarm_id`, `issuer_key`, `authority_key` and `daily_mbp`. For a new budget set both `require_assignments` and `require_bound_review` to true. 4 KiB. |
| `rewards-policy.json` | Exact signed policy used by both witnesses. 16 KiB. |
| `decision-<id>.json` | Operator's [Decision](../../crates/monarr-swarm/src/rewards/allocation/review.rs) for one interval. 4 KiB. |
| `assignments-<id>.json` | Objects `opening` and `closing`, each containing the signed `job` and its signed `receipt`. 72 KiB total. |
| `opening-<id>.json`, `closing-<id>.json` | Original signed witness checks for those jobs, named here by award ID. 96 KiB each. |
| `issuer.pk8` | Existing issuer signing key in PKCS#8 DER format. Execution only. 1 KiB. |

Construct the decision from independently trusted records. Reject additional fields. Preserve the types defined in [Member and Grant](../../crates/monarr-swarm/src/rewards.rs).

| Fields | Source |
|---|---|
| `id`, `target`, `grant` | Award ID, complete Member and original approved Grant payload. The member includes swarm ID, issuer key, member ID, member key, profile ID and lease ID. |
| `opening_job_id`, `closing_job_id` | Different assignment IDs, in service order. |
| `manifest_sha256`, `metainfo_sha256`, `governance_digest`, `revocation_delta_seq` | Approved file and governance references shared by both jobs. Require the signed manifest digest. |
| `prior_service_seconds`, `authorized_mbp` | Nonnegative integers. The price is the difference of the rounded-down cumulative amounts before and after the interval. |
| `approved_at`, `valid_until` | UTC Unix seconds. Approval follows the closing check. Expiry must fit the signed policy and be within two days of the closing observation. |
| `continuously_authorized`, `reviewed_full_edition`, `service_confirmed` | Explicit operator findings. Each must be true. Never infer them from a successful probe alone. |

For a new strict review, use the [collector](mycelium-collection.md) to prepare the assignment pair and both checks from the two original jobs. For both offline intake and [authenticated retrieval](mycelium-collection.md#fetch-both-reports-over-mutual-tls), deliver only the three published files to this directory. Keep all transport identities outside the reviewer. The reviewer supplies its own trust, policy, decision and signing key. Collection cannot approve eligibility or set a price.

## Preview, sign and deliver

```sh
myceliumd review-rescue --reviewer "$REVIEWER" --id "$AWARD_ID"
myceliumd review-rescue --reviewer "$REVIEWER" --id "$AWARD_ID" --execute
```

Preview validates the evidence and returns the proposed amount without reading a private key. A shadow policy can be previewed. Signing requires an active posting policy and the correct issuer. Execution rechecks the input files and writes only `review-<id>.json`. A successful retry verifies the existing bytes. Incomplete output, changed evidence, an expired approval or an inconsistent amount holds the operation. Preserve the original records and reconcile the ID before any recovery. A process holding the same OS privileges can change the input directory. Use a dedicated account with trusted storage and an authenticated handoff.

Send only the signed review and the exact assignment bundle privately to the [budget authority](mycelium-rewards.md#reserve-once-across-installations). It already has its own pins and signed policy. The issuer signs the canonical tuple of domain `monarr.mycelium.rescue-review.v2`, award and assignment pair. The three prior balance fields are zero. The authority supplies the real balances under lock and verifies both receipts again. It delivers the existing wallet claim format. No signing key moves between roles.

**Compatibility.** A new journal with both pins rejects award-only v1 approvals even with valid receipts. Changing either pin after initialization invalidates the scope. Existing assigned journals without `require_bound_review` retain their previous commitments and can process either signature with both receipts. Journals without assignments cannot process v2. Keep historical obligations on their original ledger. Never start another writer on the same budget.

**Local rehearsal.** Run `python3 -B scripts/verify_mycelium_rewards.py --independent`. The [disposable issuer](../../crates/monarr-swarm/src/bin/myceliumd/service_probe/operator.rs) accepts only the scripted lab sequence under a fresh key. The harness supplies the operator findings for a known synthetic episode. The real offline review, allocation and wallet commands process the result. The lab shares a host and account and supplies its own roster and epoch. It cannot certify independent administration or a live operator's judgment.
