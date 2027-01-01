# Where Monarr, Mycelium and MonarrBT stand

[Overnight progress in plain language](mycelium-jan01-recap.md)

**Production remains on hold.** Two machines shared files with temporary identities. The [separate package tests](mycelium-qualification.md#separate-packages-and-private-service-records), [January 1 recovery tests](mycelium-qualification.md#automatic-recovery-and-storage-protection) and [December 31 tests](mycelium-dec31-recap.md) used one Mac. The original members still need to demonstrate the whole process together.

[Signed wallet audits, dormant integrity checks, and offline-damage guards](mycelium-qualification.md#signed-wallet-audits-dormant-integrity-and-storage-guards) passed on a fresh consistent local build ([recorded results](mycelium-local-wallet-audit.json)). Members can now sign a private report binding their rescue ledger to a progress card (`rewards audit-wallet`) for read-only authority verification (`verify-wallet`). All 3 wallet audits verified and all 5 stale audits were refused across reversal and restoration. The Linux binaries were cross-compiled only (`executed: false`).

[Two local witnesses checked one episode](mycelium-qualification.md#signing-the-two-observations-and-preserving-existing-seeds). The helper shared all three episodes but earned one practice milli-BP for the episode actually checked. Retrying, reversing and restoring the award produced no extra points. [Recorded results](mycelium-local-funded-jobs.json) also cover the packaged ten-episode test.

[The January 1 renewal and season test](mycelium-qualification.md#sharing-a-received-season-after-automatic-renewal) used three local members. Two automatically renewed twice while a season was partly received. The last member finished it, served the entire pack through a separate tracker, then removed the tracker job without losing a file. [Recorded results](mycelium-local-renewed-pack.json) include the separate ten-episode run with 4 and 9 already seeding.

[The earlier season and tracker checks](mycelium-qualification.md#checking-saved-seeds-and-tracker-reports) cover a complete pack assembled from eight new episodes, a different ninth episode and a saved pack that changed during a pause. Practice award confirmations can also be recovered after a lost receipt. Live credit is still unverified.

## What have we built?

**Monarr** organizes the shelves. **MonarrBT** shares pages with readers. **Mycelium** helps people save books that might disappear. **Shared storage** lets all three use the same book.

The [programs](../MYCELIUM_LOCAL_SERVICES.md) work independently and together. On [two Fly machines](mycelium-qualification.md#earlier-two-host-rehearsal), we stopped the receiver just before it finished downloading a file. After restarting, it fetched the last 64 KiB. Retrying fetched nothing. We used temporary identities.

I repeated the [three-member test](mycelium-qualification.md#standalone-programs-on-one-mac) with the ordinary programs and test accounts. Alex sent Blair a movie and three episodes, then went offline. Blair kept sharing through two trackers. Casey’s download paused. Once permission returned, Monarr finished the season from Blair and fetched nothing on retry.

## Do season packs come first?

**Usually, for a season search.** Suppose a ten-episode season has finished airing. If you have episode four and follow the other nine, Monarr normally searches for the pack. If you have eight and need two, it looks for those two. Here is how the choice works.

- [Monarr groups three or more gaps](../../crates/monarr-arr/src/domains/sonarr.rs) in a regular season. The episodes need to have aired and be monitored. Specials get individual searches.
- [New weekly episodes](../../crates/monarr-media/src/tv_automation.rs) can get their own search during the first 48 hours. A batch of three or more recent episodes stays together if it covers all the aired gaps. Recent arrivals and deferred work can go ahead of a previously unsearched whole season.
- [Quality, format scores and download preference](../../crates/monarr-scoring/src/decision.rs) come first among approved releases. An otherwise equal complete pack outranks a single even if the single has more seeders. A partial pack does not earn this preference.
- A [grouped swarm search](../../crates/monarr-swarm/src/catalog.rs) puts season entries ahead of singles before limiting the list. An exact episode filter stays specific. [Standalone Mycelium](../../crates/monarr-swarm/src/bin/myceliumd/control.rs) uses a general text search and an explicit season action. It does not automatically expand an episode download into a season.

[What happens when you own episodes 4 and 9](mycelium-season-packs.md) walks through both outcomes. The opt-in [season-pack command](../MYCELIUM_LOCAL_SERVICES.md#check-the-torrent-before-receiving-a-season) now compares signed file identities with a specific tracker release before the first download. A verified registration still needs an explicit decision to announce. The preview does not start sharing.

In the [ten-episode test](mycelium-qualification.md#season-packs-and-tracker-recovery), a member kept episodes 4 and 9 and fetched the eight missing files. A third peer read the entire pack after the original sender went offline. A missing episode or one changed byte stopped the pack before a tracker announcement. The trackers were local test services.

In a [restart test](mycelium-qualification.md#season-packs-after-a-restart), an old job said it was seeding but had lost its list of verified pieces. One episode was damaged. MonarrBT now reads those files again before trusting that claim. The intact version resumed and the damaged one stayed on hold.

This ranking does not change how we count [rescue credit](mycelium-rewards.md#paying-for-a-reviewed-season). Two tracker jobs using the same episode for the same hour cannot double the service credit.

## What happens to my files?

Suppose you have episode four of ten. Two trackers help people find your copy. That’s cross-seeding. You want the season.

In our [season test](../MYCELIUM_LOCAL_SERVICES.md), Mycelium kept episode four and requested the other nine. We interrupted it at 94%, then requested both the season and an episode. Three missing blocks arrived once. Both tracker jobs kept working.

Monarr showed eleven names for ten files. The extra name is a hard link, like two catalog cards pointing to one book. If storage cannot safely add that card, import stops. Each household needs its own copy to help when yours goes offline.

In a [new test](mycelium-qualification.md#preventing-a-temporary-copy), a longer download started with an entire 32 KiB episode. Storage stopped at 16 KiB, before writing the duplicate. Both tracker jobs kept working. This protection can hold a legitimate longer edition. The broker must control every write. Macs can combine file notifications.

When one incomplete download contains exactly one whole episode, asking for that episode can be refused. Storage now remembers which episode it was. After a restart a second download must still stop before creating another copy. Finish the first download and the second can continue. [Upgrade the storage service](seed-reader-pins.md#recover-storage-metadata) before receiving individual files or seasons.

## Can it recover without me?

The [packaged applications](mycelium-qualification.md#separate-packages-and-private-service-records) started in all six orders. We interrupted each service in turn. Readers still received bytes when the library, rescue team or storage service stopped. Sharing paused when MonarrBT itself stopped. After restart it automatically recovered all 12 approved tracker jobs across the six tests.

MonarrBT sometimes reported healthy storage while trackers sat idle after a restart. It now resumes authorized jobs. Withdrawing permission while storage is offline keeps the job stopped.

In a [local test](mycelium-local-storage-startup.json), we stopped storage for 70 seconds. Both connected readers kept reading. We then restarted MonarrBT itself and kept storage offline another 70 seconds. Neither job contacted its tracker early. Both new readers received verified bytes within 2.61 seconds of storage returning. One physical file remained.

## Why did the memberships expire?

Both installed members kept checking CAPMail with expired memberships. CAPMail is the mailbox. Membership is a library card. The daily key opens the door. Checking the mailbox cannot renew your card or create tomorrow’s key.

We added [automatic renewal](mycelium-profile-renewal.md). Approved witnesses sign the membership decision. A separate issuer confirms what the member can do. Muddle could coordinate that work if authorized. We still need to verify its actual permissions.

A mailbox refusal cleared in 15 seconds. Each tracker job served 759 verified reads. In an [earlier test](mycelium-local-epoch-publisher.json), three separate witness processes generated two keys. Both members renewed twice automatically without signing in again or restarting.

Blair’s [sharing permission](mycelium-qualification.md#renewing-the-middle-member) now renews automatically. After issuer downtime, renewal recovered in 58 seconds. A signed permission naming the wrong recipient stopped sharing. Blair stayed signed in.

On January 1 we also tested the case where Blair's membership renews but permission to share with Casey goes missing. The first automatic renewal took 57 seconds. Blair could still earn rewards. Once the issuer restored Casey's permission, the next automatic check reopened sharing on the same daily key, 60 seconds after the first renewal. Both tracker jobs kept working. [See the six local checks](mycelium-local-automatic-recovery.json).

At UTC midnight on January 1, 2027, both test members automatically received new library cards and the same new key. The authorities had prepared it in advance. This [midnight test](mycelium-local-handoff-renewal.json) used a test program. Casey needed just 34,771 bytes. Each tracker job served 2,993 verified reads.

## Who earns the points and ribbons?

The [rescue plan](../design/mycelium-rescue-plan.md) flags torrents below five verified seeders. Eligible downloads cost nothing against your ratio. One, two, three and four seeders offer 5×, 4×, 3× and 2× bonuses. At zero, someone with a copy can restore it. Everyone else can support a request without starting a download.

Swarm names, public ribbons, hidden achievements and standings remain simulated. One-click rescues, sponsored freeleech, invitation promotions and publishing permissions still need work.

A season has one reward budget, divided by episode size. Sharing an episode separately cannot earn twice for the same time. Full-season credit requires overlapping service across every episode.

Two helpers wanted the last five practice units. The [allocator](mycelium-rewards.md#divide-a-limited-budget-among-volunteers) offered one helper three and the other two. The next day, after a restart, they traded places. Each signs their maximum before service. Changing the order of names gives nobody an advantage.

In a [separate rehearsal](mycelium-local-binary-services.json), a volunteer requested eight units and accepted one. The work earned two before that limit. The wallet refused payment during mailbox suspension. Exactly one thousandth of a practice point reached the right helper.

Correct bytes can still belong to a garbage upload. Publication review, uploader permissions and strikes matter. Helping preserve an existing release should never automatically grant publishing rights.

## What needs to happen next?

[Monarr and Mycelium](mycelium-rewards.md#browse-delivered-offers) list private offers. You see the original seeder count. Current availability remains unknown. Only Mycelium can confirm your acceptance.

[Members](mycelium-rewards.md#show-a-member-their-own-progress) can enter `progress` in the Mycelium panel after the authority delivers a private signed record. They see First Watch and Long Service, a personal total, rolling windows and calendar years. [Operators](mycelium-rewards.md#check-service-ribbon-progress) can audit the underlying claims. Three jobs sharing one hour add one hour. In our [test](mycelium-local-member-offers.json), 57 seconds counted after confirmation. Retrying added nothing.

In an [earlier private test](mycelium-local-private-progress.json), the helper passed three episodes to a third member after the uploader went offline. Two observers checked episode two. The helper received one thousandth of a practice point once. The service record showed 56 seconds. A correction removed them. An appeal restored exactly 56 seconds. An old record with the same total was still refused.

The [wallet](mycelium-rewards.md#lease-changes-and-older-evidence) checks login history. Signing in at 09:15 cannot cover work that started at 09:10.

In [storage tests](mycelium-qualification.md#storage-upgrade-and-tracker-claims), a peer read the full ten-episode pack while the receiver kept just ten files. A later test damaged an episode nobody was asking for. MonarrBT stopped advertising the pack. Both original seeds stayed available. The storage broker also caught a missing record for a future episode and stopped new writes. An existing version 3 pool now needs an [independent check and approval](seed-reader-pins.md#upgrade-an-audited-v3-pool) to resume writes.

In the [automatic renewal test](mycelium-qualification.md#automatic-key-publication-and-membership), the authorities created two new keys on the same day. Both members renewed twice while Monarr stayed open. Monarr finished the file and both tracker jobs kept serving it. In a separate reward test, the helper renewed after doing the work and kept credit for 57 verified seconds on episode 2. Only episode 2 had witnesses. The full season earned zero.

In [an earlier local run](mycelium-qualification.md#tracker-integrity-after-a-pause), one changed byte stopped a damaged seed from telling the tracker it was complete after a pause. Two healthy seeds sharing a file kept working. In a separate test the helper shared three episodes. Two witnesses checked episode 2, so the helper earned 55 verified seconds for that episode and zero for the whole season. Replaying the claim earned nothing extra.

The [package checks](mycelium-qualification.md#separate-packages-and-private-service-records) passed 792 Rust and 77 Python tests. The [automatic renewal build](mycelium-local-published-renewal.json) passed 566 focused Rust and 92 Python tests. The runs overlap. Standard runs excluded 16 Rust cases and skipped one Linux check. Five programs compiled for Linux. We still need to run them there and measure startup after rebooting.

**When authorized access returns**, first record the original files and running tracker jobs. Confirm both members can sign in, renew twice, change daily keys and lose access when required. Have an approved tracker confirm startup, regular updates and shutdown while an independent reader verifies the file. Prove rewards against a practice budget before allowing real spending.

Finally, the [release plan](mycelium-qualification.md#live-acceptance-in-order) calls for a 25-machine failure exercise and a continuous 24-hour run. The original helper goes offline. A third computer finishes the season from the replacement. Both tracker jobs still work. Nobody made an extra file. The right helper gets credit once.
