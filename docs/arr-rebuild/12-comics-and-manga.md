# Phase 12 · Track illustrated series without losing coverage

[Phase index](README.md#delivery-sequence) · [Remaining work](#remaining-work) · [Recorded checks](#recorded-checks) · [December evidence](evidence/p12-candidate-2026-12-13.md)

**Can an issue be replaced without losing other issues in the same collection or either reader’s place?**

Depends on [P10](10-music.md) for node identities and [P09](09-post-processing.md) for archive isolation · Comics, manga and reader integration maintainers

One collection can satisfy many issues. A translated chapter may have several distinct revisions. Preserve those relationships explicitly so that replacing one file cannot silently reopen the rest of a series.

## Execution sequence

[Delivery plan](DELIVERY.md) · Build the identity previews and page fixtures in parallel. Keep comics and manga independently switchable. Publication requires P10-A occurrence recovery, P10-B domain registration, P09 isolation and P01–02 file ownership. No music adapter is required. A replacement that discards a collection can remove five unaffected issues while appearing to upgrade one.

**Next check.** Carry the P10 occurrence checks into the existing illustrated module. Give comics and manga independent acceptance, permissions and recovery.

## Remaining work

1. **P12-A · Migrate by publication identity.** Compare two detached imports from Kapowarr or Mylar3 and Suwayomi or Kaizoku. Include reused numbers, fractional issues, an annual, alternative translations and renamed series. Preserve release groups, language, source identity and manual overrides. Keep independent enablement and root policy on the shared implementation.
2. **P12-B · Verify the actual pages.** Use the [page decoder](../../crates/monarr-arr/src/domains/illustrated_pages.rs) with CBZ, CBR and PDF under their actual extensions. Check natural order, dimensions and decoded pixel digests. Reject a missing page, duplicate name, corrupt trailer, unsafe path, mismatched format or resource overrun. Record each codec as verified, retained or unsupported.
3. **P12-C · Recover publication.** Repeat [trade acquisition](../../scripts/verify_trade_acquisition.py), interrupt a six-issue collection and replace one issue only. Repeat on two translations. Restore the prior collection on incomplete coverage. A newer translation cannot silently replace another language.
4. **P12-D · Preserve reader state.** Compare the native reader and [Komga](../../scripts/verify_komga.py) with lost refresh, out-of-order progress, concurrent readers and grant withdrawal. Verify the page corresponding to the previous revision or require explicit remapping.

**Exit.** Issue coverage, translation choices, ordered page digests and two users' saved positions survive two restarts on both catalog types. A passed ZIP or TAR extraction alone confers no reader support.

### Recorded checks

| Task | Recorded evidence · 12–13 Dec 2026 | Action | Exit proof |
|---|---|---|---|
| P12-A | **[Scoped pass](evidence/execution-2026-12-12.md#publication-and-reader-recovery)** · Read-only normalized snapshots retained issue labels, annuals, translation identities and user overrides on replay. Vendor database extraction remains separate. | **Issue and chapter identities.** Extend [catalog nodes](../../crates/monarr-core/src/arr.rs) with source-qualified aliases and sortable labels. Import separate read-only Kapowarr and manga snapshots. Preserve the raw issue label and every manual override. | Replay each snapshot twice with two publication runs of the same title, an annual, issues 1 and 1A, chapters 10 and 10.5 and two translations. The second pass creates no new nodes and changes no override. |
| P12-B | **[Scoped pass](evidence/execution-2026-12-12.md#reader-and-processing-checks)** · The CBZ child decoded pages 1, 2 and 10 in order. Bad pages, duplicate names, unsafe paths and unsupported containers failed. | **Page validation.** Reuse the [R03 worker](../../crates/monarr-archive/src/lib.rs) for supported containers. Add bounded image decoding and an ordered page manifest per original archive. Keep PDF on a separately qualified reader path. | Compare generated pages 1, 2 and 10 against known pixel digests in reading order. A truncated image, duplicate normalized name, missing declared page or unsupported container earns zero coverage. The source digest stays unchanged. |
| P12-C | **[Scoped pass](evidence/execution-2026-12-12.md#standalone-upgrades-and-dvr-arbitration)** · The six-issue trade, individual issue replacement and translated chapter survived separate interruptions without taking a sibling mapping. | **Collection publication and revision replay.** Route P03 selections through P02. Reuse [explicit occurrence sets](../../crates/monarr-media/src/catalog_coverage.rs). Interrupt installation before saving the mapping for a verified six-issue trade. Upgrade single issue 3 and one translation of chapter 10 independently. | Restart twice. All six issues remain covered and the other translation and chapter 10.5 retain their original file IDs. An occupied path with different bytes stays held. No duplicate acquisition occurs. |
| P12-D | **[Scoped pass](evidence/execution-2026-12-12.md#independent-readers-and-browser-playback)** · Komga 1.30.3 returned six ordered pages for comics and manga separately. Both retained page three after server restart. Read-only recovery sent no second refresh. | **Reader reconciliation.** Connect an isolated Komga library, save progress midway through the trade, refresh only changed folders and simulate a lost refresh reply. | Read back the expected series, page order and saved page after restart. Record separate results for comics and manga. A reader mismatch leaves synchronization pending without another download. |

Stop only the affected writer. Preserve original archives and page manifests, restore verified prior mappings and compare reader state before resuming refreshes.

## 12.1 · Share archive mechanics and keep two catalogs

The [media manager](../../crates/monarr-media/src/lib.rs) supplies subdirectories and recognizes CBZ and CBR. [Core nodes](../../crates/monarr-core/src/arr.rs) include issue and chapter, with integer indices. [The existing registry](../../crates/monarr-arr/src/domains/mod.rs) exposes comics and manga through `media-illustrated`. Verify independent monitoring, root selection, grants and reader behavior for both. Reuse P10 registration and P02 recovery.

The [existing mapping cases](../../crates/monarr-media/src/catalog_coverage.rs) exercised nested discovery, collection coverage, mismatched languages, foreign nodes and loss of the shared file using synthetic bytes. Reuse the [confined archive engine](../../crates/monarr-archive/src/lib.rs) for supported containers. Send missing codecs to consolidation workstream 3. Keep page validation, reading order and issue-to-file mapping here. A readable archive with a missing page must leave its affected obligations open.

Classify long-name TAR results as archive-engine evidence only. The [catalog](../../crates/monarr-db/src/catalog_coverage.rs) can recognize CBZ, CBR and PDF files. The [worker's format selection](../../crates/monarr-archive/src/lib.rs) does not yet establish support for those inputs. Verify each actual container under its original name, including a mismatched extension, before crediting any reader workflow.

| Contract | Comics | Manga |
|---|---|---|
| Identity | Publisher, series, volume ID, year, issue ID, printing and variant | Provider and source ID, series ID, edition, translated language, chapter ID, release group and revision |
| Display vs ordering | Keep raw labels for 0, ½, 1A, annual and special. Derive sortable components independently. | Preserve chapter labels, fractional numbers, volume changes, bonus chapters and edition-specific ordering. |
| Completeness | Map individual issues, one-shots, hardcovers, trades and omnibus collections to explicit verified issue sets. | Track expected pages where supplied, source revision, distinct language and readable archive for every required chapter. |
| Upgrade | Compare edition, completeness, format and actual page quality. Preserve explicitly collected variants. | Allow corrected revisions of the same language and source according to policy. Keep parallel translations independent. |

Follow [Kapowarr's volume management](https://github.com/Casvt/Kapowarr) and [Mylar3's issue workflow](https://github.com/mylar3/mylar3). Compare [Suwayomi's chapter update model](https://github.com/Suwayomi/Suwayomi-Server) and retain [archived Kaizoku](https://github.com/oae/kaizoku) as a migration reference. Keep provider aliases and manual corrections versioned. A title match alone never joins two publication runs.

## 12.2 · Deliver each vertical workflow

1. Ingest provider metadata and existing library manifests. Support aliases, reading lists, monitoring by series, volume or individual unit, exclusions and date windows. Keep external provider IDs source-scoped. A truncated feed or unavailable source cannot remove prior issues. Preserve unrecognized records for review.
2. Query P03 with capability-aware categories, issue labels, year and volume disambiguation. Use the same policy for scheduled, announced and manual searches. An approved direct source needs its own bounded adapter and P02 job, with exact allowed origin, expected files, throttling and resume evidence. Keep reader-side source extensions outside the daemon.
3. Parse [ComicInfo metadata](https://anansi-project.github.io/docs/comicinfo/schemas/v2.0) safely and retain conflicting file, provider and sidecar values. Use bounded archive inspection with normalized names, entry, expansion and time limits. Reject unsafe links, truncated pages, duplicate normalized entries and unsupported encryption. Validate image decoding and order. Preserve original archives, internal artwork and user metadata on conversion. A reader archive is the deliverable. Prevent the general unpacker from discarding it.
4. Stage a complete manifest, map files to issues or chapters and commit through P02. A collected volume with uncertain boundaries requires human confirmation before marking covered issues. Use P01 containment and coverage checks before retiring a prior archive. Record substitutions in the history.
5. Expose wanted units, missing pages, partial volumes, calendar, format and language profiles, combined-release previews and manual coverage edits. Reconcile consumption through a configured reader such as [Komga](https://komga.org/docs/guides/scan-analysis-refresh/). Its folder grouping makes a layout change observable. Refresh only changed directories and preserve reading progress by stable identity. Keep reader availability separate from acquisition success.

## 12.3 · Migrate and prove independently

Bring in per-instance volume mappings, source aliases, exclusions, manual matches, monitored state, history, read progress where available and file links. Import twice in shadow mode. Include a duplicate series title, an annual and a trade covering issues 1–6 alongside single issue 3. Upgrading issue 3 must preserve coverage of 1, 2 and 4–6. A trade whose contents cannot be verified stays pending.

For manga use chapters 10 and 10.5 in two languages and a corrected chapter 10. Simulate an expired page, interrupted manifest, resumed fetch and re-numbered source. Only the requested revision can advance. Require stable mappings, no language crossover, no duplicate download and unchanged reader order after restart.

Extend domain, archive, mapping and reader-adapter fixtures with generated pages and disposable roots. Verify no extraction into the library on failure and identical original digests. Save independent evidence per domain. On regression pause only that domain, export new mappings, restore original archives by identity and reconcile the reader before transferring write ownership. One passing domain cannot qualify the other.
