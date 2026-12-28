# Monarr reliability and usability review

This review covers the combined tree after local merge `dbc4939` of `0c9114b` and `b968556`, including the follow-up fixes described below. [Read the plain English version](MONARR_IN_PLAIN_ENGLISH.md). Production Swarm remains on hold.

**First priority** is knowing what actually happened to a file. Interrupted cleanup now blocks another deletion of the affected pair until the outcome is known. A stale report about disk space is inconvenient. A confident but wrong answer about which copy survived can prompt another irreversible action.

**How to read the evidence.** “Changed” describes code on local main. Open findings describe possible outcomes traced through source, unless a specific check is named. They are not reports of production incidents. Timing and usability targets below are proposed acceptance criteria. There has been no production traffic study or user study.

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
| Nine setup areas looked equally necessary. A saved client could look ready. | [Setup](../crates/monarr-ui/src/views/settings_setup.rs) gives one next step among five core checks. Four integrations share a disclosure with issues surfaced. Connection and folder checks use plain language. “Copy into Monarr” identifies the destination and incomplete imports get a warning. | Only qBittorrent reachability is established here. Other configured clients direct users to Transfers. An installation using only those clients cannot finish this check here. |
| An outage could be presented as no matches. A filter could leave hidden titles in a bulk edit. | [Search](../crates/monarr-ui/src/components/modals.rs) separates unavailable, partial and empty results with retry and source details. [Mass Edit](../crates/monarr-ui/src/views/library/series_views.rs) uses the same filter as the list. Reducing 12 selected titles to one and then zero yields one and then zero eligible IDs. | Scope means all matching titles, including those below the fold. Recheck this rule when introducing server pagination. |
| A Mycelium-only user saw unrelated inputs. The home screen could promote removal immediately after requesting peers. | [Transfers](../crates/monarr-ui/src/views/pipeline.rs) offers a torrent file and explains paused staging when offline. Other writable clients retain their controls. [Home](../crates/monarr-ui/src/views/overview/attention.rs) offers peer and tracker inspection after sending, with alternatives behind More actions. [Mycelium](../crates/monarr-ui/src/bin/monarr-swarm/main.rs) ignores superseded previews and duplicate confirmation. | A submitted result stored in a mounted panel is not a durable activity history. See continuity below. |
| A saved review could be displayed using paths from an earlier scan. A worker encountering a blocker could release a slot while another was still deleting. | [Review and execution](../bin/monarr/src/runtime/library_storage/cleanup.rs) return the exact actionable rows. [The dialog](../crates/monarr-ui/src/views/ops/cleanup.rs) requires all paths, submits only those IDs, counts subtitle files and explains seeding effects. The slot stays occupied until all workers finish. Stop prevents new admission. | Already admitted work can finish. A client detach may precede a later failed check. There is no safe promise that a stopped job changed nothing. |
| Equal resolution and audio languages could still hide a lost commentary or caption track. | [Guardian](../crates/monarr-guardian/src/withdrawal_proof.rs) reuses manual review's track counts by type, language and role for same-resolution TV cleanup. The regression exercised extra commentary, hearing-impaired subtitles and a repeated audio track. Both files survived each mismatch. | This compares metadata. Equally labelled tracks can differ in content. Off-target cleanup follows its own rules. |
| A nonempty backup with the right schema pair was reused even after a restore and further edits. | [Database open](../crates/monarr-db/src/schema.rs) stages a fresh snapshot, checks integrity and version, syncs and replaces it. A third upgrade retains two published snapshots for that pair. The restoration fixture sees the later edit and keeps the prior image. | Repeated publication requires hardlinks and enough space for staging. Follow [operations](OPERATIONS.md) for archival and rollback. This covers the main database, not a complete site backup. |
| Complete piece counts could advertise missing or malformed finished files. Connection history could appear as current seeders. | [Backend](../crates/monarr-swarm/src/backend.rs) and [transport](../crates/monarr-swarm/src/peer_transport.rs) check finished file lengths and available file roots on Resume and Recheck. A pieces-only fixture and a trailing byte failed, and restoring the correct file allowed seeding. Empty peer lists get bounded retries and an actionable error. [Status](../crates/monarr-swarm/src/control.rs) counts active sessions. | Sessions are not unique people or a count of seeders. File repairs requires saved pieces, free space and explicit confirmation. |

## Work in priority order

### 1. Reconcile interrupted deletion before further cleanup

**Evidence.** [Reviewed removal](../crates/monarr-guardian/src/withdrawal/local/reviewed.rs) records a pending receipt before the final inventory check. The code then mutates the catalog, calls [physical removal](../crates/monarr-storage/src/superseded.rs) and commits SQLite. A pending receipt could mean the check failed before unlink, the process stopped after unlink, or only some sidecars disappeared. [Totals](../crates/monarr-guardian/src/withdrawal/accounting.rs) correctly skip uncommitted receipts but cannot resolve the outcome.

