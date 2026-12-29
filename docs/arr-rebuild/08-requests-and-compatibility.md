# Phase 08 · Requests, moderation and compatibility

[Phase index](README.md#delivery-sequence) · [Remaining work](#remaining-work) · [Recorded checks](#recorded-checks) · [December evidence](evidence/p08-candidate-2026-12-13.md)

**Does the person who made a request see exactly the approved edition, including after access changes?**

Requires [07 TV and movies](07-tv-and-movies.md) for fulfillment · Begin contract capture after [00 scope](00-scope-and-evidence.md) and permission fixtures after [01 safety](01-safety.md)

A request has a verified actor, explicit targets, an auditable moderation decision and independently verifiable availability. Replaying an approval must never spend quota or send a download twice. Every advertised compatibility operation must produce its documented effects and errors.

## Execution sequence

[Delivery plan](DELIVERY.md) · [Approval recovery](evidence/delivery-2026-12-12.md#recovery-and-approval-interruption) · [Consumer observations](evidence/delivery-2026-12-12.md#real-consumer-checks)

The approval trial interrupted provisioning before the receipt returned. Keep those local reservation checks when testing actual remote clients. Require P07 publication before accepting fulfillment. Keep permission migration separate from granting live access.

**Next check.** Follow one real requester identity from sign-in to verified playback and subsequent file loss. Qualify incoming protocol subsets separately.

## Remaining work

1. **P08-A and P08-C · Identity and migration.** Replay detached Overseerr, Jellyseerr and Ombi inputs twice. Keep equal names on different servers, moderators, decisions, quotas and notification preferences separate. Withhold ambiguous mappings and never import an active grant implicitly. Test sign-in, expiration, revocation and cross-library access through the [session trial](../../scripts/verify_request_session.py).
2. **P08-B · One approval.** Race two users for the last slot, withdraw a grant between approval and dispatch, and lose the response after actual acceptance. Reconcile one permitted provision and charge from the durable intent. A rejected or superseded request cannot publish.
3. **P08-D · Real availability.** Request nonadjacent seasons and two film qualities. Interrupt P07 publication, restore and later remove one verified file. Reconcile the exact affected request, progress, delivery receipts and player visibility. Unrequested seasons and other users must stay unchanged.
4. **P08-E · Independent consumers.** Complete the [Seerr groups](evidence/status-2026-12-13.md#operation-groups) against the [router](../../crates/monarr-web/src/seerr_compat.rs). Exercise discovery, search, moderation, issues, comments, request lists, alerts, user management and configuration. Compare the same state via the browser, mobile or bot caller and authenticated API. Verify numeric IDs and privacy after delete and re-add.
5. **P08-F · Incoming downloads.** Record exact [SABnzbd and NZBGet command support](../../crates/monarr-web/src/usenet_compat.rs) per version and role. Start with [client replay](../../scripts/verify_queue_consumers.py), ordinary uploads and queue/history reads with peer extensions off. Include expired credentials, lost acknowledgement, unsupported transport and restart. Test verified peer handoff independently. Never relax credential handling just to satisfy a legacy probe.

**Exit.** Compare one user-visible request, one approval, one fulfillment per verified target and one notification per intended transition. Preserve outstanding reservations on an uncertain outcome. A native pass cannot clear an unverified client.

### Recorded checks

| Task | Recorded evidence · 12–13 Dec 2026 | Action | Exit proof |
|---|---|---|---|
| P08-A | **[Scoped pass](evidence/execution-2026-12-12.md#request-identities-and-legacy-staging)** · The last quota slot admitted one request. Equal display names on two simulated Plex servers kept separate sessions, permissions and requests. | Resolve the authenticated principal through [Seerr sessions](../../crates/monarr-arr/src/ops/seerr/auth.rs). In `submit_user_request` and labeled submission, reserve the request, target, idempotency key and quota through the database actor. | Two distinct submissions race for one remaining slot. Exactly one wins. Replaying its key returns the same ID. Equal display names on different servers cannot share permissions. |
| P08-B | **[Scoped pass](evidence/delivery-2026-12-12.md#recovery-and-approval-interruption)** · Interruption after acceptance left one job, provisioning call, quota charge and receipt. Revocation blocked dispatch. | Verify that [approval and auto-approval](../../crates/monarr-arr/src/ops/seerr.rs) commit the expected revision, audit and P02 effect before calling [provision_rich_request](../../bin/monarr/src/runtime/adapters.rs). | Interrupt after provisioning and before its receipt. Reconcile one job and one charge. Revoking permission before dispatch prevents it. An ambiguous reply cannot trigger a second grab. |
| P08-C | **[Scoped pass](evidence/execution-2026-12-12.md#request-identities-and-legacy-staging)** · Separate Overseerr, Jellyseerr and Ombi fixtures retained decisions, owner scope and quotas on repeat staging. Unresolved identities received no grants. | In parallel, preview Overseerr and Jellyseerr separately using source-qualified IDs. Preserve unmapped records for review. Stage Ombi rules independently. | Import each legacy fixture twice. Counts by moderator decision, quota window and owner stay equal. Unresolved accounts receive zero grants. Defer music fulfillment to P10. |
| P08-D | **[Scoped pass](evidence/execution-2026-12-12.md#request-delivery-and-sports-publication)** · Approved seasons one and three advanced only on verified files. Two loopback channels received each transition once. Reopening and loss left pending and declined requests unchanged. | Reuse P07 coverage in `reconcile_availability` and P02 delivery for approved seasons and quality variants. Exercise watchlist input and library refresh as separate directions. | Request seasons 1 and 3. Block one episode, restart and lose a file. Only verified targets advance. Pending and declined requests stay unchanged. Each transition has one delivery per recipient and channel. |
| P08-E | **[Scoped pass](evidence/execution-2026-12-12.md#numeric-requests-and-independent-client-replay)** · The pinned requester paged numeric IDs, declined and re-added a title, then read both records after key rotation. Default and session IDs stayed stable. | Preserve the [created-request identity check](../../crates/monarr-web/src/seerr_compat.rs). Replay a pinned requester and mobile or bot client. | Unmappable responses fail. IDs, pagination and queue actions agree after re-add. Compare readback after restart and a permission change. |
| P08-F | **[Partial](evidence/execution-2026-12-12.md#independent-nzbget-upload-and-delivery)** · Paired upload and export passed for SABnzbd 5.1.3 and the NZBGet 26.3 application format. Evidence for consumer protocols remains partial and separately scoped, and is optional for native acceptance. | Exercise Monarr's inbound R04 endpoints with peer extensions off, repeating each supported upload with one stale grant and one lost acknowledgement. Optional reference-server checks stay separate from native acceptance. | Record SABnzbd and NZBGet inbound compatibility separately. Match supported field types, visible IDs and verified export. Query credentials stay refused. Peer proof cannot close these rows. |

Pause approvals and preserve open reservations on discrepancy. Keep inbound compatibility endpoints served by Monarr without retaining external legacy servers or making live writer changes.

## Starting evidence

[Seerr](https://github.com/seerr-team/seerr#readme) is the primary reference for discovery, server identities, user import and management, requests and library scans. [Overseerr's migration notice](https://github.com/sct/overseerr#readme) identifies the merged Overseerr and Jellyseerr lineage. Keep both as versioned migration and consumer fixtures. Track [Ombi](https://github.com/Ombi-app/Ombi#readme) separately for approval rules, service routing, notifications and user-facing request history. Its music requests require the [music domain](10-music.md) before fulfillment can pass.

Monarr has [session and invitation support](../../crates/monarr-arr/src/ops/seerr/auth.rs), [native moderation](../../crates/monarr-web/src/lib.rs) and a narrower [Seerr router](../../crates/monarr-web/src/seerr_compat.rs). [Reconciliation](../../crates/monarr-arr/src/ops/seerr.rs) checks file identity, requested quality and TV nodes. Earlier local fixtures preserved pending and declined rows through replay and invalidated availability after file loss. Repeat the scoped approval and quota checks with independent server identities and actual provisioning clients.

## Delivery sequence

### 08.1 · Import identities without merging unrelated accounts

Key external identities by server instance, provider and immutable remote user ID. Support local accounts and verified Plex, Jellyfin and Emby sign-in, server membership changes, invitations, password recovery, session revocation, user disablement and role administration. Reuse Monarr's vault and session service. Scope permissions to libraries, media type, standard or 4K requests, automatic approval, moderation, issues and user management. Derive the actor from the authenticated session or scoped service credential. Treat requester labels as display metadata. Require explicit delegated authority for acting on another user's behalf.

Stage legacy users, settings, requests, approvals, dates, quotas, notification preferences, comments and linked catalog IDs in an import preview. Deduplicate by source instance and record ID. Map permissions explicitly. Quarantine ambiguous names, unknown IDs and unmapped privileges. Require reauthentication for nonportable secrets. Repeat the same import twice and reconcile per-state counts, ownership and unresolved records.

### 08.2 · Share discovery and submission rules

Keep the [quota and approval checks](evidence/delivery-2026-12-12.md#recovery-and-approval-interruption) as regressions. Compare simultaneous final-slot submissions, an interruption after provisioning and a successful response without a mappable request ID. Require one recoverable decision and truthful readback.

Connect search, trending, upcoming releases, genres, people, related titles, collections, recommendations, watchlists, language, region and content filters to phase 07 identities and accessible libraries. Show existing requests, available seasons, alternate versions and stale provider state. Route native UI, token submissions, Seerr, supported legacy clients and MCP through one typed request service.

Normalize provider IDs, year, requested seasons, version, target server, profile, root, language and notes. Validate overrides against the actor's scope. Separate standard and 4K requests. For overlapping seasons retain each user's subscriptions and charge only according to the pinned quota policy. Persist quota reservation, idempotency key, target claims and request together. Handle pending edits, withdrawals, decline reasons, retry and exclusion overrides using expected revisions. Record before and after states and the moderator identity.

### 08.3 · Make approval and fulfillment recoverable

Commit approval, its audit entry and a [phase 02](02-durable-jobs.md) provisioning effect in one transaction. Use request revision and target as the deduplication key. Dispatch through the [existing provisioner](../../bin/monarr/src/runtime/adapters.rs) after commit. Recheck revision, exclusions and permissions on restart. Associate each resulting job generation, driver, instance and remote reference with its requested targets. Cancellation must preserve jobs needed by another request.

Track moderation, acquisition and availability separately. Project partial or full availability from verified active files for the requested version, season coverage and configured server visibility. Refresh on import, file loss, server scan and restart. Treat missing metadata and incomplete scans as uncertain. Preserve pending, declined, cancelled and failed moderation outcomes. Route issues, private comments, assignment, resolution, reopening and notification preferences through the same authorization service. Deduplicate delivery by transition, recipient and channel.

### 08.4 · Prove contracts with actual consumers

The [opt-in POST routes](../../crates/monarr-web/src/usenet_compat.rs) accept a [documented subset](../USENET_AND_RUNTIME_PLAN.md#native-queue-http-endpoints) of SABnzbd and NZBGet. Both use the [native queue](../../crates/monarr-usenet/src/compat.rs), a dedicated credential and explicit category scope. Writes default off. Preserve version, queue, history, upload and individual pause and resume semantics. Monarr's own adapters exercised both routes over loopback, including replay and restart with [durable IDs](../../crates/monarr-db/migrations/0037_usenet_queue_ids.sql). Keep offline snapshots separate from live authority.

[Phases 6–9](../USENET_AND_RUNTIME_PLAN.md#native-queue-http-endpoints) added bounded gzip intake, queue and history filtering, and durable file views. Keep job controls distinct from NZBGet file controls. [Reference checks](../RUST_CONSOLIDATION.md#reference-comparisons-on-the-final-build) matched 273 values and types across 11 NZBGet 26.3 list queries. The SABnzbd 5.1.3 file comparison used response code with a simulated queue. Compare authentication and lifecycle behavior against a running server. Record the intentional whole-job pause and redacted filename differences explicitly. A file resume cannot silently lift the job pause.

The [Monarr extension](06-remote-usenet.md#verified-peer-handoff) adds a separately authorized manifest request to both protocols. The queue and history responses remain path-free. Keep extension results independent from upstream API compatibility.

The [writable NZBGet profile](../USENET_AND_RUNTIME_PLAN.md#sonarr-or-radarr-as-a-downloader-client) exposes verified copies to one trusted group. [Sonarr and Radarr](evidence/delivery-2026-12-12.md#real-consumer-checks) matched all four imports under debugger observation. Earlier drivers assumed inline progress or schema 0046/0047. None establishes unattended success against schema 0056. The [SABnzbd clients](evidence/usenet-contracts.md#sabnzbd-consumer-transport) sent credentials in the URL. Preserve the POST-only default and keep query-key callers unsupported on Monarr.

Optionally compare pinned upstream clients against reference downloaders separately from native acceptance, and point retained inbound consumers at Monarr with the extension disabled. Compare status and error envelopes, pagination, key rotation, disconnects, duplicates and the [import boundary](07-tv-and-movies.md#starting-evidence). Record unsupported automatic import when the consumer cannot verify a destination. Preserve the hold. Track additional upload forms, rate controls, configuration, remote URLs, scripts, deletion and safety exceptions individually.

For downloader compatibility, exercise the inbound cases in the [Usenet contract checklist](evidence/usenet-contracts.md). Keep any reference-server comparison optional and separate from native acceptance. Keep unsupported administrative actions visible in the contract report. Exercise two users, a re-add of identical content, a stale external ID, a denied removal and a lost response. Require one effect and correct visibility in every authorized view.

Use the pinned [Seerr API description](https://github.com/seerr-team/seerr/blob/a60e1da63d94d28c417141ce49eeb25faaaf4b5a/seerr-api.yml) for request counts, detail, modification, moderation, retry, issues, users and settings. Join the [phase 00 matrix](evidence/API-matrix.csv) to the capability ledger by product, method and versioned path. Add ledger evidence references for every method and interface. Keep native behavior, wire compatibility, migration support and consumer validation separately visible. For each operation record authentication, field types, ID mapping, pagination, status codes, error shapes, eventual state and observable effects. Return an explicit unsupported result until implemented. Preserve the [refusal to invent a status or request ID](../../crates/monarr-web/src/seerr_compat.rs).

Exercise native request submission, queue status, failures, retry, imported files and availability across qBittorrent and native NNTP, plus optional Transmission where selected, with legacy predecessors absent. Optionally check pinned Seerr, policy and Torznab/Newznab compatibility consumers against Monarr's inbound endpoints. [TV queue identity](../../crates/monarr-media/src/tv_automation.rs) now derives labels from driver, instance and external submission history. [Movie queues](../../crates/monarr-media/src/domain_automation.rs) use the same path. Verify label and action identity after re-add, a missing remote receipt and restart. Verify browser actions, native REST, compatibility REST, MCP and supported CLI operations against the same durable state. Preserve method-level gaps through [release readiness](17-release-readiness.md).

## Local acceptance and reversal

| Local fixture | Required outcome |
|---|---|
| Two equal display names on different servers, revoked invite, restricted viewer | Distinct identities. No cross-account changes or visibility. Revoked access fails. |
| Last quota slot, simultaneous submissions and repeated approval after crash | One reservation and one provisioning effect. The other submission receives a deterministic conflict or quota error. |
| Requested seasons 1 and 3, partial import, HD present and 4K pending | Only corresponding targets advance. Declined rows remain declined. One notification per transition after restart. |
| Timed-out client, stale command ID, unknown action and disabled media module | No synthetic success. Consumers see the expected error and no duplicate acquisition. |

Extend [request tests](../../crates/monarr-arr/tests/ecosystem_tests.rs) and [HTTP fixtures](../../crates/monarr-web/src/seerr_compat.rs). Begin with `cargo test --locked -p monarr-arr -p monarr-web -p monarr seerr`, then run the changed actor, availability and consumer cases against isolated loopback services. Save redacted transcripts, event counts and database assertions. Flag unexecuted client versions as unverified.

**Rollback.** Suspend new approvals, effects and notifications. Preserve request revisions, quota reservations and downstream receipts. Reconcile in-flight jobs and quarantine unresolved remote work while preserving old DB rows without returning ownership to a legacy service. Assume no implicit cross-server account links or outbound notifications during rehearsal. Keep uncertain mappings blocked at [cutover](18-cutover.md).
