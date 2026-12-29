# Review duplicates and free disk space

[Documentation](README.md) · [Library basics](MONARR_IN_PLAIN_ENGLISH.md) · [Disk space report](REPLACEMENT_SPACE.md)

Before removing a copy, play the version you plan to keep. Check its language, subtitles, edition and ending. The smallest file or the one closest to your target resolution may be missing something you care about.

| Goal | Start here | Can I undo it? |
| --- | --- | --- |
| Compare two copies of one title | [Move a copy to recovery](#move-a-copy-to-recovery) | Yes, if the original path is clear and the saved file still matches. This keeps the bytes on disk. |
| Free space after checking a recovered copy | [Permanently delete reviewed copies](#permanently-delete-reviewed-copies) | No. Only selected copies in recovery are erased. |
| Clean up replacements across shows | [Delete replaced files across the library](#delete-replaced-files-across-the-library) | No. This skips recovery and can stop seeding an entire season pack. |
| Resolve a warning after an interruption | [Check the files again](#if-cleanup-was-interrupted) | The check reconciles records and leaves the files in place. |

## Move a copy to recovery

Open **Library → All Media**, choose **Duplicates** under **All copies**, then choose **Review duplicates** on a poster or table row. Clear other filters first to see every title. A series with 10 episodes and 20 files might have 10 extra copies. Some may need to stay.

1. Compare **Keep** and **To recovery** for each episode or movie. Check both paths. Matching checksums indicate identical recorded content. Different resolutions are versions of the same catalog entry and may look or sound different.
2. Select individual pairs or **Select all eligible** on this page. Nothing starts selected. Choose **Review selection** and check the resolution warning. With a 720p target, Monarr can keep 720p and move 1080p. Choose **Back** to deselect any pair you want to keep intact.
3. Confirm the number of files to move. Monarr checks one file at a time. **Stop after this file** leaves completed moves in recovery. If a check fails or the response is lost, the list refreshes and remaining moves stop. Check recovery before trying again.
4. To undo a move, choose **Restore** beside the original path and confirm **Restore file**. To return later, clear the filters and choose **In recovery**. A title with other duplicates still uses **Review duplicates**.

**Recovery still uses disk space.** The file moves into a private `.monarr-recycle` directory beside its original location. Keep the recovery directory and Monarr database together when backing up. Restore refuses to overwrite a new file or follow a changed path.

## Permanently delete reviewed copies

1. Open **Library → All Media → In recovery** and choose **View recovery** or **Review duplicates** on the title. Check that the version marked **Keep** plays as expected, including the audio and subtitles you want.
2. Select the recovery copies you want to erase. You can select all eligible copies on the current page. Nothing is selected by default, and protected files stay out of the selection. For long series, finish or clear your selection before moving to the next page.
3. Choose **Review deletion**. Compare **Keep** and **Delete**, including resolution, size and original path. Only the copies in recovery will be removed. Use **Back** to revise your selection or **Close** to cancel.
4. Acknowledge that deleted files cannot be restored, then choose **Permanently delete** with the file count. This is irreversible. It does not turn on automatic deletion.

Monarr verifies both files against the checksums and identities recorded at the move, compares their tracks again and checks for playback, transfers and protection rules. It removes one file at a time. **Stop after this file** prevents later deletions. A failed check or lost response stops the batch. Review the refreshed list before trying again.

The result counts confirmed deletions and shows their combined file size. Snapshots, shared blocks or open files can [delay or reduce the space you recover](REPLACEMENT_SPACE.md#read-the-storage-report). Monarr retains the superseded catalog record and deletion history.

An older recovery entry without a record of the kept copy can be restored and reviewed again. If a deletion was interrupted, Monarr blocks further deletion of that entry. **Restore** is available only when Monarr can still verify the recovery file and safely return it to its original location.

## Delete replaced files across the library

Open **Library → Duplicates** (`/library/duplicates`) or choose **Open duplicate cleanup** where it appears in the library or Storage & seeding. A title’s **Duplicates (N)** shortcut opens cleanup with a search for that title. This view loads independently of the full storage & seeding table and groups duplicates by show by default. Files deleted here cannot be restored.

1. Use the resolution-pair chips (for example **1080p → 720p**, **720p + 720p**, or **1080p + 1080p**) to focus on one kind of duplicate. Search by title, episode or path, sort by largest first, most files, title or age, and toggle between **By show** and **Flat list**. **Can be deleted** shows what is ready now. **Kept for now** shows everything else, with a count for each reason.
2. Select whole shows, individual files, or use **Select all** for everything that matches your filters. Nothing starts selected.
3. Choose **Review deletion**. Monarr checks every file and torrent again and shows the number of files, their size, any subtitle files that go with them, each torrent that will stop seeding and any files that will be kept.
4. Acknowledge the result and choose **Permanently delete**. The server works through the list, so you can leave the page. It pauses while something is playing. **Stop cleanup** prevents new work. Files already in progress can finish.

For same-resolution TV duplicates (such as a `720p WEB-DL` and a `720p BluRay` of the same episode), Monarr proposes keeping the smaller file. It only deletes the larger file after checking seeding rules, duration, checksums and tracks. If the larger copy has an extra audio or subtitle track, Monarr keeps both. It compares track counts by language and flags such as commentary, forced captions and hearing impairment. It cannot judge the content of two tracks with identical labels. If the larger file is still held by seeding rules or hit-and-run protections, it stays under **Kept for now**. When the larger file held the episode pointer, Monarr atomically repoints the episode to the smaller kept copy inside the same database transaction.

### What makes a file eligible

Monarr checks all of the following before offering deletion.

* For a replacement at your target resolution, the smaller copy must cover the same episode, run for the same duration and keep at least the same audio languages. For a same-resolution pair, Monarr also verifies the saved checksums and compares the track details.
* The file has no torrent, or exactly one, and that torrent has met its seeding goals with enough other seeders. Protected tags, categories and hit-and-run rules still apply.
* The smaller copy has a subtitle in every language that Monarr saved for the larger file, either as its own file or as a text track inside the video. Forced subtitles and subtitles for the hard of hearing only match their own kind.
* No other file shares its name, and nothing else on disk shares its data except that torrent's download.
* No other video could be the same episode. A video that Monarr could not match to an episode holds only the episode its name states. If the name is unclear, it holds the whole show. The reason names the video.

### What happens to subtitles and seeding

**Subtitles go with their video.** Subtitle files that Monarr saved for the larger file are deleted right after it. The copy you keep and its subtitles are never touched. A companion file that Monarr did not add, such as artwork or your own subtitle, keeps the larger file in place.

**If Monarr cannot verify a subtitle**, keep both videos and back up the subtitle you want. Older entries can lack a saved checksum. Refreshing cannot tell Monarr whether someone edited that file. A subtitle without a valid checksum cannot be deleted with the original or serve as the only matching subtitle on the copy you keep. Another verified match, including a suitable text track inside the video, can still cover that language.

**A torrent stops as a whole.** Deleting one episode of a season pack stops the entire pack. The other episodes stay in your library without seeding, and the review lists them. They remain available to delete later.

Before deletion Monarr verifies both videos against their saved checksums, compares tracks and checks that the torrent has left the download client. It can reuse a previous video check when it can confirm that the file is unchanged. It reads the separate subtitles needed for this decision and checks again before removing each file.

A review expires after 15 minutes, works once and covers one exact list. A changed list requires a fresh review. If a later check fails during cleanup, earlier deletions still count. Losing contact with a download client can stop the run. A restart ends the run and lists files it did not reach. If the outcome is unclear, check the files before retrying.

## If cleanup was interrupted

Open **Library → Duplicates**. A video under **File check needed** has an unknown outcome. It does not count as kept or deleted. The hold protects both the original and the copy you chose to keep. Other episodes can still be reviewed.

Follow the next step in the warning. Wait for playback to finish, reconnect the original drive or check the library record as directed. Expand **Show affected paths** to compare the original, the intended replacement and the download name if one exists. When several issues need different actions, **Show checks and affected paths** groups files by the check that stopped. Privacy mode hides the names and paths.

Choose **Check files again** after addressing the warning. It only verifies the files and updates the library record. The result lists repaired records, surviving originals, previously stopped transfers and any remaining subtitles or download files separately.

Monarr checks automatically when the server starts with TV and Guardian enabled and writes allowed. It can correct the library record after confirming the replacement and the absence of the original in the same folder. It leaves any remaining subtitles alone. If the original survived, deleting it still requires a new review. A torrent stopped before the interruption stays stopped. The file check makes no changes to download clients.

To inspect a restored library before Monarr updates any interrupted cleanup records, start this session with `monarr serve --defer-cleanup-recovery` or set `MONARR_DEFER_CLEANUP_RECOVERY=true` for the server process. It still protects the files. An administrator can run **Check files again** when ready. Omit the option on the next start to resume automatic checks.

**Duplicate removal is paused** means a damaged record prevents Monarr from identifying the protected pair. Other recoverable records can still be checked. Preserve the database and both copies of each file. Ask an administrator to [back up the current database](OPERATIONS.md#3-online-database-backups--sealed-snapshots) and compare it with a known good backup. Never erase an unreadable record to unlock cleanup.

If the warning remains, compare both copies with your backup before making any changes. A changed file, a replaced folder or an older record without enough information stays on hold. Keep both copies until you have confirmed the correct one. Never delete a file to clear a warning.

## Why a copy can be protected

| What Monarr finds | What happens |
|---|---|
| Different episodes, episode packs or distinct editions | Monarr groups only an exact episode or the same movie edition. Mixed resolution alone says nothing about overlap. |
| More than two files, a named edition, a special, or unclear ownership | Leave the group intact. Review the paths and catalog mappings. |
| Same resolution with different or missing checksums | Keep both. The copies could differ in cut, language or encoding. |
| Torrent ownership, shared original, companion file, missing import evidence, conflicting episode reference or a retention rule | Protect the original. Check **Storage & seeding** for transfer obligations. Reviewing one title cannot stop a torrent. [Delete replaced files](#delete-replaced-files-across-the-library) can, once its goals are met. |
| Guardian dry run, locked writes, missing client, or uncertain playback | Compare only. A live move requires Guardian, external qBittorrent and permission to change the library. |

Before moving a file, Monarr rechecks the two file revisions, client ownership, playback, video dimensions, duration and audio/subtitle track metadata. Similar duration and track tags cannot establish that two different encodes contain the same cut. Leave both if uncertain. A review expires after 15 minutes. Each action is bound to its user, file and review and can run once. A move or restore approval cannot authorize permanent deletion.

## Design evidence

The first decision is whether two files serve the same purpose. [Plex’s guidance on versions and editions](https://support.plex.tv/articles/200381043-multi-version-movies/) explains why multiple encodes and cuts can be intentional. Showing both files together reduces the memory burden described in [Nielsen Norman Group’s analysis of mistakes](https://www.nngroup.com/articles/user-mistakes/).

A slip should be easy to catch and reverse. Selection, a count-specific confirmation and persistent recovery implement [W3C’s guidance on error prevention](https://www.w3.org/WAI/WCAG22/Understanding/error-prevention-legal-financial-data.html). Showing the original path before restore and refreshing the result follows [Apple’s guidance on undo](https://developer.apple.com/design/human-interface-guidelines/undo-and-redo). The dialog keeps keyboard focus inside while open and announces progress using a [status message](https://www.w3.org/WAI/WCAG22/Understanding/status-messages.html).
