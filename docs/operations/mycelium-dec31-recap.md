# What changed in 13 hours

**December 31, 2026 · 08:17 to 21:17 on the development Mac (UTC−5)**

I saved 30 local test reports during this window. Several repeat the same job with a new failure or permission change. The times below group the reports by when I saved them.

**The biggest result was a handoff.** Alex shared a movie and three episodes with Blair. Alex went offline. Blair kept sharing with two groups and helped Casey finish the season. I restarted Casey’s download and storage programs with 34,771 bytes left to get. It fetched exactly that much. Asking again fetched zero. Each household kept four physical media files. I saw no extra copies in the monitored folders.

| Local time | What I worked on | What the tests showed |
|---|---|---|
| 08:26–08:39 | Sharing one file through two trackers | I checked [single-file sharing](mycelium-local-managed-service.json) and measured help for [one episode from a season](mycelium-local-pack-service.json). |
| 09:13–12:34 | How to tell who actually helped | [Separate observers](mycelium-local-witnesses.json) asked for evidence of service. A nickname alone could earn nothing. I also tested [changing permissions during a download](mycelium-local-transfer-continuity.json). |
| 12:55–15:41 | What happens when access expires | The [renewal process](mycelium-local-timers.json) refreshed test memberships on its own. I tested that a helper who finished work before renewal could still [receive credit afterward](mycelium-local-renewed-wallet.json). |
| 16:05–16:49 | Privacy and outages | I removed mailbox addresses from new peer messages. After [storage went offline for 70 seconds](mycelium-local-storage-startup.json), existing readers kept working. After a separate restart, both sharing jobs resumed when storage returned. |
| 17:11–18:09 | Splitting a small reward fairly | One volunteer received an offer of three test units. The other got two. [They traded places](mycelium-local-batch-funding.json) the next day. Each could [review the maximum](mycelium-local-member-consent.json) before helping. |
| 18:29–19:39 | Putting the programs together | I tested the handoff above. In a separate [midnight test](mycelium-local-handoff-renewal.json), two members got fresh passes and the same new daily key. Then I ran [the five programs together](mycelium-local-binary-services.json) with test accounts. The wallet paid the right volunteer once, even after retries. |

**Why the old members were stuck.** Checking CAPMail is like checking a mailbox. Someone still needs to approve a new library card and supply the key. I added and tested that process locally. In the first midnight exercise the test authorities already had the next key ready. The original machines still need a working, authorized issuer and a live renewal test.

## What I checked after the handoff

- **20:11 · One physical copy.** A new download started with the exact contents of a smaller file we already had. Storage [stopped halfway through those bytes](mycelium-local-prefix-sessions.json), before a complete second copy could exist. Both trackers kept serving. This precaution can also stop a legitimate longer edition. The observation covered the managed test folders.
- **20:45 · Credit for actual help.** Monarr and Mycelium could show a private offer. Reading it left it unsigned. Two witnesses checked the same episode. After the wallet confirmed the reward, [57 seconds counted toward recognition](mycelium-local-member-offers.json). Retrying added nothing.
- **20:57 · A late daily key.** I gave the test authorities tomorrow’s key and withheld today’s. Both members kept checking mail and waited for the correct key. Once I supplied it, [both recovered within a minute](mycelium-local-daily.json). They did it again when I supplied a replacement. Nobody had to sign in again or restart either member during recovery. Each tracker job served 700 verified reads. We still need to verify who is authorized to do this in production.

## Why automatic renewal matters · 21:12

I then tested [creating the missing key from scratch](mycelium-local-epoch-publisher.json). Three separate programs had to agree. With only two, the members waited. When the third joined, the programs created a shared key in about 13 seconds. Both members installed it within a minute. They did it again with a replacement key, without anyone signing in or restarting them. Both tracker jobs served 700 verified reads apiece. All of these programs still ran on one Mac.

## After the 13-hour window

I added a way to [correct a mistaken reward](mycelium-local-corrections.json). A reviewer and a second approver agreed to take back a practice payment. That removed 54 seconds of credit. An appeal restored the same payment and exactly 54 seconds. Retrying added nothing. Both trackers kept working with three physical episode files. The audit used only synthetic bookkeeping records.

I also [repeated the outage test](mycelium-local-restart-protection.json) with the updated sharing program. While storage was down for 70 seconds, each group got 271 checked reads. In a second exercise I restarted the sharing program too. Both groups had data again 2.632 seconds after storage came back. One physical file remained under two names. These programs had already started once on the test Mac.

The [follow-up checks](mycelium-qualification.md#related-restart-and-storage-tests) passed 451 tests running one at a time. Some earlier launches timed out. I also fixed a test that restarted storage before the previous worker had finished closing it. The tests used programs that had already run on the Mac. We still need to measure the first start after rebooting.

A season preview leaves the media alone. Starting a season that needs new bytes records a private identifier for each file before writing the first block. The test paused the first file when it looked exactly like a later episode. After restart, Mycelium finished the first file before downloading the episode. Retrying the finished season transferred zero bytes. This feature [upgrades the local storage journal](seed-reader-pins.md#when-a-download-would-recreate-a-shorter-file) to version 3. Older brokers cannot open it.

**One episode was already there.** Blair had added episode one to Mycelium before Alex offered the season. Mycelium reused the file but used to forget the approval needed for the next handoff. I fixed that and [repeated the handoff through Monarr](mycelium-qualification.md#receiving-an-episode-that-is-already-bound). Blair downloaded zero bytes for episode one and could share it with Casey after getting separate permission. Both trackers kept working. A renewed pass still let the same member prove their work. A different account on the same profile failed that check. This particular test covered reuse and permission to share.

**22:52 · The same helper got paid.** In a [new local test](mycelium-qualification.md#from-a-received-season-to-a-confirmed-reward), Blair started with an empty folder. Alex sent three episodes. Blair passed them on to Casey after Alex went offline. The two sharing jobs kept working, and Monarr added a second name for the middle episode without copying it. Two witnesses checked that episode. Blair renewed access and received one practice payment covering 53 seconds. A retry paid nothing extra. Taking the award back and then restoring it returned exactly those 53 seconds. The other episodes earned no credit.

**23:03 · Six checks passed together.** I repeated the test with the other five local checks. This time I also checked that withdrawing permission for one episode left the first episode available. Both trackers kept serving. I also corrected an outdated test that mistook the storage system recording a protected episode for an unexpected change. The new check reads the record and checks that every media file stayed put.

**What remains.** The new tests used one Mac, generated files, test accounts, local trackers and practice points. An earlier two-machine transfer used temporary identities. The original members still need to renew, share, and earn credit together under real permissions. Private service time counts toward two ribbon milestones. Public ribbons and leaderboards remain in the simulation. The [release checklist](mycelium-qualification.md#live-acceptance-in-order) includes Linux runtime checks, a 25-machine failure exercise and a continuous 24-hour test. Production remains on hold.
