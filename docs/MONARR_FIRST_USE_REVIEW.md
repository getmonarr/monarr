# Monarr on the first visit

[Documentation](README.md) · [Invited users](#if-someone-invited-you) · [Before you confirm](#before-you-confirm) · [Phone review](#what-changed-on-a-phone) · [Repeat the checks](#how-to-repeat-the-comparison)

## Start with a folder you know

1. From **Home**, choose **Set up Monarr**. If you dismissed the welcome panel, open **Manage** or **More → Manage** on a phone.
2. In **Setup & modules**, choose **Browse my existing library** and check the folder path as Monarr sees it.
3. Open **Library → All Media → Import folders**. Compare the paths and title counts with the folder you chose. Leave automatic downloads off while reviewing the import.
4. Open one imported title. Check the edition and try playback with the account that will use it. If a title is missing, check the [library walkthrough](MONARR_IN_PLAIN_ENGLISH.md) before connecting a downloader.

The screen review below records interface behavior. The [first-time user study](#what-still-needs-a-first-time-user) is still open.

## Walk through the screens

In the administrator view, [Help](../crates/monarr-ui/src/components/modals/help.rs) explains the current page offline. On a phone, choose a section by name. Open **More** for **Discover**, **Swarm Globe** and **Manage**. With a keyboard, open **Find** and choose an action. A late search result keeps the highlighted command in place.

| Where | A first task | What to expect |
|---|---|---|
| Sign-in and Home | Get in and decide where to start | Choose **Admin token** for a new server. For an existing account, use **Password** or **Plex**. For a new invitation, use **Invite**. Home groups stalled transfers by offline client so you can open the affected list. |
| Setup & Modules and Search sources | Connect only what the task needs | Choose a goal. A shortcut shows the requested feature with a way back. Changing connection details invalidates an earlier check. An unsaved connection stays open if you choose VPN settings. |
| All Media, TV Series and Movies | Bring in an existing folder | Choose **Import folders**. Review paths and title counts for all configured folders. Monarr scans again when you confirm. New titles skip automatic downloads unless you opt in. Existing monitoring choices stay intact. |
| Duplicates and Storage & seeding | Find copies and decide what to keep | Review shared files and protected items. An interrupted duplicate removal keeps both paths protected. The check inspects what remains without repeating the deletion. |
| YouTube & Feeds and Collections & Overlays | Follow a feed or organize titles | Review channel or playlist contents and automatic feed downloads. Pick a collection or poster task before changing artwork. |
| Calendar | Find the next release | Use the date and filters. An empty calendar offers a way to clear filters. Automatic conflict resolution explains that it checks the current schedule again. |
| Discover, Requests and Issues | Ask for a title or report a problem | Track requests separately from reported issues. Pending edits preserve specials, notes and unrelated settings. The title and year help distinguish similar requests. If requests are off, an administrator can enable them in **Setup & modules**. The member can then choose **Check again**. |
| Users & invites | Share access with one person | Invites work even with requests off. Each new invitation starts with one use. Review the role before sharing. For Plex, review the names and choose which accounts to create. Nobody starts selected. The import does not sign anyone in. |
| Transfers and History & Blocklist | Check a stalled transfer | Choose the client and inspect the action before applying it. Switching clients with an unfinished category asks what to do. After a conflict the draft stays visible. History shows earlier attempts. |
| Wanted & Subtitles and Cross-Seed | Find missing files or reuse existing ones | Missing files, upgrades and subtitles have different actions. Review potential matches and folders before sharing an existing download elsewhere. |
| Mycelium and Swarm Globe | Understand what would be shared | Mycelium separates joining, sharing and account actions. The globe looks for cities on your device first. Choosing **Search online with OpenStreetMap** sends the query immediately. Private connections count toward the total. Their locations stay off the map. Mycelium needs a configuration change and restart. Keep it off in production pending [release review](design/monarr-swarm-handoff.md). |
| Seeding protection and Automation & IRC | Protect seeding or automate a task | Review one rule at a time. If the affected titles change, you need to review them again. New IRC connections can be saved paused. |
| Plex Server | Connect a server | Start with the connection method. A saved address can still be offline. Existing library information remains useful offline. |
| Live TV Now Playing, Channels and Sources & Clients | Add a provider and connect a player | Start with **Sources & Clients**. Connect your provider, choose channels and issue a separate link for each player. Save its credentials when they appear. You can revoke access without deleting the player record. |
| Live TV Guide, Live TV DVR and Live TV On Demand | Watch now or record later | The guide schedules a recording for the time shown. Stopping, cancelling and deleting a recording have distinct consequences. On-demand choices distinguish playing from saving. |
| Media preferences | Choose quality, languages and file names | Edit the relevant rules and preview a full file name. New import lists start paused. Scheduled sync can automatically add titles. |
| Secrets Vault and Notifications | Save a credential or test an alert | The Vault warns if a replacement sign-in token lasts only until restart. A new notification channel starts paused and can be tested before automatic alerts begin. |
| Migration and System & MCP | Bring over settings or check the server | Preview an import separately from switching live services. Health, configuration, assistant access and diagnostics have separate entry points. |

### If someone invited you

Start in **Discover**. Choose a title for details. An account with **Browse only** can look around. Ask the server owner for permission to request titles. If you have request access, a series can be requested one season at a time. Choose **My Requests** to check progress. A manager sees **All Requests** and can review pending requests. A decline reason may appear in notifications. Leave out private details.

Read **Progress** before looking for a title in the library. **Pending approval** needs a decision. **Approved** with **In queue** means you still need to wait. **Available** means Monarr has found the media. A signed-in Seerr client uses the same account permissions and request limits as the portal.

**Personal Suggestions** starts off. If you opt in, marking one of your available requests **Watched** helps Monarr suggest similar genres. A manager can mark only their own titles. Open **Turn off suggestions** to read what will be cleared. If suggestions are unavailable, open **Personal suggestions & privacy** instead. Opening either section makes no changes. **Disable & Clear Data** clears your suggestion choices and keeps your requests. If the result is unclear, refresh before trying again.

### If Live TV takes time to open

Wait for the list you chose. A provider with no channels needs setup. A list that failed to load needs **Retry**. If the live counts are unavailable while you’re editing, leave the page open and choose **Refresh** to keep your draft.

### Where an on-demand title goes

Open a movie and choose **Watch Now** to play it. **Download to Browser** saves a copy on this device. **Save to Server Library** saves it on the machine that runs Monarr.

For a series, choose a season. Each episode has **Watch** and **Download to Browser**. Use **Save to Library** for one missing episode or **Save Season to Library** for all missing episodes. The number in parentheses tells you how many will be saved. Clear the episode search to see the season option. Open **Server downloads** to check progress.

If that list won’t load, use **Retry** before saving again. **Remove entry** removes only the list item. **Delete file & entry** also deletes the saved copy from the server. If a download stopped while Monarr was putting the file in your library, check that the destination drive is connected and writable. Retry can finish moving a complete file without downloading it again.

## Before you confirm

* **Quality profiles** start with **Delete only if unused** when a replacement is available. If titles or collections still use the profile, choose a replacement to move them or cancel. Changing the replacement clears your confirmation. If you have no alternative, create another profile of the same type first.
* **Subtitle files** have separate actions. Open **Subtitles** on a title, choose a video or episode and expand the matching **Manage** row. Built-in tracks and files managed outside Monarr have no edit buttons. **Adjust timing** rewrites that subtitle. A queued job still has to run. **Delete file** permanently removes the separate file. A new upload leaves an existing file at the same path intact. Monarr saves a fingerprint of a new upload. Keep your own copy if you may need to restore it. If that file changes on disk, use a separate editor for the changed file or restore the original to use Monarr’s controls. Refreshing alone cannot approve a replacement. For older tracks without a saved fingerprint, a timing job can only check for changes since it was queued. [Duplicate cleanup](DUPLICATE_REVIEW.md#delete-replaced-files-across-the-library) keeps an original video if it cannot verify a subtitle that would be deleted.
* **Block download** skips that result from that provider during automatic searches for this video. The current subtitle stays on disk. Use **Allow download** in the title or in **Activity → Wanted & Subtitles → Subtitles → Blocked subtitles** to reverse the choice. This does not start a download. The list shows up to 200 recent blocks. Uploaded and locally generated tracks have no corresponding provider download to block.
* **Assistant reports** can describe a diagnosis, a change on a local branch or a pull request. Read the changes before deciding. Retrying a failed check can close its pull request, even if the new investigation cannot start. A merge can delete the source branch. Check GitHub if a result is unconfirmed. A push between the final check and a close can still change the pull request. Deployment is separate.
* **Transfer removal** offers **Keep all files on disk** and, when supported, **Move unshared files to .RecycleBin**. Moved files still use space. The result distinguishes confirmed moves, permanent deletions and outcomes the client could not confirm.

## Access and shared changes

* Choose **Hide info** before sharing your screen. Private mode masks names and media titles and turns off copying in Monarr. Map pins can still reveal locations. Check what’s visible before you share.
* In Private mode, **Requests**, **Issues** and **Users & invites** show counts in place of personal details and buttons. Choose **Show info** when it’s safe to return to the list or continue a draft. Review removal again if you hid the details before confirming. Hiding a screen does not cancel work already sent to the server.
* On a new **native installation**, interrupted setup can resume with the same token until an administrator has a working way in. A retired token file stays retired. Native setup won’t adopt an unrelated file on an installation with accounts. **Docker** saves its generated token in the configuration. It keeps working until changed. If Docker recreates a missing configuration with the default settings, it can reuse an existing `bootstrap.token`. Keep both files private. [How to recover access and rotate tokens](OPERATIONS.md#keeping-a-replacement-sign-in-token).
* A new **invitation link** keeps its code in the URL fragment so normal HTTP requests omit it. Opening the link removes the code from the address bar. An already signed-in visitor sees guidance instead of consuming it. Treat the original link as a credential. Older query links still work and can appear in request logs.
* **Usernames** and email addresses share the sign-in field. Monarr prevents new conflicts across the two. Existing conflicts are left for administrators to resolve with a unique email. The Plex importer rechecks the list before creating the accounts you chose. Older tools calling the bulk import API can still create every eligible account and can report partial results.
* To catch **concurrent changes**, Monarr checks a category against the latest client response before editing. A separate application can still change qBittorrent between the read and the write. Reload if the client and Monarr disagree.
* If the outcome of an import, cleanup or recording is unclear, inspect the current state before starting another action. See the [reliability review](MONARR_RELIABILITY_PLAN.md) for what each operation can prove.

## What changed on a phone

At **390 × 844**, sign-in and the 35 main administrator pages showed **40% fewer controls** in total, down from 1,038 to 626. The earlier version put 147 controls past a left or right edge on 31 pages, including tabs that required swiping. In the updated captures none were more than two pixels past either edge. At **1366 × 900**, the count went from 1,111 to 944.

33 pages expose fewer controls on a phone. Two pages gained one control each. Sign-in adds **Where do I find my token?** and Discover separates **Watchlist and requests** from **Add directly to library**. Calendar keeps the dates directly available.

| Page or section | Controls before | Controls after | Page height before | Page height after |
|---|---:|---:|---:|---:|
| Calendar | 54 | 54 | 1,091 px | 979 px |
| Live TV players | 42 | 25 | 2,750 px | 1,475 px |
| Plex | 34 | 13 | 2,570 px | 844 px |
| Setup | 37 | 26 | 2,478 px | 1,893 px |
| Notifications | 48 | 14 | 2,529 px | 844 px |
| System | 46 | 18 | 5,160 px | 1,097 px |
| File naming | 74 | 31 | 2,505 px | 1,530 px |
| Subtitles | 63 | 27 | 3,424 px | 1,491 px |
| Release rules | 105 | 22 | 4,842 px | 844 px |

The counts include buttons, fields and links farther down the page. Shared navigation counts again on each page. A closed section counts once, with its extra settings one step away. Safety warnings and unfinished work should stay visible.

<details>
<summary>See the phone and desktop counts for each page</summary>

The [page titles and addresses](../crates/monarr-ui/src/state.rs) match this revision. Both columns show the number of controls before and after the changes.

| Page | Address | Phone | Desktop |
|---|---|---:|---:|
| Sign in | Before the requested page | 8 → 9 | 8 → 9 |
| Home | `/overview` | 19 → 16 | 21 → 18 |
| Library · TV Series | `/library/tv` | 19 → 13 | 21 → 21 |
| Library · Movies | `/library/movies` | 19 → 13 | 21 → 21 |
| Library · Duplicates | `/library/duplicates` | 19 → 14 | 21 → 22 |
| Library · Storage & seeding | `/library/storage` | 24 → 16 | 26 → 24 |
| Library · YouTube & Feeds | `/library/youtube` | 39 → 22 | 41 → 30 |
| Library · All Media | `/library/all` | 19 → 13 | 21 → 21 |
| Library · Collections & Overlays | `/library/collections` | 26 → 21 | 28 → 29 |
| Calendar | `/library/schedule` | 54 → 54 | 56 → 56 |
| Discover | `/requests` | 14 → 15 | 16 → 17 |
| Activity · Requests | `/requests/list` | 22 → 12 | 24 → 20 |
| Activity · Issues | `/requests/issues` | 20 → 14 | 22 → 22 |
| Manage · Users & invites | `/requests/users` | 22 → 17 | 24 → 24 |
| Activity · Transfers | `/pipeline/transfers` | 19 → 14 | 21 → 22 |
| Activity · Wanted & Subtitles | `/pipeline/wanted` | 29 → 17 | 31 → 25 |
| Activity · Cross-Seed | `/pipeline/crossseed` | 21 → 17 | 23 → 25 |
| Activity · History & Blocklist | `/pipeline/history` | 23 → 13 | 25 → 21 |
| Activity · Mycelium | `/pipeline/swarm` | 17 → 12 | 19 → 21 |
| Swarm Globe | `/globe` | 35 → 18 | 37 → 26 |
| Manage · Seeding protection | `/ops/guardian` | 31 → 20 | 33 → 27 |
| Manage · Automation & IRC | `/ops/automation` | 32 → 18 | 34 → 25 |
| Manage · Plex Server | `/ops/plex` | 34 → 13 | 36 → 20 |
| Manage · Live TV Now Playing | `/ops/livetv` | 26 → 14 | 28 → 26 |
| Manage · Live TV Channels | `/ops/livetv/studio` | 32 → 15 | 34 → 27 |
| Manage · Live TV Guide | `/ops/livetv/guide` | 32 → 14 | 34 → 26 |
| Manage · Live TV DVR | `/ops/livetv/dvr` | 30 → 15 | 32 → 27 |
| Manage · Live TV On Demand | `/ops/livetv/vod` | 37 → 15 | 42 → 27 |
| Manage · Live TV Sources & Clients | `/ops/livetv/endpoints` | 42 → 25 | 44 → 37 |
| Manage · Search sources | `/settings/indexers` | 28 → 14 | 30 → 27 |
| Manage · Media preferences | `/settings/profiles` | 45 → 27 | 47 → 40 |
| Manage · Secrets Vault | `/settings/vault` | 39 → 21 | 41 → 34 |
| Manage · Setup & Modules | `/settings/setup` | 37 → 26 | 39 → 39 |
| Manage · Notifications | `/settings/notifications` | 48 → 14 | 50 → 27 |
| Manage · Migration | `/settings/transition` | 31 → 17 | 33 → 30 |
| Manage · System & MCP | `/settings/system` | 46 → 18 | 48 → 31 |

These six sections are inside **Media preferences**. The first, Quality profiles, is also the starting view of the page. Only the starting view contributes to the totals above.

| Section | Phone | Desktop |
|---|---:|---:|
| Quality profiles | 45 → 27 | 47 → 40 |
| Subtitles | 63 → 27 | 65 → 40 |
| File naming | 74 → 31 | 76 → 44 |
| Release rules | 105 → 22 | 107 → 35 |
| Custom formats | 51 → 21 | 53 → 34 |
| Import lists | 46 → 25 | 48 → 38 |

</details>

## How to repeat the comparison

Headless desktop Chrome used the same Monarr executable and empty configuration with the interface files from `aa3a136` and `c26f9b5`. Two window sizes produced **84 captures per version**. We retook Transfers in both versions after the empty queue appeared. The first desktop count missed two actions while the client list loaded. Disabled controls and tabs in scrolling strips count. A control more than two pixels past either side counts as outside. This checks horizontal fit. It cannot tell us whether another element covered a control, whether a thumb could tap it or how quickly a person understood the choice.

We repeated all 84 views after the household account changes. During one slow desktop load the Channels editor appeared briefly with seven extra controls. We fixed the loading states and recaptured all six Live TV pages at both widths. These checks delayed one list, returned an incomplete response or simulated a service outage, then retried against the local server. The channel name and provider draft survived failed refreshes. If profiles could not load, Monarr held back the control to issue a player token. All 84 settled control counts matched the table above.

The new screens add some download cost. The compressed startup files grew from 1,077,178 to 1,170,565 bytes (8.7%) in the comparison. After the later account, cleanup, Live TV and privacy changes, the total reached 1,178,683 bytes (9.4% above the original). The [bundle check](../scripts/build_ui_wasm.sh) allows 2,097,152 bytes. Extra views such as the globe load separately. These byte counts do not measure startup time.

Use this revision’s [launcher](../scripts/verify_catalog_ui.py) and [survey](../scripts/verify_first_use_ui.cjs) for both builds. The earlier revision lacks `--first-use`. The launcher starts a separate server with test credentials. Use a full build with Subtitles, Node with `playwright-core` and a local Chrome or Chromium executable. Set `NODE_PATH` if Node needs it to find the package.

```sh
shots="$(mktemp -d)"
CHROME_BIN="/path/to/chrome" MONARR_SHOT_DIR="$shots" \
  python3 scripts/verify_catalog_ui.py --first-use --binary /path/to/monarr
```

The directory contains viewport screenshots and `first-use.json`. To compare two interfaces on the same server, use the same binary and add `--assets /path/to/crates/monarr-web/src/ui/dist` from each checkout. Use separate output directories for each version. The heights include content below the fold. Populated libraries and permissions can change the layout.

Use `--vod` in place of `--first-use` to exercise a populated On Demand catalog with simulated provider replies. This catches problems an empty screen cannot show. A poster fallback could cover the Save button even when everything fit inside the window. A Watch button could announce a title after **Hide info**. The [On Demand check](../scripts/verify_vod_ui.cjs) tests these controls directly and includes a delayed queue, repeated episode listings and a retry returning a failed job.

A separate 360-pixel Chrome touch simulation followed Home through Setup and Library. With an example folder response, both attempts sent a preview only. Canceling with automatic downloads checked and reopening the preview left that box unchecked. Other targeted exercises used disposable records and simulated responses for external services. A production rehearsal still needs real integrations and a rollback plan.

Separate Chrome checks used local viewer, requester and manager accounts at phone and desktop sizes. The viewer could browse without a request form. The manager saw the **Watched** action only on their own available title, even with matching names in simulated rows. Reviewing suggestion settings sent no changes. A contradictory opt-out reply produced a warning. A confirmed retry cleared it. After opting out in another disposable profile, the saved consent, watch history for suggestions and dismissed items were absent from the database.

With names hidden, the [activity check](../scripts/verify_activity_ui.cjs) could no longer open transfer removal or send an issue report. Restoring the normal view brought back the report draft. In separate checks, a hidden player could not be revoked, and hiding details closed a pending confirmation. With three sample profiles, the first deletion sent no replacement. An explicit selection sent only the chosen profile. Changing destinations cleared the acknowledgement.

## What still needs a first-time user

Ask a first-time administrator to import a folder without enabling downloads, find the reason a title is missing, and invite one person with the intended permissions. Then ask that person to sign in and request a title. Before each confirmation, ask what they think will happen. Record mismatches, backtracks and the time to find the next action. This study has yet to run.
