# Embedded identifiers, watermarks and exact seeds

**Research and proposed policy** · Reviewed at `a8dda7f`. This supplements [Exact copies and new editions](mycelium-rescue-plan.md#exact-copies-and-new-editions) and [uploader permissions](mycelium-uploader-permissions.md#what-leaves-the-installation). The checks below describe a proposal for the isolated pilot. The experiment exercised the existing torrent builder and verifiers.

**One physical file, unchanged.** Apply the [one physical file rule](mycelium-rescue-plan.md#one-physical-file) throughout import, seeding, review and repair. Omit unnecessary identifying information from Mycelium’s own metadata. If disclosure of the original bytes is unsafe, withhold them from Mycelium. Preserve the existing file and outside seed jobs. No local sanitized version, temporary copy or clone.

There is an unavoidable tradeoff. Anyone who can completely reconstruct the original torrent can also reconstruct any identifier in its payload. Hiding a tag in Monarr, replacing it with zeros of equal length or keeping the missing bytes in a private patch cannot change what a successful recipient must receive. This also applies to an ordinary member who restores a previously approved release.

## Three decisions for every candidate

| Question | Evidence | What it controls |
|---|---|---|
| May these bytes and descriptions be disclosed here? | Permitted source, household consent, current restrictions, review of the proposed disclosure in this swarm | Sharing, including a zero-download local rescue. A hold always wins. |
| Can these files supply this exact release? | The target's accepted revision, original torrent, exact lengths, file roots and complete verified mapping | Cross-seeding, availability, 0 → 1 restoration, exact delivery receipts |
| Does this serve a distinct purpose for a viewer? | Reviewed cut, coverage, tracks, accessibility, presentation and quality | Edition grouping, duplicate rejection and eligibility for distinct outcomes |

A match can fail the first test. A mismatch can still belong to the same edition. **Unknown** is a useful outcome on each axis. A missing comparison file, unsupported parser or unverified explanation never establishes novelty or safety.

## Where the identifying information lives

| Layer | What might be there | Recommended treatment |
|---|---|---|
| Local bookkeeping and external torrent | Library paths, original names, tracker URLs, account passkeys, comments, source labels | Keep source restrictions locally. For a permitted new publication, build fresh allowlisted metainfo, manifest and search fields. Reuse an existing approved target as issued. A different local name can map to it without changing any file. |
| Extra file beside the media | A private note, artwork, log, subtitle or NFO | Leave unrelated files outside a new submission. For an existing target, distinguish extras from required entries. Skipping even one required sidecar makes the release incomplete. Check pack paths as well as file contents. |
| Container metadata | A personal comment, email, GPS location, writing application, track title, cover art or timed data | Review locally. A generic encoder label alone is weak evidence of a person. Removing even one tag inside the file changes the payload. [Apple describes movie and track user data](https://developer.apple.com/documentation/quicktime-file-format/user_data_atoms) and [timed metadata](https://developer.apple.com/documentation/quicktime-file-format/overview_of_timed_metadata). [FLAC comments](https://www.rfc-editor.org/rfc/rfc9639.html#section-8.6) can include vendor and user fields. |
| Structural IDs, accessibility and provenance | Segment references, chapter links, subtitle fonts, signed authorship and rights information | Preserve by default. A UUID can be needed to play linked segments in the right order. A font can determine whether subtitles render correctly. See [Matroska linking](https://www.rfc-editor.org/rfc/rfc9559.html#section-17) and [font attachments](https://www.rfc-editor.org/rfc/rfc9559.html#section-21.2). Revalidate provenance on any authorized derivative. |
| Picture, sound or a sequence of segments | A visible logo, a burned-in account label, an inaudible identifier or a personalized combination of media segments | A logo alone does not establish personalization. Hold known or credibly suspected personal marks and seek an approved source. No generic removal or clearance claim. |
| Recognition from the content itself | Identical file roots, matching pieces or a fingerprint computed by someone who already has a reference | No embedded field is necessary. A file match can establish a shared copy without identifying the person who provided it. Avoid adding a public fingerprint index or exporting private scan results. |

**Why a metadata scan has a hard limit.** [DASH-IF](https://dashif.org/news/watermarking-final/) and [ETSI TS 104 002, §§4–5](https://www.etsi.org/deliver/etsi_ts/104000_104099/104002/01.01.01_60/ts_104002v010101p.pdf#page=9) describe a delivery system where a sequence of alternate marked segments can represent an account, device or session. There need be no readable account tag. [ATSC A/335](https://www.atsc.org/atsc-documents/a3352016-video-watermark-emission/) describes data embedded in pixels designed to survive transcoding. [ATSC A/334](https://www.atsc.org/wp-content/uploads/2024/04/A334-2024-04-Audio-Watermark-Emission.pdf#page=8) describes marks in audio. These are examples of capabilities. They tell us nothing about the prevalence of personalized marks on a particular tracker or the contents of a member's file.

A watermark is added to a signal. A fingerprint can be computed from that signal later. [C2PA §12.2.3](https://spec.c2pa.org/specifications/specifications/2.5/specs/C2PA_Specification.html) describes both ways of associating media with an external record even across changed bitstreams. Stripping tags cannot guarantee unlinkability. Swarm membership and publisher attribution remain intentional.

## What Monarr verifies

[BEP 3](https://www.bittorrent.org/beps/bep_0003.html) covers pieces of a byte stream, which can span files in a v1 torrent. [BEP 52](https://www.bittorrent.org/beps/bep_0052.html) gives each nonempty file a SHA-256 Merkle root over 16 KiB blocks. The torrent infohash separately identifies the encoded `info` dictionary. Changing a top-level announce address alone can leave it unchanged. Changing a name inside `info` or adding fresh entropy changes the torrent identity while the file root can stay identical.

I ran a temporary Rust integration test in `monarr-maker` on disposable copies of [hdr-pq.mp4](../../crates/monarr-probe/tests/fixtures/hdr-pq.mp4). It used the real [Mycelium hybrid builder](../../crates/monarr-maker/src/lib.rs#L1013), [v1 piece verifier](../../crates/monarr-metainfo/src/metainfo.rs#L935) and [v2 Merkle verifier](../../crates/monarr-metainfo/src/metainfo.rs#L1058). Both verification columns compare the candidate to its **original** torrent.

| Candidate | File size | v1 passed | v2 passed | File root vs original |
|---|---:|---:|---:|---|
| Identical local copy under another name | 6,192 B | 1/1 | 1/1 | Same |
| One digit changed in the writing-tool label | 6,192 B | 0/1 | 0/1 | Different |
| Optional user data removed, parent size corrected | 6,095 B | Size mismatch | Size mismatch | Different |
| Larger synthetic control | 1 MiB | 64/64 | 64/64 | Same |
| One digit changed in the larger control | 1 MiB | 63/64 | 63/64 | Different |

**Reproduction details.** Use `MakeTorrentV2Options::swarm_preset` and `build_mycelium_file` with public name `media.mp4`. The sample ends in a 97-byte `udta` box within `moov`. Change the last digit of the harmless `Lavf61.7.100` label in one copy. Omit that box in another. Check that the `mdat` payload at byte offsets [44, 2288) stays equal in both. For the larger control, insert an inert `free` box before the trailing `moov` so the total reaches 1,048,576 bytes. Use the resulting 16 KiB piece size and repeat the one-byte edit. Compare each file against the original and a fresh build of its own. Every changed version passed its own new torrent. Even the renamed, byte-identical copy received different v1 and v2 infohashes when rebuilt with fresh entropy.

**What 63/64 means.** A client can theoretically reuse matching pieces. The edited file still cannot serve as a complete source for the original. Mycelium must stop before any repair or duplicate download. Repairing against the original would bring back the original tag. The same matching pieces can also reveal common content to someone comparing both torrents. Inserting data near the beginning can shift many boundaries, so this fraction predicts neither typical reuse nor privacy. [cross-seed's partial matching](https://www.cross-seed.org/docs/tutorials/partial-matching) illustrates the distinction between local reuse and downloading missing data. The experiment tested file verification only. It involved no network transfers, playback tests or personal watermarks.

## What the checkout does today

- **Packaging.** The [private preset](../../crates/monarr-maker/src/lib.rs#L129), [generic single-file name](../../crates/monarr-swarm/src/ingest.rs#L2088) and [metainfo validator](../../crates/monarr-swarm/src/backend.rs#L187) control the generated torrent. The “zero … watermarks” wording in [ingest](../../crates/monarr-swarm/src/ingest.rs#L23) applies to that envelope. The [import test](../../bin/monarr/src/runtime/swarm_bridge.rs#L1527) checks specific markers in torrent, manifest and search results. None of these steps sanitizes media.
- **Inspection.** [Source exclusions](../../crates/monarr-swarm/src/ingest.rs#L437) already apply to managed ingest. The [qBittorrent path](../../crates/monarr-swarm/src/ingest.rs#L572) projects selected facts such as height and codec. The [header reader](../../crates/monarr-probe/src/lib.rs#L301) uses at most the initial 128 KiB for Matroska and separate MP4 parsing. This evidence cannot clear a file for disclosure.
- **Matching.** [Single-file ingest](../../crates/monarr-swarm/src/ingest.rs#L1943) uses root and length and can take the first active match. [Pack matching](../../crates/monarr-swarm/src/ingest/season.rs#L56) accounts for repeated files. [Seed registration](../../crates/monarr-swarm/src/control.rs#L1031) checks the selected torrent and [assembled files](../../crates/monarr-swarm/src/peer_transport.rs#L2682). An unmatched file can reach [automatic publication](../../crates/monarr-swarm/src/ingest.rs#L2045) if enabled. Keep the [off default](../../crates/monarr-swarm/src/ingest.rs#L98).
- **Storage.** [Staging](../../crates/monarr-swarm/src/ingest.rs#L1304) can hardlink the library and seed names to one file. An in-place editor with either name can change both. The [detachment helper](../../crates/monarr-swarm/src/ingest.rs#L909) protects cooperating writers only. The [availability fast path](../../crates/monarr-swarm/src/peer_transport.rs#L1244) can rely on prior counts and lengths. A [piece read](../../crates/monarr-swarm/src/peer_transport.rs#L2522) verifies bytes and can fall back to a cached part. A same-length edit can leave a stale availability claim or the original data recoverable from cache.
- **Admission and credit.** [Incoming announcements](../../crates/monarr-swarm/src/capmail_bridge.rs#L1402) can reach the [searchable catalog](../../crates/monarr-swarm/src/db.rs#L383) before optional torrent validation. The [catalog edition field](../../crates/monarr-swarm/src/db.rs#L325) is text. The [transfer receipt cap](../../crates/monarr-swarm/src/pos.rs#L747) uses downloader and infohash. Neither supplies the reviewed equivalence decision needed for rescue rewards.

## Recommended pilot

### Keep the normal rescue fast

1. **Check permission first.** Enforce source restrictions and consent even on an exact match. A restricted source stays restricted through a rename, copy, remux or new torrent. Keep the original tracker and local path out of outgoing evidence.
2. **Inspect locally, read-only.** For a new publication, inventory required files, paths, attachments, tags at every supported scope and evidence of personalization. Bound parsing work and skip external references. Classify findings as ordinary, potentially personal, prohibited or unassessed. A short read, unsupported feature or parser error leaves the affected item unassessed. Display the field category and location locally. Keep raw values, screenshots, account strings and their hashes out of analytics, logs, manifests and public reasons. Show “No personal fields found in the inspected tags” with coverage and limitations.
3. **Reuse decisions for unchanged bytes.** Bind the review to the swarm, exact approved file set and revision, inspection coverage and policy version. Repeat local source and consent checks for each holder. Reuse an applicable review when the verified bytes agree and no new concern exists. Require no fresh human review on every handshake. Never let a cached clearance override a new hold.
4. **Pin the target.** A ready rescue verifies every required file against that particular signed release before registration. A mismatch stops the job. No selection of another alias, repair download, publication or new charge follows from the original click.
5. **Authorize new releases separately.** Show the operator the final file list, outgoing descriptions, limits of inspection and attribution. Require the existing [uploader grant and independent review](mycelium-uploader-permissions.md#reuse-one-catalog-decision). Enforce the decision before indexing on manual, automated, backfill, CAPMail, mirror and revision paths. A receiver can verify the approval and metadata before fetching. Validate the received bytes before offering service.

### What the operator sees

| Private result | Available action |
|---|---|
| **Exact match · Sharing permitted** — All required files verified against this release. | **Seed existing release** within the agreed limits. |
| **Exact match · Privacy hold** — A track contains a potentially personal field. Nothing has been shared by this job. | **Review locally** or **Keep private**. Never echo the value in a notification. |
| **Different file · Same edition** — Only the container label differs. This copy cannot restore the requested torrent. | **Check for a matching release**. Reuse these exact bytes only if permitted. |
| **Personalized source suspected** — The available checks cannot clear this copy. | **Keep private**. Preserve existing external seeds. |

If the concern is only what appears on a household screen, hide the field in that view. This preserves exact seeding wherever disclosure of the full file is permitted. Anyone receiving the file can still inspect it. If another torrent requires an edited version of the file, decline that match. Never create a second file to satisfy it.

### When there is a concern

**Local first.** Pause affected Mycelium jobs that would expose the flagged bytes. Leave independent tracker jobs and their files untouched. Keep reasons private. A private finding about one source does not prohibit an unrelated holder's independently permitted copy. If the concern is intrinsic to the exact payload, route it confidentially through the existing release review so a ruling can cover every alias carrying it. Do not copy the finding into a public report or circulate the disputed file to prove the problem.

**A release hold covers every Mycelium transfer path.** Use the existing quarantine and transfer controls. Suppress offers, search results for restricted entries, grabs, repairs, reannouncements, availability, cached metainfo and cached piece service. Stop in-flight work, invalidate stale grants and reject retries after restart. A privacy pause creates no misconduct finding, shortage reward or new service debt. Apply [existing settlement, appeal and refund rules](mycelium-rescue-plan.md#one-ruling-for-a-bad-upload). Recheck the exact files and current permissions before resuming. Withdrawal can limit future distribution. It cannot recall copies already received.

**If the community needs an alternative**, a different member who already holds a permitted, non-personalized source may propose it under ordinary review. The original holder keeps the original unchanged. Creating a second writable file, even one that initially shares disk blocks, would violate the storage rule. [Hardlinks and reflinks behave differently on writes](https://www.cross-seed.org/docs/tutorials/linking).

### Avoid a second edition by accident

The catalog should record **exact release**, **reviewed edition and covered files**, and **current sharing decision** separately. Give the reviewer three outcomes for a changed file.

| Evidence | Decision | Effect |
|---|---|---|
| Only a harmless tag, wrapper or filename differs | Same edition | Decline a redundant release. If an approved replacement is necessary, link it to the same edition with its own exact manifest and predecessor. |
| A distinct cut, restored footage, new accessible track or demonstrable quality improvement | Review the specific benefit | Approve a distinct edition only where the catalog policy recognizes it. A dropped language, broken subtitle or missing episode is a possible defect. |
| Differences unexplained, original absent, timing uncertain or evidence incomplete | Unresolved | Keep private pending review. No automatic merge, new credit or restoration. |

Use the [local duplicate review](../../crates/monarr-guardian/src/duplicates.rs#L104) as a starting point for candidate suggestions. Compare work and episode coverage, duration, edit order, audio and subtitle languages, default and forced flags, synchronization, chapters, fonts and HDR presentation. A known edit to an isolated optional field with all other bytes accounted for is strong evidence. For an ambiguous remux, optional local per-stream comparison can help. Monarr's [benchmark](../../crates/monarr-probe/examples/media_benchmark.rs#L268) maps audio and video only. [FFmpeg streamhash](https://ffmpeg.org/ffmpeg-formats.html#streamhash) ignores timestamps. Matching stream hashes alone can miss changed timing and omitted tracks. Avoid a swarm-wide perceptual matching service.

**Worked example.** The original *Winter Survey* has 0/5 verified members. A separately approved version without the personal comment has 5/5 on other members’ installations. Show both counts separately. If the original is still eligible, its request remains open. If restricted, suspend it and follow the existing deadlines. A viewer can choose the alternative explicitly. Its five holders cannot collect the original's [restoration bounty](mycelium-rescue-plan.md#funding-and-settling-a-restoration) or Restorer ribbon. Preserve the original publisher's attribution and record who supplied the approved replacement. Deduplicate overlapping member service, saves, campaign turns, subsidy limits and leaderboard outcomes across equivalent versions. Keep genuine independent deliveries in the transfer record. No extra reward for creating a variant.

## Acceptance checks before enabling sharing

| Test | Required result |
|---|---|
| Local rename plus an outside tracker marker, with unchanged permitted media | Exact target verifies. No marker in the new outgoing metadata, search result or logs. No new edition. |
| Personal marker in a late tag, attachment or required sidecar | Local hold even on an exact match. No leaked value. No claim that a general scan excludes signal marks. |
| Externally changed file of the same size, with a legacy cached piece | Invalidate availability. A hold blocks both read paths through restart. No implicit repair or edit to another linked path. |
| Ordinary linked segment UUID, subtitle font or generic muxer label | No automatic removal, personal accusation or strike. Preserve intended presentation. |
| Changed wrapper with identical audio and video but displaced subtitles | Hold for comparison. No automatic equivalence or restoration. |
| New infohash over identical files, or two proposals for the same replacement | Reuse the approved target or obtain one reviewed decision. No duplicated outcome, campaign, award or payment. |
| Receiver gets a signed record without current admission, or a stale approval after withdrawal | No searchable row, offer, cache service or automatic transfer. Existing restrictions survive replay. |

**Build order.** First test exact-target selection, private holds, cache suppression and admission on both ends. Next add bounded inspection for supported formats and evidence for reviewers. Measure false holds, missed synthetic markers by location, review time and unnecessary downloads. Keep export, cloning and media rewriting outside the rescue workflow. No separate penalty system, public scanner or new economy is required.
