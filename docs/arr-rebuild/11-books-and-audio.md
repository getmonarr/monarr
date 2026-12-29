# Phase 11 · Preserve books, editions and narrated versions

[Phase index](README.md#delivery-sequence) · [Remaining work](#remaining-work) · [Recorded checks](#recorded-checks) · [December evidence](evidence/p11-candidate-2026-12-13.md)

**Can a reader keep a translation, a separate narration and their listening position after a partial import?**

Depends on the shared extension from [P10](10-music.md) · Books and metadata maintainers

A reader may want a particular translation and a particular narration of the same work. Both must survive acquisition, rescans and upgrades. [Readarr is archived](https://github.com/Readarr/Readarr). Preserve its migration behavior and use [Chaptarr](https://github.com/Chaptarr/chaptarr) and [Listenarr](https://github.com/Listenarrs/Listenarr) as active behavioral references. Pin the tested releases because their metadata and import behavior can differ.

Use `monarr calibre-inspect /absolute/library 42` to inspect a catalog entry without launching Calibre. [Monarr's Rust client](../NATIVE_CALIBRE.md) can also deliver a missing EPUB to an existing book through Calibre Content Server with explicit approval.

See [current runtime requirements](../RUST_CONSOLIDATION.md#software-needed-by-feature) before reproducing an older comparison with external tools.

## Execution sequence

[Delivery plan](DELIVERY.md) · Begin read-only mapping and content fixtures together. Before enabling a writer, require P10-A recovery of a published file whose node update was interrupted, P10-B domain registration and P01–02 publication safeguards. Music provider adapters are independent. A mistaken match can replace a translation or move a reader's bookmark to a different narration.

**Next check.** The [NAS run](evidence/p11-candidate-2026-12-13.md) resolved the [earlier Readarr preview failure](evidence/status-2026-12-13.md#failures-to-reproduce-first) on its test build. Repeat the detached preview and [Calibre readback](../NATIVE_CALIBRE.md) on the candidate. Keep acquisition off for unresolved editions.

## Remaining work

1. **P11-A · Establish durable identity.** Run the [detached CLI and daemon comparison](../../scripts/verify_readarr_preview.py) on an isolated copy. Expect three items, five nodes, held ambiguous or invalid records, no new grant and unchanged input. Compare a second apply, remapped roots and a partial export. Keep original work, edition, language, ISBN and narrator relationships. Retire live Readarr and Chaptarr sync when detached import and direct metadata suffice.
2. **P11-B · Prove the selected medium.** Use [reader checks](../../scripts/verify_reader_check.py) for spine order, missing resources and malformed inputs. Compare [audio chapters](../../scripts/verify_audiobook_chapters.py) and decoded durations across MP3 and M4B. A readable header cannot prove a complete book. Keep retained tools explicit.
3. **P11-C · Complete automation.** Trace author-follow, discovery, Shelfmark-style requests, release dates, edition and narration through explicit occurrence selection. Compare [ebook acquisition](../../scripts/verify_reader_acquisition.py) and [audio packs](../../scripts/verify_audiobook_pack.py) on separate roots. Interrupt part seven, then resume with one submission. Preserve the other nine parts, translations and progress.
4. **P11-D · Restore access.** Repeat [native reading](../../scripts/verify_reader_import.py) with `--native-pages --browser`, [reader delivery](../../scripts/verify_reader_delivery.py) and [Audiobookshelf](../../scripts/verify_audiobookshelf.py) where selected. Check independent user positions, chapter boundaries, reauthorization and revocation after replacement. Reconcile a lost Calibre acknowledgement by edition.

**Exit.** A second import, library scan and client restart agree on exact missing parts, media, grant and progress. Hold conflicting identifiers or unmatched languages without mutating the existing edition.

### Recorded checks

| Task | Recorded evidence · 12–13 Dec 2026 | Action | Exit proof |
|---|---|---|---|
| P11-A | **[Scoped pass](evidence/execution-2026-12-12.md#collections-and-interrupted-playback)** · Seven staged editions stayed distinct across two imports with reused IDs, translations and narrations. Mixed evidence stayed unassigned. | **Edition and root preview.** Extend the [harvesters](../../crates/monarr-transition/src/harvesters.rs) with separate source identities for each Readarr instance. Build a proposed work, edition and narration map. Resolve nested scan ownership before assigning roots. | Import two snapshots twice into a disposable catalog. Include a reused source ID, equal titles, two translations, two narrators and a mixed legacy root. The second pass adds zero rows. Conflicted roots remain unassigned and no source file moves. |
| P11-B | **[Scoped pass](evidence/execution-2026-12-12.md#reader-and-processing-checks)** · The isolated EPUB reader enforced spine order. Decoded MP3 and M4B controls rejected a truncated part and an overlong chapter. | **Content validation.** Run EPUB package and reading-order checks inside P09 isolation. Use [R02 inspection](../../crates/monarr-probe/src/lib.rs) for supported audio fields and retain FFprobe for chapters. Decode generated MP3 parts and seek across M4B chapter boundaries. | Save the ordered resource list, chapter offsets and decoded durations. Reject a missing spine target, a truncated final part and a chapter beyond the stream. None creates a complete edition. |
| P11-C | **[Scoped pass](evidence/execution-2026-12-12.md#scored-packs-and-recovery)** · A scored pack recovered the seventh part while retaining nine progress rows and one submission. A separate process exit after installation preserved the ebook and alternate recording. | **Bound acquisition and recovery.** Submit the approved P08 edition through P03 and P02. Reuse [occurrence import](../../crates/monarr-media/src/catalog_coverage.rs) and [coverage](../../crates/monarr-db/src/catalog_coverage.rs) for each part. Interrupt after installing part seven but before saving its node mapping. | With nine of ten parts, only part seven is missing. Replay the interrupted addition twice. Require ten distinct mappings, one fulfillment and no replacement of the ebook or alternate recording. A foreign destination stays held. |
| P11-D | **[Scoped pass](evidence/execution-2026-12-12.md#audiobook-position-after-restart)** · Calibre preserved one book and the intended EPUB. Audiobookshelf preserved chapter two at 7.5 seconds through a server restart. Mismatched readback held without another refresh. | **Reader handoff.** Give Calibre and Audiobookshelf separate P02 delivery receipts. Lose a successful reply, then read the remote item, format and progress before scheduling any retry. | One remote item per intended edition survives refresh. The reader resumes at the original chapter and offset. An unidentifiable reply remains pending with zero resends. |

On any mismatch, suspend the affected root, keep the previous reader authoritative and reconcile accepted exports before restoring mappings from the preview.

## 11.1 · Separate identity, format and ownership

[Core kinds](../../crates/monarr-core/src/types.rs) and [media discovery](../../crates/monarr-media/src/lib.rs) distinguish books and audiobooks. New audio roots default to the audiobooks subdirectory, M4B is selectable and the [occurrence fixture](../../crates/monarr-media/src/catalog_coverage.rs) requires each monitored part. Existing roots remain in place. Verify a legacy mixed root on a copy, preserve IDs and reader progress, and require a complete preview before remapping. [Harvesters](../../crates/monarr-transition/src/harvesters.rs) supply settings and estimates. Edition and narration identity still require independent verification.

- Verify the existing `media-books` registration in [domains](../../crates/monarr-arr/src/domains/mod.rs), then check build, module controls, health, roots, migration, search, requests and interface registration per P10. Offer independent ebook and audio roots, categories, profiles and monitoring. Co-location needs explicit layout rules. Exclude nested roots from competing scanners.
- Use author and contributor records linked to canonical works, series membership and ordered labels. Preserve separate catalog items per medium linked by work ID. Give each edition a provider ID, language, publication date, publisher, format and optional ISBN or ASIN. Store narrator, unabridged or dramatized status, running time and ordered parts where relevant. Never merge titles solely by normalized title and year.
- Resolve [Open Library works and editions](https://openlibrary.org/dev/docs/api/books) and existing [identifier schemes](../../crates/monarr-core/src/arr.rs) with confidence and provenance. Distinguish ISBN checksums, provider namespaces, redirects and stale associations. [Search language preference](https://openlibrary.org/dev/docs/api/search) can include other languages. Enforce requested language after resolution. Conflicts need review.

## 11.2 · Acquire the requested variant

1. Import authors, series, monitored works, wanted editions, exclusions, root mappings, quality rules, history, lists and file associations from versioned read-only snapshots. Preserve source IDs per instance, unknown statuses and original metadata. Bring in Readarr ebook and audiobook instances separately. Reconcile shared authors only after identity resolution.
2. Add calendar, author-follow, missing edition and upgrade queries. Filter by release date, medium, language and requested edition before ranking. Use P03 indexers and the P02 dispatcher. Compare [Shelfmark](https://github.com/calibrain/shelfmark) request flows as an alternative intake. A source-specific request still needs policy and duplication checks.
3. Evaluate container and embedded metadata against the target, including part numbers duplicated across discs, advertised abridgements and samples. Publish a preview showing unmatched, ambiguous and missing parts. Preserve user overrides through metadata refresh. Keep both ebook and audio monitoring independent on rescan.
4. Extend the request portal, CLI, MCP and compatibility operations to expose format, edition and narrator. Produce separate availability and failure states. A complete ebook must never fulfill a missing narrated request.

## 11.3 · Verify files and hand off safely

For EPUB, validate the archive in P09 isolation, container, package, manifest, reading order and referenced resources against [EPUB 3.3](https://www.w3.org/TR/epub-33/). Treat PDF and other formats as distinct importers with declared validation levels. Unsupported or inaccessible files remain held. For supported AAC M4B and multipart MP3, use [native whole-track sample checks](../NATIVE_MEDIA.md#before-removing-ffmpeg) to verify playable duration and chapter bounds, then verify the part order. One missing part keeps the edition incomplete. Preserve companion PDFs, artwork and chapter sidecars.

Offer conversion as an explicit P09 job on a private copy. Compare source and output chapter order, duration and successful seeking. Keep the original until the new mapping verifies. For Calibre-owned libraries, use [native read-only inspection and approved Content Server delivery](../NATIVE_CALIBRE.md). Avoid direct writes into its managed database or simultaneous folder management. Confirm the returned item and formats before retrying a lost reply. Check audio grouping and chapter navigation with an isolated [Audiobookshelf](https://www.audiobookshelf.org/) library. Record downstream sync independently of local file availability.

## 11.4 · Acceptance and recovery

Use invented works with identical titles, two languages, ebook and audio versions, two narrators, a series position of 1.5 and a ten-part narration missing part 7. Import out of order and interrupt conversion. Restore the part, restart twice and repeat the source import. Expect a stable work mapping, one complete edition per intended variant, unchanged partial history, no unrequested replacements and correct request states. Malformed EPUB references and overlapping root assignments must fail before publication.

Extend domain, path classifier, import and migration tests. Capture normalized source-to-target mappings, part manifests, request state and reader-visible chapter order. Withhold retirement for any unresolved edition or dependency. On rollback disable claims, preserve the previous reader library, export newly acquired editions and reconcile any accepted handoff by remote item ID before retrying.
