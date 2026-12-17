# P00-B consumer scope · 12 December 2026

[Phase 00](../00-scope-and-evidence.md#execution-sequence) · [Snapshot](consolidation-2026-12-12.json) · [Workflow register](workflows.csv) · [Fixture links](fixtures.csv) · [Audit](../CONSOLIDATION_AUDIT.md#what-was-measured)

This static, redacted table used no installation overlay, live inventory or new test run. Every installed consumer, version and owning instance is **unknown**. A missing version cannot pass, so no row qualifies. "Expected" names the consumer class implied by the upstream contract, not observed use.

| State | Meaning in this table |
|---|---|
| Unknown | No installation overlay. Applies to every installation column |
| Unused | Needs an overlay showing no caller. None recorded |
| Denied | Monarr refuses by design |
| Observed | A source route, alias or fixture link exists without a current pinned result |
| Fixture verified | A local pass on synthetic data recorded in the snapshot |
| Separately proven | An isolated upstream trial cited in existing evidence |

## Changed workflow keys

In the [audit snapshot](consolidation-2026-12-12.json), eleven changed inputs touch 59 links across 14 keys. Counts use the original 278 links in `fixtures.csv`, SHA-256 `4b6c54d8fa73622ce5cf4c9f3dc427b2baef304070564e1403e3b592028956cd`. Later additions and results are tracked in the [delivery trials](delivery-2026-12-12.md). Rows group keys by role and keep each per-key link count.

| Role · phase | Keys (links) | Changed inputs | Expected consumers and authority | Retained dependency | Evidence state | Next case |
|---|---|---|---|---|---|---|
| Indexer authority and routing · P03 | `prowlarr.config` 3, `prowlarr.sync` 1, `jackett.search` 3, `nzbhydra2.group` 1 | `app_sync.rs`, `monarr-indexers/src/lib.rs`, `torznab.rs`, `runtime/tests.rs` | Synced Sonarr, Radarr and Lidarr applications with scheduled RSS and search. Indexer API key, vault-encrypted resources, proxy route | Cardigann definitions, FlareSolverr and proxies where configured | Six proxy and four Jackett filter tests fixture verified on the snapshot checkout. Remaining links observed | `prowlarr_encrypted_routing_restart_and_ambiguous_create`, then `torznab_offset_error_elements_and_ssrf_guards_work` |
| Policy writers · P03/P04 | `configarr.policy` 1, `decluttarr.duplicates` 1 | `runtime/tests.rs` | Operator preview and scheduled Configarr or Recyclarr runs. Live operator, plan and runtime writer lock | Existing policy cron if installed | Observed. One shared test | `policy_bundle_and_duplicate_review_obey_runtime_writer_lock` |
| BitTorrent clients · P04 | `qbittorrent.transfer` 7, `transmission.transfer` 5 | `monarr-clients/src/lib.rs`, `transmission_tests.rs`, `runtime/tests.rs` | Arr download-client profiles, cross-seed and the native queue. Per-instance credential and named binding | Official qBittorrent and Transmission | [Isolated trials](torrent-handoff.md) used qBittorrent 5.0.4 and Transmission 4.0.6 on earlier binaries. The [paired trials](torrent-handoff.md#two-qbittorrent-instances) passed. Local reload passed after the original assertion failed | Revalidate credential rotation and endpoint replacement under P04-B/C |
| External Usenet queues · P06 | `sabnzbd.transfer` 7, `nzbget.transfer` 7 | `usenet_queue/tests.rs` | Outbound Monarr to SABnzbd or NZBGet. Inbound Sonarr and Radarr to Monarr. Client API key and mapped mount role | SABnzbd and NZBGet. Installed versions unknown | [Separately proven](remote-queues.md) on SABnzbd 5.1.3 and NZBGet 26.3. SAB query-key consumers denied. Queue tests observed | Rerun `usenet_queue::tests` on a captured candidate |
| Native Usenet and recovery · P02/P05 | `sabnzbd.native` 14, `nzbget.native` 1, `usenet.recovery` 6 | `nntp.rs`, `provider_tests.rs`, `usenet_queue/files.rs`, `usenet_queue/tests.rs`, `runtime/tests.rs` | Native queue and opt-in Monarr peer. NNTP credentials, TLS identity, recovery claims, mount roles | None once qualified without external downloaders | Observed. Four provider passes lack a pinned candidate | Provider tests in the next native refresh, then `usenet_mount_replaced_mid_hash_rejects_identical_hardlinks_for_local_and_peer` |
| Transition ownership · P18 | `transition.apply` 2 | `bin/monarr/src/transition.rs` | Operator in Transition Studio. Verified backup and scoped migration | Every predecessor until P18 admits a writer | Observed | [Audit risk 7](../CONSOLIDATION_AUDIT.md#before-widening-write-access), apply and rollback with a disabled queue and same-kind sibling |

Shared tests count once per key, as in the snapshot.

## Paths outside the versioned matrix

The 48 operations form six roles. Counts read Sonarr/Radarr/Prowlarr/Lidarr. The source column reflects only a literal search of `crates/monarr-web/src`.

| Role | Count | Operations | Expected consumers and authority | Monarr source today | Owner | Next case |
|---|---|---|---|---|---|---|
| Health probe | 8 (2/2/2/2) | `GET` and `HEAD /ping` | Scheduled container health checks, uptime monitors and dashboards | No literal `/ping`. [`/livez`, `/readyz`, `/healthz` and `/api/v1/health`](../../../crates/monarr-web/src/lib.rs#L282) exist. Alias unresolved | P17 `runtime.ingress` | Record each monitor's probe path and base path |
| Session and sign-in | 19 (8/5/3/3) | `/login`, `/logout`, `/loggedout`, `/login/sso`, Sonarr backchannel logout and password reset | Browsers through reverse proxies, forms auth and SSO. User account and session cookie | No literal route found | P08/P17 | Identify each proxy auth mode, then define a denied or redirected response per path |
| UI shell and assets | 12 (3/3/3/3) | `GET /`, `/content/{path}`, `/{path}` | Browsers and proxies under a base path | Monarr serves its own shell. Not a native feature backlog | P17 | Wrong base path rejected under `runtime.ingress` |
| API discovery | 4 (1/1/1/1) | `GET /api` | Clients probing versions, such as mobile apps and dashboards | `/api` under the Sonarr, Radarr and Prowlarr service mounts. No Lidarr router | P08 | `mobile.compatibility` against a pinned client version |
| Calendar feed | 3 (1/1/0/1) | Sonarr and Radarr `/feed/v3/calendar/*.ics`, Lidarr `/feed/v1/calendar/lidarr.ics` | Calendar subscribers polling on a schedule. API key in the query | No literal `.ics` route found | P07/P10 | Settle query-key policy alongside the SAB refusal before adding a feed |
| Indexer proxy | 2 (0/0/2/0) | Prowlarr `GET /{id}/api` and `/{id}/download` | Synced arr indexers on scheduled RSS and search. Prowlarr API key in the query | [`/torznab/{indexer_id}/api`, its `/download` route and `/torznab/api/v2.0/indexers/{indexer_id}/results/torznab/api`](../../../crates/monarr-web/src/prowlarr_routes.rs#L35) are alias candidates with a different prefix | P03 | Resolve the alias before adding keys, then `prowlarr_and_torznab_walks_use_live_credentials_and_reject_ambiguous_keys` |

## Scheduled, ingress and recovery users

Scheduled callers are indexer polling, calendar subscribers, health monitors and policy cron. `runtime.schedules` needs one owner per action. Ingress callers are reverse proxies, SSO providers and base paths, owned by `runtime.ingress`. Client profiles map to `mobile.compatibility` and `bots.actions`. Mount roles and recovery objectives map to `runtime.storage`, `runtime.credentials` and `deployment.restore`. All are retained. Both `runtime.storage` and `deployment.restore` have fixture links. None has installation evidence.

## Limits

- Dynamic mounts can escape the literal search, so an absent route is only a gap candidate.
- Transitive dependents such as media, vault, runtime and build inputs are not yet reviewed.
- No key was added. [P00-C](README.md#local-observations) builds a reference for each next case. [P00-D](../00-scope-and-evidence.md#execution-sequence) repeats this table against an authorized inventory.

## Addendum · Linux driver trials (12 December 2026)

This addendum records only the isolated Linux container trials in [delivery trials](delivery-2026-12-12.md#linux-trial-boundary), the [approval and policy register](approval-and-policy-2026-12-12.json) and the [official library register](official-library-2026-12-12.json). The latest five-route pass ran on static x86-64 musl binary `03fc1d521336fbea47e8da0c66cbb4c3152c7da39d2820c1f770c853ecef4b71` from dirty source `e027ee00e5910b4f20b986e8218f2684d71fa554d82bfc75811a825231ccfac1` (base `4ef2e47ca4af53c479727add217c32f12f0f6c1f`, policy inputs `99f5bf970d77d437f25cc72b989f48409184a3280e764de225c1c591f41b1999`). Earlier five-route and queue-control passes in the [official library register](official-library-2026-12-12.json) used the `grant` binary `4137412b7cb068bde426f1e25149fc52d85b58fc3df60e0a6c8d1eeaaaa2947f` (source `cda5653cd21a9c48e23a064a3a8a547b7e86846bffc261aff456ba52c0abc131`, policy inputs `9850f96e743c1217cbb83f0889bae748d08d39b67d0b0181f7fdc2f94268f058`) and the `frozen` binary `8b42f45b8f69914678cd8c13f111c7a256160491b1cb8a5ec0d287914c087161` (source `7f231cbd11dc9e09c5eeb32ec9e542594b751fdc3b1e6393871f891593ff1738`).

In every trial, the synthetic Python harness (`verify_first_library.py`, `verify_nzbget_retry.py`, `verify_sab_paused.py`, `verify_prowlarr_delivery.py` and `queue_mcp.py`) acted as the local operator, loopback Newznab/Torznab indexer, HTTP range player, webhook receiver and HTTP MCP caller against Monarr's Sonarr, Radarr and Prowlarr routes. Monarr itself was the only client driving the five downloader profiles inside disconnected loopback containers. No independent external Arr, mobile, bot or installed user consumer ran.

| Driver and version | Source or image identifiers | Consumer used | Qualification and open limits |
|---|---|---|---|
| qBittorrent 5.0.4 | Image `0559e046e87c95613bc5207ff9244c545a3653033361d432b4db176eaa36d046` (`qbL`, `qbK`, `qbI`) | Monarr outbound client driven by `verify_first_library.py` across two isolated profiles | Scoped plain-file library pass with the inventory readiness check before later submissions. Earlier unexplained HTTP 502, missed-recheck handoff and concurrent seed pressure remain open. |
| Transmission 4.0.6 | Donor image `3088e06bd9e45494b106e9bb923646ac919f3e315f86772294ba352af6b49b72` (`txF`, `txE`, `txD`) | Monarr outbound client driven by `verify_first_library.py` and `first_library_transmission.py` across two profiles | Scoped plain-file library pass with session rotation on one RPC dialect. Second RPC dialect against an independent client remains open. |
| SABnzbd 5.1.3 | Base prefix `076be80fcab2`, `sab10.tgz` `77e108d722712d7fbac8f58e5bdf3b7da3fe18840a5649f0c381b682375d89c4`, `python.tgz` `909e57108e11d5d7da092095fc6dc00e0950d91b6e0ad2f5181d74729a9e976d` (`sabLibD`, `sabLibC`, `sabLibB`, `sabFault6b`) | Monarr outbound client driven by `verify_first_library.py`, `verify_sab_paused.py` and `verify_prowlarr_delivery.py` | Scoped plain-file library pass, single-file grant and root-substitution hold, and failed-unpack refusal. Combining expiring history and protected feed delivery with the full library case remains open. |
| NZBGet 26.3 | Binary `ad1f6777d0d10d6acdcfb00c5caa301eea33c961b633a5ce8cdaaead604d3499`, `7zz` `3f7e4ac8e874a9c8fc09dfd711ecc9f004eb12206f4db02ccc5f702d9b7483b9` (`nzLibD`, `nzLibC`, `nzLibB`, `nzFault6`, `nzInter7`) | Monarr outbound client driven by `verify_first_library.py`, `verify_nzbget_retry.py`, `verify_prowlarr_delivery.py` and `queue_mcp.py` | Scoped plain-file library pass and unbound `HistoryProcess` retry over HTTP MCP and interrupted RPC. Protected feed delivery for a bound library intent remains open. |
| Monarr NNTP | Built-in native driver in the recorded Linux binaries (`nativeLibF`, `nativeLibC`, `nativeLibB`) | Monarr native queue driven by `verify_first_library.py`, `first_library_native.py` and loopback `first_library_news.py` | Scoped plain-file library pass with primary 430 fallback to backup NNTP. Repair interruption and damaged archive checks on this Linux profile remain open. |

These isolated container runs used synthetic H.264 and AAC clips and an offline-seeded request baseline, so `P00-B` stays partial in the [approval and policy register](approval-and-policy-2026-12-12.json). Every installed consumer version, owning instance and host mount remains **unknown** because no installation overlay or live inventory exists. All 48 operations outside the versioned matrix, the 808 unmatched API operations and unsupported-client gaps such as the missing Lidarr `/api` router, absent `/login` and `.ics` routes, and unresolved `/ping` and Prowlarr proxy aliases remain open. Nothing in this addendum establishes installation readiness, service retirement or HTTP path parity.

---

## P00-B Consumer Scope Triage (13 December 2026)

On Step 2 verified snapshot `source_sha256 = 5edafd709c414cc5632f117d112fd25188301175000ab29c7536b8870ae5c98a` (`lock_sha256 = 160b1fa1b25bb40e6ba2bf667f9263e03455a0a17e0a3f3f7dada3addf33ad63`, `monarr` ELF `98ae2e2c1a449a13ba303826ed139dffadf43ca41a044e6fd33e5bf7ebfdf20e`, `xtask` ELF `4591fb50314945aac1a5feb918c519d453afffeab21cbcff2779e641e13d9072`), both independent evaluators (`xtask coverage --json --candidate` == `scripts/arr_coverage.py --json --candidate`, `exact_json_equal = True`) record **`850 / 1,015` case-sensitive pinned HTTP path matches** (`Sonarr 221/226`, `Radarr 215/228`, `Prowlarr 113/118`, `Seerr 79/217`, `Lidarr 222/226`) and **`95 / 95` workflow links (`808` fixtures)**.

> **Static inventory boundary:** These **`850 / 1,015` path matches** and **`95 / 95` workflow links** establish **static inventory ONLY** — never runtime parity or site readiness. No unmatched method is labeled "optional". Because no private `P00-D` site consumer overlay has been supplied, **`0` operations are assumed `Unused`**.

This redacted triage classifies all **`165` unmatched pinned matrix operations** plus the **`48` extra non-matrix operations** (**`213` total**) into four explicit dispositions:

| Disposition | Meaning (no `P00-D` site overlay) | Pinned Unmatched (`165`) | Non-Matrix (`48`) | Total (`213`) |
|---|---|---:|---:|---:|
| **Required** | Actionable native Monarr or compatibility caller gap (zero legacy-service dependencies) | `26` | `15` *(+ `2` mounted Prowlarr proxy aliases tracked below)* | `41` *(+ `2` proxy aliases)* |
| **Denied** | Refused by design (remote shutdown/restart, live DB overwrite, self-updater, legacy forms/UI) or retired legacy-service coupling | `35` | `31` | `66` |
| **Unknown** | Awaiting `P00-D` site consumer overlay before admitting or deferring | `104` | `0` | `104` |
| **Unused** | Requires a `P00-D` site overlay proving zero callers (`0` assumed without overlay) | `0` | `0` | `0` |

### 1. Pinned OpenAPI Matrix Unmatched Operations (`165` / `1,015`)

| Legacy Interop Surface | Unmatched | Disposition | Count | Exact Scope & Native Monarr Disposition |
|---|---:|---|---:|---|
| **Sonarr v3** (`TV`) | `5` | **Denied** (by design) | `5` | `system/shutdown`, `system/restart`, `system/backup/{id}` delete, `system/backup/restore/{id}`, `system/backup/restore/upload` — remote process termination & live DB overwrite refused; replaced by native offline snapshots (`P17-C`). |
| **Lidarr v1** (`Music`) | `4` | **Denied** (by design) | `4` | Remote process shutdown/restart and live backup delete/restore routes refused by design; replaced by native offline snapshots (`P17-C`). |
| **Prowlarr v1** (`Indexers`) | `5` | **Denied** (by design) | `5` | Remote process shutdown/restart and live backup delete/restore routes refused by design; replaced by native offline snapshots (`P17-C`). |
| **Radarr v3** (`Movies`) | `13` | **Denied** (by design) | `8` | `5` shutdown/restart/backup-restore routes + `3` self-updater routes (`update`, `log/file/update*`) refused by design. |
| **Radarr v3** (`Movies`) | *(in `13`)* | **Required** (actionable native gap) | `5` | `GET/POST /api/v3/remotepathmapping` and `GET/PUT/DELETE /api/v3/remotepathmapping/{id}` backed by Monarr native `TransferRouter` (zero external Radarr dependency). |
| **Seerr v1** (`Requests`) | `138` | **Denied** (retired legacy-service coupling) | `13` | `/api/v1/settings/radarr*` (`6`), `/api/v1/settings/sonarr*` (`5`), `/api/v1/settings/tautulli*` (`2`) — zero external Sonarr/Radarr/Tautulli dependencies. |
| **Seerr v1** (`Requests`) | *(in `138`)* | **Required** (actionable native `Requests` & caller gaps) | `21` | Blocklist single-check & legacy `/blacklist*` (`7`), `POST /api/v1/overrideRule/advancedRequest` (`1`), native Movies/TV profile/root/catalog service projection (`6`: `settings/public`, `service/radarr*`, `service/sonarr*`), native watch-history / season / collection / media-delete (`7`: `media/{id}/watch_data`, `user/{id}/watch_data`, `tv/{id}/season/{n}`, `collection/{id}`, `person/{id}*`, admin `DELETE media/{id}/file`). |
| **Seerr v1** (`Requests`) | *(in `138`)* | **Unknown** (awaiting `P00-D` site overlay) | `104` | Jellyfin/Plex linking & QuickConnect (`24`), Seerr notification transport routes (`30`), Seerr internal cache/job/network/slider admin (`24`), web-push subscriptions (`4`), auxiliary TMDB studio/keyword/watchprovider/rating browse (`22`). |

### 2. Extra Non-Matrix Operations (`48` Across `TV`, `Movies`, `Indexers`, `Music` Mounts)

| Role | Count | Disposition | Status & Native Monarr Action |
|---|---:|---|---|
| **Health probes (`GET`/`HEAD /ping`)** | `8` | **Required** (consistency across all 4 mounts) | Actionable consistency across Sonarr, Radarr, Prowlarr, and **Lidarr `/ping`** (`radarr_v3_wave17_nested_secret_scrubbing_and_p00b_ping_api_ics` & `arr_compat_gate_allows_unauth_ping_probe_when_enabled_and_guards_other_routes` verified on `test_monarr_web` `6507025c...`; Lidarr parity tracked for completion). |
| **API discovery (`GET /api`)** | `4` | **Required** (consistency across all 4 mounts) | Actionable consistency across Sonarr, Radarr, Prowlarr, and **Lidarr `/api`** (`radarr` & `prowlarr` verified; Lidarr mount parity tracked). |
| **Calendar feeds (`.ics`)** | `3` | **Required** (actionable native iCal export) | Actionable native release-date `.ics` calendar export across TV, Movies, and Music mounts (with explicit key-scoping policy). |
| **Indexer proxy aliases (`/{id}/api`, `/{id}/download`)** | `2` | **Observed / verified alias** (P03) | Mounted and verified at `/prowlarr/{id}/{api,download}` (`P03` record + `prowlarr_indexer_id_download_valid_fetch_and_ssrf_redirect_rejection` PASS on `test_monarr_web` `6507025c...`). |
| **Legacy session & sign-in (`/login*`, `/logout`, SSO)** | `19` | **Denied** (by design) | Monarr native auth/OIDC owns authentication and session lifecycle; legacy per-app forms/SSO routes remain refused. |
| **Legacy web UI catch-alls (`/`, `/content/{path}`, `/{path}`)** | `12` | **Denied / superseded** (by design) | Superseded by Monarr's unified root web UI; legacy app shells are not mounted. |

---

## Wave 4 Consumer Scope Triage Update (14 December 2026)

On Wave 4 authoritative NAS snapshot `source_sha256 = d61fdfe40bafaebf3d0e9625a87bcb2d33932045eccfd2b1e86998855834320e` (`lock_sha256 = 160b1fa1b25bb40e6ba2bf667f9263e03455a0a17e0a3f3f7dada3addf33ad63`, staged `monarr` ELF `800abfa80ea1c78863b00a39c83c68cbc3b4e5e92b07101fde00cc5f803ef3b8`, `xtask` ELF `4591fb50314945aac1a5feb918c519d453afffeab21cbcff2779e641e13d9072`), both independent evaluators (`xtask coverage --json --candidate` == `scripts/arr_coverage.py --json --candidate`, `exact_json_equal = True`) record **`876 / 1,015` case-sensitive pinned HTTP path matches** (`Sonarr 221/226`, `Radarr 220/228`, `Prowlarr 113/118`, `Seerr 100/217`, `Lidarr 222/226`) and **`95 / 95` workflow links (`808` fixtures)** — **static inventory ONLY** (never runtime parity). The `13 December 2026` Step 2 (`850 / 1,015`) triage above is retained intact as the historical pre-Wave 4 record.

### 1. Wave 4 Pinned OpenAPI Matrix Unmatched Operations (`139` / `1,015` — `0` `Required` Remaining)

All `26` previously `Required` pinned matrix gaps (`Radarr 5` `remotepathmapping*` backed by native `TransferRouter` + `Seerr 21` native `Requests`/blocklist/override/catalog-projection/watch-data/media-file routes) closed in Wave 4:

| Legacy Interop Product | Functional Domain | Matched (Static Inventory) | Unmatched | `Required` | `Denied` | `Unknown` (awaiting `P00-D`) | `Unused` (`0` without `P00-D`) |
|---|---|---:|---:|---:|---:|---:|---:|
| **Sonarr v3** | `TV` | `221 / 226` | `5` | `0` | `5` | `0` | `0` |
| **Radarr v3** | `Movies` | `220 / 228` *(+5)* | `8` | `0` | `8` | `0` | `0` |
| **Prowlarr v1** | `Indexers` | `113 / 118` | `5` | `0` | `5` | `0` | `0` |
| **Seerr v1** | `Requests` | `100 / 217` *(+21)* | `117` | `0` | `13` | `104` | `0` |
| **Lidarr v1** | `Music` | `222 / 226` | `4` | `0` | `4` | `0` | `0` |
| **Total (Static Inventory Only)** | Program | **`876 / 1,015`** | **`139`** | **`0`** | **`35`** | **`104`** | **`0`** |

### 2. Wave 4 Extra Non-Matrix Operations (`48` Across `TV`, `Movies`, `Indexers`, `Music` Mounts)

| Role | Count | Wave 4 Verified Status (`d61fdfe4...` / `ea43a29f...`, `d49640cd...`) |
|---|---:|---|
| **Health probes (`/ping`), API discovery (`/api`), calendars (`.ics`) & Prowlarr proxy aliases** | `17` (`8` `/ping`, `4` `/api`, `3` `.ics`, `2` `/{id}/{api,download}`) | **Sonarr** `/ping`+`/api`+`.ics`, **Radarr** `/ping`+`/api`+`.ics`, **Prowlarr** `/ping` (`prowlarr_gate_middleware` checks `ModuleId::Indexers` then allows unauth `GET/HEAD /prowlarr/ping`)+`/api`+`/{id}/{api,download}`, and native `/api/v1/calendar.ics` (real `build_router` scoped auth + Music-only `MediaMusic` album calendar event without TV/Movies/compat) verified PASS (`ea43a29f...`, `d49640cd...`). **Lidarr** `/ping`, `/api`, and `/feed/v1/calendar/lidarr.ics` are mounted in `lidarr_compat::router()` (still requiring `x-api-key` under `lidarr_compat_gate_middleware`, not run in Wave 4). |
| **Legacy session/sign-in (`/login*`) & legacy web UI catch-alls** | `31` (`19` + `12`) | **`Denied` / superseded by design** — Monarr native auth/OIDC and unified root web UI own sign-in and UI delivery. |
