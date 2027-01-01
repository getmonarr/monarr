# What should Monarr reward?

**Current plan** · [The Mycelium rescue plan](mycelium-rescue-plan.md) applies this review to one-click seeding, freeleech below five seeders and temporary bonuses for verified service. Its [storage implementation](mycelium-rescue-plan.md#how-the-storage-engine-enables-the-game) and [release tests](torrent-storage-verification.md#release-tests) govern every experiment below. Each additional source in these examples is an independent holder. A second path or client using the same physical file adds no independent supply.

**A design review of Monarr and Mycelium** · Working tree based on `5500fb5`, including uncommitted changes · [Reproduce the calculations](#reproduce-the-calculations)

**Decision.** Keep ordinary Monarr useful to someone who never shares anything. For Mycelium, test whether members will voluntarily keep a wanted release available for one another. Keep bonus points (BP), automatic penalties, recruitment rewards and hosted benefits out of that first test. The present design has enough rules to run a fairly demanding club. It has yet to demonstrate why someone would be glad to make a second contribution.

[Member journey](#2-where-a-members-path-breaks) · [Calculations](#3-what-the-proposed-rules-actually-reward) · [Research](#4-what-evidence-from-other-communities-changes) · [Proposed experience](#5-the-smallest-version-worth-playing) · [Pilot](#6-how-to-decide-whether-this-is-sufficient)

The most promising moment is simple. **Another member got a complete season from my copy while the original source was offline.** That is a real win even if I never open the dashboard. Monarr already knows which files I have, when a season is complete, what I am allowed to share under local policy, and when I need space. The operator must still confirm permission to redistribute. Those facts let it offer a useful choice that a generic points table cannot.

Three findings drive the recommendation.

1. **The ordinary path from contribution to payoff is incomplete.** The transfer machinery can move real bytes. The best settlement example starts by directly funding a test wallet, acts for both parties inside one service, and accepts a single successful check. I could not trace a new member earning and then spending the resulting points across independent installations.
2. **Even with every connection finished, personal and collective incentives can diverge.** At equal storage cost, a member can earn more by supplying a sixth copy of an established release than a second copy of a sparsely requested one. Sometimes the sixth copy *is* better. The missing information is whether people are failing to retrieve the release.
3. **The strongest alternative to points is already in the product.** A verified exact match can let a member help with a file they already hold. Test the size of that opportunity first. If eligible overlap is scarce, work on retention by current holders, finding requested editions and handing off files before removal.

This is a product and mechanism review. The [release hold](../MONARR_RELIABILITY_PLAN.md#release-and-rollout) remains appropriate. The [original plan](monarr-swarm-master-plan.md) records intended rules, the [handoff](monarr-swarm-handoff.md) records engineering trials, and the code below shows what I could trace. No member population, companion billing service or production network was measured.

## 1. Two products, two kinds of progress

| Person | Choice that matters | Feedback worth keeping | What would backfire |
|---|---|---|---|
| Household viewer | Choose something the household wants | Requested → available → plays on this device | Exposing sharing status or making viewing contingent on points |
| Library operator | Spend space, wait for a better edition, or safely release it | A complete playable season, fewer missing items, space genuinely freed | Rewarding acquisition volume, deleting titles to maintain a streak, or more daily admin visits |
| Occasional member with little spare capacity | Keep one existing match, help periodically, or decline | One verified contribution, its cost, its end date and its effect | Requiring continuous availability or a large library before the first useful act |
| Always-on collector | Choose which editions to preserve within a fixed budget | Duplicates retired safely, recoveries and continuity through outages | Paying indefinitely for idle duplicates or for one particular way of packaging files |
| Curator or sponsor | Resolve a mismatch, help someone join, or review evidence | A corrected release that stays available, an independent new contributor | Paying for agreement, invite count or descendants' consumption |

For **Monarr**, a good repeatable challenge is “finish this season within my quality and disk budget.” Show the missing episode, the next safe action and the result of the next automated pass. At cleanup, show what remains playable, what is still pinned and why. These are natural extensions of [the local-first workflow](../../README.md#start-here), [household request states](../MONARR_FIRST_USE_REVIEW.md#L39) and [existing seed and storage filters](../../crates/monarr-ui/src/views/ops/storage.rs#L745). Keep external tracker accounting, household permissions and Mycelium standing separate.

Consider a household waiting on episode six. The operator can accept a smaller edition that meets the profile now, wait for the preferred edition, or keep the current cut and fix the missing subtitle. Show the projected space change and any protected files before the choice. Close the task when the correct episode and requested track are usable. Save the preference where appropriate. The next time Monarr handles that choice automatically, the operator has gained a capability. A useful test is whether the household gets more of its chosen titles playable with fewer interventions and fewer unwanted replacements. If an extra progress screen adds work without changing a decision, leave it out.

For **Mycelium**, make the game cooperative resource allocation. One member has storage, another has an exact match, a third can check the result. A member can care about a collection, choose a role and see a shared outcome without tracking an invitation tree. Offer a limited optional objective such as “Two of six requested seasons still need a second source.” Retire it when the gap closes. A healthy week can have zero tasks.

## 2. Where a member's path breaks

The existing [operations guide](../OPERATIONS.md#mycelium-verification-in-an-isolated-installation) describes an important asymmetry. Once enabled and configured, normal automated searches can draw on the swarm. Completed imports can remain seeded. Contributing an existing library through matching, backfill or new publication takes separate opt-ins. That consent boundary is valuable. It also makes growth in searches a weak proxy for growth in supply.

| Member expectation | Evidence in this checkout | Product consequence |
|---|---|---|
| “My sponsor invited me, so I can start.” | The [sponsor creates a signed invitation](../../crates/monarr-swarm/src/control/membership.rs#L627). The [documented enrollment](../OPERATIONS.md#check-membership-and-enrollment) takes an exclusive CLI session, a signed lease and a membership bundle. I found no ordinary invite-to-lease exchange here. [The lab](monarr-swarm-handoff.md#L183) also saw expiry interrupt new activity. | Test invitation, first useful action and renewal without staff repairing state. Separate missing authorization from poor behavior. |
| “I can find something worth keeping.” | [Catalog counts start at one](../../crates/monarr-swarm/src/db.rs#L353). The [common manifest projection](../../crates/monarr-swarm/src/catalog.rs#L264) and [write](../../crates/monarr-swarm/src/db.rs#L1478) omit network count, reward multiplier and linked request columns. A [separate delta path](../../crates/monarr-swarm/src/catalog.rs#L1077) projects some fields. I found no live updater for independent availability. The [rewards view](../../crates/monarr-ui/src/bin/monarr-swarm/bounties.rs#L46) presents earnings and networks. | “Unknown,” “one observed,” and “only one left” need different evidence. Suppress unsupported payouts and scarcity labels. |
| “My contribution will count.” | [Transfers exchange receipts](../../crates/monarr-swarm/src/peer_transport.rs#L1957). The [10% obligation logic](../../crates/monarr-swarm/src/pos.rs#L646) exists separately. [Standing](../../crates/monarr-swarm/src/control.rs#L126) reads balances and obligations. The only obligation insert I found was [test setup](../../crates/monarr-swarm/src/flagging.rs#L1900). I found no production sequence driving time credit, mint, rank and lease updates. | An [empty list](../../crates/monarr-ui/src/bin/monarr-swarm/standing.rs#L243) can sound like clearance. Display accounting availability and freshness explicitly. |
| “Another member can find and fill my request.” | [Creation](../../crates/monarr-swarm/src/control.rs#L633) leaves external IDs, season and episode empty, uses a default contract and disables the rank discount. The [library matcher](../../crates/monarr-swarm/src/requests.rs#L1643) requires an [external ID match](../../crates/monarr-swarm/src/requests.rs#L1765). [Submission](../../crates/monarr-swarm/src/control.rs#L1136) needs the local publisher's already-linked manifest. [CAPMail messages](../../crates/monarr-swarm/src/capmail_bridge.rs#L230) cover peer presence, pings and catalog announcements. I found no cross-node request or account settlement feed. | Test discovery on a separate machine, exact edition acceptance and a remote spendable payout. A text title alone cannot close this path. |
| “I can see when I will get paid or refunded.” | [Submission enters a hold](../../crates/monarr-swarm/src/requests.rs#L1151). The [visible list](../../crates/monarr-swarm/src/requests.rs#L1718) selects only open and reopened requests. [Maintenance](../../crates/monarr-swarm/src/lib.rs#L442) expires unfilled requests. The [no-evidence test](../../crates/monarr-swarm/src/requests.rs#L2878) leaves 1,000 BP locked in a pending hold. I found no scheduled settlement or terminal timeout for that state. | Keep an activity history, a next check time and a bounded neutral resolution for every hold. |
| “I can report a bad file I received.” | The [uploader stores the receipt](../../crates/monarr-swarm/src/peer_transport.rs#L1342) in its [local database](../../crates/monarr-swarm/src/peer_transport.rs#L1451). [Reporting](../../crates/monarr-swarm/src/flagging.rs#L1371) queries the reporter's local downloader evidence. I found no matching write on the receiving device. [Ordinary control](../../crates/monarr-swarm/src/control.rs#L659) supplies Initiate and subjective evidence. | Exercise a legitimate report from the downloader with no seeded fixtures. Give everyone a free private way to stop using and report a suspect release. Separate that from penalizing a publisher. |
| “I can pause and recover.” | The [pause text](../../crates/monarr-ui/src/bin/monarr-swarm/standing.rs#L374) still calls for sharing. [Global pause](../../crates/monarr-swarm/src/peer_transport.rs#L1038) also gates [piece service](../../crates/monarr-swarm/src/peer_transport.rs#L1300) and [proof checks](../../crates/monarr-swarm/src/peer_transport.rs#L1495). [Seed-only access](../../crates/monarr-bt/src/swarm_noise.rs#L563) is a separate lease state. | Distinguish “stop new commitments” from “stop all traffic.” Show what stops, remove coverage immediately when appropriate, and never let a platform outage create member debt. |

**What the strongest test tells us.** The [live transport test](../../crates/monarr-swarm/tests/swarm_live_transfer_e2e.rs#L706) funds B with 2,000 BP, invokes A's fill through B's request service, performs a real peer challenge, then evaluates the hold at a simulated 72 hours and accepts 1/1. This is useful integration coverage. It leaves three open questions. Can A discover B's request independently? Can A spend the proceeds on A's node after a restart? Can the network distinguish three days of service from one good moment?

For the next trial, count a read, a receipt, a completed retrieval, a later successful retrieval and a settled payment separately. [The upload counter](../../crates/monarr-swarm/src/peer_transport.rs#L1300) advances while serving a local read, before peer acknowledgement. The [block proof path](../../crates/monarr-swarm/src/peer_transport.rs#L2196) has single-file, root and [64 MiB limits](../../crates/monarr-swarm/src/peer_transport.rs#L75). Test representative large files and multi-file seasons before using results to judge anyone.

## 3. What the proposed rules actually reward

Everything in this section is conditional on the rules being connected. The [offline experiment](../../crates/monarr-swarm-econ/examples/incentive_review.rs) calls the Rust mint, daily cap and reviewer selection functions directly. It also computes three explicitly hypothetical scenarios for reachability, sampling and invitations. These are counterexamples and sensitivity checks, not observations of member behavior.

### A member with one spare 10 GiB slot

A has one current source and one past completion. B has five sources and two qualifying completions across distinct groups and networks. Both are equally large, with fresh seeds, no origin or rescue bonuses and no upload bonus. The member joins on a new network. The [hourly formula](../../crates/monarr-swarm-econ/src/mint.rs#L545) pays **0.838 BP for A's second copy and 0.999 BP for B's sixth**. With zero past completions A earns 0.279. With two qualifying completions A earns 2.792 and wins. A fulfilled verified request can also unlock demand.

Which saves more failed attempts? Let each complete source independently be able to serve an attempt with probability `p`. One extra copy helps when every existing source misses and the new one succeeds. For `n` current sources and `D` attempts, the expected gain is `D × p × (1 − p)ⁿ`. Assume 100 prospective attempts on A and 10,000 on B for scale.

| Per-source reachability | Extra successes with A | Extra successes with B | Demand B needs relative to A to break even |
|---|---:|---:|---:|
| 50% | 25.00 | 156.25 | 16× |
| 80% | 16.00 | 2.56 | 625× |
| 95% | 4.75 | 0.003 | 160,000× |

At 80%, A prevents 6.25 times as many misses despite B's hundredfold demand. At 50%, B is the right choice. **Both “always save the rarest” and “always chase demand” lose in plausible cases.** A completion count also misses people who gave up because nobody could serve the file. Start with recent failed attempts, explicit requests and independently observed coverage. Keep a small, separately chosen preservation list for things the group values even when traffic is zero.

The hypothetical 100 and 10,000 attempts represent relative prospective demand, independent of recorded past completions. A new copy changes availability here, with no change in underlying demand. The toy model ignores partial peers, congestion, differing uptime, retries and correlated outages. A hundred sources behind one outage may add little. A shared IP range can also contain independent people. Use actual retrievals to decide when the estimate is wrong. Never equate a network prefix with a person.

### The cost of getting started

Start at zero BP. Each row keeps the indicated number of 10 GiB releases. Qualifying history and network count are held constant, age advances at the beginning of each new day, and there is no spending, uploading bonus, rescue, debt or cap pressure. Each price is evaluated separately. [Opening a request costs 1,000 BP](../../crates/monarr-swarm-econ/src/requests.rs#L13) in escrow. [A flag bond is 100 BP](../../crates/monarr-swarm-econ/src/ledger.rs#L24).

| Portfolio | Verified hours per day per release | BP by day 30 | First day with 100 BP | First day with 1,000 BP |
|---|---:|---:|---:|---:|
| One sole copy, no completions | 8 | 89 | 34 | 224 |
| One sole copy, no completions | 24 | 267 | 13 | 91 |
| One of two copies, one completion | 24 | 802 | 5 | 37 |
| One of two copies, two qualifying completions | 24 | 2,674 | 2 | 13 |
| Five releases like the preceding row | 24 | 13,369 | 1 | 3 |

This is a price comparison, not a claim that a seeder qualifies to flag their own release. Members with few eligible holdings and few verified opportunities can face the longest wait for their first request. The same 1,000 BP is a season-long goal for one member and a routine expense for another. Use a single outstanding nontransferable request per new member, with duplicate merging, cooldown and expiry. Test whether anyone needs additional buying power.

The [10 GiB obligation](../../crates/monarr-swarm-econ/src/mint.rs#L68) is 120 verified hours within 21 days or one full upload equivalent. An equally sized sole holding earns only 176 BP in 21 full days absent demand. Even the two-network, one-completion example reaches 1,500 BP for its seven-day extension on day 51. A member capable of seeding continuously would ordinarily clear long before then. The people with interruptions have less earning time. Make the first recovery option available without BP.

### Incentives that change behavior in the wrong direction

| Situation | Calculation or code | Design response |
|---|---|---|
| A second holder joins | For a proven 10 GiB release, each holder earns 4.467 → 2.792 → 1.579 BP/h at one, two and three networks. The first holder loses 37.5% on gaining a backup. Total hourly issue goes 4.467 → 5.584 → 4.737 and eventually 27.900 at 100 networks before caps. | Protect the agreed rate until the term ends. Give the first holder credit for a verified handoff. Limit the total reward budget for one edition. |
| A season can be packaged differently | Ten separate 1 GiB episodes pay 0.630 BP/h against 0.279 for one 10 GiB pack with no demand. For 40 GiB the difference is 1.540 vs 0.687. Singles can consume ten download obligations against an Initiate's [five slots](../../crates/monarr-swarm-econ/src/lib.rs#L193). Hours can overlap. | Normalize by distinct covered episodes and edition, including duplicates. Match the [complete-season workflow](../OPERATIONS.md#L401). Preserve meaningful language, accessibility and quality variants. |
| Five contributors share one prefix | [The cap](../../crates/monarr-swarm-econ/src/mint.rs#L620) allocates five equal 6,000 BP claims as 6,000, 3,000, 0, 0, 0 in sorted member-ID order. [The test](../../crates/monarr-swarm-econ/src/sim.rs#L1637) checks the total. | Require permutation fairness. A proportional cap gives 1,800 each here. Keep identity confidence separate from evidence of actual service and offer review for shared networks. |
| A veteran has one strike | [Rank](../../crates/monarr-swarm-econ/src/mint.rs#L477) returns Initiate for any strike. Composed with [standing](../../crates/monarr-swarm-econ/src/lib.rs#L193), a Vanguard drops from 150 slots to three. | Preserve earned history. Apply temporary limits only to new commitments. Show the reason, evidence, appeal and recovery date. |
| A member helps early | [Rescue eligibility](../../crates/monarr-swarm-econ/src/mint.rs#L676) needs 14 days of age, 48 hours scarce, at least three completion records with diversity, and additional exclusions for redemption. Young or unserved work misses recognition. | Recognize preventing a loss as well as fixing one. Never make waiting for scarcity the best move. Keep redemption possible if the queue is empty. |
| A season prize is offered | The [score](../../crates/monarr-swarm-econ/src/vouchers.rs#L174) combines counts and a retention score. If retention is supplied as a fraction, one rescue contributes 0.40, four times the entire 0–1 retention range at weight 0.10. At 50 eligible candidates the minimum five awards means 10% win. | Prefer private milestones for distinct services. A relative tournament makes helpers compete for the last rescue and can reward volume over durability. |
| A request is filled by its own funder | The [self-fill rule](../../crates/monarr-swarm-econ/src/requests.rs#L436) strips Pioneer and leaderboard credit. [Scarcity](../../crates/monarr-swarm-econ/src/mint.rs#L559) can unlock on a fulfilled request. A future join on settlement alone could mistake self-funding for independent demand. | Require a distinct beneficiary before counting demand or rescue credit. Test the combination of rules. |

### How sample count changes a 95% threshold

[Settlement](../../crates/monarr-swarm-econ/src/requests.rs#L247) applies a pass fraction after 72 hours. With independent checks, identical pass probability and no missing observations, clearance is the binomial probability of at least `ceil(0.95 × checks)` passes.

| Checks | Pass chance 90% | Pass chance 95% | Pass chance 98% |
|---:|---:|---:|---:|
| 1 | 90.0% | 95.0% | 98.0% |
| 19 | 13.5% | 37.7% | 68.1% |
| 20 | 39.2% | 73.6% | 94.0% |
| 60 | 13.7% | 64.7% | 96.8% |

One extra check changes the tolerated failures from zero to one. The member did nothing differently. Real interruptions cluster, making a fixed percentage even harder to interpret. Schedule checks across the term, record the denominator and independent observers, and label missing witness capacity **unknown**. Calibrate against successful complete transfers on ordinary home hardware. Keep this advisory until false decisions are measured. A successful delivery can be acknowledged immediately, with retention credited separately over time.

### Can a small group govern itself?

- **Reviewers.** [The selector](../../crates/monarr-swarm-econ/src/requests.rs#L512) needs three eligible reviewers with separate groups and prefixes after excluding the parties. The controls use cluster for [requester](../../crates/monarr-swarm/src/control.rs#L637) and [filler](../../crates/monarr-swarm/src/control.rs#L1225). With distinct parties and ideal participation, four groups fail, five just fit, and a third distinct disputing group requires six. Even six gives no spare in that case. Preflight actual panel capacity before any escrow. Where unavailable, allow an unpriced request or a neutral refund. Never weaken the exclusions to force a verdict.
- **Judgment.** Preserve independent corroboration, the [funded defect remedy](../../crates/monarr-swarm-econ/src/ledger.rs#L614), voluntary correction and the prohibition on buying away strikes. When fully funded, 200 BP pays at most 150 to Patrol and burns at least 50. That protects one transaction. Meanwhile [majority stipends](../../crates/monarr-swarm-econ/src/requests.rs#L555) pay for agreeing with the outcome. Budget review work separately and measure reversals. Keep invite freezes narrow. The [model's restricted member](../../crates/monarr-swarm-econ/src/tree_risk.rs#L902) needs adoption while [runtime adoption](../../crates/monarr-swarm/src/control/membership.rs#L678) needs an active member. Demonstrate a feasible recovery path before imposing collateral limits.
- **Growth.** Start five supernodes with three invites each and one more every 30 days. Every invite immediately becomes a hosted member. Everyone qualifies as Archivist at day 45, uses one invite then and another every 60 days. With [four levels](../../crates/monarr-swarm-econ/src/tree_risk.rs#L111), that gives **210 recruits through day 180**, including day 180. Accelerating everyone's subsequent cadence to 45 or 30 days gives 325 or 435. These scenarios omit promotion grants, mentor bonuses, extra supernodes, outside allocations, churn and activation lag. They are illustrative, not a ceiling. [Runtime invite issuance](../../crates/monarr-swarm/src/control/membership.rs#L653) counts issued rows against a certificate quota, with no expiry filter there. Verify the actual renewal policy. The [500-seat or 180-day trigger](../../crates/monarr-swarm-econ/src/vouchers.rs#L77) is a poor measure of whether a member can find anything. Say which condition fired. Never tie discipline to how many people buy hosting.
- **Money.** [Annual Mastery](../../crates/monarr-swarm-econ/src/vouchers.rs#L257) adds 48 high-availability weeks, no strikes and rescue or publication thresholds to a 150,000 BP burn. [Self-hosting is free in the model](../../crates/monarr-swarm-econ/src/vouchers.rs#L35). Keep hosting and gifts optional and outside trust, review power and access. A capped benefit is a poor primary reason for everyone to help.

## 4. What evidence from other communities changes

### Reciprocity has real value, and it has limits

A [measurement study and game-theoretic analysis of private P2P communities](https://cse.engineering.nyu.edu/~ross/papers/private_incentive.pdf) found stronger sharing under persistent ratio incentives and identified the corresponding risk of collusion. That is a strong argument for some form of reciprocal expectation if voluntary provision fails. [Jia and colleagues' study of private communities](https://www.sciencedirect.com/science/article/abs/pii/S1389128613004131) also observed long, often unproductive seeding and members optimizing near the required ratio. The studies concern older tracker populations. Their rates should not be imported into an automated, invitation-only service.

**Implication.** Keep time as an alternative to upload volume. Members cannot manufacture healthy demand for a quiet title. Measure retrieval and coverage separately from effort. If free riding persists, test a limit on *new competing requests* while one is outstanding, with recovery built in. A household should never need to download things it does not want just to advance.

[Kaune and colleagues](https://arxiv.org/abs/0912.0625) studied 46,000 torrents and found intermittent unavailability and completions even without a complete seeder present. [LOCKSS](https://www.lockss.org/use-lockss/how-lockss-works) organizes preservation status around meaningful archival units and verification. For Mycelium a full, correct, independently retrievable edition is a better preservation target than the number of connected peers. A partial peer can still help a transfer.

### Balanced accounting says little about motivation

[Private P2P economic analysis](https://pure.tudelft.nl/ws/portalfiles/portal/44260929/2522748_a_Jia_IEEETPDS_2013.pdf) and [Kash, Friedman and Halpern's scrip model](https://arxiv.org/abs/1204.3494) describe conditions where insufficient credit suppresses demand or abundant credit reduces willingness to serve. Mycelium differs because BP need not gate ordinary downloads. The failure might be a dead request market alongside a functioning transfer network.

A 1,000 BP pledge redistributes 950 and burns 50 at the ordinary rate. If that were the only sink, offsetting 1,000 BP of issuance would require **20 such settlements**. Returning escrow moves purchasing power without destroying it. Check the [settlement arithmetic](../../crates/monarr-swarm-econ/src/ledger.rs#L366) against actual demand before deciding on a currency. A hosted benefit cannot provide equal utility to someone already self-hosting for free.

### Give people a specific way to help

- In [MovieLens field experiments](https://onlinelibrary.wiley.com/doi/full/10.1111/j.1083-6101.2005.tb00273.x), emphasizing what was distinctive about someone's possible contribution and setting specific goals increased ratings. Other predictions failed. A useful test here is “You have a matching copy of the one missing episode” versus “Earn more BP.”
- [Wikimedia's four-wiki controlled experiment](https://www.mediawiki.org/wiki/NEWTEA) estimated a rise from 21.6% to 24.1% in first article edits with a bundle of newcomer features. It did not establish a separate improvement in return probability among already activated users. Test first contribution and voluntary repeat separately.
- [Restivo and van de Rijt](https://journals.plos.org/plosone/article?id=10.1371%2Fjournal.pone.0034358) randomly awarded recognition among highly productive Wikipedia editors. Their result supports testing appreciation with regulars. It cannot predict how first-time Monarr operators respond. [Stack Overflow badge research](https://www-cs.stanford.edu/people/jure/pubs/badges-www13.pdf) and [a later study across three sites](https://asistdl.onlinelibrary.wiley.com/doi/10.1002/asi.24409) suggest thresholds can steer activity and effects vary by contributor. Measure retention *after* a milestone.
- [ArchiveTeam Warrior](https://wiki.archiveteam.org/index.php/ArchiveTeam_Warrior) lets volunteers delegate project choice. [BOINC's credit design](https://boinc.berkeley.edu/boinc_papers/credit/text.php) tries to align personal credit with utility to the project. Offer “use up to my budget on matching releases” only after the person understands one concrete example. Borrow the delegation, leave individual rankings private.
- [Helldivers 2's global objectives](https://blog.playstation.com/2024/02/06/helldivers-2-story-recap-plus-free-post-launch-story-updates-confirmed/) give many small actions a visible shared consequence. [Discourse's trust design](https://blog.discourse.org/2018/06/understanding-discourse-trust-levels/) separates gradual participation from staff selection for leadership. [Stack Overflow's bounty rules](https://stackoverflow.com/help/bounty) spell out a limited period of increased attention. Borrow the shared finish line, supervised authority and defined duration. Avoid real-time pressure, public viewing histories and any implication of guaranteed delivery.

The product examples demonstrate design possibilities. They do not establish causal effects for Mycelium.

## 5. The smallest version worth playing

**Pitch.** Choose what to help keep available. Set how much space and time to give. See when it worked. Leave when you need to.

### A sample week

| Moment | What the operator sees | What must be true |
|---|---|---|
| First use | “One season you already have needs another source. Keep 10 GiB available for seven days?” **Review** · **Skip** | Local, authorized, exact full match. Show last check, source permissions, possible extra disk use, upload cap, end time and immediate stop. Skip has no cost. |
| After consent | “Your files match. Waiting for an independent check.” | Reserve the gap briefly, revalidate eligibility and budget, bind only the approved release to the existing protected file, leave new publication off. Other volunteers can choose another gap. |
| First evidence | “A second source was reachable at 18:20.” | Another node fetched and verified data from this source. Label sampled evidence accurately. A full-copy claim needs a complete verification. |
| Later | “One complete retrieval succeeded while the original source was offline.” | Actual end-to-end evidence. Distinguish a lab check from a member delivery. When silent, say only what was checked. |
| Day seven or sooner | “Your commitment ended. Keep helping, choose another, or finish.” | No forced renewal. Ask for a replacement before expiry where useful. End this permission even if nobody volunteers. Preserve existing independent shares and all library data. |

**The interesting decision** comes when the same 10 GiB could preserve an obscure favorite, complete a waiting request or be freed for the household. Show the cost and consequence of each choice. Let the member prefer a collection, cap their contribution, reserve free space, or delegate only within that policy. Automate the work between decisions. One optional private weekly summary is enough.

**Provide several paths to mastery.** A keeper values continuity across a collection. A finder matches an unmet request to a permitted edition. A curator resolves a duplicate or confirms a correction. A mentor helps someone reach their first independent success. Preserve a quiet history of these accomplishments. Offer more control over preferences and batch decisions as people learn. Keep trust decisions separate from disk size, spending, tenure and collection popularity. A title’s only current holder should be able to volunteer continuity. An empty library should allow a bounded request and recipient confirmation.

**Make exit part of the mechanic.** A match can [fall back to copying the file](../../crates/monarr-swarm/src/ingest.rs#L1304). A hard link can also keep bytes allocated after another name disappears. Show pinned bytes separately from additional allocation. Disable that fallback before the trial. Use a protected read mapping or verified hardlink. If either a temporary duplicate or an interruption to another seed would be required, block the new action. There is no copy override. Stop only trial-specific sharing at expiry. [Removing a staging row](../../crates/monarr-swarm/src/backend.rs#L1066) and [checking which imports are staged](../../crates/monarr-swarm/src/control.rs#L878) together do not establish lasting opt-out. Rehearse expiry, restart, re-import and backfill with a persisted exclusion. Keep any physical cleanup a separate reviewed action.

**Keep it private.** Preserve [administrator-only review](../../crates/monarr-web/src/swarm_routes.rs#L1), [source exclusions](../../crates/monarr-swarm/src/ingest.rs#L4), explicit redistribution permission and disabled-by-default publication. Never turn household watch history or private searches into network requests. Match locally. Publish a request only with separate consent. Do not send titles, handles, exact schedules or network locations in community progress reports. Suppress small-group breakdowns that identify someone.

### Where a currency could earn a place

The strongest case for reciprocity is a member whose automation keeps finding other people's copies while the member releases every file at the earliest opportunity. They may rationally expect someone else to provide continuity. A group goal by itself gives them little reason to change. But if they already seed every completed import indefinitely, paying them for the same behavior buys nothing. Measure how many additional independent days of service an offer causes, including what the member stops keeping to make room.

The risk runs both ways. A reliable collector may stop contributing when a dashboard turns a voluntary favor into an indefinite obligation. A highly automated operator may meet every threshold with no extra effort. Give the first person a clear exit and the second person a bounded way to take on a genuine shortage. Test the following alternatives in order.

| Alternative | When it wins | When to move on |
|---|---|---|
| Existing automation and personal collections | Most needed releases are already reachable. People voluntarily keep what they value. | Persistent, measurable single-source gaps remain. |
| A specific opt-in task, outcome receipt and group progress | An eligible member exists but cannot see the need or the effect. | The offer is understood, costs fit, yet recurring requests still crowd each other out. |
| One outstanding request per member, co-signing duplicate needs | Demand needs prioritization or spam control. Each member can express one genuine need. | Repeated evidence shows materially different costs and some high-value tasks remain unfilled despite willing suppliers. |
| Budgeted BP for scarce service | Members can explain what they want to spend, earning is feasible, and a controlled trial shows additional durable supply. | Rewards increase duplicate copies, idle balances, pressure or support burden without improving retrieval. |

If BP earns its place, test **one spend** first, extra prominence for a time-limited, already eligible request. Keep one basic request free. Fund fixed, expiring offers from a bounded weekly allocation per edition. Protect an accepted offer's rate, pay for distinct verified intervals and a successful handoff, and stop new offers once the gap closes. A request transfers existing BP. Treat rewards issued by the system as new supply and account for them separately. Keep BP out of moderation authority, recovery, ordinary viewing and hosted discounts during evaluation.

Do not choose a new exchange rate yet. First ask people to choose between real alternatives with the same capacity cost. If they repeatedly prefer their own projects, the binding constraint may be willingness, eligibility or time. A higher number in a wallet only helps if the member wants what it buys.

## 6. How to decide whether this is sufficient

### Prove the loop before testing the incentives

After qualifying each participating storage route, run three distinct installations with separate stores in an isolated lab and synthetic, redistributable media. Use ordinary member controls, with test provisioning of witnesses explicitly documented. A starts with the sole source. B has an eligible exact match. C is a recipient. Give C a fresh store and empty download directory for every attempt. Exclude its earlier copies, cached pieces, outside fallbacks and test probes from the supply count. Include a large movie, a complete season, an incomplete season, a near match, a blocked source and a title without any eligible alternate.

1. Establish baseline retrieval with A, then show that C cannot complete the chosen fixture with A offline and no B. Restore A. B reviews one offer, declines once and then opts in. Verify no unrelated file, source or permission changed.
2. Take A offline again. C must discover B through the normal route, retrieve the entire release from B alone, verify it and import the expected edition. Check the source of the accepted bytes. Repeat after B restarts. Confirm B's record distinguishes verification from actual delivery. Repeat with the wrong episode, a stale catalog and an offline witness. None should produce false credit.
3. Exercise early stop, global pause, independent lease expiry, a full disk and scheduled expiry during downtime. Resume and run backfill. Verify that stop persists, old shares remain as authorized, and no library file is deleted. A skipped or unknown check earns no penalty.
4. Only for a later priced trial, start B and C with empty wallets. Have C earn credit from verified service and post a request. Have B discover and fill it. Survive duplicate delivery and restart, settle exactly once, then have B spend the payout from B's own installation. Test refunded, disputed and insufficient-evidence outcomes. Require finite deadlines and consistent balances on both sides. A witness outage must not pay on faith or trap funds indefinitely.
5. Exercise a genuine downloader report, a mistaken report, voluntary correction and appeal with too few reviewers. Show a recovery option to a restricted member. Never require someone to issue an invitation, pay BP or win a scarce rescue to get help.

These tests complement the [existing release gates](monarr-swarm-handoff.md#L126). The historical ring and interface checks were engineering tests. The [first-use review](../MONARR_FIRST_USE_REVIEW.md#what-still-needs-a-first-time-user) explicitly leaves a human study open.

### Measure the limiting factor

**Primary outcome.** Among all preselected at-risk, authorized editions, what fraction can a separate client fully retrieve and verify within a fixed service window with the original source unavailable during the last 24 hours of the first week after assignment? Finish the check before hour 168. Repeat 24 hours after each accepted term ends and on day 30 from assignment. Record the actual permission window, early exits and renewals so temporary coverage and sustained coverage are visible separately. Define the window before the pilot from file size and the declared service class. Keep unreachable, unmatched and declined cases in the denominator. Report infrastructure failures and unknowns separately, with a conservative all-assigned result. In real member trials use naturally observed outages or authorized probes. Never interrupt someone's library for the experiment.

| Count or diagnostic | Decision it informs |
|---|---|
| At-risk editions → permitted exact match on a different node → offer seen → accepted → independently reachable → still reachable after expiry | If few eligible matches exist, prioritize handoffs from current holders or explicit fills. Incentive changes cannot supply missing files. |
| Correct, verified outcomes per 100 GiB-days committed, plus actual user wait and failed retrievals by demand band | Does the intervention create useful supply or just rearrange duplicates? Report storage, additional allocation and upload separately. |
| Time from invitation to first result, operator minutes, understanding of cost, voluntary second choice after a new opportunity | Is the experience worth repeating? Separate silent continued service from a new deliberate choice. Include people who never activated. |
| Contributions by always-on, intermittent and small-library members, share supplied by the top 10%, and loss of coverage with the largest provider absent | Does the network work outside a handful of large operators? Aggregate only where privacy allows. |
| Wrong editions, opt-outs undone, unexpected traffic, false penalties, unresolved holds, complaints and reviewer minutes | Any unauthorized share, opt-out reversal, data loss or false sanction stops the trial. Investigate before expansion. |
| If priced, time to first affordable request, earned and spent BP by cohort, net issuance, oldest escrow, idle balances and payout concentration | Does BP move useful work or concentrate purchasing power? Measure outstanding obligations and clawback debt separately. |

**Sequence.** Start with 6–10 observed operators across different library sizes and uptime patterns. Include someone with nothing eligible. Ask them to predict what will be shared, the maximum cost, what pause does, when it stops and what evidence counts. Watch them decline and exit as well as accept. Use the resulting failures to fix comprehension before drawing behavioral conclusions.

Then compare equivalent eligible pools with the same storage and upload budgets. A gets the existing matching workflow. B adds a specific need, bounded commitment and private outcome. If B helps, isolate the effect of an optional collective goal. Only then compare the winning version with the same experience plus spendable credit. A hidden accounting replay can detect distribution problems but cannot test motivation.

Assign independent groups or non-overlapping catalog pools with separate capacity budgets. A member's new copy changes other members' choices, so individual clicks are not independent samples. Balance initial reachability, age, size, demand, hardware and group size. Record withdrawals and capacity displaced elsewhere. With only one small network, report paired cases and uncertainty without claiming causality. Size a later trial from observed baseline rates and between-group variation.

**Proposed decision rule.** As an initial product bet, require at least ten extra retrievable editions per 100 at-risk editions by day seven at equal resources, a remaining benefit on day 30, no material degradation in actual delivery or operator burden, and zero consent failures. Set the minimum useful effect and burden tolerance with pilot operators before randomization. Treat small or imprecise results as inconclusive. Apply the same incremental test to BP against the best simpler version. If both perform alike, keep the simpler version. If most losses arise before a match exists, shift effort to sourcing and handoff.

### What the current tests establish

- The [180-day exercise](../../crates/monarr-swarm-econ/src/sim.rs#L1516) gives each 1–15 GiB download 170 verified hours immediately, above the applicable 72 or 120, and draws home ratios between 0.10 and 0.35 against a 0.8 comparison. It counts any default as a lockout. These choices illustrate policy differences but predetermine the headline comparison.
- The [two-year exercise](../../crates/monarr-swarm-econ/src/sim.rs#L1353) initializes everyone with 400,000 BP. Its median series is drawn from 900–1,300 BP/day, independently of actual production and spending. It checks issuance limits under scripted conditions. It cannot establish a stable economy.
- Keep the [ledger conservation test](../../crates/monarr-swarm-econ/src/sim.rs#L531). Add a replay with empty accounts, heterogeneous capacity, bursty arrivals, outages, limited witness availability, alternative packaging, churn and members who optimize rewards. Model who can actually serve whom and who would have stayed anyway. Pair each policy on the same arrival and failure traces. Validate against pilot ranges before extrapolating.

### Reproduce the calculations

**Review results.** All seven economy tests, twelve request and flag tests, and nine control and proof tests passed locally. The example ran offline and passed Clippy with warnings denied. These checks cover the model and selected services. The live transfer scenario was reviewed in source. The three-installation pilot, human sessions and behavioral comparisons above remain proposals.

From the repository root, with the pinned Rust toolchain and dependencies cached, run the following.

```sh
cargo test --locked --offline -p monarr-swarm-econ
cargo run --locked --offline -p monarr-swarm-econ --example incentive_review
cargo clippy --locked --offline -p monarr-swarm-econ --example incentive_review -- -D warnings
cargo test --locked --offline -p monarr-swarm --lib -- requests::tests flagging::tests --test-threads=2
cargo test --locked --offline -p monarr-swarm --lib -- control::tests pos::tests --test-threads=2
```

The [example](../../crates/monarr-swarm-econ/examples/incentive_review.rs) prints first-affordability days, hourly payouts, packaging effects, shared-prefix allocation, retrieval sensitivity, pass probabilities, panel feasibility and illustrative invitation cohorts. `None` means the threshold was not reached within 365 days. No product settings or production logic are changed by the example.
