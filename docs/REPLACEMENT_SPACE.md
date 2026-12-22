# Disk space after replacing media

Monarr approves removal per original file. A ZFS snapshot preserves an entire filesystem at one point in time. Its lifetime and rollback scope are independent of an episode or movie. Even a verified removal with five other seeders cannot authorize deletion of the shared snapshot.

## Read the storage report

The `replacement_space` field on `GET /api/v1/library/storage` describes recorded removals. It cannot authorize any action.

| Field | Meaning |
| --- | --- |
| `files` | Original revisions with committed permanent removal receipts. Staging, moving to recovery, and detaching a transfer do not count. |
| `logical_removed_bytes` | Sum of those file lengths. Count the original once when its library and download names were hardlinked. |
| `available_bytes` | Current filesystem availability for one verified media device. Multiple devices can share a pool, so their free space is never added together. |
| `zfs` | Whether Linux reports a ZFS mount for an inventoried media device. A mount alone cannot confirm a snapshot hold. |
| `physical_reclaimed_bytes` | Unknown unless independent evidence attributes released blocks to these removals. An unrelated write or deletion changes the pool reading. |

A null value means unavailable. Older v1 receipts and archive reviews retain `freed_bytes` for compatibility. That field represents logical file lengths. Historical removal totals are independent of the current target resolution and any proposed policy.

## Check a QNAP host

Use the read-only [snapshot audit](../scripts/verify_replacement_snapshots.py) on the host. Monarr needs no access to the host ZFS controls. For file checks, supply a private JSON array of original media identities recorded before removal. Each object has a path relative to the dataset root starting with `Public/`, the inode number and the exact file length.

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
