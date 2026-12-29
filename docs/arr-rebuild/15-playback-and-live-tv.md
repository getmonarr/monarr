# Phase 15 · Serve libraries and run live channels

[Phase index](README.md#delivery-sequence) · [Remaining work](#remaining-work) · [Recorded checks](#recorded-checks) · [December evidence](evidence/p15-candidate-2026-12-13.md)

**Can one viewer stop playback without interrupting another viewer or a scheduled recording?**

Depends on [P07](07-tv-and-movies.md) and [P09](09-post-processing.md) · Media server, Plex, Live TV and player maintainers

A viewer may play only an authorized edition or channel. Every byte, subtitle, seek, progress update and recording belongs to a known session or job. Library availability, remote visibility and current playability are separate observations.

[Native library playback](../NATIVE_PLAYBACK.md), [live TV and DVR](../NATIVE_DVR.md) and [offline video export](../NATIVE_MEDIA.md#local-media-and-book-commands) share Rust media components. Explicit FFmpeg profiles, hardware encoding, network broadcast video transcoding and unsupported formats still need the compatibility tool.

## Execution sequence

[Delivery plan](DELIVERY.md) · [Playback and recording risks](CONSOLIDATION_AUDIT.md#before-expanding-catalogs-and-automation)

An authorized path can hold different bytes by encoder startup. Bind permission and file identity at each read. Use P07 publication and P09 processing evidence for the selected media. Reuse P14 feed playback cases where relevant. Use P08 identities for remote accounts and P02 ownership for recording. Keep existing server routes available during rehearsal.

**Next check.** Close P15-B on the served player. Compare actual decoded playback for clients with and without native HLS support.

## Remaining work

1. **P15-A and P15-B · Prove the player path.** Cross [server delivery choices](../../crates/monarr-mediaserver/src/playback_plan.rs) with [browser capability checks](../../crates/monarr-web/src/ui/player.js). Cover direct play, remux, audio conversion and video transcode including incompatible MP4. Supply a tested fallback or mark the client combination unsupported. Check full, range and unsatisfiable reads, timestamps, subtitles, resume, revocation and file replacement on real media.
2. **P15-C · External readers.** Compare Plex, [Jellyfin](../../scripts/verify_jellyfin_server.py) and [Emby](../../scripts/verify_emby_server.py) using equal remote IDs on different servers. Lose a refresh response and truncate an inventory. Preserve per-user watch progress and withhold false availability or deletion.
3. **P15-D and P15-E · TV and playout.** Exercise guide changes, competing viewers, a single available tuner, recording interruption, remux, VOD publication and the scheduled channel across a clock change. Match the decoded offset to the guide. Verify ownership before handing the recorder to P13-E.
4. **P15-F · Resource recovery.** Combine [browser playback](../../scripts/verify_tv_ui.py), [globe interaction](../../scripts/verify_globe.py), repair and recording. Measure first frame, seek, stalled time, encoder children, context recovery and retained memory. Repeat on selected device acceleration and software fallback. P17-D owns the sustained target comparison.

**Exit.** Record a verdict per client, codec, subtitle and device path. A stopped or unauthorized session cannot read more bytes. An independent viewer must remain unaffected and all resources must drain.

### Recorded checks

| Task | Recorded evidence · 12–13 Dec 2026 | Action | Exit proof |
|---|---|---|---|
| P15-A | **[Scoped pass](evidence/execution-2026-12-12.md#protected-seeds-and-active-viewers)** · The next HLS chunk stopped after revocation, seek, stop or file replacement. A second viewer kept independent playback and progress. | Carry the revision verified by [open_playback_source](../../crates/monarr-mediaserver/src/lib.rs) through encoder open, [HLS session reuse](../../crates/monarr-mediaserver/src/hls.rs), seeking and progress. Recheck the viewer's grant on each request. | Swap a file before encoder open, then revoke access after a seek. No replacement bytes or private metadata reach the viewer. A second user cannot read the session or update its progress. |
| P15-B | **[Partial](evidence/execution-2026-12-12.md#browser-resume-and-synchronized-tracks)** · WebKit selected HLS automatically and showed the expected cue after seeking and resuming. Hardware paths and resource contention still need qualification. | Exercise the R09 [served player](../../crates/monarr-ui/src/player.rs) against real HLS output. Use R02 inspection and R06 subtitle timing to select direct play, remux or conversion. Share R01 admission with repair. | Compare decoded timestamps across seek, captions and resume. Verify 206 and 416 responses, one progress record and zero leaked children. Record software and hardware results per device. Repeat on a verified P14 archive when R07 supplies the selected format. |
| P15-C | **[Scoped pass](evidence/execution-2026-12-12.md#viewer-state-and-refresh-isolation)** · Jellyfin and Emby retained scoped watch state. Two servers sharing every remote item ID got one refresh each. Incomplete pages cleared current observations and blocked refresh. | In parallel, extend [Plex reconciliation](../../crates/monarr-plex/src/lib.rs) and qualify Jellyfin and Emby separately. Link server, library, viewer and edition before forwarding refresh or history to P16. | Reuse a remote ID on two servers. Replay a refresh and truncate one scan. No cross-server match, repeated grab or cleanup follows. |
| P15-D | **[Scoped pass](evidence/execution-2026-12-12.md#calendar-and-tuner-recovery)** · Two viewers and one recording shared a tuner. Interrupted remux, competing ownership and VOD replay preserved the correct output. | Reuse [DVR recovery](../../crates/monarr-livetv/src/dvr.rs) and [VOD registration](../../crates/monarr-livetv/src/vod.rs). Reconcile guide revisions and tuner reservations before capture. | Two viewers and a recording respect the tuner limit. Interrupt remux and repeat VOD import. One playable registration survives or the original stays recoverable. A conflicting owner keeps its file. |
| P15-E | **[Scoped pass](evidence/execution-2026-12-12.md#requests-playout-and-cold-restore)** · Guide and tune used the same verified schedule. Real decoding recovered the expected offset across a clock change and fallback hid the missing title. | Build library playout from one versioned schedule shared by the guide and stream. | Restart mid-program across a timezone transition. The decoded offset agrees with the guide. A missing source selects the approved fallback without exposing its title. |
| P15-F | **[Scoped pass](evidence/execution-2026-12-12.md#selection-and-recovery-under-load)** · Eight Chrome runs recovered the selected peer and route. Frame and retained heap comparisons showed no orphan callbacks. | In parallel, compare the R09 [on-demand globe](../../crates/monarr-ui/src/bin/monarr-globe/main.rs) with the reference using fixed synthetic peer positions. Exercise reduced motion, keyboard and touch controls, graphics context loss and reopening. | Routes and selection recover with no orphan render loop. Compare frame times and retained memory. R10 measures startup and on-demand assets separately. Keep the current browser bindings for any unproven behavior. |

On mismatch drain affected sessions, restore the last verified lineup and preserve captures. Keep P16 retirement blocked where playback or ownership evidence is stale.

## Starting evidence

The [Rust player](../../crates/monarr-ui/src/player.rs) handles session state, speed, captions, seeking, progress and HLS ownership with [browser bindings](../../crates/monarr-web/src/ui/player.js). [Phase 9 Chrome checks](../RUST_CONSOLIDATION.md#other-compatibility-checks) exercised direct WAV and MP4 playback, speed, keyboard controls, WebVTT and progress. Browser HLS ownership was simulated. Test native HLS and hardware encoding independently.

The [Phase 8 container run](../RUST_CONSOLIDATION.md#final-nas-run) decoded 15 HLS segments and 13 after seeking. [Phase 9](../RUST_CONSOLIDATION.md#nas-repair-and-playback) exercised authenticated playback during repair, including a suspended separate worker and byte-range checks. These results cover generated files and software encoding. Preserve the [DVR recovery cases](../USENET_AND_RUNTIME_PLAN.md#evidence-and-limits). Qualify actual devices and [Plex](../../crates/monarr-plex/src/lib.rs) identity, playback and library visibility independently.

Consolidation workstream 9 owns the player and globe port. Qualify user-visible behavior against the served bundle. Resolve [file IDs](../../crates/monarr-db/src/catalog.rs) and [watch progress](../../crates/monarr-db/src/ecosystem.rs) through the same active, authorized revision as import. Exercise an old ID after supersession, revoked visibility between range requests and a cross-profile progress update. Reject each unauthorized access without disclosing a private title. Keep playback responsive under simultaneous offline encoding using the shared kernel budget.

## 15.1 · Connect remote libraries and users

Define a media server adapter with discovery, authentication, per-user libraries, paginated items, file and edition mapping, refresh, sessions, play history and supported write actions. Key external identities by provider, immutable server ID, library and remote ID. Keep provider tokens in the vault. Link accounts through P08 with explicit consent. Match files by external identity and validated root translation. Hold ambiguous mappings, including multiple editions in one folder.

Adapt existing Plex calls to the [Plex API](https://developer.plex.tv/pms/). Reconcile scans periodically, since [Plex webhooks](https://support.plex.tv/articles/115002267687-webhooks/) require an eligible account. Implement distinct Jellyfin and Emby adapters, including [Emby playback check-ins](https://dev.emby.media/doc/restapi/Playback-Check-ins.html). Store per-server scan cursors, last complete snapshot and stale state. Deduplicate remote history and locally originated progress by session and sequence. An outage preserves the last known library and pauses dependent cleanup.

## 15.2 · Negotiate playback and close sessions

Follow [Jellyfin's playback modes](https://jellyfin.org/docs/general/post-install/transcoding/). Intersect file probes with device codec, container, resolution, bandwidth, HDR, audio and subtitle capabilities. Return the selected edition, tracks, direct play, remux, audio conversion or video transcode decision and reason. Test tone mapping, subtitle burn-in and optional hardware profiles with actual decoded samples. Cap simultaneous encoders, memory and segment storage. Reject unsupported profiles explicitly.

Issue short-lived, revocable access for the authenticated user, file revision and session. Check ownership for subtitles, artwork, playlist segments, seek and stop. Test proxy and loopback rules separately. Support native HLS and a lazy-loaded Media Source Extensions player where qualified. Use [HLS sequence and discontinuity rules](https://www.rfc-editor.org/rfc/rfc8216) across seeks and restarts. Keep progress in source time across converted segments and resume from the last acknowledged position. Reap abandoned children and release reservations on disconnect.

## 15.3 · Prove IPTV, VOD and recording behavior

The [native live path](../NATIVE_DVR.md) feeds clear TS and eligible multiplexed fragmented MP4 HLS into the channel hub. Browser remux can copy H.264 and AAC or convert AC-3 and E-AC-3 to stereo AAC. The recorder keeps full channel audio when publishing eligible H.264 transport streams to MP4 or Matroska. It preserves the captured TS after a failed conversion or interrupted publication. Matroska timestamps derive from absolute boundaries in microseconds. The synthetic two-hour check covers 44.1 kHz AAC and 24000/1001 fps pictures, including transport clock rollover.

Use [Dispatcharr](https://github.com/Dispatcharr/Dispatcharr) and [Jellyfin Live TV](https://jellyfin.org/docs/general/server/live-tv/) as reference clients and workflows. Extend [source and guide management](../../crates/monarr-livetv/src/lib.rs) with stable provider mappings, manual overrides, guide overlap resolution and explicit time zones. Validate XMLTV, Schedules Direct, M3U, Xtream, HDHomeRun discovery, channel groups and per-user exports individually. Account for upstream slots, shared fanout, stalled sources, failover, provider catch-up windows and subscriber limits.

Carry [DVR](../../crates/monarr-livetv/src/dvr.rs) and [VOD](../../crates/monarr-livetv/src/vod.rs) through P02 manifests. Resolve series rules, duplicate airings, padding, conflicts and preemption before allocating a tuner. Allow authorized in-progress viewing. Preserve raw captures through remux, optional commercial markers and failed registration. Require playable tracks and verified mapping before marking the selected episode available. Reconcile an interrupted VOD download using the original provider identity and byte validator.

Rehearse a [recording](../../crates/monarr-livetv/src/dvr.rs) whose destination is already registered to a different job. A nonempty regular file and a successful upsert alone cannot establish ownership. Before capture deletion, read back the active owner and file identity, verify playable tracks and check the durable completion record. Preserve the original capture on mismatch or interruption.

## 15.4 · Implement library-backed playout

On Unix, eligible scheduled MP4 and Matroska files use the handoff's verified descriptor. Rust sends timed TS to TV clients and fragmented MP4 to the browser. The browser's software transcode option can seek into supported local media and encode H.264 with stereo AAC. The first chunk must be ready before HTTP success. The admission lease stays with the producer during conversion. See [eligibility and limits](../NATIVE_DVR.md#compatibility-and-recovery).

The [virtual source branch](../../crates/monarr-livetv/src/ingest/mod.rs) updates sync status. [Tunarr](https://github.com/chrisbenincasa/tunarr) also schedules library content. Persist channel revision, permitted source files, ordered or seeded random slots, filler, timezone and an immutable published schedule. Generate guide and media from that same schedule. Compute the current program and offset from wall time on tune and restart. Deliver a defined fallback for missing files, with no private metadata exposure. Swap revisions at a program boundary.

## Local exit and rollback

Run focused local checks using generated media, isolated mock servers and the shared cache.

```sh
cargo test --locked -p monarr-plex coalesces_burst
cargo test --locked -p monarr-livetv --lib -- native_transport dvr_interrupted_remux_recovers_once_and_preserves_conflicting_owner
cargo test --locked -p monarr-mediaserver real_ffmpeg_hls -- --ignored
cargo test --locked -p monarr-livetv --test livetv_integration real_ffmpeg_dvr -- --ignored
```

The two ignored checks above exercise external compatibility tools. The native transport checks use a local fixture and a loopback HLS server.

Require two users isolated across seek and token rotation, correct 206 and 416 responses, subtitle timing, one resumed progress record and no leaked sessions. Test a daylight-saving transition, lost guide refresh, two viewers sharing a tuner, simultaneous recording, failed remux, repeated VOD import and restart mid-program. Compare decoded timestamps with the published guide. Record each client and device version. Keep untested combinations unclaimed.

On regression disable the affected adapter or profile, restore the previous lineup, drain sessions and preserve recordings, cursors and mappings. Keep existing servers running through [P18](18-cutover.md).
