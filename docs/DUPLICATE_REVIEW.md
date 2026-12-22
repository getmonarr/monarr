# Review duplicates and free disk space

Open **Library → All media**, choose **Duplicates** under **All copies**, then choose **Review duplicates** on a poster or table row. Clear other filters first to see every title. A series with 10 episodes and 20 files might have 10 extra copies. Some may need to stay.

1. Compare **Keep** and **To recovery** for each episode or movie. Check both paths. Matching checksums indicate identical recorded content. Different resolutions are versions of the same catalog entry and may look or sound different.
2. Select individual pairs or **Select all eligible** on this page. Nothing starts selected. Choose **Review selection** and check the resolution warning. With a 720p target, Monarr can keep 720p and move 1080p. Choose **Back** to deselect any pair you want to keep intact.
3. Confirm the number of files to move. Monarr checks one file at a time. **Stop after this file** leaves completed moves in recovery. If a check fails or the response is lost, the list refreshes and remaining moves stop. Check recovery before trying again.
4. To undo a move, choose **Restore** beside the original path and confirm **Restore file**. To return later, clear the filters and choose **In recovery**. A title with other duplicates still uses **Review duplicates**.

**Recovery still uses disk space.** The file moves into a private `.monarr-recycle` directory beside its original location. Keep the recovery directory and Monarr database together when backing up. Restore refuses to overwrite a new file or follow a changed path.

## Permanently delete reviewed copies

1. Open **Library → All media → In recovery** and choose **View recovery** or **Review duplicates** on the title. Check that the version marked **Keep** plays as expected, including the audio and subtitles you want.
2. Select the recovery copies you want to erase. You can select all eligible copies on the current page. Nothing is selected by default, and protected files stay out of the selection. For long series, finish or clear your selection before moving to the next page.
3. Choose **Review deletion**. Compare **Keep** and **Delete**, including resolution, size and original path. Only the copies in recovery will be removed. Use **Back** to revise your selection or **Close** to cancel.
4. Acknowledge that deleted files cannot be restored, then choose **Permanently delete** with the file count. This is irreversible. It does not turn on automatic deletion.

Monarr verifies both files against the checksums and identities recorded at the move, compares their tracks again and checks for playback, transfers and protection rules. It removes one file at a time. **Stop after this file** prevents later deletions. A failed check or lost response stops the batch. Review the refreshed list before trying again.

The result counts confirmed deletions and shows their combined file size. Snapshots, shared storage blocks or open files can reduce or delay the increase in available space. Monarr retains the superseded catalog record and deletion history.

An older recovery entry without a record of the kept copy can be restored and reviewed again. If a deletion was interrupted, Monarr blocks further deletion of that entry. **Restore** is available only when Monarr can still verify the recovery file and safely return it to its original location.

## Why a copy can be protected

| What Monarr finds | What happens |
|---|---|
| Different episodes, episode packs or distinct editions | Monarr groups only an exact episode or the same movie edition. Mixed resolution alone says nothing about overlap. |
| More than two files, a named edition, a special, or unclear ownership | Leave the group intact. Review the paths and catalog mappings. |
| Same resolution with different or missing checksums | Keep both. The copies could differ in cut, language or encoding. |
| Torrent ownership, shared original, companion file, missing import evidence, conflicting episode reference or a retention rule | Protect the original. Check **Storage & seeding** for transfer obligations. This workflow cannot detach a torrent. |
| Guardian dry run, locked writes, missing client, or uncertain playback | Compare only. A live move requires Guardian, external qBittorrent and permission to change the library. |

Before moving a file, Monarr rechecks the two file revisions, client ownership, playback, video dimensions, duration and audio/subtitle track metadata. Similar duration and track tags cannot establish that two different encodes contain the same cut. Leave both if uncertain. A review expires after 15 minutes. Each action is bound to its user, file and review and can run once. A move or restore approval cannot authorize permanent deletion.

## Design evidence

The first decision is whether two files serve the same purpose. [Plex’s guidance on versions and editions](https://support.plex.tv/articles/200381043-multi-version-movies/) explains why multiple encodes and cuts can be intentional. Showing both files together reduces the memory burden described in [Nielsen Norman Group’s analysis of mistakes](https://www.nngroup.com/articles/user-mistakes/).

A slip should be easy to catch and reverse. Selection, a count-specific confirmation and persistent recovery implement [W3C’s guidance on error prevention](https://www.w3.org/WAI/WCAG22/Understanding/error-prevention-legal-financial-data.html). Showing the original path before restore and refreshing the result follows [Apple’s guidance on undo](https://developer.apple.com/design/human-interface-guidelines/undo-and-redo). The dialog keeps keyboard focus inside while open and announces progress using a [status message](https://www.w3.org/WAI/WCAG22/Understanding/status-messages.html).
