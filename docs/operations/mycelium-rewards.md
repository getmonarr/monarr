# Mycelium rescue settlement

`myceliumd` can verify an independently authorized rescue award and post its supplement to the authenticated member's private Mycelium ledger. Each claim needs evidence for **one complete reviewed file**. [Grouped claims](#paying-for-a-reviewed-season) can cover an entire edition using separately verified episode shares. A transfer, an upload, a local receipt or a duration claimed by the member earns nothing on its own.

**The default is shadow.** No scheduled mint or transfer hook runs. The daemon needs both a signed policy that permits posting and an explicit `--post` command for a new award. An absent policy, a missing proof or an inactive membership leaves the ledger unchanged. No external tracker ratio, cash balance, invitation right or public recognition changes.

The wallet checks the active CAPMail session again at the commit decision, including for a preview or replay. It requires the same issuer, swarm, member ID and key, profile, lease and `reward` scope. A withdrawal while the operation is queued rolls back the interval and both ledger legs. The receipt signer checks the session again before signing. After a denial inspect the current lease and authority, then reconcile the original claim ID before retrying.

Acknowledging a payment that already exists checks the current member, login token and lease in the same database transaction that reads the posting. A revoked profile, sponsor or cluster, a replaced session, or a stale login can prevent acknowledgment. A fresh approved login for the same member can confirm a prior posting without earning or spending a second time. See the [wallet renewal tests](../../crates/monarr-swarm/tests/reward_checks/renewal.rs).

For an episode accepted over a paired connection, the [proof responder](../../crates/monarr-swarm/src/bin/myceliumd/responder/bindings.rs) checks the authenticated member against the original recipient, including when a member reused an existing local file. A new approved lease for the same issuer, swarm, member and key is valid with a current assignment. Changing the account on the same profile cannot transfer its paired receipts. Missing recipient evidence, isolated transfers and changed transport pins prevent a proof. A purely local file remains subject to the signed binding and assignment checks.

## Inspect without issuing points

Use the running daemon's private local control socket. These commands require no member credentials.

```sh
myceliumd --socket "$SOCKET" rewards status
myceliumd --socket "$SOCKET" rewards quote --size-bytes 10737418240 --seeds 4
```

