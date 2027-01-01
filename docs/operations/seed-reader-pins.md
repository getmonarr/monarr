# Keeping active seeds available during storage restarts

MonarrBT keeps a read-only descriptor open for each distinct payload inode used by its admitted jobs. A season pack, a single episode and other tracker jobs can share that descriptor. A storage-only restart leaves those readers open. The descriptor consumes one process file slot, creates no file name and stores no additional payload bytes.

## What survives

| Event | Expected behavior |
|---|---|
| Storage process stops while MonarrBT remains up | Already admitted jobs can serve verified pieces, including multi-file reads across relative paths and object IDs. New storage admissions wait for the broker. |
| Storage comes back with the original pool and journal | New bindings can be checked again. Existing open readers continue to refer to their original inode. |
| MonarrBT itself exits | Its descriptors close and peers lose their connections. Prefer starting the broker first. If its socket is absent or refuses connections, jobs with [explicit restart permission](../../crates/monarr-bt/README.md#optional-restart-permission) wait for storage. This requires both `seed --resume-on-restart` on each job and `serve --resume-seeding` on the next boot. Inspect `waiting_for_storage`, `resume_failures` and actual sessions. Verify a fresh peer read on each tracker. |
| A piece fails verification or a read is short | MonarrBT holds the job. Inspect the original media and reverify before resuming. Never copy or replace a file to force a retry. |
| A job must stop | Retire it through MonarrBT. A storage detach prevents new pins on that binding but cannot recall a descriptor already held by a running process. Other jobs can still hold the same file. |

Plan the open-file limit for the number of distinct payload inodes plus peer sockets, temporary admissions, control requests and other open files. If pin acquisition fails, investigate the broker, receipt and descriptor limit. There is no file-copy fallback. A pin cannot protect against device failure or changes by another program writing outside the managed storage rules.

## Before reporting a complete seed

Before starting, accepting a start, sending an ordinary tracker update or telling a new peer the whole file is available, MonarrBT checks all real files through the original open descriptors. This includes unrequested episodes. It compares device, inode, length, modification time and change time. Reading a file only changes its access time, which does not trigger a scan.

On a timestamp change it rechecks that file against the original SHA-256 receipt in chunks of up to 1 MiB. A new library hard link can trigger this read without interrupting the original peers. A change elsewhere during verification causes another comparison. Three unstable scans, a length change, a read failure or a digest mismatch hold the registration. Once the broker is offline these checks still work on the open descriptors. The [implementation](../../crates/monarr-bt/src/bin/monarrbt/verified/freshness.rs) assumes reliable filesystem timestamps and exclusive managed writes. It cannot detect an external edit that leaves all observed metadata unchanged. Peer data still requires piece verification.

A confirmed content failure, including during recovery after a cold start, withdraws permission to restart the affected tracker session. A missing storage socket alone leaves that permission intact. After repair, inspect the held job, recheck the data and separately authorize seeding again. An already sent tracker message cannot be recalled. A permitted stop tells the tracker to remove the session.

## Recovering after a tracker wait

An active session can lose permission to serve while its tracker is busy. MonarrBT withdraws the peer list, closes peer connections and observes the saved delay. Before a new availability update it rereads each piece from the open descriptors. Allow time for a complete read, especially for large packs. The verifier releases its reader permit between pieces. Opt-out or retirement cancels the retry.

If the data fails verification, the affected job goes on hold and the session withdraws its restart permission. A failed pack proof or repeated pack registration also checks for damage to the active job. A storage outage can prevent a fresh proof while the live pinned files remain healthy. Review the original file identity, controller state and tracker response before any reactivation. Once authorized repairs are complete, recheck the registration. Sharing requires a separate decision. A successful recheck alone does not start a stopped session.

## When a download would recreate a shorter file

A 32 KiB episode might also be the first 32 KiB of a longer release. A crash or a short write could leave the longer download at exactly 32 KiB. Checking only the planned final size misses that temporary second copy.

The [storage writer](../../crates/monarr-storage/src/payload/store/writer.rs) checks the lengths that each append can expose **before writing**. A [size index and byte comparison](../../crates/monarr-storage/src/payload/store/prefix.rs) cover registered files and physically complete transfers that have yet to finish journal updates. On retry the broker verifies the bytes already on disk and checks only the lengths the remaining append can expose. A match holds the transfer. Existing readers stay attached to their original files.

A single append can cross many registered lengths. The broker checks the proposed suffix first, then compares up to eight matching sources at a time. It reads the first and last parts of the existing prefix before scanning the interior. Candidates share that read of the incoming file. Every candidate still needs a byte comparison or a confirmed difference. A catalog fingerprint alone cannot exclude an original that has changed on disk. An open error, short read or observed change holds the operation. Plan for up to eight simultaneous comparison descriptors in addition to ordinary broker operations.

A second case involves three releases. Both A and B start with episode E. A pauses at exactly E’s length, even though its declared length is greater. If E is a registered file, an outstanding claim or a protected identity, B must stop before also reaching E’s length. The broker measures A’s actual length, including a partial write that reached disk immediately before a crash. It checks the complete contents before blocking an ordinary shared header.

An interrupted append can make A look longer than E before the storage journal confirms the new length. A power loss could expose E again. The broker now checks every known file length between A's last confirmed byte count and its visible length that the next write to B could reach. That includes the end of B itself. It compares the bytes and the registered file identity in memory. An unrelated file with the same length and header may proceed. On a match, retry A's original block with its proof. The broker checks the bytes already present, writes only the missing suffix and syncs before recording progress. If all the bytes were present, it still syncs and records the block. Never truncate a partial to clear the hold. See the [interrupted-write tests](../../crates/monarr-storage/tests/storage_owner/prefix_races.rs).

An executed direct receive checks the approved sender, recipient and pool before saving a new transfer. On a writable pool Mycelium registers the file identity first. If A is already the whole of E, the broker refuses to create E and remembers its identity across restarts. A direct storage reservation that collides with those bytes also records the identity. B cannot write through that boundary while A is there. Resume A first. If B then reaches the same boundary, finish B before requesting E again. An existing complete E can be reused without allocating anything.

A season preview leaves the journal and pool unchanged. When the member executes a season that needs writes, Mycelium registers all authenticated file sizes and content identities in one transaction before starting any episode. The broker stores a keyed tag and length for each distinct identity. It creates no path, writer or claim for a later entry. The list survives a restart. If A is earlier in the season, a fresh ordered preview can allow A to finish first. A request to fetch E by itself still waits while A is exactly E. Every actual write follows the ordinary checks.

Even if the first request for E comes through an executed season, a collision can leave a protected identity behind without creating a writer. Mycelium validates the complete list and recipient first. A preview or invalid list leaves storage unchanged. Direct resumption of a pre-upgrade partial requires the same protection from a writable broker. A broker lacking that operation must hold the download at its saved offset. Upgrade the original broker in place while preserving the original pool and journal.

If Monarr reports a duplicate risk, keep the original seeds and partial file in place. Check the release and the broker inventory. A genuine longer edition with a matching complete prefix can also be held. A different filename, a staging copy or a forced retry cannot safely resolve this case.

This protection assumes one broker controls all writes to the managed pool. Pause writes before a restore, reconcile the inventory and register returned files before resuming. Unregistered changes made by another program between checks fall outside the guarantee.

## When two native jobs share a file

A pack and an episode can refer to the same directory entry. The embedded engine checks the bytes covered by the new job before admitting a shared file, even if a caller requested a hash skip. A missing shared destination is held while a paused job owns it. A move, rename or removal that would displace a shared name fails before stopping the incumbent. Remove only the unwanted torrent reference and retain its data. A separate hard link may move independently when the original name stays available. A magnet display name alone never establishes a file path.

On startup the native engine also records overlapping paths from older saved jobs. An attempted write through an overlapping path must stop the writer while the verified reader continues. The broker stores the on-disk spelling of admitted names. An ambiguous spelling for two hard links requires the exact name. These checks complement the broker. Keep new acquisitions inside a managed pool if they require one physical file per content identity.

## Legacy native readers during enrollment

The embedded native engine can keep an already verified Unix seed serving when the original file enters a managed pool. Its [live file map](../../crates/monarr-bt/src/storage_io/incumbent.rs) remembers the device, inode, length and modification time seen before enrollment. An enrolled reopen after descriptor eviction must match all four. Before releasing the requested bytes the engine verifies the entire containing piece and returns only the bytes read during verification. A compacted seed can reload the original metainfo after checking its infohash. This adds disk reads on cache misses.

That read permission lives only in the original in-memory map. It grants no writable handle, new job, manual reactivation or permission to restart the legacy job. A fresh legacy process holds enrolled paths. Before any planned restart, establish an approved [standalone restart and tracker handoff](../../crates/monarr-bt/README.md#optional-restart-permission). Avoid overlapping sessions for the same tracker and infohash. If an uninterrupted handoff cannot be demonstrated, keep the existing installation running and leave its files outside enrollment.

## Compare the original seeds before and after a change

The [independent Unix inventory tool](../../scripts/audit_mycelium_pool.py) opens files read-only, needs no broker or journal access and never enrolls a directory. Choose the same member's complete payload root on both runs. Leave readers serving, suspend new writes and wait for any active changes to settle. Allow for one full sequential content read per distinct inode at each measurement. Use a fresh private directory **outside** the pool for the reports. Run the first command before enrollment or a planned change and the second after it.

```sh
umask 077
set -C
python3 -B scripts/audit_mycelium_pool.py --root "$POOL" > "$REPORTS/before.json"
# After the reviewed change, with writes quiescent again
python3 -B scripts/audit_mycelium_pool.py --root "$POOL" --compare "$REPORTS/before.json" > "$REPORTS/after.json"
```

Check the exit code before proceeding. Exit 0 means the observed inventory passed. Exit 2 reports duplicate physical files or loss of an original name, identity or contents. Exit 1 means the comparison could not be verified. Hold new work on either failure. Preserve original paths and resolve the discrepancy with the owners. Keep the reports private. They contain file sizes, equality relationships and salted identifiers. Protect the original report separately. Its checksum detects accidental edits only.

The tool checks two directory traversals, includes hidden files, validates the pool marker when present and rejects external hard links, symlinks, unsupported entries, different devices and observed changes during a scan. It compares each original name, device, inode, length and SHA-256. A new hard link increases `names` and `extra_aliases`. A new distinct file increases `physical_files`. `logical_bytes` sums file lengths once per inode. Compare all additions against approved manifests and the broker journal. The tool has no way to tell whether a new file is authorized, complete or still a partial.

The two observations cannot see a temporary file removed between scans, an anonymous object, a snapshot or a write restored before the second run. Keep independent continuous tracing and peer checks for release qualification.

## Publishing into a library

Before receiving new payloads, the broker compares the physical files in the enrolled root with the object and writer journal. It counts hard-linked names once. Unclassified files, including hidden files, a missing recorded inode or a conflicting partial length hold new acquisitions. Existing verified reads remain available. Register known complete files individually through the broker. Keep unknown fragments in place for investigation. Never adopt a partial as a finished release to clear a hold.

The writer checks the committed prefix again before its last block. This costs an additional sequential read of the prefix. It prevents an in-place change to earlier blocks from turning a valid final append into a second copy of a different release. Keep all other writers out of the pool for the entire transfer.

For enrolled pools, bind through the broker. Keep the download path, library path and any aliases on the same filesystem inside the pool. Check device and inode for every entry, including each season-pack member. Overlapping tracker layouts can have different file names, offsets and piece hashes while using the same physical files.

Outside enrolled pools, Monarr's media manager enforces strict hardlinks on known torrent imports, including associated subtitles. A configured Copy or Reflink preference produces a warning and an actual hardlink. The storage API rejects direct requests to copy or clone a known torrent. Cross-filesystem imports must stop. The original seed remains in place. A validated extracted video outside the pool can follow the archive import policy only when the processor can distinguish it from the torrent's payload files.

Legacy detection relies on transfer provenance and indexed file identities. An arbitrary unindexed file presented without any transfer metadata cannot be identified reliably. Enroll and verify existing files before enabling new acquisitions. Do not mix independent writers with a managed pool.

## Local trust boundary

Use the [local service configuration](../MYCELIUM_LOCAL_SERVICES.md) with an isolated OS account and a private socket directory. Both endpoints verify the Unix peer's UID. All processes with access under that identity are trusted locally. The socket protocol does not authorize network peers or independently isolate applications running as the same user.

For an existing, complete owner binding, `Client::pin` asks the broker to inspect the file under its enrolled root. The broker checks its stored identity and content commitment, opens a read-only file and sends the descriptor over the same Unix socket using `SCM_RIGHTS`. The client checks the access flags, regular-file type, link count, device, inode and size and sets close-on-exec. The broker never returns a root path in the response. A process holding a descriptor may still be able to query a path using local OS facilities.

The recipient checks the descriptor against the job's receipt. MonarrBT verifies the relevant torrent pieces on each read. A pin grants no writer lease, ability to publish a release or reward eligibility. A pending transfer cannot be pinned. Keep both services updated together.

## Checking a season pack

The broker keeps one [proof tree](../../crates/monarr-storage/src/payload/store/content.rs) and a bounded [in-memory record of verified digests](../../crates/monarr-storage/src/payload/store/digests.rs) for up to 4,096 physical files. Switching from an episode to its neighbors and back can reuse a previous full measurement on `Inspect` and `Pin`. The record contains the file stamp, SHA-256 and Merkle root. It stores no file data, paths, permissions or handles. A restart discards it.

Each request still verifies the pool and current owner binding, reopens the enrolled file under the pool root and checks the journal's device, inode, length and content commitment. Both modification time and change time, including their subsecond parts, must match. A changed stamp or eviction requires measurement again. A new inode cannot substitute for the original one even with identical contents. Direct broker reads and proofs use the actual tree checked against the journal and reject a stamp change. Creating a binding, admitting a file and reserving a writer still use their original full checks.

Use a single trusted writer on a filesystem with reliable file identities and change timestamps. Coarse or stale metadata and changes by another privileged writer can invalidate that assumption. Keep checking the real pieces on every serving path. Neither an inspection nor a pin establishes a fresh full read or continuous availability. The [broker tests](../../crates/monarr-storage/src/payload/store/measurement_tests.rs) cover restart, repeated episode access, changed bytes with a new stamp, a replacement inode, wrong pool and withdrawn bindings.

## Recover storage metadata

Keep the original pool, its marker and every payload name in place. The storage backup consists of a consistent SQLite snapshot of `payload.db` and the matching `lookup.key`. Keep both private, with mode 0600 in a 0700 directory on Unix. A copied main database file may omit uncheckpointed WAL commits. The isolated test stops the broker and uses SQLite `VACUUM INTO` to capture a consistent database. It restores only those two files to an empty state directory. Do not mix in WAL files from another snapshot, overwrite good state, or copy any payload for this drill.

Fresh pools start at journal version 2. The first new protected identity from a direct receive, conflicting reservation or season plan advances the journal to **version 4**. Older brokers refuse v4, so retain a compatible binary for rollback. Replaying known identities leaves the allocation marker unchanged. The protection records persist even if a member pauses or abandons a request.

The [broker](../../crates/monarr-storage/src/payload/store/protection.rs) checks the protected records at startup. A keyed seal binds the ordered lengths and content tags to this pool and allocation generation. The broker advances the seal and generation in one SQLite transaction. It scans the complete set on opening or adding protected identities. Ordinary reservations reuse the verified digest. No payload is added to the journal.

A new allocation changes a random generation in the same journal transaction as the claim. The broker then syncs that generation to the original marker inode before creating the destination file. The marker must stay with the data during journal recovery. Check `monarr-storaged --socket PATH status` before restarting acquisitions.

| Observed state | Response |
|---|---|
| Current journal and matching marker | Check the pool ID, object IDs, owners and physical file identities. A resumed writer must revalidate its prefix and obtain a fresh epoch. |
| `write_hold=journal_marker_mismatch` | The broker refuses mutations, including adoption of any unidentified partial files. Existing verified bindings remain readable. Preserve the files, marker and journal. Restore the matching state if available. A torn marker or missing matching journal needs manual reconciliation. |
| `write_hold=legacy_journal` | Version 1 has no independent allocation record. The broker keeps its schema and marker intact and can read verified files. Direct acquisitions remain disabled even when requested. There is no automatic conversion. |
| `write_hold=legacy_protections` | Version 3 predates the integrity seal. Keep serving verified readers while [auditing the legacy journal](#upgrade-an-audited-v3-pool). |
| `write_hold=protection_integrity` | Keep writes disabled. Preserve all original files and compare the journal against a trusted consistent snapshot with the same allocation generation. The legacy approval command cannot reset a damaged seal. |
| Wrong pool, wrong key or missing enrollment identity | Startup fails. Locate the original journal and key for this exact pool. |

This generation detects a journal predating a newer allocation when the original marker remains in place. It cannot detect a coordinated rollback of both marker and journal. Binding-only changes do not advance the generation. Verify current owner and release permissions separately after any recovery.

## Upgrade an audited v3 pool

Stop new acquisitions and keep the original broker state and marker together. Start the new broker on this exact pool with its usual `--allow-writes` configuration. The legacy hold blocks mutations until approval. Check that the reported pool ID matches the separately recorded enrollment. Preserve the journal and key before upgrading.

A version 3 journal has no seal. A missing episode record may already be absent at upgrade time. Check all protection entries against an independent record of the intended set, including paused or abandoned work. A new copy of a damaged journal cannot establish that history. Where a trusted, self-contained v3 SQLite backup of the same allocation generation is available, the [comparison tool](../../scripts/audit_mycelium_protections.py) checks those rows, the pool identity and the generation. It reads the current journal including committed WAL changes. It prints counts only and never approves an upgrade.

```sh
monarr-storaged --socket "$SOCK" status
python3 -B scripts/audit_mycelium_protections.py \
  --journal "$STATE/payload.db" --trusted-snapshot "$TRUSTED_V3_DB" --expected-pool-id "$AUDITED_POOL_ID"
```

If the comparison fails or the complete history cannot be established, retain the hold. Both inputs must be private, owned by the operator and have one name each. The comparison checks for commits during the read. It cannot lock the interval between review and approval. Keep the same broker running, exclude other writers and use the same previously recorded pool ID for both commands. Restart the review after any change or broker restart.

```sh
monarr-storaged --socket "$SOCK" seal-v3 "$AUDITED_POOL_ID"
monarr-storaged --socket "$SOCK" status
```

A successful approval advances the generation and enables the v4 checks. The seal starts at approval and cannot prove earlier integrity. If the response is lost, check status before taking further action. Wrong-pool requests, replay and attempts to reseal a damaged v4 journal are refused. Verify both seed readers and resume each original claim at its saved offset. The [offline upgrade rehearsal](../../scripts/release/mycelium_bundle.md#exercise-an-upgrade) uses generated media only.

## Verify in isolation

From the repository root, use synthetic fixtures and the local toolchain.

```sh
~/bin/cargo-turn test --offline --locked -p monarr-storage --lib payload::wire::pin
~/bin/cargo-turn test --offline --locked -p monarr-storage --test storage_owner
~/bin/cargo-turn test --offline --locked -p monarr-bt --test standalone
```

The storage process test checks descriptor identity, refused writes, partial and corrupted data, reattachment and reads with the broker down. The standalone BT tests exercise actual piece requests. Run these checks on each deployment OS and filesystem before scheduling maintenance.
