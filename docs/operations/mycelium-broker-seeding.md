# Serving an existing storage object through Mycelium

**Unix qualification only.** An operator can register a completed single-file or season-pack hybrid torrent for read-only service by the embedded SwarmNoise transport. MonarrBT keeps its independent tracker sessions and storage bindings. This option creates no new payload path. For a standalone profile, the [one-use responder](mycelium-responder.md) uses the same storage approval format with a narrower protocol. The standalone responder also requires [a signed binding for each real file](mycelium-responder.md#check-the-members-receipts) in the assigned profile before catalog import or proof. Only the embedded reader uses the environment settings below.

## Rehearse on a disposable pool

Run `python3 -B scripts/verify_mycelium_rewards.py --managed` from the repository root. The [verifier](../../scripts/verify_mycelium_rewards.py) builds the local programs, creates private test directories and starts two HTTP trackers on loopback. The [pool fixture](../../scripts/mycelium_service_pool.py) writes a generated file once, adopts it into storage and opens two MonarrBT jobs. Each tracker supplies a different TCP peer. Those peers request blocks throughout the wallet test. Each tracker checks the uploaded total, the peer identity and the final stopped announcement.

The [recipient](../../crates/monarr-swarm/src/bin/myceliumd/service_probe.rs) creates a separate signed Mycelium release for the same bytes. It starts the real transport in a test process, uses the same storage object and checks the ordinary piece protocol and the proof protocol. It first asks the fixture to terminate the disposable storage process. Both MonarrBT peers must receive a fresh block through their existing handles before the fixture can restart storage. The Mycelium peer must receive a refusal and the job must stay paused after restart. A separate check withdraws only the synthetic Mycelium binding while both tracker jobs still have access. The Mycelium peer must again receive a refusal. A fresh transport without an approval must also fail to recheck the seed. After authorized resume, two observer identities collect signed observations and a separate process allocates a test reward. See [the wallet checks](mycelium-rewards.md#rehearse-locally).

The fixture monitors directory entry changes in the pool and the recipient's legacy seed directory, compares the original inode, checks the link count, rehashes the original and checks storage inventory. The observers retain no payload files in their seed directories at inspection. These observations cover the monitored paths during this run. They cannot exclude writes elsewhere by arbitrary programs, certify every filesystem or establish continuous availability from two samples.

### Rehearse a season pack

Run `python3 -B scripts/verify_mycelium_rewards.py --pack`. The two MonarrBT jobs serve the same three files as Mycelium. The tracker torrent has consecutive episode bytes and requests that cross file boundaries. Mycelium uses an independently hashed private hybrid torrent with padding. The fixture checks the first and last episodes as well as the final piece of the middle episode. The middle file alone supplies the measured reward. The [wallet rules](mycelium-rewards.md#episode-selection) explain how the approval differs from a whole-season award.

The fixture detaches only the middle binding, then requires a full check before service can resume. All three original paths, file identities and digests must survive. The test watches the pool, the season directory and the recipient's empty legacy seeds directory. A tracker block that crosses two real files and a hybrid piece ending in zeros both come from the original handles. No concatenated season file or on-disk padding is needed.

## Configure an embedded reader

1. Use a **dedicated, private Mycelium profile** on a Unix host with a working live membership and populated catalog. Keep it outside the managed pool. Leave existing trackers and download profiles running with their original settings. The reader needs an existing completed object and an existing Mycelium owner binding in the intended storage pool.
2. Prepare a private absolute directory outside the pool, owned by the service user, with mode `0700`. Use the canonical path. Put `approvals.json` and one `<info_hash_v1>.torrent` per entry there. Use regular owner-only files with mode `0600`, one name each. The list is limited to 1 MiB and each torrent to 16 MiB before protocol validation.
3. Set `MONARR_SWARM_SEED_DIRECTORY` and the absolute `MONARR_STORAGE_SOCKET` **only on that embedded service**. Opening the profile with the directory setting permanently reserves it for broker reads, even if the storage service or credentials are temporarily unavailable. The open refuses a populated legacy seeds directory or existing legacy jobs. Clearing the environment later cannot turn the profile into a downloader. Use a different profile for ordinary transfers.
4. Start the service. In the transfer controls, select **Resume** or **Recheck** for each paused entry. The reader checks the complete file through a broker descriptor before it advertises the seed. A failed check stays on hold. Correct the cause and recheck. Restart the reader to reload the approval list.

Supply a JSON array with one object per torrent. Treat the approval as an operator pin, separate from the member grant and the authenticated catalog. Omit all other fields. Never include a passkey, bearer token, epoch key, signing key, external announce URL or local payload path.

| Fields | Values to supply |
| --- | --- |
| `swarm_id`, `member_id` | Exact active SwarmNoise identity, with the swarm ID in lowercase hex |
| `pool_id` | Storage health response for the intended pool |
| `owner` | Existing Mycelium binding, `mycelium:` followed by 32 hex digits |
| `object_id`, `sha256` | Exact object ID and full-file digest from the broker's owner inspection |
| `device`, `inode` | Exact unsigned integers from the same inspection. Preserve integer precision |
| `info_hash_v1`, `info_hash_v2` | Lowercase hashes of the private Mycelium torrent in the active catalog |

A single-file entry must be a nonempty hybrid with the expected swarm source, piece length, file root, size and both torrent hashes. A private tracker torrent is a separate job. Keep its original metainfo and bytes unchanged. For packs, use the binding list below. The existing [storage and season tests](../MYCELIUM_LOCAL_SERVICES.md) also exercise receipt recovery, library linking and interrupted acquisitions. A standalone `myceliumd serve` process uses its own authenticated transfer interface. It does not start this embedded listener or mint rewards automatically.

### Approve all files of a season

Keep `swarm_id`, `member_id`, `pool_id`, `info_hash_v1` and `info_hash_v2` at the top level. Move the other five fields into each entry of a `files` array. Use the exact catalog order. Each entry supplies its own `owner`, `object_id`, `device`, `inode` and `sha256`. Include every real file once, including an episode already used by another torrent. Omit padding entries entirely. Mixing inline fields and an array is invalid.

[Layout validation](../../crates/monarr-swarm/src/peer_transport/layout.rs) requires an aligned hybrid torrent, nonempty real files and the exact virtual padding needed to finish each partial piece. The reader checks the active catalog, both torrent hashes, all paths in order, sizes and file roots. It then verifies each bound object. A partial set or a swapped binding cannot register a complete season. Each full recheck uses a single descriptor at a time and hashes only original file bytes for the object digest. The v1 verifier also checks the synthesized alignment bytes. Each subsequent bitfield or wake checks the full list. An individual read or proof checks the selected bindings again.

## Failure and removal

- [Registration and reads](../../crates/monarr-swarm/src/peer_transport/broker.rs) require the current member, matching active catalog entry, current pool, matching binding and approved filesystem identity. Each piece or proof request acquires a fresh read-only handle. The reader checks authorization again before handing back data. A hold cannot recall bytes already delivered.
- A detected loss of the binding pauses that generation and clears its verified count. A stale response cannot reactivate it. Restore the authorized binding and recheck the whole file. Restart also requires a fresh check. If activation failed before a listener was installed, fix the enrollment and retry startup.
- To withdraw an entry, pause it, remove it from the private approval list, then remove only the torrent metadata. Restart to load the updated list. Leaving the entry in the list can stage it again in the paused state. The storage owner and the other trackers have separate lifetimes. No storage reference needs to be removed to pause this reader.
- The [database](../../crates/monarr-swarm/src/db.rs) retains the original approval and both hashes after removal. A different inode or pool requires a separate reviewed enrollment. A dedicated profile also refuses acquisitions under unrelated hashes, since a new wrapper or a season pack could carry the same file. Never delete reservations to force an import.

Keep release activation on hold pending the [live acceptance checks](mycelium-qualification.md#live-acceptance-in-order). The local run uses a disposable provider, generated leases and epoch material, test identities and a test ledger. It cannot verify current remote grants, independent witness operation, production tracker permissions or available reward budget.
