# Phase 14 · Archive subscriptions, podcasts and playlists

[Phase index](README.md#delivery-sequence) · [Remaining work](#remaining-work) · [Recorded checks](#recorded-checks) · [December evidence](evidence/p14-candidate-2026-12-13.md)

**Can Monarr survive a truncated feed response without losing subscriptions, playlist order or downloaded episodes?**

Depends on [P02](02-durable-jobs.md) and [P01](01-safety.md) for deletion · Feed, database, media and UI maintainers

A subscription records what to follow. A playlist records ordered membership. A media file records verified bytes. Changing one must preserve all independent references to the others, including playback history and user pins.

## Execution sequence

[Delivery plan](DELIVERY.md) · Retention uses the P01 safety rules. Both previews reached late entries. Explicit actions need their own pagination and file ownership checks. Subscription reconciliation can run on snapshots in parallel. Require recoverable retention and P02 ownership before expanding automated acquisition.

**Next check.** Verify a complete subscription from discovery to playback and reversible archival. Keep pruning on timers in preview until ownership and rollback are proven.

## Remaining work

1. **P14-C · Preserve identity.** Compare a changed feed URL, redirect and validator, duplicate appearances, repeated page tokens and restart mid-batch. A partial inventory cannot delete subscriptions. Verify the same subscription and occurrence IDs through [OPML replay](../../scripts/verify_opml_transfer.py).
2. **P14-D · Podcasts.** Resume an interrupted enclosure, reject changed bytes and keep per-listener positions through download and [browser playback](../../scripts/verify_feed_playback.py). Validate duration, chapter and enclosure metadata, offline state and no repeated notification.
3. **P14-E · Video subscriptions.** Compare Pinchflat and ytdl-sub preset behavior for authorized fixtures. Exercise [native selection](../../crates/monarr-arr/src/domains/youtube_selector.rs), extraction, muxing, captions, playlist order and prior archive IDs. Record unsupported inputs, use of FFmpeg, changed output and duplicate archive entries on retry. Only use yt-dlp as an offline reference.
4. **P14-A and P14-B · Retention last.** Place protected and expired items past feed 500 and channel 1,000. Recheck shared files, links, root substitution and concurrent play. Terminate after staging and before commit. Verify both rollback and restore with the original metadata and companion files.

**Exit.** Reopening yields the same archive membership and progress with no duplicate bytes or loss on a truncated scan. Keep unsupported extractions explicit and retain originals on uncertain ownership.

### Recorded checks

| Task | Recorded evidence · 12–13 Dec 2026 | Action | Exit proof |
|---|---|---|---|
| P14-A | **[Scoped pass](evidence/execution-2026-12-12.md#requests-playout-and-cold-restore)** · Preview reached feed 501 and channel 1,001. Shared ownership, missing mount, replaced inode, hardlink and similar-prefix controls preserved unrelated files. | **Retention containment.** Inventory callers of [shared removal](../../crates/monarr-arr/src/domains/feed_recycle.rs). Keep [RSS](../../crates/monarr-arr/src/domains/feeds.rs) and [YouTube](../../crates/monarr-arr/src/domains/youtube.rs) timers in preview and verify paging for explicit actions. Resolve explicit file and sidecar ownership. | Place the only expired entries at feed 501 and channel 1,001. A full preview finds both exactly once. A missing mount, inode swap, additional hardlink or similar subtitle prefix produces zero unintended moves or successful prunes. |
| P14-B | **[Scoped pass](evidence/execution-2026-12-12.md#requests-playout-and-cold-restore)** · A database abort restored the staged file and companion. Restart retained the receipt. Cross-subscription ownership held removal until the other reference cleared. | **Recoverable retention.** Reuse P01-B staging and restore. Recheck P01-C identity, approval and revision at execution. Record the file move and reconcile catalog status through P02. Count only committed removals. | Inject a database failure after staging and restart. Preserve the receipt, report zero successes and restore the original digest. Two subscriptions sharing one file prevent its removal while either still needs it. |
| P14-C | **[Scoped pass](evidence/execution-2026-12-12.md#catalog-and-feed-replay)** · A persisted snapshot exceeding 64 entries resumed with duplicates and rejected changed or missing pages. Live provider pagination remains a separate trial. | **Subscription reconciliation.** Extend the existing feed cursors with account, provider and playlist occurrence IDs. Preserve ordered duplicates and authoritative snapshot boundaries. | Repeat a page token, interrupt a 64-ID batch and reorder two appearances of one video. Resume with both positions intact, no duplicate file and zero deletions from partial pages. |
| P14-D | **[Scoped pass](evidence/execution-2026-12-12.md#native-browser-and-desktop-trials)** · Changing the URL and ETag kept both listeners’ progress and produced one verified digest. OPML preview, omission of a private URL, application and repeat import passed on the daemon. | **Podcast acquisition.** Bind parsed enclosures to P02 jobs. Resume only against matching validators. Exercise redacted OPML round trips and scoped bookmarks. | Change the enclosure URL and validator mid-transfer. A clean restart yields exactly one complete digest, no spliced bytes, no leaked credentials and unchanged progress. |
| P14-E | **[Scoped pass](evidence/execution-2026-12-12.md#independent-clients-on-13-december)** · Native MP4 and pinned yt-dlp output passed separate trials. Captions, cycle checks, known IDs and single-receipt replay passed. | **R07 presets and archives.** Extend [preset parsing](../../crates/monarr-arr/src/domains/youtube.rs) for ordered parents and cycles. Compare native extraction and pinned yt-dlp separately. Interrupt video and caption publication. | Reject cycles before fetching. Verify actual MKV or MP4 bytes, owned captions and one archive receipt after replay. Reimporting a known ID fetches nothing. Record all fallback use. |

Pause affected fetches and pruning on disagreement. Preserve cursors and staging, restore by receipt and reconcile archive IDs before retrying.

## Starting evidence

**Retention remains preview-only on timers.** [Shared staging](evidence/delivery-2026-12-12.md#what-the-local-checks-established) replaced the earlier unlink-before-commit behavior. Interrupted moves can require explicit recovery. [Explicit retention](evidence/execution-2026-12-12.md#component-checks) reached channel 1,001 and preserved the unrelated entry. Qualify independent ownership of sidecars and legacy paths before expanding automation. Count only committed changes and leave purge disabled.

The [polling loops](../../crates/monarr-arr/src/domains/feeds.rs) now use a bounded 64-ID cursor. Existing cases cover inventories beyond the old limits, deletion before the cursor, failure and restart. Preserve these guarantees while adding provider-specific identity. [YouTube extraction](../../crates/monarr-arr/src/domains/youtube_native_extractor.rs) and MP4 remux support selected cases. The [Rust selector](../../crates/monarr-arr/src/domains/youtube_selector.rs) matched yt-dlp 2025.12.08 in [87 offline choices](../RUST_CONSOLIDATION.md#offline-selection-and-inbound-compatibility) over normalized formats. This comparison covers codec, extension, numeric metadata and size filters. It did not exercise network extraction, manifests, subtitles or actual archive bytes. Consolidation workstream 7 owns extraction and selector compatibility. This phase owns subscription, playlist membership and safe archive publication.

## 14.1 · Reconcile subscriptions and preserve ordering

Create durable relationships for account, source, subscription, provider item, membership and archival variant. Scope private content to its authorized account. Use channel ID, playlist ID and video ID independently. Persist playlist entry ID and ordinal so two occurrences of the same video survive reordering. Scope RSS GUIDs and Atom IDs to their source and retain aliases across validated moves. Quarantine ambiguous fallback identities. Keep existing file IDs and imported download history during backfill.

Preserve the saved scan bound, stable cursor and replay of a partial batch. Apply provider deadlines, backoff and fair scheduling across subscriptions. Separate recent-entry polling from archive backfill. Follow [subscription pages](https://developers.google.com/youtube/v3/docs/subscriptions/list) and [playlist pages](https://developers.google.com/youtube/v3/docs/playlistItems/list) under a quota budget. Preserve additive behavior for partial browse responses. A cap, repeated token, changing count, failed page or revoked permission must preserve unseen entries. Tombstone membership only after a complete authoritative snapshot. Keep file removal separate.

## 14.2 · Deliver podcast management

Use [Podgrab](https://github.com/akhilrex/podgrab) for search, grouping, automatic downloads and whole-show archives. Add validated directory search, direct URL subscriptions and [OPML](https://opml.org/spec2.opml) preview, import and export. Redact private feed credentials in exports. Normalize [RSS enclosures](https://www.rssboard.org/rss-specification) and [Atom links](https://www.rfc-editor.org/rfc/rfc4287), dates, explicit flags, season and episode numbers, chapters, images and transcripts. Retain unknown extension fields under size limits.

Respect HTTP validators and retry delays. Revalidate each redirect and media target. Bound XML, enclosure size, duration and disk reservations. Resume a partial file only when the remote validator still matches. Expose latest-N, cutoff, full backlog, manual selection, skip, retry, played-only retention and keep-forever. Link per-user queues, position and bookmarks to the [book and audio model](11-books-and-audio.md) and P15 playback. Publish optional subscriber-scoped RSS with revocable access and stable enclosure IDs.

## 14.3 · Resolve presets before acquiring bytes

Compare [Pinchflat](https://github.com/kieraneglin/pinchflat) channel, Shorts, livestream, quality refresh and SponsorBlock behavior with [ytdl-sub](https://github.com/jmbannon/ytdl-sub) multi-source shows and naming. The [importer](../../crates/monarr-arr/src/domains/youtube.rs) selects the final entry from a list of parent presets. Preserve the complete ordered inheritance graph, reject cycles and preview resolved templates, unsupported directives, collisions and changes. Make archive seeding idempotent. Verify a known archived video incurs zero downloads after two imports.

Report the built-in downloader and FFmpeg capabilities separately. The Rust worker can read scoped watch sessions and whole-file DASH streams, publish MP4 or MKV and save creator captions inside or beside the file. Check [native coverage](../NATIVE_MEDIA.md) for supported presets. Preserve provider access restrictions and report unsupported policies before starting a transfer.

## 14.4 · Publish and browse the archive

Exercise a configured MKV preset against the [native MP4 muxer](../../crates/monarr-arr/src/domains/youtube.rs). Derive extension, MIME type, quality and track inventory from verified output. Remux into the chosen container or hold the attempt. Persist P02 job ID, generation, driver, instance, remote reference and per-file evidence before publishing video, artwork, NFO and subtitles. Recover interrupted moves by digest. Use [Tube Archivist](https://github.com/tubearchivist/tubearchivist) as the baseline for searchable offline metadata, playback status and channel browsing. Apply P01 retention checks to every reference. Include a file shared by two subscriptions. A missing playlist entry cannot authorize direct removal. Require recoverable staging and an independent reference check before retirement.

## Local exit and rollback

Extend the existing fixture modules and run the relevant filters locally.

```sh
cargo test --locked -p monarr-arr --lib domains::feeds::tests
cargo test --locked -p monarr-arr --lib ytdl_sub
```

Add deterministic fixtures with 1,001 channels and 501 feeds, two playlists sharing one video, a repeated page token, a changed enclosure URL, an interrupted publish and a removed account. Require every enabled source visited once per cycle, no duplicate files, correct order and intact private boundaries. Check generated MKV and MP4 samples with `monarr media-verify`. Record any independent FFprobe reference versions and skipped cases.

Pause new fetches and retention on failure. Restore versioned presets and membership snapshots, keep verified files and reconcile incomplete manifests before resuming. Provider account and optional binary qualification remain separate [P17](17-release-readiness.md) evidence.
