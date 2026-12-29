# Disk space after replacing media

[Documentation](README.md) · [Duplicate review](DUPLICATE_REVIEW.md) · [Back up application state](OPERATIONS.md#3-online-database-backups--sealed-snapshots)

**Removing an 8 GiB file from your library can leave free space unchanged.** A hard link, an open reader or a snapshot may still hold the same blocks.

![The download and library paths share one 8 GiB file. Removing the library link frees 0 GiB while the download link remains.](assets/hard-links.svg)

Check these in order before removing anything else.

1. In **Library → All Media → In recovery**, look for the saved copy. Moving it to recovery preserves the entire file.
2. In **Library → Duplicates**, resolve any [interrupted file checks](DUPLICATE_REVIEW.md#if-cleanup-was-interrupted). Only a confirmed permanent removal contributes to the total below.
3. Compare the recorded size with available space on the device that held the file. Check whether an active torrent, reader or snapshot still uses the data. Keep active seeds and restore points intact.

Monarr approves removal per original file. A ZFS snapshot preserves an entire filesystem at one point in time. Even a verified removal with five other seeders cannot authorize deletion of a shared snapshot.

## Read the storage report

Read `replacement_space` in the authenticated `GET /api/v1/library/storage` response for the history of recorded removals. It cannot authorize any action.

| Field | Meaning |
| --- | --- |
| `files` | Original revisions with committed permanent removal receipts. Staging, moving to recovery, and detaching a transfer do not count. |
| `logical_removed_bytes` | Sum of those file lengths. Count the original once when its library and download names were hardlinked. |
| `available_bytes` | Current filesystem availability for one verified media device. Multiple devices can share a pool, so their free space is never added together. |
| `zfs` | Whether Linux reports a ZFS mount for an inventoried media device. A mount alone cannot confirm a snapshot hold. |
| `physical_reclaimed_bytes` | Unknown unless independent evidence attributes released blocks to these removals. An unrelated write or deletion changes the pool reading. |

A null value means unavailable. Older v1 receipts and archive reviews retain `freed_bytes` for compatibility. That field represents logical file lengths. Historical removal totals are independent of the current target resolution and any proposed policy.

## Check a QNAP host

Run the read-only [snapshot audit](../scripts/verify_replacement_snapshots.py) on the QNAP host with access to `/sbin/zfs` and `/proc/self/mountinfo`. Set `DATASET` to the ZFS dataset name and `MOUNTPOINT` to its absolute mount path. Monarr needs no access to the host ZFS controls. For file checks, supply a private JSON array of original media identities recorded before removal. Each object has a path relative to the dataset root starting with `Public/`, the inode number and the exact file length.

```json
[{"relative_path":"Public/Library/example.mkv","ino":12345,"size_bytes":123456789}]
```

```sh
python3 -B scripts/verify_replacement_snapshots.py \
  --dataset "$DATASET" --root "$MOUNTPOINT" < original-identities.json
```

The audit checks the mounted dataset and the snapshot list, rejects symlinks, and looks for an absent live name with matching path, inode and length in read-only snapshots. It counts each matching inode once. An unexamined snapshot has a null count. A missing witness cannot prove that no other hardlink, snapshot, clone or reader holds blocks. Never infer a deletion policy from this output.

## Prevent recurring holds

* For a software-only rollout, back up the application state and the previous binary. Avoid taking a new whole-library snapshot solely for that rollback.
* When a media migration needs a checkpoint, identify its owner, rollback window, paired datasets and independent backup before creating it. Review it after the rollback window. Keep unresolved checkpoints.
* For a new storage layout, place media downloads and their library hardlinks together on a separate filesystem from long-lived application backups. Crossing filesystems breaks hardlinks. Do not move a live seed to change its snapshot coverage.
* Check every original tracker, client, reader, replacement and recovery dependency before retiring a file. Keep unknown counts and fewer than five other seeders protected. A dataset-wide retention change also affects historical versions of unrelated files and requires a separate recovery review.
