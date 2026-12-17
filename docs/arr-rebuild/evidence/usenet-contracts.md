# Usenet replacement and interoperability checks

[Program](../README.md) · [Native engine](../05-native-usenet.md) · [External queues](../06-remote-usenet.md) · [Consumer compatibility](../08-requests-and-compatibility.md)

The [HTTP path baseline](API-matrix.csv) cannot measure the action selectors and RPC methods of these clients. Treat each row here as a family of cases. Expand the installed versions' selectors, parameters, return types, error envelopes and permission levels into individual P00 records. This is a proposed test inventory. No row confers compatibility.

## Three independent runs

1. **Native replacement.** Disable both external downloaders. Drive Monarr through its own controls. Require equivalent results against generated NZBs, controlled NNTP, virtual time and fault injection. A reference server may run separately for comparison.
2. **Outbound control.** Run one disposable SABnzbd or NZBGet instance per fixture and observe it independently. Monarr's [existing protocol client](../../../crates/monarr-clients/src/usenet_queue/protocol.rs) handles version, submission, observations and pause or resume. Read back remote actions and verify exact ownership. Keep both clients' results separate.
3. **Inbound compatibility.** Point a pinned upstream manager at an [opt-in Monarr endpoint](../../USENET_AND_RUNTIME_PLAN.md#native-queue-http-endpoints) with the peer extension disabled. Test connection, category setup, add, poll, completion, path translation, retry and cleanup. Compare sanitized protocol exchanges against the actual downloader. Bind downstream IDs to P02 attempts and apply the caller's permission scope. A pass against the native REST interface gives no inbound API credit.

Start with the [SABnzbd 5.1 API](https://sabnzbd.org/wiki/configuration/5.1/api), [NZBGet API](https://nzbget.com/documentation/api/), [append semantics](https://nzbget.com/documentation/api/append/) and [queue edits](https://nzbget.com/documentation/api/editqueue/). Reconcile documented behavior against each tested version. Expand configuration behavior through the [SABnzbd category](https://sabnzbd.org/wiki/configuration/5.1/categories), [sorting](https://sabnzbd.org/wiki/configuration/5.1/sorting) and [scheduler](https://sabnzbd.org/wiki/configuration/5.1/scheduling) references.

| Case | SABnzbd examples | NZBGet examples | Required observation |
|---|---|---|---|
| U01 Access | `version`, `auth`, API key, NZB key | `version`, restricted and full accounts | Public version probes grant no write authority. Add-only scope cannot read the queue. Protected options remain redacted. |
| U02 Intake | `addfile`, `addurl`, `addlocalfile` | `append`, `scan` | Validate source permissions, byte limits, declared name, category, selected processing, pause and returned IDs. Lost reply produces one reconciled job or an explicit hold. |
| U03 Queue | `queue`, filters, `nzo_ids` | `listgroups`, `listfiles` | Stable pagination and truthful units, concurrent updates, duplicate names, propagation wait, unknown states and large byte counters. |
| U04 Scheduling | Pause, resume, speed, queue sort and switch | `rate`, `pausedownload`, `scheduleresume`, group moves | Order, throttling and independent pause reasons survive restart and quota rollover. |
| U05 Job edits | Priority, `change_cat`, `change_opts`, `change_script`, rename | `GroupSetPriority`, `GroupSetCategory`, `GroupApplyCategory`, `GroupSetParameter` | Fetch effective values again. Preserve ownership and reject unsafe changes. Distinguish setting a category from applying its defaults. |
| U06 Files | `get_files`, `move_nzf_bulk`, `delete_nzf` | `listfiles`, file moves, pauses, resumes and parity selection | Selected payload, skipped samples and optional parity are distinguishable. Missing required material prevents publication. |
| U07 Processing | `pause_pp`, `resume_pp`, `cancel_pp`, queue-complete action | `pausepost`, `resumepost`, processing and script results | No early import. A cancelled attempt cannot publish after a new generation starts. Revalidate script output. |
| U08 History | `history`, filters, retry, retry all, archive, mark completed | `history`, `HistoryMarkGood`, `HistoryMarkBad`, `HistoryMarkSuccess`, `HistoryReturn`, `HistoryProcess`, `HistoryRedownload` | Processing retry, reacquisition and manual status override remain distinct. No status override can fabricate a verified file. |
| U09 Removal | Queue delete, purge, history delete, payload flag | Group delete, duplicate delete and final delete | Keep unrelated jobs and every unowned byte. Verify each destructive variant on disposable files. Refuse uncertain or unsupported actions explicitly. |
| U10 Operational health | `status`, orphan recovery, warnings, server statistics, logs | `status`, `systemhealth`, `servervolumes`, `log` | Report degraded provider, exhausted space, stale mount, orphan and backlog. Credentials and private paths stay out of shared diagnostics. |
| U11 Automation | `rss_now`, `watched_now`, categories, scripts | Feed preview and fetch, scan control, extension inventory | A duplicated feed item and watched file resolve to one intended job. Compare filters, priorities, script failure and skipped items. |
| U12 Administration | Config read, change, defaults, backup, restart and key rotation | Config templates, load, save, server test, reload and shutdown | Separate administrative permission. Verify backup by restoration. Never translate downloader shutdown into stopping the whole Monarr daemon. Log unsupported behavior as a parity gap. |

For U04 and U05, [group moves](native-scheduling.md#group-moves) cover NZBGet selection, offsets, top placement and SAB switch, priority and [bulk sort](native-scheduling.md#sabnzbd-bulk-sorting) requests. Check group and member identity, visibility, holds and dispatch order across reopen.

For U04 and U05, [group priority](native-scheduling.md#group-priority) covers ordinary named appends, one waiting group per edit, replay, scope, pause preservation and dispatch after reopen. Category and script changes require separate qualification.

For U06 and U07, the [native name recovery cases](../../RUST_CONSOLIDATION.md#par2-name-recovery-and-resource-limits) pause inputs, capture the raw identities and then release the remaining articles. Check every output against the original bytes, manifest and file identity after restart. Require no publication for ambiguous content or colliding archive paths. The [ordinary tests](../../../crates/monarr-usenet/src/processing/aliases/tests.rs) exercise the staging decisions without any external helper.

For U07, repeat the [BZip2 queue comparison](../../RUST_CONSOLIDATION.md#bzip2-on-the-nas) with a valid outer yEnc checksum and a damaged inner trailer. Require no manifest for the held job, identical verified files for the four controls and no second article request across restart.

For U08, [native history on schema 48](native-scheduling.md#history-controls-and-schema-48) covers scoped single-ID marks, duplicate stubs, retrying retained inputs, and redownload with separate verification records. Parked data restoration, bulk actions and SABnzbd history writes remain open.

For U06, [Phase 8](../../RUST_CONSOLIDATION.md#phase-8-verification-record) exercises scoped read-only file views over one native queue. File IDs survive restart. The views omit private names. [Phase 9](../../RUST_CONSOLIDATION.md#phase-9-verification-record) adds NZBGet ID ranges, `FilePause` and `FileResume` for one generation per edit. The [reference comparison](../../RUST_CONSOLIDATION.md#reference-comparisons-on-the-final-build) covers NZBGet 26.3 on loopback and the SABnzbd 5.1.3 file response code with a simulated queue. Monarr preserves an explicit group pause even when a file is resumed.

For U03 and U06, [Phase 10](../../RUST_CONSOLIDATION.md#nas-integration-with-migration-40) compares nine file moves with a running SABnzbd 5.1.3 server and 45 with NZBGet 26.3. Monarr preserved the IDs, order, sizes and holds of 10,000 files across restart. All 36 PAR2 selection readbacks agreed with NZBGet, including cases without an index. The file-level acknowledgement differs. NZBGet returned false even when holds changed, while Monarr returns true for an accepted batch. File deletion and automatic omission of redundant parity remain open.

For U02–04 and U08, the [outbound comparison](../../RUST_CONSOLIDATION.md#external-downloader-checks) used a real server for each protocol, one generated movie, a loopback provider and a binding created through the Monarr API. Queue state was read directly from each server before and after a Monarr restart. These runs did not enable the peer extension. A second run per protocol retried the same API request with an unrelated same-name job paused. Only the owned transfer ran. Both adapters also recovered after the fixture dropped the successful submission reply and restarted Monarr. The [migration 41 TV case](../../RUST_CONSOLIDATION.md#nas-integration-with-migration-41) adds one two-file history entry per server. Episode mappings, bytes, range reads and file identity survived upgrade and replay. The [concurrent polling run](../../RUST_CONSOLIDATION.md#interrupted-verification-and-concurrent-qbittorrent-polling) repeated both upgrades with a stopped torrent in qBittorrent 5.2.3. Active torrent traffic and expired history remain open. See the [later consumer runs](#writable-nzbget-consumer-profile) for the opposite direction.

For U02 and U08, the [bound grab run](../../RUST_CONSOLIDATION.md#bound-grabs-and-interrupted-downloads) begins with a loopback Newznab result and a failed preflight, then restores each real download client. The pending reservation survived restart and refused a competing manual submission. The catalog retry imported two episodes per client.

For U03–06, the [integrated queue controls](../../RUST_CONSOLIDATION.md#integrated-queue-controls-on-the-nas) compare priority changes with both real servers and verify that replacing the completion root blocks publication. SABnzbd 5.1.3 can resume a paused job during a priority change. Monarr refuses that change and category changes while the job is paused. A separate native test revoked consumer access after a local binding and preserved both file order and pause state.

For U03 and U08, the [local checks](../../RUST_CONSOLIDATION.md#phase-7-verification-record) cover scoped SABnzbd category, ID and status filters before pagination and NZBGet size, article and file projections. Compare the same requests with the installed clients before claiming upstream compatibility. Include a revoked category, an unknown ID, a job larger than 4 GiB and a history record without a known completion time.

For U02, U03 and U07, the [migration 45 checks](../../RUST_CONSOLIDATION.md#nas-zip-and-mixed-queue-checks-with-migration-45) cover two independent external queue upgrades during read-only qBittorrent polling. Separate native jobs recovered missing ZIP volumes in scratch or held for review across restart without publishing incomplete content. History expiration and cancellation during repair remain open.

## Incoming NZBGet client requests

For U01, U03, U10 and U12 the pinned Sonarr [request builder](https://github.com/Sonarr/Sonarr/blob/5c6c271fdabaf3f6dda17511672f1f2ad7596ec5/src/NzbDrone.Common/Http/JsonRpcRequestBuilder.cs#L44-L63) sends an explicit JSON-RPC version and a short string ID. Monarr accepts that envelope and allows [category names and scoped queue totals](../../USENET_AND_RUNTIME_PLAN.md#nzbget-discovery) with a read-only key. A revoked job must immediately disappear from subsequent summaries. Neither method grants permission to read server settings or perform edits.

The [Sonarr queue reader and connection check](https://github.com/Sonarr/Sonarr/blob/5c6c271fdabaf3f6dda17511672f1f2ad7596ec5/src/NzbDrone.Core/Download/Clients/Nzbget/Nzbget.cs) require separate checks for connection and import. The reader enumerates job parameters and checks active download counts. The connection check expects a numeric product version. Monarr reports its own version string. The [submission path](https://github.com/Sonarr/Sonarr/blob/5c6c271fdabaf3f6dda17511672f1f2ad7596ec5/src/NzbDrone.Core/Download/Clients/Nzbget/NzbgetProxy.cs#L53-L62) also expects a persistent caller parameter. The [opt-in profile](../../USENET_AND_RUNTIME_PLAN.md#sonarr-or-radarr-as-a-downloader-client) uses a dated Monarr version and an isolated client mount. It preserves the upstream ID without exposing the download root.

## Independent consumer checks

**Baseline on migration 45.** The [migration 45 executable](../../RUST_CONSOLIDATION.md#nas-zip-and-mixed-queue-checks-with-migration-45) ran with the native queue enabled, a temporary read-only key and one granted category. Test Sonarr 4.0.20.3014 with `tv` and Radarr 6.4.4.10685 with `movies` on fresh profiles in separate containers without external networking. Use the applications' own download client schemas and `POST /api/v3/downloadclient/test` through a loopback recorder. Record request methods, field names and response status only. Neither test submitted a transfer or requested an article.

| Client route | Observed result | Outstanding requirement |
| --- | --- | --- |
| NZBGet | Each application issued one authenticated `version` and two `config` calls. All three returned HTTP 200. Each application returned HTTP 400 for the connection check against Monarr and 200 against NZBGet 26.3. In a diagnostic run, routing only the version call to the real NZBGet server and both configuration calls to Monarr yielded HTTP 200. | Both clients require a numeric product version. The diagnostic split confirms the cause of the failed check. It does not qualify Monarr. Keep the default read-only profile opaque. Test a writable consumer profile separately. |
| SABnzbd | Both clients issued GET requests for `version` and `get_config`, placing the key in the query. Both requests returned 405 and the applications reported 400. | Monarr accepts credentials in the POST body. A compatible transport must protect credentials from URL logs and disclose only authorized settings. |

In a separate readback on SABnzbd 5.1.3, create four paused jobs and query the queue. No limit and a zero limit both returned all four even with `start=2`. A limit of one with the same offset returned only the third job. Filtering by a single ID with a zero limit returned only that job. The local Monarr parser now follows those [queue offset semantics](https://github.com/sabnzbd/sabnzbd/blob/a647f73426cb70ad60ae7964b96c2d5e939b4727/sabnzbd/nzbqueue.py#L861) within its visibility and 10,000-job bounds. The change does not enable query credentials.

### Writable NZBGet consumer profile

The [consumer tests](../../../crates/monarr-usenet/src/consumer/tests.rs) exercise an authorized TV job, replay after reopening SQLite, conflicting owners, revocation, one loopback article, restart after completion and replacement of the exported file with equally long content. The [filesystem checks](../../../crates/monarr-usenet/src/consumer_export.rs) cover cancellation, collisions, unexpected directory entries and symlinks. A separate peer cannot acquire the same job by replaying the visible marker. Once a local catalog binding exists, a consumer cannot list its inputs, change an existing hold, pause parity or reorder the files.

For the upstream controls, use Sonarr 4.0.20.3014 and Radarr 6.4.4.10685 with NZBGet 26.3. Seed one fictional monitored title per disposable database with the application stopped, then use the running application's v3 API for client configuration, release submission, polling and import. Select a normal priority, add paused, disable deletion and use one category per run. The loopback fixture supplies a generated 180-second MKV in 45 articles. Each reference run retained the application's own `drone` parameter, reported a paused job, then imported exactly 11,582,254 bytes after resume. The SHA-256 was `a9fd3da8db9f7cd0d7d4935516075842b81c7fe1f42ae205486992a96425a2d6`.

The [migration 46 build](../../RUST_CONSOLIDATION.md#nas-downloader-tests-with-migration-46) passed the same flow with both applications. Repeat each test with a ZIP containing the media and a text file. Check the copy before allowing the application to import. All four runs restored the paused job, retained the ID through completion and another restart, delivered each article once and imported the expected media bytes. An identical append returned the existing ID. Replays with a different title, caller ID or ungranted category were refused. These results cover the selected priority, disabled removal, one trust group and a local mount alias. Cross-host mounts, concurrent users and other administrative operations remain open.

For U04, U05 and U10 the [priority and diagnostics comparison](../../RUST_CONSOLIDATION.md#consumer-priority-and-export-diagnostics) adds Sonarr at 50 and Radarr at −50. The three numeric readbacks matched NZBGet 26.3. Each Monarr run verified permission loss and recovery on the export directory, a conflicting priority replay and successful import. Neither application received an operator diagnostic through the queue.

### SABnzbd consumer transport

Both pinned applications also imported the same fixture through SABnzbd 5.1.3. Keep this evidence separate from the Monarr SABnzbd adapter. These clients placed the key in the URL for every operation. The recorder retained field names and response types only.

| Request | Query fields besides `apikey`, `mode` and `output` | Response used |
| --- | --- | --- |
| GET `version`, `get_config` | None | Version string and configuration object |
| POST `addfile` | `cat`, `priority`. The multipart file field was `name`. | Boolean status and list of `nzo_ids` |
| GET `queue`, `history` | `category`, `limit`, `start` | Queue and history objects with slots |

With the optional username and password fields set and a dummy API key, an HTTP Basic challenge on `version` and `get_config` produced no Authorization header from either application over HTTP/1.0 or HTTP/1.1. Both client tests failed. The default Monarr POST-only interface continues to reject query credentials. Keep inbound SABnzbd compatibility open.

## Additional Monarr peer case

Keep the [verified peer handoff](../06-remote-usenet.md#verified-peer-handoff) outside the three upstream comparisons. Both peers must opt in at submission and agree on a trusted shared volume. Only the authorized job request may return a manifest. Ordinary queue and history views stay path-free.

| Evidence | Case | Decision |
|---|---|---|
| [Recorded locally](../../RUST_CONSOLIDATION.md#phase-3-verification-record) | Both Rust adapters submitted native jobs. Permission was revoked and restored. Two stable polls yielded one completion per job, with the manifest available after reopening SQLite. | Reuse for the extension on matching inputs. Leave independent consumer compatibility open. |
| [Phase 10 peer recovery](../../../bin/monarr/src/runtime/tests/verified_pack.rs) | Both protocols. Lose the completion, shut down the peer, reopen SQLite and import E01 with E02 blocked. Reopen again and replace E02 with different bytes at the original length and modification time. | Explicit import rejected the changed source. Restoring the original bytes published only E02. Repeating the import kept both files, with the original E01 ID and inode. Scheduled recovery needs a separate check. |
| Next release case | Repeat under target mount and resource limits with an unrelated job pending. Revoke access during verification and restore only the original authorization. | Verify bounded queue delay, responsive cancellation and no fallback to scanning. |

## Evidence per case

For each run capture client and reference versions, direction, actor scope, exact action and options, redacted result, observed client state, P02 transition sequence, output digest, affected paths and post-restart result. Test malformed input and revoked permission in addition to the successful case. Include response formats and legacy transports used by actual consumers. Mark other defined formats untested until exercised.

Repeat U02, U03 and U07–U09 with a second client holding a job of the same name, simultaneous torrent polling and history expiration. Expect zero foreign changes. Exercise novel or administrative methods only in isolation. Keep the old service available for any workflow lacking a verified replacement.
