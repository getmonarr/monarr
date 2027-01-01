# Can I download eight episodes and seed ten?

**Yes, if episodes 4 and 9 match the season pack exactly.** You get episodes 1, 2, 3, 5, 6, 7, 8 and 10. Your computer has all ten and can share the whole season. Another person could get every episode from you with the original uploader offline.

**Downloading eight can make you a full seed. Selecting only eight can leave you a partial peer.** The difference is whether your computer has checked and can share everything the pack lists.

A tracker asks how much you still need, how much came through its swarm, and how much you shared. Each answer can be different.

## Imagine a box of ten books

You already own books 4 and 9. A friend asks for the complete set. You get the eight missing books and write down where to find all ten. Books 4 and 9 stay on their original shelves. Anyone who borrowed them before can still find them.

Your friend wants a particular printing. If your copy of book 9 has a different ending, or even one corrected spelling, it fails the comparison.

A torrent works much the same way. The small `.torrent` file contains instructions for checking the data. Several sets of instructions can point to one video. That's what makes cross-seeding possible.

## What happens on your computer?

With eight aired, monitored episodes missing from a regular season, Monarr normally searches for a season pack. Quality, format and download preferences still matter. An otherwise equal full pack beats a single episode. A new weekly episode can get its own search. [See the search rules](mycelium-status.md#do-season-packs-come-first).

In the [standalone season-pack workflow](../MYCELIUM_LOCAL_SERVICES.md#check-the-torrent-before-receiving-a-season), you choose the exact torrent and an approved Mycelium source. Monarr checks that Mycelium and MonarrBT use the same storage pool. Then it asks what you already have. Search alone starts no transfer. You can check the preview before authorizing the download.

| Episode | On disk | Action |
|---|---|---|
| 1, 2, 3 | Missing | Fetch three |
| 4 | Exact match | Reuse |
| 5, 6, 7, 8 | Missing | Fetch four |
| 9 | Exact match | Reuse |
| 10 | Missing | Fetch one |

**All ten stay selected.** Imagine checking two boxes marked “already here.” Unchecking them would say “leave these out.” That could leave you with a partial torrent. [MonarrBT’s embedded file selector](../../crates/monarr-bt/src/lib.rs) blocks that eight-out-of-ten selection for a private torrent with ten equal-sized episodes.

If the pack also lists subtitles or a tiny text file, you need those too. MonarrBT can supply empty padding between files as it reads.

## How do we know they match?

Two files can have the same name, size, picture and sound yet contain different bytes. An extra subtitle track, watermark or change to the video container can be enough. Two files with different names can also be identical.

A [v2 torrent](https://www.bittorrent.org/beps/bep_0052.html) provides a fingerprint for each nonempty file. We can compare the proposed files individually before downloading.

An [older v1 torrent](https://www.bittorrent.org/beps/bep_0003.html) checks chunks of the whole set in order. A chunk might contain the end of episode 4 and the beginning of episode 5. Episode 4 alone cannot prove that chunk will pass. For the v1 preview we ask a trusted holder who already verified the pack for a comparison value. A mismatch stops the transfer.

MonarrBT still checks the actual bytes before sharing. A hybrid pack must pass both checks. Successful registration leaves the pack ready. You separately authorize the tracker session to start sharing.

## What if episode 9 is different?

You have two episodes you can watch and only one the pack can use. If the source offers the correct edition, the preview shows **nine files needed**, including its version of 9.

I’d stop at preview and find a compatible pack. Keeping both editions of episode 9 would leave eleven distinct files. Shared storage prevents a second physical copy of identical data in your managed pool. Different edits count as different files. Replacing your original could break its existing seed.

In the [one-byte mismatch test](mycelium-local-renewed-pack.json) the source had the pack’s 9. We chose to stop at preview. Both original jobs kept serving. Nothing downloaded and the pack tracker received no announcement.

We also tried registering a set of ten files against a pack that expected one different byte in episode 9. MonarrBT refused the whole registration. A tracker that never hears from this pack gets no claim for it. Your separate episode trackers can still count their own traffic.

| What matches the pack? | Exact files to reuse | Files still needed for the ten-video example |
|---|---|---|
| Both | 4 and 9 | Eight |
| Only 4 | 4 | Nine, including the pack’s 9 |
| Only 9 | 9 | Nine, including the pack’s 4 |
| Neither | None | All ten |

## What does the tracker see?

1. **Am I a full seed?** When every required piece passes, you can report zero bytes left. Even one missing piece keeps the pack incomplete. Standalone MonarrBT refuses an incomplete registration. Where partial downloads are permitted, the embedded client can finish your selection and still report bytes missing from the whole torrent.
2. **Did I finish downloading during this tracker session?** If you got the missing episodes through Mycelium first, you already have everything when you join. You start with zero left. The [tracker protocol](https://www.bittorrent.org/beps/bep_0003.html) says to skip the completion event in that situation. You can still be a full seed.
3. **What credit did I earn?** MonarrBT reports actual upload. An incomplete peer might upload useful pieces. The tracker decides how it counts upload, time, bonuses and obligations. Mycelium has its own [verified service rules](mycelium-rewards.md#paying-for-a-reviewed-season). Sharing one file under two names earns no extra service time. If someone requests episode 4 using the pack, its bytes count toward that job’s upload report. Reading the same file for the original single-episode torrent on a different occasion counts toward that other job’s report. One transfer is reported once.

“Eight of eight chosen files finished” tells you the shopping trip is over. “Ten of ten verified, zero bytes left” tells you the box is full. Only the second message says another reader can get the entire set from you.

## What we actually tested

We ran [your exact example](mycelium-local-renewed-pack.json) with miniature test episodes on one Mac and [repeated it with the packaged programs](mycelium-local-funded-jobs.json). Each episode was 49,189 bytes. The two already on disk supplied 98,378 bytes. Mycelium fetched 393,512 more. We paused after one block, resumed, and repeated the request. The retry fetched nothing.

Then we turned off the original sender and started seeding the pack. A new reader got all 491,890 bytes. Both old jobs continued serving. We counted ten physical files.

| What the pack tracker saw | Bytes |
|---|---:|
| Downloaded through that tracker | 0 |
| Missing when we joined | 0 |
| Uploaded to the reader | 491,890 |

In a [separate check](mycelium-local-restart-reconciliation.json), we changed one byte while keeping file size and modification time the same. MonarrBT caught the damage on restart and on resume.

**Eight downloaded, ten available, zero missing.** We proved that locally. Only the live tracker can confirm the credit it actually awards.
