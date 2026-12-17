# External Usenet submission and recovery

[December 12 processing and output trials](delivery-2026-12-12.md#external-queue-failures) cover the interrupted NZBGet processing reply and the persistent single-file SAB grant on a newer Linux build. The earlier results below retain their original scope.


[Phase 06](../06-remote-usenet.md) · [Local recovery](ownership-and-recovery.md) · [Native intake](native-scheduling.md) · [Consumer contracts](usenet-contracts.md)

## Qualification by route

| Route | Observed scope | Limit |
|---|---|---|
| Monarr → SABnzbd 5.1.3 | Fresh schema 0046 and 0041 → 0046 on disposable Linux. Paused add, readback, control, replay, range reads and two imported episode slots. | Simulated NNTP, configured mapping and a single pack per run. |
| Monarr → NZBGet 26.3 | Same two database paths, one accepted submission and the same two episode outputs. | Independent wire protocol. The same provider and mapping limits apply. |
| Monarr → Monarr peer | [Verified pack](../../../bin/monarr/src/runtime/tests/verified_pack.rs) through both protocols. After reopen, the startup timer imported E01 with the peer offline. Repeated calls after restoring E02 completed the approved season and produced two pending effects. | Requires explicit permission and shared storage. The test drives request reconciliation directly. Delivery and interruption during hashing still need independent checks. |
| Independent consumers → Monarr | The Rust owner separately exercised Sonarr and Radarr with direct and zipped payloads over the native NZBGet compatibility endpoint. | See the [consumer record](usenet-contracts.md). Those requests stayed on the native queue. |
| Operator → Monarr | [REST](../../../crates/monarr-web/src/handlers_transfers.rs) and [MCP](../../../crates/monarr-mcp/src/dispatch.rs) check mutually exclusive sources and preserve the requested route. [UI](../../../crates/monarr-ui/src/views/pipeline.rs) offers an NZB file and instance. | [Browser retry](#real-browser-retry-and-failed-sab-inspection) passed with NZBGet. Full UI submission and an independent MCP host still need qualification. |

The four outbound runs used executable SHA-256 `c7cd28084f0c9ebad42e9377b3f732775cf46afde8bfddf92aa92ca10fed4137`. Each run exercised three restarts with qBittorrent 5.2.3 polling concurrently. Each recorded nine successful sync polls, zero torrent mutations, one untouched paused sibling, two file revisions matching the catalog, one imported binding, two suppressed notification effects and a drained recovery queue. The fresh cases checked the original NZB hash. Upgrade cases preserved the absence of an original digest. The [earlier run](../EXECUTION.md#mixed-linux-upgrade-to-0045) used a different executable. The [bound-grab runs](../../RUST_CONSOLIDATION.md#bound-grabs-and-interrupted-downloads) later verified the reservation checks on a second build, with four restarts and a blocked manual claim for each external downloader. The subsequent control checks use separate binaries.

## Submission ledger

[Migration 0046](../../../crates/monarr-db/migrations/0046_external_submissions.sql) preserves attempts by configured instance, content key and generation. The [SQLite actor](../../../crates/monarr-db/src/usenet.rs) updates the job and receipt together. A bound submission starts with the catalog intent. An interactive upload has no automatic target. The receipt contains no raw NZB, credential or upstream error string.

| State | Evidence | Safe next step |
|---|---|---|
| `unsent` | Binding committed, no queue checkpoint | Revalidate the exact target and source. No stored NZB body is available for unattended replay. |
| `sending` | Reservation committed before the network call, with marker, category, driver and NZB SHA-256 | Inspect both queue and history. A crash here can leave a successful send without a local acknowledgement. |
| `unknown` | Unconfirmed checkpoint, missing receipt or contradictory reply | Require one match on the original service, marker and category. Preserve case of the original remote ID when present. Hold zero or multiple matches. |
| `accepted` | Matching ID in a valid add response or uniquely recovered observation | Poll the original owner only. A receipt grants no file access on its own. |
| `rejected` | Definite refusal or authentication rejection before acceptance | Retain the reason code and failed generation. Fix configuration before attempting another submission. Only the exact generation can release its claim. |

[Protocol checks](../../../crates/monarr-clients/src/usenet_queue/protocol.rs) require authenticated queue and history reads before the first add. [SABnzbd](https://sabnzbd.org/wiki/configuration/5.1/api) uses multipart addfile and accepts a single confirmed ID. Known IDs use groups of 48 for filtered reads. Recovery scans at most 40 pages of 250 per list. [NZBGet append](https://nzbget.com/documentation/api/append/) needs a positive ID. [Group sizes](https://nzbget.com/documentation/api/listgroups/) use high and low words. [History](https://nzbget.com/documentation/api/history/) warnings stay held and deletion, duplicate and failure have separate diagnostics. Neither deletion nor a failed check authorizes automatic blocklisting. Each response is capped at 16 MiB. NZBGet arrays stop at 10,000 entries. A throttled instance backs off. Credential refusal suspends its poller until reload.

### Throttling and restart

A 429 response or 503 with `Retry-After` stores an absolute deadline by case-insensitive instance ID. A delay in seconds or HTTP date is limited to one second through 24 hours. A missing or invalid delay on 429 defaults to 60 seconds. [Local checks](../../../crates/monarr-clients/src/usenet_queue/tests.rs) exercised immediate refusal without another request, reopening the database, an unaffected sibling and fresh read-only preflight after expiry. No new reservation is made for a known throttled queue. If an upload already went out, leave the submission uncertain until reconciled. The [web response](../../../crates/monarr-web/src/middleware.rs) reports whole seconds rounded up.

## Checks before saving a completion

A file can take long enough to hash for the directory or downloader record to change. The [adapter](../../../crates/monarr-clients/src/usenet_queue.rs) now checks the following conditions before it saves a reusable completion.

- Ordinary SABnzbd and NZBGet jobs need a matching final queue and history observation. A batch of up to 48 candidates shares the last read. Check job identity, category, successful status, destination, processing state and the original mount. A missing response leaves the affected jobs pending and retains the rate or authorization backoff.
- The [file inventory](../../../crates/monarr-clients/src/usenet_queue/files.rs) must still match the scope that was hashed. A second episode appearing in a directory prevents an incomplete manifest. An explicitly selected single file keeps its original scope even if a sibling appears.
- A peer using the Monarr extension must return the same authenticated proof after the read. A different generation, digest or HTTP 403 prevents the offline receipt. A previous success cannot substitute for a current refusal.

The [two-driver tests](../../../crates/monarr-clients/src/usenet_queue/tests.rs) changed one of two markers on the final read. Only its sibling completed. The initial poll used two calls and the confirming poll used four calls for both jobs together. A changed destination and a failed final read also held. Restoring the original proof allowed completion and later offline replay. This narrows the observation window. A downloader and SQLite still cannot commit together.

## Operator controls

The [operator endpoint](../../../crates/monarr-web/src/handlers_transfers.rs) accepts GET and POST at `/api/v1/transfers/{hash}/usenet/{instance}`. Use Monarr's authenticated operator session. A compatibility key alone grants no operator permission. The [request type](../../../crates/monarr-core/src/queue_control.rs) rejects unexpected fields. Inspect first and copy the exact generation and remote ID into a single command. Use strings for remote IDs, including NZBGet IDs. A locked runtime suppresses available actions and refuses writes.

```json
{
  "generation": "2026-12-12T00:00:00Z",
  "remote_id": "SABnzbd_nzo_Proof",
  "operation": {"action": "priority", "value": 1}
}
```

The identifiers above belong to an example. Use a fresh read before changing a job. The native instance `usenet` uses the same route for [scheduling](native-scheduling.md) and omits the remote ID. A verified peer job has a different control contract and cannot use the external operator commands below.

| Action | [SABnzbd 5.1.3](https://sabnzbd.org/wiki/configuration/5.1/api) | [NZBGet 26.3](https://nzbget.com/documentation/api/editqueue/) |
|---|---|---|
| `pause` and `resume` | Re-read status by job ID | Re-read [group state](https://nzbget.com/documentation/api/listgroups/) |
| `priority` | Integer from −1 through 2 on a job that is not individually paused | Integer from −100 through 100 |
| `move` | `position` is `top` or `bottom`. The destination must have the same priority. | Group move to the given edge |
| `move_file` | `file_id` from this job and an edge position | Only a file from the same [NZBID](https://nzbget.com/documentation/api/listfiles/) |
| `pause_file` and `resume_file` | Refused | Confirm the requested pause flag on the same file |
| `retry_processing` | Refused because [retry_job](https://github.com/sabnzbd/sabnzbd/blob/5.1.3/sabnzbd/api.py#L1819-L1837) can put the job back in the download queue | One confirmed [processing retry](#processing-retry-with-nzbget-263) on an eligible failed unpack |
| `category` | Both categories must be explicitly allowed on an unbound job. Refuse changes while individually paused. | Both categories must be explicitly allowed on an unbound job. Preserve the initial submission category in the receipt. |

The [adapter](../../../crates/monarr-clients/src/usenet_queue/operations.rs) checks the full active queue and history for a unique owner. Ordinary queue edits reject terminal jobs, stale generations and conflicting IDs. The operator response omits markers, local paths and sibling records. The adapter reads back the result even if the write response is lost. An ambiguous category change leaves its intended value in the database before dispatch. Only matching evidence can complete the change. The adapter never automatically repeats the command. An older hash-only control cannot act on a later generation. Existing queue and history limits still apply.

[Local control tests](../../../crates/monarr-clients/src/usenet_queue/tests/edits_test.rs) exercise both protocols, a lost reply, exact request counts, membership conflicts and category recovery. The [daemon fixture](../../../bin/monarr/src/runtime/tests/prowlarr_grab.rs) uses a locally simulated SAB API. It proves that a catalog-bound grab goes to the selected instance, a foreign ID sends nothing, and the operator priority change reaches that same instance exactly once. These tests do not establish behavior of independent downloader releases.

## Independent queue checks

The Rust owner exercised disposable Linux services on the NAS using synthetic articles. The [integrated record](../../RUST_CONSOLIDATION.md#integrated-queue-controls-on-the-nas) identifies the executables. Each successful control and storage run included six daemon restarts and twelve qBittorrent polls with zero torrent writes. A different endpoint or a physical replacement of the completion root must never inherit permission to import.

- On binary `9c8869d4`, NZBGet 26.3 returned two files. An incorrect remote ID received HTTP 403. The priority change from 0 to 1 on the correct paused group survived restart. The paused sibling remained untouched.
- The first SABnzbd 5.1.3 run exposed an unsafe side effect. Changing a paused job's priority made it eligible to run. The downloader was globally paused in this fixture. The [pinned implementation](https://github.com/sabnzbd/sabnzbd/blob/5.1.3/sabnzbd/nzbqueue.py#L582-L594) changes the job's status during reprioritization. [Category changes](https://github.com/sabnzbd/sabnzbd/blob/5.1.3/sabnzbd/nzbqueue.py#L261-L271) can invoke that same operation. The adapter now omits both actions and rejects changes before writing. A local wire test counted zero priority, category or resume writes.
- On binary `6988cf93d26ee00393a971dec3c9f33569a860487e9994824add9e52d33542bc`, the paused SAB job omitted the priority action. Even an otherwise correct priority change received HTTP 403. Both jobs stayed paused with unchanged priorities and no articles fetched. After explicit resume, the wrong ID was refused and a correct priority change survived restart.
- Separate runs on the same binary used unbound jobs so that the catalog guard could not mask the result. A paused SABnzbd category change received HTTP 403. Explicit resume allowed the change from `tv` to `second`, which survived another pause and restart. NZBGet refused an unapproved category with HTTP 403 and accepted the allowed change while remaining paused. In both cases the sibling was unchanged, the original receipt retained `tv`, and no catalog bindings or article requests appeared.
- On that same `6988cf93` binary, separate runs against SABnzbd 5.1.3 and NZBGet 26.3 moved the owned group first and last, then the owned file first and last. Direct reads from each downloader confirmed all four moves. Both jobs stayed paused. Order survived Monarr restart with zero article requests, no local binding and the original category on the submission receipt.
- Both independent downloaders held completion through a swapped root despite matching file bytes and modification times. Restoring the original root allowed the two episode imports. This exercise simulated a directory replacement. Network disconnection during a long read, remote history edits and destructive controls remain unqualified.

### Processing retry with NZBGet 26.3

In a disposable Linux run the [independent harness](../../../scripts/verify_nzbget_retry.py) submitted a synthetic 7z with a damaged byte. NZBGet downloaded one article, then returned `FAILURE/UNPACK`. A request with the wrong remote ID failed. After the harness corrected the known byte in its own archive, the operator retried processing. The only writes were one append and one `HistoryProcess`. The article count stayed at one. The output matched all 16,384 expected bytes. A daemon restart preserved the original submission, published file and receipt, refused a repeat and passed SQLite integrity and foreign-key checks.

[HistoryProcess](https://github.com/nzbgetcom/nzbget/blob/v26.3/daemon/queue/HistoryCoordinator.cpp#L569-L677) can return unfinished files to the queue. The [adapter](../../../crates/monarr-clients/src/usenet_queue/processing.rs) requires an unbound, uniquely owned failed unpack, no scripts or parked files, a matching route and directory, and proof of all expected files, bytes and [successful articles](https://github.com/nzbgetcom/nzbget/blob/v26.3/daemon/queue/QueueCoordinator.cpp#L858-L866). Older submissions without counts stay held. The adapter reserves a single attempt durably before sending. It requires a matching post-processing or completed observation and ordinary output confirmation. A lost or uncertain reply never authorizes another write. Inspect remote history before resolving any hold.

The [transfer inspector](../../../crates/monarr-ui/src/views/pipeline/usenet_retry.rs) checks controls on demand, asks for confirmation and refreshes the offer before sending one edit with the same generation and remote ID. The job operation is `{"action":"retry_processing"}`. [Packaged browser and MCP checks](#browser-and-mcp-clients) supplement the independent REST run.

Use a fresh nonroot Linux sandbox with external networking disabled and no existing queue, secrets or media mounts. Copy the harness and the three executables below into a private writable `/work` with at least 128 MiB of free scratch and Python 3 available. From that directory run `python3 -Bu verify_nzbget_retry.py --disposable`. The harness checks the process network namespace, generates its own credentials and only contacts loopback. Discard the sandbox after the run. The first launch declined the host interface listing, so the successful harness checks the socket namespace and both interface and route tables in procfs. The test did not require external network access.

| Artifact in the successful run | SHA-256 |
|---|---|
| Monarr with migration 47 | `45c0627a88b2abd68d001e546a871e4a337e824a7af0e0d4302b0cef4a783565` |
| NZBGet 26.3 | `ad1f6777d0d10d6acdcfb00c5caa301eea33c961b633a5ce8cdaaead604d3499` |
| 7zz | `3f7e4ac8e874a9c8fc09dfd711ecc9f004eb12206f4db02ccc5f702d9b7483b9` |
| Reference harness | `b83706cca8be9056a301dd70910b2cc25e1ede91b8479b335f8249c5701767b0` |
| Output | `7c134c473f14cb73c35100850ffd81a944026e7e8995323270c9ab6320b3a150` |

## Browser and MCP clients

The [MCP tools](../../../crates/monarr-mcp/src/usenet.rs) use the same runtime controls as the transfer inspector. Read `monarr_usenet_job` with an external `instance_id` and `info_hash`. Check the available actions. For an approved change pass both values, the returned `generation`, `remote_id` and the selected `operation` to `monarr_usenet_job_edit`. With confirmation enabled the first call returns a preview. Supply its one-use `confirm_token` with the unchanged arguments. The server rereads the owner and operation, checks the write lock and limits output to known fields. A separate MCP bearer and the transfers toolset were enabled only in these disposable instances.

**Packaged UI.** The first bundle exceeded the 1 MiB gate by 3,037 bytes. A control-flow optimization pass on the main module reduced the compressed bundle to 1,045,218 bytes. It passes with 3,358 bytes to spare and still triggers the 900 KiB warning. The separate globe weighs 26,805 bytes against 65,536 in the packaging script. The [Rust measurement](../../../bin/xtask/src/bundle.rs) uses the server compressor and versioned asset references. It reported 1,045,630 startup bytes with 2,946 to spare and 26,778 on demand. Security headers, immutable caching, ETags and compressed routes passed four focused web tests. Chrome 159.0.8154.59 and Playwright Core 1.58.2 exercised the actual assets, REST handlers and SQLite daemon. The [browser check](../../../scripts/retry_browser.cjs) opened a failed transfer, asked for the offer, cancelled, checked again and confirmed. The operator endpoint saw three reads and one write. The strict NZBGet double saw one submission and one processing request. A second isolated process exercised HTTP MCP against the same kind of double. These checks stop at the observed `checking` state.

Reproduce with a local full-feature build containing the packaged assets. With Node able to resolve `playwright-core` and `CHROME_BIN` set to the local executable, run `python3 -B scripts/verify_queue_consumers.py target/debug/monarr both`. The [harness](../../../scripts/verify_queue_consumers.py) uses two fresh temporary directories, generated credentials and numeric loopback. The verified macOS daemon digest was `e709e034c91f7e75c70ab9bce2e952da2f65dd129cd886181682943974363ac8` and the main WASM digest was `40336685af07f72503215449335b38eb8cf4a690b8bb01d4443c372b01865e86`.

**Independent MCP retry.** In another fresh Linux sandbox use the same setup as the REST check with [queue_mcp.py](../../../scripts/queue_mcp.py) beside the harness. Run `python3 -Bu verify_nzbget_retry.py --disposable --mcp`. With real NZBGet 26.3 and 7zz, missing and incorrect credentials, a different remote ID, an old generation and a repeated confirmation were refused. One preview left the offer unchanged. A confirmed retry produced one verified file with the same digest as the REST run. The relay counted one append, one HistoryProcess and one article body in total. A restart retained the original submission, manifest and completed state. SQLite integrity and foreign keys passed.

| Additional artifact | SHA-256 |
|---|---|
| Linux Monarr with migration 48 | `cd90254535c0306e5181e9336a6d18ef26767606e7f827cb8560a8b312b154fe` |
| Retry harness with optional MCP | `77f2a94d5dc506389b7ac81ad447118f5e6b002274527c7ed8f1f328b28e35b6` |
| MCP HTTP client | `50ffcd6e00008ac6ad30fac079b369bf2f437e582cd833d5af90071ab6ed0367` |

### Paused SABnzbd job over MCP

The [SABnzbd check](../../../scripts/verify_sab_paused.py) kept the 5.1.3 server running normally and submitted one two-file job at paused priority. The MCP client saw both member IDs in the same order as SABnzbd. A missing bearer and the separate web token were refused. Priority and category changes can implicitly start a paused SAB job. Both requests were refused before preview, as were removal and processing retry. The audit recorded the denied priority action. The direct API still saw the same paused job, priority, members and empty history. The relay counted one paused add, 25 reads and zero subsequent writes. The loopback article server received no article requests.

The Linux binary matched the preceding MCP retry. The [fixture](../../../scripts/verify_sab_paused.py) digest was `74a02d6ffbaab58b211db2197893836f9ee16a408ec0a5de7fda26fb61a4892f`. In a fresh nonroot Linux sandbox with networking disabled, supply the reference SAB Python packages, `/work/app/sabnzbd/SABnzbd.py`, the trusted `/work/refbin` helpers and `/work/monarr`. Run `python3 -Bu verify_sab_paused.py --disposable` from `/work`. Discard the sandbox. This case proves a refusal and preservation of a pause. SAB processing retry and deliberate redownload remain disabled for these external jobs.

### Same-build repetition

The Rust owner repeated both MCP trials in fresh isolated Linux environments using the [priority build](native-scheduling.md#group-priority) `58c8378cc8419c3bd87aa6f9c16128302f7eced997d3b6dc3a23b528a46ab731`. The NZBGet run retained the same output digest and exact command and article counts. SABnzbd again received one paused add, 25 reads and zero follow-up writes. These tests exercised the same binary as the [torrent rollback](torrent-handoff.md#active-source-rollback).

### Repetition after the ownership change

The Rust owner reran both MCP fixtures in isolation on Linux binary `24e2dacc95f49c3dddd274dab8e022e0ce3fb5efd67c4aa6e01cded5f543943c` with schema 49. The script and MCP client hashes above matched at the time of this run. The following observations apply to that binary, including the additional pre-publication read.

| Service | Observed result |
|---|---|
| [NZBGet 26.3](../../../scripts/verify_nzbget_retry.py) | One append, one processing retry, one article body and one verified output. Replaying after restart was refused. The payload SHA-256 was `7c134c473f14cb73c35100850ffd81a944026e7e8995323270c9ab6320b3a150`. |
| [SABnzbd 5.1.3](../../../scripts/verify_sab_paused.py) | One two-file add at paused priority while the server ran normally. The relay saw 25 reads, no subsequent writes and no articles. Priority, category, remove and retry were refused. The member order and priority stayed unchanged. |

The SAB trial verifies a paused job. It cannot establish that a failed unpack can be recovered on SAB. Keep that case separate from both the NZBGet processing trial and the [native queue tests](native-scheduling.md#sabnzbd-comparison).

### Real browser retry and failed SAB inspection

**NZBGet.** On macOS, the packaged [transfer inspector](../../../crates/monarr-ui/src/views/pipeline/usenet_retry.rs) spoke to Monarr and an isolated [NZBGet 26.3](https://github.com/nzbgetcom/nzbget/releases/tag/v26.3). The fixture served one synthetic article with a damaged archive, observed the unpack failure and replaced the damaged archive in the temporary directory. A mismatched job was refused. Cancel produced no edit. The [browser](../../../scripts/retry_browser.cjs) rechecked the generation and remote ID and requested processing once. The relay counted exactly one append and one `HistoryProcess`, one article body and no blocked requests. One output matched SHA-256 `7c134c473f14cb73c35100850ffd81a944026e7e8995323270c9ab6320b3a150`. After restart the same job could not be retried again. SQLite integrity and foreign keys passed. The browser also passed the [counted local double](../../../scripts/verify_queue_consumers.py).

Reproduce as a nonroot user with `MONARR_BIN`, `NZBGET_BIN`, `SEVENZIP_BIN`, `CHROME_BIN` and Node resolution for `playwright-core`. Run `python3 -Bu scripts/verify_nzbget_retry.py --disposable --browser`. The [fixture](../../../scripts/verify_nzbget_retry.py) runs both services with loopback networking and a temporary writable directory. The browser uses a fresh profile with mock keychain and basic password storage. This was a schema 49 development build, before the new history migration.

**SABnzbd.** The [failed unpack case](../../../scripts/verify_sab_paused.py) ran in a fresh nonroot Linux sandbox with external networking disabled. Supply the same files as the [paused case](#paused-sabnzbd-job-over-mcp) plus the NZBGet fixture helper alongside the SAB script and `/work/7zz`. Run `python3 -Bu /work/verify_sab_paused.py --disposable --failed-unpack`. The first runs found that 5.1.3 reported `pp=D` on this submission, despite an unpack setting on the category. The corrected assertion requires the observed code, the unpack error and the CRC failure. The extractor independently reported a CRC error.

The Rust owner observed one addfile, 29 reads, one article body, no blocked operations and no relay violations. A [second build with schema 0050](native-scheduling.md#combined-upgrade-to-schema-50) repeated those counts on Linux. The queue drained to a single failed history row. REST and HTTP MCP both showed no available action, refused retry and left the same failed history before and after restart. [SABnzbd retry](https://github.com/sabnzbd/sabnzbd/blob/5.1.3/sabnzbd/api.py#L1819-L1837) can [submit a download again](https://github.com/sabnzbd/sabnzbd/blob/5.1.3/sabnzbd/nzbqueue.py#L189-L214). The [adapter](../../../crates/monarr-clients/src/usenet_queue/processing.rs) therefore offers inspection only for the pinned, settled, unambiguous failure. This proves safe refusal. Recovery through SAB remains open.

| Input for these two trials | SHA-256 |
|---|---|
| macOS Monarr | `2edf784da12f1d2a31f159681e9434e5a333aa0f14d49baded6425e5526be90a` |
| macOS NZBGet CLI | `1b577338995932765678d5ec6e8a3ff0e9cefaddb0fad379fda67fab7111c0b0` |
| macOS 7zz | `74b0910e50ea44d9760a57fada2192cfd530ba8bffbe7b47c412a464b796cabf` |
| Linux Monarr, build started at 0049 | `cab5c84e7d793847a3ba59da20c74a8d5460623c94e9f4f364c5fc5010ddc62a` |
| Linux 7zz | `3f7e4ac8e874a9c8fc09dfd711ecc9f004eb12206f4db02ccc5f702d9b7483b9` |
| verify_nzbget_retry.py | `a5ed519cbef3a7716c1dc627fdd6f96e8813cdd3d29b6b1888281dd00385edbd` |
| verify_sab_paused.py | `9ec87d050bd0bcdc49fefa88d121e79274f754a47f69ecfd777904c9eb7c9deb` |
| verify_queue_consumers.py | `7cfec2cb0be9721d7526ee56ba38956c27b8289cb5a4a991bab7e7b231bd2b10` |
| retry_browser.cjs | `5b111865dbf56f4b0ea7792d42146ae8f2765d983af35c486dea22d84aaf3238` |
| queue_mcp.py | `50ffcd6e00008ac6ad30fac079b369bf2f437e582cd833d5af90071ab6ed0367` |

## Delivery from a protected feed

Use the [loopback provider and consumer](../../../scripts/verify_prowlarr_delivery.py) alongside the existing [NZBGet](../../../scripts/verify_nzbget_retry.py) and [SABnzbd](../../../scripts/verify_sab_paused.py) trials. Add `--prowlarr` to the disposable browser mode or failed-unpack mode respectively. The feed serves a generated NZB behind an ephemeral key. A separate HTTP consumer finds one release, presents a forged GUID and checks that no NZB was fetched. It then selects the numeric client ID and reads the receipt and history by provider, time and download identity. After daemon restart the old GUID must be unavailable, both event IDs stable and no second delivery attempted. Never aim the fixtures at an existing profile.

The first macOS browser run on binary `4a111aea` delivered to NZBGet 26.3. One corrected archive led to one processing command and one verified output. A separate Linux run on `3f5e3630` delivered to SABnzbd 5.1.3. One failed unpack remained visible through REST and MCP across restart with no authorized retry. The feed saw one authenticated search and one document per run. Each downloader requested one article body. The original helper printed the wrong client name on SAB delivery. The monitored addfile, service version and unchanged SAB history confirm the actual destination. Those earlier runs predate the statistics and stage assertions.

**Repeating with statistics.** The macOS debug binary `5a59f5cfbba0ae8409d7401fdb98f4830a71bd15a63d1a4928a847713142d306` passed two independent trials against NZBGet 26.3 in fresh profiles with restricted networking and writes. Each used `python3 -Bu scripts/verify_nzbget_retry.py --disposable` with the existing [macOS setup](#real-browser-retry-and-failed-sab-inspection) and one of these options.

| Options | Observations |
|---|---|
| `--browser --prowlarr` | The packaged browser inspected the failed job, cancelled once, rechecked and authorized one retry. |
| `--mcp --prowlarr` | HTTP MCP rejected two invalid credentials and two invalid job identities. One preview left the job unchanged. A single confirmation produced a processing phase without stale failure detail and replay was refused. |

In each trial the driver reported the verified unpack failure. After correction of the fixture, one append, one HistoryProcess command and one article body yielded one file with SHA-256 `7c134c473f14cb73c35100850ffd81a944026e7e8995323270c9ab6320b3a150`. Statistics and history both retained one search and one grab across restart. A torrent-only filter returned no records. Neither trial reached a public provider. The macOS debug binary predates the final [display label and URL checks](indexer-routing.md#provider-statistics-and-delivery).

| Script | SHA-256 |
|---|---|
| [Newznab and v1 consumer](../../../scripts/verify_prowlarr_delivery.py) | `15436eb05a9b30eb09c547886b53011477371aa0a37a534e93958b394ab4e750` |
| [NZBGet](../../../scripts/verify_nzbget_retry.py) | Browser run `da8a7a74acca5a0a7268be0ebef79cb9c2b397282aee4376a31c9d983ab01de3`. After enabling the same sandbox for MCP `e3017785ab5f13144059281749d876fb359d6ca49de624873686d824fc91e184`. |
| [MCP consumer](../../../scripts/queue_mcp.py) | `74a731646c093bbbec1ce5f347eb5b208c30924770bd4b964383f4ea92026908` |
| [SABnzbd](../../../scripts/verify_sab_paused.py) | `21f1c49a5405dfd9dc6d63f6979846d542913cacd5ce845610e3f7f1607b8ac3` |

The subsequent isolated Linux build `f208fc6369cac428d0ce86c477f9d331e2bd38c85320d868f9b5805f50db4112` included the statistics label and URL safeguards. The Rust owner ran `python3 -Bu /work/verify_sab_paused.py --disposable --failed-unpack --prowlarr` with the consumer module in the same directory. SABnzbd 5.1.3 reported a CRC failure for the generated 7z. One addfile, 29 reads and one article body produced no active job and one unchanged failed history row. REST and MCP agreed on the failure stage and empty action set before and after restart. Both rejected retry. Statistics and event identities were stable, the expired reference failed and the safety monitors reported zero violations. This exercises the external 7z path. Native BZip2 checks are a [separate qualification](../../RUST_CONSOLIDATION.md#par2-name-recovery-and-resource-limits).

A final HTTP MCP run on macOS build `00656976310e0e4ae04395a8c9073787f7595039227a2712c446759cf44692ef` used the [consumer](../../../scripts/verify_prowlarr_delivery.py) with an extra privacy assertion, SHA-256 `b949627dd21e4b31efd07b8f393d7f7d8c68ef4a0e4ad12cba88b473f60a757d`. The statistics payload included the public numeric provider ID and excluded both the internal field and its value before and after restart. The same identity checks, single confirmed retry, replay denial and output digest passed on this build.

### Queue diagnostics

[SABnzbd 5.1.3](https://github.com/sabnzbd/sabnzbd/blob/5.1.3/sabnzbd/api.py#L1713-L1734) can report zero remaining time during propagation. [Monarr](../../../crates/monarr-clients/src/usenet_queue/protocol.rs) preserves the propagation wait without deriving a countdown, and distinguishes the checking phase. The [NZBGet 26.3 status generator](https://github.com/nzbgetcom/nzbget/blob/v26.3/daemon/queue/DownloadInfo.cpp) and [RPC fields](https://github.com/nzbgetcom/nzbget/blob/v26.3/daemon/remote/XmlRpc.cpp) informed the accepted stage and issue codes. Queue script waiting and execution, plus post-unpack renaming, remain processing observations. A contradictory completion or unfamiliar failure or deletion suffix cannot publish a file or authorize retry.

[Inspection](../../../crates/monarr-clients/src/usenet_queue/processing.rs) returns the observed phase for a confirmed failed job. [MCP](../../../crates/monarr-mcp/src/usenet.rs) limits the diagnostic to a recognized driver, transfer state and phase. It excludes raw error text, credentials and arbitrary status strings. Successful processing retries clear the previous failure detail. The permitted actions and ownership checks are unchanged. SABnzbd retry remains disabled.

## Files and rollback

The [local and peer hash checks](../../../crates/monarr-clients/src/verified_output.rs) now pin the authorized root and recheck earlier files after the last read. On Unix, a changed ctime can reveal a rewrite even when size, inode and mtime match. A [mid-read replacement](../../../crates/monarr-clients/src/usenet_queue/files.rs) retained the same hardlinks under a different root. Both modes refused it. This simulates directory replacement on a local filesystem. It does not establish behavior on a disconnected network mount.

The [ordinary adapter](../../../crates/monarr-clients/src/usenet_queue.rs) checks final history, mapped root, ownership marker and two consecutive observations. Missing evidence breaks that sequence. New completions record a local SHA-256 over the ordered output manifest and media bytes. [Replay](../../../crates/monarr-clients/src/verified_output.rs) reconstructs that proof before publication. The limit is 1,024 files and 64 GiB per job. This digest can detect a same-size rewrite with the original modification time. It cannot prove who supplied the original bytes. A legacy completion without a content digest retains its previous stamp-based checks. Peer mode separately requires the producer's proof and cannot silently switch to scanning a directory.

New submissions bind the endpoint and completion roots to their original mapping. A changed URL, port or root holds the queue. Restore the authorized configuration before reconciling. Old checkpoints without this binding retain their older guarantees. The adapter pins the local root at submission if present, otherwise when completion first becomes visible. On Unix, it records the root device and inode, its resolved name and the original configured path. It checks the root again after inventory and during offline replay. In both local client fixtures, replacing the root while retaining the same pack and files blocked both confirmation and replay. Restoring the root enabled confirmation after two observations. This is a directory identity check. It cannot prove a remote server's identity, especially on platforms without Unix device and inode metadata.

Use the [queue fixtures](../../../crates/monarr-clients/src/usenet_queue/tests.rs) with disposable roots. Test pause and resume with fresh identity and state before and after each command. Leave remote removal, history pruning, processing retry, redownload and payload deletion disabled until each has a version-specific test. On rollback freeze sends, preserve the ledger, vault, manifests and both file sets, then reconcile outstanding markers on the original service before routing new demand elsewhere. Keep both services available.