Status reports the default mode and whether the operator has installed a policy file. File presence alone confers no authority. The quote is an estimate based on operator input. At four holders, 10 GiB estimates **1,117 milli-BP per verified hour**, or 26.808 BP over 24 verified hours. Ordinary earnings stay separate. The [approved tier schedule](../design/mycelium-rescue-plan.md#tiered-seeding-bonuses) and [rate implementation](../../crates/monarr-swarm-econ/src/mint.rs) use a 50 MiB floor, reduced to 5 MiB for audio and ebooks. The extra size-only units are 4, 4, 3, 2 and 1 at verified counts 0, 1, 2, 3 and 4. At five or more the supplement is zero.

## Before importing

1. Use an authenticated profile with current CAPMail access, membership certificate, standing lease, verified network prefix and explicit `reward` scope. The service uses the [existing authorization gate](../../crates/monarr-swarm/src/bin/myceliumd/auth.rs). The authenticated profile key and swarm membership key are distinct.
2. Obtain an issuer-signed policy and a separate, signed award through the swarm's authorized private channel. The policy issuer, settlement authority and two witnesses must have distinct, active roster keys. The member, their sponsor and their cluster anchor cannot fill these roles. Never install their private signing keys on the receiving profile.
3. Have the coordinator reserve the exact member, edition and interval against the swarm's global budget in advance. It must group aliases and pack overlaps, exclude invalid contributions, verify continuous permission and service, bind current health at acceptance and account for all prior system-funded awards. The daemon checks the signed totals against its own ledger. A single household cannot observe allocations at other installations.
4. Place `rewards-policy.json` and `reward-<id>.json` directly inside the daemon's private profile, outside any payload pool. Use regular single-link files owned by the daemon user with mode 0600. The policy limit is 16 KiB, the award limit 96 KiB. The ID is exactly 32 lowercase hexadecimal characters. Keep the files private. They contain account, release and evidence identifiers. They contain no torrent payload, bearer token or private key.

## Measure actual peer service

For a separately operated process, see [running an independent rescue witness](mycelium-witness.md). The `myceliumd init-witness` and `observe-rescue` commands use a dedicated private directory. A new allocation journal can require both assignment receipts. The worker needs no wallet access.

The [witness API](../../crates/monarr-swarm/src/peer_transport/observation.rs) runs on an independently operated `SwarmPeerTransport`. It uses the authenticated SwarmNoise route. The pinned TLS file-sharing route in the standalone daemon does not act as a witness. Never put a witness key on the seeder to make it eligible.

1. Establish the reviewed member ID, member key, profile, lease, swarm and pinned issuer independently. The operator must authorize the peer endpoint and check it against the directory. Use the private hybrid metainfo for one complete, approved file. The signed policy names both witnesses and the budget authority.
2. Obtain the issuer's bounded `SigEnvelope<Grant>` for this swarm with domain `monarr.mycelium.rescue-probe.v1`. Build a `RescueProbe` with that approval, the trusted member, the policy and the approved 500–1,200 ms burst deadline. The approval authorizes measurement only.
3. Call `SwarmPeerTransport::observe_rescue_service` at each boundary with a distinct witness and its signing key. Keep the keys separate. The implementation samples eight distinct pieces, opens an authenticated session and checks the seeder ID, key, standing, lease, roster roles and revocations. It sends a fresh challenge after wake-up and checks timing, peer signature, piece digests and actual first-block data against the file root. A file with fewer than eight pieces cannot pass this measurement.
4. Deliver the returned signed `Check` privately to the reviewer. It carries leaf hashes and proof paths. No payload file is created by the witness. The observation does not enter the request bounty journal or a wallet. A failed check cannot issue an award. Split intervals at UTC midnight. An epoch and observation day mismatch requires a fresh measurement.

A wake request expires after 15 seconds and belongs to one local transfer generation. The responder checks that generation and the serving state again when the challenge arrives and after reading the proof. Pausing, replacing or rechecking the transfer, or enabling Cryo-Freeze, can stop a pending check. Wait for a serving transfer and start again with a fresh wake and challenge. A refusal earns no service credit.

The [proof responder](../../crates/monarr-swarm/src/peer_transport/pos_proof.rs) reads the selected pieces in 16 KiB blocks and checks the upper branches from the private torrent's piece layers. This also applies above 64 MiB. A legacy responder that omits mandatory proofs cannot satisfy the new verifier. Existing digest-only multi-file responses do not qualify for rescue points. Boundary samples prove that the named peer served the requested blocks at those times. Content review and evidence of continuous availability still require independent evaluation. Operators choose the schedule, provision signed jobs, arrange authenticated delivery and review service. An [armed witness](mycelium-witness.md#arm-one-observation) can wait for a particular responder. The [offline collector](mycelium-collection.md) can then gather and verify the two reports automatically.

### Episode selection

For a standalone file omit `grant.pack`. Its signed representation stays unchanged. For a season, obtain an issuer-signed [selection](../../crates/monarr-swarm/src/rewards.rs) for one complete reviewed episode. The two info hashes still identify the exact pack. Keep the same canonical edition ID used for this episode in any other release. Use the selected episode’s root and unpadded length for `pieces_root` and `size_bytes`.

| Signed field | Meaning |
| --- | --- |
| `pack.file_index` | Zero-based catalog index among real files, excluding padding |
| `pack.first_piece` | First global torrent piece for this file. Sum each preceding file's length rounded up to a whole number of pieces |
| `pack.file_count` | Number of real files |
| `pack.total_bytes` | Sum of all real lengths, excluding alignment zeros |

A witness samples eight distinct pieces inside that episode. A shorter file cannot qualify under this policy. The signed transcript retains the global piece positions. The verifier subtracts the starting piece to check each leaf against the file's own root. The wallet requires a complete active catalog for pack claims, including previews and replays. The independent allocator checks the signed bounds and evidence. It has no local copy of the member's catalog.

**Legacy awards.** Without a reviewed coverage map, one member can have one overlapping paid place per pack torrent. The edition ID and file root also block simultaneous credit for the same episode in another wrapper. [Wallet regressions](../../crates/monarr-swarm/tests/reward_checks/pack.rs) cover index substitution, catalog conflicts, duplicate credit and restart.

### Paying for a reviewed season

See the [local qualification results](mycelium-qualification.md#what-a-season-earns) for the timed two-file check and the separate wallet restart test.

Use the same updated binaries on the issuer, observers, responder, allocator and recipient. For a grouped pilot sign a policy with `terms.require_coverage=true` and use an allocator initialized with both `require_assignments` and `require_bound_review`. Missing coverage then holds both pack and standalone jobs. Omitted fields retain earlier signatures. Keep historical terms and payments intact. Never put two independent allocators in charge of overlapping work.

1. Review and version a canonical edition. Assign a stable 64-character lowercase hexadecimal `budget_id` distinct from each episode ID. Supply `grant.coverage_v1.budget_id` and `grant.coverage_v1.files`. Each file entry contains `edition_id`, `pieces_root` and `size_bytes`. Use all real files in pack order, excluding padding. IDs and roots must each be unique. Review repeated payloads before enrollment. Storage remains untouched.
2. Use the same ID and complete file set for comparable individual episodes and repacks. The selected file must match the grant by canonical ID, root and original length. A pack also needs the correct index and global piece offset. The witness checks all real pack rows against the actual metainfo. The wallet checks them against the active catalog, including on replay. For an individual release, check the actual file against its one-file catalog and retain the issuer-approved season map for pricing. The independent reviewer is responsible for grouping comparable editions in the first place.
3. Each covered episode requires its own reservation, two signed assignments, independent observations, issuer review and authority decision. Hold the same member's acceptance time, price tier, media class, policy, network tag and term end fixed. The qualification time may differ by episode. Credits for different episodes can overlap. The allocator and wallet hold repeated coverage even under another name or different torrent. A later term can use a new price, while the budget's file set and media class stay fixed.
4. Calculate the [hourly rate](../../crates/monarr-swarm-econ/src/mint.rs) once over distinct real bytes. Divide that rounded integer by byte weight. Distribute remaining milli-BP in descending order of fractional remainder, breaking ties by ascending canonical episode ID. At four holders, ten equal 1 GiB episodes earn seven shares of 112 and three of 111 milli-BP/h. The total is 1,117. A single episode gets only its share. Fractional credit carries across intervals on the same reservation. Different files round independently for partial hours, so some credit can be deferred until a later interval. Each signed interval still observes the normal time, review and daily budget limits.
5. Use the existing per-award preview, posting and acknowledgment procedure. Deliver positive payments in allocation order. A missing sibling earns nothing. It never transfers its unused share to other files. The ledger stores the approved mappings together with the corresponding settlement. Preserve this metadata on backup and recovery.

Audit one member's term on one UTC service date using any of its grouped award IDs.

```sh
myceliumd reward-statement --authority "$AUTHORITY" --date "$UTC_DATE" --id "$AWARD_ID"
```

The [report](../../crates/monarr-swarm/src/rewards/delivery/edition.rs) includes the required file count, files with evidence, real bytes, edition rate and reserved and acknowledged amounts. `full_coverage_seconds` counts only the overlap of reviewed service intervals across **all** files. `full_acknowledged_seconds` also requires the wallet acknowledgment for every covering interval. These counters cannot establish an independent retrieval, restoration or permanent save. The report issues no further points. Omitting `--id` gives the original daily statement.

**Limits.** Grouping accepts 2 through 48 distinct files, subject to the signed job's 16 KiB limit. Decisions are also bounded to 16 KiB. Hold unsupported layouts, ambiguous mappings and missing evidence. A file with fewer than eight pieces or a zero hourly share cannot qualify for this paid measurement. It still counts as required in the whole-edition report. A paid middle episode alone therefore gives zero whole-season seconds. Legacy pricing remains available on legacy policies. The service does not infer equivalence across unrelated catalogs. [Advance funding](#fund-an-offer-before-service) and rolling limits are available on explicitly funded authorities. Legacy journals do not enforce advance commitments.

### Lease changes and older evidence

Before measuring, obtain the profile public key from the independently approved access grant. The peer handshake authenticates the member key and lease. It cannot tell a witness which wallet to trust. Both witnesses must use the same approved profile and the lease they observed. A reviewer cannot change either field by signing another review.

**Close each interval under one lease.** After renewal, use two fresh observations with the new lease. Keep the same reservation and grant if its terms still apply. The service counter keeps fractional credit. A 38 milli-BP hourly rate yields 12 milli-BP after 1,200 seconds and another 26 after the next 2,400 seconds. Combining an old opening with a new closing fails.

**Preserve zero-credit intervals.** A later interval can cross a rounding boundary thanks to earlier service. The wallet recomputes the preceding seconds and cumulative milli-BP for capped and uncapped reservations. If that history is missing or the running amount differs, new settlement, confirmation and correction can be held. Restore the original journal records and verify the signed intervals in order before retrying. A reversal changes ledger legs and preserves the service history.

**A closed interval may arrive after renewal.** Keep the original award ID, profile, service lease and both signed observations. At settlement the wallet independently verifies the current authenticated reward session and the historical evidence. It requires the same swarm, member ID, member key, issuer and wallet profile. The two-day review limit, signed policy and award deadlines still apply. A nickname has no effect on payment.

**Retry interrupted wallet commands.** A payment request captures the member and the current login together. At the final database decision, the wallet checks that login again. An ordinary refresh of unchanged credentials preserves the request. A denial, expired session, replacement bearer, changed authority or new lease cancels it. Even signing back in with the identical grant cannot revive that request. This applies to previews, posting, replay and signing acknowledgments. After authenticating again, submit the same claim ID in a fresh request. The claim can still qualify through the history checks below. A committed payment remains committed.

The [local history](../../crates/monarr-swarm/src/rewards/continuity.rs) starts with a successful mailbox and standing check that includes reward permission. The private database keeps an actor digest, lease identifier, token fingerprint and first authenticated time. Refresh and restart preserve that time. The membership transaction records the successor and retirement time alongside the new lease. A failed installation rolls both back. It stores no bearer, signing key, operational key or media.

**Check the first login even if the lease never changed.** The original reward session must begin no later than the first observation. For example, a membership issued at 09:00 and a first reward login at 09:15 cannot support a claim starting at 09:10. The wallet checks this before preview, posting and replay. A new login cannot recreate missing history.

The closing second must precede expiry and any retirement. A closing in the retirement second is ambiguous and stays on hold. After renewal, each intervening lease needs a matching authenticated session and an explicit succession record. A missing link, revoked lease, changed certificate statement or changed subnet breaks the path. Later revocations, flags and current spending limits still apply. An expired predecessor can support a completed observation. It can never reopen service.

If a reservation predates this history or a check fails, hold it for reconciliation. Never infer a replacement from the old revocation timestamp alone. Never populate missing records by hand. Resolve the earliest outstanding reservation first. A previously posted exact claim can still use the separate [acknowledgment procedure](#reconcile-a-posting-across-installations) with fresh authorization.

Upgrade the observers, coordinator and wallet together in shadow. Version 1 observations omitted the profile and lease. Hold unposted legacy claims and obtain new measurements for future service. Never re-sign the old checks, clear the journal or release reserved funds based on expiry. Historical statements and delivery acknowledgments still audit the original allocation and posted wallet digest without authorizing a new payment.

## Review the service

Use the [offline issuer review](mycelium-review.md) before allocation. The issuer independently checks the actor and the approved edition, verifies the collector’s three files and records the service decision. Preview with `myceliumd review-rescue --reviewer "$REVIEWER" --id "$AWARD_ID"`. Only `--execute` signs. This stage never reserves points.

## Fund an offer before service

[Local test results](mycelium-qualification.md#funding-before-service) · [Authority commands](../../crates/monarr-swarm/src/bin/myceliumd/allocation.rs)

For a new private pilot add a positive integer `funded_mbp` to the authority's `reward-trust.json` **before** [initialization](#reserve-once-across-installations). Keep `require_assignments` and `require_bound_review` true. This is the total dedicated supplement allocation across all dates. `daily_mbp` is a separate daily ceiling. The journal pins both. Every new claim in this mode needs an earlier commitment in that journal. Replacing the pin or removing it holds the journal. Historical journals with no pin keep their original verification and settlement behavior. Reconcile earlier obligations before allocating any new funds. Never point two independent writers at the same budget.

**What the budget means.** These are limits on one authorized allocation. They cannot establish that an external treasury has assets to back it. Reserve a separate amount for other issuance, including restoration awards, outside this allocation. Keep live payments off until the relevant authorities agree on total obligations and spending. The offline commands never contact a tracker, store torrent bytes or automatically grant publishing privileges.

1. Review the member, current signed lease, prefix, swarm, policy, verified holder count, eligible edition, incident and available place. The issuer remains responsible for the current roster, freshness of health evidence, freeleech and competing volunteers. Use a separate reservation ID per covered file. Review every real file and require a coverage map on packs. Bind comparable standalone items to the same approved map. A new ID or alias cannot free an overlapping amount.
2. Construct the [quote](../../crates/monarr-swarm/src/rewards/allocation/funding/terms.rs) with the authenticated target and exact grant. In the quote, `qualified_at` is the earliest qualification. Specify `latest_qualification` within 72 hours of acceptance, the hard `term_end`, the exact additional `rate_mbp_per_hour` and an exclusive `valid_until` at most 15 minutes after `accepted_at`. Leave 48 hours for review between the hard end and policy expiry. The policy must allow posting even for a preview of this commitment.
3. Use the [private review commands](#review-an-offer-and-confirm-the-maximum) to sign the quote and obtain explicit consent. Pass the signed `acceptance-<slot>.json` (32 KiB maximum) to the authority alongside the issuer policy. The slot is the grant's reservation ID. Each later award gets its own separate ID. Keep each role's private key on its own machine.
4. Check capacity and commit on the exclusive authority. An unexecuted preview never guarantees a place. If funding fails, keep ordinary service and freeleech available. Do not start a paid job based on that preview. If a smaller quote is needed, repeat consent.

```sh
myceliumd fund-rescue --authority "$AUTHORITY" --id "$SLOT"
myceliumd fund-rescue --authority "$AUTHORITY" --id "$SLOT" --execute
myceliumd reward-funding --authority "$AUTHORITY"
```

5. Return only `commitment-<slot>.json` over the approved private route. Verify it with `Commitment::verify` against the **previously pinned** authority key and original acceptance. Compare `scope_sha256` to the approved authority scope. Verify the latest status and permissions before acting. The durable receipt is historical. An exact retry can reconstruct it after interruption even if the slot has since closed. Replaying a closed slot reports `funded=false`. A conflicting output remains untouched.
6. Start the first paid check at or after both commitment and actual qualification. Use the actual qualification and the earlier of the hard end and seven days after qualification in the separately signed service grant. All other grant fields stay fixed. Sibling episodes need a common end within seven days of the earliest qualification. Keep the authenticated member, key and profile fixed across a legitimate lease renewal. Continue with [review](#review-the-service), allocation, delivery and acknowledgment. Each slot's first verified claim fixes its actual window. Reporting the same interval twice never spends another share.

### Review an offer and confirm the maximum

A proposal, a member signature, a funding receipt and a posted payment are separate decisions. These commands process private metadata only. They never grant peer access, queue a transfer, award a ribbon or post points.

**Issuer.** In a private reviewer directory outside storage, stage the independently approved `reward-trust.json`, signed `rewards-policy.json` and `quote-<slot>.json`. Keep `issuer.pk8` here for execution only. Use the 32-character lowercase hexadecimal reservation ID. Verify the private target, release and health evidence separately. The command reports the size in bytes, rate, maximum and times. It omits member identities and signatures. Check the figures before providing the returned `confirmation_sha256` as `ISSUER_CONFIRM`.

```sh
myceliumd issue-rescue-offer --reviewer "$REVIEWER" --id "$SLOT"
myceliumd issue-rescue-offer --reviewer "$REVIEWER" --id "$SLOT" --execute --confirm "$ISSUER_CONFIRM"
```

For a [shared budget](#divide-a-limited-budget-among-volunteers), first run both commands with `--nominate` using `candidate-<slot>.json`. The result is `nomination-<slot>.json`. Retain it and send the signed nomination for planning. For each funded proposal stage the exact returned quote, then repeat the commands **without** `--nominate` with a fresh confirmation. The issuer checks the original nomination, allowing only the distribution reference and a reduced lifetime maximum. A nomination alone cannot be accepted by the member.

**Member.** Independently provision the approved authority settings in `reward-trust.json` and the signed `rewards-policy.json`. Deliver only the matching `offer-<slot>.json` to the active member profile. Keep these documents private, single-linked and under the service account. The member needs an authenticated reward session and eligible standing. A separate approval governs serving bytes.

#### Browse delivered offers

Use the private [offer list](../../crates/monarr-swarm/src/bin/myceliumd/rewards/consent/inbox.rs) to find a reservation ID. Each page requires an active CAPMail session with `reward` permission. Mycelium checks the issuer, policy, member, profile, current lease and eligible release. It omits unverifiable, mismatched and expired offers. A renewal can therefore remove an offer from view while its historical funding receipt remains verifiable.

```sh
myceliumd --socket "$SOCKET" rewards offers
myceliumd --socket "$SOCKET" rewards offers --after "$NEXT"
```

Use the second command only if `next` contains an ID. Set `NEXT` to that value. Pages contain up to 20 offers in ascending reservation ID order. The cursor is exclusive and must contain exactly 32 lowercase hexadecimal characters. `next: null` ends the list. An empty page means no eligible offers were found after that cursor. If access changes or a quote expires during the read, check the session and refresh from the first page.

Each offer document is limited to 32 KiB. More than 4,096 matching filenames after the cursor returns `reward_inbox_limit` before verification, even if some documents have expired. Reconcile retained documents privately before retrying. Keep the output private too. It includes reservation, edition and torrent identifiers but omits member identities, signatures, paths and confirmation tokens.

The [Monarr reader](../MYCELIUM_LOCAL_SERVICES.md#browse-private-rescue-offers) supports `monarr --config "$CONFIG" ecosystem rescue-offers` with the same optional `--after "$NEXT"`. It requires a pinned profile and a healthy shared pool in local, responder-only or authenticated paired mode. Isolated pairs are excluded. Only the list crosses this connection. The responder cannot sign consent for Monarr.

**Read the quote.** The panel's seeder count and tier come from `verified_at_acceptance`. This is the issuer's historical count. Zero places the offer in the restoration tier. A complete copy could still exist outside the verified count. Browsing neither polls the swarm nor opens a restoration request. The signed hourly supplement already includes the tier and any episode split. Do not multiply it again. The maximum is a ceiling. `accepted: true` means the matching member signature is on file. The list always returns `committed: false` because it does not check funding. Verify the receipt separately.

#### Review and sign in Mycelium

Run `myceliumd --socket "$SOCKET" ui` in a terminal. Enter `offers` to browse and `offers CURSOR` for the next page. Enter `offer SLOT` with the actual ID. Review the edition, file, size, seeder count at the time of the offer, hourly rate, **maximum**, qualification window and deadlines. If you choose to sign, enter `accept SLOT confirm` as your next command. Any intervening command, including `offers`, clears the panel's confirmation. Leaving the panel signs nothing.

The private CLI list neither creates nor replaces a pending confirmation. A single-offer preview for unsigned terms returns a new `offer.confirmation_sha256` to use as `MEMBER_CONFIRM`. Keep it out of logs and shell history.

```sh
myceliumd --socket "$SOCKET" rewards offer --id "$SLOT"
myceliumd --socket "$SOCKET" rewards accept --id "$SLOT" --confirm "$MEMBER_CONFIRM"
```

A second preview for this slot supersedes the first. Restarting the service, changing sessions or passing the deadline invalidates a pending confirmation. The daemon checks the signed terms and current authority settings again before publishing the private acceptance. A successful retry reads the same signed acceptance. If the reply was lost, preview again to check whether the acceptance already exists. New signatures cover both the offer and the authority configuration. Legacy unscoped signatures remain readable by the allocator for compatibility. The member receipt command requires scoped consent.

**Receipt.** After the authority commits the allocation, deliver `commitment-<slot>.json` privately to the same profile. Use `commitment SLOT` in the panel or the following command.

```sh
myceliumd --socket "$SOCKET" rewards commitment --id "$SLOT"
```

Check `committed`, the maximum, the service deadline and the current authorization independently. The historical receipt can be verified after a lease change by the same member with the same profile, issuer and authority settings. Never infer that a closed offer is still available or that any service has been measured. When verification fails, retain the original records for reconciliation.

### Divide a limited budget among volunteers

For a new [exclusive authority](#reserve-once-across-installations) set `batch_only`, `require_assignments` and `require_bound_review` to true and pin a positive `funded_mbp`. The journal rejects a later mode change. Existing single-offer journals continue to use `fund-rescue`. Never fund overlapping service through separate journals.

**Example.** Two helpers each offer an hour at 38 milli-BP per hour. Five milli-BP are available between them. The first pair of offers has maximums of three and two. On their next round the same pair gets two and three. A different group can take its turn in between. The rate stays at 38. A helper who accepts a three-unit maximum earns at most three, even if seven days of service follow. The first-day protection controls when recovery can cut the term short. It never increases this limit. Show the maximum prominently alongside the rate before asking for a signature.

1. Collect one to sixteen original issuer-signed offers under one signed posting policy. Use a private `batch-<id>.json` with `id` (32 lowercase hexadecimal characters), `policy` and `offers`. Each offer starts without `batch_plan_sha256` or `grant.bonus_limit_mbp`. Use the same identity and network tag for each helper throughout that submission. The allocator checks same-day member, signing key and wallet bindings across earlier contracts. Keep all plans and signatures in the private authority directory outside payload storage. Each input file has a 512 KiB limit.
2. Preview, then publish the proposed [distribution](../../crates/monarr-swarm/src/rewards/allocation/funding/batch.rs). Neither command needs a signing key. Both read the journal without spending or reserving anything.

```sh
myceliumd plan-rescue-batch --authority "$AUTHORITY" --id "$BATCH"
myceliumd plan-rescue-batch --authority "$AUTHORITY" --id "$BATCH" --execute
```

3. Keep `plan-<id>.json` private. It lists the exact quotes and omitted slots. The CLI reports counts and totals. Here `funded_offers` counts proposed positive amounts, including during preview. Only an executed funding decision creates commitments. An omitted slot gets no paid offer. Keep freeleech and ordinary seeding available. A zero allocation creates no new round.
4. Use the [issuer and member commands](#review-an-offer-and-confirm-the-maximum) for each final quote. Return only that member's terms for explicit consent. Every final quote carries the digest of the exact distribution, even if it received the full requested amount. A reduced quote also carries the lifetime `grant.bonus_limit_mbp`. A member may decline. If anyone declines, recompute a new batch under a fresh ID and obtain fresh consent. Do not silently transfer or reduce anyone's accepted maximum.
5. Save the complete array of acceptances as `acceptances-<id>.json`. Preview and then commit. A missing acceptance, changed plan, expired nomination or insufficient capacity stops the transaction. The authority recomputes the proposal under its writer lock. An unrelated committed batch can invalidate an outstanding preview by changing the round. Recheck the current conditions and collect fresh signatures in that case.

```sh
myceliumd fund-rescue-batch --authority "$AUTHORITY" --id "$BATCH"
myceliumd fund-rescue-batch --authority "$AUTHORITY" --id "$BATCH" --execute
myceliumd reward-funding --authority "$AUTHORITY"
```

6. Deliver and verify the individual commitments as above. A crash after journal commit may leave some output files missing. Retry the same command with the original inputs. It restores missing receipts without replacing a conflicting file, spending again or extending consent. Preserve the signed maximum on the actual service grant. The reviewer, authority and wallet compute cumulative verified credit capped at that maximum, then subtract prior cumulative credit. Unpaid fractions carry across UTC midnight. The amount already issued stays charged to its original date. Only the unpaid portion can still be earned on another date.

**How the split works.** The [allocator](../../crates/monarr-swarm/src/rewards/allocation/funding/batch/division.rs) weights each helper by the maximum payable amount of their eligible work. It divides each share among that helper's eligible files. It assigns indivisible units by fractional remainder and rotates exact ties on committed batches with the same set of members, including omitted members. Neither reordering a request nor splitting a season into episode rows buys another member turn. Where a daily, prefix or rolling edition limit binds, it holds the constrained amounts fixed and redistributes remaining capacity among eligible offers. Previous commitments are protected. These rules govern the submitted set. An issuer still selects that set and can exclude a volunteer or change the grouping. Audit admission separately before public use.

### Read the funding statement

| Counter | Meaning in milli-BP |
|---|---|
| `budget_mbp` | Total exclusive allocation pinned at creation |
| `committed_mbp` | Issued claims plus the remaining maximum obligations |
| `issued_mbp` | All signed claims, including deliveries waiting for acknowledgment |
| `remaining_mbp` | Amount still held for service under existing commitments |
| `available_mbp` | Capacity that can be considered for new offers, subject to daily and rolling limits |

A 167 milli-BP hourly rate over 180 seconds can earn at most 8 whole milli-BP. With a 100 milli-BP fund, committing that quote leaves 92 available. A verified claim worth 1 moves 1 from remaining to issued. The total stays at 8. Acknowledgment confirms delivery without replenishing the budget.

The [capacity checks](../../crates/monarr-swarm/src/rewards/allocation/funding/book/limits.rs) consider all possible UTC service dates, including a later start and fractional carry across midnight. Individual daily maxima can overlap different possible starting dates. The total hold covers at most seven days of service. The [rolling check](../../crates/monarr-swarm/src/rewards/allocation/funding/rolling.rs) moves a seven-day window over service time, preserving fractional rates across window boundaries. The ceiling is five full weeks at the maximum hourly supplement for the edition. This covers service liability. Settlement may happen later. The same budget covers different members, aliases, pack shares and unpaid outstanding claims. Issued amounts never reenter the available fund on expiry.

### Close a funded rescue

Use the authority only after an independent decision. Preview before execution. A verified stable recovery protects the first 24 hours after qualification within the quoted term. Pending qualification requires reserving the latest possible protected window until reviewed service fixes the start. An explicit stop or loss of authorization can end service earlier. An earlier stop always wins.

```sh
myceliumd close-rescue --authority "$AUTHORITY" --id "$SLOT" --reason recovered
myceliumd close-rescue --authority "$AUTHORITY" --id "$SLOT" --reason recovered --execute
```

For a verified departure or revocation, use `--reason stopped` instead. The command records the cutoff at the authority's decision time. It cannot backdate a revocation. Reject unapproved service independently during review. Preserve eligible earlier intervals for 48 hours after the applicable end. The statement then releases unused capacity automatically, retaining issued claims and their historical service windows. These commands do not select, delete, pause or transfer any payload.

This version rereads the signed contracts and claims under the journal lock. It is intended for bounded pilots. Missing records, inconsistent counts, damaged signatures or a clock earlier than a committed write hold the operation. A complete rollback of every journal file still needs external reconciliation. Automatic health decisions, open enrollment, distributed agreement and cross-installation spending remain outside this pilot.

## Reserve once across installations

The [offline authority](../../crates/monarr-swarm/src/rewards/allocation.rs) is suitable for a **closed pilot with one exclusive budget writer**. Use one journal for the entire swarm, including every profile and every operator. An authorized issuer must assign the budget and review each award. Keep this path disabled where another mint can draw on the same funds, a prior journal is missing, a policy has been withdrawn or roster and revocation data cannot be reconciled. The current coordinator cannot discover liabilities recorded by an unrelated authority.

On the offline authority machine only, set up a private 0700 directory outside any pool or member profile. Use independently approved 0600 files. The recipient never gets this directory.

| File | Operator responsibility |
|---|---|
| `reward-trust.json` | Pin `swarm_id`, `issuer_key`, `authority_key` and the integer `daily_mbp` ceiling. For a new funded journal include a dedicated `funded_mbp` limit and set both `require_assignments` and `require_bound_review` to `true`. The latter requires the former and excludes legacy award-only approvals. The journal commits the scope at initialization. The lower of the signed policy and local daily ceiling applies. |
| `authority.pk8` | Existing Ed25519 settlement key, PKCS#8 DER. Required only for execution and recovering a signed output. |
| `rewards-policy.json` | Issuer-signed policy, identical to the one delivered to the member. |
| `review-<id>.json` | [Review](../../crates/monarr-swarm/src/rewards/allocation.rs) with fields `award` and `signature`. Use `review-rescue` to bind the exact award and assignment pair. The legacy `Award::review_bytes()` covers only the award. Use zero for all three `*_used_mbp` fields. The journal computes these values under a write lock. Sign the exact approved amount and prior service seconds. |
| `assignments-<id>.json` | Required for a strict journal. Provide both [signed assignments and receipts](mycelium-witness.md#require-both-receipts-for-funding) for the exact reviewed checks, including for retries. |

Before relying on totals, the coordinator checks for unmatched claim, interval and delivery records and inconsistent service dates. It rechecks the selected UTC day's signed allocations, recorded observations and available acknowledgments inside the same transaction. This extra work grows with the journal. Keep the pilot small and measure allocation latency before expansion. A consistently rolled-back journal can evade these checks. Preserve independent statements and reconcile restores with affected wallets.

Use a single wallet history per member. Deliver positive awards for a member in reservation order within each UTC day, even across different grants. A later award that arrives first returns `reward_order_held`. Import the missing award and retry the original later ID. A delayed interval worth zero can still record its service time after an unrelated payment because it adds no ledger legs. Slot order, caps and replay checks still apply.

Provision a new journal **once**, only at the start of a new, reconciled, exclusive allocation. The initialization command refuses an existing file.

```sh
myceliumd init-reward-ledger --authority "$AUTHORITY" --execute
```

On a funded journal, [hold each offer](#fund-an-offer-before-service) before service begins. For each reviewed award, preview before authorizing a reservation.

```sh
myceliumd allocate-reward --authority "$AUTHORITY" --id "$AWARD_ID"
myceliumd allocate-reward --authority "$AUTHORITY" --id "$AWARD_ID" --execute
```

The journal checks issuer, policy, evidence signatures, both witness proofs, prior seconds, covered edition and daily limits across members. It commits the reservation and signed claim together before creating `reward-<id>.json`. A delivery failure leaves the budget committed. Retries with the original approval recover the same claim. An existing, conflicting output is held for review. Preserve it and the journal. Never assign a replacement ID to work around an uncertain result. Deliver only the signed claim and policy to the intended profile over an authorized private channel.

Only the issuer can attest current eligibility, valid standing and edition review here. The offline authority cannot see a later revocation. The member daemon checks its current signed membership and local holds independently at import. The coordinator reserves a completed interval. It does not fund future offers, automatically release an unused allocation, or run a witness service.

## Verify and post

```sh
myceliumd --socket "$SOCKET" rewards settle --id "$AWARD_ID"
```

Review the reported seconds, hourly supplement and exact amount in milli-BP. The shadow calculation rolls back. It reserves no capacity. Once the operator has accepted the verified award and the issuer has enabled posting, the explicit command is

```sh
myceliumd --socket "$SOCKET" rewards settle --id "$AWARD_ID" --post
```

A retry must supply the original ID and exact signed document. A previously committed award returns `posted=true` and `replayed=true` without a second credit while authorization remains valid. A zero-milli-BP interval can commit verified time to carry its fraction forward without creating wallet legs. A positive interval produces one treasury debit and one member credit. Check the private activity ledger if the award or lease expired before a lost reply could be retried.

## Reconcile a posting across installations

The member and the budget authority keep separate journals. A reservation consumes budget even if the award file is lost. A signed acknowledgment gives the coordinator a way to distinguish a reported posting from a reservation still awaiting confirmation. It has no spending value and cannot release a reservation.

On the member machine, keep the original award document in the profile. After posting, run

```sh
myceliumd --socket "$SOCKET" rewards acknowledge --id "$ID"
```

The daemon requires a current authenticated `reward` session for this profile. It reads a consistent snapshot of the original interval, both witness records, exact transaction and its legs. A positive posting must contain precisely the matching treasury debit and member credit. A zero amount must have no wallet movement. A completed award can be audited after the original offer expires. New issuance still requires a valid approval. Missing, changed or conflicting records stop the operation. Retrying a posting performs the same wallet checks.

The private profile now contains `ack-<id>.json` with an opaque ID, claim digest, milli-BP amount and domain-separated profile signature. Identical retries reuse the existing file. Preserve conflicting or partial files for review. Send only this acknowledgment back through the approved private channel, placing it under the same name in the authority directory at mode 0600. The CLI never sends it over the network.

On the allocation machine, use the original journal and trust pins. Neither the authority signing key nor the member key is required to verify delivery. Set `SERVICE_DATE` to the opening observation's UTC date in YYYY-MM-DD format.

```sh
myceliumd reward-statement --authority "$AUTHORITY" --date "$SERVICE_DATE"
myceliumd reconcile-reward --authority "$AUTHORITY" --id "$ID"
myceliumd reconcile-reward --authority "$AUTHORITY" --id "$ID" --execute
myceliumd reward-statement --authority "$AUTHORITY" --date "$SERVICE_DATE"
```

The [verification code](../../crates/monarr-swarm/src/rewards/delivery.rs) checks the original settlement signature against the pinned authority and the acknowledgment against the specific profile in that signed allocation. A second delivery of the same acknowledgment returns `replayed=true`. Each statement checks the selected day's signed awards and acknowledgments, including observations, using one database snapshot. Reserved count and amount equal acknowledged plus pending. Keep pending claims in the budget. A zero payment can still have a pending service interval. Review any missing leg, orphaned row, signature mismatch, inconsistent total or dropped journal before further issuance. Never restore only one side to clear a mismatch.

The signature attributes the report to a profile key. A recipient who controls that key could report inaccurately. Auditing the original wallet still requires separate access. Delivery confirmation cannot establish independent service, authorize a second award, settle a reversal or prove a subsequent spend.

## Correct an acknowledged award

Use this procedure for a reviewed accounting mistake on one acknowledged service interval. A report, missing source, superseded release or flag cannot trigger it. An operator must check the grounds and retain the original private ruling. A bad edition alone does not establish that a helper acted dishonestly. The [existing process for disputes](../design/mycelium-rescue-plan.md#one-ruling-for-a-bad-upload) controls misconduct and appeals. These commands do not change strikes, membership, tracker jobs, payloads or publication rights.

An independent issuer signs the review. The original authority signs the order against its existing allocation journal. The member's wallet applies the full amount and signs the result. A successful appeal can restore that amount once. Each stage defaults to preview. Run the stages on their respective installations. Deliver only the named signed documents over an approved private channel, using the existing private directories and file mode 0600. Keep original inputs and keys in place. Never use payload folders for these records.

1. **Review the decision.** Start with `ACTION=reverse`. Give the reviewer the original `reward-$ID.json` and `ack-$ID.json`, with the existing trust pins and issuer key. Record `correction-decision-$ACTION-$ID.json` with exactly four fields. Use the original 32-character lowercase hexadecimal `id`, `action` equal to `reverse` or `restore`, `reference` equal to the nonzero 64-character lowercase SHA-256 digest of the private decision, and `decided_at` in UTC Unix seconds between award approval and now. No caller supplies a price. The reviewer must verify the underlying evidence separately.

```sh
myceliumd review-correction --reviewer "$REVIEWER" --id "$ID" --action "$ACTION"
myceliumd review-correction --reviewer "$REVIEWER" --id "$ID" --action "$ACTION" --execute
```

2. **Authorize the order.** Deliver `correction-review-$ACTION-$ID.json` to the budget authority. It checks the recorded delivery and the exact signed claim. A reversal order immediately excludes the interval from private service progress and eligible edition coverage. It blocks redispatch of the original claim. An order alone does not move points.

```sh
myceliumd order-correction --authority "$AUTHORITY" --id "$ID" --action "$ACTION"
myceliumd order-correction --authority "$AUTHORITY" --id "$ID" --action "$ACTION" --execute
```

3. **Apply at the original wallet.** Deliver `correction-$ACTION-$ID.json` to the member profile. Keep the claim, active reward session and signed policy there. Inspect `posted`, `replayed` and `shortfall_mbp`. An insufficient balance leaves the entire order pending without debt or partial debits. A zero-value correction still requires confirmation. A successful reversal moves the original amount into the clawback account. A restoration releases that same amount without a new treasury grant.

```sh
myceliumd --socket "$SOCKET" rewards correct --id "$ID" --action "$ACTION"
myceliumd --socket "$SOCKET" rewards correct --id "$ID" --action "$ACTION" --post
```

4. **Confirm delivery.** Return only `correction-ack-$ACTION-$ID.json` to the original authority. Inspect the original service date. Gross reservations, acknowledged amounts and daily limits remain unchanged. The optional `corrections` section shows orders, confirmations, excluded intervals, confirmed value held and confirmed value returned. A successful appeal counts as a second order against the original award.

```sh
myceliumd reconcile-correction --authority "$AUTHORITY" --id "$ID" --action "$ACTION"
myceliumd reconcile-correction --authority "$AUTHORITY" --id "$ID" --action "$ACTION" --execute
myceliumd reward-statement --authority "$AUTHORITY" --date "$SERVICE_DATE" --id "$ID"
myceliumd service-statement --authority "$AUTHORITY" --id "$ID"
```

The two detailed views require the applicable bound review and funding configuration. For legacy awards use the daily statement without `--id`. To process an approved appeal, repeat the four stages with `ACTION=restore` after the original debit has been confirmed. Give the reviewer the original signed `correction-reverse-$ID.json` and a distinct appeal decision dated no earlier than the reversal. The interval stays excluded until the authority records the wallet's restoration receipt. A stale reversal cannot debit it again.

**Recover a lost wallet receipt.** If the wallet committed a correction but the confirmation went missing, sign in to the original member profile with reward access. Keep its signed `reward-$ID.json` claim. Set `ACTION` to the most recently posted action, either `reverse` or `restore`.

```sh
myceliumd --socket "$SOCKET" rewards acknowledge-correction --id "$ID" --action "$ACTION"
```

This command reads the committed order and ledger without moving points. It can recreate the private `correction-ack-$ACTION-$ID.json` even after the posting policy expires or the incoming order file is gone. The original issuer and budget authority must still be active and unrevoked. An identical receipt is safe to replay. A conflicting file is preserved for investigation. A posted restoration supersedes the reversal. Return the recovered receipt to the original authority and run `reconcile-correction` as in step 4.

If the wallet never posted the correction, including a shortfall, recovery cannot issue a receipt. To retry, obtain the same countersigned order from the authority and follow step 3 with an active posting policy.

**Limits.** The journal checks event order, signatures, links and sequence gaps. An independently controlled wallet may refuse to participate, misreport a result or be offline. A valid signature attributes an assertion to that wallet. Review the wallet journal separately when required. A complete database rollback can evade local history checks. Keep independent records of confirmations, reconcile both sides before enabling spending and hold on any difference. This pilot supports one full reversal and one full restoration per award. It does not collect debt, automatically act on flags or settle between installations.

Rehearse both corrections and receipt recovery with synthetic accounts, loopback trackers and a disposable budget.

```sh
umask 077
python3 -B scripts/verify_mycelium_rewards.py --corrections
```

## Check service ribbon progress

An operator with the private, funded authority journal can check progress for the member behind an existing signed claim. Use the same authority directory as the allocator. This command opens the journal read-only. It requires no signing key.

```sh
myceliumd service-statement --authority "$AUTHORITY" --id "$AWARD_ID"
```

[The service report](../../crates/monarr-swarm/src/rewards/delivery/service.rs) selects one swarm, member, member key, issuer and profile. A renewed lease can continue the same history. A conflicting identity under the same member ID holds the report. It returns counts and times without exposing names, keys, filenames or torrent IDs.

* **Confirmed** requires the original accepted terms with explicit authority consent, a budget commitment, a reviewed award and the profile’s signed acknowledgment of that exact claim. The check rebuilds funding and rechecks both signed observations under the archived issuer policy at the approval time. A valid zero-value interval still counts.
* **Pending** means the acknowledgment is missing. **Unscoped** covers earlier acceptances that did not bind the authority settings. Neither group advances progress. Damaged evidence holds the report.
* **First Watch** requires 86,400 confirmed seconds in total. **Long Service** requires twelve UTC calendar months with at least 86,400 confirmed seconds each. Gaps are fine. [The counter](../../crates/monarr-swarm/src/rewards/delivery/service/timeline.rs) merges overlapping time before counting it. Three episodes served together for eight hours add eight hours. Timestamps are Unix seconds at the threshold. A null value means the evidence here has yet to reach it.

This is a private estimate from one journal. It does not publish recognition, award points, prove complete season availability or certify a permanent save. Acknowledgment records what the profile signed. Independently verifying a wallet requires the original claim and the member’s ledger. The original authority reviewed the assignments at allocation time. This report relies on that decision and cannot repeat the full adjudication from its digest alone.

### Show a member their own progress

Start from an existing, acknowledged award. Use the same private authority directory with its pinned `reward-trust.json`, active `rewards-policy.json` and allocation journal. Preview checks the evidence without loading a signing key. Execution also needs that authority's `authority.pk8`.

```sh
myceliumd issue-progress --authority "$AUTHORITY" --id "$AWARD_ID"
myceliumd issue-progress --authority "$AUTHORITY" --id "$AWARD_ID" --execute
```

The [authority](../../crates/monarr-swarm/src/rewards/delivery/service/card.rs) publishes a private `progress-<sha256>.json` in its own directory. Verify the digest and deliver only this metadata to the matching member through an authenticated private channel. Keep the profile's existing trusted policy and authority pins. Install the card as a new regular file named `service-progress.json` in the private profile, mode 0600, replacing the previous card atomically. Keep private keys and the journal with the authority. Delivery is manual. A signature authenticates the numbers but the file is readable to anyone with filesystem access.

Sign into Mycelium with current reward permission. In `ui`, enter `progress`, or use the private control socket.

```sh
myceliumd --socket "$SOCKET" rewards progress
```

* **Reading a card.** The signed cutoff is in UTC. The [counter](../../crates/monarr-swarm/src/rewards/delivery/service/periods.rs) clips each interval to the exact previous 15, 30, 180 and 365 days. The calendar section includes years with confirmed service and the current year, even when empty. Weeks start Monday at midnight UTC. Each week with at least 24 confirmed hours qualifies. An uninterrupted streak would also need evidence of opportunities to serve. This view makes no such inference.
* **Updating a card.** A card expires within 24 hours or when its policy ends, whichever comes first. Refresh it after a new wallet posting, policy change, reversal or restoration. The authority suspends issuance until a pending correction is acknowledged. A wallet that has applied the correction rejects its old card immediately. Even restoration to exactly the same total requires a fresh card. A disconnected member can see the earlier snapshot until their wallet changes or the card expires. The cutoff stays visible.
* **What a hold means.** Check login, reward scope, standing, local policy, trust settings and the wallet's acknowledgments. Reconcile outstanding records before issuing a replacement. Preserve the journal and wallet. The service refuses to guess at missing history. Renewal under the same actor can retain the history. Changing the member, profile key, member key, issuer or swarm cannot carry the card across.
* **Privacy.** The member command takes no actor argument. It returns only dates, times, counts and the two service distinctions. There is no public roster, peer disclosure, earning multiplier or new permission. Reading the card does not spend, transfer, sign or change the wallet. A single journal cannot establish swarm-wide rank or attribute a rescue outcome.

The pilot assumes one funded journal covers every posting for the member under this issuer. A wallet that mixes authorities, earlier independent pilots or separate funding journals can stay on hold. Preserve that history for reconciliation. The signer audits its whole funding journal on every invocation. Use individual requests pending a measured batch implementation.

### Audit a wallet against a progress card

A signed progress card lets the authority compare its journal to a member's local rescue ledger without granting wallet access. Start from an active `reward` session, the matching `reward-trust.json` and `rewards-policy.json`, and the current `service-progress.json` installed in the private profile.

```sh
myceliumd --socket "$SOCKET" rewards audit-wallet
myceliumd --socket "$SOCKET" rewards audit-wallet --execute
```

The [audit path](../../crates/monarr-swarm/src/rewards/delivery/service/card/audit.rs) checks the card signature, validity window, revision, active corrections, every expected rescue leg, and the reverse query for stray or cancelling rescue legs in the same wallet snapshot. Preview does not sign or write a file. `--execute` signs the report inside the checked session and publishes `wallet-audit-<sha256>.json` (mode 0600, max 4 KiB) in the profile directory. Repeating `--execute` against identical state is idempotent only when the existing private file matches byte-for-byte. Any failure returns `reward_wallet_audit_held`.

Transfer only `wallet-audit-<sha256>.json` to the authority directory (mode 0600) through an authenticated private channel, keeping the referenced `progress-<sha256>.json` in place. On the authority machine, verify it offline with the award ID and exact 64-character lowercase hexadecimal file digest.

```sh
myceliumd verify-wallet --authority "$AUTHORITY" --id "$AWARD_ID" --report-sha256 "$REPORT_SHA256"
```

This command opens `allocations.sqlite` read-only and never reads `authority.pk8`. It pins the exact bytes of both `wallet-audit-<sha256>.json` and the referenced `progress-<sha256>.json`, verifies the profile signature over the card digest and `WalletTotals` (`awards`, `issued_mbp`, `reversed_mbp`, `restored_mbp`, `net_mbp`), confirms the card matches the current revision and policy, and holds if any award is pending, unscoped, or has an in-flight correction. Unlike `issue-progress`—which can still issue a card while another award is pending or unscoped by excluding it from the card's intervals—`verify-wallet` requires the member's entire audited history in that journal to be scoped and acknowledged. The member command takes no actor argument and returns only counts and milli-BP totals.

**Limits.** This report has no spending, payment, transfer, or delegation effect and never mutates the ledger or journal. Like progress cards, it assumes one funded journal covers all postings for the member under this issuer. Any acknowledged correction or restoration changes the revision, so earlier reports and cards are rejected even if `net_mbp` returns to the same value. The signature attributes the report to the profile key rather than preventing a complete local database rollback by a holder of that key.

## Issuer integration contract

The [funded job command](mycelium-witness.md#issue-a-funded-observation-job) verifies the member's scoped acceptance and the independent budget commitment before signing a witness assignment. It does not debit the budget or post a claim. A new reward still needs two successful observations and independent review.

Use the public, strict [Rust document types and canonical transcript helpers](../../crates/monarr-swarm/src/rewards.rs). All signed times are Unix seconds in UTC. All sizes are bytes. Ed25519 keys and signatures use unpadded base64url. Reject unknown schema fields. Use the existing `SwarmSigningKey::sign_b64` only inside the service responsible for that signature.

| Record | Signing and verification requirements |
| --- | --- |
| `Policy` | Sign `PolicyTerms::signing_bytes()` with the operational issuer pinned to the member's active authenticated session. Scope the swarm, operator roster, validity of at most 31 days, daily budgets and posting permission. The code enforces 6,000 BP per member and 9,000 BP per verified prefix per UTC day as hard upper limits. |
| `Grant` | Bind `PolicyTerms::commitment()`, stable reservation and edition IDs, member ID and key, exact v1 hash and v2 generation, file root and geometry, verified holder count at acceptance and tier eligibility. Use `prefix_commitment` on the verified prefix. No IP address is required. Allow at most 72 hours to qualify and seven days of service. Apply recovery, consent and term end rules before signing. |
| `Observation` | Start with the existing [transport PoS pass](../../crates/monarr-swarm/src/peer_transport.rs). Preserve the witness's original signature over `Observation::pos_signing_bytes(grant)`. For each of eight distinct sampled pieces supply the SHA-256 leaf of its first 16 KiB block and its BEP 52 sibling hashes from leaf to root. The witness must have observed the peer, verified the response and checked the timing. A stored pass row by itself lacks the leaf proofs. |
| `Check` | The same witness signs `Observation::signing_bytes(grant, member)` under `monarr.mycelium.service-observation.v2`. This binds the independently authorized profile and exact lease to the observation time, grant, samples and transport signature. Verify with `check.verify(&policy.terms, grant, member)`. The two boundary checks require different witnesses and challenge IDs. Enforce a 15-second wake ceiling and a 500–1,200 ms burst deadline. The daemon independently checks tree geometry, padding and inclusion against the approved file root. |
| `Review` | [Trust::prepare_review](../../crates/monarr-swarm/src/rewards/allocation/review.rs) validates the independent decision and witnesses. The v2 signature covers the award and both signed jobs and receipts. The issuer and settlement authority must be different. |
| `Claim` | The independent settlement authority signs `Award::signing_bytes()`. Bind the exact profile, lease, grant, both checks, full-edition review, uninterrupted authorization and service, approval and expiry, prior verified seconds, exact approved milli-BP and all prior member, prefix and swarm issuance. Signed approvals expire no later than 48 hours after closure. |

The allocation authority must compute its exact amount as the difference between the floors of cumulative hourly earnings before and after the interval. Use integer arithmetic with 3,600 seconds per hour. This carries fractional milli-BP across checkpoints. Submit intervals in order. Intervals must be positive, no longer than one hour and contained within one UTC service day. Split at midnight with an independent check. The current lease must cover the service start and remain active at import. Reuse an adjacent boundary check only with the same signed evidence.

The [operator handler](../../crates/monarr-swarm/src/bin/myceliumd/rewards.rs) passes the authenticated identity to the existing SQLite actor. The actor checks current membership and governance, rejects overlapping or repriced grants and records service intervals and challenge identities in `swarm_rescue_issued_v1` and `swarm_rescue_checks_v1`. It commits those facts and the existing `swarm_ledger_tx` and `swarm_ledger_legs` entries in one immediate transaction. Keep these records and the original signed evidence for reconciliation.

## Review and limitations

Run the time-based integration test locally with synthetic participants and a disposable budget.

```sh
~/bin/cargo-turn test --offline --locked -p monarr-swarm --test swarm_live_transfer_e2e timed_witness_checks_to_single_reservation -- --ignored --exact --test-threads=1
```

The test uses a 65 MiB file plus a short tail. It exercises two observer transports and keys, waits at least 24 seconds between observations, obtains a positive preview and commits the same signed approval twice. Exactly one reservation remains. The ordinary request journal retains one independent challenge. The test waits for the next UTC day if started within two minutes of midnight. No live mailbox, production signer or real wallet participates.

- For `reward_authority_held`, check standing, [both leases and the recorded succession](#lease-changes-and-older-evidence), cryo status, the active roster, signed subnet, outstanding flags and revocations. For `reward_release_held`, review the local catalog against the signed generation. The local catalog check precedes the ledger transaction. The allocation authority remains responsible for authoritative current release status.
- For `reward_overlap`, `reward_order_held`, `reward_id_conflict` or `reward_check_reused`, compare existing receipts. Never create a replacement ID to bypass a hold. For `reward_allocation_mismatch`, `reward_budget_held` or `reward_unreconciled_mint`, reconcile all earlier allocations before another import. A hold creates no debt or strike.
- This path requires externally coordinated, independent signatures. Its offline journal covers a single exclusive allocation. Other mints, independent witness operation, cross-host report delivery, division of one season award among members and automatic enforcement of rulings remain outside that journal. [Full corrections](#correct-an-acknowledged-award) require separate signed decisions and a participating wallet. Keep deployment in shadow when any required authority or review process is absent.

## Rehearse locally

To check grouped episode rewards, run the [wallet cases](../../crates/monarr-swarm/tests/reward_checks/coordinator/strict/coverage.rs) and the [timed observer exercise](../../crates/monarr-swarm/tests/swarm_live_transfer_e2e/episode_shares.rs) separately.

```sh
~/bin/cargo-turn test --offline --locked -p monarr-swarm --bin myceliumd rewards::tests::coordinator::strict::coverage::
~/bin/cargo-turn test --offline --locked -p monarr-swarm --test swarm_live_transfer_e2e episode_shares::timed_two_episode_shares_to_strict_edition_statement -- --ignored --exact --nocapture
```

The wallet cases simulate an hour. The second command waits 73 seconds between the opening and closing checks. Expect two files with evidence and positive reservations. Both reservations should replay unchanged and the acknowledged amount should stay at zero because this test has no wallet. Use the integrated rehearsal below to check the opposite case. A wallet acknowledges one episode, while full coverage stays at zero because the other two have no observations.

For the complete set of rehearsal modes, select the command that matches the services you want to exercise.

```sh
python3 -B scripts/verify_mycelium_rewards.py
python3 -B scripts/verify_mycelium_rewards.py --measured
python3 -B scripts/verify_mycelium_rewards.py --managed
python3 -B scripts/verify_mycelium_rewards.py --pack
python3 -B scripts/verify_mycelium_rewards.py --independent
python3 -B scripts/verify_mycelium_rewards.py --scheduled
python3 -B scripts/verify_mycelium_rewards.py --integrated
python3 -B scripts/verify_mycelium_rewards.py --batch
~/bin/cargo-turn test --offline -p monarr-swarm-econ rescue_supplement
~/bin/cargo-turn test --offline -p monarr-swarm --bin myceliumd --test myceliumd rewards
```

To use the ordinary wallet binary, run `python3 -B scripts/verify_mycelium_rewards.py --wallet-service`. It includes the batch exercise. After the measurement helper stops, a [driver](../../scripts/mycelium_wallet_service.py) starts `myceliumd serve --capmail` with the renewed reward-only profile, a fresh control socket and no storage or peer connection. A separate local TLS provider checks the synthetic mailbox. Each launch authenticates again. A [stopped-wallet audit](../../crates/monarr-swarm/tests/reward_checks/coordinator/lab.rs) checks the original and successor identities, signed claim, episode bindings and entries between launches.

| Stopped wallet | Expected ledger state |
|---|---|
| Before preview | Zero transactions and zero entries |
| Preview followed by revoked mailbox, explicit authentication failure and attempted post | Still empty |
| Authorized post under the renewed member | One transaction and two matching entries |
| Restart and repeat the same claim | Same transaction, same two entries |
| Restart and acknowledge | Same entries plus one signed delivery receipt |

The budget authority then checks the signed acknowledgment and retries reconciliation. Require one acknowledged reservation and zero pending. The initial measurement still uses test infrastructure. These steps exercise a private practice ledger. They prove neither real funding nor entitlement to public awards.

The [local exchange](../../scripts/verify_mycelium_rewards.py) runs the allocation and wallet commands against two temporary profiles. It exercises preview, commit, signed acknowledgment, retries and final reconciliation. The expected statement has one 38 milli-BP reservation, one acknowledgment and zero pending. Two test-only helpers create a synthetic key and provide a wallet with a test session. No live mailbox, key material or budget is required. The [two-machine rehearsal](mycelium-qualification.md#repeat-safely) runs the operator and recipient on separate hosts.

With `--measured`, the [recipient](../../crates/monarr-swarm/tests/reward_checks/coordinator/lab.rs) uses a signed reward-only access grant and the production HTTPS mailbox verifier against a local test provider. The [witness exercise](../../crates/monarr-swarm/src/bin/myceliumd/service_probe.rs) generates one private hybrid seed, adds a hard link, checks the signed manifest against the metainfo and rechecks every piece. It keeps the original descriptor open and compares device, inode, link count and digest. Each of two observers requests eight proofs over SwarmNoise, at least 24 seconds apart. The settlement key lives in a separate process. The script independently calculates the supplement, requests a preview and a posting, retries and reconciles the signed acknowledgment. Mailbox denial and a conflicting catalog file root each block posting until corrected.

The observer identities, item review, continuous availability decision, holder count and operational epoch are synthetic. The test measures actual responses at two times. In the original modes, both observers and the issuer run in the test recipient process. The plain `--measured` scenario exercises a hard-linked path outside an enrolled broker pool.

With `--managed`, the [pool fixture](../../scripts/mycelium_service_pool.py) starts two MonarrBT tracker sessions on one enrolled object. The reader receives a storage descriptor, validates the entire file and answers both ordinary piece requests and signed proof challenges. Only the Mycelium binding is detached in the negative test. Rebinding requires a fresh check before serving resumes. The verifier monitors both the managed pool and the recipient’s empty legacy seeds directory through settlement. This test uses one name for the original file. See [reader enrollment](mycelium-broker-seeding.md) and [release qualification](mycelium-qualification.md).

With `--independent`, the same pack test runs two [standalone witnesses](mycelium-witness.md#rehearse-locally) with separate local signing keys. The [responder](mycelium-responder.md) requires independent operator consent and a current session before answering either challenge. A separate test issuer retains the original jobs. The offline issuer command signs the pair after checking each observation. The allocation process requires the v2 review and both receipts and checks the same evidence again on retry. All roles still share the same test host and OS account.

After the closing observation, the independent rehearsal stages a second signed lease and obtains a second reward-only grant from the separate issuer. It checks that the original grant cannot sign in again. The operator reviews the original evidence and reserves its exact amount. The measuring process exits with an empty wallet. One fresh wallet process verifies the new mailbox session, previews the original claim and posts. A second fresh process signs in again, retries the same claim and acknowledges it. See the [controlled replacement results](mycelium-qualification.md#paying-for-work-completed-before-renewal).

With `--batch`, the rehearsal asks for eight thousandths of a practice point against a one-unit budget. The test issuer supplies the reduced quote. The script checks the member's private CLI responses, including every field allowed in a preview. It tries changing the policy, confirming without a preview, replacing authority settings and using an earlier preview. The script submits the same confirmation twice to test replay. Only one acceptance may exist. The receipt check must reject a missing file, a different authority scope, an altered maximum and a substituted signature. All three file bindings must stay unchanged before the first witness job. The test automates the choices. The [issuer review](../../crates/monarr-swarm/src/bin/myceliumd/review/offer_tests.rs) and [terminal display](../../crates/monarr-swarm/src/bin/myceliumd/ui/offer.rs) have separate tests.

### Follow the helper from receipt to reward

Run `umask 077` and then `python3 -B scripts/verify_mycelium_rewards.py --received --corrections` on a disposable test machine. Allow at least 16 minutes before UTC midnight or the rehearsal will wait until the new day. Use `--received` alone to finish after confirmation. The [driver](../../scripts/mycelium_received_rewards.py) runs the following checks on the same generated release and local member identities.

1. A signs the season and sends three files to B. B already has approval to receive and to earn credit. The [receipt checks](../../crates/monarr-swarm/src/bin/myceliumd/auth/received_lab.rs) tie the grants to both ends of each connection. A goes offline.
2. B reopens the existing pool and uses separate permission to share the files with C. Two private loopback tracker jobs also read B's files. Repeating either transfer must fetch zero bytes. Revoking the middle offer must refuse it while leaving the first episode usable.
3. The exercise retires B's receive and export approvals. The test issuer narrows B's access to rewards on the original lease. The [publication check](../../crates/monarr-swarm/src/bin/myceliumd/service_probe/received.rs) preserves A's signature and checks B's identity and files. The hybrid release and the two private tracker torrents have separate metadata.
4. After B accepts the reduced practice offer, the operator uses [the funded job command](mycelium-witness.md#issue-a-funded-observation-job) for both observations. Each preview is followed by a rejected wrong confirmation, an authorized signature and an identical replay. Two independent witness processes sample the middle episode. The issuer renews B's reward access after measurement. Monarr adds a library name to that same file. The ordinary wallet checks the new login and posts the original claim once. With `--corrections`, the test reverses that award and then restores it on appeal.

The award covers witnessed service of episode two. Completing C's transfer by itself earns zero. The test does not certify three episodes, simultaneous renewal of every permission, a live provider, or any external tracker. Inventory checks compare device and inode at transfer checkpoints. Filesystem watches also cover previews, intervals between new files, replay and the established helper pool. Directory events can merge while an expected file is created. These observations cannot rule out every transient operation by another process.

### Automatic renewal before settlement

Use `--scheduled` to replace the manual lease change in the independent exercise. After the second observation the [fixture](../../crates/monarr-swarm/src/bin/myceliumd/auth/scheduled_lab.rs) starts a normal service timer. A [local operator](../../scripts/mycelium_reward_renewal.py) starts three HTTPS membership witnesses, the coordinator and the original profile issuer. A separate [daily publisher and three signer processes](mycelium-epoch-publisher.md#decision-and-recovery) generate the next revision after measurement. The rehearsal withholds one approval first and requires publication to wait. The coordinator and three member witnesses then read their respective local daily documents. The installed package must match all four. Check `scheduled_epoch_publication` for the signer and reader counts. The profile issuer receives no epoch secret. The worker must install a new reward-only grant, lease and operational key while preserving the original profile files. Check the first timer pass and each authority journal before taking the roles offline. A restart with only the old enrollment must fail. Restore the active record in place. The scheduled test reserves five minutes before UTC midnight and keeps the original claim deadline. See the [timer and payment results](mycelium-qualification.md#automatic-renewal-and-delayed-payment-on-the-same-member).

In the independent, scheduled and integrated exercises, the standalone daemon [binds all three files](mycelium-responder.md#check-the-members-receipts) before measurement. The test removes only its disposable starter references after verifying the replacements. The daemon refuses to substitute another episode's valid owner, even with updated local consent. Both wallet restarts compare all three signed receipts with the original profile and pool without opening the broker. A library alias changes the reference count and leaves those receipts intact.

In each case the test denies the mailbox and then accepts the same grant again. A request captured before denial must still fail at commit. A fresh request in a new wallet process posts the original amount. The next process replays and acknowledges it. Both tracker jobs must answer new reads at each checkpoint, including while the wallet is down. Check `peer_reads_by_phase` and `pool_state_by_phase` for the two jobs, the three physical files, nine bindings before library import and zero writers.

These are isolated test processes on one host. The fixture generates the synthetic membership keys during setup. The two service witnesses have their own signing keys. No real mailbox, independent key custody, real tracker, fully automated award approval or production budget is exercised. The [paired timer exercise](mycelium-profile-renewal.md) covers both Monarr clients and reciprocal transfer permits separately.

The [wallet tests](../../crates/monarr-swarm/tests/reward_checks/renewal.rs) simulate two replacements and a damaged local history. They check that a zero-credit interval survives rotation and contributes to the next payment, two simultaneous requests yield a single posting and a session change at commit blocks the queued payment. The [membership tests](../../crates/monarr-swarm/src/control/renewal/tests.rs) use signed quorum packages to exercise rollback during installation and a legitimate subnet change that breaks eligibility for an older claim.

With `--pack`, the [three-file rehearsal](mycelium-broker-seeding.md#rehearse-a-season-pack) validates the same service and recovery paths using the middle episode. Python independently reconstructs its file root and each sampled leaf. The proof for the complete file excludes both neighboring episodes and all alignment zeros.

The [isolated ledger tests](../../crates/monarr-swarm/tests/reward_checks/mod.rs) use a synthetic roster, scoped test session, signed proofs and temporary profile. They check a shadow rollback, simultaneous submissions, balanced legs, restart replay, tampering, cap failures and lease revocation. The [process test](../../crates/monarr-swarm/tests/myceliumd.rs) starts the real daemon and verifies unauthenticated posting is refused. No production policy or live mailbox is used. A cross-machine rehearsal can run the compiled daemon test artifact with the filter `rewards::tests::`.

The [coordinator tests](../../crates/monarr-swarm/tests/reward_checks/coordinator.rs) use a 38 milli-BP daily budget. Two members racing for its last allocation could reserve only once. Failure inside the transaction rolled back the signed output and the reservation. Failed delivery after commit recovered exactly the original document. The 5 MiB audio fixture at four verified holders posted one 38 milli-BP credit and one matching treasury debit after concurrent submissions. Restart replay left the balance unchanged. An injected failure on the credit leg left both balances unchanged and the same award could then be retried once.

### Library import during renewal

Use `--integrated` to run the scheduled exercise with Monarr. Two tracker jobs serve three files. The [recipient](../../crates/monarr-swarm/tests/reward_checks/coordinator/lab/library.rs) opens a private control socket on the measured profile between witness collection and wallet settlement. The daemon shares the renewal worker's active login. The [Monarr client](../../scripts/mycelium_reward_library.py) pins the profile to the enrollment and later compares it with the signed award. The test allows no file-transfer peer or additional download permission.

| Checkpoint | Broker references | Names | Physical files |
|---|---:|---:|---:|
| Measured service with two trackers and three signed member bindings | 9 | 3 | 3 |
| Reuse of the signed binding and Monarr preview for episode two | 9 | 3 | 3 |
| Committed Monarr library hard link | 10 | 4 | 3 |
| Repeated import, renewal, second offer and wallet reconciliation | 10 | 4 | 3 |

The test verifies the same middle episode binding at measurement, Monarr preview, offer, renewal and settlement. The storage outage test uses the synthetic member's own reference and checks the exact object on reattachment. Monarr verifies that both tracker jobs use the same pool. Each checkpoint also requires fresh verified peer reads. A healthy status alone cannot pass the test.

The [pool checks](../../scripts/mycelium_service_pool.py) hold the original identity, size, modification time and digest fixed. Only the expected library name and the middle file's link count may change during import. The verifier checks the namespace before and after the operation and watches the files and directories throughout. macOS can combine several directory events into one. This limits what the watcher can prove about activity inside the link operation. The broker uses [a direct hard link](../../crates/monarr-storage/src/payload/store/namespace.rs) and fails if it cannot create that link.

After the control socket closes, Monarr must still verify the existing library item, refuse a fresh import and open its original catalog after a forced restart. This rehearsal uses one host, a synthetic mailbox and a test budget. It does not activate a live swarm.
