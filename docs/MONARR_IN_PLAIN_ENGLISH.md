# Monarr in plain English

Imagine Monarr is a librarian for your movies, shows, music and books. It keeps track of what you own. With your permission, it can find missing episodes and ask another app to download them.

## I already have my shows

On **Home**, choose **Set up Monarr**, then **Browse my existing library**. Check that Monarr can read your folder. You can skip the downloader.

Open **Library**, choose **All Media**, then **Import folders**. Check the folder paths and title counts in the preview. Leave **Allow automatic downloads for new titles** off if you only want to browse. Choose **Import to library** to scan again and save the results. If you cancel and reopen the preview instead, the box is unchecked again.

You can search the whole library after the first sixty cards load. In one 10,000-title example, this used 76% less catalog data than loading every card.

## I want a missing episode

Search in **Find & Add**. When results appear, turn **Allow automatic downloads** off to see **Add to library**, or on to see **Add and monitor** for new releases and upgrades.

Open the saved show. In **Seasons & Episodes** (**Episodes** on phones), use the magnifying glass beside the missing episode. Choose **Download now** beside the release you want.

Using a household account? Open **Discover** to request a show. Choose **Track this title** to see how it’s going. An approved show might still be downloading. Wait for **Available**.

When one offline app stalls thirty downloads, Home shows one problem. Open it to see the affected downloads. When a service says it’s too busy to accept a notification, Monarr remembers when to try again, even after a restart.

## I want to change something

Suppose you pick twelve shows. Filter the list until one matches. Changing automatic downloads leaves the other eleven alone. If someone changes the library while you decide, Monarr asks you to review again.

Subtitles appearing too early? Open **Subtitles**, choose the video or episode and expand its **Manage** row. **Adjust timing** rewrites the subtitle file. **Block download** skips that result in future automatic searches for this video and keeps your file. **Allow download** reverses the block. **Delete file** permanently removes the separate subtitle. Keep your own backup.

## What if the power goes out during cleanup?

Imagine the librarian’s notebook says “throw away the extra copy.” Did that happen before the lights went out?

Monarr remembers both files you reviewed. It checks which copies survived before fixing its records. It never repeats a deletion to find out what happened. If a drive is missing, Monarr protects both paths. Reconnect it and choose **Check files again**. If the record is too damaged to identify the pair, duplicate removal pauses.

Files in recovery still use disk space. Read the [cleanup guide](DUPLICATE_REVIEW.md) before permanently deleting copies.

## Where did the other choices go?

Less common settings open when you need them. At phone width, Monarr shows [40% fewer controls](MONARR_FIRST_USE_REVIEW.md#what-changed-on-a-phone) across its main pages and sign-in. [Find a task by screen](MONARR_FIRST_USE_REVIEW.md#walk-through-the-screens) or [see how the checks work](MONARR_RELIABILITY_PLAN.md).