**Implemented.** [Reconciliation](../crates/monarr-guardian/src/withdrawal/local/reviewed/interrupted.rs) records a unique operation, the reviewed catalog revision and both file identities, the library root and direct directory identities, the download name and individual subtitle identities. [Descriptor-based name checks](../crates/monarr-storage/src/superseded.rs) distinguish a missing leaf from a changed, unmounted or symlinked parent. A pending attempt blocks a new review.

The server checks at startup and on explicit **Check files again**. Both paths obey write and playback gates. A matching surviving original closes as retained. A missing original requires the matching catalog revision, a verified replacement and absence of the download name. Recovery changes catalog rows and the receipt together, forgets only confirmed missing subtitle tracks and leaves every file untouched. Changed evidence and older pending rows stay on hold. [Operator steps](DUPLICATE_REVIEW.md#if-cleanup-was-interrupted) explain what to check.

An injected interruption after unlinking a video and one subtitle left another subtitle in place. Two real database reopens produced one retirement and one subtitle history row. Missing folders, symlink substitution, a reused name, playback and changed replacement contents all prevented repair. An interruption before unlink kept the original and recorded zero removed bytes.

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

### 6. Make the interface understandable under load

A person's first question is usually “What do I do next?” Give each task one primary action. Put evidence beside that action when it changes the decision. Put optional settings, raw reports and technical detail behind a named disclosure. Keep unresolved risks visible even when details are collapsed.

The following are the next acceptance tasks. They cover surfaces beyond the changes already shipped on local main.

| Surface and task | What the user should see | How to judge it |
|---|---|---|
| Home and navigation | A grouped list of things that require a decision, ordered by consequence. Routine activity belongs in history. Preserve the last filter and scroll position on return. | One offline client with 30 affected transfers produces one top-level issue and a path to all 30. No automatic promotion of removal. |
| Setup and settings | Ask what the person wants to do. Verify the chosen client, folders, source and metadata service. Tell them whether a saved change is live or needs a restart. | A Transmission-only or Mycelium-only installation can complete its own relevant steps. Zero irrelevant required steps. Saving a URL alone never earns “Connected”. |
| Search, requests and scheduling | Separate **Add to library**, **Monitor future episodes** and **Download now**. Say which source was checked and when. Give the reason a release was rejected. | Before clicking, a first-time user can predict whether anything will download. An empty, failed and partially successful search are distinguishable without opening logs. |
| Library and bulk changes | Announce visible target count, excluded selections and the exact scope of Select all. Keep the selection visible through paging. | A change in filters, revision or sort never silently broadens a pending confirmation. Include the 12 → 1 → 0 case and a two-page selection. |
| Transfers and sharing | Show the destination, whether a file starts now or waits, and the reason for any hold. Explain sending a peer request as asking the tracker for more connections. | Users can distinguish waiting, stalled, verifying and ready. Returning during a request never sends it twice. |
| Cleanup and Guardian | Lead with the kept copy, the originals and subtitles to remove, and whether another episode will stop seeding. Distinguish logical bytes removed from observed free space. | Nobody in the acceptance sample predicts the wrong surviving file. No unverified outcome says “deleted” or “kept”. |
| Playback, books and Live TV | Keep **Resume**, **Start over** and **Play live** distinct. Show the last saved position and which session is delaying maintenance. | The user returns to the same item and position after leaving. A blocked job explains whose session must finish without disclosing another user's private title. |
| Integrations, permissions and errors | Explain who can act, what a connection can read or change and where to fix it. Keep paths, tokens and identities out of masked text, accessible names, logs and copied diagnostics. | A read-only account sees an explanation. No action depends on color or a hover tooltip. Masked fixtures disclose zero identifiable fields. |

**Measure comprehension.** Use the same small fake library for the prior and candidate interfaces. Counterbalance task order. Ask five unfamiliar users to connect a client, find a show during a partial outage, recover a stalled download, edit one filtered title and review a deletion. Before confirmation have them name the target, expected change and how to cancel. Record independent completion, wrong first click, requests for help, time to a safe result and unexpected side effects. Use the same prompts for keyboard-only navigation and a 390-pixel viewport. Test focus return, announced status and readable wrapping with long names. No background tracking or real deletion is needed.

**Acceptance target.** At least four of five finish each ordinary task unaided, all five identify the surviving copy and seeding consequence, and zero hidden targets change. Compare median time and wrong first clicks with the previous interface. Report the actual counts. Five observations can expose confusion but cannot establish a population-wide success rate. Revise the earliest misunderstood step before adding more explanation.

### 7. Bound the work behind each screen

[Library rendering](../crates/monarr-ui/src/views/library.rs) still builds matching item values, sorts them and renders large sets. [The list handler](../crates/monarr-web/src/handlers_media.rs) can enrich the catalog before slicing a page. Cleanup status polls also invalidate [library and wanted caches](../crates/monarr-web/src/cache.rs) for every non-review request, even when nothing changed.

1. Measure rows read, bytes sent, nodes rendered and time to an interactive first page on 1,000 and 10,000 synthetic items. Separate cold start from filter changes.
2. Apply filtering and stable ordering with an ID tie-breaker before enrichment. Return a revision and cursor. Fetch quality details for the current window and render visible rows with overscan. Keep selected IDs independent of the rendered window. Reject stale all-results confirmations.
3. Advance a catalog revision on actual or uncertain mutations. Poll job status cheaply and invalidate once per changed revision. Verify that a job completed while the view was closed still refreshes the next reader.
4. Target no more than two pages of detail on initial load, zero full cache invalidations for 30 unchanged polls and identical result IDs across old and new paths on a frozen revision. Roll out behind the old list contract until scope parity holds.

## Compatibility baseline

The [local inventory](../scripts/arr_coverage.py) reads literal methods and path templates against the pinned specifications. Run `python3 -B scripts/arr_coverage.py` to reproduce the counts. All 95 registered workflows reference tests. A reference says nothing about whether that test ran or passed. Likewise a matching route does not establish equivalent permissions, payloads or effects.

| API | Case-sensitive candidates | Pinned operations | Unmatched |
|---|---:|---:|---:|
| Sonarr | 221 | 226 | 5 |
| Radarr | 220 | 228 | 8 |
| Lidarr | 222 | 226 | 4 |
| Prowlarr | 113 | 118 | 5 |
| Seerr | 107 | 217 | 110 |
| **Total** | **883** | **1,015** | **132** |

The [132 unmatched operations](arr-rebuild/evidence/unmatched-routes.csv) include 84 Seerr settings operations. Start with the client workflows users actually need, including requests and subscription management. Classify each remaining operation as required, replaced by a native action or intentionally unsupported. Require authenticated success, scoped denial and the expected durable effect for each required operation. Keep backup restore, shutdown and other administrative actions out of automatic parity work. A larger route count alone does not justify new remote privileges.

## Release and rollout

**Local change.** [The builder](../scripts/release/build.sh) previously recorded seven served asset digests and could select an old build directory when only a lazy module changed. It now checks 20 compressed assets against the candidate, compares 17 directly packaged assets to their sources, and records 19 served digests, including all three Swarm assets. A local fixture assembled from current Cargo outputs passed. Omitting Swarm WASM caused rejection. This exercised the manifest code without creating a production image.

**Remaining hold.** The full bundle declares 27 compiled modules. [Activation](../scripts/release/activate.sh) currently applies the same expected count to both compiled and running modules on both versions. The existing MediaCenter expectation is 26. The local bundle check now rejects a known mismatch before draining. A fixture confirmed the legacy count passes that check and the new count stops there. [Idle verification](../scripts/release/verify-idle.sh) and [the PR verifier](../scripts/monarr_pr_verifier.py) also encode the earlier production baseline.

1. Capture separate signed-off expectations for the prior version and candidate, including compiled IDs, intended enabled IDs, permitted disabled services and required healthy services. Share one comparison function across preflight, activation, verification and rollback. Fail on missing or unexpected services even when counts match.
2. Rehearse the old version, candidate with Swarm off and rollback against disposable copies of the database, telemetry and vault material. Verify startup, asset digests, catalog contents, a readable existing credential and one-writer ownership after each transition. A wrong module ID or missing asset must stop the rehearsal.
3. Keep production Swarm disabled until the [existing handoff gates](design/monarr-swarm-handoff.md) have evidence against the exact release. These include trust and governance, accounting and settlement, hosted activation, sustained multi-node operation, tracker isolation and staging restore. A local branch merge changes none of those conditions.

## Verification record

| Boundary | Local evidence |
|---|---|
| Combined daemon | Locked offline Cargo check passed. Ten targeted runtime checks passed across cleanup, module lifecycle and Swarm-only routing. |
| Storage | Three snapshot checks and one same-resolution deletion scenario passed, including a third upgrade, a damaged snapshot, track mismatches and a local mock client. |
| Transfers | Four live-transfer tests passed using local loopback, including pause, timeout, fallback, finished-file validation and accounting. |
| Interface | Seventeen focused main UI checks, two Swarm UI checks and seven workflow script suites passed. The rebuilt embedded startup size was 1,056,099 of 2,097,152 bytes. The lazy Swarm bundle was 66,009 of 131,072 bytes. |
| Release | Shell syntax and isolated manifest and preflight fixtures passed. No production build, activation, restore drill or live migration was performed. |

These targeted checks cover specific changes. A full workspace run, production qualification and the human comprehension exercise remain separate evidence.
