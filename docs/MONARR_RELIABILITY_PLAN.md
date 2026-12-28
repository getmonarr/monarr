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
| Complete piece counts could advertise missing or malformed finished files. Connection history could appear as current seeders. | [Backend](../crates/monarr-swarm/src/backend.rs) and [transport](../crates/monarr-swarm/src/peer_transport.rs) check finished file lengths and available file roots on Resume and Recheck. A pieces-only fixture and a trailing byte failed, and restoring the correct file allowed seeding. Empty peer lists get bounded retries and an actionable error. [Status](../crates/monarr-swarm/src/control.rs) counts active sessions. | Sessions are not unique people or a count of seeders. Recovering parts after interrupted assembly still needs a user-facing repair path. |

## Work in priority order

### 1. Reconcile interrupted deletion before further cleanup

**Evidence.** [Reviewed removal](../crates/monarr-guardian/src/withdrawal/local/reviewed.rs) records a pending receipt before the final inventory check. The code then mutates the catalog, calls [physical removal](../crates/monarr-storage/src/superseded.rs) and commits SQLite. A pending receipt could mean the check failed before unlink, the process stopped after unlink, or only some sidecars disappeared. [Totals](../crates/monarr-guardian/src/withdrawal/accounting.rs) correctly skip uncommitted receipts but cannot resolve the outcome.

**Implemented.** [Reconciliation](../crates/monarr-guardian/src/withdrawal/local/reviewed/interrupted.rs) records a unique operation, the reviewed catalog revision and both file identities, the library root and direct directory identities, the download name and individual subtitle identities. [Descriptor-based name checks](../crates/monarr-storage/src/superseded.rs) distinguish a missing leaf from a changed, unmounted or symlinked parent. A pending attempt blocks a new review.

