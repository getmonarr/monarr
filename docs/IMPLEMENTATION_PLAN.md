# Monarr implementation plan and acceptance checks

[Documentation](README.md) · [Architecture](arr-ecosystem-architecture.md) · [First library acceptance](ROADMAP.md#first-library-acceptance)

This checklist preserves the original five regression scenarios. Use the [roadmap](ROADMAP.md) for priorities, the [phase index](arr-rebuild/README.md#delivery-sequence) for what passed and the [delivery plan](arr-rebuild/DELIVERY.md#open-checks) for outstanding work. The section numbers here are independent of the service phases.

**12 December 2026.** [Safety](arr-rebuild/01-safety.md#execution-sequence), [recovery](arr-rebuild/02-durable-jobs.md#execution-sequence) and the [approval interruption](arr-rebuild/08-requests-and-compatibility.md#execution-sequence) checks passed within their recorded scopes. All [five plain-file routes](arr-rebuild/evidence/delivery-2026-12-12.md#five-outbound-routes) recovered. [Configuration restore and command state](arr-rebuild/evidence/backup-replay-2026-12-12.md) failed on both compatibility routes. Automatic cleanup and service retirement remain unqualified.

This plan covers the failures reproduced in the local repository audit. The release criterion for each workflow is its observable result in the database, on disk, or at the client. All verification is local. No step enables hosted CI or changes an operator's deployment.

## 1. Protect files and client state

**Priority 1.** Finish these checks before enabling any automatic cleanup.

| Work | Acceptance |
| --- | --- |
| Resolve every removal by backend instance and hash. Hydrate missing file lists on demand, including Transmission. Reject unknown targets, duplicate global matches, read-only writes and active Guardian hit-and-run obligations before removing anything. | A batch containing a missing second target leaves the first untouched. With the same hash in two clients, a preview scoped to the second counts only its files. |
| Use the same tracker policy for Guardian's preview and execution. Use a fresh inventory for sibling, orphan and quarantine checks. Keep dry runs free of inode and file mutations. | Protected tags and hardlinks survive. Historical orphan rows cannot authorize moving a file absent from the current plan. |
| Record which links were created by a cross-seed operation. Limit rollback to that set. | An existing valid link survives a later link failure. |

Remote clients cannot commit a distributed transaction. If an API fails after another client detached a torrent, inspect both clients before retrying. The shared local unlink pass stops on failure.

## 2. Make acquisition and imports recoverable

**Priority 1.** A completed transfer is evidence that a download finished. Availability requires a successful file import.

1. Route all qBittorrent delta updates through one completion transition. Publish once on the transition to complete, including webhook and cache refresh paths. Keep initial snapshots quiet.
2. Reconcile persisted pending bindings with live completed transfers after startup and every 30 seconds. Skip ambiguous hashes. Preserve successful file mappings and leave failed imports in `ready_to_import` for retry.
3. Preserve the requested media identity through search, repeated adds and approval. Prefer qualified provider IDs. Respect conflicting years and use TVDB for legacy bare TV numbers unless provider hints disambiguate them.
4. Carry requested seasons, year and quality selection through the portal and token-only paths. A blank season list covers the regular series. Search aired, missing, monitored episodes under the configured automation, dry-run, canary and stream-deferral policies. Resume deferred targets after startup, with at most three per backlog run, a 15-minute interval and persisted per-target cooldowns.
5. Re-evaluate manual releases against current catalog, disk and queue state. Bind the resolved episode set and select the configured download category. A forced choice can override selected quality preferences. Identity, blocklist and target checks still apply.
6. Persist the native Usenet queue, validate NZB routing and decoded part continuity, and emit completion only for finished jobs. Keep archives in `pending_unpack` until processing produces a verified manifest.

**Acceptance.** Exercise one signed hook and one polled completion with a deliberately blocked destination. Confirm that only the successful file and its edition are available. Repair the destination and restart without emitting a second completion. Verify exactly one row per file. Test linked and new requests, duplicate seasons, unaired episodes, retry quotas, malformed NZBs, interrupted jobs and archive handling with local fixtures.

**Recovery boundary.** Automatic imports require a catalog binding. Usenet imports can recover from a verified on-disk manifest after remote history expires. Native archive processing and PAR2 repair are separate opt-ins. [Outgoing SABnzbd and NZBGet routes are retired](arr-rebuild/06-remote-usenet.md). Keep historical jobs on hold. Test incoming client requests through the [native queue endpoints](USENET_AND_RUNTIME_PLAN.md#native-queue-http-endpoints). [Native BODY pacing](arr-rebuild/evidence/native-scheduling.md#scheduling-and-capacity) can delay article requests across providers and restarts. A single response can still burst to 16 MiB.

## 3. Connect discovery, recordings and playback

**Priority 2.** Build on the import guarantees from phase 2.

- Register actual media files during discovery and preserve their IDs when rescanning or moving from filesystem ownership to Sonarr or Radarr. Keep prior import metadata.
- Register completed DVR and VOD files from configured roots. Preserve the original transport stream when recording or remuxing fails and expose the path for manual recovery.
- Generate mounted `/media` links for direct streams, subtitles and HLS. Offer playback from Library posters, rows and the Files tab. Use short-lived, file-scoped cookies for bearer-authenticated native media reads. Save progress and stop HLS sessions when playback ends.
- Load player code on demand. Keep the original 1 MiB compressed dashboard gate, validate the emitted Wasm module, and check that optional transfer services can be disabled without producing a stale dashboard warning.

**Acceptance.** Discover a local WebM and SRT, restart with the same database, open Movies in Chrome, play and seek, and confirm a 206 range response, WebVTT subtitles and successful progress writes. Check user isolation and token rotation, failed remux recovery, VOD downloads and idempotent rescans separately. Verify the selected browser and [native HLS profile](NATIVE_PLAYBACK.md). Test the FFmpeg path separately for unsupported inputs or explicitly selected hardware encoders.

## 4. Make startup and integrations predictable

**Priority 2.** Apply independently of library contents.

| Area | Implementation and acceptance |
| --- | --- |
| Build profiles | Compile the daemon and check the standalone `arr-ecosystem` profile with default features off. |
| Service startup | Validate the listener and bind before reporting success. An occupied port must exit nonzero. Check `/livez` separately from the database-backed `/readyz` and `/healthz`. |
| CLI | On Unix, use a same-user socket next to the database or in a private directory under `/tmp` for long paths. Support status, module listing, transfer listing, Guardian audit and MCP stdio. Confirm that concurrent queries work while SQLite remains exclusively owned by the daemon. |
| MCP | Respect both HTTP switches, the stdio switch, the configured literal path, module gates and dedicated credentials. Reject reserved paths. Apply route and static-token changes on restart. |
| YouTube | Require complete, consistent, unique Data API pages before marking existing channels unsubscribed. Treat TV browse results as additive. Reject missing, malformed, looping and incomplete responses. |
| Assistant | Default automatic repair off. Require the fleet guard for Antigravity, refuse local OAuth, stop on exit 78 or the breaker marker, and keep repair branches local. Test with mock backends only. |

## 5. Verification and release boundary

Run the repository's locked Cargo checks against the shared target cache. Exercise focused package tests for transfer protection, requests, import, discovery, playback, YouTube, Usenet and MCP. Rebuild the UI with `scripts/build_ui_wasm.sh` and test the server-compressed bundle as well as the script's gzip estimate. Use temporary data directories, throwaway credentials and loopback fixtures for daemon tests. Run the assistant unit tests with isolated configuration. Review the diff before any publication decision.

The following checks require an operator environment and remain separate from this local implementation.

- Compare previews with fresh, representative multi-client inventories before any live removal. Retain a database backup and a filesystem snapshot before cutover.
- Exercise a real provider account and a dedicated test download category, including remote path translation, tracker rules and network interruption. Confirm that the resulting file plays and that the tracker still sees the expected seed.
- Validate container startup, a [native remux](NATIVE_MEDIA.md), an [HLS session](NATIVE_PLAYBACK.md) and [DVR capture](NATIVE_DVR.md) on the target host. Exercise the FFmpeg compatibility path separately when included. Check browser codec support and the recording recovery path.
- See the [Usenet implementation and validation record](USENET_AND_RUNTIME_PLAN.md#implementation-and-validation) for native PAR2 repair, archive extraction, inbound SABnzbd and NZBGet requests and the provider and container checks.

## Local execution record

**Original checkpoint.** These measurements belong to the earlier local build. Use [P17](arr-rebuild/17-release-readiness.md#ui-packaging-evidence) for the later bundle measurements and restore requirements.

The default debug daemon built successfully. Both standalone feature checks passed. The `arr-ecosystem` check emitted unused import, variable and dead-code warnings. Across the focused test runs, 80 distinct Rust tests and eight assistant tests passed. The full workspace suite and a release daemon build were outside these checks.

| Scenario | Observed result |
| --- | --- |
| Two qBittorrent fixtures with one shared hash | Read-only removal was refused. With the selected backend writable, preview reported one transfer, one inspected file, zero deletions and two intact originals. |
| Signed completion hook plus poll | Exactly two completion events. The blocked destination stayed wanted with a retryable binding. Fixing that destination and restarting produced two available editions and exactly two files without replaying the events. |
| Discovery and Chrome playback | One persisted WebM row survived restart. Chrome decoded video, exposed one subtitle track, sought, saved progress and closed the player. The media routes returned 206 for a byte range and 200 for WebVTT. |
| Token-only TV request | The API returned 201 and retained the year, 4K choice and unique seasons 1 and 3. A negative season returned 400. |
| CLI and readiness | The occupied listener exited 1 before announcing startup. Concurrent status, modules, transfers and an MCP initialization succeeded. The long-path socket test used a 107-byte original address. Disabled MCP transports refused requests. |
| Compressed dashboard | The script measured 1,044,474 bytes. The embedded startup assets measured 1,045,344 bytes against the 1,048,576-byte limit. The on-demand player adds 2,840 compressed bytes when opened. |

This checkpoint used a local working tree. It involved no release, remote client mutation, hosted workflow or deployment.
