# Verification after the consolidated handoff · 12 December 2026

[Task index](../README.md#delivery-sequence) · [Open work](../DELIVERY.md#open-checks) · [Previous delivery](delivery-2026-12-12.md) · [Reference backup observations](backup-replay-2026-12-12.md)

These checks use local working files on top of `4ef2e47`. Changes between builds matter. The macOS checks used disposable profiles on ARM64. The Linux checks used isolated AMD64 containers on the NAS with a read-only root, no host volumes, no external network, an unprivileged user and ephemeral credentials. No result changes live ownership.

## Catalog identity

**P07-A passed the scoped refresh case.** In [the special-episode test](../../../crates/monarr-media/src/tv_automation.rs), a TVmaze special changed number and another episode reused its number. The test now writes and verifies real file bytes and checks the stored file, provider aliases, monitored set, TVDB exclusion and manual fields after incomplete and conflicting refreshes. The metadata tests independently distinguish two remakes and decline ambiguous lookups.

**P10-A passed the scoped interruption case.** A child running [the occurrence importer](../../../crates/monarr-media/src/catalog_coverage.rs) exited with status 86 after file publication and before the node mapping. On reopen the one matching receipt recovered the intended mapping and saved event once. Matching bytes without a receipt and a changed file with a receipt stayed held. The earlier mapping, event and target-set controls also passed. These fixtures exercise publication and ownership. Music identification and playback need their own trials.

Repeat with `cargo test --locked --offline -p monarr-media --lib -- tvmaze_ remake catalog_occurrence`. The five occurrence cases and eight refresh and lookup cases passed in the focused runs.

## Compatibility backups

**P00-C, P07-E and P17-C remain partial.** The first new macOS executable had SHA-256 `5cff629bbe122a2f3b78afd6fed6d1ba281f7be3e84e14ace7c989e9f6078cd7`. Run [the HTTP and restore check](../../../scripts/verify_arr_backup.py) with `python3 -B scripts/verify_arr_backup.py --binary "$PWD/target/debug/monarr"` as an unprivileged user.

Both Sonarr and Radarr routes denied unauthenticated access, made two private database copies and returned the same two entries when storage changed to 0500. A new backup in that state returned HTTP 201 and a pollable failed command. No third copy appeared. Restoring mode 0700 allowed another backup. In each trial the second copy was 2,334,720 bytes. The check compared the file and private receipt, the listing and the command ledger after shutdown.

Opening that copy under a **separate synthetic configuration** twice retained the earlier completed command. The command that created the copy became terminal `orphaned` with a stable end time. Startup reconciliation is limited to incomplete Sonarr and Radarr backup commands during writable file-backed startup. Read-only inspection, completed work and unrelated commands are preserved. The compatibility API still lists database-only artifacts and exposes no database bytes or paths. The original reference results remain attached to their original builds.

## Consumer imports

**P08-F remains partial.** The [previous Linux candidate](delivery-2026-12-12.md#integrated-replay-after-the-tv-and-movie-changes) had SHA-256 `43f09c75c67204f24e3d93e12a99eafe68a2eab0b51ab1351d1956d56d44601b`. The following results apply to that executable and schema 0056. The private drivers were updated to assert the schema and inspect the progress journal. No interactive intervention was used.

| Real application | Plain and ZIP over NZBGet | Key rotation and removal |
|---|---|---|
| Sonarr 4.0.20.3014 | Both imports matched. Eight articles survived interruption while the ninth was in flight. Swapped middle offsets failed before export. | Both formats passed stale-client refusal and subsequent authorized import. |
| Radarr 6.4.4.10685 | Both imports matched. The additional locally bound job remained hidden from stale commands after restart. | Both formats passed stale-client refusal and subsequent authorized import. |

In each successful import one delivery and one accepted append yielded 16 completed articles and one file of 11,582,254 bytes. The independently read target SHA-256 was `a9fd3da8db9f7cd0d7d4935516075842b81c7fe1f42ae205486992a96425a2d6`. A forced application refresh with a stale key failed. After deletion the endpoint returned an empty 404. Direct listing, replay and hold changes were refused while access was missing. Reauthorization found the same paused job and no premature article transfers.

The [SABnzbd query-key restriction](delivery-2026-12-12.md#real-consumer-checks) remains. Keep the external server for both clients. The private client drivers, images and synthetic media are separate from the repository.

## Component checks

| Task | Verified result | Remaining check |
|---|---|---|
| P08-A | Seven [identity tests](../../../crates/monarr-arr/src/ops/seerr/auth.rs) passed, including ambiguous login, equal display names, disabled accounts, stale sessions, revoked invites and a forced vault write failure. A failed link leaves the old identity and credential intact. | Exercise distinct live identity providers and servers. |
| P09-D | Four [transcode and integrity cases](../../../crates/monarr-arr/tests/ecosystem_tests.rs) passed. FFmpeg 4.4 and FFprobe exercised two real conversions and a truncated output with valid probe metadata. The decoder refused it before publication. | Prove a single replacement search for confirmed damage and none for an absent mount. |
| P14-A | Explicit YouTube retention reached channel 1,001 and preserved the unrelated entry. Paging under churn, missing or changed files and rollback remain separate checks. | Verify ownership of sidecars and missing mounts across RSS and YouTube. Keep timers in preview. |

For the real decode cases put FFmpeg with libx264 and FFprobe on PATH, then run `cargo test --offline --locked -p monarr-arr --test ecosystem_tests -- --include-ignored tdarr_`. The negative case depends on exercising a real decoder.

## Native music and edition recovery

**P10-B passed its scoped check.** The catalog worker is included in the full and NAS builds. Runtime scanning requires `modules.music_catalog = true`. Four checks ran with the feature absent. With it compiled, [the runtime trial](../../../scripts/verify_music_catalog.py) booted a fresh disabled profile, enabled it for one scan and shut down cleanly. A disabled reboot left the scan state unchanged. The legacy `media_music` field did not activate the worker. [The two-disc test](../../../crates/monarr-arr/src/domains/music.rs) gave the same recording two separate obligations. Removing one file made only its occurrence missing.

**P10-C projection.** Six [projection cases](../../../crates/monarr-transition/src/lidarr.rs) used synthetic offline resources. They covered namesakes, a compilation, standard and deluxe editions, repeated recordings on separate discs and inconsistent IDs. The resource fields follow this [pinned Lidarr schema](https://github.com/Lidarr/Lidarr/blob/3331d8a80ddecc714e25d430763122e999583b82/src/Lidarr.Api.V1/openapi.json). An export is optional migration input. No external application is needed to run the catalog. The [subsequent staging test](#publication-and-reader-recovery) covers persistence and replay.

**P11-C is partial.** The [audiobook interruption](../../../crates/monarr-media/src/catalog_coverage.rs) recovered part seven of a ten-part edition after a child process exited. This proves the publication and mapping boundary. The acquisition, decoder and reader progress boundaries need their own checks.

## Offline recovery

**P17-C is partial.** The macOS candidate with SHA-256 `8b38347b0dd18a681795ed4d531043ee9790811577a756b287389dcdd15e5f0b` passed the [snapshot trial](../../../scripts/verify_offline_snapshot.py), [compatibility listing trial](../../../scripts/verify_arr_backup.py) and music runtime trial. With the source stopped and free of SQLite sidecars, `monarr -c CONFIG db snapshot --output DIR --key-file FILE` writes a **plaintext database** and a sealed configuration bound to its digest. Keep the whole directory private, the vault key separate and the live source untouched. `monarr db restore-snapshot --input DIR --output FRESH_DIR --key-file FILE` restores the exact database and recovered configuration without activation. The trial rejected a wrong key with a populated vault, swapped settings, a WAL, symlinks and occupied output. A missing configuration was never created. Media, download data and other external state still require independent recovery. Replay with work in flight remains open.

## Queue reply loss

**P08-F remains partial.** Twelve cold trials on the Linux candidate above covered plain and ZIP payloads for both reference applications under normal, revoked and lost-reply conditions. The lost-reply runs preserved one accepted append and one durable manifest through a daemon restart. The importer read the expected bytes and no article was fetched twice. After import the Sonarr fixture retained an extra `downloadClientUnavailable` entry without a download identifier. Radarr cleared its queue. Preserve that difference as an open compatibility finding. Neither application is part of the standalone TV workflow.

## Standalone TV with qBittorrent

**P07-B, P07-C and P07-D.** The [native TV driver](../../../scripts/first_library_tv.py) ran under [the isolated library trial](../../../scripts/verify_first_library.py) with `--tv-only`. Linux binary SHA-256 `43f09c75c67204f24e3d93e12a99eafe68a2eab0b51ab1351d1956d56d44601b` and two real qBittorrent 5.0.4 profiles used only synthetic media and a loopback indexer. Sonarr, Radarr, Seerr, Torznab proxy, SABnzbd and NZBGet compatibility probes all returned 404. The trial added Night Ferry, its two episodes and naming policy through Monarr. It used no source database writes or live library.

A lost add acknowledgement followed by an abrupt stop left one unconfirmed pack and a paused mirror. On restart E01 hardlinked to its seed. The occupied E02 destination retained its original bytes. Once the fixture released that path, another boot recovered E02 without another add. The better E01 release became current, stale import was refused and the old stream returned 404. Authenticated full and range bytes matched after further restarts. The seed identities, other episode, unrelated file and mirror survived. Two successful adds matched two accepted grabs. This verifies manual search and selection on an isolated profile. Automatic continuous monitoring against a live feed and the other delivery routes remain separate checks.

The focused [backlog trial](../../../crates/monarr-media/src/tv_automation.rs) also paged past earlier upgrades after database reopen and held an unavailable mount. The [request case](../../../crates/monarr-arr/src/ops/seerr.rs) reconciled nonconsecutive seasons across restart and a missing file. Per-change in-process events do not prove durable subscriber replay.

## Recovery and catalog components

| Area | Established | Remaining boundary |
| --- | --- | --- |
| P05-B and P05-E | The provider rejected expired and wrong-identity TLS peers before requesting an article. [Native repair](../../../crates/monarr-usenet/src/real_tools_test.rs) resumed between PAR2 repair and extraction from saved articles and rejected a damaged control. | Combine the interruption with a full scored pack, downstream readers and measured resource pressure. |
| P12-A and P12-C | [Catalog and playlist database tests](../../../crates/monarr-db/src/catalog_coverage.rs) preserved anthology membership, decimal chapter identity and translation separation. | Qualify archive decoding, publication and progress readback. |
| P13-A | The [restricted-record test](../../../crates/monarr-web/src/tests.rs) checked cached listings, metadata, artwork and authorization changes with inert fixtures. | Keep the catalog disabled while checking each remaining surface. |
| P13-C and P13-D | A [calendar snapshot](../../../crates/monarr-core/src/arr/sports.rs) round-tripped provider IDs, variants, rescheduling and cancellation. Replayed full-event coverage stayed distinct from highlights. Invalid restored coverage was refused. | Wire actual approved replay acquisition and DVR ownership before allowing a timer. |
| P15-A, P15-C and P15-D | The [playback test](../../../crates/monarr-mediaserver/src/lib.rs) exercised a verified descriptor and grant revocation. Three Plex tests and separate [DVR](../../../crates/monarr-livetv/src/dvr.rs) and [VOD](../../../crates/monarr-livetv/src/vod.rs) checks passed, including remux interruption and repeated registration. | Check the served player and a real overlapping channel schedule. |
| P16-E | [Retention checks](../../../crates/monarr-arr/src/ops/maintainerr.rs) held late watch activity, changed revisions and removed rules. Interrupted staging could be reversed with aliases intact. | Keep irreversible cleanup disabled pending integrated inventory and client readback. |

## Five routes on one executable

Linux AMD64 executable `e0cf49e1c785cd87c51c839285222125a1703b841330a383396c4a546ce1ea31` used the NAS preset with Usenet, transcoding, media serving and notifications enabled. The [library trial](../../../scripts/verify_first_library.py) used the same generated Night Ferry and Glass Harbor files in five disposable runs. Each kept a paused sibling, recovered E02 after interruption, kept HD and UHD separate, upgraded E01 and rejected a late movie downgrade. The final four full and ranged streams matched their control bytes. Five delivery receipts remained across replay. Restored database copies booted and played the same library. These were local binaries from the working tree before later queue and database changes. A different binary needs its own affected checks.

| Route | Direct observation |
| --- | --- |
| qBittorrent 5.0.4 | Two isolated profiles preserved the seed and mirror. A further TV-only run with `--tv-only --tv-check` admitted only category `tv` on a read-only client. The mirror had no permitted write category. Credential input and capability inspection left the database and torrent lists untouched. |
| Transmission 4.0.6 | Two profiles reused the same numeric ID for different hashes. A missing sibling held the unconfirmed intent. Recovery preserved both source sets. |
| Native Usenet | The secondary provider supplied just the missing E02 article. |
| NZBGet 26.3 | [Protected delivery](../../../scripts/first_library_protected.py) refused a forged GUID and stale or missing approval. One accepted pack survived reply loss. At the E01 interruption there was one manifest and one grab record. |
| SABnzbd 5.1.3 | The protected feed also completed through this independent queue with a paused control. The same replay, manifest and playback checks passed. |

The protected feed uses Monarr’s own indexer interface. The backup paths labeled Sonarr and Radarr exercise Monarr’s optional compatibility routes. None of the five runs launched an external *arr manager.

## Reader and processing checks

On macOS candidate `d930d696639ab7a13f7c2b59cc791f851a49f492f2ad39eb5ffb930302777543`, [the reader trial](../../../scripts/verify_reader_check.py) ran the actual `reader-check --input FILE` child. EPUB order matched the package spine. Two CBZ controls, one with a ComicInfo count, matched pages 1, 2 and 10 in numeric order with decoded RGBA digests. Missing spine or declared page, malformed XML, truncated PNG, duplicate names, unsafe member paths, PDF and symlink inputs all failed. Source identity and digest were checked independently. The current scope covers EPUB and CBZ only. PDF is held for a separately qualified reader.

The [chapter reference](../../../scripts/verify_audiobook_chapters.py) exercised M4B chapter transitions and multipart MP3 using FFmpeg and FFprobe 4.4. A partial indexed MP3 retained its original reported duration, so the check measures decoded samples. The overlong chapter case compares against playable audio duration. All controls then passed. This is decoder evidence. These checks alone do not authorize acquisition or imply that an external reader has saved progress.

Six focused [subtitle checks](../../../crates/monarr-postprocess/src/postprocess.rs) covered interrupted publication, restoration of a trusted prior version, manual edits, missing identity and duplicate suppression. The native rename check in [publication.rs](../../../crates/monarr-media/src/sonarr_radarr/publication.rs) preserved a seed and sidecars across reopen and refused conflicts. Three further [timing checks](../../../crates/monarr-postprocess/src/audio_sync.rs) rejected ambiguous repetition and insufficient evidence, confirmed signed offsets, and ran FFmpeg on generated bursts and silence. Silence preserved the playable sidecar.

The [offline recovery trial](../../../scripts/verify_offline_snapshot.py) subsequently moved the source profile out of reach, restored a database containing pending work and an encrypted vault entry without activation, and refused duplicate restore. A separate media file was never bundled. The full independent service restart with pending remote effects is still open.

## Catalog and feed replay

The [music projection](../../../bin/monarr/src/lidarr_preview.rs) was written twice to a disposable catalog. Artist and release identities, monitored obligations and missing positions survived database reopen. A remote `hasFile` flag never proved local bytes. The [artist inspector](../../../crates/monarr-arr/src/domains/music.rs) also filtered by edition and language and rejected a symlink escape. The CLI itself only previews an offline export.

Fourteen [reader and request staging tests](../../../crates/monarr-transition/src/harvesters.rs) passed with independent synthetic SQLite inputs. Repeat imports of both request sources and different book editions preserved counts and held conflicts. Unrelated or unrecognized inputs did not become writable destinations. Scanning a source grants no privileges.

The [YouTube engine](../../../crates/monarr-arr/src/domains/youtube.rs) resumed a snapshot larger than 64 entries, rejected mismatched or gapped cursors and preserved repeated entries. The [occurrence store](../../../crates/monarr-db/src/playlist_occurrences.rs) withstood duplicate tokens across accounts. The [podcast cases](../../../crates/monarr-arr/src/domains/feeds.rs) covered 304, repeated GUIDs on different feeds, changed URLs and validators, and interrupted downloads. The [recycling checks](../../../crates/monarr-arr/src/domains/feed_recycle.rs) covered a database abort after a move, the original and companion files, an absent mount and an intervening occupant. Keep automatic purge disabled.

## Publication and reader recovery

These macOS tests used disposable databases. The per-task results cover the stated files and workflow boundaries. They do not qualify live services.

* **Music.** The [shadow import](../../../crates/monarr-transition/src/lidarr.rs) now stages the artists, compilation and editions twice. The tests `lidarr_shadow_stage_apply_and_replay_preserves_namesakes_compilation_editions_shared_recordings_and_missing_set` and `lidarr_shadow_stage_refuses_ambiguous_redirect_without_writing_db` passed. Repeated recordings preserved distinct disc positions. No request, transfer, grab or media file was created.
* **Books and illustrated editions.** The [occurrence recovery tests](../../../crates/monarr-media/src/catalog_coverage.rs) passed after child process exits for part 7 of a ten-part recording, a six-issue anthology, and chapters 10 and 10.5 in separate translations. The [snapshot tests](../../../crates/monarr-transition/src/harvesters/illustrated.rs) preserved source-qualified identities, issue labels and manual decisions on replay. They exercised normalized read-only input. Import from a vendor database, content validation at acquisition and a reader’s progress sync require separate evidence.
* **Readers.** [SQLite receipts](../../../crates/monarr-db/src/reader_deliveries.rs) survived reopening. [The delivery coordinator](../../../crates/monarr-arr/src/domains/reader_delivery.rs) refused a target from a different reader and resumed an uncertain refresh with readback. [HTTP tests](../../../crates/monarr-arr/src/domains/reader_http.rs) used two loopback implementations. They exercised authentication, explicit scan permission, progress, redirect refusal and size limits. The reference shapes came from [Komga book details](https://komga.org/docs/openapi/get-book-by-id/), [Komga library scan](https://komga.org/docs/openapi/library-scan/), [Audiobookshelf media progress](https://api.audiobookshelf.org/#get-a-media-progress) and [Calibre’s machine-readable list](https://manual.calibre-ebook.com/generated/en/calibredb.html). Calibre has a parser only. Independent reader processes and saved-page recovery on actual clients remain open.

## Routing and access checks

* **Indexers.** The [proxy fixture](../../../crates/monarr-indexers/src/proxy_tests.rs) exercised authenticated proxy changes across reopen and a redirect between two origins. The [history projection](../../../crates/monarr-db/src/indexer_history.rs) recorded the accepted grab and excluded competing attempts. Three [route checks](../../../crates/monarr-web/src/prowlarr_routes/history.rs) verified pagination, filtering, redaction and authentication. The combined imported-profile comparison with an independent provider remains open.
* **qBittorrent.** The [routing tests](../../../crates/monarr-media/src/torrent_recovery_tests.rs) rejected unknown or invalid pins, refused a duplicate already present on a sibling and reconciled the chosen account when a mirror appeared after a lost reply. A [database race](../../../crates/monarr-db/src/torrent_attempts.rs) admitted only one automatic reservation across two clients. A separate recovery test held the covered episode but still imported the missing one.
* **Restricted data.** Two [MCP tests](../../../crates/monarr-mcp/src/restricted_tests.rs) covered guessed IDs, listings, searches, resources and permission downgrade. A [media-server test](../../../crates/monarr-mediaserver/src/lib.rs) checked revocation after playback was established. Retain the disabled default pending complete export, log and in-flight stream checks.
* **History.** Three [Plex projection tests](../../../crates/monarr-plex/src/history/projection.rs) isolated users and servers and represented a missing last page as unknown until replay completed. Validate the served dashboard, exports and alerts independently.

## Playback and scheduling

The [Usenet scheduler](../../../crates/monarr-usenet/src/scheduler_tests.rs) completed 11,534,336 decoded bytes in two groups with 88 article calls. The sample recorded four peak connections, eight concurrent articles, 32 actor-delay samples between 6 and 4,095 µs and 33 playback admission samples with a 25 µs maximum. The separate cancellation trial admitted a queued playback permit in 85 µs and returned capacity after cancellation in 1,478 µs. These are measurements of admission on this host. Playback startup under mixed load and performance against an agreed installation budget are open.

The [DVR arbitration tests](../../../crates/monarr-livetv/src/dvr/sports.rs) refused obsolete schedules, replay conflicts and a busy tuner. They preserved interrupted captures and prevented a second grant after reopening. Four [playout checks](../../../crates/monarr-livetv/src/playout.rs) exercised approved roots, swapped paths, fallback and a verified file descriptor. [FFmpeg decoded synthetic audio](../../../crates/monarr-livetv/src/playout/decode_tests.rs) at the projected position across a daylight-saving change. End-to-end guide and stream clients still need a trial.

The [browser driver](../../../scripts/verify_globe.cjs) used the served UI from macOS binary `d930d696639ab7a13f7c2b59cc791f851a49f492f2ad39eb5ffb930302777543`. Chrome loaded five assets, recovered WebGL context, handled keyboard, touch and reduced motion, and left zero attributed animation callbacks after each of three closes. Opening took 443.46, 101.14 and 76.52 ms. Median and p95 frame intervals were both 16.7 ms over 63 samples. After forced collection, JS heap increased from 2,732,668 bytes before first open to 5,146,712 bytes after the third close. The final two close samples had 2,006 DOM nodes each. Longer retention and a matched comparison are open.

## Scheduled TV and recovery

The Linux executable for these trials had SHA-256 `a634692fc8cf695c4fbbd62289e5abfdd2cf9bdaee0b8ab70980d2716aefc44e` and SQLite schema 0058. The [native pilot](../../../scripts/verify_first_library.py) ran as a nonroot user with no external network, disposable storage, a direct loopback feed and two actual qBittorrent 5.0.4 profiles. No external *arr ran. The profiles represented separate owners. Only the selected origin had a category write grant. All six compatibility probes returned 404.

* With `--tv-only --tv-check --tv-scheduled`, interactive search and the dry run agreed on the release, quality, score and policy revision with zero submissions. Scheduling was limited to one series and pinned to `origin`. A dropped reply left one durable submission. After restart E01 was hardlinked and an occupied E02 destination was left alone. After it became free, a further restart completed E02. The E01 upgrade left E02 playable. Manual reimport and client recheck of the earlier release produced no new publication. Full and range playback, original seeding files and the paused mirror survived replay.
* Adding `--tv-ambiguous` removed the instance pin. When the same hash appeared on the other profile after reply loss, two restarts retained a receipt needing review. Neither retry submitted a second torrent, claimed the mirror, imported a file or sent a notification.
* The combined movie and TV trials on this executable also passed with qBittorrent 5.0.4, Transmission 4.0.6, native NNTP, and protected feeds through NZBGet 26.3 and SABnzbd 5.1.3. They checked four delivered documents, four active files, five publication effects, a late movie downgrade, range playback, backup copies and restarts. All five trials additionally repeated an obsolete E01 manual import using the strengthened driver with SHA-256 `8283e915d6aa40849cc92f423cecfbc4c957806c3efb1fc8d85544f88f5a51af`. The movie grabs in these checks were interactive.

## Pilot and installation checks

The macOS executable had SHA-256 `3f3267aff3841d1d7a67db2c0e6eec3414d413c8237a7956b1e4b9b0e126f827`. All six [TV preflight cases](../../../scripts/verify_tv_check.py) passed including the [guide](../../TV_WITH_QBITTORRENT.md) profile, stdin credential, unknown and ambiguous owners, and sanitized sign-in failure. The standalone music scan ran between two disabled boots. The [offline restore](../../../scripts/verify_offline_snapshot.py) passed after moving the original profile out of reach. Pending work and sealed credentials were copied without activation. A second restore was refused. External media stayed outside the snapshot.

The [installation profile trial](../../../scripts/verify_installation_profile.py) used synthetic manifests with measured artifact identities. It rejected mixed identities and secret fields, held the affected dependency when a helper was disabled, and refused unsupported module and database configurations. No host was qualified.

The [local timing harness](../../../scripts/verify_local_performance.py) alternated three pairs against the macOS executable from [reader and processing checks](#reader-and-processing-checks). Each executable returned 102 verified authenticated responses. Times are milliseconds. Each pair used a fresh database followed by a reopening of that database.

| Executable and database | Median startup to ready | p95 startup to queue | p95 queue read |
|---|---:|---:|---:|
| Earlier, fresh | 379.526 | 536.298 | 0.578 |
| Current, fresh | 371.651 | 564.543 | 0.484 |
| Earlier, reopened | 111.068 | 114.297 | 0.490 |
| Current, reopened | 108.502 | 114.214 | 0.529 |

Three pairs cannot establish a speedup or a release threshold. Device, browser, mixed playback and repair pressure, and matched original-service measurements are still required.

## Scoped controls and recovery

* **Acquisition.** The [interactive catalog tests](../../../crates/monarr-media/src/sonarr_radarr/catalog_search_tests.rs) refused ambiguous and unmonitored selections before querying providers. The [target validator](../../../crates/monarr-db/src/catalog_coverage.rs) checks the item's own monitored ancestry. An incomplete manga fixture exposed a missing parent. With the two translated editions explicitly present, reopening recovered the exact chapter. A separate negative test confirmed that an orphan chapter receives no publication.
* **Requests.** The [availability worker](../../../crates/monarr-arr/src/ops/notifiarr/availability.rs) held changed owners, disabled accounts and malformed timestamps across database reopen. An unrelated eligible recipient remained deliverable. The locked database in the first trial was traced to the fixture retaining its authentication handle across the restart. The second run closed the old owners first. Full consumer replay still needs verification.
* **Corruption.** Repeated probe tests in [Checkrr](../../../crates/monarr-arr/src/postops/checkrr.rs) covered duplicate claims after reopening, changed bytes, a replaced inode, symlink substitution, missing evidence and probe failure. A separate [native search test](../../../crates/monarr-media/src/sonarr_radarr/integrity.rs) looked up the exact episode or movie and refused absent, ambiguous, superseded and unsupported files. Neither test proves automatic replacement. A [subsequent daemon trial](#reader-import-and-corruption-searches) used a real probe. Lost-response recovery is still open.
* **Ownership.** Four [eligibility checks](../../../crates/monarr-transition/src/eligibility/ownership_tests.rs) exercised colliding instance names, missing dependencies, stale discovery and unsupported sources. No activation, shutdown or changes to an existing installation were attempted.

## Scheduled movies and client retries

The [movie trial](../../../scripts/first_library_movies.py) used the same Linux executable as [scheduled TV](#scheduled-tv-and-recovery) and two disposable qBittorrent 5.0.4 profiles. The test first omitted the film's digital release date. Interactive search exposed the UHD option, while automatic selection withheld it. After supplying the date, a read-only preview matched the chosen title, indexer, quality, custom-format score and policy revision. It made zero submissions. The canary scheduled one UHD addition on the origin. The other client remained paused. HD and UHD stayed playable through replacement, replay and two restored databases. No external movie manager ran.

Run `verify_first_library.py --movie-scheduled` in the isolated library fixture. The driver SHA-256 was `f9eb3417eac462cb241dbfd8b6be45eca8aea68a55ecdc96a810c742723fb5a6` and the companion SHA-256 was `58969c1b18609b858a4e7c3d4f24399f087fd994f2f309eed4804275421abb89`. An earlier helper expected the original lost-reply indicator to be clear. The final trial required that marker to remain set throughout the movie check.

The local [Transmission replay](../../../bin/monarr/src/runtime/tests/verified_pack.rs) also compared generation-one retired receipts, re-added slots, a mirrored hash, a paused sibling, two tracker counters and the original seed identities after reopening. The retired rows were invisible to active queries. A matching current inode could identify an existing import. A different inode on the mirror carried no import receipt. This used a protocol fixture. Mixed resource pressure remains open.

The [native request tests](../../../crates/monarr-web/src/auth.rs) and [compatibility router](../../../crates/monarr-web/src/seerr_compat.rs) forwarded idempotency keys, refused conflicting or invalid values and preserved authenticated identity. The [runtime test](../../../bin/monarr/src/runtime/control_media.rs) kept a fixed service principal, reused one reservation for an identical request and refused a changed request with the same key. Five local [sidecar and policy checks](../../../crates/monarr-arr/src/domains/youtube.rs) covered language-specific subtitle publication, failed output, retry, occupied destinations and explicit format requirements.

## Reader import and corruption searches

The macOS daemon had SHA-256 `d96a381e4af6e70f406282e3195a765d6295f8b78d768450f383799f66051257`. Both checks used temporary roots and a local database.

* The [reader import trial](../../../scripts/verify_reader_import.py) supplied a damaged container and a valid file for each of EPUB books, CBZ comics and CBZ manga. The daemon refused damaged input without changing it. Valid files retained their bytes, received one exact node mapping and reported complete coverage. The provenance check reads the public `media_file_id`. Reopening and retrying kept one file and mapping. This run used the original shared TV and movie module controls. It does not establish standalone reader activation or remote progress.
* The [corruption trial](../../../scripts/verify_integrity_search.py) used FFprobe and an isolated indexer. Repeated failures against one verified source produced a single search. The durable claim suppressed another search across restart. Disabling the feature or removing the library root yielded zero searches. The original file remained intact. No download was submitted. Together with the [real conversion and truncation checks](#component-checks) this satisfies the local P09-D example. Delivery after an uncertain response, automatic replacement and mixed load require separate proof.
* In the [backlog test](../../../crates/monarr-media/src/tv_automation.rs), a 720p episode at its quality cutoff qualified through a higher custom-format score. Its recorded policy revision matched the RSS comparison. After reopening, the second page contained the two remaining targets. An identical manual attempt and a missing mount spent no further attempts. This covers the P07-B backlog example alongside the [scheduled daemon run](#scheduled-tv-and-recovery).

## Archive and library controls

* Four [native archive tests](../../../crates/monarr-usenet/src/owned_archive.rs) ran against the same macOS executable as the [reader trial](#reader-import-and-corruption-searches). They exercised a split ZIP, missing volumes, changed sources, unsafe roots and receipt replay. The [receipt reader](../../../crates/monarr-usenet/src/owned_archive/receipt.rs) rechecks file identity and digests. The [runtime adapter](../../../bin/monarr/src/runtime/bootstrap/torrent_archive.rs) and [selection tests](../../../crates/monarr-media/src/torrent_archive.rs) checked instance and attempt ownership, a private root and extracted file indices separate from client slots. A live client import and independently owned watch folders still require proof.
* The [music importer](../../../crates/monarr-media/src/catalog_coverage/track_proof.rs) checked MusicBrainz recording and release identities plus disc and track position in FLAC tags. Local tests accepted a matching disc, held wrong editions, ambiguous local IDs and absent tags, and recovered publication after interruption. The catalog tests do not prove acquisition or a complete audio decode.
* A [Plex sync](../../../crates/monarr-plex/src/history/projection.rs) partitioned identical external IDs by server and account. A missing page kept the total unknown across restart until a complete replay. The [aggregate route](../../../crates/monarr-web/src/plex_history.rs) rejected LAN bypass, untrusted scope, non-admin access and incorrect credentials. These are fixture checks. Real dashboard, export and alert consumers remain open.
* The [collections tests](../../../crates/monarr-arr/src/postops/kometa.rs) preserved a manual member and remote poster change through interruption and a truncated refresh. Repeated refresh produced one missing-item submission. [Invitation tests](../../../crates/monarr-arr/src/ops/seerr/auth.rs) exercised atomic rollback, concurrency, revoked identities and retry. They do not prove external grant recovery across multiple servers.
* The [incident worker](../../../bin/monarr/src/runtime/incidents.rs) used a loopback model. Changed approvals, stale replies, timeout and a simulated sidecar exit 78 prevented automatic action or retry. Interruption required explicit retry. Secrets were excluded from history. These checks qualify the local P16-D case only. No real authentication failure was induced and automatic repair remains off.

## Standalone libraries and catalog imports

* [Daemon feature selection](../../../bin/monarr/Cargo.toml) now separates the common media service from TV and movies. The macOS build with only `web,media-music,media-books,media-illustrated` had SHA-256 `c966c5e87eef464c22f78bbccbaa2a6e236fb585feaa1097bc65add877445add`. The three domains still have separate, default-off runtime controls. The [lifecycle test](../../../crates/monarr-media/src/catalog_runtime.rs) ran concurrent libraries, observed one shared completion loop, stopped one domain while retaining another and drained the last loop. An isolated scan remains a read-only inspection. These tests do not authorize background searches.
* The [music trial](../../../scripts/verify_music_import.py) published tagged FLACs one at a time. The optional authenticated GET routes reported one available track and one missing, then both mapped. The trial compared album, track and track-file IDs, paths, sizes and relationships across restart. Wrong credentials and writes failed. The [scan trial](../../../scripts/verify_music_catalog.py) confirmed that a disabled catalog did not advance on reboot. Neither trial needed a Lidarr process. Scored release selection, transfer recovery, full audio comparison and independent command clients need separate checks.
* The [audiobook trial](../../../scripts/verify_audiobook_import.py) used a real ten-part MP3 edition, a distinct M4B part and a chaptered single M4B. The daemon checked parent editions, track order and decoded duration. Swapped tracks and truncated MP3 and M4B inputs failed before publication. A first fixture omitted the single chapter's edition and was correctly refused. After linking the edition the imports, restart and repeat checks passed. This is manual import with generated media. The earlier interruption test covers a different process and does not prove a combined acquisition and recovery.
* The [reader trial](../../../scripts/verify_reader_import.py) passed with EPUB, comic CBZ and manga CBZ in the same build. Library tests compared verified disk evidence across editions and languages. The scripts seed local catalog identities. Independent reader progress and full automatic acquisition are open.

## Processing and restart checks

* On macOS, the default build with SHA-256 `6527452db0558701088021cafcb5edee8be08b1901e50f8fa9e5b0d78b20348b` passed the [torrent archive](../../../scripts/verify_torrent_archive.py) and [watch directory](../../../scripts/verify_archive_watch.py) trials. The first used a local qBittorrent protocol fixture, the Monarr archive worker and a two-episode ZIP. Each episode imported once across restart. The seed and neighboring release stayed unchanged. The second extracted into private storage only and wrote one durable receipt. Disabled and locked runs, mixed groups and a symlink produced no publication. An initial count included the extractor's own receipt as a payload. The corrected check verifies the receipt and both files separately.
* [Owned archive tests](../../../crates/monarr-usenet/src/owned_archive.rs) covered a split ZIP, changed inputs, replay, watch-directory identity and hardlink refusal. The [native stream trial](../../../crates/monarr-usenet/src/real_tools_test.rs) rejected a bad trailer after processing multiple members. Subsequent [watcher checks](../../../bin/monarr/src/runtime/bootstrap/torrent_archive/watch.rs) held a disappeared output and a changed scratch directory. Repeat the full daemon trials after those changes. An official torrent client with an archived pack is still a separate check.
* The [TV rename test](../../../crates/monarr-media/src/sonarr_radarr/publication.rs) reopened an independent SQLite copy after a selected rename. Both seeds, the second episode, unowned artwork, registered subtitle paths and inode records survived. Replaying a stale path or a rename to itself left the files untouched. The [backup API trial](../../../scripts/verify_arr_backup.py) checked listing and restoring a command artifact separately.
* [Guardian](../../../crates/monarr-guardian/src/tagging.rs) rechecked generation, mirror, pending cross-seed, protected binding and active import during inventory. The [router](../../../crates/monarr-clients/src/safe_remove.rs) rejected revoked authority and preserved a new hardlink created between client detach and local cleanup. The [post-processing tests](../../../crates/monarr-postprocess/src/worker.rs) checked expired, canceled and reassigned claims and prohibited a dry-run install. Subtitle blacklist checks preserved an edited or ambiguous file.
* The [native scheduler](../../../crates/monarr-usenet/src/scheduler_tests.rs) ran an urgent request under playback pressure, canceled it and reopened. This single fixture used two concurrent article permits, one active article body at peak and five provider calls, three before restart. It measured 78 µs waiting for playback, 4,463 µs of database queue delay and 1,516 µs to cancel. These are observations from a synthetic run. The intended installation still needs agreed limits and a matched load trial.

## Requests, playout and cold restore

* [Availability](../../../crates/monarr-arr/src/ops/seerr/availability_tests.rs) advanced the approved seasons 1 and 3 only as their files became available. Losing an episode after restart returned the request to partial availability. Pending and denied requests stayed unchanged. Three distinct transitions persisted without a repeat effect. Delivery to each actual recipient and channel remains open.
* [Feed retention](../../../crates/monarr-arr/src/domains/feed_recycle.rs) guarded a materialized file shared between RSS and YouTube. After the sharing constraint cleared, a forced database failure restored the staged file and companion. One subsequent attempt completed. The [engine trial](../../../crates/monarr-arr/src/domains/youtube.rs) included a missing mount, a changed inode, an additional link and a similar filename. An old enclosure download could not overwrite a newer URL or an operator skip.
* [Virtual playout](../../../crates/monarr-livetv/src/playout.rs) resolved guide and tuning information against the active or pending revision and its allowed roots. An unavailable file hid its title. The [decoder](../../../crates/monarr-livetv/src/playout/decode_tests.rs) checked the position on reopening across a daylight-saving transition. The separate HLS tests checked file replacement, seek, a pending master playlist and access revocation. A served browser and a running recorder still require separate evidence.
* The [cold restore](../../../scripts/verify_offline_snapshot.py) retained seeded work and claims, queue pause state, a held effect, a staged move record and the registered media identity while the original directory was unavailable. The source remained unchanged and a duplicate restore failed. Media bytes were checked separately. The restored profile stayed inactive, so live reconciliation, externally visible delivery and changing the installation owner remain open.
* The [Plex watchlist test](../../../crates/monarr-media/src/tv_automation.rs) removed a list entry after restart and verified the monitored series, episode and library file remained intact. No search or transfer followed. The [overlay preview](../../../crates/monarr-arr/src/postops/kometa.rs) left the originals directory, remote poster and state rows untouched.

## Inventory after the library split

The local Rust and Python inventory commands agreed on source SHA-256 `9894c748e3e64b47593cdce812a2812cb403575197fe513bc52b75a06962e69c` with migration 0059 present. The [fixture index](fixtures.csv) contains 512 links across 71 of 95 workflows. The [operation matrix](API-matrix.csv) still has 1,015 operations. Monarr exposes 215 matching method and path pairs, including eight music reads. The remaining 800 operations and the 48 outside the versioned matrix require consumer review. Neither count establishes equivalent authorization, side effects or recovery.

## Native archive restart

The [isolated worker check](../../../scripts/verify_native_archive_pair.sh) and [first library](../../../scripts/verify_first_library.py) ran with `--native --native-archive` on Linux AMD64. The tested Monarr binary had SHA-256 `a634692fc8cf695c4fbbd62289e5abfdd2cf9bdaee0b8ab70980d2716aefc44e`. The worker and daemon used a private memory volume, separate networkless containers and synthetic NNTP servers. The only extractor was Monarr’s `monarr-archive` worker. This test required no PAR2 repair or external media manager.

The daemon stopped after ZIP verification and before consumption. Each successful download retained its verified manifest. The corrupt control published none. The backup supplied just the missing second episode article, with no second fetch of completed articles on reopening. One blocked destination held the second import until recovery. Both film tiers and a subsequent episode upgrade completed. After replay there were four acquisitions, four current videos and five notification receipts. The unrelated paused job, old episode and late film controls remained untouched. Two scoped copies restored, booted and played their media. The two containers and shared temporary volume were removed.

This passes P05-E for the verified ZIP path. Scheduling under sustained load, optional hooks and early unpack need separate checks.

## Unavailable mount and recovery

The [integrity and replacement test](../../../scripts/verify_integrity_search.py) ran against the macOS daemon with SHA-256 `6527452db0558701088021cafcb5edee8be08b1901e50f8fa9e5b0d78b20348b`. It renamed the isolated movie root out of the configured location, scanned while unavailable and stopped the daemon. The library record and catalog association survived. There were no search calls, claims, bindings or grabs. After restoring the same directory and restarting, a new scan used FFprobe, confirmed healthy bytes and preserved the file’s checksum, device and inode. The two separate corruption controls still returned one search across retries and restart when enabled and zero when disabled.

Together with the [selected rename on a restored copy](#processing-and-restart-checks) and [two independent restores](#native-archive-restart), this covers the P07-E checks in local fixtures. The mount simulation used directory relocation. Actual NAS loss, network filesystem recovery and parity of every operator command need separate qualification.

## Five native acquisition paths

The macOS build with only `web,media-music,media-books,media-illustrated` had SHA-256 `2608763019de4908d976aeae2efeb1b0d6ec2d660f1a3b035ca0a1ffc855f2a4`. The shared media library supplies indexer and BitTorrent support. This executable had no TV or movie manager. The following trials used real Monarr HTTP handlers, isolated databases and local Torznab and qBittorrent protocol simulators. No separate media manager ran.

| Workflow | Verified boundary |
| --- | --- |
| [Music](../../../scripts/verify_music_acquisition.py) | A monitored track with a native lossless profile was selected, scored and grabbed. The proof required matching FLAC tags. The wrong edition and source seeds stayed intact. Reopening retained one file and one client submission. |
| [Audiobooks](../../../scripts/verify_audiobook_acquisition.py) | An approved chapter mapped to its tagged M4B. Stale policy, disabled chapter and conflicting selections could not dispatch. The mapping survived restart. |
| [Books and illustrated series](../../../scripts/verify_reader_acquisition.py) | Separate EPUB, comic CBZ and manga CBZ cases used explicit monitored nodes. Validation preceded publication and each mapping survived reopening. |

The controls distinguish missing authorization, unknown nodes, invalid choices and stale approval. These checks cover an individual track, edition, chapter or issue. Multi-disc recovery, six-issue publication and interrupted part seven still have their own acceptance checks. A simulated client cannot prove an installation’s credentials or storage layout.

The [database reservation tests](../../../crates/monarr-db/src/catalog_coverage.rs) exercised different hashes, torrent and Usenet contention, disjoint tracks and retry after release. The [recovery tests](../../../crates/monarr-media/src/recovery.rs) preserved increasing retry intervals across unsuccessful attempts after a partial import, cleared completed work and kept an active download out of failure backoff. The [movie checks](../../../crates/monarr-media/src/domain_automation.rs) held ambiguous admissions, preserved separate editions and allowed a valid alternative after failure.

## Request readback

The opt-in [request routes](../../../crates/monarr-web/src/seerr_compat.rs) now read the same bounded snapshot for a list, count or individual request. Local tests covered disabled access, authorization, duplicate or malformed records and a page beyond row 500. The service refused a snapshot exceeding its safety limit. The Rust and Python inventory tools agreed at source digest `36e1d37e7672bd0450ff1d3137dacf0bf00a1f32b069eb1a21b4ac5b98374d4f`. The two additional reads bring the count to 217 candidate method and path matches out of 1,015. There are 798 unmatched operations and 48 outside the versioned matrix. This is a routing inventory. External client readback and authorization changes over restart still require comparison.

## Collections and interrupted playback

The [trade driver](../../../scripts/verify_trade_acquisition.py) submitted an approved six-issue CBZ through the isolated book, music and illustrated build from [the earlier trial](#five-native-acquisition-paths). A single transfer, file, mapping and publication record survived daemon restart. Invalid selections failed before client admission. Independent [publication tests](../../../crates/monarr-media/src/catalog_coverage.rs) covered exit between installation and mapping, interruption on chapters 10 and 10.5, separate translations, partial replacement and a conflicting file. The combined test still needs to run a replacement through the same public scoring route.

Two disposable [reader snapshots](../../../crates/monarr-transition/src/harvesters/readarr.rs) reused one work and edition ID. A mixed source included same-title translations, ebook files and two narrators. Seven staged rows remained seven on the second pass. The test checked file identities and contents, kept ambiguous evidence unresolved and assigned no roots. The [nested library test](../../../crates/monarr-media/src/catalog_coverage.rs) independently kept book, audio and illustrated scans apart. Real installation root mapping remains unverified.

The [feed restart proof](../../../crates/monarr-arr/src/domains/feeds.rs) interrupted a PCM enclosure, changed its URL and ETag and reopened the database. The retry retrieved the complete replacement once. The bytes matched, FFprobe accepted the output, a sibling stayed untouched and two users retained distinct positions and completion states. The new origin received no old credentials. Queue history and catalog metadata excluded the planted secrets.

A browser using the staged UI and isolated daemon created an artist, an edition and its first track, then reloaded the catalog and changed monitoring. The [browser driver](../../../scripts/verify_catalog_ui.cjs) verified parent, track and disc numbers against native HTTP readback. Separate [control tests](../../../bin/monarr/src/runtime/control_media.rs) rejected missing parents, duplicate track positions, malformed requests and stale profile grants. This trial used an asset override. Shipping the browser bundle requires a separate size check.

## Calendar and tuner recovery

The [calendar checks](../../../crates/monarr-core/src/arr/sports.rs) kept two same-name games distinct through offset changes, blocked stale schedules, suspended postponed events and retained earlier recordings on cancellation. The [DVR runtime checks](../../../crates/monarr-livetv/src/dvr/sports.rs) rechecked the current kickoff and completed replay at launch and left ordinary timers alone. [Recovery](../../../crates/monarr-livetv/src/dvr.rs) linked a verified marker to the intended event and refused stale and ordinary recordings. The separate archive search and full-event publication path still needs a joined trial.

Two viewers and one recording shared a channel under one tuner permit. A competing channel produced no second upstream while the permit was occupied. The [regression](../../../crates/monarr-livetv/src/dvr/tuner_tests.rs) reproduced a client waiting forever on a retired session. The [stream hub](../../../crates/monarr-livetv/src/proxy/hub.rs) now signals teardown to waiting clients. Nine targeted sharing, cancellation, remux and ownership checks passed. A separate [VOD replay](../../../crates/monarr-livetv/src/vod.rs) kept one registration and refused partial output.

## Inventory controls

The [paired inventory driver](../../../scripts/verify_arr_coverage.py) ran six synthetic comparisons against the local Rust evaluator. Both agreed on the baseline, a positive example and its dependencies, transitive invalidation, unreachable sources, rejected backups and stale evidence. These controls exercise the decision rules. The [real backup findings](backup-replay-2026-12-12.md) still stand.

## Delayed decisions and receipts

The [pending-release tests](../../../crates/monarr-media/src/pending_releases.rs) exercised a TV pack with an individual episode and competing film editions after a profile revision. The delayed preview and interactive review agreed on the approved revision, score and exclusions. Concurrent dispatch produced one winning grab. After reopening, the accepted history row and provider totals matched the receipt. The failed movie attempt remained separate. The checks also inspected the aggregate output for title, download and credential fields. A repeated film result from alternative queries now retains one provider identity.

## Native browser and desktop trials

The full macOS executable had SHA-256 `51c83a07de3adf86919318b5c1b49826715b73795c69420dcbc045d28fa0b834`. The embedded startup assets used 1,046,364 of 1,048,576 compressed bytes. The separate globe module used 26,805 bytes. Twenty-two focused UI checks passed. The startup bundle has little room for growth.

* The [TV browser trial](../../../scripts/verify_tv_ui.py) added a series and its first episode in the native UI, reviewed an approved release, sent one grab, verified one imported file and reloaded the drawer. Torznab and qBittorrent were loopback protocol fixtures. No Sonarr service ran. With feeds disabled, an earlier run tried to load eight YouTube thumbnails. The corrected [search dialog](../../../crates/monarr-ui/src/components/modals.rs) requires an explicit action. The runtime also checks module state. The rerun used the packaged assets and finished with zero off-origin browser requests.
* The [music browser trial](../../../scripts/verify_catalog_ui.py) exercised the artist, edition, track and monitoring controls on the same executable. Both browser runs used the installed Chrome with isolated credentials.
* The [OPML transfer](../../../scripts/verify_opml_transfer.py) denied unauthorized import, omitted a private feed, kept preview read-only and applied the safe records once across repeat and restart. Pair this with the [enclosure interruption](#collections-and-interrupted-playback) for P14-D.

## Scored packs and recovery

The isolated macOS build with `web,media-music,media-books,media-illustrated` had SHA-256 `98f0fdd9bbaf5ca4c920c6932d3d354aa5b1ea160dd4a6247c89420a02295778`. Six executable trials used disposable databases and local Torznab and qBittorrent fixtures. The individual music, M4B, EPUB, comic and manga cases from [the earlier checks](#five-native-acquisition-paths) passed again. The [trade](../../../scripts/verify_trade_acquisition.py) covered all six issues after restart.

* The [album trial](../../../scripts/verify_album_acquisition.py) upgraded a lossy seed to a two-disc FLAC album. A foreign file stopped the second disc. After the fixture removed only its blocker, recovery retained the first file ID and published the second. Both same-named tracks retained distinct locations, their reviewed scores, matching tags and decoded audio. The original seed digest stayed unchanged. One submission survived two restarts.
* The [ten-part audiobook trial](../../../scripts/verify_audiobook_pack.py) rejected the wrong narrator, kept nine original file IDs and progress rows while part seven was blocked, then completed the tenth mapping without a second client submission. The second restart preserved all ten mappings and their import effects. The first retry can wait for the next 30-second scheduler pass. The trial leaves the normal retry schedule intact.
* The [process-exit test](../../../crates/monarr-media/src/catalog_coverage.rs) separately stopped after the seventh file was installed and before saving its mapping. Replay reused those bytes and kept the ebook and alternate recording intact. This tests the interruption point separately from the occupied-path trial.

## Request delivery and sports publication

The [season request](../../../crates/monarr-arr/src/ops/seerr/availability_tests.rs) now uses the [actual notification dispatcher](../../../crates/monarr-arr/src/ops/notifiarr/availability.rs) and two loopback receivers. Availability for seasons one and three changed through a blocked episode, restart and file loss. Each eligible transition produced one receipt per destination. Replay sent no extra messages. Pending and declined requests stayed unchanged. Separate checks held an uncertain reply, changed owner and disabled identity.

The [sports pipeline](../../../crates/monarr-media/src/sports_pipeline/tests.rs) rejected highlights for a full-event request, then reviewed and imported a decodable video for one event. After reopening and repeated completion, it still had one backend submission, one history entry, one committed publication and no change to the sibling event. The [publication transaction](../../../crates/monarr-media/src/sonarr_radarr/publication/event.rs) checks the event revision and records coverage alongside the media revision. This fixture uses a local transfer backend. Live provider ingest and DVR arbitration have separate checks.

## Standalone upgrades and DVR arbitration

The local reader build `ba7d728f0f8fa7aa912b987c778254292f236c854169f82f49985cbff6a1b935` ran with web, music, books and illustrated libraries only. The [album trial](../../../scripts/verify_album_acquisition.py) rejected a changed grant before transfer. The blocked second disc recovered and the verified two-disc FLAC upgrade survived restart. The [audio trial](../../../scripts/verify_audiobook_pack.py) resumed at part seven and retained all ten parts after a second restart. The [trade trial](../../../scripts/verify_trade_acquisition.py) retained its CBZ publication and mappings.

- P10-D also passed the scoped `music_multidisc_approved_binding`, `music_multidisc_same_recording_upgrade` and `musicbrainz_flac_rejects_wrong_edition` cases. An approved score belongs to the selected track occurrence. Crash recovery preserved the seed and the sibling recording and refused the wrong edition.
- P12-C passed `comic_six_issue_anthology_process_exit`, `comic_single_issue_upgrade_rebinds_approved_grant_and_preserves_siblings` and `manga_chapter_10_and_10_5_translations_process_exit_recovers_once`. The six-issue pack held on incomplete or occupied destinations. The issue upgrade used an individually owned issue. A file still covering other issues cannot be partially retired. The chapter case retained the alternative language and decimal chapter. The manual move test also interrupted immediately after the import event and retired the original once on recovery.
- P13-E passed both [DVR arbitration cases](../../../crates/monarr-livetv/src/dvr/sports.rs) after correcting capture shutdown. A replay competed for the same event and variant as the timer. Reopening preserved a nonempty interrupted transport stream and cleared an empty temporary marker for reauthorization. This evidence covers the local tuner fixture.

## Client packs and served video

The disconnected Linux test binary `86d485911e50c0432811be7948881ce5ab2a4bb50f09ed5bf9787365f1c90460` passed the [pack test](../../../scripts/verify_first_library.py) with two qBittorrent 5.0.4 profiles and separately with two [Transmission 4.0.6 profiles](../../../scripts/first_library_transmission.py). Both trials checked the selected file slots, tracker counters, paused sibling and untouched seed after reply loss and restart. Transmission also reused the same numeric ID on different profiles, rotated the RPC session and held while a sibling was unavailable. Each recovered four videos, five receipts and two playable restored copies. P04-D still needs simultaneous playback pressure and removal contention in this setup.

The [qBittorrent ZIP trial](../../../scripts/first_library_torrent_archive.py) recovered the remaining episode after partial import with one extraction. The separate [directory trial](../../../scripts/verify_archive_watch.py) used two ZIP volumes beside an unrelated file, held mixed and symlink inputs and kept the extracted inodes after restart. The archive worker refused valid frames followed by a failing exit. Native split volumes held until the last part arrived. P09-B combines these independent trials. No live client or watch directory was used.

The served TV and movie flows both passed [browser playback](../../../scripts/verify_tv_ui.py) against `51c83a07de3adf86919318b5c1b49826715b73795c69420dcbc045d28fa0b834`. Each used Monarr, a loopback indexer and a qBittorrent protocol fixture. The browser decoded the video, sought, displayed timed captions, checked 206 and 416 responses and resumed from one saved progress row.

Separate server tests decoded CPU and VideoToolbox HLS through FFmpeg. Forcing the input decoder produced an empty playlist on the MPEG-4 sample even with a successful exit. Automatic input decoding with hardware-only H.264 encoding produced 33 segments and two more after the seek. The measured first playlists took 3.01 and 2.89 seconds in that hardware run. A separate Plex test dropped stale queued refreshes when the server changed. Browser HLS, combined load and other media servers remain open.

## Independent clients on 13 December

The [two-provider trial](../../../scripts/verify_indexer_scope.py) passed on the isolated daemon. It compared overlapping pages and per-consumer links, invalidated references and a synchronization plan, rotated the callback key and restarted. The unavailable mandatory proxy caused zero direct requests to its provider while the other provider still answered. The authenticated proxy, redirect, route reopening and legacy migration tests independently passed. This covers P03-A. The independent reference comparison for P03-B remains open.

The [music consumer](../../../scripts/verify_music_compat.py) passed against `ba7d728f0f8fa7aa912b987c778254292f236c854169f82f49985cbff6a1b935`. A correctly tagged FLAC was imported under the selected edition. List, detail, file order, folder and missing counts survived restart. The client discarded a successful command reply, replayed the same idempotency key and found one completed row after reopening. Rebinding to another artist returned 403. The dedicated service key and explicit rescan switch are required. The known-file scan adds no new artist. This is the narrow [RescanFolders contract](https://github.com/Lidarr/Lidarr/blob/3331d8a80ddecc714e25d430763122e999583b82/src/NzbDrone.Core/MediaFiles/Commands/RescanFoldersCommand.cs) for one artist. It gives no credit to unrelated commands or Soulseek clients.

The [request consumer](../../../scripts/verify_request_session.py) ran against `811f1fa8908c89d4497d7cc5421ef7d7d85d5a9cf1d27c986c59f1fef7f508e7`. Two local users sharing a display name retained independent counts, pages and item IDs after restarting. The disabled account lost its session and could no longer log in. The other account retained access. Mixed credentials, unauthorized writes and the disabled portal, compatibility service and request module failed closed. Mobile and bot parity still needs an independent client.

The [native muxer](../../../crates/monarr-arr/src/domains/youtube_native_muxer.rs) produced playable H.264 and AAC MP4 with verified timestamps. A separate [external fallback test](../../../crates/monarr-arr/src/domains/youtube/fallback_tests.rs) used [yt-dlp 2026.12.12](https://github.com/yt-dlp/yt-dlp/releases/tag/2026.12.12), SHA-256 `64dc23fcd1838b1c085d20b4e60c63add7d8847f93348f58f28dc91ddf9a07cf`, against a generated video on loopback. It checked the chosen helper, container, probe, single media row and archive receipt. Rediscovery queued no work. Separate tests passed for cycle rejection, ordered parents, known IDs, two caption languages, interruption recovery and refusal of foreign caption bytes. These are the scoped P14-E cases. Live provider availability is outside the fixture.

The Rust and Python inventories agreed on **220 candidate methods and paths out of 1,015**, leaving **795 unmatched**. The three additional routes are command submission, list and detail. Each match records a candidate surface only. The new startup bundle measured **1,046,501 compressed bytes**, leaving 2,075 bytes under the limit.

## Independent readers and browser playback

These checks ran on 13 December on disposable data. No live catalog, account or library changed.

* **Comics.** [The Komga fixture](../../../scripts/verify_komga.py) created a comic with six distinct pages. Monarr read the pages in order and matched their bytes. Komga retained page three after a server restart.
* **Manga.** In a separate library the same run verified six ordered pages, the series and page three after restart. Both cases exercised [the Monarr transport](../../../crates/monarr-arr/src/domains/reader_http/real_reader_tests.rs) after a deliberately discarded refresh response. Read-only recovery held a mismatched expectation and confirmed the matching one without another POST. The Komga 1.30.3 JAR had SHA-256 `d24bd97ef38fa3ce12d1afac321433a496c462bce28964f33346df366b578c69`.
* **Ebooks.** [The Calibre adapter](../../../crates/monarr-arr/src/domains/reader_calibre.rs) passed five checks including `real_calibre_lost_reply_reconciles_by_book_and_format` using Calibre 9.20.0. The same disposable book retained the intended EPUB after a discarded reply. The macOS disk image had SHA-256 `f8537b8c34f9694eecead09343683ba6f0cebee029926d376ea18c510f998faf`.
* **Movie playback.** Chrome completed search, import and direct playback in [the served UI](../../../scripts/verify_tv_ui.py) with one recorded grab, one file and no asset override. The isolated service had SHA-256 `a1630808dff8b51b624aa6f4d1d554e2a3e10ea18d02c27facb38c0ce425861f`. WebKit reached the HLS player but timed out waiting for the first playlist. At four frames per second FFmpeg emitted it in 15 seconds. A separate software encoder trial with zero lookahead took six seconds on the same input. The HTTP deadline stayed at 12 seconds.
* **Inventory.** The Rust and Python candidate reports agreed with migration 0060 in the source tree. They found 220 possible route matches and 795 unmatched operations, 25 discovery kinds and linked tests for 71 of 95 workflows. This inventory measures names and paths. Each client still needs a behavior check.

## Audiobook position after restart

[The Audiobookshelf trial](../../../scripts/verify_audiobookshelf.py) used the 2.39.0 distribution at image digest `sha256:e7172e67329800de5fb0b9fe6e152e6bf568b5c5f7d28af427895610ca8d23a4` inside a disposable network-disabled container. The static Monarr reader test executable had SHA-256 `6907076139b79939458550e6dd3320d13227b23f70df0b5a57a499149968b51f`.

The unexpanded item omitted duration. The expanded item and progress record each returned 10 seconds. Monarr submitted one refresh, discarded its successful response, held a mismatched readback and confirmed the matching receipt after reopening with read access only. After restarting Audiobookshelf the library still had one item, two chapters and position 7.5 seconds inside chapter two. Together with [the independent Calibre check](#independent-readers-and-browser-playback) this covers the P11-D transport and receipt cases. Installing a reader connection or migrating an operator’s catalog remains a separate decision.

## Selection and recovery under load

On 13 December [the globe comparison](../../../scripts/verify_globe.cjs) alternated four runs per local build on the same host. Each ran three opens and closes on two fixed synthetic peers. Chrome used WebGL2, forced garbage collection and the same keychain isolation flags throughout. Both builds recovered the selected Frankfurt peer and route after losing the graphics context. Keyboard, privacy, touch, reduced motion and reopen checks passed.

| Observation | Earlier build | Candidate |
|---|---:|---:|
| Opens / frame intervals | 12 / 252 | 12 / 252 |
| Median frame interval in all four runs | 16.7 ms | 16.7 ms |
| Range of per-run 95th percentile frame intervals | 16.7–16.8 ms | 16.7–16.8 ms |
| Range of per-run median open times | 104–180 ms | 103–149 ms |
| Extra JavaScript heap after final close, range in bytes | 2,532,692–2,567,032 | 2,523,496–2,600,708 |
| DOM nodes after second and third closes | 2,119 both times | 2,090 both times |
| Orphan frames / pending callbacks after close | 0 / 0 | 0 / 0 |

The earlier Monarr build had SHA-256 `d930d696639ab7a13f7c2b59cc791f851a49f492f2ad39eb5ffb930302777543`. The candidate was [the direct movie playback build](#independent-readers-and-browser-playback). All five on-demand assets loaded on both. Both retained memory above the pre-open baseline. These samples establish short-run behavior on this host. They cannot establish long-run memory bounds or device support.

Three scheduler tests passed. `scheduler_urgent_checkpoint_playback_reopen` recorded two peak article permits, 25.023 ms of actor queue delay, 0.360 ms for playback admission, 12.409 ms for cancellation and 0.276 ms for poller cancellation. The read-only poller took five samples and observed the post-cancel queue. It called the queue directly and requested playback capacity. External HTTP polling and decoded playback remain separate checks.

[Multi-provider discovery](../../../scripts/verify_prowlarr_delivery.py) passed with `--multi-provider` on the candidate. Single, multiple and omitted indexer IDs, overlapping walks, scoped attachment bytes, caps and per-provider statistics passed. The providers were synthetic. Independent Jackett, Prowlarr and NZBHydra2 comparisons remain open.

## Concurrent downloads and playback

On 13 December [the first-library trial](../../../scripts/verify_first_library.py) ran with isolated non-root services on the NAS, an ephemeral filesystem and external networking disabled. The Linux build had SHA-256 `c3fe36f6a97e3c935266484923099d5568b0d716b50fe17de7273c3ef8b9c1a4`. The TV and movie managers were Monarr. Each pair below used two instances of the same downloader.

| Trial | Full E02 reads during the E01 upgrade | E02 byte ranges during the upgrade | Final video files / processing receipts |
|---|---:|---:|---:|
| qBittorrent 5.0.4 with `--contention` | 2,549 | 2,549 | 4 / 5 |
| Transmission 4.0.6 with `--transmission --contention` | 1,967 | 1,967 | 4 / 5 |

[The reader](../../../scripts/first_library_contention.py) verified full and partial responses against the protected episode. The file identities, selected slots, mirrored copy, pause flags and tracker observations stayed intact. Transmission can assign different numeric IDs across daemon restarts. The comparison uses the torrent hash across a deliberate restart and checks the IDs throughout the upgrade. Neither trial authorized retiring a seed.

With `--native --poll-playback`, the backup provider supplied only the missing episode-two article. [Concurrent HTTP observers](../../../scripts/first_library_polling.py) made seven read-only SABnzbd polls and seven NZBGet polls against Monarr. Seven 206 responses matched the requested bytes, four during a blocked article and two after cancellation. Mutation attempts were refused. The queue survived restart and the final replay retained four videos and five receipts. These probes measure access to bytes. Browser decoding was tested separately. The [scheduler timings](#selection-and-recovery-under-load) use local test limits only. No installation-specific throughput or latency target was assumed.

## Delivery and recovery across restarts

On 13 December the [grant tests](../../../crates/monarr-arr/src/ops/seerr/auth/grant_tests.rs) passed eight cases. They covered a six-way claim race, interruption after an external action, two database reopens with three target servers, concurrent revocation, unavailable or ambiguous readback, changed identities, pre-existing access, and disabled, deleted or expired users. The [0060 migration](../../../crates/monarr-db/migrations/0060_invitation_grants.sql) passed its upgrade and reopen check. The remote membership transport was simulated. No real accounts were granted or revoked.

Three notification tests verified lost replies, retention pruning and partial delivery across restart. An uncertain delivery stayed held. A successful destination was skipped when the remaining destination resumed. The [retention tests](../../../crates/monarr-arr/src/ops/maintainerr.rs) verified both an interrupted move and a completed quarantine. The production verified-file reader could not open quarantined items. It returned the original IDs, sizes and exact bytes after restore and again after reopen and a repeated restore. The operation needed no new download. Automated deletion stays disabled.

Seven [web telemetry tests](../../../crates/monarr-web/src/handlers_core.rs) checked the administrator requirement for reporting and recording. They covered stale sessions, local bypass, forged headers, missing configuration, live changes and cache controls. The aggregate guard alone does not demonstrate complete cross-server history.

## Browser HLS and independent libraries

The [served player trial](../../../scripts/verify_tv_ui.cjs) passed on 13 December in Playwright WebKit for TV and movies with `--playback --hls`, with no asset override. The macOS build had SHA-256 `557c15b893fec314655b1b1887baf8cab7bc1641d5525c1e6710c708679eeb96`. Software encoding emitted a usable playlist. Both trials opened real video, sought with the keyboard, fetched the subtitle, paused, confirmed stored progress, stopped the owned HLS session and resumed on reopen. These two trials do not measure simultaneous repair or hardware encoding.

Fifteen [external library tests](../../../crates/monarr-mediaserver/src/external/tests.rs) passed against a controlled transport and loopback HTTP responses. Jellyfin and Emby paths and headers were checked separately. A reused item ID on a different server stayed distinct. A truncated page or changed server identity marked prior state stale. Read-only mode, explicit refresh, concurrent claims and lost-response replay survived the checks. This covers the adapters. A configured installation and independent server releases still require verification.

## Installation evidence checks

On 13 December six [manifest tests](../../../bin/xtask/src/installation_profile.rs) passed, including stale workflow fingerprints and disagreement between the UI bundle and its asset inventory. The [offline profile trial](../../../scripts/verify_installation_profile.py) ran with `--isolated-check` on the macOS playback build and an optimized xtask with SHA-256 `ef29e9d396943112fa7bc8327c586dba0269d3306e556ad6b25d190cbc3d55e8`. All five scenarios passed. The baseline and helper-disabled runs used isolated loopback daemons. Disabling PAR2 held only `sabnzbd.native` in the supplied workflow set. Unsafe storage, unavailable modules, mixed identities and secret-bearing input could not earn readiness. These are synthetic inputs for testing the evaluator. Hardware, installation budgets and actual workflow ownership remain unqualified.

## Booting the recovered copy

On 13 December [the offline snapshot check](../../../scripts/verify_offline_snapshot.py) passed with `--boot-copy` and the macOS playback build. After the original fixture was made unavailable, the recovered database and config were verified and a separate copy started twice. Only loopback web access was enabled. The two health checks and clean shutdowns took 0.291 and 0.288 seconds respectively. The full two-start verification took 2.265 seconds. The original recovered files stayed unactivated and unchanged.

Database integrity, foreign keys, pending work, paused input, the recorded claim, staged move and held effect survived both starts with no duplicate fixture records. Stored media paths still named the deliberately unavailable source. This establishes safe startup with dispatch disabled. Independent media rehydration, interrupted snapshot creation, resumed effects and recovery objectives need separate trials.

## Protected seeds and active viewers

On 13 December the [verified pack test](../../../bin/monarr/src/runtime/tests/verified_pack.rs) passed with a real HTTP range read on the shared database. A second runtime could not open the file because Monarr takes an exclusive SQLite lock. The [contention test](../../../bin/monarr/src/runtime/tests/verified_pack/contending_seed.rs) now gives the media server the existing database handle and keeps the verified descriptor open during the race. It checked competing Guardian and cross-seed decisions, pressure on shared permits, an obsolete removal, a mirrored hash, a paused sibling and the active generation after reopening. No protected seed was retired. The policy race used test backends. The [separate client upgrade trials](#concurrent-downloads-and-playback) used real qBittorrent and Transmission.

The [stream tests](../../../crates/monarr-mediaserver/src/hls_stream_tests.rs) stopped the next chunk of an active segment after a seek, stop, source replacement or catalog restriction. A second viewer continued reading the correct bytes. An open playlist body legitimately kept a retention hold until consumed or dropped. The last frame ended cleanly and released that hold. Four additional cases passed for a pre-encoder file swap, a revoked encoder, stale session authority and progress ownership. Both the file and the viewer are checked before reuse.

## Hook isolation and replay

On 13 December [a macOS sandbox probe](../../../crates/monarr-usenet/src/completion_hook_tests.rs) read two synthetic canaries in its unsandboxed control run. With `MONARR_TEST_HOOK_ISOLATION=1` the same executable and digest could read neither the fake credential nor the library file from the hook. The runner supplied counts on standard input. A bounded timeout released capacity for a valid follow-up. The hook is opt-in and requires an executable digest.

Three [on-disk engine cases](../../../crates/monarr-usenet/src/hook_runtime_tests.rs) passed using the system test executables. A timeout and a cancellation both held the uncertain operation after restart. Manual retry could not replay it. A successful receipt survived reopening with a different hook configured and did not run again. Three additional checks passed for refusing an incomplete split ZIP, retaining ownership and protecting secrets during multipart history recovery, and rejecting a missing database or changed claim. Early extraction remains disabled. Linux isolation and the behavior of arbitrary operator programs have no qualification from this run.

## Request identities and legacy staging

The [two-server sign-in test](../../../bin/monarr/src/runtime/tests/seerr_server_scope.rs) passed with separate synthetic Plex accounts, identical display titles and distinct configured servers. It checked server membership, session validation, independent permissions, quota and request identity, and refusal of a cross-user deletion. Two further runtime checks covered the identity-provider origin and initial administrator eligibility. Four [reservation tests](../../../crates/monarr-arr/src/ops/seerr/reservation_tests.rs) confirmed one winner for the last quota slot, replay of the winning ID, independent equal-name principals, separate labeled submissions and stale-user refusal. No external account was modified.

Eight [request preview checks](../../../crates/monarr-transition/src/harvesters/request_preview.rs) exercised Overseerr and Jellyseerr as separate sources. Reimport kept decisions and quota windows stable, including for high referenced IDs and unresolved owners. Eight [Ombi checks](../../../crates/monarr-transition/src/harvesters/ombi.rs) covered two sources sharing a UUID, duplicate import, reopen, incompatible schemas and malformed, oversized or unrelated input. The fixture models a subset of the [Ombi database snapshot](https://github.com/Ombi-app/Ombi/blob/3855cacf0bc00785da32276632620cdecd78419d/src/Ombi.Store/Migrations/OmbiContextModelSnapshot.cs). Unresolved records received zero permissions. These checks concern offline preview and staging. Adopting permissions from actual exports remains outside this result.

## Independent media copies

The [offline restore trial](../../../scripts/verify_offline_snapshot.py) passed with `--rehydrate-copy` on 13 December. In addition to the two starts with storage missing, the trial prepared an independent backup of the synthetic committed file and staged bytes. It rejected a mismatch before updating the disposable database. On a separate good copy it remapped only the fixture paths and verified file identities after two starts. The measured recovery took 7.816 seconds and lost zero fixture bytes. Dispatch remained disabled. This is a controlled remap of a synthetic fixture. A production recovery tool, a representative media mount and a resumed writer still need evidence.

## Startup assets on 13 December

The [UI build](../../../scripts/build_ui_wasm.sh) measured 1,046,501 compressed bytes against the 1,048,576-byte limit. That leaves **2,075 bytes** and exceeds the 900 KiB advisory threshold. The on-demand globe and bindings used 26,805 of 65,536 bytes. Browser startup, active playback and context restoration have separate [served-player](#browser-hls-and-independent-libraries) and [globe](#selection-and-recovery-under-load) checks. The packaging limit still applies to each release profile.

## Independent indexer comparisons on 13 December

The same [two synthetic providers](../../../scripts/reference_indexer_feed.py) supplied releases r1 through r3 to each service. N means north and S means south. The order records one run of each build. Each pair of counts shows north followed by south across that service's full trial, including any setup queries. The trials made different requests, so those totals cannot measure efficiency.

| Consumer and build | First six results | Reported aggregate total | Upstream searches | Attachment downloads |
| --- | --- | --- | --- | --- |
| [Jackett 0.25.143](../../../scripts/verify_reference_jackett.py) | N2 N1 N3 S2 S1 S3 | Absent | 1 / 1 | 3 / 3 |
| [Prowlarr](../../../scripts/verify_reference_prowlarr.py) image `0a339d838e29` | N1 N2 N3 S1 S2 S3 | Absent | 3 / 3 | 3 / 3 |
| [NZBHydra2 9.4.0](../../../scripts/verify_reference_hydra.py) | S1 N1 S2 N2 S3 N3 | 6 | 4 / 4 | 3 / 3 |
| [Monarr](../../../scripts/verify_reference_monarr.py) with Newznab providers, Torznab view | N1 S1 N2 S2 N3 S3 | 6 then 8 | 10 / 10 | 3 / 3 |
| Monarr with Torznab providers, Torznab view | N1 S1 N2 S2 N3 S3 | 6 then 8 | 10 / 10 | 3 / 3 |

Jackett returned three results per scoped provider. Its [aggregate ranking](https://github.com/Jackett/Jackett/blob/d4ced8ab41a754e9e5342e1acdeb437aff755cf1/src/Jackett.Common/Indexers/Meta/BaseMetaIndexer.cs) uses [gain](https://github.com/Jackett/Jackett/blob/d4ced8ab41a754e9e5342e1acdeb437aff755cf1/src/Jackett.Common/Models/ReleaseInfo.cs). Prowlarr's unversioned API returned three results per provider without a Newznab total. Its six downloads each used a single verified 301 redirect. The NZBHydra2 query restricted to REPACK returned two results, matching its reported total. The six aggregate files matched all 2,774 expected bytes. The self-tests also exercise swapped payloads, duplicate enclosure identities and forbidden destinations.

The earlier Monarr executable had SHA-256 `557c15b893fec314655b1b1887baf8cab7bc1641d5525c1e6710c708679eeb96`. Its Prowlarr view returned N1 N2 S1 S2 N3 S3 with Newznab input and N3 N1 N2 S2 S1 S3 with Torznab input. Monarr's Prowlarr interface reported six and eight through `X-Total-Count`. Its Torznab XML lacked a total and offset. A repeat on macOS binary `73c6e5da4951750da77fb858a52437c40b89e4c53b58038f6ca31dbeac061772` verified the new XML responses for both provider types. Single-provider totals were three each. The first two pages reported a total of six at offsets zero and three. A second walk reported eight at offsets zero and four. The table reflects that rerun. An overlapping Torznab walk retained the first six while a new one saw eight. Continuation caused no additional provider searches. Unknown providers and cross-provider downloads failed. The [page tests](../../../crates/monarr-indexers/src/search_pages.rs) also refused an empty scope, stale identity and evicted pages. The full trials verify membership, ordering within one walk, upstream calls and attachment identity. They do not require identical rankings, universal provider coverage or a running external indexer manager.

An initial macOS Jackett run created a temporary profile in Application Support despite a separate home directory. Its creation time matched the test. The generated directory was moved intact to the private fixture area. Subsequent runs used an explicit data folder and a filesystem sandbox, and verified absence of the default profile before and after.

## External library CLI and request replay

The [external-library trial](../../../scripts/verify_external_library.py) drove the daemon executable with local Jellyfin and Emby protocol fixtures. Six checks passed for distinct servers sharing an item, offline reads, incomplete pages, wrong-server rejection, refresh opt-out, exactly one authorized refresh and a held response after lost acknowledgement. These are simulated servers. The [request session trial](../../../scripts/verify_request_session.py) also passed user separation, list and detail replay, restart, revocation and separate disabled configurations. Both trials used SHA-256 `e21892e5d144b05bc533ddfe65f98fc855f4e658c67aa5e908717fe6be456e54`.

Two [Seerr decision tests](../../../crates/monarr-web/src/seerr_compat.rs) subsequently passed approval, decline, replay and conflict. The tests rejected requests from ordinary sessions and callers relying only on a compatibility key or a network exception. The privileged route requires an authenticated admin token. Testing an independent mobile or bot application remains open.

## Interrupted publication boundaries

Two local snapshot tests interrupted publication after preparing the snapshot and raced an independently created destination. They verified cleanup and preservation of the original files. A separate [subtitle test](../../../crates/monarr-postprocess/src/postprocess.rs) aborted after staging validated bytes and before recording the receipt. It preserved the old file and allowed a fenced retry. An abrupt process kill can leave unreferenced scratch files because destructors do not run. A controlled abort cannot prove recovery from a power failure.

## External servers and viewer isolation

The Linux candidate `2bdc721ff53841c73ec4a1a6a26f5bb89bbc709edb506654eb95a1d31c15b1ad` ran in separate non-root containers with no external network, host directories or persistent configuration. Both trials used the real servers and generated media. The CLI received a temporary token on standard input.

| Server | Observed result |
| --- | --- |
| [Jellyfin 12.4.0.0](../../../scripts/verify_jellyfin_server.py) | The server indexed one movie. Monarr recorded one complete edition, denied a mismatched server, retained the original snapshot and returned no snapshot for an unscanned viewer. The original remained readable after shutdown. |
| [Emby 4.10.3.0](../../../scripts/verify_emby_server.py) | The movie passed the same scan and scope checks. A second read after shutdown verified the original, denied and untouched scopes. |

A denied first scan starts an [incomplete generation](../../../crates/monarr-mediaserver/src/external.rs) with zero items. No user received that generation as a complete library. A viewer with no attempted scan had no generation. Both servers later accepted one explicitly authorized refresh for the indexed movie. Another CLI process replayed the same revision without dispatching it again. The tests denied a wrong edition and a refresh without permission. These checks leave playback history open.

## Local installation and credential recovery

The [installation rehearsal](../../../scripts/verify_installation_rehearsal.py) passed 10 self-tests and 25 stages on the macOS binary ending in `061772`. The three boots covered a new profile, a populated restart and a changed administrative token. A loopback proxy exercised the configured path prefix. The CLI socket, served UI hashes and the MCP HTTP interface with 164 tools were available. A revoked session and the previous vault credential lost access. The replacement credential stayed masked and survived restart. An offline database snapshot passed verification, and a wrong key failed.

This run rotated a stored credential. It used the same vault encryption key and executable on each boot. Cross-version migration, matched deployment budgets, production ingress and service retirement remain separate decisions.

## Playback competition and publication

The [shared processing tests](../../../bin/monarr/src/runtime/tests/processing_pressure.rs) ran with required FFmpeg and PAR2 tools. During software HLS playback, a conversion and repair queued for shared capacity. The client received a playlist and segment. After playback stopped, the conversion finished and the repair returned verified bytes through its published manifest. The original damaged file retained its original bytes. A separate repair check refused tampering. Waiting work drained and the permits returned. This exercise says nothing about hardware acceleration on an untested device.

[Subtitle resolution](../../../crates/monarr-postprocess/src/postprocess.rs) used the recorded episode association even when the name lacked a season or episode number. Missing, conflicting and multiple associations took the guarded path. [Movie renaming](../../../crates/monarr-media/src/domain_automation.rs) required an explicit live request and respected sidecar protections. [Music rescans](../../../crates/monarr-arr/src/domains/music/catalog_api/rescan.rs) accepted bounded regular sidecars and held oversized or linked files. A [cross-seed sweep](../../../crates/monarr-crossseed/src/lib.rs) retained the failed provider's cursor and advanced it after a successful retry.

## Visibility under changing access

The [qBittorrent log checks](../../../bin/monarr/src/runtime/tests/restricted_transfers.rs) covered instance and peer logs. Database uncertainty and a restriction applied during the request suppressed the result. Authorized reads remained available. A [queue check](../../../crates/monarr-media/src/sonarr_radarr.rs) covered restricted, unlinked and unresolved records. Guardian audit results and counts excluded restricted entries. Each check used inert fixtures. Full export, cache and stream equivalence still requires proof.

## Native pack and upgrade readback

Two disconnected [first-library trials](../../../scripts/verify_first_library.py) used the same Linux candidate `f39642591808401cf4ac699b968678fbbe00ddb17cae13ee631faed40be548a8`. One ran with two local qBittorrent profiles and `--contention`. One ran with `--native --poll-playback` and independent test news feeds. Neither used another library manager. Each imported a two-episode pack across an interruption, processed the movie upgrades, held the obsolete movie and episode, kept the paused control intact, recovered four matching videos and five receipts, and started the restored TV and movie copies.

Both earlier runs had failed the same cutoff assertion after E02. SQLite showed two active files marked `WEBDL-1080p`, with native episode IDs in `media_file_details` and no legacy file pointer on either catalog node. The [catalog query](../../../crates/monarr-db/src/catalog.rs) now resolves exact active associations within the series. The [database regressions](../../../crates/monarr-db/src/tests.rs) check ambiguity, paging, superseded files and foreign links. Both reruns checked missing, unreleased and cutoff listings through restart. The torrent run kept E02 readable during E01 replacement. Native Usenet requested only the missing E02 article from the backup provider and served eight range reads during the polling and cancellation exercise.

The [qBittorrent access checks](../../../bin/monarr/src/tv_check.rs) also tested valid and rejected v5.2 API keys with no fallback to cookie login on a loopback stub. The live user client was never exercised.

## Replacement searches and reading

The [music retry tests](../../../crates/monarr-media/src/catalog_coverage.rs) covered a disabled retry, an unavailable library, budget exhaustion, cancellation, an existing transfer, release of an unconfirmed reservation and two failures competing for the same target. The [database reservation](../../../crates/monarr-db/src/ecosystem.rs) checks pending work in the same transaction as the retry budget. A positive case used a loopback Torznab feed and a test transfer backend. One replacement hash carried the score and policy revision. After reopening the database, replay produced no second search or submission.

The [reading trial](../../../scripts/verify_reader_acquisition.py) passed the EPUB, comic CBZ and manga CBZ cases. It verified scoped selection, negative authorization, one approved grab, file validation, provenance and restart. The trial isolated bad credentials from subsequent checks so the login limiter did not mask an incorrect search response. These checks use simulated download clients.

## Subtitle claims and restart

[Worker tests](../../../crates/monarr-postprocess/src/worker.rs) prevented a disabled module from installing even when no event listener delivered cancellation. A planned job remained a dry run on manual retry. A separate live enqueue still worked. The tests also exercised changed input revisions, expired claims, manual reassignment and recovery after toggling a module. The [subtitle handler](../../../crates/monarr-postprocess/src/postprocess.rs) guarded automatic fetch and upgrade while preserving manual operations. Turning off automatic publication during the provider download prevented installation.

The interrupted sidecar case cancelled or aborted work after staging and before the receipt. The original bytes survived, the owned scratch files were removed and the old claim could no longer install. One current retry published the expected bytes. Reopening the file database preserved a single committed receipt with the expected digest, and replay produced no duplicate. Together with the [shared pressure run](#playback-competition-and-publication) this covers P09-E for controlled interruption. A process killed without cleanup is a separate recovery case.

## Restored routing and installation checks

The [offline transition fixture](../../../bin/monarr/src/transition.rs) exercised two qBittorrent routes, a disabled Usenet module, separate vault credentials and one pending transfer. It rejected an injected session failure, then applied and rolled back the isolated TV change. It checked the module registry, effective route configuration, saved overlay, vault readback and outstanding work. A separate offline create, restore and reopen kept the source files intact. A sync failure partway through applying Plex settings restored the prior value. No test stopped a live scheduler.

[Schema upgrade](../../../crates/monarr-db/src/tests.rs) `migration_0045_to_0060_real_offline_upgrade_preserves_tv_auth_and_transfers` built a populated version 45 database with the migration ledger, opened it with the current implementation, checked integrity and foreign keys, and reopened version 60. The protected rows survived and the upgrade created no new delivery work. This complements the same-version service restart. It does not compare two packaged releases.

Eight [ownership graph checks](../../../bin/xtask/src/installation_profile.rs) and 14 [profile scenarios](../../../scripts/verify_installation_profile.py) covered missing and stale fingerprints, cycles, ambiguous owners, a missing return point and a disabled dependency. An upstream failure blocked its dependents. An unrelated component stayed ready. The installation remained held on any failed check. All inputs were synthetic.

## Requester and downloader credentials

The [Teleseerr driver](../../../scripts/verify_teleseerr.py) loaded the unchanged [upstream request client](https://github.com/Nikamura/teleseerr/blob/a336d633df31a06575689830485dc159bd1ad59c/src/seerr/client.ts), SHA-256 `3107ab70471bebfcc181893f410d8678d79bf4e83bd65401640140ff5ebc54d9`. On macOS binary `7d95f4eefef9941ef5b9435bfe855036247f658323644235f3965b2363627d97`, the client created a request for a known movie, retrieved it by its returned ID and found it exactly once across pages. The saved identity survived restart. A wrong key was refused. On the administrator library route, a compatibility key received 401 and a signed-in requester without the grant received 403. No Telegram bot or live metadata server was used.

Without a TMDB key, [request discovery](../../../bin/monarr/src/runtime/control_media.rs) needed one exact match in the correct catalog. Missing, duplicate, conflicting, restricted and foreign-kind identities failed the checks. A configured private address stayed blocked. The bot accepted an opaque string ID even though its TypeScript declaration expects a number. A stricter consumer could reject that response.

The [SABnzbd route checks](../../../scripts/verify_sab_loopback.py) on the same binary used a dedicated form key, category-filtered configuration, a multipart upload and replay. They rejected misplaced and stale keys, URL credentials, unauthorized categories and peer handoff without a grant. The [HTTP adapter](../../../crates/monarr-web/src/usenet_compat.rs) accepts POST bodies and returns non-cacheable replies. The temporary loopback query option was removed. Existing clients that require a key in the URL still need their original endpoint. This trial tests the HTTP contract. Independent legacy application support requires its own evidence.

## Installation decisions remain local

Sixteen [installation-profile tests](../../../bin/xtask/src/installation_profile.rs) passed. The local report names the blocked workflows and redacts return-point references. An absent ownership graph or any hold yields `retain`. A ready synthetic graph permits a `shadow_only` recommendation. Neither result grants a switch or retirement. References declared in the input still need independent proof that the intended installation can recover. The [Transmission checks](../../../crates/monarr-transition/src/eligibility.rs) also used distinct instance identifiers, base paths, route permissions and dependency sets. They denied ownership based on a matching URL alone.

## Numeric requests and independent client replay

On 13 December 2026, the [Teleseerr verification](../../../scripts/verify_teleseerr.py) passed with the pinned client above on macOS executable `73da3ced4e21f4a53a562486db3750c4b93cc640d66d8c96d0d1baa1f981c5e6`. The default still uses the original request ID. With `[web]` option `seerr_compat_numeric_ids = true`, the independent client read a number through create, detail and pagination. The [migration](../../../crates/monarr-db/migrations/0061_seerr_request_ids.sql) assigned stable aliases on a populated database and preserved existing mappings on reopen. Native and user-session records retain their own IDs.

The client retrieved the same request after restart. The integration key alone could not moderate it. The configured admin bearer alone failed the integration gate. Both credentials together authorized decline. A conflicting approval returned 409. Re-adding the same title produced a second pending request and preserved the first decision. On a third boot the revoked key failed and the new key retrieved both IDs. [Route tests](../../../crates/monarr-web/src/seerr_compat.rs) also rejected invalid or missing aliases and ambiguous mappings. This check used the upstream TypeScript module offline and covered no Telegram traffic.

The [lost reply](#queue-reply-loss) comparison used separate, network-isolated instances of Sonarr 4.0.20.3014 as a downloader client, first with NZBGet 26.3 and then with Monarr Linux executable `91958b2105a1d166bfe8ed62e9e40acfd5e6b7637b945a3f5dfb1a9e6bd3ca9f`. A proxy closed the connection after the server accepted the first append and before returning the result. **Both servers produced one real job and the client showed the same extra entry without a download ID.** The entry persisted after import. The reference control with a normal acknowledgement cleared its queue. The reference required standard one-based part offsets and file-size headers. Its earlier trial with legacy offsets failed the health check and is excluded.

The matched file was 11,582,254 bytes, SHA-256 `a9fd3da8db9f7cd0d7d4935516075842b81c7fe1f42ae205486992a96425a2d6`. On the candidate, the consumer restarted with one import event, no active transfer, no duplicate file and no second append. Radarr 6.4.4.10685 also retained one import and cleared its queue in a separate candidate trial. The comparison drivers were temporary. Keep both apps out of the native TV and movie runtime. Retain an external SABnzbd endpoint for consumers that require query-string credentials.

## Publication under competing claims

The [subtitle worker regression](../../../crates/monarr-postprocess/src/postprocess.rs) held one provider response, replaced the same-name input and reassigned the work. After both executions and database reopen, only the current sidecar, track and digest-matched receipt remained. Withdrawal of automatic permission before and after staging blocked installation. Rollback restored the scheduling policy. The [transition matrix](../../../bin/monarr/src/transition.rs) survived injected failures at overlay, registry and routing updates with two qBittorrent routes, pending work and disabled Usenet. Restore of indexer, retention, racing and notification rows on rejected rollback needs separate checks.

The [visibility driver](../../../scripts/verify_restricted_visibility.py) ran on the macOS executable above. Public responses matched before and after adding an inert hidden record and after another clean startup. Anonymous and authenticated identifier probes, activity and blocklist queries, logs and home isolation passed. Detail, search and file-probe errors omitted the supplied identifiers. Keep the restricted module closed pending the remaining export, MCP and authenticated viewer comparisons.

## Viewer state and refresh isolation

The [Jellyfin](../../../scripts/verify_jellyfin_server.py) and [Emby](../../../scripts/verify_emby_server.py) trials passed on the same Linux executable with dedicated ephemeral profiles. Each server marked an item played. The opt-in `external-library scan --include-watch-state` recovered that observation without assigning it to a different viewer. Wrong-server, refresh replay and offline readback checks passed. These observations describe the latest state of an edition. They cannot establish a complete history of individual plays.

The [independent scope tests](../../../crates/monarr-mediaserver/src/external/tests.rs) reused identical item, source, viewer, library and revision IDs on two servers. Each received one authorized refresh. Reopening sent none. A truncated final page kept the prior item set marked incomplete, cleared current observations and blocked refresh. [Viewer history](../../../crates/monarr-plex/src/history/projection.rs) kept a forbidden library’s later timestamp out of a permitted view. The [single-library CSV export](../../../crates/monarr-web/src/plex_history.rs) preserved unknown totals, omitted titles and denied unauthorized viewers. Correlating native sessions with authoritative external history remains open.

## Recorded television through the player

The [DVR trial](../../../bin/monarr/src/runtime/tests/dvr_player.rs) captured a 12-second synthetic broadcast over loopback, remuxed it and registered the verified recording. The served player returned the requested bytes with 206, refused an invalid range with 416, stored progress, reopened the resume item and played HLS. A seek to 4.5 seconds produced a decodable segment. An unregistered recording was inaccessible.

With FFmpeg 4.4 the original input pacing stalled after seeking. The same recording stalled in a standalone reproduction. With decoded video and audio paced by the two realtime filters, a 2.25-second sample finished in 2.88 seconds. The [player](../../../crates/monarr-mediaserver/src/lib.rs) keeps input pacing on a fresh start. Two failed checks left synthetic FFmpeg children behind, which the verifier stopped. [Manager teardown](../../../crates/monarr-mediaserver/src/hls.rs) now signals owned children before scheduling asynchronous cleanup. The shutdown regression and the supervised failure case passed with resources returned. Device encoding, caption alignment and a recovered production recording remain outside this check.

## Scheduled music and provider quotas

On 13 December the [music acquisition trial](../../../scripts/verify_music_acquisition.py) passed in manual and `--scheduled` modes with macOS executable `08aaa621593634f2417cdfb2ef1823df8f3beb1be5ca04d6f80f89f76b67154c`. The test used a direct loopback indexer and a qBittorrent protocol fixture. It needed no Lidarr process. Three monitored tracks produced three successful queries. Only the release with explicit matching track evidence was submitted. One FLAC in the music category retained its tags, hash and track assignment across restart and another 65 seconds of scheduling. The two other tracks stayed missing. Manual selection had a pinned owner. The scheduled route used the configured default owner and both retained their accepted attempt IDs.

The [scheduler](../../../crates/monarr-media/src/music_automation.rs) starts disabled and defaults to dry run. It needs an explicit list of catalog IDs. A pass considers up to 16 selected artists and searches up to eight missing tracks. Focused tests covered rotation beyond artist 16, independent managers, delayed releases and ambiguous track titles. An album title alone no longer selects a particular song.

The [provider trial](../../../scripts/verify_prowlarr_delivery.py) passed in single-provider, multi-provider and `--quota-walk` modes with executable `a6546abce42536655b46dcdfa0eab2fd03338cbea962b42599fbf3128f929fcf`. A changed feed between pages left the original second result and attachment intact. Two budget units covered one upstream search and one document fetch. A new Torznab walk could not spend a third unit. With one unit, the original search succeeded, the attachment returned 429 and no document request reached the provider. These are local HTTP checks. The [independent comparisons](#independent-indexer-comparisons-on-13-december) cover client differences.

## Feed publication and player access

The [archive trial](../../../crates/monarr-arr/src/domains/feeds/playback_tests.rs) generated a synthetic MP4 with FFmpeg and delivered it as an RSS enclosure. The authenticated media router served the requested bytes with 206, rejected a bad range with 416 and denied a wrong token. A conditional poll produced no second download. Reopening the database preserved the published identifier. Loopback access was limited to the test engine. The [daemon control](../../../scripts/verify_feed_playback.py) refused the loopback source under normal public-only rules.

The [media service tests](../../../crates/monarr-mediaserver/src/lib.rs) denied a movie under a feed-only directory, rejected unauthorized feed access under an ordinary media root and revoked an open stream and HLS session after access changed. Separate software playback with FFmpeg 4.4 passed the 66-second source test with a seek in 76.24 seconds. The first playlist appeared in 2.63 seconds. Eleven UI tests passed, including selection of downloaded episodes with a media file ID. The compressed UI measured 1,047,304 bytes under the 1,048,576-byte cap. This leaves 1,272 bytes. Device captions and hardware playback remain unqualified.

## Restarting a single TV writer

On 13 December a [TV transfer trial](../../../scripts/verify_restored_transfer.py) paused a two-episode transfer after the loopback qBittorrent receiver acknowledged it. The operator input was synthetic. Monarr set a sealed credential with the normal client configured and the receiver counted zero login attempts during that offline command. The trial moved the original profile aside, restored its snapshot into an empty location and restarted only the TV writer. It checked database integrity, the binding, the two source identities and the two published files through a second start. Neither boot added a duplicate transfer.

The [shadow comparison](../../../scripts/verify_transfer_shadow.py) stopped the first daemon before running a read-only scheduled decision on the same target. The release, exact episode IDs and category agreed with the interactive search. It compared the policy revision and scores returned in that response. The receiver observed zero submissions in shadow mode. The tables for attempts, bindings, notifications, import effects and media files were empty before and after the comparison. Only the resumed writer submitted the transfer.

| Trial | Snapshot | Restore | From restore start to verified import | Second start | Attempt count | Files recovered |
|---|---:|---:|---:|---:|---:|---:|
| Pending transfer | 68 ms | 60 ms | 2.41 s | 2.23 s | 1 | 2 of 2 |
| Shadow before submission | 62 ms | 60 ms | 2.50 s | 2.21 s | 1 | 2 of 2 |

Both observations used local build `124e2b23263494f6bee91ae50b3431899876a25a03519788aceac98c6ba8563d`. These are two individual observations on temporary storage. Neither transfer had an outstanding hold. The [independent media copies](#independent-media-copies) cover held work with dispatch disabled. Checking a real mount, carrying over tracker obligations, measuring an installation's recovery budget and qualifying a return to the former writer remain open.

## Receiver credentials and reader receipts

The [two-receiver trial](../../../scripts/verify_downloader_rotation.py) ran the SABnzbd and NZBGet interfaces against one disposable queue. A body-authenticated multipart upload and a Basic-authenticated JSON-RPC append with matching ownership reused the same paused job. The test included single-member gzip input and refused a conflicting duplicate marker. A new credential read the existing queue after restart. The previous credential could neither read a version nor upload a distinct release through either interface. The queue stayed unchanged and the logs contained none of the credential or payload markers. The [independent client comparison](usenet-contracts.md#sabnzbd-consumer-transport) still excludes clients that require a key in the URL.

The offline [Komga](../../../scripts/verify_reader_delivery.py) and [Audiobookshelf](../../../scripts/verify_audiobook_delivery.py) trials used the same build and loopback responders. After an ambiguous write the saved receipt required a read from the receiver. A bad key could not cause a second scan. A changed audiobook position prevented confirmation until the reader returned the expected progress. Reopening preserved confirmation. The tests kept the access tokens off the command line. Use the separate [server checks](#audiobook-position-after-restart) when comparing actual reader versions.

## Linked records and captions

The [visibility trial](../../../scripts/verify_restricted_visibility.py) with `--linked` failed against an earlier build when an ordinary response included the hidden marker. Build `124e2b23263494f6bee91ae50b3431899876a25a03519788aceac98c6ba8563d` passed with ordinary records present on the initial, changed and recovery starts. The additional calls checked issues, processing jobs with and without a status filter, collection overlays and cleanup history. The restricted catalog stayed disabled. This result covers the particular linked rows in the fixture. It does not qualify a restricted pilot.

[WebKit playback](../../../scripts/verify_tv_ui.cjs) passed against that build for TV and movies. Both tests played generated media through the served player. Before the seven-second subtitle cue there was no active text. After seeking into the cue the exact text and start and end times agreed with the current video time. The player checked the cue against media time again after resume. A separate test covered the end boundary. On the macOS host the VideoToolbox HLS test required hardware encoding with software fallback disabled. The first playlists before and after seeking appeared in 2.82 s and 2.80 s. Decoder selection was automatic. Other devices and a hardware-only decoder remain unqualified.

## Returning the restored TV library

The [same rehearsal](../../../scripts/verify_restored_transfer.py) also ran with `--shadow` and `--return-binary`. Local build `2d3965acfcc90e7bc59f1ff5d86aedf7a613a1a21482c0ba087df7e8c3e6c5a0` made the single submission and recovered it after restore. The first verified import was 2.23 seconds from restore start. After shutdown, checkpoint and port release, earlier Monarr build `a6546abce42536655b46dcdfa0eab2fd03338cbea962b42599fbf3128f929fcf` reopened the same restored library and verified it in 2.35 seconds. One attempt, two files, zero holds and zero losses were observed. No new submission reached the receiver. This establishes one compatible return path between two development builds. Restoration to another application, an older schema or a production writer needs separate evidence.

## Scheduled books and illustrated releases

The opt-in [shared catalog cycle](../../../crates/monarr-media/src/music_automation.rs) selected only named, monitored items. The [ebook, comic and manga runs](../../../scripts/verify_reader_acquisition.py) each used `--scheduled` with the corresponding kind on build `124e2b23263494f6bee91ae50b3431899876a25a03519788aceac98c6ba8563d`. The test published a verified EPUB or CBZ and kept the same publication after restart and another scheduled cycle. The separate manual runs and [music scheduler](../../../scripts/verify_music_acquisition.py) also passed.

The first [audiobook run](../../../scripts/verify_audiobook_acquisition.py) held a valid English M4B because the edition repeated the title of the book. The [matcher](../../../crates/monarr-scoring/src/catalog.rs) now uses a distinct edition label when present. An inherited title alone supplies no edition evidence. Explicit metadata, language and chapter constraints still apply. All ten catalog scoring tests passed, including rejection of missing and contradictory languages and indistinguishable siblings. On build `2d3965acfcc90e7bc59f1ff5d86aedf7a613a1a21482c0ba087df7e8c3e6c5a0` the scheduled run selected the English edition, imported its M4B once, preserved the unmonitored Spanish sibling and kept one submission after a full second cycle. These tests use synthetic loopback indexer and download services. Automatic selection defaults to disabled. External reader publication requires its own decision.

## Browser playback of a local podcast

The [archive driver](../../../scripts/verify_feed_ui.py) generated a local H.264/AAC episode and seeded an offline, downloaded RSS entry with its file revision. The daemon used its normal network policy. Anonymous media requests failed. Authorized ranges returned the exact bytes and an out-of-bounds range returned 416. In [WebKit](../../../scripts/verify_feed_ui.cjs), the episode opened from the Podcasts / RSS tab, the video clock advanced and the HLS playlist played. Closing the player stopped its session. After restart with the old media root removed, both the stream and media information requests returned 403. The original checksum stayed the same.

This used build `2d3965acfcc90e7bc59f1ff5d86aedf7a613a1a21482c0ba087df7e8c3e6c5a0` with the served assets. The local seed isolates browser behavior. The [separate enclosure test](#feed-publication-and-player-access) covers actual feed publication and revision checks.

## Interrupted history and rollback writes

A focused local run across 13 packages passed 127 tests on 13 December. The [Plex history tests](../../../crates/monarr-plex/src/history/atomic_tests.rs) interrupted watch-event insertion, account projection and watermark advancement separately. Each failure rolled back the claim and the durable changes. Retry wrote the missing plays once and a second account could recover its view when upstream supplied both accounts. These tests used synthetic records. The separate [player tests](../../../crates/monarr-mediaserver/src/lib.rs) checked opt-in recording on a session stop, repeated stop requests, disabled history and revoked files. History collection defaults to off.

The [transition tests](../../../bin/monarr/src/transition.rs) rejected rollback during optional settings writes and at the final session update. The retention rules and children, indexers, networks and channels retained their earlier state. Retrying pruned the generated credentials for deleted owners while keeping unowned or shared credentials. Worker behavior during a concurrent configuration edit and a real installation's ownership graph still require evidence.

The [failed restore trial](../../../scripts/verify_transfer_interruption.py) used the two builds from the [TV handback](#returning-the-restored-tv-library). Separately corrupted copies of the sealed configuration and database each failed before either writer restarted. The original snapshot and source profile kept their digests. The valid copy recovered in 2.33 seconds and the returning daemon verified it in 2.13 seconds. The receiver still had one submission, two verified files and no unexplained loss.

## Uncertain notification handback

With `--lost-notification`, the [local receiver](../../../scripts/verify_transfer_notifications.py) accepted one notification for each imported episode and closed the connection without sending a reply. The [TV trial](../../../scripts/verify_restored_transfer.py) included shadow comparison, both restore faults and return to the earlier build. Both publication records were committed, both notification claims had one delivery attempt, and both effects remained held for a delivery-history check. After a second start and a complete notification polling interval the receipts were unchanged. The receiver saw no repeated messages.

This run used the same build pair and two temporary destinations. The download still had one acceptance and no transfer-resolution hold. The two notification holds are separate and require readback. The original snapshot preceded publication. Restoring a snapshot that already contains uncertain notifications is a separate case.

## Canonical catalog visibility and video rescans

The [catalog comparison](../../../scripts/verify_restricted_visibility.py) passed with ordinary links but exposed a hidden record on the earlier build when its type contained a tab, mixed case and a Unicode space. SQLite connections now use the same kind parser as the application. On 13 December, build `075a3b046a911a502bdc4bf8c87fcfe8d402d5a521272d6e3ddd1f22a0334a1e` passed both `--linked` and `--linked --padded`. Each compared an ordinary catalog, the same catalog with a hidden item and a restart. Queries for the hidden ID matched the absent ID. The linked checks cover issues, jobs, collection overlays and cleanup history. A separate write test found a gap for terminal processing jobs. Isolation remains open until writes, tools, exports and active viewers are covered.

The [video rescan trial](../../../scripts/verify_video_rescan.py) on that build used only Monarr and disposable local media. The Sonarr and Radarr names in the URLs select compatibility handlers inside Monarr. No separate manager ran. Anonymous, broad and path-directed requests failed. A targeted preview registered no file. Apply, replay and restart kept the expected registrations, and a substituted file was held. Neither logs nor stored command bodies exposed the rejected paths.

The [pending transfer trial](../../../scripts/verify_restored_transfer.py) also passed with that build and the [earlier return build](#returning-the-restored-tv-library). Read-only comparison, damaged restore, lost notification replies and handback ran together. The first verified files arrived 2.37 seconds from restore start. The returning build verified them in 6.12 seconds including observation for notification retries. One download attempt, two files, two uncertain notifications and zero observed losses remained. These timings apply to this local fixture only.

## Cold return with delivery holds

The [second snapshot](../../../scripts/verify_transfer_return.py) ran after the restored writer completed both imports and stopped. Its database already contained uncertain delivery claims. Restoring that snapshot into a separate directory retained both claims, one attempt per notification, the same publication records, the schema version and both file identities. The earlier Monarr build then opened the second copy and made no extra submission or delivery attempt. The first restored writer’s copy remained unchanged. The [trial](../../../scripts/verify_restored_transfer.py) used `--cold-return --lost-notification --restore-fault --shadow --return-binary` with the same pair as the [video rescan run](#canonical-catalog-visibility-and-video-rescans). It reported one download attempt, zero transfer holds and zero lost files. The two notification holds remain unresolved until a receiver can confirm delivery.

## Terminal jobs and subtitle recovery

A 48-test run across the database, tool server, media, post-processing and installation evaluator passed on 13 December. The [database checks](../../../crates/monarr-db/src/ecosystem.rs) now reject hidden links on both active and terminal job writes, including batch writes and attempts to update a previously linked job by ID. The [tool tests](../../../crates/monarr-mcp/src/restricted_tests.rs) exercised restricted identifiers and legacy type names through the dispatcher with a temporary database and a test control plane. This leaves the deployed control plane and export paths unqualified.

In the [subtitle crash tests](../../../crates/monarr-postprocess/src/postprocess/crash_tests.rs), exiting after installation but before the final receipt exposed premature backup removal. The backup now survives until the receipt is durable. Recovery checked the recorded identity and digest, restored the original when it still owned the installed result, and preserved a later manual edit. The profile evaluator also held UI-dependent workflows when the asset list was empty or missing.

## Consumer exports and restricted tool responses

The [native NZBGet compatibility test](../../../scripts/verify_nzbget_export.py) used an isolated NNTP server, the public JSON-RPC shape and a disconnected upload response. Peer handoff was disabled. The client reconciled the paused job without repeating the upload. Processing produced one detached export with the expected bytes. The same ID and destination survived a restart with rotated credentials. The prior key was refused. After a local edit, the changed export disappeared from history while the edited bytes and original source remained intact. This extends the [independent client comparison](#numeric-requests-and-independent-client-replay) for this route. SABnzbd clients that require query credentials still need their existing route.

The [MCP client](../../../scripts/verify_restricted_clients.py) and [visibility trial](../../../scripts/verify_restricted_visibility.py) compared a baseline to a catalog with a hidden, mixed-case, whitespace-padded type before and after restart. The only observed timing difference was the automatically planned collections sync. The comparison normalizes its next scheduled time and checks the seeded job separately. Lists, counts, summaries and guessed IDs matched. The real loopback tool endpoint rejected absent and wrong credentials. These two trials used local build `075a3b046a911a502bdc4bf8c87fcfe8d402d5a521272d6e3ddd1f22a0334a1e`.

## Revocation during browser playback

Local build `98e94d0331ffd20cf44fdc14c3b861c6af3e91e1065982ba5d36dca602be7b4a` ran the [archive trial](../../../scripts/verify_feed_ui.py) with `--live-revoke`. A WebKit player was active when the authorized feed root changed. The active session drained. The previous stream, range, metadata, playlist and next-segment URLs all returned HTTP 403. The [HLS tests](../../../crates/monarr-mediaserver/src/hls_stream_tests.rs) separately verified revocation while paused, preservation of unrelated sessions and reacquisition of the freed encoder slot.

A standalone [VideoToolbox decoder diagnostic](../../../scripts/verify_videotoolbox_decode.py) observed FFmpeg selecting VideoToolbox for H.264 after the MP4 input probe. The full 640 × 360 sample yielded 72 frames and no decoding errors. A seek to 1.25 seconds yielded the same 42 timestamps in software and VideoToolbox. This identifies the selected decoder in the forced trial. The application’s automatic selection and device-specific resource limits remain separate checks.

## Tracker state across two restores

With `--preserve-duties`, the [cold return trial](#cold-return-with-delivery-holds) retained a synthetic tracker rule and the pending job’s timestamped [strike record](../../../scripts/verify_transfer_duties.py). Guardian was disabled throughout. The second writer used its own recovered configuration. Both restored copies retained the expected episode digests, one transfer attempt and two held notification receipts. The run used the [browser build](#revocation-during-browser-playback) for recovery and the [earlier build](#returning-the-restored-tv-library) for return. Time to first verification from restore start was 2.39 seconds. The second boot took 6.19 seconds including the duplicate-delivery observation period. The active scheduling behavior of these rules still needs a separate check.

The [disposable profile](../../../scripts/verify_observed_installation.py) inspected that build’s local status, modules and database. The UI was disabled. Feature names inferred from modules and tools found on the executable search path are explicitly marked unverified. The [evaluator](../../../bin/xtask/src/installation_profile.rs) held the TV workflow for missing budgets and unverified UI. It authorized neither a switch nor retirement. No user installation, live schedule or recovery objective was inferred.

## Release identity and provider failures

On 13 December the [music automation trial](../../../crates/monarr-media/src/music_automation.rs) reproduced a lost match. Two releases shared a title. Neither supplied an info hash field. Deduplicating by display name had hidden the release whose MusicBrainz identifiers matched the requested recording. The original fixture passed after preserving distinct provider identifiers. Conflicting recording metadata vetoed the wrong release. [Movies](../../../crates/monarr-media/src/sonarr_radarr.rs), [catalog editions](../../../crates/monarr-media/src/sonarr_radarr/catalog_search_tests.rs) and [sporting events](../../../crates/monarr-media/src/sonarr_radarr/event_search.rs) each kept distinct same-name releases while collapsing repeated results. The edition search separately rejected a different language.

The [indexer checks](../../../crates/monarr-indexers/src/lib.rs) exercised a Torznab XML error with code 100 and an untrusted description. Provider authentication backoff depends on the structured error. The [native Usenet hook cases](../../../crates/monarr-usenet/src/hook_runtime_tests.rs) recorded one successful receipt across restart. Missing executables and mismatched digests stopped before invocation. Cancellation, a nonzero exit and a timeout left uncertain claims that could not run again on restart. These macOS checks give no assurance for a Linux machine missing its isolation helper.

## Interrupted video publication and recipes

After [process exit during publication](../../../crates/monarr-arr/src/postops/tdarr/crash_tests.rs), the two recovery cases completed the recorded copy-on-write and safe in-place operations. A foreign change prevented replacement. Separate [FFmpeg conversions](../../../crates/monarr-arr/tests/ecosystem_tests.rs) preserved seeding files and rejected truncated output with plausible metadata. The [recipe tests](../../../crates/monarr-postprocess/src/worker/recipe_tests.rs) checked independent branches, dependency failure, file revision changes and interruption after claim. Repeating a job or forcing a retry could not resubmit the claimed operation. This covers the implemented subtitle checks and dispatch boundary. Arbitrary third-party flows have no equivalent proof.

## Reader editions and preflight snapshots

Local daemon SHA-256 `d1b9b6b3b9160f182aa0097d91885ca911d84b6d6294a447715330e4e576a77f` passed the [reader import](../../../scripts/verify_reader_import.py), [reader check](../../../scripts/verify_reader_check.py) and [delivery](../../../scripts/verify_reader_delivery.py) trials. The EPUB, comic and two manga translations passed. Matching page names across English and French CBZ editions retained independent file identities and page hashes. Natural page order allowed gaps in filenames. A mismatch against the declared page count failed. These generated files cover the tested formats only.

The same daemon passed 26 [TV and movie preflight checks](../../../scripts/verify_tv_check.py). The [vault reader](../../../bin/monarr/src/tv_check.rs) opens a private copy of the database and write-ahead log to avoid creating shared-memory files alongside the original. [SQLite documents the shared-memory requirement](https://www.sqlite.org/wal.html#read_only_databases). Tests read the newest committed value in the log, checked the original directory for changes, rejected unsafe journals and symlinks, and verified scratch cleanup. An inspection does not activate the client.

## Transfer inspection and SABnzbd recovery

On 13 December local daemon SHA-256 `c50a8942eec08f3027f39516935431a508d89b27f1d0f5b93d635c36450c2550` passed 15 [transfer inspection cases](../../../scripts/verify_transfer_check.py) using synthetic loopback peers. Deluge, rTorrent, aria2 and slskd each had positive and rejected-credential cases. A pinned manifest, duplicate paths, unsafe paths and a change of identity were checked. The CLI takes private input on standard input. No provider may submit or control a transfer through this command. The peers do not establish compatibility with a specific installed client.

The [SABnzbd export trial](../../../scripts/verify_sab_export.py) disconnected the first upload response. One paused job survived readback and replay. Native Usenet retrieved the generated payload from a loopback server. Its bytes, digest and public history agreed. Restart with a rotated grant rejected the old key and retained the record. This consumer used body authentication. Existing clients that send credentials in URLs still need a separate service.

## Changed input on cold return

The [restored transfer trial](../../../scripts/verify_restored_transfer.py) ran on the [transfer inspection build](#transfer-inspection-and-sabnzbd-recovery) with `--changed-source` and all [tracker preservation](#tracker-state-across-two-restores) flags. A same-size edit to the synthetic input between boots left both committed files intact. One submission, two imports, the previous tracker state and held deliveries survived the second return. First verification took 2.66 seconds from restore start. The second boot took 6.56 seconds including observation for repeated delivery. These are local single-run measurements.

## Requester and dashboard boundaries

On the [same daemon](#transfer-inspection-and-sabnzbd-recovery) the [session trial](../../../scripts/verify_request_session.py) denied expired credentials, scoped paged results to each user and checked a revoked account across restart. The [dashboard check](../../../scripts/verify_dashboard_scope.py) verified the two allowed read endpoints, denial on other routes, token replacement and disabling access. Unavailable counts are omitted from the report.

The [suggestions trial](../../../scripts/verify_request_suggestions.py) created two users and their requests through Monarr, then linked synthetic files and discovery rows while stopped. An owner could opt in, mark a verified HD request watched, dismiss a recommendation and erase the preference with discovery disabled. A status label without a verified file failed. The first positive trial lacked a quality label and correctly failed too. The fixture now identifies its HD file. Marking a request watched is an explicit statement by its owner. This trial did not infer identity from a player profile or qualify a real media history feed.

## Scheduled TV with credentials in the vault

The [scheduled TV fixture](../../../scripts/first_library_tv.py) ran with `--tv-only --tv-check --tv-scheduled --qbit-vault` in the [first library harness](../../../scripts/verify_first_library.py). Linux executable SHA-256 `7a3a29178b944c2483a97e524cddea196f9ab525be75c769adfa0f5468169f98` ran as a non-root user in a disposable, disconnected container with two qBittorrent 5.0.4 profiles. No legacy *arr server ran. The origin and mirror used separate database secrets. The test found no plaintext credential or key file in the fixture and no changes from the readiness command.

The interactive choice and the scheduler preview agreed before the single automatic grab. After the client accepted it, the reply was dropped. The pending attempt retained the original owner. The paused mirror stayed paused. The first episode arrived by hard link. The second waited for an occupied destination to clear, then imported once. An upgrade invalidated the earlier completion and manual import. The final checks compared file slots, history, scores, mappings and remaining seed controls. No user installation or running client was contacted.

## Independent aria2 inspection

The [real client trial](../../../scripts/verify_aria2_inspection.py) used a temporary copy of [Homebrew aria2 1.37.0](https://formulae.brew.sh/formula/aria2) with Monarr SHA-256 `ad4bedeef01fd037381ea22faa5756ee80311c14e7fbd5cd04bdc4ba9f86d68e`. Only loopback traffic was allowed. The original test passed a flag that disabled the temporary configuration, so the wrong secret worked. The corrected fixture requires RPC authentication before creating the synthetic paused job. Two inspections returned the same manifest digest. Pinning that digest passed. A changed digest or wrong secret failed. The job stayed paused. This covers read-only inspection and confers no authority to start, resume or remove jobs.

The [four-protocol trial](../../../scripts/verify_transfer_check.py) passed on the same build. It checked Deluge session cleanup on both observations, including a later manifest mismatch. The [Deluge Web authentication implementation](https://github.com/deluge-torrent/deluge/blob/develop/deluge/ui/web/auth.py) defines the session deletion operation. The test used a protocol fixture for Deluge, rTorrent and slskd. Real deployments of those clients still require verification.

## Workflow and route inventory after migration 0064

On 13 December the Rust and Python candidate evaluations agreed on all 1,110 entries after sorting their JSON keys. The [fixture ledger](fixtures.csv) had 608 links over 95 distinct workflows. The final entries concerned proxy prefix handling, optional client inspection, requester actions, helper checks and source-specific history. Some only check that Monarr refuses unsafe work. The bot entries exercise approval and replay rules. They do not prove a deployed bot is linked to the intended account.

| Reference | Matching method and path | Unmatched |
|---|---:|---:|
| Sonarr | 81 of 226 | 145 |
| Radarr | 72 of 228 | 156 |
| Prowlarr | 37 of 118 | 81 |
| Seerr | 20 of 217 | 197 |
| Lidarr | 11 of 226 | 215 |
| **Total** | **221 of 1,015** | **794** |

The evaluators discovered 25 source types. The [additional 48 operations](../CONSOLIDATION_AUDIT.md#what-was-measured) are outside this table. Require per-consumer behavior and independent readback before promotion. A missing endpoint can coexist with a working native workflow.

The [prefix test](../../../crates/monarr-web/src/tests.rs) passed through an outer router with a fixed prefix. It covered good, missing and incorrect authorization plus wrong and ambiguous paths. The [SABnzbd and NZBGet rotation trial](../../../scripts/verify_downloader_rotation.py) also passed on the [aria2 trial build](#independent-aria2-inspection) with one shared native job. Standard SABnzbd history had no path by default. The [NZBGet export](../../../scripts/verify_nzbget_export.py) preserved its approved path and rejected edited bytes. This result predates the separate dedicated SABnzbd restart fix.

## Native Usenet exports across restart

The [SABnzbd-compatible trial](../../../scripts/verify_sab_export.py) passed on daemon SHA-256 `0b9a7a88e574cf9521c32fac9c1024f6632ad3a61da3ee2ce278911dd35f6896` on 13 December. The client used a credential in the POST body, dropped the first response and reconciled one paused job before fetching locally generated content from a loopback news server. The ordinary history omitted storage. With `--dedicated` the detached export matched the original digest, the client alias survived restart and rotation, and replacing bytes invalidated the handoff. An earlier build had saved both a queue priority and a consumer-owned priority. The replay rejected the inconsistent record. The [queue owner](../../../crates/monarr-usenet/src/compat.rs) now stores one priority.

The [NZBGet-compatible trial](../../../scripts/verify_nzbget_export.py) independently passed loss, replay, detached export, key rotation and tamper checks on the same daemon. A subsequent [revocation check](../../../crates/monarr-usenet/src/consumer/tests.rs) exposed a missing anonymized placeholder on a disabled NZBGet listing. After the fix all 14 selected Usenet tests passed, including restricted cross-protocol reads and edits. These daemon tests use synthetic content. Independent reference clients and query-key dependencies remain separate P08-F decisions.

## Request suggestions in the served browser

The [WebKit trial](../../../scripts/verify_suggestions_ui.py) used embedded assets on the [export build](#native-usenet-exports-across-restart). Two local accounts submitted requests through HTTP. While stopped, the fixture supplied synthetic catalog and discovery records. The personal flow exercised opt-in, preview, dismissal, isolation between users and opt-out. The final database check confirmed erasure. The [three-boot HTTP trial](../../../scripts/verify_request_suggestions.py) separately verified the opt-out while the discovery module was disabled. The independent check of the personal request list remains separate.

## Local helper identity

[Helper inspection](../../../bin/monarr/src/helper_check.rs) on the [same daemon](#native-usenet-exports-across-restart) returned FFmpeg 4.4, FFprobe 4.4.1 and par2 2.0.0. An independent SHA-256 calculation matched all three executables. [Observed installation](../../../scripts/verify_observed_installation.py) initially failed on an FFprobe banner with the version prefix `n`. After aligning the parser, 14 tests passed and the disposable profile with `--helper-check` recognized the enabled FFprobe by both version and digest. Disabled FFmpeg and par2 stayed held in that profile. This establishes the local tool comparison only.

## Personal requests and issue ownership

The [session test](../../../scripts/verify_request_session.py) passed on daemon SHA-256 `e35d9a8eadba3a571b6ba2aacf40c7ab1e4ba734787fd01ea1503fceaffa8276`. A requester opened [their own list](../../../crates/monarr-web/src/auth.rs) with a session cookie. Results matched the exact owned request IDs, had no duplicates and omitted storage, internal catalog and note fields. Bearer tokens could not select a person. Unauthenticated, conflicting and expired credentials and caller-supplied filters were denied. The shared compatibility feed retained its separate redaction rules.

The same trial checked issue visibility, impersonation attempts, comment ownership, logout, restart and modules disabled. The [suggestions browser](../../../scripts/verify_suggestions_ui.py) and [HTTP flow](../../../scripts/verify_request_suggestions.py) passed again on the same build, including erasure after opt-out. These results cover isolated local accounts.

## Copying compatible video through HLS

The [native planner](../../../crates/monarr-mediaserver/src/playback_plan.rs) reads a bounded header from the already authorized file. A [descriptor test](../../../crates/monarr-probe/src/lib.rs) replaced the path after opening the file. The probe read the original bytes and restored the caller's file position. A supported H.264 Matroska file with one suitable AAC track can pass through the HLS muxer. An AC-3 track in the same fixture required audio conversion. Unknown inputs, incompatible streams, hardware-specific modes and nonzero server seeks keep the existing conversion path.

The initial null-output decoder emitted duplicate timestamp warnings even on a successful exit. The [stronger trial](../../../crates/monarr-mediaserver/src/playback_plan_tests.rs) compared actual decoded frames from each input to the delivered segments and checked the decoder error stream with an explicit time base. Both 12-second samples at 640 × 360 kept all 288 video frames in order. Every relative timestamp stayed within 2.5 ms. Audio passed separate span, gap and priming checks. Injected drift and repeated timestamps failed the comparison as expected. Sessions and working files were released.

The [browser trial](../../../scripts/verify_feed_ui.py) with `--live-revoke` passed on the [personal requests build](#personal-requests-and-issue-ownership) using the embedded assets. This tests WebKit playback of an archive and its revocation. It does not yet demonstrate automatic format selection, captions and seek on each client device.

## Workflow and route inventory after migration 0065

On 13 December the Rust and Python inventories agreed on 1,110 entries, including 95 workflows with 608 links to checks and 25 discovery kinds. The [five pinned specifications](specs.json) account for the following method and path combinations. The [48 other operations](../CONSOLIDATION_AUDIT.md#what-was-measured) are tracked separately.

| Reference | Matching method and path | Unmatched |
|---|---:|---:|
| Sonarr | 83 of 226 | 143 |
| Radarr | 74 of 228 | 154 |
| Prowlarr | 39 of 118 | 79 |
| Seerr | 21 of 217 | 196 |
| Lidarr | 20 of 226 | 206 |
| **Total** | **237 of 1,015** | **778** |

The 16 additional reads cover four TV and movie history routes, two indexer routes, a session profile, and nine music reads. This inventory examines the router source. A route can appear here before its build, authorization checks and consumer trials pass. The [earlier comparison](#workflow-and-route-inventory-after-migration-0064) is retained for comparison.

## Native history and catalog reads

The following loopback trials used disposable profiles and macOS daemon SHA-256 `c2dbe51df55f809a933e7148e89bb79bfebea2f3f7c6aa61e8ddd42843d5ceec`. The reference names identify API formats. No *arr application ran alongside Monarr in these trials.

* The [TV and movie history driver](../../../scripts/verify_video_history.py) checked nine rows in each catalog through the date and item routes. All seven source outcomes, two tied timestamps, a non-UTC boundary, season and episode selection, and restart readback passed. The data came from seeded grab records. This does not establish that every downloader emits every event.
* The [indexer driver](../../../scripts/verify_indexer_scope.py) with `--newznab` read categories and selected a single provider by its Prowlarr ID. It exercised invalid credentials, filters, downloads, rotation and stale references. A proxy outage produced zero direct hits. A subsequent change to strip query credentials when the download key is absent still needs a build-specific check.
* The [music driver](../../../scripts/verify_music_compat.py) exercised album and artist lookup in the existing library, calendar and missing-album list and detail, edition and track filters, stable IDs after restart and rescan. The first covered-album fixture lacked the required recording ID in its FLAC tags. Adding the catalog's recording ID to the test file let the unchanged importer accept it. This build predates the music history and session profile additions. The [Lidarr controller](https://github.com/Lidarr/Lidarr/blob/3331d8a80ddecc714e25d430763122e999583b82/src/Lidarr.Api.V1/History/HistoryController.cs) and [event definitions](https://github.com/Lidarr/Lidarr/blob/3331d8a80ddecc714e25d430763122e999583b82/src/NzbDrone.Core/History/EntityHistory.cs) fix the history query types and numeric event codes used for the next check.

## Reader and restricted catalog controls

On the [same executable](#native-history-and-catalog-reads), [manual import](../../../scripts/verify_reader_import.py) passed an EPUB, a comic and two manga translations. The [scheduled acquisition driver](../../../scripts/verify_reader_acquisition.py) with `--scheduled` acquired and verified the book, comic and manga independently. Each retained its publication after restart. [Reader delivery](../../../scripts/verify_reader_delivery.py) separately reconciled a disposable HTTP reader and recovered without a second scan. These are local loopback checks.

The [visibility driver](../../../scripts/verify_restricted_visibility.py) with `--linked --padded --tools` compared the same ordinary catalog before and after inserting a restricted item and dependent records. It compared absent and hidden identifiers, tool responses, log and home isolation and recovery. Status and storage statistics reported the same ordinary inode and byte totals. The first run exposed that the startup scan had already indexed the ordinary file. The fixture now checks its identity before reusing the row. Checks on translated roots, active readers and exported data remain open. The separate catalog stays disabled.

## Verified profile and indexer access

The [requests session driver](../../../scripts/verify_request_session.py) checked the Seerr-compatible profile with a user credential, the native list of that user's requests, and a separate account on macOS daemon `06d33b569cd3bb879dd20e06c768297c35b4495e84ba036cf59901018d573c3f`. Logout invalidated one session. An expired session and a revoked account stayed denied across restart. Disabling the portal, compatible API or requests module prevented access. The negative cases use separate sessions to avoid consuming the same authentication failure allowance. The server's rate limiter remains enabled.

The [indexer trial](../../../scripts/verify_indexer_scope.py) ran with `--newznab` on the same build. The provider-specific search, category listing, distinct consumer links, stale-reference checks and rotation passed after the query credential change. When a required proxy failed the origin recorded zero direct hits.

## Independent SABnzbd upload and delivery

The [paired comparison](../../../scripts/verify_sab_reference_compat.py) ran SABnzbd 5.1.3 and native Monarr Linux executable `ff90b1ee28ff29a6817d3b72187817b7cd3da38122c605a94a0588513b392e12` separately inside an unprivileged container with only loopback networking. Each server received one multipart POST with a synthetic NZB, a credential in the body and the response deliberately discarded. A second upload with a wrong key created no job. Both exposed a single paused job with a stable ID and a boolean queue pause flag. Resuming the job fetched a synthetic article. The test verified the completed file, its digest, repeat history and empty queue. The reference returned its local completion path. Monarr returned the configured export path, concealing the internal name. IDs are stable within each service and have different formats.

[Dedicated export checks](../../../scripts/verify_sab_export.py) on macOS daemon `06d33b569cd3bb879dd20e06c768297c35b4495e84ba036cf59901018d573c3f` covered rotation and rejected changed files. The paired test uses a purpose-built protocol client. It does not prove every independent application can use the endpoint. Callers requiring a query credential must retain their existing service.

## Track synchronization through the daemon

The [subtitle trial](../../../scripts/verify_subtitle_sync.py) used a synthetic video and audio pulses with a known 1,250 ms offset. The native track request passed through the worker to the Rust audio engine. The registered track and a single history event recorded the expected offset. Missing credentials, an invalid track and stale input failed. The media remained intact. This run used macOS daemon `76c0d9e14c98a3469f864b55ad11019e3891b4fac7f757588a93b75b91370c06`. Replay under concurrent edits is a separate worker check.

## Automatic HLS and subtitles

[WebKit playback](../../../scripts/verify_feed_ui.cjs) of a 20-second Matroska fixture on macOS daemon `c2dbe51df55f809a933e7148e89bb79bfebea2f3f7c6aa61e8ddd42843d5ceec` selected HLS automatically. A real WebVTT cue was visible at two buffered positions more than 2.5 seconds apart. The selection survived seeking with one session start. Closing the player drained the session. This trial predates the additional resume checks. Waiting for a finite duration during a paced stream had previously placed the first observation past the cue, so the test waits for buffered time inside the cue.

## Combined history through restart

[The combined history trial](../../../scripts/verify_combined_history.py) used the same macOS build as the subtitle trial. The endpoint denied a request before local recording was enabled. With the explicit opt-in, one authorized Plex observation and one stored local stop produced a total of two. Repeating the sync left it at two. Missing credentials, another account, a disallowed section and an unlinked section were denied. After restart the count was unknown until a successful sync restored the total of two. The script supplies synthetic server responses and database rows. The [snapshot checks](../../../crates/monarr-plex/src/combined_history.rs) separately exercised server isolation and simultaneous reads and updates. Reports, simultaneous player stops and an interrupted page still need a joint check.

## Independent NZBGet upload and delivery

[The paired NZBGet driver](../../../scripts/verify_nzbget_reference_compat.py) exercised NZBGet 26.3 and the [same Linux build as the SABnzbd comparison](#independent-sabnzbd-upload-and-delivery) in separate disposable profiles. It used POST JSON-RPC with Basic authentication and the ten-argument application upload carrying a `drone` identifier. Peer handoff was disabled. One paused job remained visible after the lost acknowledgement. Both histories preserved its ID and category after resumption. A wrong key produced no job. The consumer opened the completed file under its authorized root and verified its content.

The reference also included the built-in `*Unpack:` parameter with value `yes`. Monarr returned only the supplied identifier. The test checks these different sets explicitly. The ordinary eleven-argument upload succeeded on the reference but required separate work on the dedicated Monarr export. The paired ten-argument result grants no coverage for that case.

## Playback history during incomplete sync

In the [multi-page extension](../../../scripts/verify_combined_history.py), a deliberate failure on a later Plex history page made completeness unknown and the total null. After the complete page was restored, one Plex observation and one stored local stop again yielded a total of two. A second account stayed denied. The executable was `76c0d9e14c98a3469f864b55ad11019e3891b4fac7f757588a93b75b91370c06`. The [independent snapshot checks](#combined-history-through-restart) used concurrent reads against the same database. Concurrent player stops, widgets and exports need their own evidence.

## Staged imports and translated completions

The [YouTube recovery checks](../../../crates/monarr-arr/src/domains/youtube/recovery_tests.rs) reopened interrupted requests for a wanted episode and a queued video. The original staged file and destination were reused without another download. The wanted path initially reported its installed destination as its source. The corrected import event now names the same source as the durable receipt. Tampering held the request without disclosing the staging directory. [The database checks](../../../crates/monarr-db/src/catalog/youtube_publication.rs) also exercised rollback on a failed finalization.

The [qBittorrent sync checks](../../../crates/monarr-clients/src/qbit_sync.rs) withheld a malformed completion without suppressing the valid neighbor, then emitted the corrected path. With mappings configured, a path lacking a valid mapping was held until one was added. With no mappings, the ordinary identity case passed. This result applies to the sync event path. Other completion callers, restricted export access and in-flight revocation remain separate checks.

## Reader pages and progress

The [native reader trial](../../../scripts/verify_reader_import.py) ran with `--native-pages` against macOS build `0775b39fb70f9958ef0fb8738f087183c98f06f4cd8ae24bf2ef73f2bd98681e` with outbound traffic limited to loopback. The daemon imported an EPUB, a CBZ comic and two translations of a manga chapter. For the three CBZ files, the manifest, page order and page hashes matched the supplied images. Reading progress stayed separate by viewer and file on restart. Stale revisions, unrecognized fields, unavailable pages, changed input and a disabled reader were rejected. EPUB validation and import passed independently of the CBZ page service. The five [reader service cases](../../../crates/monarr-mediaserver/src/reader.rs) also exercised access and response headers. A browser reader is a separate check.

## Indexer editing and music history

The [provider trial](../../../scripts/verify_indexer_scope.py) on the same build added, edited and removed Torznab and Newznab configurations through the Prowlarr-compatible interface. Rotating credentials invalidated old references across restart. A failed mandatory proxy caused zero direct hits. This is evidence for the tested fields and two fixture protocols.

The [music trial](../../../scripts/verify_music_compat.py) verified a paged history with mixed artist IDs, an unknown artist on the single-artist route, stable identifiers through restart and chronological results from an inclusive boundary. The date comparison follows the pinned [Lidarr history controller](https://github.com/Lidarr/Lidarr/blob/3331d8a80ddecc714e25d430763122e999583b82/src/Lidarr.Api.V1/History/HistoryController.cs#L100-L112) and [history repository](https://github.com/Lidarr/Lidarr/blob/3331d8a80ddecc714e25d430763122e999583b82/src/NzbDrone.Core/History/EntityHistoryRepository.cs#L91-L109). The write check compares the resulting history to the seeded rows. The trial required no running Lidarr.

## Bounded video search

The [video daemon trial](../../../scripts/verify_video_rescan.py) on the same build verified the preview and paging of missing and below-cutoff searches. [Native search tests](../../../crates/monarr-media/src/wanted_search.rs) exercised dispatch with a local double, eligible targets, existing reservations and canary limits. The concurrent lost-response test recovered one owner with the default test stack. The earlier failures included a TV mock listening on a different path and a movie profile with upgrades disabled. The corrected fixtures demonstrated nine passes. Dispatch through an independent qBittorrent instance requires a separate result.

## Browser resume and synchronized tracks

[The served player trial](../../../scripts/verify_feed_ui.cjs) used the same build with WebKit and `--auto-hls`. A twenty-second sample started on HLS. WebKit observed the cue at two playback positions, closed the player and resumed from the saved position. The resumed session delivered its manifest, media and a correctly timed cue. The progress request advanced from the saved position. The fixture waits for the cue while the encoder is producing media. Waiting for the full duration first had moved playback beyond the cue. This is a software playback result on one test machine.

The [subtitle job trial](../../../scripts/verify_subtitle_sync.py) confirmed the 1,250 ms correction, one history entry and the installed sidecar’s actual SHA-256 and size in storage after shutdown. This checks a completed job. Recovery at the boundary between file replacement and recording the result is tested separately.

## Retirement profile and rehearsal

**13 December · P06.** The normal and build dependency trees for `usenet,media-tv,media-movies,indexers,web`, `nas-mediacenter,usenet,transcode,mediaserver,notifications` and `full` each include `monarr-usenet`. None enables `monarr-clients/protocol-fixture`. Reproduce with `cargo tree --offline --locked -e normal,build --prefix none --format '{p} features={f}' -p monarr --no-default-features --features <profile>`. All three [local build selection checks](../../../bin/xtask/src/verify.rs) passed. The optional fixture can exercise old saved data. Inbound HTTP compatibility still uses the native queue.

The [startup test](../../../scripts/verify_retired_clients.py) on the macOS development build `dfdaeadcc8be9b79d77eedeafcdd8331c21f01a0ea154ec1c15329fd7e3558fa` rejected enabled legacy queues and a retired default without printing credentials. A disabled client left the native owner healthy and the recording socket untouched. A separate discovery check then recorded **two unwanted connections** to simulated Sonarr and Radarr addresses. This first run failed. The UI test rejected stale owners and the built UI measured 1,048,434 compressed bytes against a 1,048,576 byte limit, leaving only 142 bytes.

The [protected archive rehearsal](../../../scripts/verify_native_archive_pair.sh) used the older isolated Linux executable `fb2794a1df22494bce537a7f156fc22bfa6f48c6b363eff32ec64dc7e24bafe2` and the new `native-protected` mode. A live read of an exclusively locked database failed in the initial harness. [The verifier](../../../scripts/verify_first_library.py) now checks the operating API while Monarr is running and inspects SQLite after stopping it. It confirmed no effects from invalid approvals, one accepted protected pack despite a dropped response, a first-segment checkpoint at the quota boundary, successful backup retrieval of the missing article, no repeat article on restart, no publication from a replayed corrupt ZIP and recovery of episode two after episode one committed. Four current videos and five receipts remained after the upgrade and restart. The older executable establishes that the fixture works. P06-D requires the same checks with the outgoing paths removed.

## Migration and quarantine checks

The [runtime reopening test](../../../bin/monarr/src/runtime/tests/retired_usenet.rs) passed its first run with pending, paused, accepted, uncertain and completed records in one file-backed database. In two sessions it refused old controls, late completion events, hash collisions and operator replay. The [intent and claim guards](../../../crates/monarr-db/src/usenet.rs) and the [destination recovery test](../../../crates/monarr-storage/src/lib.rs) also passed. Verifying physical file identities is a separate requirement.

Offline checks covered native and disabled configuration, rejection of a retired default, a missing provider with qBittorrent still configured, disabled watch roots, invalid provider certificate dates and identity, and a replay with downloader passwords distinct from NNTP passwords. A mixed source fixture initially rejected the name of a legitimate NNTP host because it contained the word `nzbget`. The corrected check compares the exact allowed vault slots and separately rejects the old control logins. Shared host names and the real daemon are checked separately.

## Retired jobs stay held

**P06-B passed locally on 13 December.** The [file-backed runtime test](../../../bin/monarr/src/runtime/tests/retired_usenet.rs) reopened old work twice. It covered an unsent submission, a lost reply, accepted work, a completed movie, a paused episode and an extra identity derived from an old instance. A late completion, automated reconciliation, fresh native uploads, conflicting intent reservations and stale controls all left the original job, submission, binding, history and library records unchanged. A completed file and a partially downloaded file retained their bytes, sizes and filesystem identities after each shutdown. Neither library directory was created. The recording endpoint received zero connections.

The same check group passed all 15 daemon cases, including the discovery and qBittorrent controls, a catalog-bound native download with a refused standalone replay, and separate HD and UHD imports with a same-tier collision. The 17 offline transition checks passed. A separate indexer reference test failed after a wrong-provider lookup invalidated the rightful caller’s reference. That result belongs to protected delivery and remains open until corrected.

## Protected native archive delivery

**P06-D passed on the isolated Linux build of 13 December.** SHA-256 `41c245dbb87220bca605ad084950dfc64864e55235f8de168371a68fbad59430` used `nas-mediacenter,usenet,transcode,mediaserver,notifications` and the `native-protected` mode of the [archive verifier](../../../scripts/verify_native_archive_pair.sh). The non-root container had a read-only image, private disposable storage and no external network. SABnzbd, NZBGet, Sonarr and Radarr were absent. All upstream services were local synthetic fixtures.

[The protected grab](../../../scripts/first_library_protected.py) refused an unauthenticated caller, a stale revision and a missing revision without creating a job. The verifier discarded the accepted response body, crashed the writer, checked one document fetch, one grab, one binding and one native pack, and found no outgoing submission. A second crash preserved exactly segment `[0, 0]`. The primary provided part one once and reported part two missing. Only the backup supplied part two. A corrupt ZIP and its replay retained one error identity, no manifest, no media and no additional retrieval. The valid manifest survived another interruption after E01 was committed. Only E02 needed import on reopen.

[The library checks](../../../scripts/verify_first_library.py) verified the upgrade, four current playable files, five receipts, unchanged unrelated files and seeds, paused work, protected credentials, denied stale import, request outcomes, and two restored Monarr database copies. The copies were opened with Monarr. Their compatibility labels describe the incoming API. This build preceded further changes to legacy selector rejection and provider credentials. The direct path result does not qualify those changes or any installation.

A separate wrong-provider check exposed eviction of an unrelated caller’s release token. [The reference lookup](../../../crates/monarr-indexers/src/app_sync.rs) now verifies ownership before evicting any stale entry. Its concurrent claim and stale callback checks passed. The adjacent `prowlarr_encrypted_routing_restart_and_ambiguous_create` test failed with a missing application preview. Track the application sync path under P07 and P03.

## No outbound Usenet routing

**P06-A passed locally on 13 December.** The [retired client verifier](../../../scripts/verify_retired_clients.py) ran against macOS debug SHA-256 `a1361adabb4991ad76c7ab49d150b6919ae9642ed6a2f0fab6237cc45f7d9379` under a loopback-only network policy. All four scenarios passed. Enabling a retired queue or naming a retired default failed with redacted migration advice. A disabled entry created no active client. Discovery, indexer refresh, library discovery and restart produced zero connections to the recorder for SABnzbd, NZBGet, Sonarr and Radarr. The old discovery behavior and the routing API’s earlier acceptance of an obsolete backend name both failed this check before correction.

The [routing controls](../../../bin/monarr/src/runtime/control_transfers.rs) refused retired names, including on a partial update. Active routing remained unchanged, the only selectable Usenet client was native, stale numeric IDs failed and qBittorrent remained selectable. The [persisted settings checks](../../../bin/monarr/src/runtime/tests/retired_usenet.rs) also rejected stale saved defaults and per-kind overrides on reopening. The focused daemon run passed 22 cases, including the two-restart job and file checks, provider binding and authorization. The [build profiles](#retirement-profile-and-rehearsal) separately verify production dependency selection.

## Provider and downloader separation

**P06-C passed locally on 13 December.** The [offline plan](../../../crates/monarr-transition/src/lib.rs) retained the native servers and torrent mappings across a second pass, with no outgoing downloader, downloader secrets or inherited grants. Discovery skipped the four retired endpoints while still probing the synthetic torrent client. A provider whose name contained a retired downloader name remained a valid NNTP source. The earlier [missing-provider and redaction checks](#migration-and-quarantine-checks) remain applicable.

The [slot isolation test](../../../bin/monarr/src/transition.rs) exercised a shared hostname, an unambiguous hostname and explicit vault references. Ambiguous credentials stayed unresolved. The [bootstrap checks](../../../bin/monarr/src/runtime/bootstrap.rs) exercised missing, invalid and reserved references without sending a placeholder or silently falling back. Three additional filtered cases on the same test binary passed for fresh provider staging, explicit resolution and primary and fleet qBittorrent credentials. Reproduce the daemon check with `python3 -B scripts/verify_retired_clients.py --binary <path-to-monarr>` using a disposable test environment. No installation or live service was changed.

## Inventory after Usenet retirement

The Rust and Python [inventory commands](README.md#reproduce-the-inventory) produced identical JSON after normalization on 13 December. All six synthetic checks in [verify_arr_coverage.py](../../../scripts/verify_arr_coverage.py) passed. There were 25 discovery kinds, 95 of 95 workflows with a named test, 631 test links, 237 candidate routes and 778 unmatched operations among 1,015 pinned operations. The [test list](fixtures.csv) includes 35 links to the outgoing protocol fixtures for historical behavior. Those links give no credit for removal, and a route match alone gives no credit for behavioral parity.

## Alternate route without the managers

**P07-D passed locally on 13 December.** Linux SHA-256 `0e6dd0f95fcf83eb6a4b0d5fdfa792f98a77f0e033b9ae0d692831881a11e54a` ran the [first library](../../../scripts/verify_first_library.py) with `--transmission --contention` in a non-root container without external network access. Two isolated Transmission 4.0.6 profiles held different hashes with the same numeric ID. The dropped acknowledgement stayed attached to the original submission while the sibling was offline. Restoring connectivity and rotating the RPC session recovered the intended job. The paused sibling, file flags, trackers, slots and seed identities were unchanged. There were 1,799 successful full reads and 1,799 successful range reads of E02 during the E01 replacement. A late film and a stale E01 import were held. After restore and replay there were four active videos and five receipts. Neither catalog manager nor external Usenet client was present.

The [adapter tests](../../../crates/monarr-clients/src/transmission_tests.rs) and [session handshake](../../../crates/monarr-clients/src/lib.rs) passed six focused cases covering the legacy and JSON-RPC forms, response correlation, slot and label checks, session renewal, instance isolation and reuse of a numeric ID. Only the 4.0.6 trial used a separate Transmission binary.

The [protected archive test](#protected-native-archive-delivery) passed again on this same Linux build, including the dropped response, both interruptions, one backup article, corrupt archive replay, both movie tiers and both restored copies. The later application-sync refusal and browser changes require separate checks on a newer build.

## Detached video catalog and guarded preview

**13 December · P07.** The earlier video verifier expected old storage paths to become active on import. The [snapshot verifier](../../../scripts/verify_catalog_snapshot.py) now requires an empty root, no file authority and an unmonitored item even when a detached source says the file was available. Both TV and movie replays preserved one identity. The inactive Prowlarr inventory remained redacted.

A live backlog search without the reviewed selection reached the automation gate. The [HTTP handler](../../../crates/monarr-web/src/handlers_media.rs) now requires a matching 64-character revision for live missing and cutoff searches. The real browser then found that the preview read `season_number` and `episode_number` while Monarr provided `season` and `episode`. The [preview](../../../crates/monarr-web/src/ui/backlog.js) now displays the native fields. On macOS debug SHA-256 `ca83ec1b068c6697cfbd42e59c7ddc6a1ad0fd358879c60d8e8d68be30472f3e`, the [rescan and WebKit trial](../../../scripts/verify_video_rescan.py) passed with the embedded assets, three preview requests and no live browser submission. It verified labels, paging, repeated selection, authorization, restart, rejection of the changed inode and unchanged control records.

The [application sync method](../../../crates/monarr-indexers/src/app_sync.rs) refuses outbound Sonarr and Radarr reconciliation. The old reconciliation simulation is compiled only in tests. Local category selection still works. On macOS debug SHA-256 `e1c21ca571cda1bd1faa2f945238d9d78bc8cdcb16b786afa731809fe7e6a749`, the [traffic recorder](../../../scripts/verify_retired_clients.py) also checked persisted application records. Authenticated previews and confirmed writes both returned HTTP 403 without contacting the saved endpoints or changing the records. Unknown IDs returned 404. The disabled application stayed inert. Offline credential harvesting no longer creates outgoing slots for either catalog manager, including aliased sources. Existing inbound API compatibility remains available.

## Local catalog replay and episode identity

**13 December · P07-A, B and E.** The [offline video review](../../../crates/monarr-media/src/import_arr/video_review.rs) reconstructed a TV series and film, episode links, local file identities, quality profiles, custom formats, delay and release profiles, tags, blocklist, collection, naming and calendar in an isolated in-memory database. Replaying the same data retained file identities and the operator’s change to pilot-only monitoring. The second quality test selected the below-cutoff episode even though it had a higher custom-format score. The [fidelity cases](../../../crates/monarr-media/tests/sonarr_radarr_fidelity.rs) use detached data, with no live catalog API.

The [CLI verifier](../../../scripts/verify_catalog_snapshot.py) passed on the [browser trial build](#detached-video-catalog-and-guarded-preview). It repeated both reviews with matching counts, checked source bytes, rejected invalid inputs and preserved the inactive import contract. The [backup verifier](../../../scripts/verify_arr_backup.py) created two copies in each domain, checked refusal on a read-only destination and successful recovery after access returned. Each detached database was restarted twice with independent synthetic configuration. The interrupted command was marked orphaned. The [history verifier](../../../scripts/verify_video_history.py) checked nine rows per domain through four routes. Twelve focused backup, rescan and replacement tests passed separately.

A compatibility test required a generated ID even when the source supplied episode ID 1001. The history projection already retained 1001. The [queue](../../../crates/monarr-media/src/tv_automation.rs) still generated an unrelated number. The corrected check and [new fallback case](../../../crates/monarr-media/tests/sonarr_radarr_fidelity.rs) require the exact same ID across the episode listing, details and history for both an explicit ID and an episode with none. The queue test verified the same rule and rejected a foreign episode. All 13 fidelity cases passed on their latest runs across these changes. The separate repair and full-route trials remain necessary.
