# Phase 03 · Indexers, application sync and release policy

[Phase index](README.md#delivery-sequence) · [Remaining work](#remaining-work) · [Recorded checks](#recorded-checks) · [December evidence](evidence/p03-candidate-2026-12-13.md)

**Can an operator explain why this exact release won and reproduce the decision with the same policy and provider limits?**

Requires [02 durable jobs](02-durable-jobs.md) and [01 safety](01-safety.md) · Supplies [07 TV and movies](07-tv-and-movies.md) and [08 compatibility](08-requests-and-compatibility.md)

Every consumer must see the same eligible providers and release decision for the same actor, intent, target, time, catalog state and policy revision. An operator must be able to explain why a result was excluded, delayed, selected or delivered after restarting the daemon.

## Execution sequence

[Delivery plan](DELIVERY.md) · [Roadmap](../ROADMAP.md#first-library-acceptance) · [Audit](CONSOLIDATION_AUDIT.md#what-was-measured)

Start with P00's pinned consumer versions and P01–02's permission and reservation checks. R10 records the exact fixtures and candidate. A stale routing decision can disclose a credential or spend quota on a forbidden provider. Keep all writes in disposable instances.

**Next check.** After P07, trace every live indexer source through discovery, credential lookup, refresh and download. Remove dependencies on an online indexer manager.

## Remaining work

1. **P03-A · Detach configuration.** Inventory [source fetches](../../crates/monarr-indexers/src/lib.rs), [protected downloads](../../crates/monarr-indexers/src/download.rs), [CLI credential import](../../bin/monarr/src/main.rs), runtime settings, transition output and [examples](../../monarr.example.toml). Replace live Prowlarr ingestion with reviewed, inactive configuration import and direct provider setup. Reject legacy destinations before credential lookup. Prove no replay on restart, rotation or redirect.
2. **P03-B · Replace the search path.** Use direct Torznab, Newznab and provider-specific definitions. Rebuild the earlier changing-feed and grouped-result cases without Prowlarr, Jackett or NZBHydra2 in the path. Compare capabilities, categories, paging, deduplication, timeouts, quotas, protected delivery and provenance. Retain every unsupported provider definition in the gap list.
3. **P03-C · Keep useful inbound behavior.** Reconcile local application profiles, tags and ownership by revision. Check stale readback, partial edits and replay. Exercise [Prowlarr routes](../../crates/monarr-web/src/prowlarr_routes.rs), including discovery and proxy aliases. Old Sonarr and Radarr targets must stay silent. Scheduled application sync cannot recreate them.
4. **P03-D · Match decisions.** Import pinned Recyclarr, Profilarr, Configarr and TRaSH policy inputs. Test conflicts, ties, cutoffs, optional delays and competing dispatch. Compare interactive, RSS and scheduled winners, then change a rule between preview and submission and require revalidation.

**Exit.** [Scope](../../scripts/verify_indexer_scope.py) and [delivery](../../scripts/verify_prowlarr_delivery.py) checks must use observed direct requests and a silent predecessor recorder. Recheck the P07 decisions touched by routing. Hold an unknown mapping and restore the last reviewed native policy on any difference.

### Recorded checks

| Task | Recorded evidence · 12–13 Dec 2026 | Action | Exit proof |
|---|---|---|---|
| P03-A | **[Scoped pass](evidence/execution-2026-12-12.md#independent-clients-on-13-december)** · Proxy enforcement, stale download and sync references, key rotation and restart passed across two isolated providers. | Reuse [indexer resources](../../crates/monarr-db/src/indexer_resources.rs) and the vault. Remove a proxy tag, rotate a callback key and change an application while an old search and download reference remain open. | After reopening, stale references and plans cause zero requests to the old endpoint. A required proxy outage produces zero direct connections. Neither origin sees proxy credentials. |
| P03-B | **[Scoped pass](evidence/execution-2026-12-12.md#independent-indexer-comparisons-on-13-december)** · Two providers passed independent Jackett, Prowlarr and NZBHydra2 trials. Monarr preserved six deliveries as another walk grew to eight. Ranking differences and upstream counts are recorded. | Compare the [Torznab service](../../crates/monarr-indexers/src/torznab.rs) and [page snapshots](../../crates/monarr-indexers/src/search_pages.rs) against pinned Jackett, Prowlarr and NZBHydra2 responses. Include `/{id}/api` and `/{id}/download` outside the versioned matrix. Change results between overlapping walks. | Record provider IDs, ordered results, totals and quota use per consumer. No missing or repeated release within a walk. Empty scope cannot broaden the search. Verify attachment bytes and errors independently. |
| P03-C | **[Scoped pass](evidence/delivery-2026-12-12.md#approval-and-release-policy)** · Earlier lost-reply fixtures preserved local edits and avoided duplicate writes. Those comparisons predate retirement. | Exercise [application reconciliation](../../crates/monarr-indexers/src/app_sync.rs) against local profiles. Lose the response to a change, preserve an operator edit on recovery and prove no external call to retired targets. | Readback finds one owned resource or a recorded hold. Preserve local edits and unrelated resources. Replaying an applied plan sends zero writes. |
| P03-D | **[Scoped pass](evidence/execution-2026-12-12.md#delayed-decisions-and-receipts)** · A revised TV pack and competing film editions matched interactive review after delay and restart. Two dispatches produced one winning receipt. Counts distinguished the failed film attempt. | Feed one episode pack and competing film editions through imported profiles, RSS and interactive search. Alter the score during a delayed release and restart [pending evaluation](../../crates/monarr-media/src/pending_releases.rs). | Compare the exact decision, policy revision and exclusions. Two competing dispatches produce one P02 reservation. Match history and statistics to the receipt without revealing titles or credentials in statistics. |

Use earlier app comparisons as historical expected outputs. Freeze dispatch on divergence, reconcile uncertain effects and restore the last reviewed local policy. Recheck the affected P07 scenarios before accepting new routing.

## Current boundary

[Runtime controls](../../bin/monarr/src/runtime/control.rs) connect the Prowlarr routes to live routing, encrypted configuration and catalog-bound submission. The [independent checks](evidence/indexer-routing.md#independent-application-checks) exercised indexer sync and [callback key rotation](evidence/indexer-routing.md#callback-key-rotation) against Sonarr 4.0.20.3014 and Radarr 6.4.4.10685. Both refused stale plans and retained the same indexer ID. Other consumer versions, provider-specific definitions and the complete policy import surface remain open at [cutover](18-cutover.md).

The [three history reads](evidence/indexer-routing.md#history-by-provider-and-date) use persisted grab receipts and bounded observations, including history from providers no longer configured. Tests cover the daemon response, selection and replay, migration and filtering. Compare real consumers and redacted fields before claiming equivalence.

[Statistics](evidence/indexer-routing.md#provider-statistics-and-delivery) now aggregate the same retained events as history. The tagged routing checks include [HTTPS to IPv6 literals](evidence/indexer-routing.md#https-to-ipv6-literals) on explicitly configured tunnels.

### 03.1 · Give configuration one owner

[SQLite resources](../../crates/monarr-db/src/indexer_resources.rs) track tags, applications, proxies and revisions under the existing vault. The [hub](../../crates/monarr-indexers/src/app_sync.rs) compiles the private snapshot before commit and publishes it under the live provider lock. [Startup](../../bin/monarr/src/runtime/bootstrap.rs) rebuilds the projection. PUT and DELETE compare the expected row revision inside the transaction. GET masks provider fields and returns an ETag. Existing clients may omit the revision, in which case Monarr reads it immediately before writing. Clients editing an older copy should send the ETag with `If-Match`. Credentialed destinations cannot be repointed. Numeric compatibility IDs derive from provider identifiers. Ambiguous matches fail.

Startup migrates the legacy SDK store into disabled resources with remapped references and a sealed copy of the source. `needsCredentials` flags required re-entry. A separate revision marker invalidates stale Prowlarr queries, release references and filtered Torznab calls across hubs. Full revision history, stable mappings across provider renames and independent validation of migrated installations remain open.

### 03.2 · Establish provider and search contracts

The [consolidation batch](CONSOLIDATION_AUDIT.md#local-verification-and-handoff) passed three Jackett selector checks, an empty-selector refusal and six proxy checks. Next compare live filter health, language, privacy, rate limiting and test outcomes across provider replacement. Include Prowlarr’s two indexer-specific paths outside the versioned matrix.

The [indexer hub](../../crates/monarr-indexers/src/lib.rs) rejects invalid Cardigann YAML and preserves an existing working provider on invalid override. Fan-out applies capability, category, identifier and intent constraints. XML GUIDs and [Cardigann release identifiers](../../crates/monarr-indexers/src/cardigann.rs) become source-scoped digests. Explicit categories with no native mapping stop before login. Cardigann search pages must retain the configured origin. [Search](../../crates/monarr-web/src/prowlarr_routes.rs) supports selected providers, typed IDs, deterministic grouping before paging and separate empty, partial and unavailable outcomes.

Validate licensed definitions and custom overrides against [Prowlarr's versioned schemas](https://github.com/Prowlarr/Indexers#readme). Pin revisions and checksums. Exercise authentication, cookie renewal, category translation, malformed feeds, date parsing and native pagination. The [Jackett filter](https://github.com/Jackett/Jackett#filter-indexers) subset covers tags and privacy types through the Torznab gate. Qualify language, provider test state and additional combinations. Complete [NZBHydra2](https://github.com/theotherp/nzbhydra2#readme) ID conversion, user visibility, saved searches, history and statistics. Record provider-specific omissions in the [inventory](evidence/workflows.csv).

### 03.3 · Reconcile applications and proxies

The [application dispatcher](../../crates/monarr-indexers/src/app_sync.rs) narrows queries by application tags and categories. Selected proxy rules feed eligible clients used for testing, search and downloads. Sonarr and Radarr reconciliation requires an explicit request. A preview reads inventory. Applying a change requires the current revision and plan ID, confirmation, an enabled writer and a dedicated Torznab credential. Preflight checks all managed rows for remote edits before the first mutation. Removal also requires approval. An encrypted per-application ledger records the intended managed values before dispatch and confirms the remote ID by readback. An ambiguous effect stays pending. Local deletion waits for ownership and pending operations to clear.

Qualify [Prowlarr application and proxy rules](https://github.com/Servarr/Wiki/blob/master/prowlarr/settings.md#applications) with independent callers of Monarr and local profile fixtures. Include add/remove, full update, rejected writes, remote edits, key rotation, a matching authenticated proxy and a provider requiring direct transport. Move remaining internal consumers onto the same selectors and verify per-provider isolation.

### 03.4 · Complete search delivery

The [Torznab service](../../crates/monarr-indexers/src/torznab.rs) validates categories, returns XML errors on complete outage and classifies NZB and torrent attachments from verified bytes. Prowlarr single and bulk grabs use short-lived references bound to the live credential, provider client and configuration revision. [Catalog and standalone grabs](evidence/indexer-routing.md#standalone-and-catalog-downloads) now share the configured download clients and durable submission controls. With a catalog target, the [media reviewer](../../bin/monarr/src/runtime/control_media.rs) still checks quality and episode selection. Standalone downloads have no automatic import target. Local daemon tests cover numeric client IDs, default routing, bulk selection and a changed torrent hash.

Qualify the remaining [Prowlarr grab contract](https://github.com/Prowlarr/Prowlarr/blob/5d73e40df1cb94bb92837ecc222bd66d640060e0/src/Prowlarr.Api.V1/Search/SearchController.cs#L50-L137) with independent clients and real provider policies. The [changing-feed tests](evidence/indexer-routing.md#changing-search-results-between-pages) passed on both routes. Optional `walkId` supports overlapping page sequences. Check independent consumers, failure reporting and per-item history across upgrades. Measure quota accounting for retries, redirects, cross-seed and announce traffic. Local reserve checks cover hydrated providers and the existing backlog policy.

### 03.5 · Version profiles and decisions

[Configarr and Profilarr imports](evidence/indexer-routing.md#configarr-and-profilarr-profile-imports) now preview and apply supported snapshots to canonical profiles. Tests cover rejected edits, changed formats, selector reassignment, credential aliases and stable scores after restart. Preserve the activation guard while qualifying source versions and extending the input subsets.

The [Recyclarr importer](../../crates/monarr-arr/src/policy/recyclarr.rs) blocks unresolved previews from activation. [Revision guards](../../crates/monarr-scoring/src/policy_revisions.rs) compare normalized inputs, local ownership and the policy rows read before a fetch. [Atomic application](../../crates/monarr-scoring/src/trash_sync.rs) verifies the snapshot again and commits the applied fingerprints with the policy. Qualify concurrent edits, explicit managed-prune authorization, approved include bundles and adapters for [Recyclarr](https://recyclarr.dev/guide/features/), [TRaSH profile IDs](https://github.com/TRaSH-Guides/Guides/blob/master/docs/json/radarr/quality-profiles/hd-bluray-web.json), [Profilarr and Dictionarry](https://github.com/Dictionarry-Hub/profilarr#readme) and [Configarr](https://github.com/raydak-labs/configarr#readme).

[TV](../../crates/monarr-media/src/tv_automation.rs) and [movie](../../crates/monarr-media/src/domain_automation.rs) RSS now use RSS intent. [Delayed candidates](../../crates/monarr-media/src/pending_releases.rs) survive a feed change under the persistent vault and return to the [current evaluator](../../crates/monarr-scoring/src/decision.rs). Recheck the [pending release contract](https://github.com/Sonarr/Sonarr/blob/develop/src/NzbDrone.Core/Download/Pending/PendingReleaseService.cs#L579-L584) against independent services. Local TV cases now cover competing cycles, packs, held requests, an outage, credential rotation and forced reference expiry.

## Local acceptance and reversal

| Case | Scope of local evidence | Remaining qualification |
|---|---|---|
| Tagged applications | Scoped searches, stale projections, HTTP and TLS CONNECT, SOCKS4 and SOCKS5, revoked and unavailable routes, lost POST, PUT and DELETE replies, failed readback, recovery and drift refusal | Further versions, remote drift, independent proxy DNS policy, provider-specific methods and live definitions |
| Duplicate NZBs and distinct torrent | Overlapping queries, independent page sequences, changing feeds, partial failure and expired references | Independent clients, multi-process reads and per-item history |
| Delayed movie | Reopen SQLite, change delay, preview a better release. With fixed delay and simulated aging, competing cycles submit once | Real-time expiry, independent daemons and feeds |
| Delayed TV episode or season | Reopen through an outage, check all wanted episodes, serialize competing cycles, keep pending or held ownership | Independent feeds, unusual episode numbering and incomplete upstream catalogs |
| Policy revision | Interrupted multi-config import rolls back. Identical import yields an empty diff. Local score edits survive. | Validate schema coverage and upstream drift per source |

**Rollback.** Pause outbound sync and dispatch. Reconcile remote effects before compensating managed changes. Restore compatible SQLite and vault snapshots together, preserve outstanding transfer ownership and re-preview the policy. Follow the [focused checks](evidence/indexer-routing.md) and record unresolved cases in the [API matrix](evidence/API-matrix.csv).
