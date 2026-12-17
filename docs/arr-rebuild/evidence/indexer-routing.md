# Indexer routing and delivery

[Program](../README.md) · [Phase 03](../03-indexers-and-policy.md) · [Workflow inventory](workflows.csv)

The web fixture uses a mock control plane. The local indexer and daemon fixtures use disposable HTTP services on loopback. Two rounds of isolated Linux checks used the actual Sonarr and Radarr applications. Independent Prowlarr, Jackett and NZBHydra2 comparisons remain open.

## Independent application checks

On 12 December the Rust owner ran two network-isolated Linux containers with temporary storage, synthetic RSS and the same Monarr binary. Its SHA-256 was `a8354aa387d03316c657f2fb2ef64cf478da88fb0be08f9882171760c231b167`. The launcher disabled external networking. A loopback recorder forwarded indexer traffic to the running application. The disposable harness SHA-256 was `fdfea450d14345e548d64b245b45d1621e9b0e9cf96a2c9cd9276d42b8f592aa`.

| Destination | Initial category | Updated category | Managed writes | Provider queries |
|---|---|---|---|---|
| Sonarr 4.0.20.3014 | TV 5000 | TV HD 5040 | POST 201, PUT 202, DELETE 200 | 2 |
| Radarr 6.4.4.10685 | Movies 2000 | Movies HD 2040 | POST 201, PUT 202, DELETE 200 | 2 |

