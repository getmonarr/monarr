# Phase 16 · Manage library policy, discovery and operations

[Phase index](README.md#delivery-sequence) · [Remaining work](#remaining-work) · [Recorded checks](#recorded-checks) · [December evidence](evidence/p16-candidate-2026-12-13.md)

**Can an operator trace a recommendation to its source, review the proposed change and reverse its effects?**

Depends on [P08](08-requests-and-compatibility.md), [P09](09-post-processing.md) and [P15](15-playback-and-live-tv.md) · Collections, requests, Horizon and operations maintainers

An observation can inform a recommendation. A write requires a current rule, an authorized actor, a known target and recoverable evidence. A stale server or incomplete history must never turn a title into an automatic deletion candidate.

## Execution sequence

[Delivery plan](DELIVERY.md) · Start read-only history, delivery simulations and R08 diagnosis alongside each other once P08 identities and P02 effect receipts are stable. Use P09 file revisions and P15 session evidence before enabling changes. A missed stop or stale watch report can expose another user's activity or make an active title appear disposable. Keep destructive operations last.

**Next check.** Close P16-A on simultaneous stop events, role-filtered widgets and exports. Incomplete viewing history must never authorize retention.

## Remaining work

1. **P16-A · History.** Merge [independent histories](../../scripts/verify_combined_history.py) using server, account, session and media revision. Combine overlapping plays, duplicate stop events, identical remote IDs and a failed second page. Compare visible totals, completeness and private detail through [dashboard scope](../../scripts/verify_dashboard_scope.py), metrics and exports. Missing information must remain unknown.
2. **P16-B · Lists and metadata.** Race manual poster edits, truncated collections, disappearing watchlist entries and duplicate recommendations. Keep manual ownership, reconcile by remote IDs and send any proposed acquisition through the same request and policy checks.
3. **P16-C · Grants and notifications.** Lose a receiver reply, withdraw a grant and restart halfway through onboarding across two servers. Match each recipient and entitlement independently. Retry only provably missing steps and preserve pre-existing access.
4. **P16-D · Diagnosis.** Exercise the [incident worker](../../bin/monarr/src/runtime/incidents.rs) with redacted inputs, a late reply, stale approval, timeout and provider failure. Keep automatic repair disabled. Automated Antigravity calls use `agy-guard` and stop on exit 78 or `AGY_AUTH_BREAKER_OPEN`.
5. **P16-E · Cleanup last.** Recompute reader, request, seed, recording and retention duties immediately before reversible staging. Inject a new watch, root loss and crash after the move. Restore original bytes and receipt once. Unknown history, ownership or policy blocks action.

**Exit.** Independent recipients and users see only their own state. Every mutation can be attributed and reconciled. No diagnosis or incomplete dashboard can trigger an unreviewed change.

### Recorded checks

| Task | Recorded evidence · 12–13 Dec 2026 | Action | Exit proof |
|---|---|---|---|
| P16-A | **[Partial](evidence/execution-2026-12-12.md#playback-history-during-incomplete-sync)** · A failed second page withheld the total. Recovery restored the correct count of two. Verify simultaneous stops, widgets and exports. | **History and dashboards.** Join [Plex history](../../crates/monarr-plex/src/history.rs) and P15 sessions by server, principal and event. Persist per-library watermarks. Filter widgets, exports and alerts before aggregation. | Replay duplicate stops, overlapping sessions with equal IDs on two servers and a missing final page. Count each session once. Show incomplete history as unknown and expose zero foreign activity to a restricted viewer. |
| P16-B | **[Scoped pass](evidence/execution-2026-12-12.md#requests-playout-and-cold-restore)** · A changed poster and manual membership survived an incomplete refresh. Replay did not duplicate the grab. Watchlist removal left the verified series and file intact. | **Collections and discovery.** Reuse [Kometa receipts](../../crates/monarr-arr/src/postops/kometa.rs) and Horizon recommendations. Read the current remote artwork revision before rollback. Route watchlist selections through P08 and isolate library refresh from acquisition. | Truncate a list and edit a poster remotely after applying an overlay. Preserve the edit and manual members. Repeated refresh triggers zero additional grabs. Removing a watchlist entry never removes media. |
| P16-C | **[Scoped pass](evidence/execution-2026-12-12.md#delivery-and-recovery-across-restarts)** · Webhook and simulated server interruptions survived restart. Only missing grants resumed. Revocation preserved pre-existing access. Verify each real provider before enabling grants. | **Deliveries and invitations.** Extend [destination claims](../../crates/monarr-arr/src/ops/notifiarr.rs) and [invitation redemption](../../crates/monarr-arr/src/ops/seerr/auth.rs) with P02 readback per recipient and grant. | Lose a webhook reply and interrupt onboarding after the first server. Restart twice. Show one uncertain delivery without resending. Complete only missing grants and preserve pre-existing access on revocation. |
| P16-D | **[Scoped pass](evidence/execution-2026-12-12.md#archive-and-library-controls)** · A loopback model exercised stale approvals, timeout and simulated exit 78. There was no automatic repair or retry. An interrupted investigation required explicit retry. | **R08 diagnosis.** Exercise the [incident worker](../../bin/monarr/src/runtime/incidents.rs) against a loopback model. Preserve the guarded sidecar and keep automatic repairs disabled. | Race a late answer with a changed approval. Replay a timeout and exit 78. Require no write, no authentication retry and no secret in history. Interrupted diagnosis requires explicit retry. |
| P16-E | **[Scoped pass](evidence/execution-2026-12-12.md#delivery-and-recovery-across-restarts)** · Activity and revoked rules prevented staging. The verified reader recovered identical IDs and bytes after interrupted and complete quarantine, reopen and repeated restore. | **Reversible retention.** After the preceding checks and P01 restore proof, run [Maintainerr](../../crates/monarr-arr/src/ops/maintainerr.rs) on disposable libraries. Recheck grace, active readers, watches, requests and seed obligations immediately before staging. | A late watch or revoked rule blocks the move. Interrupt an allowed move, restart and restore the original revision once. Verify downstream visibility without reacquisition. Leave permanent purge disabled. |

On divergent readback, stop affected writers, preserve receipts and restore only revisions still owned by Monarr.

## Starting evidence

[Kometa integration](../../crates/monarr-arr/src/postops/kometa.rs) has YAML parsing, collection reconciliation and reversible overlays. [Horizon](../../crates/monarr-horizon/src/lib.rs) reconciles release dates and exposes conflicts. [Watch telemetry](../../bin/monarr/src/runtime/control_ecosystem.rs) and [Plex history](../../crates/monarr-plex/src/history.rs) feed local reports. [Notifications](../../crates/monarr-arr/src/ops/notifiarr.rs) already claim each destination, [collection updates](../../crates/monarr-arr/src/postops/kometa.rs) check ownership receipts, and [retention](../../crates/monarr-arr/src/ops/maintainerr.rs) uses recoverable staging. Reuse these records for P02 effect reconciliation. A timed-out delivery stays uncertain until readback or explicit review. Require [P01](01-safety.md) regressions before live retention.

The opt-in [Rust incident worker](../../bin/monarr/src/runtime/incidents.rs) keeps bounded SQLite history and shares a model permit with interactive diagnosis. [Phase 7 checks](../RUST_CONSOLIDATION.md#incident-handling-and-browser-code) exercised concurrency, recovery, redaction and stale replies with a loopback model. Interrupted work requires explicit retry. Consolidation workstream 8 owns remaining provider management and repair through the [assistant sidecar](../../docker/assistant/assistant_server.py). Preserve the existing authentication guard and one approval path. Reject stale approvals and verify an ambiguous write cannot be repeated by a recommendation.

## 16.1 · Normalize history and make analytics explainable

Follow [Tautulli](https://github.com/Tautulli/Tautulli) for searchable watch history and [Tracearr](https://github.com/connorgallopo/Tracearr) for multi-server sessions. Ingest P15 playback and historical imports with source, server, remote event or session, user, device, item, edition, timestamp, position and play method. Preserve cursors and a last-complete watermark per library. Reconcile delayed stops, duplicate progress, simultaneous viewers and clock skew. Derive watched state, completion, recent activity, concurrency and transcode demand from ordered events. Distinguish unknown coverage from zero plays.

Offer per-user exports, aggregate reports, configurable history expiry and restricted operator views. Keep sensitive network attributes off by default. Treat possible account sharing as a reviewable signal. Show evidence, allow dismissals and prohibit automatic bans based on a single observation.

## 16.2 · Reconcile collections, metadata and discovery

Use [Kometa](https://github.com/Kometa-Team/Kometa) as the reference for templates, external lists, dynamic collections, playlists, metadata and artwork. Compile supported YAML into versioned rules. Report unsupported builders and unresolved includes by location. Store ordered desired membership, server-specific ownership, pinned fields, original image digest and prior revision. Preview additions, removals and field changes. Require a complete upstream snapshot before removing managed members. Preserve manually added members. Read back remote writes and restore artwork only if its current digest matches the applied revision.

Extend Horizon with opt-in watchlists, followed titles and [TMDB recommendations](https://developer.themoviedb.org/reference/movie-recommendations). Deduplicate by qualified provider IDs, preserve year and edition, show source and reason, and respect exclusions, profile visibility and dismissed suggestions. Route selections through P08 permissions, quotas and approval. A curator suggestion or imported list cannot silently trigger a grab.

## 16.3 · Make retention reversible across servers

Model [Maintainerr](https://github.com/Maintainerr/Maintainerr) grace collections and [Janitorr](https://github.com/Schaka/Janitorr) disk-pressure policies. Combine watched age, request ownership, remaining space, tags, protected users and episode coverage into a versioned rule. Store the proposal, affected files, projected reclaimable bytes, history watermark, exclusions and deadline. Notify eligible owners, permit explicit renewal and rerun the complete P01 decision after grace. Hold on changed policy, missing monitors, stale clients, activity, seed obligations or lost storage. Keep previews side-effect free.

Stage recoverably, verify file identity and update library visibility. Reconcile each downstream server, request and collection through separate P02 effects. Show partial failures with retry and restore actions. Preserve protected editions and avoid automatic reacquisition loops. Permanent purge needs an independent policy and evidence.

## 16.4 · Deliver notifications and invitations once

Compare [Notifiarr](https://github.com/Notifiarr/notifiarr) event routing, scheduled reports and interactive requests with [Wizarr](https://github.com/wizarrrr/wizarr) multi-service onboarding. Persist a delivery per event, channel, recipient and template revision. Respect quiet hours, severity, quotas and redaction. Reconcile ambiguous responses before retrying and surface uncertain delivery. Validate incoming actions under the mapped user's P08 permissions.

Extend [invitation redemption](../../crates/monarr-arr/src/ops/seerr/auth.rs) with scoped server memberships, expiry, revocation and onboarding steps. Record provisioned grants separately from pre-existing access. Retry only missing grants. Revoke only grants owned by the invitation.

## 16.5 · Expose operator evidence

Add permission-filtered dashboard widgets and stable read APIs for [Homarr](https://github.com/homarr-labs/homarr) and [Homepage](https://github.com/gethomepage/homepage). Show service health, oldest pending job, overdue polls, playback load, failed deliveries and actionable holds. Expose liveness, database readiness and worker freshness separately for [Uptime Kuma](https://github.com/louislam/uptime-kuma) and [Healthchecks](https://github.com/healthchecks/healthchecks). Preserve an external monitor for total daemon outages.

## Local exit and rollback

Use temporary libraries, a fake clock and loopback provider fixtures. Run targeted checks from the shared cache.

```sh
cargo test --locked -p monarr-arr --test ecosystem_tests maintainerr
cargo test --locked -p monarr-arr --test ecosystem_tests kometa
cargo test --locked -p monarr-horizon reconciler
```

Replay duplicate stops, a truncated list, changed artwork, a late watch, failed recycle, invitation reuse and a timed-out webhook. Require one history entry, preserved manual edits, zero unintended deletions, one grant per service and visible uncertain delivery. Compare role-filtered dashboards and exported metrics for information leaks. On failure pause writers, preserve the ledger, restore owned revisions and staged files, then reconcile each external service before resuming. Keep real notifications and invitations disabled in tests.
