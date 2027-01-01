# Overnight progress on Monarr, Mycelium and MonarrBT

**December 31 at 17:58 through January 1 at 06:58, UTC−5** · [Release requirements](mycelium-qualification.md#live-acceptance-in-order)

**A helper can take over when the original uploader leaves.** The three apps did this with test accounts on one Mac. The two original installations still need to do it with live credentials and an approved tracker. Production remains on hold.

Think of a library. Monarr records what’s on the shelf. MonarrBT shares the book with readers in two clubs. Mycelium finds volunteers to keep a rare book available. On each member’s shelf, all three use the same physical book.

See [how Monarr chooses a season pack or an episode](mycelium-status.md#do-season-packs-come-first).

## What the tests showed

| Local report time | What changed | What I saw |
|---|---|---|
| 18:09–19:39 | [Consent](mycelium-local-member-consent.json), [handoff](mycelium-local-handoff.json), [midnight renewal](mycelium-local-handoff-renewal.json) and [the five programs](mycelium-local-binary-services.json) | A member could approve a reward limit. A third member could finish a season from the helper. At UTC midnight, two test members picked up the same new daily key that the test authorities had prepared. |
| 20:11–20:45 | [Protecting existing seeds](mycelium-local-prefix-sessions.json) and [private offers](mycelium-local-member-offers.json) | The first 32 KiB of a longer download matched a whole existing episode. Storage stopped at 16 KiB. Both clubs could keep reading. Opening a reward offer left it unsigned until the member chose to accept it. |
| 20:57–21:12 | [Missing daily keys](mycelium-local-daily.json) and [automatic key creation](mycelium-local-epoch-publisher.json) | The members kept checking mail. Two approvals left them waiting. A third let the test authorities create the key. Both members renewed twice without a new login. |
| 21:35–23:03 | [Corrections](mycelium-local-corrections.json), [restart protection](mycelium-local-restart-protection.json), [sharing after receipt](mycelium-local-bound-handoff.json) and [proof of service](mycelium-local-received-reward.json) | A helper could receive three episodes, serve them with the uploader offline and earn credit for the particular episode two observers checked. Retrying the payment added nothing. |
| 05:54 | [Recovery after a missing permission](mycelium-local-automatic-recovery.json) | The helper got a new membership while the issuer still hadn’t approved sharing with the third person. The app held that transfer. Once approval returned, the next automatic check restored sharing on the same daily key. |
| 06:55 | [Separate packages and private recognition](mycelium-local-private-progress.json) | The apps started in all six orders. Stopping MonarrBT paused sharing. All 12 approved jobs across those tests came back after restart. A separate exercise showed 56 seconds of verified help, zero after correction and exactly 56 after appeal. |

The times group saved reports. They do not measure hours of uninterrupted operation. Several reports repeat the same scenario after a change. The latest recorded selection passed 792 Rust tests and 77 Python tests. Standard runs excluded 16 Rust lab cases and skipped one Linux check on the Mac. All five programs compiled for Linux. They still need to run there.

## What remains unproven

- **The original members.** Polling CAPMail checks the mailbox. Authorized services still have to approve membership and supply the key. Both original members need two live renewals, a day change and a test that revocation stops access.
- **Every possible disk failure.** The monitored tests preserved the original files and found no extra physical copies. The guarantee depends on a single storage service controlling writes in each enrolled pool. A filesystem monitor can miss a brief change.
- **Live sharing and credit.** The team still needs to record the original seeds, check their bytes from another machine, test an approved tracker and reconcile an authorized reward. Practice points carry no real value.
- **Community features.** Members can check private progress when they receive a signed record. Public ribbons, standings and swarm names remain in the simulation. One-click rescue, member sponsorship, promotion and upload permissions still need work.

The [release checklist](mycelium-qualification.md#live-acceptance-in-order) also calls for a 25-node failure exercise and a 24-hour continuous run.