Start with empty destination inventory, one tagged Torznab provider and a second tag without providers. Serve a generated HD result with an enclosure, release date, size and child category. Configure the dedicated callback key and enable explicit full sync. Follow the [approval procedure](#exercise-the-write-boundary) below.

1. Preview the addition. Confirm no mutation. Apply and inspect the v3 indexer on the destination. Both applications returned ID 1, the expected provider base, API path `/api`, the selected numeric category and all three search and RSS flags enabled.
2. Preview again, restart Monarr with the same database and vault and repeat the preview. Both previews were empty and the original row remained.
3. Narrow the application category to HD. Apply the new plan once and compare the destination ID and categories. The ID stayed unchanged. The next preview was empty.
4. Select the empty tag. Monarr refused an unapproved removal with HTTP 403 and sent no DELETE. Approve removal against the same plan and inspect the destination. Both inventories and final previews were empty.

These applications validated generated Torznab content. The runs used a single tagged provider, a fresh destination and one application at a time. They establish no live-provider behavior or equivalence to the complete Prowlarr service. The binary predates the key rotation change below.

### Callback key rotation

A second pair of runs on the same application versions used Linux binary `ca62e0b82673446e58889bd6b487859228bef981784a7025ee6cd5d521e1b94c` and harness `e4d1dd57cbb99937970a4482a25516397961c4e2d9c9d7bbfa1eaedef9527735`. Each independent application created one row (201). After rotation, the old callback key lost access to capabilities and the new key worked. Monarr refused the previous plan (403) even though the application revision had stayed the same. A fresh update (202) kept ID 1 and survived restart. A second update (202) narrowed the category to HD. Both applications refused unapproved removal at the Monarr boundary (403). Approved removal sent one DELETE (200). Both final previews were empty. Each run used three synthetic provider queries.

The [proxy fixture](../../../crates/monarr-indexers/src/proxy_tests.rs) exercised HTTP Basic authentication with special characters and changed credentials, a revoked route, a stale writer, direct-only providers and an unavailable proxy. A required proxy returning 407 did not cause a direct retry. The origin never received the proxy credential. [Cross-seed fetches](../../../crates/monarr-indexers/src/download.rs) require an explicit provider or a unique active origin to select credentials. No credentials follow a cross-origin download. The [tunnel fixture](../../../crates/monarr-indexers/src/proxy_tests/tunnels.rs) sent HTTPS searches and downloads through HTTP and TLS CONNECT, anonymous SOCKS4 and both anonymous and authenticated SOCKS5. The HTTPS cases used a temporary trust root. A SOCKS5 proxy on IPv6 loopback required the exact hostname `localhost` for HTTPS search and download, then the exact 16-byte IPv6 loopback address for a separate HTTP origin. The relay forwarded only to those local listeners. Unsupported SOCKS4 credentials, incomplete SOCKS5 credentials and revoked routes produced no direct request. The [challenge solver](../../../crates/monarr-indexers/src/flaresolverr.rs) refuses credential-bearing proxy delegation, rejects cookies from a changed origin, hides untrusted error messages and bypasses the shared cookie cache for proxied requests. This proves hostname delegation to the proxy. [TLS to IPv6 literals](#https-to-ipv6-literals) has a separate check. Third-party DNS policy and the actual solver remain open.

## Support and refusal matrix

| Surface | Current behavior | Refusal or boundary |
|---|---|---|
| [Encrypted resources](../../../crates/monarr-db/src/indexer_resources.rs) | Tags accept canonical Monarr provider IDs as strings in `indexerIds`. Applications and proxies reference numeric tag IDs. The private snapshot is compiled before the transaction commits. A redacted GET can round-trip masked fields. | A supplied stale row revision, unknown tag, invalid enabled proxy or wrong vault key fails. Changing a credentialed destination requires a separate resource. Legacy clients without a revision receive a server-side read and comparison at commit. Detecting stale edits since the caller’s GET requires a supplied revision. |
| [Hub activation](../../../crates/monarr-indexers/src/app_sync.rs) | Startup and runtime controls use the same encrypted snapshot. A provider can match through explicit tag assignments or a matching egress group. Applications restrict search by tag and category when the caller supplies `applicationId`. | An empty eligible set returns zero candidates. A disabled or unknown application cannot dispatch. An older hub must reload after a second writer commits. Legacy SDK resources migrate on first load. Background consumers without application IDs retain their own selection rules. |
| [Proxy routing](../../../crates/monarr-indexers/src/lib.rs) | HTTP, HTTPS, SOCKS4 and SOCKS5 rules use host and port. The first eligible rule is applied to the configured provider client and download configuration. Explicit provider settings take precedence. | Shared rules cover eligible Torznab, Newznab and Unit3D adapters. Private tracker exclusions and direct-only settings remain. A failed required proxy cannot route directly. SOCKS transport and authenticated proxies still require independent qualification. |
| Provider definitions and quotas | Invalid [Cardigann YAML](../../../crates/monarr-indexers/src/cardigann.rs) no longer selects another adapter. Category matching narrows parent and child codes. Cardigann refuses unmapped categories before authentication, uses the first eligible path and checks the configured origin for login and each search page. Unsupported known ID schemes can fall back to text. Hydrated provider quotas retain the existing hourly reserve policy across hub reconstruction. | Backlog and cross-seed searches yield at the interactive reserve. RSS follows its existing quota policy. Full definition schema, multi-path merging, session renewal, retry accounting and per-provider certification remain open. A signed download URL used as a fallback ID can change on renewal. |
| [Search API](../../../crates/monarr-web/src/prowlarr_routes.rs) | GET accepts repeated or comma-separated `indexerIds` and `categories`. Search results group normalized NZB title and size separately from torrents, retaining individual choices. Each page reports total and failed provider IDs in response headers. | Unknown or ambiguous selectors and malformed categories fail. An outage across queried sources returns 503. The fetch window is 250 candidates per provider. Pages re-query providers and can change as their contents change. Saved searches, user visibility and the full Jackett filter grammar remain open. |
| [Downloads](../../../crates/monarr-indexers/src/torznab.rs) | A Prowlarr release reference resolves on the server against the credential, provider client and configuration revision. Verified torrent and NZB bodies determine the response type and filename. | Anonymous metadata carries no redeemable reference. Expiry after 15 minutes, cache eviction beyond 4,096 entries, restart or client replacement requires a new search. Torznab XML retains its API key gate. A token issued by the service also checks its provider client and active routing revision when the download takes its credential snapshot. |
| [Single and bulk grabs](../../../bin/monarr/src/runtime/control_prowlarr.rs) | The [daemon tests](../../../bin/monarr/src/runtime/tests/prowlarr_grab.rs) select a named or numeric target and check request, history and ownership effects. | [Standalone and catalog](#standalone-and-catalog-downloads) have different response and replay rules. Protected torrent providers require catalog review. Verify independent consumers before replacing a running service. |
| Application delivery | Explicit reconciliation covers Sonarr and Radarr v3 indexer inventory. The encrypted outbox stores the managed values, ownership marker, pending operation and confirmed remote ID. Changes target only owned entries. | Missing readback, changed managed fields, ambiguous ownership or a changed destination blocks automatic replay. Local configuration edits and startup never initiate application writes. The two pinned applications passed callback key rotation. Other field normalization and recovery from unconfirmed rejection need qualification. |

## Migration and checked resource edits

Use the same persistent vault as the daemon. One SQLite transaction seals the original `prowlarr_v1_compat_store` under `indexer.resources.legacy.v1`, remaps tag references, compiles the candidate and deletes the old key. A conflicting label receives a distinct name. The old record stays intact if validation or commit fails. Treat previous database backups and journals as sensitive. This migration cannot erase historical copies.

Migrated applications, proxies and SDK notification metadata start disabled. Recognized credentials are cleared in the working copy. Re-enter the fields identified by name on each row with `needsCredentials` before activation. Configure `allowWrites` separately. SDK callers need `ProwlarrCompatService::with_vault` for persistence. SDK notification metadata has no implied delivery and remains separate from the daemon’s notification channels.

GET a specific tag, application or proxy. Send its strong ETag in `If-Match` on PUT or DELETE. A numeric `revision` in the query or PUT body also works. Stale or conflicting values return 412. Require a supplied revision with `requireRevision=true` to receive 428 on omission. A write without a supplied value checks only the race between the compatibility handler’s read and the database commit.

## Changing search results between pages

The [search window](../../../crates/monarr-indexers/src/search_pages.rs) holds the most recent first-page provider results for up to 60 seconds. Subsequent offsets can reuse those results even if new releases arrive. The key includes the surface, effective query, scope, caller and routing revision. It stores a hash of the key material. A provider replacement under the same ID invalidates that client's window. The Prowlarr path groups results by [normalized identity](../../../crates/monarr-core/src/arr.rs) before selecting rows and issuing download tokens. Duplicate titles can still point to independent providers. Torznab preserves its date ordering and mints links only for the returned items.

Two [loopback cases](../../../crates/monarr-indexers/src/pagination_tests.rs) changed the underlying feed after offset zero. The second page required no new upstream request and downloaded the original generation from the other provider. Fresh searches, distinct callers or queries, a replaced client and a new routing revision obtained current data. An earlier reference could not grant access to another caller or a replacement client. The Prowlarr fixture retained two NZB choices and a torrent with the same title.

For a separate sequence of pages, choose a fresh `walkId` of 1–64 ASCII letters, digits, underscores or hyphens. Start at offset zero. Keep the ID, identity, credential transport, provider selection, application and query fixed while advancing the offset. Prowlarr and Torznab group simultaneous starts with the same ID into one provider request per indexer. Each response still gets fresh download references. The ID conveys no authority and stays out of provider queries. A missing, oversized, expired or replaced window cannot safely serve a later explicit page. Restart at offset zero with a new ID on HTTP 409. A malformed ID returns HTTP 400.

The hub holds up to 16 windows, each with at most 256 clients, 4,096 results and 2 MiB of serialized data. Eviction and daemon restarts clear state. Older clients without an ID can share an unfinished sequence until the last reader reaches the final page or the 60-second window expires. Identical retries and separate readers are indistinguishable for these clients. A missing window permits a fresh search and upstream results can change during a single request.

[Simultaneous searches](../../../crates/monarr-indexers/src/pagination_tests.rs) replayed the first page while the feed changed. Two IDs kept different releases for the same caller, and a repeated ID reused its own set. The fixture checked the download content and counted upstream calls. Replacement clients, changed credentials, a different application, discarded windows and a lost routing revision must never silently change the provider for an explicit continuation.

## Standalone and catalog downloads

Use authenticated `GET /prowlarr/api/v1/downloadclient` or `GET /prowlarr/api/v1/downloadclient/{id}`. Discovery projects registered, enabled write destinations and omits endpoints and credentials. IDs are positive integers derived from implementation and configured instance name. An ambiguous live ID fails closed. A string selects a Monarr instance by name, even if that name consists of digits. Refresh the list when renaming or changing a client.

Post a search result to `/prowlarr/api/v1/search`. The [reference controller](https://github.com/Prowlarr/Prowlarr/blob/5d73e40df1cb94bb92837ecc222bd66d640060e0/src/Prowlarr.Api.V1/Search/SearchController.cs#L50-L137) selects a cached release using the GUID and indexer. Monarr verifies the provider, revision and credential again. Caller-supplied download URLs, force flags and candidate documents have no authority.

| Request | Result |
|---|---|
| Standalone, with numeric `downloadClientId` or a Monarr name | Select one compatible backend. A changed torrent hash, invalid target or disallowed category prevents submission. A verified result carries the safe release fields and a receipt. |
| Standalone, missing or null client ID | Use the existing Usenet default or unique route, or torrent routing from the verified source. Protected trackers remain on the catalog path until standalone downloads can enforce their tracker ledger. |
| `catalogItemId` supplied | Require an explicit client. [Catalog review](../../../bin/monarr/src/runtime/control_media.rs) checks the requested `nodeIds` and uses the existing media policy. Invalid or null item IDs, orphan node selectors and conflicting spellings cannot fall back to a standalone add. |
| Array on `/search/bulk` | A standalone batch returns accepted releases and fails with 400 if none qualify. Explicit client selection remains binding per row in Monarr. Catalog batches keep their per-item status and receipt extension. Mixed batches are refused before submission. |

The [HTTP tests](../../../bin/monarr/src/runtime/tests/prowlarr_grab.rs) use the real daemon with loopback indexer, SABnzbd and qBittorrent doubles. A repeated confirmed SAB submission returned the original job. A subsequent partial bulk replay yielded that one result. Together they produced one remote add, one [history entry and counter increment](../../../crates/monarr-indexers/src/telemetry.rs) and no automatic catalog mapping. The qBittorrent client received only the cached magnet, with a single durable attempt. A mismatch with the advertised hash produced zero writes.

A downloader add and its history write are separate operations. If the response contains `historyRecorded: false`, keep the successful receipt and reconcile the durable job before retrying. Check actual download clients and independent API consumers separately. Client creation, credential edits and protected standalone grabs remain outside this read-only discovery contract.

## History by provider and date

The [v1 controller](https://github.com/Prowlarr/Prowlarr/blob/5d73e40df1cb94bb92837ecc222bd66d640060e0/src/Prowlarr.Api.V1/History/HistoryController.cs#L20-L72) defines three GET requests. The [Monarr routes](../../../crates/monarr-web/src/prowlarr_routes/history.rs) use the same live API key or bearer check as download client inspection. They accept no anonymous local request. Dates order events with a stable numeric tie breaker.

| Under `/prowlarr/api/v1` | Result and scope |
|---|---|
| `/history` | Page 1, ten rows and newest first by default. Only date sorting is supported. Pages are limited to 1,000 rows. Filter by `eventType`, `indexerIds`, `successful` and `downloadId` before counting and paging. |
| `/history/since` | Require an RFC 3339 `date`, inclusive and oldest first. An optional event type narrows the list. |
| `/history/indexer` | Require a positive numeric `indexerId`. Return newest first with optional `limit` and event type. Unknown IDs return an empty list. |

[Migration 0050](../../../crates/monarr-db/migrations/0050_indexer_history.sql) projects qualifying existing grab records and future inserts through a foreign key. The grab stays authoritative. Ageing out non-grab observations leaves the grab alone. The [telemetry writer](../../../crates/monarr-indexers/src/telemetry.rs) adds a query, RSS, probe or authentication observation in the same transaction as the health update. At most 10,000 observations are retained. A cache hit without a provider request adds no new query. Pre-upgrade counters cannot reconstruct events. The [reference UI](https://github.com/Prowlarr/Prowlarr/blob/5d73e40df1cb94bb92837ecc222bd66d640060e0/frontend/src/History/HistoryRow.js#L257-L340) reads camel-case values such as `grabTitle` and `elapsedTime`. The response omits provider URLs, request text, raw errors and suspect titles and IDs. It does not reproduce every [upstream data field](https://github.com/Prowlarr/Prowlarr/blob/5d73e40df1cb94bb92837ecc222bd66d640060e0/src/NzbDrone.Core/History/HistoryService.cs#L111-L223).

The [daemon test](../../../bin/monarr/src/runtime/tests/prowlarr_grab.rs) observed one search and one grab through all three views after the original SAB submission, a replay and a partially accepted bulk request. It checked anonymous refusal, ambiguous filters, exact totals, date inclusion, filtered identity and absence of secrets. The [hub test](../../../crates/monarr-indexers/src/app_sync.rs) exercised a historical provider with no live entry. It distinguished an authentication failure from an RSS result count and a connection check. [Database tests](../../../crates/monarr-db/src/indexer_history.rs) covered UTC conversion, ties, filtering beyond a noisy prefix, pruning, rollback, restart and parent deletion. Monarr keeps historical provider identity while the receipt exists. A removed provider grants no access to a new downloader. Independent consumer comparison remains open.

## Provider statistics and delivery

The [v1 statistics controller](https://github.com/Prowlarr/Prowlarr/blob/5d73e40df1cb94bb92837ecc222bd66d640060e0/src/Prowlarr.Api.V1/Indexers/IndexerStatsController.cs#L26-L70) intersects provider, protocol and tag filters. The [statistics service](https://github.com/Prowlarr/Prowlarr/blob/5d73e40df1cb94bb92837ecc222bd66d640060e0/src/NzbDrone.Core/IndexerStats/IndexerStatisticsService.cs#L25-L168) groups matching events and counts failures within each total. The [history repository](https://github.com/Prowlarr/Prowlarr/blob/5d73e40df1cb94bb92837ecc222bd66d640060e0/src/NzbDrone.Core/History/HistoryRepository.cs#L73-L80) includes both date boundaries.

Monarr previously returned its system-wide telemetry summary from `GET /prowlarr/api/v1/indexerstats`. The [route](../../../crates/monarr-web/src/prowlarr_routes.rs) now uses the current key, accepts comma-separated `indexers`, `tags` and `protocols`, and requires explicit time zones on optional RFC 3339 dates. Repeated keys, bad numbers, unsupported protocols and inverted ranges fail. The [hub](../../../crates/monarr-indexers/src/app_sync.rs) resolves active numeric IDs and tag labels together. An empty intersection returns three empty arrays. Historical records from a retired provider stay available through history alone. The internal SDK inventory retains idle rows.

[SQLite](../../../crates/monarr-db/src/indexer_history.rs) aggregates the retained history in one read. Search and RSS latency excludes zero and absent samples. A failed receipt increments both grabs and failed grabs. With no grab duration recorded, the average returns zero. External hosts and user agents are deliberately absent from the stored history. Non-authentication events use one empty key for each of these groups. The 10,000-observation limit still applies. The response cannot establish lifetime totals, per-caller attribution or measured grab latency.

The [daemon check](../../../bin/monarr/src/runtime/tests/prowlarr_grab.rs) saw one query and one grab after repeated submissions. Selecting the grab's timestamp as both bounds returned the grab alone. The [hub case](../../../crates/monarr-indexers/src/app_sync.rs) checked labels, numeric tags, protocol intersection, RSS and authentication failures, missing providers, zero timings and excluded idle providers. See the [external delivery trial](remote-queues.md#delivery-from-a-protected-feed) for the process and client boundary.

The public statistics response omits the internal provider key and redacts credentials in display URLs. The [download path](../../../crates/monarr-indexers/src/download.rs) rejects usernames and passwords embedded in either the initial URL or a redirect before constructing the HTTP request. A counted server saw no additional file request on either refused path. Use configured provider authentication for legitimate credentials.

## HTTPS to IPv6 literals

The [explicit proxy transport](../../../crates/monarr-indexers/src/proxy_ipv6.rs) keeps the bracketed authority in HTTP and uses the numeric address for origin certificate verification. It handles only proxied HTTPS GET requests to literal IPv6 targets on the shared indexer and download paths. Other requests keep the existing client. Unsupported SOCKS4 targets fail before connecting. No direct retry is permitted.

Two [loopback checks](../../../crates/monarr-indexers/src/proxy_tests/tunnels.rs) exercised HTTP CONNECT, TLS CONNECT and SOCKS5 with a temporary test root. They covered authenticated search and download, a missing IPv6 address in the certificate, refused host forms, blocked address ranges and no direct fallback. This leaves external proxy DNS policy, ambient proxies, challenge solvers, provider-specific POSTs and private networks open.

## Filtered Torznab

Use the existing Torznab gate with `/torznab/{selector}/api` or the Jackett-style suffix at `/torznab/api/v2.0/indexers/{selector}/results/torznab/api`. Exact provider IDs take precedence over filters. Supported selectors include `all`, `tag:series`, `type:public`, `type:private` and `type:semi-public`. Join tests with `+` and prefix a test with `!` to exclude matches. Unknown tags, unsupported tests and empty intersections fail closed. Providers without declared privacy never satisfy a privacy filter. The gate uses the same selected providers for capabilities and result queries. Cached generic RSS results require the original provider client. Independent Jackett client qualification remains open.

## Exercise the write boundary

Use only a disposable destination. Configure an application with `implementation`, `syncLevel`, numeric tags and the fields `baseUrl`, `apiKey`, `prowlarrUrl` and optionally `syncCategories`. Enable the Torznab callback with a dedicated key. The callback URL points to the Monarr base. Disabled applications make no calls.

An authenticated POST to `/prowlarr/api/v1/applications/{id}/sync` with an empty object reads inventory and returns the global revision, proposed changes and a `planId` bound to the effective managed settings and ownership ledger. Applying requires the application's explicit `allowWrites` field, the returned revision and plan ID, `dryRun` set to false and `confirm` set to true. Removing managed entries also requires `approveRemoval`. An `addOnly` application retains existing rows. `addRemove` can remove rows with approval. Only `fullSync` updates managed values on an existing remote entry. The local write lock applies to live actions.

Do not infer a failed remote mutation from a missing response. The next authorized reconciliation reads the destination first. An observed entry matching the persisted marker, known remote ID and intended values can complete a pending create or update. Confirm deletion by observing both the ID and marker absent. A readback-only recovery can finish without resending the old plan. If evidence remains ambiguous, preserve the ledger and inspect the destination. Each operation is independently durable. The initial preflight validates every managed row. A later outage can still stop a multi-entry run after earlier operations. Preview the residual changes again. The local application cannot be deleted while it has managed rows or pending effects.

### Callback key changes

[Application sync](../../../crates/monarr-indexers/src/app_sync.rs) binds the preview and encrypted delivery record to a vault-derived version of the Torznab callback key. A version change or a legacy record with no version needs a fresh full sync preview. A changed key updates the same indexer ID and assigns a new ownership marker in its name. This distinguishes an accepted update from a stale row when the application masks its key. The marker alone cannot detect an independent edit to a masked credential on the remote application.

The local fixture returned a masked key on every read. Changing only the callback key invalidated the previous plan. The updated fixture rejected a stale readback, then recognized the expected ID and new marker without a second PUT. The category edit and removal remained independently recoverable.

## Imported policy and delayed RSS

[Recyclarr preview](../../../crates/monarr-arr/src/policy/recyclarr.rs) reports unresolved templates or local includes. A live import with unresolved warnings fails. The [revision guard](../../../crates/monarr-scoring/src/policy_revisions.rs) hashes the normalized configuration without its update timestamp. A preview grants no ownership. Identical live input can adopt a matching legacy row. Conflicting edits and duplicate normalized instance IDs abort the transaction. A forced interruption while writing the second configuration leaves both absent.

Before fetching a policy, Monarr snapshots quality profiles, custom formats, size definitions, naming and source configuration for that media kind. An applied snapshot mismatch forces refresh. [The apply transaction](../../../crates/monarr-scoring/src/trash_sync.rs) compares the same scope and checks previously managed profile hashes before changing rows. It records new fingerprints at commit. The loopback TRaSH fixture also edits an applied format score from 500 to 781. A forced refresh must reject the conflict and leave 781 in the live profile. The loopback server also committed edits to 779, 780 and 781 after accepting a tree request and before replying. A live HTTP 304, a forced preview and a forced apply each rejected the stale snapshot and preserved the new local value. A later refresh still refused to overwrite the local edit.

[Pending RSS state](../../../crates/monarr-media/src/pending_releases.rs) retains minimum-age candidates with publication time, source configuration, catalog target, nodes, due time and a 24-hour reference lifetime. Each media kind has a 512-row and 4 MiB bound. The daemon supplies the persistent vault. The next cycle merges a held candidate only after observing a successful query against the same enabled source configuration. An outage defers reconsideration within the lifetime. A source change invalidates the old reference. Preview leaves stored bytes unchanged. Current disk, queue, tags and policy participate in the new decision.

The [movie fixture](../../../crates/monarr-media/src/domain_automation.rs) holds a ten-minute-old 720p release under a 60-minute delay, reopens SQLite and changes the delay to five minutes. Preview prefers the new 1080p release. The two branches either keep the higher-ranked candidate or remove it before the live cycle. Exactly one transfer should result in each branch. A second scenario keeps the 60-minute policy fixed, removes the release from the live feed and advances the encrypted candidate timestamps by one hour. Competing cycles before eligibility sent nothing. After eligibility exactly one submitted the held candidate. The transfer, receipt, durable marker and binding agreed. Preview left the encrypted record unchanged. These cases exercise a single manager and a simulated passage of time. The [TV fixture](../../../crates/monarr-media/src/tv_automation.rs) binds a single episode, reopens SQLite through an outage and checks a forced expiry and credential rotation. Restoring an old key cannot revive a discarded reference. The season fixture reopens the same vault, changes one episode at a time and launches competing RSS cycles. A valid pack must cover the entire contiguous known season, with no unrequested, held, already reserved, unmonitored or cutoff-satisfied episode. Partial titles and gapped catalogs cannot claim an entire season. A better eligible single episode can still win. The checks compare actual binding IDs with preview and require one submission across both cycles when eligible. This does not prove that an upstream catalog has supplied the final episode of a season.

### Configarr and Profilarr profile imports

Use the authenticated `POST /api/v1/policy/import` endpoint with a versioned, single-instance document. The default is preview. The following [Configarr](https://configarr.de/docs/configuration/config-file/) example supplies the complete referenced template alongside the document. The [upstream quality transformation](https://github.com/raydak-labs/configarr/blob/ba759ec4f99a09f92cfa08e2bdec4aa13a2aeeb9/src/qualityProfiles/qualityProfileQualities.ts) puts higher priority entries first in the configuration. Monarr reverses the list for its evaluator even if two entries share a resolution.

```json
{
  "source": "configarr",
  "application": "sonarr",
  "instance": "shows",
  "revision": "v1",
  "document": "sonarr:\n  shows:\n    include: [{template: shows-quality}]",
  "templates": {
    "shows-quality": "quality_profiles:\n  - name: Series\n    upgrade: {allowed: true, until_quality: WEBDL-1080p}\n    qualities: [{name: WEBDL-1080p}, {name: HDTV-1080p}]"
  }
}
```

For Profilarr supply `source` as `profilarr`, select `radarr` or `sonarr` and use a JSON object for `document`. Use the resolved [PcdQualityProfile model for that application](https://github.com/Dictionarry-Hub/profilarr/blob/f0064576e2ab34433d28cda2d7f38dba42863cc6/src/lib/server/sync/qualityProfiles/transformer.ts#L25-L57). The [test example](../../../crates/monarr-arr/src/policy/bundle_tests.rs) includes a group, one single quality, a language and a score. Resolve [database operations](https://github.com/Dictionarry-Hub/schema/blob/main/docs/structure.md) outside Monarr. No database or SQL is accepted.

The [adapters](../../../crates/monarr-arr/src/policy/bundle.rs) accept a maximum 256 KiB body and 32 profiles per request. The Configarr subset handles supplied template names, quality lists and groups, upgrades, reset policy, minimum scores and custom format assignments by TRaSH ID. A selected application can use a simple movie language. Omit endpoint and credential fields. They have no role in this path. Bundle YAML containing both literal `&` and `*` is rejected before parsing to prevent credential aliases. Use Unicode escapes in double-quoted YAML scalars if both symbols are needed. Filesystem paths, remote includes, recursive includes, deletion policies and unsupported options fail closed.

Review each `before`, `after` and `problems` value. Check `ready` and `would_reassign_profile`. If approved, repeat the same request with `dry_run` set to `false` and the returned `plan_id`. The [transaction](../../../crates/monarr-scoring/src/profile_bundle.rs) verifies the normalized request, source revision, affected rules, ownership receipts and profile bindings again. Missing, invalid or ambiguous formats, manual edits, another owner's profile, overflow and implicit capture of a named preset or an existing numeric selector stop the whole batch. Identical re-preview and application write zero profiles. A change to an existing managed profile can affect items already assigned to that profile. Review the diff before applying. Revert by previewing the last approved bundle against current state. Removing an entry from a bundle never deletes a local row.

Local checks used the actual SQLite tables and scoring engine. They cover reopens, rejection after format changes, ordering inside and between groups, explicit zero for unlisted formats, and preservation of an omitted Configarr upgrade increment. They do not qualify arbitrary upstream releases. Independent exporter comparisons, template merging across sources, advanced language rules, quality definitions, size and naming policies, and managed deletion remain open.

## Focused checks

Use the existing shared Cargo target. Run the applicable filters together for the selected feature profile.

```sh
cargo test --locked -p monarr-db -p monarr-indexers -p monarr-web -p monarr-arr -p monarr-media -p monarr -- prowlarr torznab_ cardigann_ fanout_search_ search_applies_limit_per_indexer persistent_hourly_quota recyclarr trash_guides_sync movie_rss_delay tv_rss_delay tv_rss_sync_cycle
```

| Fixture | Evidence to inspect |
|---|---|
| `prowlarr_encrypted_resources_survive_restart_and_reject_stale_references` | File-backed SQLite reopen, masked no-op, invalid compilation rollback and stale row rejection |
| `prowlarr_legacy_migration_rollback_reentry_and_conflicts` | Forced rollback, sealed original, tag collision, credential re-entry, reopened database and stale deletion |
| `prowlarr_checked_resource_edits_and_legacy_clients` | ETag, malformed and stale conditions, required preconditions, old clients and rotated authorization |
| `prowlarr_only_one_hub_reserves_an_application_effect` | Two callers on the exclusive SQLite actor compete for one pending effect. Reopen the file, verify the winner and reject stale claims and local deletion. |
| `prowlarr_encrypted_routing_restart_and_ambiguous_create` | Two applications and three providers, tag and category narrowing, failed proxy, expired reference, verified NZB bytes, stale writer and persisted reserve. Recover one POST, two PUTs for rotated credentials and category changes, and one DELETE after lost responses and failed readbacks. Refuse drift, preserve unmanaged priority and leave the unrelated row intact. |
| `cardigann_adapter_performs_form_login_search_and_pagination` | Unmapped category skips login. Mapped requests use the intended path, retain the session across two pages, repeat stable IDs and stop before contacting a second origin. |
| `torznab_jackett_filters_keep_provider_and_download_scope` | Narrow capabilities, reject empty selectors and unknown tags, avoid mismatched category traffic, and invalidate old tokens and cached results when a provider changes |
| `parity_03_04_prowlarr_torznab_and_recyclarr_409_conflict` | The Jackett-style suffix passes the selector through the existing Torznab API key gate |
| `prowlarr_scoped_search_paging_and_bulk_grab` | Two pages, duplicate NZBs, a torrent, a failed provider, excluded forged fields, per-item acceptance and expiry, and denial of anonymous submission |
| `prowlarr_reloaded_key_controls_references_and_sync` | Rotated credentials issue references. Removing the live key revokes the boot and rotated keys for grab and application delivery. |
| `prowlarr_masked_update_cannot_redirect_private_credentials` | Redacted application and proxy updates cannot repoint the stored credential to a different host, port or callback |
| [`prowlarr_grab_binds_one_selected_sab_queue`](../../../bin/monarr/src/runtime/tests/prowlarr_grab.rs) | The real daemon selects a non-default simulated SAB queue. Verify protocol rejection, forged URL exclusion, version, queue and history preflight, one multipart upload, matching marker, remote ID, catalog node binding and replay rejection. |
| `retention_and_prowlarr_runtime_respect_preview_and_write_lock` | Runtime mutation gate blocks resource creation until unlocked |
| `torznab_download_uses_verified_protocol_for_missing_or_wrong_headers` | Local payload classification and invalid document rejection |
| `recyclarr_import_is_atomic_idempotent_and_preserves_edits` | Unsupported template, forced transaction abort, identical reapply and protection of a locally changed score |
| `trash_guides_sync_dry_run_apply_304_and_scoped_prune_work` | Dry-run diff, managed pruning, preserved user format, quality definitions, unchanged remote ETag and forced refresh after a local edit |
| `movie_rss_delay_survives_reopen_and_rechecks_current_policy_and_feed` | Two reopen branches with one winner each and unchanged preview state |
| `tv_rss_delay_survives_outage_but_expires_and_rejects_rotated_credentials` | A held episode survives an outage. Rotated credentials and expired references suppress submission after reopen. |
| `tv_rss_sync_cycle_respects_dry_run_and_canary_scope` | TV preview and canary eligibility controls |

## Rollback

Disable application writes and pause submissions. Preserve the encrypted resource snapshot, matching vault, delivery ledger, delayed RSS rows, policy fingerprints and transfer bindings together. Resolve pending operations against remote inventory before compensating any confirmed changes. Restore a validated provider revision and verify eligibility and proxy reachability. Reissue searches after restarting the hub. Keep legacy services available for unqualified workflows. Do not delete remote rows or retry a create solely from an HTTP status.
