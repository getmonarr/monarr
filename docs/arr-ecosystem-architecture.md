# How Monarr connects the media library

[Documentation](README.md) · [Runtime requirements](RUST_CONSOLIDATION.md#software-needed-by-feature) · [Service plans](arr-rebuild/README.md) · [Release criteria](ROADMAP.md#one-backend-and-one-release-decision)

A TV request can reach three different milestones. The downloader finishes the transfer. The importer verifies and registers the episode. The viewer opens the right edition. Each milestone has its own owner and can fail independently. This distinction explains why a completed download can still appear under **Wanted**.

The Rust daemon shares a control plane, a catalog in SQLite and an event bus. UI actions, CLI commands, HTTP clients, MCP tools and scheduled jobs use the same underlying services. A download client still owns its network session. Enabling a compatibility route lets another application talk to Monarr using a familiar protocol.

## Follow a request through a restart

This example follows an approved request for two episodes in one torrent. The recording of intent lets Monarr check what happened if the reply goes missing.

```mermaid
sequenceDiagram
    participant R as Requests
    participant M as Media service
    participant D as SQLite
    participant T as Torrent client
    R->>M: Request episodes 1 and 2
    M->>D: Save targets and transfer attempt
    M->>T: Submit selected release
    Note over M,T: The reply is lost
    M->>T: Reconcile the original attempt
    T-->>M: Matching transfer and selected files
    M->>D: Record verified episode 1
    Note over M,D: Episode 2 destination is unavailable
    M->>D: Read pending work after restart
    M->>D: Register episode 2 after verification
    R->>D: Check coverage for both targets
```

1. **Decide what to acquire.** The [domain](../crates/monarr-arr/src/domains/mod.rs) resolves the series and episodes. The [indexer hub](../crates/monarr-indexers/src/lib.rs) distinguishes interactive searches, announcements, RSS and backlog work. A short-term token bucket and persistent hourly limits protect provider capacity. Backlog searches yield when they reach the interactive reserve. [Scoring](../crates/monarr-scoring/src/lib.rs) compares eligible releases against the quality profile.
2. **Identify the owner.** The [media service](../crates/monarr-media/src/lib.rs) records a [durable attempt](../crates/monarr-db/src/torrent_attempts.rs) for an instance, hash and generation. The same hash on another client can refer to a different selection of files. An uncertain submission needs a read from the original client before retry.
3. **Publish verified files.** Completion events and the [recovery sweep](../crates/monarr-media/src/recovery.rs) reach the importer. A [claim](arr-rebuild/02-durable-jobs.md) protects the binding while the importer works. If the second destination is unavailable, the first episode keeps its mapping. After the destination is repaired, recovery can complete the missing work.
4. **Check the user's outcome.** [Coverage](../crates/monarr-db/src/catalog_coverage.rs) links the requested targets to active files. Test each episode through the viewer's account. Preserve seeding obligations even after playback succeeds. See the [first library test](ROADMAP.md#first-library-acceptance) for the failure cases.

## Which module owns the work?

The [module registry](../crates/monarr-core/src/types.rs) defines 27 IDs across six groups. The table uses API identifiers. The [Cargo feature list](../bin/monarr/Cargo.toml) and [configuration keys](../monarr.example.toml) use different spellings in places. For example, the API reports `cross-seed` and `media-server`, while Cargo uses `crossseed` and `mediaserver`.

| Responsibility | Module IDs | Decision |
| --- | --- | --- |
| Catalog and acquisition | `media-tv`, `media-movies`, `media-feeds`, `media-music`, `media-books`, `media-illustrated` | Which episode, edition, track, issue or feed entry is wanted? |
| Discovery | `indexers`, `racer`, `horizon` | Which provider can answer, and when can it be queried? |
| Transfers and seeding | `bt-external`, `usenet`, `cross-seed`, `guardian`, `swarm` | Who owns the transfer, and which files must remain available? |
| Processing | `media-subtitles`, `transcode`, `integrity`, `collections` | What can be generated or verified while preserving the original? |
| Policy | `policy-sync` | Which version of a quality profile or scoring rule applies? |
| Requests, playback and operations | `requests`, `retention`, `notifications`, `live-tv`, `media-server`, `plex`, `web`, `mcp` | Who can request, view or change an item, and how is the outcome reported? |

For comparisons with Sonarr, Radarr, Prowlarr and other services, see the [application map](arr-rebuild/README.md#coverage-map). An alias in a route or module name describes the interface. Check [recorded workflows](arr-rebuild/README.md#delivery-sequence) before assuming a client can switch.

### Read the runtime state

Inspect the authenticated `GET /api/v1/modules` and `GET /api/v1/ecosystem` responses. The [registry](../crates/monarr-arr/src/lib.rs) answers several independent questions.

| Question | Fields to inspect |
| --- | --- |
| Does this build include the module? | `compiled` comes from the build. A setting cannot add a missing feature. |
| Did the module start? | Check `enabled`, `state` and `last_error`. A healthy module is compiled, enabled and running. |
| Is the dependency available? | Check `blocked_dependencies` and `workflow_dependencies`. Cross-Seed and Guardian require the external torrent module. Search requires Indexers. A catalog can stay available while search is offline. |
| How far does automation go? | Read `operationally_qualified`, `qualification_status` and `qualification_note`. The service still checks the caller's permissions and the current state of each target. |
| Can this change take effect now? | Check `runtime_toggleable`, `restart_required` and `restart_triggers`. Changing the web listener, Swarm switch, static MCP credentials or MCP HTTP path requires a restart. |

**Preview limits.** The registry labels music `shadow_preview`, books, illustrated works and Swarm `preview_only`, and Usenet `experimental`. Feed imports can run while scheduled pruning stays in preview. Retention allows guarded staging and keeps permanent purge disabled. Check the [reliability review](MONARR_RELIABILITY_PLAN.md#release-and-rollout) before evaluating a release.

### Choose the transfer owner

- [qBittorrent](QBITTORRENT_INTEGRATION.md) owns its private tracker sessions and accounting. [Transmission](TRANSMISSION_INTEGRATION.md) has separate RPC sessions and explicit routes. Check remote path mappings from the Monarr host before relying on a client's completion report.
- [Native Usenet](USENET_AND_RUNTIME_PLAN.md#configure-a-route) uses NNTP providers directly. SABnzbd and NZBGet compatibility endpoints accept incoming requests when configured. Enabled outgoing queues for those applications are rejected.
- [Mycelium](design/monarr-swarm-master-plan.md) uses embedded MonarrBT for its own private transfers. Keep `swarm = false` under `[modules]` in production. Sharing requires a separate policy.

## Where the state lives

The [database actor](../crates/monarr-db/src/actor.rs) manages the main SQLite database in WAL mode. The [initial ecosystem schema](../crates/monarr-db/migrations/0002_arr_ecosystem.sql) and [later migrations](../crates/monarr-db/migrations) describe how these records fit together.

| Records | What to reconcile after a failure |
| --- | --- |
| `catalog_items`, `external_ids`, `catalog_nodes` | Match the provider identity and the requested child, such as a season, track or edition. |
| `transfer_bindings`, `grab_history`, `indexer_capabilities` | Reconcile the original route, recorded release, blocklist decision and client state. `MediaManager::blocklist_transfer` coordinates with publication. |
| `postprocess_jobs`, `media_requests`, `watch_events` | Distinguish unfinished processing from missing coverage, request fulfillment and playback progress. |
| `policy_bundles`, `retention_rules`, `retention_queue`, `notification_channels` | Verify the active policy and outstanding effects before replaying an action. |

A filename alone cannot establish ownership. Inspect file identity, hardlinks, active readers, seed obligations and the replacement's coverage before cleanup. [Duplicate review](DUPLICATE_REVIEW.md) explains how to investigate an interrupted removal.

## Extend an existing domain

Use the [shared traits](../crates/monarr-core/src/traits.rs) and register the implementation in [runtime bootstrap](../bin/monarr/src/runtime/bootstrap.rs). Keep policy in the domain and protocol translation at the interface.

- `ArrCatalogDomain` builds queries, evaluates candidates, plans import paths and decides when to release or upgrade.
- `PostImportProcessor` checks a `SafetyVerdict` before planning an action. Preserve linked and protected originals when producing a new file.
- `PolicySyncProvider::diff_bundle` previews a policy change. `LifecycleCoordinator::evaluate_dry_run` previews lifecycle work.
- The [Leptos UI](../crates/monarr-ui) is embedded by [monarr-web](../crates/monarr-web). Keep optional work lazy, preserve the startup bundle budget and enforce permissions in the service even when the UI disables an action.

Use the [contributor checks](../CONTRIBUTING.md) and [service acceptance rules](arr-rebuild/README.md#backend-rules) to test a change through its caller, including interruption and recovery.