The server checks at startup and on explicit **Check files again**. Both paths obey write and playback gates. A matching surviving original closes as retained. A missing original requires the matching catalog revision, a verified replacement and absence of the download name. Recovery changes catalog rows and the receipt together, forgets only confirmed missing subtitle tracks and leaves every file untouched. Changed evidence and older pending rows stay on hold. [Operator steps](DUPLICATE_REVIEW.md#if-cleanup-was-interrupted) explain what to check.

An injected interruption after unlinking a video and one subtitle left another subtitle in place. Two real database reopens produced one retirement and one subtitle history row. Missing folders, symlink substitution, a reused name, playback and changed replacement contents all prevented repair. An interruption before unlink kept the original and recorded zero removed bytes.

### 2. Give each settings change one recoverable result

**Evidence.** [Bulk patch](../bin/monarr/src/runtime/control_core.rs) persists non-module settings and a credential slot, publishes live configuration, applies toggles, then persists module settings. [apply_module_toggle](../bin/monarr/src/runtime/shutdown.rs) updates the registry and config before fallible backend registration. The bulk rollback loop covers previously successful toggles. The failing toggle itself can already have changed state. The final overlay write is another failure point.

1. Record one candidate revision, old slot references and the intended enabled IDs. Validate dependencies and prepare clients before making them visible. Retain old credentials until the new revision commits. Keep secrets out of diagnostics.
2. Track every touched module including the failing one. Restore in reverse order and check the actual registry, routes and stored revision. If reversal fails, expose **Settings need recovery** and prevent concurrent conflicting edits. Recover unfinished revisions on boot.
3. [Swarm startup](../bin/monarr/src/runtime/bootstrap.rs) builds its initial enabled state and starts network services. [The bridge](../bin/monarr/src/runtime/swarm_bridge.rs) also checks the initial configuration. Show **Restart required** for that change until one supervisor owns startup, readiness, drain and shutdown. Keep automatic publication off. A missed event must revalidate current permission before it can publish anything.
4. Force one backend registration failure and one final write failure. Read back the UI, API, registry, routes and persisted settings before and after restart. Require one coherent revision, or a clearly blocked recovery state. Preserve the old reader until the new revision format is proven.

### 3. Keep a slow client from holding up unrelated imports

**Evidence.** [Recovery](../crates/monarr-media/src/recovery.rs) can wait for a complete fleet inventory ahead of a mixed batch. [Client enumeration](../crates/monarr-clients/src/safe_remove.rs) visits backends in sequence. Completion and recovery use a shared lock. [The due query](../crates/monarr-db/src/transfer_recovery.rs) takes 32 rows and [periodic reconciliation](../crates/monarr-media/src/lib.rs) runs every 30 seconds. With only periodic triggers, 1,024 due rows require 32 batches. Even with instant processing, 31 intervals separate the first and last starts, or 15 minutes 30 seconds. This is a scheduling example.

1. Separate work with a trusted scoped manifest from uncertain receipts and unscoped inventory. Keep the full inventory requirement whenever ownership is uncertain. Use bounded per-client observation outside the commit lock and revalidate claim generation before publication.
2. Wake a bounded worker immediately while another full page is due. Back off rows that made no progress. Track oldest due age, page depth, lock wait and failed clients without storing filenames.
3. In [native Usenet](../crates/monarr-db/src/usenet.rs), creating a binding triggers [immediate recovery eligibility](../crates/monarr-db/migrations/0045_transfer_recovery.sql). A new job can still lack its checkpoint when recovery checks whether submission failed. Store a producer lease with the binding or commit the first checkpoint with it. Recovery may take over only after expiry and a fresh generation check.
4. Pause a producer before its first checkpoint, run recovery and resume it. Require one accepted job and no premature failure. With a stalled second client, the first scoped import should finish before the stalled request times out. Measure time to the last claim for 1,024 due rows. Require no deliberate 30-second sleeps while eligible pages remain. Keep the existing claim checks during rollout.

### 4. Make notification retries survive restart

[Delivery](../crates/monarr-arr/src/ops/notifiarr.rs) writes “retrying” before sleeping. After interruption, a previous attempt can return the old delivery claim without issuing another send. [Import effects](../crates/monarr-db/src/import_effects.rs) can mark the retry due immediately. A worker can repeatedly revisit the same row. Separately, the oldest 32 held entries can be occupied by rows the automatic reconciler skips.

Persist next eligible time, attempt number and claim generation together. Permit retry only for a confirmed retryable outcome. Hold ambiguous sends for review, including older records with insufficient evidence. Filter automatic candidates before the limit and use a stable cursor. Show **Retry scheduled**, **Delivery uncertain** or **Delivered** with the last known time. After interruption during backoff require zero sends before due, one eligible retry afterward, no automatic replay of uncertain sends and progress for a recoverable row behind 32 manual holds. Start with reporting and schedule generation before enabling sends.

### 5. Make transfer progress and recovery trustworthy

[Swarm file rows](../crates/monarr-swarm/src/backend.rs) apply the torrent's overall fraction to each file while downloading. Two equal files with only the first verified can both display 50%. The display parser also limits its file list to 1,000. [Fleet safety checks](../crates/monarr-clients/src/safe_remove.rs) need complete, resolvable paths to prove a file is unused.

- Publish torrent progress immediately. Mark per-file progress unknown until verified piece ranges can be intersected with each file, including boundary pieces and padding. The example must show 100% and 0% or explicit unknowns.
- Give removal its own complete, root-confined inventory. Handle the 1,001st file and mixed clients explicitly. Keep removal blocked on an unavailable backend or unresolved path and identify the client to refresh. A display limit must never grant removal permission.
- For a complete verified parts set without finished files, offer **Rebuild files** with the destination and required free space. Reuse the assembler in a staging directory, verify the output and refuse to overwrite an unrelated file. On failure retain verified parts. Fence verification and worker results with a durable generation so a late callback cannot replace a newer Pause, Remove or Resume.
- **Continuity.** Assign long-running actions an operation ID. On re-entry retrieve the existing result before offering a retry. Reopening the panel after a lost reply should show one outcome and issue zero extra mutations.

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
