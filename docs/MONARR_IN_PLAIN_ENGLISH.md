# Monarr in plain English

[Documentation](README.md) · [Install Monarr](../README.md) · [Find a screen](MONARR_FIRST_USE_REVIEW.md#walk-through-the-screens)

Monarr keeps a catalog of your movies, shows, music and books. You can browse files you already own without connecting a downloader. If you want a missing episode, you can pick a release yourself or ask Monarr to watch for one.

On a new server, choose **Admin token** and use the [first sign-in instructions](OPERATIONS.md#1-day-0-bootstrap--credential-custody). If someone sent you an invitation, start with [requesting a title](#request-a-title).

## I already have my shows

1. On **Home**, choose **Set up Monarr → Browse my existing library**. If you dismissed the welcome panel, open **Manage** or **More → Manage** on a phone.
2. Check that Monarr can read your folder. If you use Docker, choose the path inside the container. With the default mounts, a host folder named `./data/media/tv` appears as `/data/media/tv`.
3. Open **Library → All Media → Import folders**. Check each folder and the number of titles. Leave **Allow automatic downloads for new titles** off to browse only. Reopening a cancelled preview clears this choice.
4. Choose **Import to library**. Monarr scans again and saves the results. Search for a familiar title and check that its episodes appear. Search covers the whole catalog even while only the first 60 cards are visible.

## I want a missing episode

A search source finds releases. A download client such as [qBittorrent](TV_WITH_QBITTORRENT.md) or [Transmission](TRANSMISSION_INTEGRATION.md) retrieves the files. Monarr then matches the files to your library. Check that the source and client are connected before you start.

1. Search in **Find & Add**. Turn **Allow automatic downloads** off and choose **Add to library** to pick releases yourself. Choose **Add and monitor** if you want Monarr to watch for new releases and upgrades.
2. Open the saved show. In **Seasons & Episodes** (**Episodes** on phones), choose the magnifying glass beside the missing episode. Check the episode number, quality and language before choosing **Download now**.
3. Follow the job in **Transfers**. When it finishes, check the episode in **Library**. If it is missing, check the client and the import path before downloading another copy. A completed download can still be waiting for import.

If one offline service stalls many downloads, **Home** groups them into one problem. Open it to see the affected downloads. If a notification service asks Monarr to wait, Monarr remembers when to try again across restarts.

### Request a title

On a household account, open **Discover** and request a show or season. Choose **Track this title** or open **My Requests**. **Pending approval** means a manager needs to decide. **Approved** can still mean the file is in the queue. Look for **Available** before trying to watch. See [invited accounts](MONARR_FIRST_USE_REVIEW.md#if-someone-invited-you) for permissions and suggestions.

## I want to change something

| Goal | What to do | What changes |
| --- | --- | --- |
| Change automatic downloads | Filter the list and check the selected count before confirming. | If only one of twelve selected shows still matches, the other eleven stay unchanged. A concurrent edit can require another review. |
| Fix subtitles that appear too early | Open **Subtitles**, choose the video or episode, then expand **Manage → Adjust timing**. | A successful [timing job](NATIVE_SUBTITLE_SYNC.md) rewrites the separate subtitle file. Keep a backup and check the result near the start and end. |
| Skip a bad subtitle result | Choose **Block download**. | Future automatic searches for this video skip that provider result. Your file stays in place. **Allow download** reverses the block. **Delete file** permanently removes the separate subtitle. |
| Set aside a duplicate | Open **Library → All Media → Review duplicates** on the title. | Recovery keeps a restorable copy and still uses space. **Library → Duplicates** can permanently delete files. [Compare the choices](DUPLICATE_REVIEW.md) before confirming. |

## What if the power goes out during cleanup?

Monarr remembers the pair you reviewed and checks which files survived before updating its records. It never repeats a deletion to find out what happened. Reconnect any missing drive, open **Library → Duplicates** and choose **Check files again**. If Monarr cannot identify the pair, duplicate removal pauses. [Resolve an interrupted cleanup](DUPLICATE_REVIEW.md#if-cleanup-was-interrupted) before trying again.

## Where did the other choices go?

On a phone, open **More** to reach **Discover** and **Manage**. In the administrator view, **Help** explains the current screen offline. For background on the interface, see [the phone layout review](MONARR_FIRST_USE_REVIEW.md#what-changed-on-a-phone) and [how Monarr checks each step](MONARR_RELIABILITY_PLAN.md#follow-one-episode).
