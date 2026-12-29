# Phase 13 · Isolate restricted catalogs and model sports events

[Phase index](README.md#delivery-sequence) · [Remaining work](#remaining-work) · [Recorded checks](#recorded-checks) · [December evidence](evidence/p13-candidate-2026-12-13.md)

**Does the ordinary catalog remain usable without disclosing restricted items, and does a rescheduled game keep its recording?**

Depends on the [P10](10-music.md) domain extension · Authorization, metadata and scheduling maintainers

Two independent additions test what the common backend can safely express. One needs visibility boundaries that survive every projection. The other needs stable identity when a schedule changes. Ship and qualify them separately. Both start disabled and require explicit configuration. Treat an unimplemented domain as a gap in ecosystem coverage.

## Execution sequence

[Delivery plan](DELIVERY.md) · Run the restricted access checks and sports calendar work independently. R01 governs isolation, R02 verifies the replay and R09 owns playback. Each proposed writer needs P10-A occurrence recovery and P10-B registration alongside P01–02 protections. Neither depends on music services. Verify [coverage rules](../../crates/monarr-db/src/catalog_coverage.rs) for the exact target and event revision before enabling any additional writer.

**Next check.** Keep the restricted catalog disabled. The [candidate record](evidence/p13-candidate-2026-12-13.md) reports passes on the [four original failures](evidence/status-2026-12-13.md#failures-to-reproduce-first). Repeat the checks with synthetic data on the proposed build before any mixed-data trial. Sports has a separate decision.

## Remaining work

1. **P13-A · Repair the evidence first.** Recheck `list_active_media_sample_dirs_`, `check_media_page_hides_restricted_aliases_` and both `p13a_restricted_denial_matrix_` cases on schema 0066 or its tested successor. Confirm distinct valid paths and a readable ordinary control. Compare hidden-present and hidden-absent runs using [visibility](../../scripts/verify_restricted_visibility.py) and [client](../../scripts/verify_restricted_clients.py) checks. Include translated roots, counts, caches, exports, search, job history, MCP, browser and active streams.
2. **P13-C and P13-D · Sports.** Retain separate identities for events, broadcasts, full replays and highlights. Exercise [selection](../../crates/monarr-media/src/sports_replay.rs) on rescheduling, doubleheaders and late arrivals. Map verified outputs to the event revision and classify unsupported transport choices explicitly.
3. **P13-E · DVR handoff.** After P15-D, race a recording, postponement and a replay for the same event. Interrupt tuner ownership and publication. Reopen twice with one fulfillment, no stale timer and no lost partial capture.
4. **P13-B · Conditional isolated work.** Only after P13-A, P10-B and P15-A pass, use a disposable synthetic catalog with distinct grants, credentials, queues, paths and caches. Repeat a detached import twice. Revoke access mid-job and mid-stream. Deny every unscoped reader, export and callback. Keep this capability unavailable until independently proven.

**Exit.** Report separate sports and isolation verdicts. A denial also needs an ordinary positive control. Any leak, false positive or unknown authorization holds the restricted path and any mixed-data consumer.

### Recorded checks

| Task | Recorded evidence · 12–13 Dec 2026 | Action | Exit proof |
|---|---|---|---|
| P13-A | **[Partial](evidence/execution-2026-12-12.md#reader-and-restricted-catalog-controls)** · Linked records and padded aliases stayed hidden in the daemon and tools after restart. Storage and status agreed on ordinary file counts and bytes. Check translated roots, exports and active readers. | **Restricted denial matrix.** Keep [MediaKind::is_restricted](../../crates/monarr-core/src/types.rs) enforced. Use inert files and duplicate synthetic names to compare ordinary users, operators and anonymous callers through the service, web, MCP, search, logs and exports. | Compare responses with the hidden record present and absent, including result counts, thumbnails and cached probes after restart. Ordinary callers learn no identifiers or existence signals. Translated root overlaps fail before scanning. |
| P13-B | **No new evidence** | **Isolated catalog pilot.** Only after the denial checks pass, prototype separate grants, roots, caches and scoped P08 requests in a disposable installation. Replay legacy and Eros imports. Reauthorize queued effects and P15 streams at use. | Two imports preserve the same scoped IDs. Revoke access during a queued publication and before the next stream read. Require zero subsequent unauthorized bytes, events or writes. Any leak keeps the feature disabled and the separate service in place. |
| P13-C | **[Scoped pass](evidence/execution-2026-12-12.md#calendar-and-tuner-recovery)** · Doubleheaders, offset changes, postponement, cancellation and stale kickoffs preserved independent event identities and the current timer. | **Sports calendar.** Add a provider-qualified event node in [core](../../crates/monarr-core/src/arr.rs) with revisioned aliases. Replay a doubleheader, a timezone transition, postponement and a stale schedule page. | Two distinct event identities survive. Only the newest schedule for each active event produces a timer. Cancellation preserves any prior recording. |
| P13-D | **[Scoped pass](evidence/execution-2026-12-12.md#request-delivery-and-sports-publication)** · Highlights did not fill a full-event request. One decodable replay survived repeated delivery and reopening with one receipt and no sibling changes. | **Replay acquisition.** Bind one full-event variant to P03 search and P02 publication. Deliver highlights first and repeat a successful completion after restart. | Highlights leave the full event missing. One verified replay fulfills only the selected event, with one receipt and no sibling changes. |
| P13-E | **[Scoped pass](evidence/execution-2026-12-12.md#standalone-upgrades-and-dvr-arbitration)** · A replay and the timer competed for the same event. Restart preserved an interrupted capture, released an empty marker and blocked stale work. | **DVR arbitration.** After replay passes and P15 recovery is available, reconcile [DVR scheduling](../../crates/monarr-livetv/src/dvr.rs) against that same intent. Race a revised kickoff, tuner conflict and completed replay. | No obsolete timer runs. Preserve interrupted captures and count at most one accepted acquisition per selected variant. |

On schedule disagreement, pause new timers and reconcile captures before handing recording back. Keep private evidence under its original access restrictions.

## 13.1 · Establish a restricted library boundary first

[Whisparr](https://github.com/Whisparr/Whisparr-Eros) appears in [discovery](../../crates/monarr-transition/src/types.rs) without a replacement module. The [core guard](../../crates/monarr-core/src/types.rs) disables restricted kinds. Preserve this default. Keep legacy paths, untyped exports and unclassified results out of general discovery and caches. Verify that a shared [probe](../../crates/monarr-probe/src/lib.rs) result cannot reveal a restricted file to another scope. [Core types](../../crates/monarr-core/src/arr.rs) already represent scenes and provider identifiers. Any future opt-in requires the isolation tests below. Sports identity and calendar checks can proceed independently.

1. Propose an optional `media-adult` feature, runtime permission and dedicated library scope. Require an explicit disjoint media root, download category, mapped scratch, metadata cache and quarantine. Reject overlaps after path translation, symlink resolution and rescan. Detect legacy nested paths in a restricted report. Never automatically move or publish them.
2. Carry scope through catalog, node, job, output, search, artwork, event, request, watch, retention, invitation, stream and backup operations. Enforce access before reads, aggregation, search and side effects at the service boundary. Reauthorize queued work and signed streams on scope change. Use the [OWASP authorization guidance](https://cheatsheetseries.owasp.org/cheatsheets/Authorization_Cheat_Sheet.html) and [logging exclusions](https://cheatsheetseries.owasp.org/cheatsheets/Logging_Cheat_Sheet.html). If the chosen deployment cannot isolate the shared process, retain a separate external instance.
3. Audit [web authentication](../../crates/monarr-web/src/auth.rs), [media routes](../../crates/monarr-web/src/handlers_media.rs), [MCP](../../crates/monarr-mcp/src/dispatch.rs), CLI, browser caches, export, analytics, suggestions, telemetry, notifications and direct-loopback access. Ordinary users must see neither content nor its existence through counts or response differences. Keep secrets, provider queries and sensitive names out of shared logs.

## 13.2 · Implement the restricted domain

Pin the source version and inspect its schema before importing. Preserve per-instance source IDs, provider namespaces, scene versus movie identities, studio and performer relationships, monitor settings, exclusions, release dates, editions, profiles, tags, file and history links. Treat legacy and [Eros movie import](https://github.com/Whisparr/Whisparr-Eros/blob/eros-develop/src/Whisparr.Api.V3/Movies/MovieImportController.cs) shapes as separate mapping cases. Hold unresolved matches without leaking them into movie search.

Implement scoped monitoring, filtering, approved requests, eligible P03 sources, P02 submissions, manual matching, P01 replacement, naming, refresh and failure recovery. Expose only authorized equivalent commands and streams. Disable broad downstream publication by default. For migration and tests use invented text identifiers and inert files. Verify an ordinary and a restricted item with the same title never share search, cache, links or result counts. Revoke access during a job and during streaming. Require zero unauthorized reads or writes through every interface after restart.

## 13.3 · Build an independent sports catalog

[Live DVR](../../crates/monarr-livetv/src/dvr.rs) schedules recordings. The [media kinds](../../crates/monarr-core/src/types.rs) have no sports event identity. Add a dedicated kind, proposed `media-sports` module and an event node. Use [Sportarr external IDs](https://wiki.sportarr.net/EXTERNAL_IDS/) and [team and athlete monitoring](https://wiki.sportarr.net/features/following/) as reference contracts. Give this module its own ledger entry even when discovery finds no Sportarr installation.

1. Model competition, season, event, participants, round, venue, original timezone, scheduled instant, revision and status. Use a namespaced provider event ID. Preserve aliases and tombstones through postponement, cancellation and reissue. Recompute timers from the latest revision.
2. Support team, participant and league follows, recording windows, manual monitoring, exclusions, spoiler-safe labels and configurable replay preferences. Distinguish broadcast language, full event, highlights, feed and multipart coverage. A score, date or approximate title cannot uniquely identify a fixture.
3. Bind P03 searches and the [P15](15-playback-and-live-tv.md) recorder to one event target. Reserve one acquisition intent per variant. Reconcile guide updates, tuner conflicts and replay completion before retry. A cancelled schedule cannot delete an existing recording. Qualify the replay path first and verify recording arbitration when P15 is available.
4. Import event history and manually monitored exceptions. Compare calendars and file mappings after two refreshes, a timezone transition, doubleheader, late kickoff, cancellation and repeated guide event. Expect one final recording per selected variant and no fulfillment from highlights alone.

## Exit and recovery

Record two independent evidence sets. Include negative authorization results for the private domain and a schedule-to-output trace for sports. A failure in either keeps its replacement disabled. Withdraw affected grants, stop scoped jobs, invalidate caches and preserve private exports under their original scope. For sports retain captured media, reconcile outstanding timers and restore the prior recorder only after fencing the new writer.
