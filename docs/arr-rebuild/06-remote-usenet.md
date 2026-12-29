# Phase 06 · Retire external Usenet clients

[Phase index](README.md#delivery-sequence) · [Remaining work](#remaining-work) · [Recorded checks](#recorded-checks) · [December evidence](evidence/execution-2026-12-12.md#no-outbound-usenet-routing)

**Can an upgraded installation resume native downloads while leaving an uncertain job with its original owner?**

[Replacement order](../ROADMAP.md#replacement-order) · [Shared recovery](02-durable-jobs.md) · [Native engine](05-native-usenet.md)

**Revised 13 December 2026.** Monarr owns download intake, scheduling, article retrieval, verification, repair, extraction and delivery. SABnzbd and NZBGet have been removed as outgoing clients in normal builds. An application may still send either protocol to Monarr. The only Usenet download owner in a new configuration is `usenet`.

## Execution sequence

The [dependency table](delivery.csv) tracks four completed local checks. Maintain their evidence with the original applications absent.

**Next check.** Keep the four local retirement checks as regression coverage. Reopen only when routing, configuration, queue recovery, credential handling or native publication changes.

## Remaining work

1. **P06-A and P06-C · Fresh and upgraded settings.** Run the [retired client recorder](../../scripts/verify_retired_clients.py) at startup, reload, search, submission and restart. Compare fresh settings and detached legacy imports. No outgoing SABnzbd or NZBGet endpoint, profile, inherited path or credential may become active.
2. **P06-B · Existing work.** Reopen a populated database twice with an unresolved legacy identity. Inject a late completion, retry and stale control. Require unchanged historical owner, file identity and credentials, zero new downloads and no publication.
3. **P06-D · Positive control.** Repeat protected native delivery after relevant changes. Require one accepted intent, bounded article recovery, one verified mapping per output and a held corrupt archive. Exercise incoming compatibility under [P08-F](08-requests-and-compatibility.md#remaining-work).

**Exit.** Preserve the native-only outbound choice. Any legacy traffic or adoption reopens this phase and holds the affected route. The repository result makes no claim about a running installation.

### Recorded checks

| Task | Recorded evidence · 12–13 Dec 2026 | Action | Exit proof |
|---|---|---|---|
| P06-A | **[Scoped pass](evidence/execution-2026-12-12.md#no-outbound-usenet-routing)** · The daemon rejected retired configuration, persisted routes and stale IDs. The four-app recorder stayed silent across restart. qBittorrent remained available. | Remove outbound worker registration, polling, selection, vault resolution and path grants. Test an explicitly enabled legacy queue, a disabled one, a retired default and a stale numeric client ID. | A normal build offers only the native Usenet owner. Active legacy configuration fails with a safe migration message. Disabled entries have no effect. No request reaches an old endpoint. Torrent clients remain available. |
| P06-B | **[Scoped pass](evidence/execution-2026-12-12.md#retired-jobs-stay-held)** · Two restarts preserved old records and file identities. No calls or publication followed stale events, retries or owner collisions. | Seed pending, paused, accepted, uncertain and completed old jobs. Restart twice. Deliver an obsolete event and attempt a retry through both the operator and automated paths. | Historical records and files survive. Pending work stays held. No job is relabeled, reassigned, retried or published. A matching new hash cannot claim old output. No provider traffic occurs for the retired job. |
| P06-C | **[Scoped pass](evidence/execution-2026-12-12.md#provider-and-downloader-separation)** · A mixed offline replay preserved native providers and torrent settings. Shared hostnames did not transfer downloader credentials. | Run offline discovery and configuration generation on a mixed installation. Keep valid native provider settings separate from downloader credentials. Check preview, replay and redaction. | Generated settings contain no external queue, downloader credential, inherited storage grant or live catalog sync for retired apps. A missing provider is reported. Existing provider choices, torrent mappings and the source snapshot are unchanged. |
| P06-D | **[Scoped pass](evidence/execution-2026-12-12.md#protected-native-archive-delivery)** · Native Linux replay recovered the first article and E01 exactly once, rejected corrupt ZIP replay and restored both database copies. | With all four old applications absent, select a protected release from a direct source, drop a reply, restart after a verified article and interrupt the two-episode import. Repeat a failed archive. | One authorization, one accepted intent, one native queue identity and one mapping per verified episode. No repeated completed article, duplicate publication, leaked credential or partial file from the corrupt control. The old queues receive zero requests. |

## Previous evidence and rollback

The [old submission and output tests](evidence/delivery-2026-12-12.md#queue-ownership-and-recovery) and [retry cases](evidence/delivery-2026-12-12.md#protected-feed-retry-and-refusal) document behavior to preserve in native recovery. Their previous passes belong to the old P06 obligations. They do not satisfy the revised tasks. An isolated protocol client can remain in test code to exercise Monarr.

Keep a disposable pre-change database, configuration and matching files. On failure stop the test writer, preserve the uncertain records, restore a separate copy and verify no new effects. Do not switch an installation, import live queue ownership, delete jobs or run a second writer.

### Verified peer handoff

Older peer manifests remain evidence of a specific owner, generation, digest and file set. Preserve those constraints for historical inspection. An old manifest cannot authorize a new native job, a path grant or a fresh import. [Incoming API compatibility](08-requests-and-compatibility.md) is verified separately.
