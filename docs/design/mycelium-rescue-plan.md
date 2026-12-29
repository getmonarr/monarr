# Mycelium rescue plan

**Product and engineering proposal** · Based on the working tree at `5500fb5` · Companion to [What should Monarr reward?](mycelium-incentives.md)

**Make getting a wanted torrent to five reliable seeders the shared game.** Show the gap wherever an authorized member sees that torrent. Offer the cheapest useful action in place. Give every eligible grab below five freeleech. Pay a large, temporary bonus for keeping a verified copy available, including the member who brings the count to five. Confirm recovery after 24 hours at five. Tell the group when it worked.

The best first session ends with “I can help with something I already have.” The best second session starts with “Someone finished that season while the original source was away.” Both should still make sense with the points column hidden.

[Member experience](#1-the-member-experience) · [Health rules](#2-one-definition-of-health) · [Freeleech and rewards](#3-freeleech-and-the-seeding-bonus) · [Online play](#4-what-keeps-the-game-interesting) · [Engineering](#5-how-to-build-it) · [Rollout](#6-delivery-and-release-gates) · [Acceptance tests](#7-tests-that-decide-whether-to-ship)

**What changes from the review.** Expand the original single-source experiment to all active, eligible torrents with zero through four verified seeders. Give members who lack a local match a direct way to help. Design the freeleech guarantee and bonus now, test the amounts in a separate ledger, then enable real credit only after independent verification and settlement work. Keep the existing [production hold](../OPERATIONS.md#mycelium-verification-in-an-isolated-installation). The numbers below, apart from the requested threshold of five, are pilot choices.

## 1. The member experience

### One screen, three useful choices

Put **Needs seeders** at the top of **Requests & rewards** in [Mycelium](../../crates/monarr-ui/src/state.rs#L249). Show the same indicator on authorized Mycelium search results, release detail, linked requests, active transfers and the operator's storage view. The inbox suggests up to three things the member can actually do. **See all** opens the complete, paginated list, including needs outside their current budget. Show the real number, even if it is zero.

Example with fictional, redistribution-approved material and funded offers. BP means bonus points.

| Release | Why it matters | What it costs | One action |
|---|---|---|---|
| **Coastlines · S01 · 1080p** | **4/5 · Needs 1 seeder** · Freeleech · +4.467 BP per verified hour | 10 GiB download · 21 GiB peak allocation · 10 GiB retained | **Grab & seed** |
| **Field Notes · E06** | **1/5 · Only source** · Requested · Freeleech · +1 BP/h | Exact local match · 0 payload download · 1 GiB pinned | **Seed existing files** |
| **Winter Survey · 4K** | **0/5 · Reseed needed** · Freeleech · No complete source reachable | No local match · No automatic transfer | **Request reseed** |

Example shared limits for the first row read **Private seed folder · 12 GiB download cap · 20 GiB upload cap · 2 MiB/s up · Leave 50 GiB free · Seed for 7 days after verification · Stop anytime**. The 21 GiB example assumes two 10 GiB stages plus 1 GiB of working allowance. Calculate the actual peak per volume. Show the upload limit, stop time, protected free disk floor and maximum additional permitted transfer on the same row or its always-visible shared policy line. Use words, counts and a five-segment meter with separate labels for pending copies. Retain the last check time and a plain-language explanation of the reward. A screen reader should hear “Four verified seeders of five. One more needed.” Never rely on color, hover or a mystery multiplier.

**Ordering matters.** Offer a ready local match, an urgent retrieval failure or last source, and a collection close to recovery when available. Rank within those choices by stalled authorized requests, imminent departures, fewest independent copies, time waiting, then incremental disk and network cost. Rotate equivalent candidates across members. Keep a group-selected preservation list for low-traffic work. A fourth-to-fifth copy is satisfying. A first-to-second copy usually matters more. A brand new release gets the same label and freeleech immediately, with lower recommendation priority if nobody is waiting.

### What happens when I click

1. **Set limits once.** Under **Sharing rules**, opt in to this private seed folder, allowed sources, maximum retained and temporary bytes, reserve free space, total download and upload budgets, speed, hours, concurrency and default end time. Use a seven-day term in the pilot. Provide a link-only option. Leave existing settings untouched. This action never enables backfill, automatic publishing, renewals or unattended rescues. Without a usable policy show **Review limits**. Preview the actual first release there.
2. **Click once on a ready offer.** The server has already prepared a short-lived preview. The visible action accepts exactly the named release, mode, cost ceilings, free terms and bonus. No extra dialog on this path. Immediately show **Checking availability** and then **Reserved · downloading** or **Checking your files**. If the terms changed, start nothing and show the new choice inline.
3. **Leave the page.** The daemon finishes in the background. Show separate progress for bytes, file verification and the first independent service check. A transfer at 100% can still read **Waiting for verification**. Count the new seed only after that check. The rescue adds nothing to household libraries, monitoring lists or automatic sharing permissions.
4. **See the result.** Show **5/5 · Checking stability** and the next check. Later show **5/5 · Healthy for 24 hours · Bonus ended**. The personal receipt separates service time, settled BP, successful deliveries and the scheduled stop. Say “Your copy passed 24 checks” when that is all we know. Claim a completed delivery only with matching receiver evidence.
5. **Leave safely.** Offer **Stop rescue** at all times and **Keep for another week** near expiry with fresh terms. A handoff request can go out before departure with consent. The agreed end still applies when nobody steps in. End only this grant to share. Preserve existing seed jobs, library files, other trackers and earned credit. Separately show any files left in the rescue folder and how much space a reviewed cleanup could really free.

**A second route for ordinary Monarr.** When the household wants a title, keep the normal **Grab** and library import flow. Show the same freeleech terms to the authorized operator. A member can later elect to maintain that copy without downloading twice. When local cleanup would remove a wanted source, show what would remain, offer a time-limited handoff and still allow the scheduled exit. With sharing disabled the operator sees ordinary playback, missing episodes and storage guidance only.

**Audience.** Everyone with access to the release in that private Mycelium network can see its need, even if they already seed it or have no budget. Only authorized operators can act under [existing admin controls](../../crates/monarr-web/src/swarm_routes.rs#L1). Never expose titles, individual holdings, precise departure schedules or requests to unrelated household sessions, public views, other networks or external trackers. Keep private library matching local. Show aggregate progress without naming another participant. Existing rights, membership, source and quarantine restrictions win over every promotion.

## 2. One definition of health

Use **five distinct verified serving members for the exact torrent** as the public goal. Track redundancy across networks separately. A season pack, a single episode and another encoding have different swarms, even when they share bytes. One member running three sessions supplies one seeder. Five verified members sharing one network count as five members, with a separate **Concentrated on one network** warning. Prioritize a different network for handoffs. Neither a shared prefix nor an IP change establishes identity.

### What qualifies

- Bind the release to the private network, exact manifest and raw info digest. Require active permission to serve, completed local verification of all required files, current serving status and an independent authenticated check of data for that release. A valid seed-only membership can serve within its permissions. A peer count, bitfield, progress bar, partial receipt or publisher assertion alone earns nothing.
- Pilot a renewable 60-minute service record with staggered checks, a network snapshot every five minutes and a 15-minute snapshot expiry. Record the observation window, scope, revision and expiry. A stop, revocation or confirmed loss removes a holder promptly. A missed probe gets a retry within the existing record. No renewal means the record expires. Distinguish **recently verified** from **reachable now** when choosing a download source.
- Show **Unknown** if the observation service is stale, partitioned, missing required coverage or cannot verify this release type. Distinguish a known holder failure from a failed observer. Never infer zero from an empty local table. A sampled check supports recent service, with full retrieval audited separately. Before paying, validate large multi-file content end to end and reject unsupported evidence.
- Let `H` be the distinct qualifying members and `P` the distinct unexpired bonus reservations whose members are outside `H`. A potential new seeder sees `H` other seeders. A counted holder sees `H − 1` others. Use **total H** for the public goal and for closing offers. At five a current holder sees “You + 4 others · Leaving would take this to 4.” They cannot grab a second copy, join their own rescue twice or make the goal silently become six.

| Trusted state | What everyone sees | New freeleech | Action and incentive |
|---|---|---|---|
| Unknown or stale | Checking availability · last check | No new promise | Retry. Preserve accepted terms. Pause new paid offers and resolve missing evidence separately. |
| 0 | 0/5 · Reseed needed | Yes | Check my files, restore an exact match or co-sign a reseed request. An accepted restore can earn from its first verified hour. |
| 1 | 1/5 · Only source · Needs 4 | Yes | Prefer a local match. Start one remote transfer at a time from the fragile source until a second works. |
| 2–3 | Needs 3 or 2 more | Yes | Offer local or remote help, subject to pending reservations. |
| 4 | 4/5 · Needs 1 more | Yes | One new paid place if unreserved. Show pending help separately. |
| 5 or more following a shortage | 5/5 · Checking stability | No new scarcity grant | Close new paid places immediately. Honor protected terms. Confirm five or more for 24 hours. |
| 5 or more, stable | Healthy · actual count | Normal terms | End the event bonus. Keep normal seeding, handoff and any separate promotion available. |
| Quarantined, withdrawn or forbidden | Unavailable where disclosure is permitted | No | Block acquisition and unsafe service, release reservations and respect the reporting process. |

**Zero is a routing decision.** Peer observations can include enough complementary pieces to complete despite zero full seeders, as [Kaune and colleagues observed](https://arxiv.org/abs/0912.0625). In the first release, offer a remote grab only with a reachable complete source. Later, allow a clearly labelled reconstruction attempt if the client can verify complete collective piece coverage and enforce an abort budget. A reseed request uses an existing release identifier, combines duplicates and never silently starts a later download.

**Recovery and relapse.** On a confirmed drop below five, show need and freeleech immediately. At five, stop new scarcity grants. An uninterrupted 24 hours of fresh coverage closes the event. A verified drop during that period restarts the stability clock in the same event. Unknown time breaks the run of evidence without opening a new event. Preserve member history, prior paid intervals and budgets across every transition. Suppress repeat alerts for the same event. A planned loss at five may solicit a standby match. No new scarcity credit before a real gap.

**Small groups.** In a three-member network with all three helping, show “3/5 · All current members covered.” Freeleech remains in effect. There is no fourth paid place available to those members. Show the real milestone of a successful retrieval with one member offline. Never award permanent scarcity income just because the group is small.

### Why use a history

Suppose five independent machines are each online 90% of the time. A snapshot of open connections would show fewer than five about **41%** of the time (`1 − 0.9⁵`). In the same simple model a second copy lowers the probability of total outage from 10% to 1%. A fifth lowers it from 0.01% to 0.001%. This explains why a long list of four-copy finishes can obscure a serious single-source problem. It also explains why the 24-hour stability rule needs a pilot. Simulate intermittent nodes, correlated outages and nominal six- or seven-holder coverage. If five rarely holds, report time above target and reliability separately. Avoid manufacturing a constant emergency.

## 3. Freeleech and the seeding bonus

### The promise made before any bytes move

For every permitted Mycelium grab accepted with a fresh `H < 5`, lock the scarcity grant to that member, release and transfer generation. Apply a **zero download volume factor**, no BP debit, no new ordinary hit-and-run obligation or ordinary obligation slot for this transfer, and normal credit for independently verified upload where applicable. Keep actual byte counters, consent, disk limits, abuse limits, prior obligations and access checks intact. The optional reward has its own service term. Leaving early ends future credit with no rescue penalty. Freeleech never means free bandwidth or guaranteed availability.

The [indexer](../../crates/monarr-indexers/src/swarm.rs#L158) already describes volume factors. I found no general BP download toll in this checkout, and [obligation activation](../../crates/monarr-swarm/src/pos.rs#L646) needs real integration. Do not invent a charge to make the exemption look valuable. Say **Freeleech · No new seeding debt** only once enforceable. During verification show precisely what is simulated. A separate existing freeleech grant can outlive the shortage. Ending this event removes only this reason.

Apply the same entitlement at acceptance in interactive search, authorized automation and the rescue board. Preserve it through completion, interruption, recovery of the same job and threshold changes. A new job after abandonment gets a new decision. Never retroactively bill a transfer. If a promised grant disappeared before acceptance, stop for a fresh choice. When evidence is unavailable, an ordinary grab under independently understood terms is a separate choice. No policy change to qBittorrent, Transmission or an outside tracker.

### Reserve the work, keep freeleech open

`open_paid_places = max(0, 5 − H − P)` before eligibility, available funds and source capacity. Reserve globally on acceptance, never on a view. A current holder can enrol for maintenance without consuming an additional missing place. Preserve each member's existing slot through short interruptions, counting it once in `H` or `P`. Keep a single active enrollment per member and release. A volunteer without an accepted paid place never silently takes one from a slower applicant.

- Two members click at 4/5. One reservation wins. The second sees **4/5 · One on the way · Freeleech available without a bonus**. Offer **Choose another**, **Notify me** or an explicit **Grab free without bonus** for a wanted copy. No surprise fallback and no payload for the losing click. When a pending job completes, move it from `P` to `H` atomically.
- Begin within 15 minutes. Renew the reservation on measured progress, with a 30-minute stall grace and an absolute 72-hour acquisition deadline. Admit only transfers forecast to fit the budget and deadline. Expired reservations release their place. Keep partial files and the accepted transfer's free terms. Pause the rescue job and show **Resume with current offer** or an explicit unbonused continuation. A watch never starts a job.
- An unrelated holder may return, or an ordinary free grab may finish first. Honor the already accepted paid place, even if it temporarily creates a sixth copy. Show the change and let the volunteer cancel. No bounty for racing the final packet. A returning member cannot earn twice for the same work.

### A large bonus with a known end

Pilot **an additional four times the size-only hourly base** for each verified service hour during a shortage and its stability check. Use the existing [size curve and minimum sizes](../../crates/monarr-swarm-econ/src/mint.rs#L545) on distinct eligible bytes in an edition. Express the offer as **+BP/hour**. “4× all your points” or “double upload” would be inaccurate.

| Accounting choice | Pilot rule |
|---|---|
| Rate | For a full eligible edition of `G` GiB use `B = 0.25 × clamp(G^0.65, 0.15, 12)` BP/h. Extra rate is `round(1000 × 4 × B)` milli-BP/h. Round once per edition. Use integer totals. |
| What earns | Existing holders who opt in, successful restores, exact matches and new grabbers earn the same rate for equivalent covered work. Start at the first qualifying independent check after enrollment. No retroactive credit for joining, clicks, queued bytes or self-reported time. |
| Duration | Stop accruing at stable recovery, subject to a protected first 24 clock hours from qualification for each accepted helper. Pay only verified service within that window. End at stop, lost authorization or the seven-day service limit if earlier. Show a hard latest end before acceptance and the exact end on qualification. No automatic extension. |
| Continuing need | If still under five, keep the offer visible and renew funding in bounded seven-day allocations. Each member chooses whether to extend. No restart of the protected minimum on a rejoin, extension or brief relapse. Carry the original window and enforce rolling caps. |
| Evidence | Settle only intervals bracketed by successful checks no more than 60 minutes apart under continuous permission and service. Check again at closure. Prorate verified seconds, carry fractional milli-BP and deduplicate overlapping records. Mark uncertain intervals pending, retry independently, resolve within 48 hours with reason and review. No debt for a missing check. |
| Interaction | Test the supplement in isolation first. If ordinary earnings are enabled, keep base earnings separate, freeze the accepted ordinary hourly quote for the covered term and exclude the legacy rescue multiplier for those hours. Never multiply this premium by scarcity, age, origin, rank, referral, upload or request factors. Keep [strike redemption](../../crates/monarr-swarm-econ/src/mint.rs#L676) independent. |
| Fairness | Group duplicate payloads and comparable pack/single representations into one versioned edition budget. Pay each member once per distinct covered byte and interval. Allocate an episode its byte share of the edition rate, distributing rounding remainders deterministically. Keep distinct languages, cuts and accessibility tracks meaningful. Hold ambiguous mappings for review before pricing. |

**Worked case.** A 10 GiB season offers **+4.467 BP/h**. At 4/5 an incumbent and a new volunteer enroll. The volunteer takes two hours to download, qualifies, then all five remain verified for 24 hours. The newcomer earns **107.208 BP** for 24 verified hours, the continuously checked incumbent **116.142 BP** for 26. The free grab stays free. Both see the premium end. If another member leaves after hour 23, the need reopens and the same rate continues within budget. Nobody loses the first 23 hours. Ten equal episodes together have the same maximum supplement as the complete pack.

**Can it pay to keep a torrent sick?** Yes. A holder could earn 750.456 BP over a week at four versus 107.208 BP for a day if a fifth arrives immediately. The protected day prevents a last-place race but cannot remove this incentive. Give incumbents no veto over discovery, place selection or recovery. A controlled observer should test serving to ordinary recipients as well as scheduled checks. Require evidence of availability to other members, never just presence. A failed transfer alone is insufficient to accuse anyone.

When health returns, offer the next comparable need within budget or a quiet exit. Never move files automatically. Track refusals to serve eligible peers while checks pass, departures clustered at five, recovery delays and artificial relapses. Compare to the unpaid cohort. If the premium makes recovery slower or a fifth copy less durable, stop that version. Test a fixed service term awarded at admission that stays payable after recovery for the remaining verified hours. That alternative removes the advantage of delaying recovery but spends more after health improves, so test it separately.

**Bound issuance before advertising it.** Reserve the maximum liability of each accepted offer against a funded group allocation and one rolling edition ceiling of five full seven-day contributions per seven days. The example ceiling is **3,752.28 BP**. Account for reservations across day and week boundaries, late qualification and protected tails. Release unused amounts at recovery or expiry, retaining only protected commitments. Set the network allocation before each pilot, using projected demand and the number of comparable editions. Retain the [daily member and network-prefix limits](../../crates/monarr-swarm-econ/src/mint.rs#L24) as safety ceilings. Allocate competing uncommitted claims proportionally in batches, with rotating rounding ties. Never haircut an accepted quote because of a later claim. If a rate cannot be reserved, show **Freeleech · Bonus fully allocated** or a smaller explicit quote before consent.

**Prevent the wrong game.** Never create a new paid place by pausing and resuming one's own seed. Preserve the member's recent holder history across accounts where the network has verified common control. Rate-limit new publication, exclude unverified uploads, and require an independent request, observed handoff to a distinct beneficiary or curated preservation decision before paying the originator for a self-created shortage. Apply the same scrutiny to repeat transfers between the same participants. Do not pay a fresh scarcity premium merely for repackaging. Flag suspicious patterns privately for review. Shared infrastructure alone carries no sanction.

**Give BP one useful job.** Keep one basic outstanding request or co-sign free. In the funded trial test a 100 BP, 24-hour visibility boost on an eligible request, separate from the [current 1,000 BP pledge](../../crates/monarr-swarm-econ/src/requests.rs#L13). Burn the boost only on delivery of the promised placement, refund failed placement, cap sponsored space and never displace an emergency. At the example rate one full day can buy one boost. No guaranteed fill or access advantage. Compare actual use to issuance. A single fully paid edition-week could finance 37 boosts, a warning that supply can outrun demand. Do not tie the trial to moderation, invites, rank, billing or a second currency.

## 4. What keeps the game interesting

### The choices repeat at different speeds

Use [Keegabit's four keys](https://whatisfun.keegabit.dev/#keys) to check the experience. **Easy Fun** is discovering a useful match without spending bandwidth. **Hard Fun** is keeping more wanted releases alive on the same disk. **People Fun** is handing off a copy to someone who can cover the next week. **Serious Fun** is knowing a collection remained available after its original source left. Those are design hypotheses. Watch what members actually choose.

The strongest combination is gratitude and mastery. Imagine a member has 10 GiB spare and can finish a 4/5 season or protect a single-source documentary. They discover an exact match for the season, pin it without allocating another 10 GiB, and use the spare space for the documentary if peak staging also fits. Another member confirms a retrieval. Next week the first member can leave, renew, or teach Monarr to suggest that pattern again. **The reward is learning how to do more with the same resources.** Pinned bytes still count against retention policy.

Translate [Keegabit's loop chart](https://whatisfun.keegabit.dev/loops/) into asynchronous work. The group can move forward while a member is away.

| Loop | Decision and feedback | What carries forward |
|---|---|---|
| Micro and core | Notice a need, compare cost, click. Get an immediate operation receipt, then an independent check. | A real job, a recoverable failure or a clean decline. |
| Round and run | Keep or restore one copy. Reach five, hold for a day, observe any relapse. | Verified intervals, a member receipt and the group's current coverage. |
| Session and return | Choose one of a few useful actions. Leave. Come back for a meaningful result, a handoff or a new choice. | An optional weekly digest. No message when there is no useful change. |
| Social | A finder identifies a permitted edition, a rescuer supplies it, a keeper stays on, a recipient confirms it, a curator fixes a mismatch. | A fulfilled need distinct from “five seeds.” A mentor can help with setup without earning downstream points. |
| Progression, mastery and meta | Compare the member's own durable recoveries at similar capacity. Save a collection, language or local-only rule. | Better decisions and less work next time. No public ranking by storage or uptime. |
| Economy and feedback | Earn for scarce service, spend to draw attention to a request. Extra help closes paid places. | [Balancing feedback](https://whatisfun.keegabit.dev/loops/?loop=feedback) ends the subsidy. A useful saved rule reinforces skill without buying influence. |

**Optional group objective.** Start with an authorized, explicitly nominated collection. “Four of six requested seasons have a backup. One is missing an episode. One needs a second source.” Make the first milestone a second complete source for each, then five where attainable. Show which exact gap the next action changes. If a pack goes offline, keep the historical achievement and reopen only the live need. Give a requester a private way to thank contributors after a verified delivery. No public viewing histories, public failure counts, forced chat or guild requirements.

This borrows the shared consequence of [Helldivers 2's collective objectives](https://blog.playstation.com/2024/02/06/helldivers-2-story-recap-plus-free-post-launch-story-updates-confirmed/) and the participation credit of [Guild Wars 2 dynamic events](https://wiki.guildwars2.com/wiki/Group_event). [MovieLens experiments](https://files.grouplens.org/papers/beenen04-UsingSocialPsychToMotivateContribution.pdf) support testing a specific, attainable contribution against a generic appeal. [ArchiveTeam Warrior](https://wiki.archiveteam.org/index.php/ArchiveTeam_Warrior) offers a precedent for voluntary delegation. None establishes that five is optimal or a bonus will improve Mycelium retention.

### How the 20 reference cards change the design

The supplied @gognaa cards are design prompts. The choices below adapt their ideas to real storage, time and other people's access.

| Card | Decision for Monarr and Mycelium |
|---|---|
| 1 · Risk and Reward | Show an easy local match alongside a costly remote rescue. Put peak cost, possible reward and exit on both. |
| 2 · Press Your Luck | Offer a voluntary extension when space is tight. Never wager settled credit or access. |
| 3 · The Combo Meter | Recognize a completed chain of finding, restoring and handing off one edition. No daily timer, repeated-click payout or stacked multiplier. |
| 4 · Perfect Timing | Recognize a replacement verified before a planned departure. Give time zones and slow connections room to participate. |
| 5 · Pick One of Three | Give up to three relevant offers, allow skipping all, keep the full queue available. |
| 6 · Synergy | One exact match can complete a request, protect a collection and avoid a download. Give one service payment and show all real outcomes. |
| 7 · Hard Counters | A missing source needs a finder. A flaky one needs a keeper. A wrong cut needs a curator. More storage cannot fix a mismatch. |
| 8 · One Resource, Two Uses | Show what the same space could do for the household and the group. Respect the household reserve first. |
| 9 · Telegraphed Danger | Explain a last source, a release about to lose coverage, a full volume or an expiring grant before commitment. |
| 10 · The Power Spike | Pay the temporary, clearly priced scarcity premium. Show exactly what ends it. |
| 11 · The Comeback | Let a newcomer with zero points fulfill a small need or co-sign a request. Preserve earned history through downtime. |
| 12 · The Closing Space | Remaining paid places shrink as people commit. Show actual pending work without countdown pressure or fabricated competition. |
| 13 · So Close | Show four verified and one pending separately. After interruption restore the last verified checkpoint. |
| 14 · Instant Retry | Resume the same job from the same row. No second grant, charge or duplicate directory. |
| 15 · The Surprise Reward | Deliver an unexpected, true outcome such as the first successful retrieval after an outage. Keep BP predictable. |
| 16 · Race Your Ghost | Compare personal coverage at the same budget with the member's own previous month. Avoid a global disk-size contest. |
| 17 · The Hidden Shortcut | Surface exact matches as a useful discovery. Always disclose that linking can keep bytes allocated. |
| 18 · Tension and Release | Escalate real failures, acknowledge recovery once, quiet the inbox and allow a genuinely empty week. |
| 19 · Tools That Open the World | Offer reusable saved choices, later bounded delegation. Keep basic help, reporting and safety controls available to everyone eligible. |
| 20 · Systems That Collide | Drive search, requests, storage, transfer, settlement and the collection from the same release state. A departure changes each view consistently. |

**Cut line.** The first usable version needs the visible gap, a dependable action, a real check, a private outcome and a safe exit. Add the collection milestone, handoff and funded bonus as independently testable changes. Leave personal comparisons, mentoring recognition, boost purchases and delegated selection behind later gates. Drop any that merely increase dashboard visits.

## 5. How to build it

### One policy in the private runtime

Implement one versioned decision function in `monarr-swarm` with pure pricing helpers in `monarr-swarm-econ`. Inputs are the release and its eligibility, fresh health revision, active grants, member permissions, local match, budget, current policy and time. Outputs are the visible status, freeleech reasons, allowed modes, current quote, deadline and reason when blocked. Call it for list, preview, confirm, transfer admission, maintenance and settlement. Publish one set of test fixtures for every client.

| Current seam | Required change |
|---|---|
| [Catalog defaults](../../crates/monarr-swarm/src/db.rs#L353), [common projection](../../crates/monarr-swarm/src/catalog.rs#L264), [delta projection](../../crates/monarr-swarm/src/catalog.rs#L1077), [publisher defaults](../../crates/monarr-swarm/src/ingest.rs#L1735) | Add an expiring health and promotion overlay keyed to the exact release. Migrate old rows to unknown health. Never rewrite a signed manifest for a count change or let a publisher authorize payment. |
| [Rescue filter](../../crates/monarr-swarm/src/catalog.rs#L1279) currently uses at most two subnets. [Bounties](../../crates/monarr-swarm/src/control.rs#L231) sorts by multiplier and limits results to 50. | Add a paginated `needs_seeders` query ordered before pagination, including full-text search. Keep a compatibility alias with documented change or version the old filter. Keep strict redemption under its own name. |
| [Runtime bridge](../../bin/monarr/src/runtime/swarm_bridge.rs#L186), [indexer factors](../../crates/monarr-indexers/src/swarm.rs#L158) and [quality flags](../../crates/monarr-scoring/src/quality.rs#L1302) | Project the same current freeleech reason and count. Keep bonus pricing in its own field. Never promote BP to an upload factor. Keep normal quality, minimum seed, cooldown and automation decisions. A separate rescue may target a low count without changing those defaults. |
| [Current rewards action](../../crates/monarr-ui/src/bin/monarr-swarm/bounties.rs#L113) and [Mycelium tabs](../../crates/monarr-ui/src/bin/monarr-swarm/main.rs#L142) | Keep submitting a published request fill separate. Put the inbox in Requests & rewards, policy in Sharing rules, jobs, receipts and recovery in Status & repairs. Add a private detail panel shared by search and storage. |
| [Peer messages](../../crates/monarr-swarm/src/capmail_bridge.rs#L230), [receipt path](../../crates/monarr-swarm/src/peer_transport.rs#L1957) and [proof limits](../../crates/monarr-swarm/src/peer_transport.rs#L2196) | Add expiring holder announcements, checks by other installations, receiver-side completion records and revocation. Test representative multi-file and large releases. Never treat a completed session, a local read or one small sample as proof of sustained availability. |
| [Maintenance](../../crates/monarr-swarm/src/lib.rs#L442), [hold submission](../../crates/monarr-swarm/src/requests.rs#L1151) and [standing](../../crates/monarr-swarm/src/control.rs#L126) | Add restart-safe workers for reservation expiry, health transitions, verification, term end, journal reconciliation and bounded settlement. Make pending, earned, released, expired and disputed amounts readable even after an item leaves the queue. |

### Shared decisions, local ownership

A separate SQLite database on every installation cannot award the last place exactly once. For the isolated pilot designate one network-scoped coordinator under the existing witness governance, with a durable serialized journal for observations, reservations and funds. This is a new availability dependency and a privacy tradeoff. Use an opaque release identifier and network-scoped member references. The coordinator can correlate contributions. Limit its audience, audit access, minimize retention and never send local paths, private library inventories or watch history. Keep local job data in `swarm.db`. Keep private hashes out of normal Monarr attempt history and telemetry.

Require independent observers for confirmation and a single recognized writer epoch. No competing writer on timeout. A replacement must recover committed reservations, ledger and authority before admitting offers. During a partition, expose stale status, honor already accepted local limits and free terms, stop new reward commitments, queue evidence for bounded reconciliation and keep local stop available. Existing membership restrictions still apply. If the network cannot support this authority model, ship the verified read-only view and unpriced local actions first. Do not promise globally scarce payouts from isolated counters.

| Proposed durable record | Essential fields and invariants |
|---|---|
| Health observation and snapshot | Network, release, revision, observer scope, verified members, reachability, distinct networks, observed and valid-until times, pending count, event ID, stable-since, state. Retain the protected evidence separately from the aggregate sent to members. |
| Offer and acceptance | Actor, operation ID, release and edition version, mode, policy revision, snapshot revision, free reasons, quoted rate, funding reservation, start-by and stop-by, transfer generation, term status. One grant per operation. |
| Local job and sharing permission | Ownership reason, existing-job references, reservation ID, disk and byte ceilings, progress, stop tombstone, next check, last error, retry decision. Attach another reason to an existing job without replacing its owner. |
| Interval and ledger entry | Edition, covered units, member, time range, evidence IDs, amount, status and reversal reference. Enforce unique covered time across jobs and aliases. Journal issuance, escrow transfer, burn and refund separately. |
| Recovery receipt | Event, previous and current health, accepted terms, verified time, delivery evidence where permitted, earned and pending amounts, end reason, support path. Deduplicate notifications by recipient, event and milestone. |

### One gesture, two phases

The following endpoints are proposals under `/api/v1/swarm`. Reuse the [admin-only preview and confirmation protocol](../../crates/monarr-web/src/swarm_routes.rs#L284) and its [server-bound plan pattern](../../crates/monarr-web/src/swarm_routes.rs#L329).

1. `GET /rescues?state=needs_seeders&cursor=…` lists every eligible need, with count, freshness, benefit, member-specific actions and reasons. `GET /rescues/{id}` returns a release and the caller's current job. Reads never claim work.
2. `POST /rescues/accept` with `dry_run=true` prepares a short-lived quote for visible actionable rows. Bind the server plan to actor, network, exact release, mode, term, entitlement, rate, policy, budget and operation ID. The preview cannot publish, reserve, download payload or change the library.
3. **Grab & seed** posts the same choice with `dry_run=false`, plan ID and confirmation token. Recheck freshness, grant, source, permission, membership, remaining budgets and jobs. If the offer changed materially, return `409` with a refreshed choice and zero transfer. Otherwise record a durable local intent, acquire the global place and funding atomically there, then commit local capacity and queue the daemon. Return `202` with an operation ID and current state. Compensate a failed local commit by releasing the global grant. Retry reconciliation on restart. Never start the payload until both steps succeed.
4. An uncertain reply resolves by operation lookup. Enforce actor-scoped idempotency across tabs, retries and restarts. A repeated key with different terms conflicts. A second key for the same release returns the owned job or a review of the existing transfer. Poll job status or use existing update channels. Expose previewed resume, extend, stop and reseed-request commands. Stop takes effect locally even if the coordinator cannot acknowledge it.
5. Give CLI and API clients the same policy and receipts. Extend the [CLI](../../bin/monarr/src/swarm_cli.rs#L29) with list, inspect, accept, resume and stop. Keep preview by default and explicit execution. Hand work to the daemon or a persistent queue because the [CLI runtime exits](../../bin/monarr/src/swarm_cli.rs#L460).

### Transfer and exit safeguards

- **Local match.** Select the exact active manifest before matching. Validate all files, size, content, multiplicity, provenance and source permission. The [single-file](../../crates/monarr-swarm/src/ingest.rs#L1943) and [pack](../../crates/monarr-swarm/src/ingest/season.rs#L97) paths need a release-pinned variant. In link-only mode stop before the [copy fallback](../../crates/monarr-swarm/src/ingest.rs#L1304). A failed match never silently turns into a remote grab. A match grants no permission to publish another release.
- **Remote grab.** Use [active metainfo retrieval](../../crates/monarr-swarm/src/control.rs#L756) and [manifest-bound admission](../../crates/monarr-swarm/src/backend.rs#L951). Add a durable `rescue_only` purpose before dispatch. Suppress library import, broadcast to external clients and post-import publishing for this purpose. Verify [assembled files](../../crates/monarr-swarm/src/peer_transport/assembly.rs#L88) before advertising a seed. Test that a new node can discover a helper after the publisher exits.
- **Capacity.** Enforce limits in the private worker, including upload, retries, proof traffic, concurrent admissions and [temporary assembly](../../crates/monarr-swarm/src/peer_transport/assembly.rs#L122). The [manual add path](../../bin/monarr/src/runtime/control_transfers.rs#L1202) rejects several limits. A visible preference without enforcement cannot qualify for one-click. Pause on reserve breach. Never evict another job or library file.
- **Permission.** Enforce [immutable source exclusions](../../crates/monarr-swarm/src/ingest.rs#L4), rights and capability checks at preview, execution, restart and service. Separate “pause new rescues” from [Cryo-Freeze](../../crates/monarr-swarm/src/peer_transport.rs#L1038), which stops service and checks. Show the difference in advance. Access expiry and network outages cannot create automatic strikes.
- **Stop.** Record the opt-out before detaching the rescue. Reconcile deadlines and withdrawals before starting service on reboot. Persist the exclusion through [backfill](../../bin/monarr/src/runtime/swarm_bridge/backfill.rs#L150), re-import and later matches until the user deliberately changes it. Explain continuing service from other active permissions. [Staging removal](../../crates/monarr-swarm/src/backend.rs#L1066) is distinct from deleting files. Provide a separate reviewed cleanup showing ownership, links and estimated reclaimable space.

## 6. Delivery and release gates

Build in independently reversible slices. The first demonstration should be a complete handoff on separate installations. A polished list with invented seed counts would give the wrong answer.

| Order and owner | Deliverable | Exit condition |
|---|---|---|
| 0 · Product, QA and economics | Check baseline distribution of known 0, 1, 2–4 and 5+ per active torrent, unknown fraction, eligible local overlap, demand, existing restrictions and actual reachability. Establish weekly funding and cost limits for simulation. | List which claims are measurable. Report the fraction of the catalog that would be freeleech by count, bytes and actual grabs. If almost all qualify, say so and keep urgency in ranking. |
| 1 · Private transport and catalog | Build the observation feed, cross-node discovery, versioned eligibility policy and private read-only indicators. Keep unverified types unknown. | Separate installations agree on the same revision. A full-size film and multi-file season can be served by a second holder with the original offline. Inject bad data and partitions. |
| 2 · Runtime, web and UI | Add one-release match and remote seed-only paths, real cost enforcement, preview, durable reservation, receipt, safe stop, recovery and freeleech across all Mycelium entry points. Run without spendable points. | Demonstrate one gesture after setup, first-source departure, independent retrieval, restart, expiry and no household side effects. Confirm no new debt or slot use and no altered external accounting. |
| 3 · Product and community | Pilot a collection goal, notices of upcoming exits, free reseed co-signing and an optional outcome digest. Test with 6–10 observed operators first, including intermittent and empty-library members. | Members can explain count, cost, deadline, the difference between freeleech and rewards, and how to leave. Measure voluntary second choices. Correct misunderstandings before expanding. |
| 4 · Economy and operations | Run the proposed bonus in a shadow ledger. Compare the same roster with no premium and a smaller premium. Rehearse funded reservations, payout, dispute, refund, boost and restart in an isolated ledger. | All balances reconcile, no subsidy exceeds the reserved ceilings, late helpers are paid as quoted and the system records funding exhaustion. No member-facing promise of spendable points during simulation. |
| 5 · Controlled trial | Compare the best unpriced version to the same experience with actual budgeted BP and one real use. Add saved limits and bounded opt-in rules only after manual behavior is understood. | Require incremental durable coverage at equal cost and a safe exit. Recheck all [existing deployment gates](monarr-swarm-handoff.md#L126) separately before production. |

**Sensitivity check before funding.** At the worked rate, 100 qualifying 10 GiB editions with just one paid holder each for a full week could issue **75,045.6 BP** before group limits. That would buy 750 complete boosts at the test price. If there are nowhere near that many genuine requests, cut issuance or leave credit out. Never create artificial work to absorb it. Compare the proposed premium at one, two and four times the size-only base in replay, varying the verified population, outages, admissions per hour and share of pack duplicates. A replay tests affordability and fairness. Only a live comparison can test willingness.

**Rollback.** Separate switches for health display, new rescue jobs, new scarcity entitlements, new funded offers, spending and delegated selection. On an accounting fault freeze new quotes and spending, preserve confirmed grants and evidence, reconcile and publish the status privately. On a safety failure stop affected traffic immediately. Never recalculate past debt, turn an interrupted free grab into a charged one, re-enable sharing or delete content during rollback. Version migrations so older clients fail closed on unsupported grants.

## 7. Tests that decide whether to ship

### End-to-end demonstration

Use approved synthetic fixtures, distinct member stores and independently provisioned observers. Four members A–D hold a season. E and F see **4/5**. A separate empty client G will retrieve it. Give one volunteer an eligible exact match in a second run. Keep probes, cached data, mirrors and the recipient out of supply until they genuinely qualify.

1. E and F accept the last paid place concurrently. Assert one funded operation, one clear alternative, one reservation and no payload on the losing node. Replay the winner's confirmation after a timeout and daemon restart. Check the same job ID and limits.
2. Interrupt E at 94%. Verify **4 verified · 1 on the way**. Resume, assemble and check every file. After a successful independent check E becomes the fifth. A new applicant no longer receives the shortage offer. In a clean run verify E's original terms and 24 hours of checked credit. Repeat from the moment E qualifies for the relapse test below.
3. At hour 23 after E qualifies, take A offline in the lab. Confirm restored need, no reset of E's balance, and the same public state in search, storage and requests. Let F join from an exact permitted match with no payload download. Verify 24 hours at five, recovery, normal new terms and a single group receipt.
4. Force a fresh G to retrieve solely from E, then solely from F in separate runs. Validate all content, source attribution and receiver evidence. Repeat after restarting each provider. Run an ordinary library import on G and confirm neither rescue altered E's or F's household.
5. Stop F, expire E while offline, restart and run backfill. Verify no renewed consent, no lost library file, no duplicate payment and appropriate continuing service for pre-existing jobs. Repeat with no confirmed observer and with the coordinator unavailable.

### Regression matrix

| Fixture | Required result |
|---|---|
| Legacy default one, stale revision, partial feed, zero holders, zero with partial pieces | No invented scarcity. Distinct states. Reseed or verified reconstruction only where supported. |
| H from 0 to 6, repeated sessions, shared network, five with the viewer included | A prospective fifth qualifies. A sixth gets standard terms. A holder sees four others at five. Sessions never add votes. |
| Reservation expires, stalled job resumes, third party returns, multiple tabs, crash between local and remote commits | No extra accepted liability, duplicate job or unapproved fallback. Honor a legitimate overfill under already reserved terms. |
| 4 → 5 → 4 → 5, hourly observer failures, strategic stop/rejoin, permanently tiny group | Accurate state and stability clock. No duplicated intervals, windfalls, false sanctions or automatic renewals. |
| Wrong cut, incomplete season, blocked source, local file changes, copy fallback, no disk, upload cap | Fail before unauthorized use. Show a useful remedy. Preserve protected files. |
| Existing normal transfer, existing tracker seed, automatic backlog, paused member, revoked membership, household session | Exactly one owner per purpose. No duplicate acquisition, tracker change, access bypass or private information leak. |
| One season vs ten episodes, alias manifests, self-funded request, collusion, shuffled member IDs near a cap | Equivalent maximum for identical coverage. No self-demand unlock. Fair allocation independent of member ordering, no negative budgets. |
| Missing proof, duplicate settlement, rollback, canceled boost, lost client reply | Pending or settled once with a reason, bounded resolution and consistent balances after restart. |
| Sharing disabled, narrow screen, keyboard, screen reader, reduced motion | No household regression, unreachable action, color-only status or mandatory animation. |

### Measure additional availability

Use the [previous pilot design](mycelium-incentives.md#measure-the-limiting-factor). Preselect authorized at-risk editions before showing offers. Compare comparable, non-overlapping groups with equivalent disk, time and traffic limits. A volunteer changes what others can do, so avoid treating individual clicks as independent experiments. If only one small network exists, report paired cases and uncertainty.

- **Primary outcome.** Of all assigned at-risk editions, how many can an independent client fully retrieve and verify within a predefined size-adjusted window during day seven with the original unavailable? Repeat 24 hours after term end and on day 30. Use natural outages or authorized probes outside the lab. Keep declines, missed matches and unknowns visible in the denominator.
- **Explain movement.** Measure time from zero to one, one to two, four to five, verified hours above target, time at zero, seven-day relapse, failures under real demand, verified deliveries per 100 GiB-days, peak disk, bytes avoided by matching, and displaced coverage elsewhere. Track the number of sources capable of serving without the largest provider.
- **Test enjoyment and trust.** Ask members to describe the last useful thing they did, what changed and what they would choose next. Measure voluntary second contributions among members with a second opportunity, kept commitments, declines, time spent, notification opt-outs, cost surprises and support load. Separate automatic continuation from deliberate return. Also measure household playback success and unwanted imports with Mycelium off.
- **Test the economy.** Record issuance, funding denials, payment delays, spent vs idle balances, time to a first useful spend, concentration, clipping by cohort, and behavior just before and after the threshold. Compare paid and unpaid interventions including the cost of the new liabilities.

**Proposed go/no-go.** Aim for at least ten additional independently retrievable editions per 100 assigned by day seven, a positive residual benefit at day 30, no material loss in other coverage or household performance, and zero unauthorized sharing, data loss, surprise charges or false penalties. Set burden and uncertainty thresholds from baseline before comparison. Apply the same incremental test to the paid version. If people click and leave at five, prioritize handoffs and longer retention. If few eligible sources exist, prioritize finding and restoring files. If freeleech and one-click help perform as well without BP, keep the simpler experience.
