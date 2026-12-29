# Native Usenet setup and verification

[Documentation](README.md) · [First provider](#first-provider-setup) · [Archive worker](#native-archive-processing-and-queue-views) · [Queue API](#native-queue-http-endpoints) · [Earlier trials](#evidence-and-limits)

Monarr downloads articles directly from a Usenet provider. An NZB lists the articles to retrieve. An indexer can help find that NZB. The provider, the indexer and a client submitting a job each use separate credentials.

| Your goal | Configuration |
| --- | --- |
| Download directly from a provider | Enable `modules.usenet`, add a server under `[[usenet.servers]]` and [seal its password](#first-provider-setup). Leave the queue API off. |
| Extract an archive or repair damaged files | Enable [processing](#native-archive-processing-and-queue-views). Allow repair separately. Verify that the host or dedicated worker can isolate the job. |
| Let a client inspect the queue | Configure [incoming SABnzbd or NZBGet requests](#native-queue-http-endpoints) with a separate key and category scope. Begin with `writable = false`. |
| Export a verified copy for another application | Review the [NZBGet consumer profile](#sonarr-or-radarr-as-a-downloader-client) and its separate directory and permission requirements. |
| Upgrade an old downloader setup | Disable legacy `[[usenet.queues]]` entries. The only supported outbound instance is `usenet`. [Historical jobs](arr-rebuild/06-remote-usenet.md) keep their original owners and stay on hold. |

## Implementation and validation

Native Usenet is experimental and disabled by default. Start with an isolated library. Check the history, the verified file and its catalog mapping after restart. A job can complete successfully without being attached to a title.

The [13 December retirement checks](arr-rebuild/06-remote-usenet.md#recorded-checks) covered the removal of outgoing SABnzbd and NZBGet routes. The [TV and movie trials](arr-rebuild/evidence/p07-candidate-2026-12-13.md) exercised interrupted processing and replacement on specific disposable builds. See [P05](arr-rebuild/05-native-usenet.md#remaining-work) for outstanding native checks and [P08-F](arr-rebuild/08-requests-and-compatibility.md#remaining-work) for incoming client behavior.

| Direction | Verified in isolation (historical 12 Dec) | Active scope and remaining work |
|---|---|---|
| [P05 · Native NNTP](arr-rebuild/05-native-usenet.md#execution-sequence) | The [provider restart](arr-rebuild/evidence/delivery-2026-12-12.md#native-provider-crash-trial) preserved verified articles. Separate runs covered repair, archive refusal and the plain-file pack with two movie tiers. | Complete native TV/movie download, processing recovery, verified import, replay, denial and restart with predecessor absent. |
| [P06 · Native Usenet replacement](arr-rebuild/06-remote-usenet.md#execution-sequence) | Historical 12 Dec runs tested SABnzbd 5.1.3 and NZBGet 26.3 on the [library replay](arr-rebuild/evidence/delivery-2026-12-12.md#five-outbound-routes) and [protected-feed comparison](arr-rebuild/evidence/delivery-2026-12-12.md#protected-feed-retry-and-refusal). | [Retired jobs](arr-rebuild/evidence/execution-2026-12-12.md#retired-jobs-stay-held) stayed held through two restarts. [Protected native delivery](arr-rebuild/evidence/execution-2026-12-12.md#protected-native-archive-delivery) recovered a verified segment and an interrupted import. See the phase table for current routing and migration checks. |
| [P08-F · Inbound compatibility endpoints](arr-rebuild/08-requests-and-compatibility.md#execution-sequence) | Historical 12 Dec [Sonarr and Radarr checks](arr-rebuild/evidence/delivery-2026-12-12.md#real-consumer-checks) imported plain and ZIP samples through NZBGet under observation while SABnzbd query-key GETs returned 405. | Preserve useful inbound compatibility endpoints served by Monarr without legacy fallback, app polling or credential reuse. External consumer apps are removed from runtime and optional for comparison. |
| [Monarr peer handoff](arr-rebuild/06-remote-usenet.md#verified-peer-handoff) | The peer importer retained E01 and held altered E02 bytes until the original was restored. | Historical importer only. Preserve old receipts. The importer relied on an outgoing queue that current configurations reject. |

### Configure a route

1. Check [build features](../bin/monarr/Cargo.toml). The default `full` profile includes `usenet`. A custom `nas-mediacenter` build needs the extra `usenet` feature. Back up the configuration before changing it.
2. Edit the existing sections in `monarr.toml` using the [example](../monarr.example.toml) as a reference. Disable or remove legacy `[[usenet.queues]]` entries. Set `default_instance = "usenet"` under `[usenet]`. Check that the download directory belongs to this installation and that any Usenet route selects the native instance.
3. [Configure the provider](#first-provider-setup), set `usenet = true` under `[modules]` and enable the relevant media domain for automatic imports. A provider login and a former downloader's web credentials serve different purposes.
4. For archive processing, set `enabled = true` under `[usenet.processing]`. Keep `verify_par2 = true` under `[usenet]`. Set `repair = true` in the processing table only if you want recovery in private scratch space. Review `max_files`, `max_output_bytes` and `timeout_secs`.
5. Restart the test instance. Check `/api/v1/status` and `/api/v1/transfers` with the appropriate credentials. Investigate a missing mount, changed identity or uncertain submission before retrying. Verify the imported file through the account that will use it.

#### Dedicated worker in Compose

Choose [the worker override](../docker-compose.usenet.yml) if the host cannot isolate a local decoder or you prefer a networkless worker. Create an empty, private directory owned by the configured PUID and PGID with mode 0700. Set `MONARR_USENET_WORK_DIR` to that directory and `worker_dir = "/jobs"` under `[usenet.processing]`. Validate the combined configuration before starting the services.

```sh
docker compose -f docker-compose.yml -f docker-compose.usenet.yml config -q
```

Use both Compose files when starting the installation. The worker has a read-only root, no network or Linux capabilities and only the scratch mount. Keep this directory separate from libraries and other installations. After an interruption, inspect any remaining `.processing-*` directory before retrying. Monarr refuses to reuse unclaimed scratch. Once configured, a missing or untrusted worker socket holds the job with the inputs intact.

### First provider setup

A Usenet provider supplies a server address, encrypted connection port and login. A search service helps find NZB files. For a first test you can get a sample NZB directly from a provider that offers one. An NZB is a list of pieces to fetch, so its file size does not measure how much data the download will use.

1. Open **Settings → Secrets Vault** in the test installation over a trusted connection. Find `usenet.primary.password`, choose **Set**, enter the provider's NNTP password and select **Seal in Vault**. Keep activation links and credentials private. Saving a password performs no network test.
2. In the [`[[usenet.servers]]` example](../monarr.example.toml), replace the sample host, port and username with the provider's NNTP details. Keep `use_tls = true`, set `connections = 1` for the first check and leave `password = "${secret:usenet.primary.password}"` as a reference. Finish [route setup](#configure-a-route) and restart the test instance. Follow the [account validation limits](#6-validate-production-accounts-one-route-at-a-time) before making requests.
3. The native downloader can use this account directly. Keep the incoming queue interfaces disabled unless another client needs them. A separate random `web.usenet_compat.api_key` grants access to those interfaces only when enabled and scoped. Never reuse the provider's password for this purpose.

#### Isolated provider check

Build the [diagnostic](../crates/monarr-usenet/examples/provider_check.rs) with `cargo build --locked -p monarr-usenet --example provider_check`. Run `provider_check HOST` from the target's `debug/examples` directory using the provider's trusted DNS name. Feed it a private pipe with a newline-terminated username and password on separate lines. Keep both out of shell arguments, environment variables, logs and files. It rejects terminal input. The default checks one TLS connection on port 563, authenticates and disconnects.

For a permitted test article, add `--one-piece` and append a single-file NZB to the same pipe, then close it. The diagnostic selects the smallest positive advertised segment up to 1 MiB. It allows one BODY request, caps the accepted NNTP body at 1 MiB including framing and applies a 15-second network timeout. The NZB itself has a separate 1 MiB limit. The diagnostic verifies the decoded size, multipart number when present and CRC, then drops the bytes. It runs outside the scheduler, vault and quota ledger. Account for usage separately. See the [NAS test](RUST_CONSOLIDATION.md#live-article-checks-on-the-nas).

<a id="experimental-rust-helpers-and-queue-views"></a>
### Native archive processing and queue views

Monarr handles extraction, PAR2 verification and repair in its own Rust workers. Older `archive_bin` and `par2_bin` strings, including `bsdtar`, `par2` and absolute paths, are [converted on load](../crates/monarr-core/src/config.rs) to `monarr-archive` and `monarr-par2`. These names identify built-in operations. No binary lookup or installation is required for either decoder. Processing, repair and password handling keep their separate opt-ins. An unsupported format or failed integrity check leaves the original files available for review.

The [startup rehearsal](../scripts/installation_profile_startup.py) compares a native profile with an older manifest that explicitly requests an external PAR2 helper. Only the old evidence manifest has that dependency. Both daemon profiles use native processing. The [repair interruption trial](../scripts/verify_p07_repair_interruptions.py) builds its own parity fixture by default. Developers can pass an explicit `--par2` path to generate an independent comparison fixture.

**28 December 2026 · Linux ARM64 verification.** The static `archive,usenet` build with default features disabled ran in isolated guests without external helpers. With Landlock and seccomp, local and networkless workers extracted identical ZIP contents. With Landlock disabled on the same kernel, local processing refused the job and the networkless worker succeeded. In both runs the worker used PAR2 to repair and reverify a damaged file, rejected unsafe requests and restarted cleanly. The daemon reopened SQLite with unchanged credentials after restart. Docker image builds, other architectures and live providers were outside this check.

For local jobs, omit `worker_dir`. On little-endian Linux x86-64, ARM64 and RISC-V 64, Monarr tests the [Landlock and seccomp policy](../crates/monarr-archive/src/linux_sandbox.rs) in disposable children before accepting work. Both the read-only and repair probes must succeed. The worker installs the policy again before parsing any input. It requires [Landlock](https://docs.kernel.org/userspace-api/landlock.html) filesystem ABI 3 or newer, no new privileges and a syscall allowlist. Only a repair may write regular files in its private scratch directory. A failed capability probe selects the existing Bubblewrap sandbox if its namespace probe succeeds. macOS uses the system sandbox launcher. When no isolation works, processing stays on hold. User-supplied completion hooks keep their separate sandbox requirements.

For a dedicated worker, build the daemon and the networkless `usenet-worker` service from the same source with the `usenet` feature. The worker starts without the main configuration, vault or database. Its only shared mount is `/jobs`. Run the service as a non-root user with the network disabled, all capabilities dropped, no new privileges and a read-only container root. On supported Linux architectures with Landlock ABI 3 or newer, each child also installs the local per-job policy. This needs a readable `/proc/self`, private job files and permission to install seccomp filters. Setup failure stops the job. Older kernels retain the dedicated container boundary. Never run this service directly on an unconfined host. Both sides check socket ownership, private permissions and peer identity. The [worker protocol](../crates/monarr-usenet/src/worker/server.rs) accepts only the native framed archive operations and bounded PAR2 requests. Older command-based workers must be upgraded. The Compose health check runs `monarr usenet-worker --healthcheck`. It checks the private socket and live worker lock without queuing a job.

```toml
[usenet.processing]
enabled = true
repair = true
worker_dir = "/jobs"
```

- The Rust selector handles ZIP32 and ZIP64 (stored, Deflate, BZip2, LZMA, Zstandard or XZ), plain TAR, TAR.GZ, TAR.BZ2, TAR.XZ, TAR.ZST and supported RAR4/5 and 7z sets. TAR supports bounded PAX paths and GNU long names. For multipart RAR, supply contiguous `.part01.rar` volumes or `.rar` followed by `.r00`, `.r01` and so on through at most `.r99`. The worker opens the staged volumes separately. The hard limits are 128 volumes and 64 GiB of combined input per set. For 7z, use a single `.7z` or contiguous `.7z.001`, `.7z.002` and subsequent volumes. Do not mix standalone and numbered files with the same base name.
- For ZIP, supply a standalone `.zip`, consecutive `.z01`, `.z02` and subsequent disks ending in `.zip`, or byte chunks starting at `.zip.001` without a separate `.zip`. The [directory reader](../crates/monarr-archive/src/zip_entries/directory.rs) resolves offsets relative to each disk in the first multipart format. In the second format one logical disk spans all chunks, even when a chunk ends inside a header. The native worker requires one unambiguous directory, full coverage of each member, and a valid checksum before publication. Missing pieces, duplicate numbers, mixed layouts, unrecognized prefixes and unsupported encryption stay out of the library.
- To enable [WinZip AES](../crates/monarr-archive/src/zip_entries/winzip.rs), set `enabled = true` and `encrypted_zip = true` under `[usenet.processing]`. This is off by default. AE-1 and AE-2 support stored, Deflate, BZip2, LZMA, Zstandard and XZ members with AES-128, AES-192 or AES-256. The same codec and output limits apply to encrypted and plain members. Up to 128 encrypted members per job may share one password. Each must have a distinct salt. Legacy ZIP encryption remains unsupported.
- If a download needs a ZIP password, open **Settings → Secrets Vault**, choose **Set** on its `usenet.archive.` entry, then **Resume** the held transfer. Use **Forget** after confirming the import. A job paused for processing can appear as downloading with zero bytes left in [Radarr](https://github.com/Radarr/Radarr/blob/v6.4.4.10685/src/NzbDrone.Core/Download/Clients/Nzbget/Nzbget.cs#L61-L89). Use Monarr's transfer state to check whether it needs attention.
- For the API, use the native transfer's 40-character lowercase `info_hash` to address its password. Send an authenticated operator `POST /api/v1/secrets/usenet.archive.<info_hash>` over a trusted connection with the password in the JSON `value` field (1–1,024 UTF-8 bytes, spaces preserved). Keep it out of URLs, logs, shell arguments and NZB metadata. The parent reads that vault entry on demand and sends only derived keys to the private decoder. A wrong password or failed authentication holds the job. After correcting the entry, send `{"action":"resume"}` to `POST /api/v1/transfers/<info_hash>/control` to reuse verified inputs. Remove the slot with `DELETE /api/v1/secrets/usenet.archive.<info_hash>` when finished. Identical NZB bytes reuse the same slot until deletion.
- The [BZip2 reader](../crates/monarr-archive/src/bzip.rs) accepts one stream per ZIP method 12 member or 7z BZip2 folder. For `.tar.bz2`, `.tbz2`, `.tbz` and `.tb2` it can join up to 131,072 independently checksummed streams into one TAR. A bare `.bz2` does not select this reader. The worker checks each block, the combined checksum and final padding, even after reaching the TAR end markers. It holds files with incomplete runs, trailing data, legacy randomized blocks or a block that cannot fit in the 4 MiB compressed input window.
- [ZIP method 14](https://pkware.cachefly.net/webdocs/casestudies/APPNOTE.TXT) requires the end-of-stream flag, a five-byte LZMA property block and a dictionary between 4 KiB and 64 MiB. The Rust worker bounds input and output separately and checks the final decoder state, size and CRC before accepting a member.
- The [Rust Zstandard reader](../crates/monarr-archive/src/zstandard.rs) accepts ZIP method 93 and its older ID 20, plus `.tar.zst`, `.tar.zstd` and `.tzst`. It allows one frame with a window up to 64 MiB and no external dictionary. TAR requires a frame checksum. ZIP checks the member CRC or authenticated envelope and any supplied frame checksum. Extra frames, trailing bytes, bad lengths and oversized output stop extraction. A bare `.zst` or `.zstd` does not identify a TAR. Native processing keeps unsupported inputs for review. No Zstandard executable is needed.
- ZIP method 95 and `.tar.xz` use one [streaming XZ reader](../crates/monarr-archive/src/xz.rs). It validates the header, footer and index before decoding a single stream. Each of up to 10,000 blocks must use one LZMA2 filter with at most a 64 MiB dictionary and CRC32, CRC64 or SHA-256. Unsupported filters, concatenated streams, missing checks and damaged trailers stop extraction.
- The [Rust 7z reader](../crates/monarr-archive/src/seven_zip.rs) handles stored, Deflate, BZip2, LZMA and LZMA2 streams, including solid blocks and compressed headers. Each folder may use one supported codec followed by at most one size-preserving filter, either Delta with distance 1–256 or a BCJ filter with the default offset. Supported BCJ architectures are x86, ARM, Thumb, ARM64, PowerPC, SPARC, IA-64 and RISC-V. It must carry a checksum for its complete output or for every member. Header size is limited to 4 MiB and dictionaries to 64 MiB. Encryption, BCJ2, additional filters, external metadata and unsupported codecs hold the job for review.
- Use the same build for the daemon and worker. One read-only worker call streams names, sizes and contents. Enabling WinZip AES adds a preliminary bounded ZIP metadata check. The parent counts discarded files against the limits, checks paths and verifies the retained files. The stream must end cleanly and the worker must exit successfully before publication. Limits include 10,000 entries, 4 MiB of framing metadata, 64 GiB of output and 1,000-fold expansion. Lower configured limits apply. Links, conflicting metadata, incomplete volumes, missing or incorrect passwords, unsupported compression and failed integrity checks hold the job. A native decoding error never triggers a second decoder.
- With PAR2 verification on, Monarr checks for the PAR2 signature at byte zero while calculating each input's SHA-256 and yEnc CRC. This lets the [processor](../crates/monarr-usenet/src/processing.rs) discover an index or repair volume with an unrelated filename. A signature routes data to the verifier. A malformed volume or a job with only unusable parity cannot authorize publication.
- [Name recovery](../crates/monarr-usenet/src/processing/aliases.rs) uses protected file descriptions from all supplied sets. An intact, unclaimed input must match the size, first 16 KiB and full contents of exactly one absent member. Two candidates for one name, tied destinations, overlapping sets and damaged anonymous inputs require review. Repeated copies of the same Main packet count once against the combined file limit. Only private copies receive temporary volume suffixes or restored names. The downloaded filenames, data and checkpoint identities stay intact. The worker must verify the set, and each supplied yEnc CRC still applies to its recovered payload.
- Monarr groups hidden PAR2 volumes by the recovery set ID in their packets. A corrupt input with only a signature as identification causes a hold even when another set verifies.
- For an NZBGet consumer, `ParStatus` and `UnpackStatus` reflect the processing steps recorded with the published files. For example, a PAR2 index called `example.zip` cannot establish that a ZIP was extracted. An older in-flight publication without those fields can still complete its existing file checks, but it reports `NONE` for the undocumented steps.
- PAR2 uses the [PAR2 specification](https://parchive.github.io/doc/Parity%20Volume%20Set%20Specification%20v2.0.html) for packet and slice checksums and the Rust repair library for recovery math. Hard limits include 16 MiB slices, 32,768 source slices, 256 missing slices, 64 MiB of repair rows and 64 GiB of protected data. Each volume must describe one set. Rust repair reuses verified slices across files in the same set. It checks block boundaries, the end of a shortened file and misaligned windows using a rolling CRC. Per set, the interior scan and candidate rehash each have a separate 64 MiB budget. A shift outside these budgets may require additional parity. A matching length, MD5 and CRC are required. Reordering alone can succeed with just the PAR2 index. Two members with different lengths can trade places if their lengths identify one unique reciprocal pair and both files pass all checks against the opposite descriptor. The worker verifies the staged replacements again before changing either scratch file. Missing data still needs independent recovery rows. For a file with extra bytes, only aligned slices within the declared length enter the index. A [damaged prefix](RUST_CONSOLIDATION.md#damaged-files-with-trailing-data) can use verified slices or recovery rows unless the observed length could belong to another unresolved member. Every declared slice, the first 16 KiB and the complete staged file must pass their checks before replacement. The aggregate excess, including the longer side of a swap, is bounded by 64 MiB and counts against the 64 GiB budget. These checksums detect corruption and cannot prove provenance. Up to 256 changed files are staged in private scratch before replacement. The daemon requires successful verification again before extracting or publishing.
- `monarr usenet-compat --client sabnzbd --view queue` reads a transfer snapshot through local IPC. Use `--client nzbget --view listgroups` for the other layout. Both support `--view history`. Add `--stdin` to consume the JSON from `monarr transfers` offline, up to 16 MiB. Views include only native jobs and use opaque names. They omit output paths and cannot authorize an import. The offline IDs come from the snapshot digest. Use the live endpoints to obtain IDs for queue controls.

### Native queue HTTP endpoints

Build with `web` and `usenet`. Enable both modules, configure a native NNTP route and store a dedicated random credential in the vault. Keep the following block disabled until the server, credential and allowed categories are ready. The web admin token, sessions and local-network bypass grant no access to either queue endpoint. Use a trusted local connection or TLS.

```toml
[web.usenet_compat]
enabled = true
api_key = "${secret:web.usenet_compat.api_key}"
writable = false
verified_handoff = false
categories = ["tv", "movies"]
```

Both endpoints accept POST requests without URL parameters. Set `writable = true` to permit uploads, queue edits and individual pause/resume commands. The runtime mutation policy still applies. Scope applies to reads and writes. Category names support up to 32 ASCII letters, digits, underscores or hyphens. Use `""` for uncategorized jobs. An empty list grants access to no jobs.

| Endpoint | Authentication | Accepted requests |
| --- | --- | --- |
| `/sabnzbd/api` | `apikey` in the form body, before the file for multipart uploads | URL-encoded `mode=version`, `get_cats`, `queue` and `history`. The last two accept `start` and `limit`. For one active group send `mode=get_files&value=<nzo_id>`. Use `move_nzf_bulk` to change scheduling order. Category discovery returns only granted names and uses `*` for an explicit uncategorized grant. Set `mode=queue`, `name=pause` or `resume` and `value=<nzo_id>` for a single job. Multipart `mode=addfile` takes file `name`, `cat`, optional `nzbname` and [priority](#sabnzbd-queue-order). Use `switch` to move a waiting job or `queue` with `name=sort` to order eligible groups. |
| `/nzbget/jsonrpc` | HTTP Basic with username `monarr` and the queue key as password | JSON with `id`, `method`, `params` and optional `"jsonrpc":"2.0"`. Supports `version`, scoped `config` and `status`, `listgroups`, `listfiles`, `history`, the eleven-argument `append` form used by the Monarr adapter or the [consumer profile](#sonarr-or-radarr-as-a-downloader-client), and `editqueue` for [group priority](#nzbget-group-priority), [group moves](#nzbget-group-moves), group and file pauses, resuming, file moves and [history actions](#nzbget-history-actions). |

For the [SABnzbd queue and history API](https://sabnzbd.org/wiki/configuration/5.1/api), Monarr accepts `cat` or `category`, `nzo_ids` and `status` in the form body. Each takes up to 256 comma-separated values. Use the returned status spelling and opaque IDs. Here `*` means uncategorized. History also accepts `failed_only=0` or `1`. A request for failures alone conflicts with any other specified status. The queue applies category permissions and all filters before computing totals and paginating. For example, `cat=tv&status=Paused&start=0&limit=10` selects the first ten paused TV jobs visible to the credential.

For a queue read, an omitted or zero `limit` requests all matching jobs up to 10,000 and ignores a valid `start`. A positive limit enables paging. History rejects an explicit zero because Monarr has no equivalent of SABnzbd's configured history page size. Keep sending the key in a POST body. See the [Sonarr and Radarr checks](arr-rebuild/evidence/usenet-contracts.md#independent-consumer-checks) before attempting to use these routes as a drop-in downloader.

#### NZBGet discovery

Both [config](https://nzbget.com/documentation/api/config/) and [status](https://nzbget.com/documentation/api/status/) take an empty parameter list. A read-only key is sufficient. With a versioned request the response echoes the caller's numeric or string ID and includes `"version":"1.1"` as observed on NZBGet 26.3. The `version` method itself identifies Monarr.

- `config` lists the granted, named categories as `Category1.Name`, `Category2.Name` and so on. It omits the uncategorized grant, paths, servers, credentials and other settings. For example, POST `{"jsonrpc":"2.0","id":"eab4df29","method":"config","params":[]}` using the dedicated Basic credential.
- `status` reports the remaining unpaused bytes of visible jobs as high and low words and whole MiB. It includes the download rate in bytes per second, both rate words, standby state and count of visible jobs in verification or processing. `DownloadPaused` refers to the global pause register. It stays false because the native scheduler pauses groups and files individually. An idle queue with all files held reports zero remaining schedulable bytes.
- To see how many bytes can run, subtract each group's paused bytes from its remaining bytes. A job's `ActiveDownloads` counts in-flight articles. The default profile accepts no custom post-processing parameters and returns an empty `Parameters` array. Only the consumer profile retains a caller ID.

The NZBGet [listgroups](https://nzbget.com/documentation/api/listgroups/) and [history](https://nzbget.com/documentation/api/history/) responses include high and low size words and whole MiB. Live records supply file and article counts, including successful articles. Active jobs report remaining file counts. History reports the completion time in Unix seconds when known. Offline snapshots omit unavailable details.

#### SABnzbd queue order

A plain `addfile` upload accepts −1 (Low), 0 (Normal, the default), 1 (High) or 2 (Force). Use −2 for a manually paused Normal job. A peer token or verified handoff accepts only 0 or −2. Only new ordinary SAB uploads carry the provenance needed for these scheduling commands. Earlier jobs retain their existing controls.

Send each command as a form POST with the API key in the body. Use the actual `nzo_id` from the live queue.

- `mode=switch&value=SABnzbd_nzo_42&value2=0` moves the source to the first visible position. The destination can also be another visible job ID. Indices count the full category-authorized queue before search filters or paging. Refresh that queue before changing positions. The moved group takes the destination priority. Read `result.position` and `result.priority`. Position −1 means no move, including a replay at the same position. Negative input indices are invalid.
- `mode=queue&name=priority&value=SABnzbd_nzo_42&value2=1` changes the rank of one waiting job. The reply gives its zero-based `position`, or −1 on refusal. A new rank joins the end of its class except Force, which joins the front. Repeating a rank preserves manual ordering. A priority change preserves group and file holds. Even Force must pass the time, capacity, disk and quota checks.
- `mode=queue&name=sort&sort=size&dir=asc` sorts eligible waiting jobs in all categories granted to this key. Higher priorities stay first. Equal values keep their existing order. Active transfers, catalog bindings, other upload types and ungranted categories retain their slots. Read filters and page limits cannot restrict a bulk write and are rejected. Use `asc` (default) or `desc`. A successful sort returns `{"status":true}`.

| Sort field | First in ascending order |
| --- | --- |
| `name` | Alphabetically first public queue name. Original subjects stay private. |
| `size` or `bytes` | Smallest total file size |
| `avg_age` | Newest average posting date across files. A missing date uses the intake timestamp. |
| `remaining` | Smallest fraction still to download. An unknown total counts as entirely remaining. |
| `remaining_bytes` | Fewest bytes still to download |

Read the queue again after editing. The source, switch target and all groups whose stored slots would change must be eligible, unbound uploads in scope. A priority change is refused until outstanding article progress has been checkpointed. The [comparison](arr-rebuild/evidence/native-scheduling.md#group-moves) records restart and failure behavior.

#### NZBGet group priority

For an ordinary named upload, set the fourth argument of the eleven-argument `append` to a signed integer. A higher number runs sooner among eligible groups of the same queue class. The duplicate score independently chooses between releases. Replaying the original upload keeps any later scheduling edit. A conflicting initial priority does not claim the existing job. Unnamed uploads and peer tokens require an initial priority of zero. The Sonarr and Radarr consumer profile has its own limits.

Use a writable key for one waiting, unbound group in the caller’s category. For example, send this request to change the priority of group 42.

```json
{"id":10,"method":"editqueue","params":["GroupSetPriority","50",[42]]}
```

The edit accepts a signed 32-bit integer in a string. Check `MinPriority` and `MaxPriority` in `listgroups` and `Priority` in `listfiles`. Pauses, deadlines and file order survive the edit. Active processing, backups, consumer exports and peer submissions are ineligible. The [native priority comparison](arr-rebuild/evidence/native-scheduling.md#group-priority) records differences from NZBGet.

#### NZBGet group moves

For an ordinary named `append`, the fifth argument `true` places the group first. It does not override the priority used for dispatch. Replaying the same upload keeps later edits. Peer, consumer and unnamed uploads cannot request top placement.

```json
{"id":11,"method":"editqueue","params":["GroupMoveOffset","-2",[42,45]]}
```

Use `GroupMoveTop` or `GroupMoveBottom` with an empty string, or `GroupMoveOffset` with a signed 32-bit integer string. Select 1–256 unique positive live IDs. Selection order in the request does not change their relative queue order. Offsets count eligible waiting groups in the caller’s categories and stop at the queue ends. Active, bound and otherwise protected jobs retain their slots. A single invalid selection rejects the whole move. Check `listgroups` and `listfiles` for the [saved order](arr-rebuild/evidence/native-scheduling.md#group-moves). For equal priorities, that order breaks ties.

#### NZBGet history actions

For ordinary uploads with duplicate metadata, use `history` with `[]` or `[false]` for visible history. Use `[true]` to include compact `Kind=DUP` records for hidden backups. They use opaque names and expose a duplicate status, size, key, score, mode, time and ID. The same category grants apply in both views.

With a writable queue key, send one positive group ID and an empty middle argument. For example, to retry local processing for group 42, send the following request.

```json
{"id":11,"method":"editqueue","params":["HistoryProcess","",[42]]}
```

| Action | Result |
| --- | --- |
| `HistoryMarkGood` | Keeps the choice over later scores and hides eligible sibling backups without deleting their files. |
| `HistoryMarkBad` | Allows a failed choice to give way to one eligible alternative. A manually paused backup stays paused. |
| `HistoryMarkSuccess` | Counts as a success for score comparisons. A mark alone can never authorize import. |
| `HistoryReturn` | Acknowledges the request when there are no parked data files. The current engine retains the NZB recipe and does not restore partially parked data. |
| `HistoryProcess` | Retries an eligible processing failure from retained, finalized inputs. The worker rechecks each saved digest. With no eligible input, an acknowledgment can leave history unchanged. |
| `HistoryRedownload` | Starts a new transfer under the same group ID, with fresh file IDs and a private directory. This can consume provider quota. The previous output and proof stay separate. |

After any action, read the queue and history again. A hidden duplicate accepts marks but cannot be downloaded or restored through these commands. Active work, recoverable holds, catalog bindings, peer submissions and consumer exports are outside this interface. A stale request already resolved to an older generation is refused. An ID alone cannot identify the original generation once a replacement has also finished. Check the latest state before sending another request after a lost response. See the [schema 48 checks and rollback limits](arr-rebuild/evidence/native-scheduling.md#history-controls-and-schema-48).

#### Listing individual inputs

The [NZBGet file view](https://nzbget.com/documentation/api/listfiles/) accepts these `listfiles` argument lists.

| Parameters | Returned files |
| --- | --- |
| `[]`, `[0,0]` or `[0,0,0]` | All visible active groups |
| `[0,0,N]` with positive N | Group N only |
| `[A,B]` or `[A,B,0]` with 0 < A ≤ B | File IDs A through B, inclusive, within the caller’s categories |

A range never expands the caller’s permissions. Monarr refuses negative or half-specified bounds, reversed ranges and ranges mixed with a group ID. Progress uses thousandths. `PostTime` is the NZB posting time in Unix seconds or zero if unavailable. `ActiveDownloads` counts admitted article tasks for that input, including retries and waits for a server connection. It returns to zero on cancellation and never survives a restart. Each live input reports its current native group priority. The active group reports the same value as `MinPriority` and `MaxPriority`. Offline snapshots omit these fields.

SABnzbd `get_files` reports finished files before active files. It returns age in whole days, hours or minutes. When a posting date is missing or invalid it uses the job’s submission time. The native scheduler requires all sources, including parity. SABnzbd file deletion and automatic skipping of redundant parity remain unsupported.

Both views list original NZB inputs, capped at 10,000 files per response. They use opaque names to avoid exposing subjects, article IDs and local paths. NZBGet marks them unconfirmed. Do not use those names for imports. SQLite migration 38 assigns each generation a permanent range of file IDs in manifest order. Reopening the queue preserves IDs. Removal and resubmission allocate a new range, including submissions made with the previous daemon during rollback. A checkpoint with no matching file list cannot supply a file view.

#### Pausing individual inputs

With a writable queue key, send [NZBGet queue edits](https://nzbget.com/documentation/api/editqueue/) to the JSON-RPC endpoint. For example, the following request pauses two files in one download.

```json
{"id":9,"method":"editqueue","params":["FilePause","",[42,43]]}
```

- Use `FileResume` to release file holds. Supply 1–256 distinct positive file IDs returned by `listfiles` for the same active group. Group commands `GroupPause` and `GroupResume` take one group ID from `listgroups`. The middle parameter must be empty.
- Invalid arguments return HTTP 400. A read-only key, an unknown or out-of-scope ID, an invalid job state or multiple groups return `result=false` without changing any file. A retry with the same requested state on unfinished files is safe.
- An article already admitted can finish. Other files keep downloading. Only an explicit group resume releases a group pause. Group resume preserves the individual holds. If the scheduler is waiting solely on individual holds, releasing a file wakes it. The group reports paused bytes in `PausedSizeHi`, `PausedSizeLo` and `PausedSizeMB`.
- Paused inputs block repair, extraction, recheck and import. A hold cannot be added during processing or after a file finishes. If an older daemon has already finished a held input, release its hold with `FileResume` after upgrading.
- [Migration 39](../crates/monarr-db/migrations/0039_usenet_file_holds.sql) stores holds on the queue generation alongside its ID range. A file edit commits the schedule and job checkpoint together. A Phase 8 reader sees a group pause. Leave the group paused during rollback. Phase 8 cannot enforce individual file holds if an operator manually resumes it.

Monarr keeps a whole-job pause separate from individual holds. In the [NZBGet 26.3 comparison](RUST_CONSOLIDATION.md#phase-9-verification-record), resuming one file on the reference server could restart part of a paused group. A caller switching to Monarr must explicitly resume the group as well.

#### Pausing repair files

The NZBGet actions `FilePauseAllPars` and `FilePauseExtraPars` take up to 256 distinct file IDs in one active download. `GroupPauseAllPars` and `GroupPauseExtraPars` take one group ID. Use an empty middle argument. The group actions apply to unfinished files. An unknown, finished or out-of-scope file in an explicit selection invalidates the whole request.

- The “all” actions pause the selected PAR2 inputs. The “extra” actions leave the index alone. If the selection has only recovery volumes, they leave the smallest one alone. Existing holds remain in force.
- Before download, a plain or unambiguously quoted filename in the NZB subject is a scheduling hint. A decoded filename takes precedence. Neither authorizes skipping bytes, extracting or importing a file.
- Use `listfiles` to read back the held IDs and `FileResume` to release them. The scheduler still requires all inputs before processing. The reference NZBGet 26.3 server returned `false` even after applying file-level PAR holds. Monarr acknowledges accepted edits with `true`. See the [Phase 10 comparison](RUST_CONSOLIDATION.md#phase-10-verification-record).

#### Moving files within a download

The writable key can change which unfinished input is fetched next. These commands use the IDs from the live file views. They reject repeated IDs, files from another job, revoked categories and finished inputs before any change. Already admitted articles can finish. Each edit takes 1–256 files and never releases a pause.

| Intended order | NZBGet `editqueue` command and middle argument | SABnzbd `move_nzf_bulk` form fields |
| --- | --- | --- |
| Move selection to the front or back in existing order | `FileMoveTop` or `FileMoveBottom` with an empty string | `name=top` or `name=bottom` |
| Move relative to other unfinished inputs | `FileMoveOffset` with a signed decimal string, negative moves earlier | `name=up` or `name=down` and a positive `size` |
| Put selected files first in the supplied order | `FileReorder` with an empty string | Unsupported |

For example, `{"id":10,"method":"editqueue","params":["FileReorder","",[43,42]]}` schedules 43, then 42, then the other files in their current order. A SABnzbd form uses `value=SABnzbd_nzo_7&nzf_ids=SABnzbd_nzf_43,SABnzbd_nzf_42` along with the mode, action and API key. Reconcile a lost response with the current order before retrying a relative move, which can shift the selection again.

[Migration 40](../crates/monarr-db/migrations/0040_usenet_file_order.sql) stores a permutation of manifest indices on the owning queue generation. File IDs, partial data, checksums and holds still refer to their original inputs. Older binaries use manifest order. A later upgrade restores the saved order if the generation still exists.

#### Shared upload and privacy limits

The endpoints share one native queue. They never forward jobs to a configured external default. Both multipart uploads and base64 appends accept a plain NZB or a single gzip member. The limit is 8 MiB both before and after decompression, with two concurrent requests and 30 seconds to read the body. Concatenated, nested and truncated gzip inputs are rejected. Job identity uses the uncompressed NZB bytes. Each visible queue or history view supports up to 10,000 jobs. The submitted opaque Monarr token is retained when present. SQLite migration 37 assigns durable IDs to live native jobs, including previously queued jobs. Removing and resubmitting a job gives it a new ID. Retry a lost response with the same content, category and opaque name, or reconcile the queue and history first.

Default queue and history responses omit subjects, provider errors and destination paths. A missing destination must keep a conventional importer on hold. Configuration writes, full configuration reads, scripts, remote URLs, deletion, global rate controls and other upload variants remain unsupported.

### Sonarr or Radarr as a downloader client

This optional inbound compatibility profile served by Monarr lets a trusted application submit a release to the native downloader and import a verified copy. Independent Sonarr and Radarr runtimes are removed from Monarr's active path and their comparisons are historical or optional, never a prerequisite for native acceptance. Use a dedicated key and export volume for one trusted group. While this profile is set, the key works only through the NZBGet interface. Monarr peer handoff and inbound SABnzbd commands are unavailable. The outbound adapters remain independent. Anyone who has the key can see the submitted display names and job IDs for every granted category. Anyone with read access to the mount may see every export and private work in progress.

1. Create a private directory on a filesystem that supports exclusive directory rename. Use a canonical path, mode 0700 and trusted parent directories. Keep it separate from the download tree, worker, library and watched folders. Budget room for an extra copy. The consumer needs read and traversal permissions for the Monarr service UID. The [tested applications](RUST_CONSOLIDATION.md#consumer-priority-and-export-diagnostics) used a writable alias and could move the detached copy. Verify the client's import mode before using a read-only mount.
2. Configure the native queue as above. Set these fields in the existing `[web.usenet_compat]` table, retain the dedicated vault key and restart.

   ```toml
   enabled = true
   writable = true
   verified_handoff = false
   categories = ["tv"]
   nzbget_export = { directory = "/srv/monarr/export", client_root = "/imports" }
   ```

3. In the application, select the NZBGet download client with URL base `/nzbget`, username `monarr`, the queue key, the exact granted category and an integer priority between −100 and 100. Start with 0 for normal priority. Use `movies` for Radarr if granted. Turn off removal of completed and failed downloads. Map the directory at the absolute client path shown above. Only the alias appears in the response. The consumer interface advertises Monarr's calendar version, such as `2026.12-Monarr-0.1.0`.
4. Submit a permitted test release. A paused job should retain its ID after restart. The consumer sends ten append arguments with one `drone` parameter containing 32 lowercase hexadecimal characters. Replay requires the same original bytes, title, caller ID, category, initial priority and export mapping. A retry preserves later operator changes to the schedule. Priority ranks waiting groups and cannot bypass a pause, quota, propagation delay or space limit. The eleven-argument peer request still requires priority 0. See the [tested priority settings](RUST_CONSOLIDATION.md#consumer-priority-and-export-diagnostics). A caller cannot claim an existing native or peer download.

Check `usenet.native.nzbget_export` in authenticated `GET /api/v1/status` after startup. It appears only when the native engine has an export configuration. The check performs no writes, provider calls or credential tests. Queue requests recheck access independently.

| Value | Operator check |
| --- | --- |
| `ready` | Local settings, persistence and directory checks passed. Verify the client mount and an actual import separately. |
| `disabled`, `queue_key_required`, `write_required`, `handoff_conflict` | Enable the queue, resolve its separate secret, allow writes and disable peer handoff. |
| `invalid_client_root`, `no_named_category` | Use an absolute alias such as `/imports` and grant at least one valid named category. |
| `storage_unavailable`, `directory_unavailable` | Check SQLite recovery, then directory ownership, mode 0700, canonical path and separation from other roots. |
| `check_pending` | A directory check is in progress or exceeded 250 ms. Check the mount if this persists. |

The [exporter](../crates/monarr-usenet/src/consumer_export.rs) checks the SHA-256 of each media file while making a separate copy. It publishes into a new random directory. History advertises `DestDir` only after the completion checkpoint. The [queue](../crates/monarr-usenet/src/consumer.rs) rechecks permissions, ownership and filesystem metadata before disclosing the path. Metadata checks depend on exclusive writer control. The consumer never receives an NNTP password, raw download directory or archive inputs through this profile.

Before rolling back to an older build, preserve a database snapshot and resolve outstanding consumer jobs. Older builds with strict ticket parsing cannot read the new nonzero initial priority. To disable, remove `nzbget_export` and restart. Revoking access does not erase previous copies. An interrupted publication may leave an unadvertised directory. Inspect these and completed exports during maintenance. Monarr does not delete them or adopt an existing directory on retry. See the [consumer comparison](arr-rebuild/evidence/usenet-contracts.md#writable-nzbget-consumer-profile) for scope and limits.

### Verified handoff between Monarr instances

**Historical importer contract.** Current [configuration validation](../crates/monarr-core/src/config.rs) rejects any enabled outgoing `[[usenet.queues]]` entry when the Usenet module is enabled. The incoming extension alone cannot connect a new importer. Preserve previous manifests for inspection and leave old jobs with their original owners. For new integrations, use the [incoming queue profile](#native-queue-http-endpoints).

The older paired deployment used these checks. They explain how to interpret an existing receipt.

1. The downloader enabled `verified_handoff` under `[web.usenet_compat]` before accepting a new, category-scoped upload. It owned retrieval and verification. The submitting instance needed a separate catalog binding for automatic import.
2. The importer used a dedicated outgoing route with the same extension enabled. It mapped the downloader's `usenet.download_dir` to the exact local mount and read the private job directories. Processing scratch remained separate.
3. The client saved the NZB digest and requested `X-Monarr-Verified-Handoff: 1` when submitting the job. The server rejected a requested handoff when disabled. Later settings changes could not upgrade ordinary uploads to verified handoffs.
4. After successful history, the adapter requested the manifest with SAB form `mode=monarr_output`, `nzo_id`, `marker`, `info_hash` or NZBGet method `monarr.output` with `[NZBID, marker, info_hash]`. The server verified the submission, generation, category, absence of a local binding and current SQLite file identities. Version 1 returned the generation, native digest and verified relative paths, sizes and SHA-256 hashes.
5. The importer verified the listed files under its configured mount and [requested the manifest again](../crates/monarr-clients/src/usenet_queue.rs) to confirm authority, generation and ordering. The limits were 1,024 files and 64 GiB per job. Unsafe paths, changed bytes, missing files or an inconsistent manifest prevented completion. It never switched to scanning the directory.

The sealed receipt recorded the match to the downloader's manifest. It depended on a trusted peer and shared mount. It established no independent proof of the source of the media. Reusing a sealed receipt did not request another peer manifest.

### Evidence and limits

The following build records preserve their original scope. For the latest client results and limitations, see [implementation and validation](#implementation-and-validation). The [native scheduler](arr-rebuild/evidence/native-scheduling.md#scheduling-and-capacity) supports optional article pacing and quota controls. The compatibility API still lacks global rate controls.

- The [migration 45 checks](RUST_CONSOLIDATION.md#nas-zip-and-mixed-queue-checks-with-migration-45) cover split ZIP, whole-volume PAR2 recovery, failure holds, FFmpeg playback and a two-episode upgrade with both real external queue servers.
- [Migration 41](RUST_CONSOLIDATION.md#nas-integration-with-migration-41) covers category discovery, status totals, split RAR, file swaps and two-episode external imports across upgrade. [Pausing during repair](RUST_CONSOLIDATION.md#interrupted-verification-and-concurrent-qbittorrent-polling) keeps the verification phase when the received ranges still validate and finalized parity remains available. Invalidated ranges return to the download path.
- [Phase 10](RUST_CONSOLIDATION.md#phase-10-verification-record) adds scheduling moves, PAR2 holds, bounded recovery of appended data and the XZ formats. In [separate outbound checks](RUST_CONSOLIDATION.md#external-downloader-checks), both real clients imported a generated movie through a binding created over HTTP.
- [Phase 9](RUST_CONSOLIDATION.md#phase-9-verification-record) adds scoped file controls, ID ranges, posting dates, upgrade recovery and strict Deflate stream checks for ZIP and 7z.
- [Phase 8](RUST_CONSOLIDATION.md#phase-8-verification-record) covers ZIP-LZMA repair and extraction on the NAS and authenticated polling of individual files before and after a daemon restart.
- SQLite stores a checkpoint per job, a generation, a verified file manifest and binding transitions. A failed migration rolls back and retains the old snapshot. Focused tests exercised interrupted two-episode imports in copy and hardlink modes, an existing conflicting destination, an unavailable mount, duplicate notifications and expired history.
- Local helper tests used real PAR2 and libarchive tools. They covered late parity, excessive damage, ZIP, split 7z, stored RAR4 and both multipart RAR4 naming conventions. The [Phase 4 macOS comparison](RUST_CONSOLIDATION.md#phase-4-verification-record) also covered compressed and solid RAR5. The [NAS qualification](RUST_CONSOLIDATION.md#phase-7-verification-record) covers a disposable Linux container. Sustained mixed load and production rollout remain open. Encrypted or ambiguous sets stay out of the library. The native queue serializes heavy work with a semaphore and a scratch lock. It uses its own durable checkpoints instead of the general post-processing lease table.
- Real FFmpeg tests on macOS exercised software encoding, a 66-second playlist spanning 33 segments, seek, hardlink-safe conversion and failed DVR remux recovery. The Linux AMD64 container used FFmpeg 5.1.9, libarchive 3.6.2 and par2cmdline 0.8.1. A restored test snapshot served five H.264/AAC segments with a 10.02-second decoded duration, range requests, seek and stop.
- The NAS image used the local working tree based on `4ef2e47ca4af`, a prebuilt static musl daemon and the Docker runtime stage. The final local image IDs began with `305d4e8cab54` for Monarr and `cf145e1ab337` for the worker. The previous test image `931f93a6d2a0` served the restored snapshot. The official release build, a downgrade to an older production schema and an ARM deployment were outside this rehearsal.
- The host blocked nested namespaces and its ZFS volume rejected exclusive rename flags. The networkless worker processed a copy of a ZIP with a missing 4 KiB article and late PAR2 files. On this filesystem Monarr publishes files via exclusive hardlinks and records the verified private directory directly in the manifest. The imported episode and its verified output shared an inode, both had size 111,408 bytes and SHA-256 `45ee64c6c19e35ccef0144764e7646462d280f13983e98c7ff227585994e534c`. An abrupt restart and repeat submission retained one job, one history record and one available episode. SQLite integrity and foreign keys passed. With the worker absent a separate job stayed in `pending_unpack` without a manifest. Reattaching it retried only the missing article and produced no unbound import.
- SABnzbd 5.1.3 and NZBGet 26.3 each accepted one paused submission, resumed, fetched one article, produced the same digest and imported one episode. Restart preserved both file IDs. The fixture used seeded SQLite catalog bindings, a local NNTP simulator and disabled BitTorrent. Production indexer-to-library acquisition remains unverified. The later [concurrent polling check](RUST_CONSOLIDATION.md#interrupted-verification-and-concurrent-qbittorrent-polling) used a stopped, trackerless torrent and real external downloaders.
- The daemon ran as UID/GID 1000 with mode 0600 for the configuration, bootstrap token and vault key. Liveness, readiness, health and UI assets returned 200. A separate container received 401 for anonymous transfer, media information and stream requests, then 200 with a token. The existing direct-loopback media exception remains in effect.
- [Migration 46](RUST_CONSOLIDATION.md#nas-downloader-tests-with-migration-46) covers automatic Sonarr and Radarr imports through Monarr's NZBGet profile and separate tests with real external downloaders. The [interruption and reservation tests](RUST_CONSOLIDATION.md#bound-grabs-and-interrupted-downloads) add mid-download recovery and catalog submission with an unavailable queue. The [integrated controls](RUST_CONSOLIDATION.md#integrated-queue-controls-on-the-nas) cover paused jobs and replacement of an external completion directory. Those workflows used generated files and isolated networks. A [live trial account](RUST_CONSOLIDATION.md#live-article-checks-on-the-nas) passed TLS login and article verification separately. Full-file acquisition from a production provider, other architectures, native browser HLS, hardware acceleration and production rollout remain unverified.

## Original acceptance plan

**Historical pre-replacement plan (pre-13 December).** Sections 1 through 6 below preserve the original design plan and regression criteria. Under the 13 December active replacement order, `P06` replaces external runtime adapters in section 3 with `P06-A` (reject legacy routes), `P06-B` (quarantine old jobs and preserve old DB rows), `P06-C` (offline native migration) and `P06-D` (prove protected native downloads), leaving legacy driver code test-only.

**Interrupted import regression.** Use a two-episode NZB with known file hashes. Put an unrelated playable file in the same download root, block the second destination, then restart Monarr after the first episode imports. Restoring the destination must produce exactly two correct library files, two correct episode mappings and zero repeat downloads. Preserve the passing plain-file case when adding repaired archives and interrupted processing for the native path.

## Delivery order

| Work | Dependency | Evidence needed to move on |
| --- | --- | --- |
| 1. Establish job identity and import recovery | Start here | The interrupted import passes, including a lost completion event and cold restart. |
| 2. Finish native retrieval, PAR2 and extraction | Use the contract from 1 | A missing article is reconstructed and the extracted media matches the original digest. Unrecoverable jobs stay out of the library. |
| 3. Add SABnzbd and NZBGet | Can proceed alongside 2 after 1 | Each adapter passes the same lifecycle tests and a real, isolated client run with BitTorrent disabled. |
| 4. Validate real FFmpeg | Can start immediately with generated media | Monarr converts a file to the requested codec, plays the HLS stream and preserves the capture on failed DVR remux. |
| 5. Rehearse the container | Start with the current image layout. Use the final candidate for sign-off. | A fresh install, upgrade, interrupted job, restart and restore work on the target filesystem and architecture. |
| 6. Validate each production route | Use the tested image and only the relevant passing paths above | A scoped account check and one authorized download reach the expected catalog entry and play on the target host. |

**Design choice.** Monarr owns native scheduling, recovery, verification and output selection. Use isolated local tools for archive and parity formats, avoiding a second downloader or a new Reed–Solomon implementation. Keep both external clients independent and optional. Each external client owns its own repair and unpacking. Keep all new processing opt-in. Native article pacing permits response bursts. Qualify sustained throughput separately. Automated source deletion and general-purpose archive management remain outside this check.

## 1. Make the handoff recoverable

A completed download proves that bytes arrived. Before marking an episode or edition available, Monarr also needs evidence that the job produced usable files and the library imported them for the requested catalog entries.

Today [the native engine](../crates/monarr-usenet/src/lib.rs) snapshots the whole queue under `usenet.jobs`, logs persistence failures and can publish `TransferCompleted` with the first raw path before saving completion. [The media importer](../crates/monarr-media/src/lib.rs) sets archive bindings to `pending_unpack`. Both its import filter and [the recovery query](../crates/monarr-db/src/transfers.rs) then omit them. Adding that state to the existing polling query alone would just revisit unprocessed archives.

### Persist the minimum facts needed to recover

1. Add a versioned, transactional [database migration](../crates/monarr-db/src/schema.rs) with one job record per local ID and child records for inputs, checkpoints and verified outputs. Record driver, stable instance, exact remote ID if applicable, NZB digest, category, generation, phase, attempt, next retry, last classified error and timestamps. Link selected catalog items and nodes through the existing bindings. Keep raw message IDs and credentials out of status, events and logs.
2. Preserve existing native IDs, the first 20 bytes of SHA-256 over the NZB in hex. For external jobs allocate a stable local key before submission, compatible with the lowercased `info_hash` field. Keep the remote ID opaque and scoped to its instance. Enforce one active submission per instance and NZB digest. Concurrent identical requests reuse the existing job or report conflicting intent. Check for ambiguous identities before acting.
3. In `grab_candidate_for_item`, persist the intended binding and dispatch state before sending the NZB. Today the remote add happens first. Finalize the binding, grab history and counters once on confirmed acceptance. A manual, unbound download may finish but cannot acquire an automatic catalog match from a name alone.
4. Migrate the legacy snapshot transactionally and retain a backup. Reconcile recorded ranges, sizes, names and disk files before resuming. Preserve paused jobs. For old `pending_unpack` rows, require a unique native job and verifiable input ownership before queuing work. Hold conflicting names, missing jobs and corrupt snapshots for inspection. Never replace unreadable state with an empty queue or reprocess completed imports on upgrade.

### Separate the job phase from the catalog binding

| Job evidence | Binding and action |
| --- | --- |
| Accepted or downloading | Keep `snatched` or `downloading`. Show byte progress separately from processing. |
| Raw inputs awaiting verification, repair or extraction | Use `pending_unpack` for bound jobs needing processing. A dedicated recovery pass resumes this work. A 100% byte count cannot authorize import. |
| All required payloads validated | Commit the output manifest, mark the transfer `Completed` and advance eligible bindings to `ready_to_import` in one transaction. Plain media may reach this step directly. |
| Some destinations blocked | Retain successful per-file mappings. Keep the binding `ready_to_import` and retry only missing targets. |
| All selected files and nodes accounted for | Set the Usenet binding to `imported`. Mark availability only for successfully imported media. Keep BitTorrent seeding behavior unchanged. |
| Cancelled, blocked or unresolved | Invalidate the old attempt, show the reason and next safe action, and prevent promotion. Respect blocklists and disabled modules on every retry. |

The **output manifest** is the durable list of relative paths, roles, lengths, file identities and integrity evidence under a job-specific root. Preserve a separate raw inventory for repair and cleanup. Use the manifest for `TransferInfo.files` at completion, file-slot matching and import. With no trustworthy manifest, return no candidates. Remove the Usenet fallback to scanning a shared directory, even if live inspection fails.

Publish one logical completion after the transaction. Treat delivery as repeatable. Route events and the existing startup and 30-second reconciliation through the same idempotent import function. Revalidate the manifest against disk even if client history has expired. Use conditional updates on generation and prior state, and check affected rows. Reconcile a destination created just before a crash by identity and provenance before adopting it. A conflicting file must survive untouched.

**First acceptance check.** Extend `deep_grab_provenance_auto_import_and_blocklist_work` and the existing native restart fixture. Inject a database write failure, duplicate notification, lost notification, missing mount, same-name sibling, concurrent blocklist and remove followed by re-add. Expect no early availability, no stale completion and one mapping per intended file. Repeat the migration twice against a copied legacy database.

## 2. Recover the native payload

### 2.1 Keep useful data when one article is missing

In [`execute_download_job` and `download_and_decode_segment`](../crates/monarr-usenet/src/lib.rs), an exhausted segment error currently exits the whole job. Parity files later in the NZB may never arrive. Also, only the partial filename is job-specific today. The final rename can target the same name as another release.

1. Place raw, working and output directories under a private job and generation root on the download filesystem. Move both partial and finalized names there. Reject duplicate normalized names within one release. Exclude scratch directories from media discovery. Keep the existing NZB size, numbering, [yEnc](../crates/monarr-usenet/src/yenc.rs) name, offset, range and CRC checks.
2. Try eligible fill servers within the connection budget. After a missing article or bad part checksum exhausts them, persist the gap and continue the remaining payload and parity articles. Never count a hole as verified. If an entire file is missing, require unambiguous recovery metadata for its identity. Do not guess offsets from encoded NZB byte counts.
3. Treat authentication, TLS and policy errors separately from missing content. Suspend the failing endpoint on credential rejection. Back off transient transport failures with a capped retry budget. Reject contradictory metadata and unsafe paths. Check any supplied full-file CRC after assembly. Revalidate checkpoints on restart and refetch only untrusted ranges.

### 2.2 Verify, repair if needed, then verify again

Use the [PAR2 recovery set and slice definitions](https://parchive.sourceforge.net/docs/specifications/parity-volume-spec/article-spec.html) with the [native verifier](../crates/monarr-archive/src/parity.rs). Group packets by recovery set ID. Validate declared paths, sizes and membership inside the job. Count missing data slices and independent recovery slices. An NNTP segment can span multiple slices, so a count of failed articles cannot predict repairability.

| Condition | Action |
| --- | --- |
| Complete payload without PAR2 | Require continuous validated ranges, correct sizes and a match for every supplied checksum. Continue to extraction or direct media validation. |
| PAR2 present and set verifies | Skip repair. A missing redundant volume alone need not invalidate proven data. |
| Damage with sufficient recovery data | Copy or reflink into private scratch, repair there, then run a fresh verification of every required set. Retain original evidence. |
| Damage without usable parity, conflicting sets, or failed verification | Stop before extraction. Report the affected set and deficit when known. Allow recheck after new evidence arrives. |
| Processing disabled or helper unavailable | Show the missing capability. Keep affected jobs pending. Never bypass a required integrity check to clear the queue. |

[`verify_par2`](../crates/monarr-core/src/config.rs) defaults to true. Enable processing and repair separately. Preserve the direct-file path for existing installations. With verification disabled, prohibit automatic repair and promotion of damaged data. Enable `Recheck` only for retained, supported inputs. It must never modify imported media or resubmit the NZB.

### 2.3 Extract once, inside a confined workspace

1. **Choose the decoder with fixtures.** Start with single and multipart RAR, including `.part01.rar` and `.rar` with `.r00`, then ZIP and split 7z. Identify sets by headers and volume metadata, require a complete ordered set after repair and open its first volume once. Evaluate a streaming [libarchive](https://github.com/libarchive/libarchive) worker against both RAR generations. Its documented RAR limitations make multipart fixtures decisive. If needed, qualify an isolated [7-Zip](https://www.7-zip.org/) helper for the failing cases. Advertise only proven combinations. Review packaging, licensing and [dependency exceptions](../deny.toml) before distribution. The current ZIP exceptions assume bounded in-memory subtitle reads.
2. **Use existing worker controls.** Register a dedicated Usenet handler with the [leased worker](../crates/monarr-postprocess/src/worker.rs). Enable the dependency and [runtime wiring](../bin/monarr/src/runtime/bootstrap.rs) for a Usenet-only build. Use one deterministic work ID per job, generation and stage. Renew leases, respect admission limits and start with one heavy helper. On pause, removal or shutdown cancel and reap the process tree before reclaiming its workspace. A stale lease cannot publish output.
3. **Constrain reads and writes.** Run both parsers without network, secrets, shell expansion or access to the library. Expose only per-job input and writable scratch. Require an enforceable sandbox or leave that capability disabled. Reject absolute, drive-prefixed and parent paths, links, devices, special files, normalized collisions and untrusted permissions. Use no-follow, exclusive creation under the root and recheck actual outputs. Hold encrypted, nested, unsupported or ambiguous sets with a specific reason. Never prompt for passwords in a worker.
4. **Bound resource use.** Reserve space for remaining downloads, repair copies, expanded bytes and a possible cross-device import copy, plus a free-space floor on each affected device. Limit file count, path depth, expansion ratio, actual bytes written, CPU, memory and wall time. Enforce limits while writing even when archive metadata lies. Stop on exhaustion and retain recoverable inputs. Surface the limiting resource and required space.
5. **Publish safely.** Check archive integrity, reject empty or partial output, and select eligible media and allowed sidecars using the existing sample and node rules. Record validated staging intent, flush files and atomically promote the directory without replacement on the same filesystem. Commit the manifest from step 1. On restart between rename and commit, verify the recorded generation and digests before finishing. Use [root-confined storage](../crates/monarr-storage/src/lib.rs) for library imports. Reclaim only owned scratch after success or explicit cancellation.

**Acceptance.** Generate known-hash fixtures and use the existing mock NNTP server. Put parity last. Exercise a fill-server rescue, a repairable hole, a missing whole volume, damage exactly at and beyond the recovery budget, bad parity, no parity, encrypted files, traversal, symlinks, oversized output, disk exhaustion and cancellation. Crash once during repair, during extraction and after promotion. Success must reproduce the original media hashes. Failures must leave zero new library rows and unchanged originals, including a hardlinked sibling. Re-run representative positive and negative cases with real helper binaries.

## 3. Add two external queue adapters

> **Superseded design.** This section preserves the former outbound adapter tests. Use the [native route](#configure-a-route) and [incoming queue API](#native-queue-http-endpoints) for new configurations.

**Historical plan note.** Superseded on 13 December 2026 by the active replacement order (`P06-A` reject legacy routes, `P06-B` quarantine old jobs, `P06-C` offline native migration, `P06-D` prove protected native downloads). Legacy driver code is test-only.

### 3.1 Route by instance

Keep [`TransferBackendKind::Usenet`](../crates/monarr-core/src/types.rs) as the protocol family. Existing `sabnzbd` and `nzbget` aliases deserialize to that same value. Add a typed driver to each named Usenet instance, reserve `usenet` for native and retain the legacy native-only configuration. Add an explicit NZB default when several instances are enabled. Configure endpoint and URL base, vault reference, allowed categories, remote-to-local roots, read-only mode, timeouts and polling limits.

Resolve an explicit instance first, then the NZB default, then a sole eligible instance. Reject ambiguous, disabled or protocol-incompatible choices before network I/O. Reject BitTorrent-only options in [runtime controls](../bin/monarr/src/runtime/control_transfers.rs) before the qBittorrent fast path. Preserve native, torrent and magnet routing. Convert [harvested settings](../crates/monarr-transition/src/harvesters.rs) to disabled proposals with vault references. Never assume that discovering a client authorizes job submission.

Implement [`TransferBackend`](../crates/monarr-core/src/traits.rs) per driver. Register, refresh and unregister instances with the Usenet module. Give it one queue/history poller per instance. The current generic [polling loop](../crates/monarr-clients/src/lib.rs) depends on BitTorrent delta sync. Exclude Usenet there to avoid duplicated work. Report version, authentication, read/write scope, stale observations and actual processing capabilities through the existing transfer and status interfaces.

Carry the selected instance through automatic grabs and [manual NZB uploads](../crates/monarr-web/src/handlers_transfers.rs). Show the driver, instance, processing stage and last actionable error in the queue. Expose the same identifiers in API, CLI and MCP listings. Disable unsupported actions in the UI and enforce the same restrictions server-side. Keep existing client responses backward compatible.

### 3.2 Implement the smallest complete client contract

| Operation | SABnzbd | NZBGet |
| --- | --- | --- |
| Probe and submit | Use the [SABnzbd API](https://sabnzbd.org/wiki/configuration/5.1/api) with queue and history permissions. POST validated NZB bytes via multipart `addfile`, category and paused state. Require success and one unambiguous ID in `nzo_ids`. | Use authenticated [JSON-RPC](https://nzbget.com/documentation/api/) and [`append`](https://nzbget.com/documentation/api/append/) with base64 NZB content, category and paused state. Require a positive `NZBID`. |
| Observe | Read `queue` and paginated `history`. Verification, repair, unpack, moves and scripts are active work. Require terminal `Completed` and final `storage`. | Join [`listgroups`](https://nzbget.com/documentation/api/listgroups/) with [`history`](https://nzbget.com/documentation/api/history/). Check status and applicable parity, unpack and script results. Prefer `FinalDir` when set, else `DestDir`. A manual success mark alone is insufficient. |
| Control | Use single-job pause and resume by exact ID. Verify the affected ID. | Use [`editqueue`](https://nzbget.com/documentation/api/editqueue/) with `GroupPause` or `GroupResume` for that group. |

Use the existing guarded NZB fetcher and protocol validation. Avoid forwarding indexer URLs or credentials. Observe configured endpoint policies, bound replies and pagination, redact auth and query fields and reject credential-bearing redirects. Maintain an explicit capability matrix per tested client version. Allow removal only when the exact client action preserves files and passes the [shared removal preflight](../crates/monarr-clients/src/safe_remove.rs). Otherwise reject it, including during preview. No global pause, purge, forced delete or unsupported recheck.

### 3.3 Reconcile uncertainty

- On timeout after submission, persist `submission_unknown`. Search both queue and history using a unique, round-tripped submission marker where supported. Require one positive correlation to the instance, intent and category. If the client cannot prove it, hold for review. Never retry a POST based on an empty page or match by title alone.
- Map waiting, active and paused jobs to `Queued`, `Downloading` and `Paused`. Map verification, repair and unpack to `Checking` with the reported detail in `client_state`. Require the manifest transaction for `Completed`. Map confirmed failure to `Error` and mark the associated binding failed unless it was cancelled or blocklisted.
- Treat disappearance, partial pages, stale cache, warnings and unknown status as unresolved. Back off on throttling or transient outage. Suspend credential failures. Keep foreign jobs observational. Reconcile confirmed terminal failures without making their media available.
- Translate paths through the owning instance. The router currently delegates translation to qBittorrent. Require a mapped, job-exclusive directory or exact files under a configured root. Reject a shared category root, missing mount, path escape or changing file. Validate local output and persist the same manifest as native jobs. Hold archive-only results for the external client. Never run the native helper on that client's files.

**Acceptance per adapter.** Replay sanitized loopback responses for lost replies, ID reuse across two instances, duplicate polls, out-of-order history, page truncation, malformed JSON, auth refusal, rate limits, post-processing failure, stale mounts and history expiry. Then use the actual pinned client with a local NNTP fixture. Submit paused, inspect, resume, restart Monarr during processing and verify one remote job and one import per file. Repeat with BitTorrent delta sync enabled to detect double polling. Block unsupported controls before any batch mutation.

## 4. Prove real FFmpeg behavior

Use the [native media coverage](NATIVE_MEDIA.md), [two-hour playback checks](NATIVE_PLAYBACK.md) and [measured comparison](MEDIA_BENCHMARK.md) for the current engine. The compatibility tests in this section still apply to images built with FFmpeg.

The existing [library tests](../crates/monarr-arr/tests/ecosystem_tests.rs), [media server tests](../crates/monarr-mediaserver/src/lib.rs) and [DVR tests](../crates/monarr-livetv/tests/livetv_integration.rs) exercise lifecycle paths with stand-ins. Keep them for fault injection. Add an opt-in local check with actual binaries, then run it inside the candidate image on the target host. A missing binary means unverified.

Generate a short, fixed-duration test pattern with audible tone and a long variant exceeding 30 HLS segments. Use a source codec different from the target, for example MPEG-4 Part 2 video and PCM audio in MKV for HLS. Generate a separate H.264/AAC MPEG-TS stream for DVR. Record input hashes, encoder availability and versions. Capture streams, dimensions, duration and timestamps with [ffprobe](https://ffmpeg.org/ffprobe.html). Fully decode the outputs with FFmpeg in error-failing mode. For a fixed 30-second file, propose a duration tolerance of 0.5 seconds and require both expected streams with advancing timestamps.

### Playback and HLS

1. Import the fixture, request authenticated media information and POST to `/media/Videos/{id}/hls/start`. Follow the returned playlist URL and fetch its segment URLs through Monarr with the intended user credentials. Require playable H.264/AAC output, an advancing playhead, working seek and resume, correct range responses and rejection for a second user. Verify the [browser player](../crates/monarr-web/src/ui/player.js) in a browser that reports native HLS support. Record direct play separately.
2. Test slow and faster-than-playback encodes. The [HLS command](../crates/monarr-mediaserver/src/lib.rs) requests keyframes and segments every two seconds. [FFmpeg cuts at keyframes](https://ffmpeg.org/ffmpeg-formats.html#hls-2). Measure first-playlist delay and first decoded frame. Keep startup bounded and retryable. Surface encoder errors separately from a healthy encoder still starting.
3. The [session manager](../crates/monarr-mediaserver/src/hls.rs) protects advertised segments while reclaiming space. A 30-segment window spans about 60 seconds. Exercise the quota with a high-bitrate input and a slow reader. Verify the playlist starts at the requested timestamp and each advertised segment remains readable while the encoder advances.
4. Exercise two concurrent sessions, capacity refusal for a third, seek, stop, idle expiry, invalid input, child crash and daemon restart. Confirm no leaked process, session directory or stale authorization. Validate software encoding first. Record hardware results separately per device, driver, permissions and encoder. A CPU fallback proves only the CPU path.

### Library conversion and DVR

- For library conversion, exercise `/api/v1/transcode/plan` and `/api/v1/transcode/execute` on disposable files. Resolve dry-run mode once in the [control plane](../bin/monarr/src/runtime/control_ecosystem.rs) and enforce the mutation lock for every real execution, including omitted overrides. Confirm the stored file ID and allowed path. The [executor](../crates/monarr-arr/src/postops/tdarr.rs) currently accepts successful exit and nonzero size before rename. Require a unique staged file, probe the requested codec and expected streams, recheck source identity, link count and hit-and-run protection, then promote safely. Verify the catalog matches the resulting inode and size. A protected source must remain byte-for-byte intact with a separate output inode or a refusal. Test truncated output, disk full, cancellation and an existing destination.
- For [DVR](../crates/monarr-livetv/src/dvr.rs), capture the local stream through the scheduler, stop early and remux to the configured container. Verify unchanged codecs, a playable recording and one catalog entry. Interrupt remux and restart. Require the original transport stream and a working recovery path with no false completion. Exercise the separate Live TV encoder if enabled. Remux preserves codecs, so only an observed codec change counts as transcoding evidence.

## 5. Rehearse the container and recovery

1. **Build the right candidate.** Inspect the [feature profile](../bin/monarr/Cargo.toml) and effective modules. `full` includes Usenet, media server and transcode. `nas-mediacenter` omits all three. The [example](../monarr.example.toml) disables Usenet, transcode and Live TV. Enable only intended routes in a disposable config. Align bootstrap and example settings, replacing the obsolete `[unpack]` stanza. The [Dockerfile](../Dockerfile) installs FFmpeg but lacks dedicated PAR2 and unpack tools. Provide a versioned, optional confined worker and probe its actual format support.
2. **Isolate the rehearsal.** Use a clean build context excluding operator state, credentials, `.env`, `config/` and `data/`. Use the existing BuildKit caches and a local image tag. Record image digest or local image ID, source revision plus any working-tree changes, architecture and tool versions. Override the fixed [Compose](../docker-compose.yml) container name, host port and both mounts. Keep loopback binding, omit the Docker socket and use disposable credentials. Test each architecture claimed for release.
3. **Verify first boot.** Confirm the running daemon uses the intended non-root UID/GID, private key and token permissions, persistent `/config` and a unified `/data` for downloads and library. Test permissions as the daemon user. Check `/livez`, database-backed `/readyz` and the Compose probe `/api/v1/health`. Verify anonymous denial on protected routes, authenticated UI assets and media playback. Test missing or unwritable mounts and helper absence without ever falling back to a shared directory.
4. **Exercise filesystem boundaries.** Compare device, inode and link count after a same-device import. Exercise a cross-device staged copy and insufficient space. Confirm atomic final placement, no partial library entry and no unintended source change. Run the interrupted import and FFmpeg scenarios under the target CPU, RAM and storage limits. Measure peak disk, memory and playback startup while processing a job.
5. **Prove restart and downgrade recovery.** Upgrade a copy of an older installation containing paused, partially downloaded and pending archive jobs. Send SIGTERM during processing and verify shutdown within Compose's 25-second grace period. Separately simulate abrupt termination in the disposable installation. Restart with the same mounts and confirm database integrity, credential readability, reclaimed leases and no duplicate submissions or imports. Restore the previous image with its matching stopped database backup, config, vault key and filesystem snapshot into isolated paths. Verify a known file plays and reconcile outstanding remote jobs before resuming dispatch.

## 6. Validate production accounts one route at a time

**Active scope note.** Production remains untouched with no live removal, release, activation, writer or schedule changes. Isolated qualification uses direct provider and qBittorrent access, native Usenet and optional torrent clients where selected. External SABnzbd and NZBGet rows below apply to historical 12 December checks only.

Keep this stage separate from automated tests. Use only authorized accounts, permitted test content and a dedicated download category and library. Establish connection, request, byte, time and cost limits for each run with the operator. Disable automatic searches, cleanup, notifications and unrelated integrations in the test instance. Simulate rejected credentials, throttling and outages locally before using a real account.

**Separate active checks from observations.** [Bootstrap](../bin/monarr/src/runtime/bootstrap.rs) resolves NNTP passwords and queue secrets. The [native health check](../crates/monarr-usenet/src/lib.rs) opens an NNTP connection under a provider permit, checks the greeting and configured authentication, then disconnects. It stops on the first failed server and allows 15 seconds per probe. Authentication rejection blocks further attempts until configuration reload. Use passive observations for routine status. Before a live run, verify vault resolution and redaction on the target and agree on the allowed providers and usage limits.

| Scope | Bounded read-only evidence | Authorized end-to-end evidence |
| --- | --- | --- |
| Newznab or other configured indexer | Verify TLS, account access, capabilities, category and one constrained search. Check quota reporting when offered. | Fetch one approved NZB through the [guarded downloader](../crates/monarr-indexers/src/download.rs). Check format, size and identity before dispatch. |
| Native NNTP primary and any fill provider | Use [the actual NNTP client](../crates/monarr-usenet/src/nntp.rs) for TLS, server greeting, authentication and clean disconnect. | Retrieve an approved known article, verify decoded bytes and run one small bound download. Prove fill behavior with a controlled missing article locally if live availability cannot reproduce it. |
| Each configured SABnzbd or NZBGet instance | Verify version, queue, history and category permissions and local visibility of its mapped root. | Submit one scoped job through Monarr, observe final history, verify local files and import. Confirm no unrelated queue entry changed. |
| Other enabled providers in the tested workflow | Check a known metadata ID, a subtitle lookup or a permitted Live TV listing as applicable. | Verify the matching metadata, subtitle or short permitted recording. For a private tracker route separately preserve seeding, tracker rules and Guardian protections. |

For every claimed acquisition route, confirm the imported content against the expected hash or an independently established reference, its catalog and episode or edition links, and actual playback and seek after restart. Record an unavailable account or untestable operation as **unverified**. A successful login only establishes account access.

## Release decision and rollback

Run focused locked Cargo checks against the shared target cache as each change lands. Extend existing fixtures for the behaviors above. Check a Usenet-only daemon build and the intended integrated profile, including startup with BitTorrent disabled at runtime. Keep real-helper, image and provider checks separate from default unit tests. Run locally without adding hosted workflows. Coordinator owns acceptance across parallel Neon Medium CLI workers.

Keep one redacted record per route and environment. Include build identity, enabled modules, client and tool versions, fixture digest, phase transitions, retry counts, observed import count, output hashes or probe summaries, resource peaks, restart and rollback outcome, and any unsupported cases. Record local fixtures, target container and live account results separately. Update the README capability table and runtime diagnostics only for passing combinations.

**Roll out in order.** Start with isolated data and predecessor absent, proving resolver, active search, scoring, download, verified import, progress, requests, replay, denial, restart and zero duplicate effects. Stop immediately on credential exposure, an ambiguous second submission, a path outside the job, mutation of a protected file, corruption, duplicate imports or a resource limit that cannot be enforced.

**Recover without losing evidence.** Disable new work for the affected instance, cancel and reap local helpers, retain inputs, manifests and old database rows, and quarantine unresolved remote work before retrying. Leave other clients and their files untouched. If the image or migration is at fault, restore the tested image and matching snapshot together with dispatch paused. Production remains untouched until separate release approval.
