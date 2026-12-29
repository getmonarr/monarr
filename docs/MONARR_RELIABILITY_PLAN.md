# Monarr reliability and usability review

[Documentation](README.md) · [Plain English guide](MONARR_IN_PLAIN_ENGLISH.md) · [Verification record](#verification-record) · [Release and rollout](#release-and-rollout)

**Production rollout remains on hold.** Keep Swarm disabled in production. This review covers local merge `dbc4939` of `0c9114b` and `b968556`, plus follow-up changes.

| Symptom | Where to start |
| --- | --- |
| A removal stopped partway through | [Check which copy survived](DUPLICATE_REVIEW.md#if-cleanup-was-interrupted) before another deletion. |
| A finished download never appeared | [Follow one episode](#follow-one-episode) from the client to the catalog and [recover the download](#recovering-an-on-demand-download). |
| An upgrade is waiting for work to finish | [Stop safely](#stopping-before-an-upgrade), then check the [release pair](../scripts/release/README.md#choose-the-release-pair). |

**First priority** is knowing what actually happened to a file. Interrupted cleanup now blocks another deletion of the affected pair until the outcome is known. A stale report about disk space is inconvenient. A confident but wrong answer about which copy survived can prompt another irreversible action.

**How to read the evidence.** The results below apply to the local builds described in each check. Open findings describe possible outcomes traced through source, unless a specific check is named. They are not reports of production incidents. Timing and usability targets below are proposed acceptance criteria. There has been no production traffic study or user study.

## Follow one episode

| User's question | Where the answer comes from | What can disagree |
|---|---|---|
| Can I do this here? | [Build profiles](../bin/monarr/Cargo.toml), [startup](../bin/monarr/src/runtime/bootstrap.rs), [module descriptions](../crates/monarr-arr/src/lib.rs) | A compiled module can be disabled. An enabled module can be offline. A reachable service can be read-only. |
| Did Monarr really look? | [Unified search](../bin/monarr/src/runtime/control_buckets_search.rs), [Find & Add](../crates/monarr-ui/src/components/modals.rs), [wanted selection](../crates/monarr-media/src/wanted_search.rs), [scoring](../crates/monarr-scoring/src/lib.rs) | Finding a title, finding releases and accepting a release under a quality profile are separate steps. An HTTP success can contain failed sources. |
| Did the download start? | [Submission](../crates/monarr-clients/src/submission.rs), [qBittorrent sync](../crates/monarr-clients/src/qbit_sync.rs), [recovery claims](../crates/monarr-db/src/transfer_recovery.rs) | The client may accept an add and lose the reply. A matching name or hash alone cannot establish which client and attempt own it. |
| Can I watch it? | [Completion and import](../crates/monarr-media/src/lib.rs), [storage](../crates/monarr-storage/src/lib.rs), [import effects](../crates/monarr-db/src/import_effects.rs) | Downloaded pieces, a verified file, a published library path, a playable item and a delivered notification have different evidence. |
| Can I safely remove it? | [Fleet inventory](../crates/monarr-clients/src/safe_remove.rs), [review](../bin/monarr/src/runtime/library_storage/cleanup.rs), [Guardian](../crates/monarr-guardian/src/withdrawal/local/reviewed.rs), [accounting](../crates/monarr-guardian/src/withdrawal/accounting.rs) | Removing a transfer, unlinking a name and recovering physical space are distinct. Other episodes can depend on a single pack. A failed database commit cannot restore a removed name. |

Use one disposable episode and an isolated, writable client for the first end-to-end acceptance run. Start with [the TV guide](TV_WITH_QBITTORRENT.md). Capture the selected release, attempt, client instance, imported path and seeding state. Restart after acceptance but before import, then review removal without executing it. Require one submission, one library entry, the expected file identity and a preview that matches the client. Keep a single writer for this library.

## Changed on local main

| Before | Change and measurable result | Remaining limit |
|---|---|---|
| Nine setup areas looked equally necessary. A saved client could look ready. | [Setup](../crates/monarr-ui/src/views/settings_setup/goals.rs) now chooses checks for five goals. Browsing an existing library needs one folder check. Transmission can satisfy the downloader check on its own. Staging and sharing have separate requirements. | Readable folders and a reachable client do not prove the entire import path works. |
| A source outage could look like no matches. Hidden titles could remain in a bulk edit. | [Search](../crates/monarr-ui/src/components/modals.rs) separates unavailable, partial and empty results. [Mass Edit](../crates/monarr-ui/src/views/library/series_views.rs) uses the same filter as the list. Reducing 12 selected titles to one and then zero yields one and then zero eligible IDs. | Select all includes matching titles on other pages. The review gives a separate count for hidden, excluded selections. |
| A Mycelium-only user saw unrelated inputs. Home could promote removal immediately after requesting peers. | [Transfers](../crates/monarr-ui/src/views/pipeline.rs) offers a torrent file and explains staging offline. [Home](../crates/monarr-ui/src/views/overview/attention.rs) offers peer and tracker inspection after sending. Removal is under **More actions**. [Mycelium](../crates/monarr-ui/src/bin/monarr-swarm/main.rs) ignores superseded previews and duplicate confirmation. | Transfer filters and scroll position can return. Destructive selections and open confirmations are deliberately transient. |
| A saved review could be displayed using paths from an earlier scan. A worker encountering a blocker could release a slot while another was still deleting. | [Review and execution](../bin/monarr/src/runtime/library_storage/cleanup.rs) return the exact actionable rows. [The dialog](../crates/monarr-ui/src/views/ops/cleanup.rs) requires all paths, submits only those IDs, counts subtitle files and explains seeding effects. The slot stays occupied until all workers finish. Stop prevents new admission. | Already admitted work can finish. A client detach may precede a later failed check. There is no safe promise that a stopped job changed nothing. |
| Equal resolution and audio languages could still hide a lost commentary or caption track. | [Guardian](../crates/monarr-guardian/src/withdrawal_proof.rs) reuses manual review's track counts by type, language and role for same-resolution TV cleanup. The regression exercised extra commentary, hearing-impaired subtitles and a repeated audio track. Both files survived each mismatch. | This compares metadata. Equally labelled tracks can differ in content. Off-target cleanup follows its own rules. |
| A nonempty backup with the right schema pair was reused even after a restore and further edits. | [Database open](../crates/monarr-db/src/schema.rs) stages a fresh snapshot, checks integrity and version, syncs and replaces it. A third upgrade retains two published snapshots for that pair. The restoration fixture sees the later edit and keeps the prior image. | Repeated publication requires hardlinks and enough space for staging. Follow [operations](OPERATIONS.md) for archival and rollback. This covers the main database, not a complete site backup. |
| Complete piece counts could advertise missing or malformed finished files. Connection history could appear as current seeders. | [Backend](../crates/monarr-swarm/src/backend.rs) and [transport](../crates/monarr-swarm/src/peer_transport.rs) check finished file lengths and available file roots on Resume and Recheck. A pieces-only fixture and a trailing byte failed, and restoring the correct file allowed seeding. Empty peer lists get bounded retries and an actionable error. [Status](../crates/monarr-swarm/src/control.rs) counts active sessions. | Sessions are not unique people or a count of seeders. File repair requires saved pieces, free space and explicit confirmation. |

## Work in priority order

### 1. Reconcile interrupted deletion before further cleanup · implemented on local main

**Evidence.** [Reviewed removal](../crates/monarr-guardian/src/withdrawal/local/reviewed.rs) records a pending receipt before the final inventory check. The code then mutates the catalog, calls [physical removal](../crates/monarr-storage/src/superseded.rs) and commits SQLite. A pending receipt could mean the check failed before unlink, the process stopped after unlink, or only some sidecars disappeared. [Totals](../crates/monarr-guardian/src/withdrawal/accounting.rs) correctly skip uncommitted receipts but cannot resolve the outcome.

**Implemented.** [Reconciliation](../crates/monarr-guardian/src/withdrawal/local/reviewed/interrupted.rs) records a unique operation, the reviewed catalog revision and both file identities, the library root and direct directory identities, the download name and individual subtitle identities. [Descriptor-based name checks](../crates/monarr-storage/src/superseded.rs) distinguish a missing leaf from a changed, unmounted or symlinked parent. [Migration 79](../crates/monarr-db/migrations/0079_pending_reviewed_cleanup.sql) adds a partial index. [Migration 80](../crates/monarr-db/migrations/0080_unresolved_cleanup_records.sql) includes missing and unrecognized states. Only a confirmed final state releases the hold. A pending attempt protects both IDs from another review, archiving and automatic recycling, including a later upgrade that would remove the intended survivor.

The server checks at startup and on explicit **Check files again**. Operators can defer just the startup check with `serve --defer-cleanup-recovery`. Both paths obey write and playback gates. A matching surviving original closes as retained. A missing original requires the matching catalog revision, a verified replacement and absence of the download name. Recovery changes catalog rows and the receipt together, forgets only confirmed missing subtitle tracks and leaves every file untouched. Changed evidence and older pending rows stay on hold. A warning describes the failed step for that operation. The panel groups affected files by next action, hides paths in privacy mode and reports previously detached transfers separately from remaining download files. [Operator steps](DUPLICATE_REVIEW.md#if-cleanup-was-interrupted) explain what to check.

An injected interruption after unlinking a video and one subtitle left another subtitle in place. Two real database reopens produced one retirement and one subtitle history row. Missing folders, symlink substitution, a reused name, playback and changed replacement contents all prevented repair. An interruption before unlink kept the original and recorded zero removed bytes. A second attempt targeting the protected copy was blocked, while a different episode remained reviewable.

A damaged record could break the entire report or silently disappear if its state was missing. Each batch of up to 16 pairs now reads the unresolved IDs once. A write transaction checks again before recording each new intent. When a damaged record cannot identify the protected pair, Monarr skips the library and client scans and pauses duplicate removal. Three damaged records alongside a valid one yielded three holds, one verified original, zero client removals and no further change on a second check.

A separate disposable version 76 database contained a damaged record and an older pending record. After the upgrade to 80, the first launch with `MONARR_DEFER_CLEANUP_RECOVERY=true` waited for an authenticated check. The next launch checked automatically. The two records stayed byte-for-byte identical, the hidden path never appeared in the response and no removal candidates were offered.

**Subtitle protection during removal.** A size and modification time can both survive an edit. [Guardian](../crates/monarr-guardian/src/withdrawal/local/reviewed/subtitles.rs) now requires a valid recorded checksum for each separate subtitle it will remove and each separate subtitle it relies on as a replacement. A matching embedded track can provide coverage independently. [Storage](../crates/monarr-storage/src/publication.rs) checks the bytes, binds the open file to its directory and identity and watches for changes while Monarr waits on the client. Where a reliable watch is unavailable it reads the file again. Monarr rechecks the full set before removing the video, then the specific pair before removing each subtitle. This protection applies to the reviewed cleanup path. Keep a backup and use a single writer.

A [disposable library check](../crates/monarr-guardian/src/withdrawal/local/reviewed/tests.rs) changed a subtitle during the actual retirement transaction and restored its modification time. Changing the replacement subtitle before the first removal preserved both videos. Changing the second original subtitle after the first was removed preserved the edited file through recovery. Both cases kept the file length unchanged. A separate [storage check](../crates/monarr-storage/src/publication.rs) exercised the fallback without a file watch and confirmed that restoring the old contents cannot revive a failed check.

### 2. One saved settings revision · implemented on local main

[Settings saves](../bin/monarr/src/runtime/control_core.rs) previously published settings, changed a password and attempted module changes in separate steps. A failed route or second write could leave them inconsistent. Bulk saves, individual module switches, setup imports and Racer’s listen-only switch now use the same serialized path. [Client preparation](../crates/monarr-clients/src/lib.rs) validates the entire fleet before updating even a reused client. One SQLite transaction stores the existing overlay, module selection, sealed credential or clear, Plex snapshot and Racer hold. The format stays compatible with the existing reader.

A rejected candidate never changes a live engine. After commit, a dropped task or unexpected registry failure fences edits. **Settings need recovery** tells the operator to restart Monarr. Startup reads the saved revision and stops on an unreadable overlay. A database trigger rejected a mixed client, password, module, Plex and Racer save. The prior route and credential still worked after reopening. A second check stopped publication after commit, observed the recovery flag and confirmed that reopening restored the new settings and accepted edits.

[Swarm](../bin/monarr/src/runtime/bootstrap.rs) reads `swarm = true` or `false` under `[modules]` in `monarr.toml` at startup. A previous live switch can no longer override the file. The console says **Restart required** and the API rejects live changes. Automatic publication stays opt-in. The listener skips missed imports and checks policy on each new one.

### 3. Import recovery without the fleet delay · implemented on local main

[Recovery](../crates/monarr-media/src/recovery.rs) now separates known clients and native jobs from unconfirmed submissions and legacy downloads **before** the 32-row limit. A single background sweep reads four jobs at a time in each group and takes the next full page immediately. Each sweep keeps its original deadline. A retry can bypass backoff once, and failures move to a later sweep. The fleet check reads up to four clients together and discards partial results. A slow or replaced client cannot grant permission to import an ambiguous download.

[Client inspection](../crates/monarr-media/src/lib.rs) runs outside the publication lock. Publication rechecks the route, current attempt, operator changes and database lease. Native Usenet obtains a 90-second reservation with the binding and releases it with the first checkpoint. The ordinary and forced recovery paths both respect it. If the producer disappears, the next worker can check the job after expiry. Recovery never repeats submission.

In a local file-backed debug fixture, **1,024** due rows were each claimed and deferred once in **343 ms**. Previously, periodic wakeups alone separated the first and last page starts by 930 seconds. The fixture measures scheduling and database writes, excluding real client or disk transfer time. A stalled client withheld its reply until a second client's verified episode was present in the library. The unconfirmed receipt stayed unresolved. Both orders of the event and receipt race produced one publication. Page depth, oldest due age, lock wait and failed client count are available in tracing without file names.

### 4. Retry confirmed notification refusals after restart · implemented on local main

[Migration 77](../crates/monarr-db/migrations/0077_notification_retry_deadlines.sql) adds the next eligible time and last attempt time. [Delivery](../crates/monarr-arr/src/ops/notifiarr.rs) uses the same receipt ID and a monotonically increasing attempt number. The send claim checks the current attempt, exact deadline and confirmed 429 or 503 before marking a retry in progress. A lost reply or a legacy retry without that evidence stays uncertain. Reopening never replays arbitrary one-off messages. Durable import and availability notifications rebuild their destinations from current settings.

The import worker releases its slot during backoff. Confirmation checks [filter automatic candidates before taking 32](../crates/monarr-db/src/import_effects.rs). Manual holds remain available for inspection. **Settings → Notifications → Recent deliveries** shows the latest 12 outcomes, how many need checking and the scheduled local time. It omits message bodies, destinations and raw errors.

The file-backed restart check recorded no second request before the deadline, one afterward and one accepted message. A stale completion could not replace that result. A separate fixture resolved a receipt behind 32 manual holds. A version 76 upgrade preserved a confirmed delivery and held the old retry for review.

### 5. Make transfer progress and recovery trustworthy · implemented locally

[Mycelium file progress](../crates/monarr-swarm/src/backend/files.rs) counts the verified bytes inside each file, including pieces that cross file boundaries and bytes consumed by padding. The two equal files now show 100% and 0% in the first-piece-only fixture. If an old partial transfer has no usable map, Monarr shows torrent progress and asks for a recheck. The display limit stays at 1,000. A separate safety inventory checks every path and length under the seed folder. A fixture included file 1,001 and rejected a traversal there. A mixed-client fixture held the entire review and identified the unavailable Transmission instance.

**Transfers → Mycelium → File repairs** offers an administrator a local rebuild when a stopped transfer reports every piece and has saved parts. The preview checks piece lengths, destination and free space. [Assembly](../crates/monarr-swarm/src/peer_transport/assembly.rs) rechecks the pieces, stages files on the same filesystem, verifies the output, reuses byte-identical files and installs missing files without replacing a name. A conflict leaves the existing file and pieces untouched. A stopped multi-file publish can leave a verified prefix in place. Reopening can reuse it. Manual repair keeps sharing paused.

[Swarm database version 5](../crates/monarr-swarm/src/db.rs) assigns each transfer a generation and [records repair outcomes](../crates/monarr-swarm/src/backend/repairs.rs). Reopening reads the receipt. Replaying an old request returns the same operation. Pause, Remove and restart invalidate older work. A file-backed test preserved an interrupted receipt through reopen. A transfer fixture checked a collision, successful recovery, repeated request and explicit Resume. Two loopback checks covered automatic assembly and pausing a stalled download.

**Limits.** Rebuilding needs readable saved pieces, temporary space for the full output and a filesystem supporting hard links. A hard stop can leave a private staging directory. Monarr does not automatically purge unidentified leftovers. If free space cannot be measured, the preview holds the repair. Receipts here cover rebuilds only.

### 6. Make the interface understandable under load · implemented locally

[The first-visit review](MONARR_FIRST_USE_REVIEW.md) maps all 35 destinations, sign-in and six preference sections. It includes a repeatable comparison at phone and desktop widths. The older checks below cover specific workflows at the revisions indicated.

A person's first question is usually “What do I do next?” Give each task one primary action. Put evidence beside that action when it changes the decision. Put optional settings, raw reports and technical detail behind a named disclosure. Keep unresolved risks visible even when details are collapsed.

| Surface | What changed | What to check in use |
|---|---|---|
| Home and navigation | A single offline client with 30 affected transfers produces one issue that opens the filtered list. The count is calculated before the visible row limit. The interface remembers the last filter and scroll position. | Returning from a dialog by keyboard restores the original control, even when a refresh collapsed its menu. |
| Setup and settings | Choose to browse, monitor, download, stage a private transfer or share. Connection, source, metadata and folder checks depend on the goal. A saved URL alone cannot pass. | Check Transmission alone, read-only credentials and unreachable folders. Only a task that needs an unavailable service should be blocked. |
| Search, requests and schedule | **Add to library**, **Add and monitor** and **Download now** describe different outcomes. The choice to allow automatic downloads and incomplete source results are explicit. | Ask what starts now, what can happen later and which sources replied. |
| Library | Bulk review binds the exact selection, filter, ordering and revision. Changing scope cancels the pending review. Monitoring changes use a single transaction across media types. TV preferences and tags have separate controls. | Cross a page boundary, filter to a single title and confirm that excluded titles are unchanged. |
| Transfers and Mycelium | The add form names the destination and starting state. A peer request has a five-minute cooldown. **Status & repairs** keeps technical diagnostics collapsed. Voucher checks replace new redemption while a result is pending. Review shows the cost and consequences without echoing signed documents or tokens. | A lost repair reply prompts a receipt lookup. The member sees submission or withdrawal only for eligible releases. Verify paused, waiting, blocked and ready states independently. |
| Cleanup and Guardian | Show the survivor, removals, subtitle count and shared episode effects. Logical file sizes are separate from known reclaimable space. Repeated or conflicting paths cannot pass the review. | A user should be able to name the surviving copy and the seeding consequence before confirming. |
| Playback, reading and maintenance | **Resume**, **Start over** and **Play live** are separate. Closing saves progress in order, and reopening waits for pending writes. Maintenance names up to three fresh Plex viewers where allowed and omits private titles. | Verify a quick close and reopen, a restart at page one, and a maintenance hold when playback is paused or its status is stale. |
| Permissions and privacy | Read-only notices explain blocked actions. Privacy mode masks sensitive text on hover and hides it from the accessibility tree. It suppresses copy and cut. Diagnostics use route patterns, response classes and locations in source files. | The mask helps when sharing a screen. It cannot protect against someone with access to browser memory, developer tools or the account. |

**Measure comprehension.** Use the same small fake library for the prior and candidate interfaces. Counterbalance task order. Ask five unfamiliar users to connect a client, find a show during a partial outage, recover a stalled download, edit one filtered title and review a deletion. Before confirmation have them name the target, expected change and how to cancel. Record independent completion, wrong first click, requests for help, time to a safe result and unexpected side effects. Use the same prompts for keyboard-only navigation and a 390-pixel viewport. Test focus return, announced status and readable wrapping with long names. No background tracking or real deletion is needed.

**Acceptance target.** At least four of five finish each ordinary task unaided, all five identify the surviving copy and seeding consequence, and zero hidden targets change. Compare median time and wrong first clicks with the previous interface. Report the actual counts. Five observations can expose confusion but cannot establish a population-wide success rate. Revise the earliest misunderstood step before adding more explanation.

### 7. Bound the work behind each screen · implemented locally

[Migration 78](../crates/monarr-db/migrations/0078_catalog_revision.sql) adds a database identity and revision. Transactional triggers track changes that affect the catalog. The runtime adds an enabled-module mask. [Read caches](../crates/monarr-web/src/cache.rs) refresh on a changed stamp. Thirty unchanged cleanup polls reused one snapshot. A change that finished with the screen closed caused one fetch by the next reader. A no-op and a rollback kept the same revision.

[The Library endpoint](../crates/monarr-web/src/handlers_media/window.rs) keeps the original unpaged contract. `?index=true` returns the fields needed for filtering, the revision and a cursor. Matching rows have stable ordering with an ID tie-breaker. `?cursor=first&limit=60` starts sequential access. Supplying the index cursor and up to 60 distinct `positions` retrieves one page in the requested order. The server rechecks visibility and rejects stale requests with HTTP 409.

[The browser](../crates/monarr-ui/src/views/library/paging.rs) renders one page, verifies the order and ignores superseded replies. Letter jumps, filtering and selection cover all matches. Initial artwork and quality detail are limited to the page. A quality filter or quality sort loads the wider summary only on demand.

| Synthetic titles | Full JSON | Index plus first page | First 60 cards in Chrome | Filter to one title | Elements under catalog |
|---|---:|---:|---:|---:|---:|
| 1,000 | 1,218,695 B | 357,461 B | 168 ms | 125 ms | 480 |
| 10,000 | 12,196,446 B | 2,884,213 B | 513 ms | 148 ms | 480 |

The HTTP fixture used a 768-byte overview per title, compared the same visible IDs and excluded restricted rows. At 10,000 titles it sent **76% less uncompressed JSON** on first load. The browser timings are individual local observations on disposable music libraries. They include a debug daemon and optimized UI. Run [the browser fixture](../scripts/verify_library_pages_ui.cjs) with `python3 -B scripts/verify_catalog_ui.py --binary "$PWD/target/debug/monarr" --library-pages`. These are single observations, so small differences between runs carry little weight.

**One reviewed monitoring change.** `POST /api/v1/library/bulk/monitor` receives the visible title IDs, desired state and catalog revision. The [runtime](../bin/monarr/src/runtime/control.rs) checks enabled modules and write access. The [database](../crates/monarr-db/src/catalog.rs) checks scope, revision and membership before committing all changes together. A failed second write rolled back the first. A second writer changing a hidden item after review triggered HTTP 409 with zero extra changes. The browser explained what happened and requested a fresh review.

In Chrome using the embedded interface, a fresh review of 1,000 titles updated 999 in one request in 64 ms. Reviewing 10,000 updated 9,999 in one request in 234 ms. Each time one title was already monitored and a follow-up read verified all 1,000 or 10,000. The times measure the click through receipt of response headers, excluding the follow-up read.

**Limits.** Building the initial visible index still reads and deduplicates the catalog. Its size and client-side filter work grow with title count. A page bounds the number of titles enriched, not the file count of a large series. Other operations such as changes to tags and episode monitoring retain their existing per-item or per-batch reporting.

## Compatibility baseline

**Requests from signed-in Seerr clients.** The client could submit a title using the integration account even after signing in as a person. [The request handler](../crates/monarr-web/src/seerr_compat.rs) now takes the account ID from the session, uses a dedicated [account request](../crates/monarr-kernel/src/control.rs) and checks that the saved record belongs to that person. A viewer is refused before a provider lookup. The [same rules as the portal](../crates/monarr-arr/src/ops/seerr.rs) handle 4K permission, quota, approvals and repeat submissions. A shared key alone still identifies the integration. A failed account request never retries under that key.

Seerr clients can send server `0` and empty tags, or omit both. A new request uses the rules configured on the server. Custom folders, quality profiles, other servers and nonempty tags were accepted from managers but silently ignored. Monarr now rejects these choices before creating a request. Remove the unsupported fields to use the configured rules. Changing an existing request is a separate operation.

The [local inventory](../scripts/arr_coverage.py) reads literal methods and path templates against the pinned specifications. Run `python3 -B scripts/arr_coverage.py` to reproduce the counts. All 95 registered workflows reference tests. A reference says nothing about whether that test ran or passed. Likewise a matching route does not establish equivalent permissions, payloads or effects.

| API | Case-sensitive candidates | Pinned operations | Unmatched |
|---|---:|---:|---:|
| Sonarr | 221 | 226 | 5 |
| Radarr | 220 | 228 | 8 |
| Lidarr | 222 | 226 | 4 |
| Prowlarr | 113 | 118 | 5 |
| Seerr | 119 | 217 | 98 |
| **Total** | **895** | **1,015** | **120** |

### Discovery and collection blocks

The [pinned Seerr contract](https://github.com/seerr-team/seerr/blob/a60e1da63d94d28c417141ce49eeb25faaaf4b5a/seerr-api.yml) and [TMDB API specification](https://developer.themoviedb.org/openapi/tmdb-api.json) use different parameter names. Monarr accepted a network or keyword but previously sent neither filter. Season, collection, person and credit requests could fall through to a general list. In the worst case, an unsuccessful collection lookup could block an unrelated movie with the same number.

[Discovery](../bin/monarr/src/runtime/control_media/discovery.rs) now selects a specific endpoint, verifies returned identities and skips catalog and Plex scans for non-title metadata. [The adapter](../crates/monarr-web/src/seerr_compat/discovery.rs) adds twelve authenticated reads. It keeps discovery exclusions and direct searches separate. For example, `GET /seerr/api/v1/discover/tv/language/ja?language=en-US` requests Japanese-language shows with English descriptions. Filters include company, network, keywords, date, duration, number and average of votes, streaming provider, region, TV status and movie certification. A TV certification list is available, but the provider exposes no equivalent TV discovery filter. Requesting one returns an explanation.

[Collection changes](../crates/monarr-web/src/seerr_compat/v1_extended.rs) reject empty, mismatched and incomplete provider replies. An administrator can still supply an explicit list of positive movie IDs. Both paths use the [same transaction](../crates/monarr-arr/src/ops/seerr/compat_state.rs) for the collection and its members. Refreshing membership drops obsolete links. Removing a collection keeps manual blocks and movies linked to another collection. Older records without provenance are left in place for individual review. No deletion depends on a title prefix.

### Remaining compatibility work

Regenerate the [120 unmatched operations](arr-rebuild/evidence/unmatched-routes.csv) with `python3 -B scripts/arr_coverage.py --unmatched-csv`. Prioritize observed client failures and an explicit permission model.

| Remaining operations | Count | Recommended handling |
|---|---:|---|
| Seerr user and sign-in | 10 | Reproduce a real client journey before adding Quick Connect, push subscriptions, user mapping or bulk edits. Check account isolation, revocation and duplicate delivery first. |
| Seerr ratings and backdrops | 4 | Ratings need an actual provider. The backdrop feed has a different public access contract. Keep it separate from authenticated discovery. |
| Seerr settings | 84 | Compare the 32 reads with native settings one field at a time. Keep secrets out of responses. Review the 52 writes and tests for their side effects. Notifications account for 31 operations across both groups. |
| Sonarr, Radarr, Lidarr and Prowlarr administration | 19 | Keep backup deletion, restore, shutdown and restart in the operator workflow. Avoid exposing host-level actions for the sake of matching paths. |
| Radarr update and logs | 3 | Decide whether clients can use Monarr version information. Do not expose a file browser for host logs. |

For every supported workflow, require an authenticated success, a scoped denial and the expected result after reopening. Never infer safe behavior from a route count.

## Recovering an on-demand download

A double click or two open browsers could both find an empty queue and schedule the same movie. The [Live TV engine](../crates/monarr-livetv/src/vod.rs) now serializes submissions for the same provider mapping and episode within one daemon. A worker must claim a row that is still queued and unchanged. An outdated list cannot restart a completed or deleted job. A failed transfer with no retained file reuses its row on retry.

A transfer can finish before the library drive is ready. Keep the staging folder and database together. Restore access to the destination and choose **Retry**. Monarr checks the recorded source, file type and lengths before publishing the retained download. An incomplete or uncertain file stays in place. Removing even the list entry is refused while the record is needed for recovery. The check uses file sizes and recorded identity. It cannot detect every edit of the same size, and the per-item lock assumes one daemon owns the queue.

Use [the recovery example](../crates/monarr-livetv/tests/livetv_integration.rs) to rehearse an occupied destination with a disposable library. Confirm the occupant survives, both forms of removal are refused, the same download ID survives and the recovered file matches the original bytes with the provider stopped.

## Stopping before an upgrade

A high-priority checkpoint could finish while an earlier background save was waiting. A second writer could still be holding `telemetry.db`. The daemon logged a clean exit even when a checkpoint timed out. These are risks found in the code. We found no evidence that a production library lost data.

When [the service stops](../bin/monarr/src/runtime/shutdown.rs), [the main writer](../crates/monarr-db/src/actor.rs) and [the activity writer](../crates/monarr-db/src/telemetry_db.rs) stop accepting new work, finish their accepted queues, check the last checkpoint and close both connections. They share the time left in the shutdown budget. If either database fails to close cleanly or misses the deadline, the daemon returns a nonzero status. A background task can still stop early with a warning even when both databases close cleanly. Follow the [stop and restore procedure](OPERATIONS.md) before touching the files. A clean stop cannot guarantee that earlier requests succeeded, that every activity sample was accepted, or that a forced power loss will finish work still in memory.

On Unix the daemon listens for a stop signal before starting modules. If a module is already turning off, [the registry](../crates/monarr-kernel/src/lib.rs) hands that task to the normal shutdown sequence. It shares the module deadline with Swarm instead of adding another five-second wait. The final eighth of the budget is reserved for the main and activity writers. A blocked operating system call can still overrun a deadline.

The file-backed check canceled a caller after its background save entered the queue. The value survived a close and reopen with another database handle still in memory. All 65 queued activity records survived a separate check, including the last partial batch. An open transaction caused a shutdown error.

## Release and rollout

**Local change.** [The builder](../scripts/release/build.sh) previously recorded seven served asset digests and could select an old build directory when only a lazy module changed. It now checks 20 compressed assets against the candidate, compares 17 directly packaged assets to their sources, and records 19 served digests, including all three Swarm assets. A local fixture assembled from current Cargo outputs passed. Omitting Swarm WASM caused rejection. This exercised the manifest code without creating a production image. The macOS debug linker warned that the exception-handling section exceeded 16 MB. It can slow stack unwinding. The local run did not measure that cost.

**Upgrade and rollback use different expectations.** The [module check](../scripts/release/module_gate.py) is shared by [idle verification](../scripts/release/verify-idle.sh), [activation and rollback](../scripts/release/activate.sh) and [automated verification](../scripts/monarr_pr_verifier.py). The previous release has 26 compiled and healthy modules. The proposed full build adds Swarm, disabled. A manual transition requires the [operator’s reviewed pair of versions](../scripts/release/README.md#choose-the-release-pair). Automatic deployment stays on the original profile. Equal counts cannot hide a missing service, an unexpected ID or a swapped enabled state.

**Local rehearsal.** [The disposable profile](../scripts/release/rehearse.py) ran native debug builds `0c9114b5f0dc` → `c749208b27c6` → `0c9114b5f0dc`. The schema moved from 76 to 80 and returned to 76 by restoring the stopped database, telemetry and vault key. A deliberate key rotation ensured restoring the database alone would fail. Each stage checked the saved login, artist and track, idle endpoints and rejection of a second writer. The 19 candidate asset digests matched the manifest. All 16 previous asset digests matched after rollback.

[Restore](../scripts/release/restore_set.py) checks the saved manifest digest, every backup and each staged replacement before touching the candidate’s data or journals. Simulated corruption of the final key and a full disk while staging both left all four targets and the journal untouched. A second attempt completed an interrupted rename sequence. Renames are atomic per file. The service must remain stopped until the whole set verifies.

**Production remains on hold.** These results cover the specific local binaries. Deployment needs a signed-off release pair and a staging rehearsal of the exact artifacts, real mount layout, Plex drain, container rollback and writer exclusion. Keep Swarm disabled until the [handoff gates](design/monarr-swarm-handoff.md) have evidence for trust and governance, accounting and settlement, hosted activation, sustained multi-node operation, tracker isolation and staging restore.

## Verification record

| Boundary | Local evidence |
|---|---|
| Combined daemon | The locked offline Cargo check passed. Ten targeted runtime checks passed across cleanup, module lifecycle and Swarm-only routing. Five Guardian checks for interrupted deletion covered both sides of each pair, hard links, damaged records, a stop before unlink and a partial deletion followed by two reopens. |
| Storage | Three snapshot checks and one same-resolution deletion scenario passed, including a third upgrade, a damaged snapshot, track mismatches and a local mock client. |
| Transfers | Four live-transfer tests passed using local loopback, including pause, timeout, fallback, finished-file validation and accounting. |
| Interface | Targeted main UI, Swarm and workflow checks passed. A 390-pixel Chrome fixture exercised interrupted cleanup using simulated responses. Expanding the disclosure revealed paths, privacy mode removed the paths and a single check sent one reconciliation request. The warning stayed visible after the only verifiable record was resolved. No retry was offered for the remaining damaged record. No deletion was requested. |
| Requests | Seven router checks passed. Across [five local starts](../scripts/verify_request_session.py), a requester owned one record after two submissions and a viewer could not request. Turning off the portal, Seerr compatibility or the Requests module blocked reads and a repeat of a previously successful submission. The request IDs and owners were unchanged after each of those three denials. |
| Shutdown | On a fresh local profile, Monarr received a stop signal while the first database was still zero bytes. It exited successfully. Both databases passed offline SQLite checks with no leftover journals. |
| Live TV | Two engine checks and one integration check covered simultaneous saves and retries, a refusal to discard recoverable data and recovery from staging with the provider stopped. In the [populated browser check](../scripts/verify_vod_ui.cjs), two clicks sent one request. A failed job returned with HTTP 200 still produced a warning. |
| Embedded assets | The final packaged startup size was 1,178,683 of 2,097,152 bytes. The lazy Swarm bundle was 68,464 of 131,072 bytes. Browser fixtures exercised the embedded library and removal review, including narrow screens, changed selections and partial results. |
| Discovery | Six daemon and seven web checks covered provider paths, bad filters, browser-facing payloads, login requirements and global visibility. They used local responses. Two database and two web checks covered collection membership, permissions and failed lookups. No live TMDB requests were made. |
| Release | 24 release and PR verifier checks passed. The isolated upgrade and rollback ran on loopback. No production image, remote activation or live migration was performed. |

These targeted checks cover specific changes. A full workspace run, production qualification and the human comprehension exercise remain separate evidence.
