# MonarrBT local piece service

`monarrbt` serves verified, complete private torrent jobs from an enrolled
`monarr-storaged` pool. It works without Monarr or Mycelium. Its Unix socket
accepts same-user connections and supports local BitTorrent peer sessions.
Tracker announcements and TCP service are off by default. The separate
opt-in path described below serves existing files only. It never writes
payload, starts network downloads, or changes any existing client's settings.

## Run a local owner

Start the storage owner first. Use a private directory outside the pool for
service state, sockets and metainfo. Protect the state directory and backups
as carefully as your tracker credentials. The journal stores raw torrent
metadata for restart verification.

```sh
monarrbt serve --state "$run/bt" --socket "$run/bt.sock" --storage "$run/store.sock"
```

In another terminal, pass the target torrent and the complete files in
torrent order. Omit padding. An absolute path names a file inside the pool.
A relative path is interpreted by the storage owner against the pool root.

```sh
monarrbt --socket "$run/bt.sock" add episode episode.torrent "$pool/e01"
monarrbt --socket "$run/bt.sock" add season season.torrent "$pool/e01" "$pool/e02"
monarrbt --socket "$run/bt.sock" status
monarrbt --socket "$run/bt.sock" piece season 0
monarrbt --socket "$run/bt.sock" detach episode
```

Each job has its own persistent file references. The example verifies the
first episode in two different layouts. The first object ID and file SHA-256
in both admission receipts should match. Detaching the episode releases its
own references and leaves the pack in service. Supply distinct job names for
different tracker sessions. Retry an interrupted admission with the same
job, metainfo bytes and ordered map.

Every admitted job pins read-only descriptors after the broker establishes
file identities. For relative paths and object IDs, the broker transfers
read-only descriptors via the same-user Unix socket. The service checks each
file's device, inode, length and digest and shares descriptors across jobs.
Size the open-file limit for one descriptor per distinct payload file plus
service sockets and temporary admission overhead. A pin failure holds admission.

Existing jobs continue verified reads during storage outages. New admissions,
rechecks and detaches require a live broker. If MonarrBT itself restarts
without storage, jobs with [restart permission](#optional-restart-permission)
can wait for the original broker. For other jobs restore the original broker
and run `monarrbt --socket "$run/bt.sock" recheck JOB` to verify again.
A piece mismatch also requires a recheck. Resolve damaged
media through the storage owner. MonarrBT never creates a replacement copy.

### Compare a season before transferring

A trusted holder can run `monarrbt --socket "$run/bt.sock" pack-proof season`.
MonarrBT rechecks the v1 or hybrid job and returns a comparison digest and file
count. Use an authenticated channel for that digest. Anyone with the file
hashes and torrent layout can reproduce it. It provides no proof of identity,
authority or possession. Keep original tracker torrents private.

The recipient can [preview a season in Monarr](../../docs/MYCELIUM_LOCAL_SERVICES.md#check-the-torrent-before-receiving-a-season)
before acquiring any data. The local `check_pack` request checks the intended
pool, metainfo and layout. The final `add_pack` pins the complete metainfo
digest, then verifies the ordered objects. An exact retry rechecks the same
registration. If a fresh check proves a mismatch on an active job, MonarrBT
holds that job and withdraws its tracker session. An unavailable storage
broker alone denies the new check without cancelling healthy pinned readers.

### Legacy native client

A saved piece list records what passed at the last check. When starting or
resuming an inactive job, the embedded engine rechecks claimed pieces in
place. A complete seed can reuse its last proof when its torrent identity,
file order, lengths, file identities and high-resolution change and
modification times still agree. Skipped files and partial seeds require
verification. Starting with older records may read the full payload
until the next ordinary save includes a current fingerprint.
If a piece fails, the job stays on hold. Inspect the original files and
run Recheck before resuming. A second Resume cannot authorize a repair.
See [the local checks](../../docs/operations/mycelium-qualification.md#checking-saved-seeds-and-tracker-reports).

The embedded native client stays out of enrolled pools. Outside a pool it
can continue reading hardlinked seeds, but a write to a shared inode stops
the affected download. A relocation requires a same-device rename. A known
device mismatch is rejected before the swarm is stopped. If the filesystem
rejects a later rename, the client tries to reverse the earlier renames and
reports any incomplete rollback.

If storage is enrolled while a native seed is already running on Unix, the
[original live reader](../../docs/operations/seed-reader-pins.md#legacy-native-readers-during-enrollment)
can reopen a known file read-only after eviction and verify the whole piece.
Fresh legacy jobs, including automatic recovery after a cold start, remain
held. Qualify handoff before enrolling a live installation.

Existing partfiles remain readable by seeders and rechecks. When a piece
spans a skipped file, its skipped bytes must already match the original
file or an existing legacy partfile. A missing range holds the download
before any portion of that piece is written. Select files along whole-piece
boundaries or include the missing file in the selection. A file backed by
a legacy partfile retains its skipped priority if re-enabling it would copy
bytes back to another path. A writable-directory probe cannot clear these
holds. Verify the selection and file identities before resuming.

## Pair with Mycelium

Add `--mycelium "$run/mycelium.sock"` to the serve command. Inspection and
reading do not claim a new binding. Explicitly adding a tracker job by object
ID acquires a reference after normal verification of its own torrent.

```sh
monarrbt --socket "$run/bt.sock" mycelium
monarrbt --socket "$run/bt.sock" bindings
monarrbt --socket "$run/bt.sock" mycelium-piece "$binding_id" 0 32
monarrbt --socket "$run/bt.sock" add-objects tracker-b other.torrent "$object_id"
```

Use the binding's `id` to inspect its data. Use its `object_id` for direct
reuse on the same broker. Pass `bindings --after CURSOR` when `next` is set.
Range checks are limited to 256 KiB and verify each supporting Merkle proof
against the signed root. Both services and their socket directories must be
controlled by the same trusted local user.

## Authorize a tracker session

Only run this mode for a tracker that permits the installed client and the
specific existing torrent. Leave every incumbent client running with its
original data and settings. Avoid starting a second session for the same
tracker and infohash, including sessions already active in another client.
Check network routing, port reachability, and tracker rules independently.
The tracker learns the announced endpoint and the peer protocol exposes
your endpoint to the selected peers. This mode does not support proxy-only
or encrypted-peer-only policies.

The daemon needs a separate `--allow-tracker` per exact HTTPS origin. Give
the scheme, host, and optional port only. Keep the private path and passkey
inside the protected torrent file. A normal startup and adding files leave
trackers untouched. A second explicit command activates one job. Choose a
specific local interface IP and a dedicated free TCP port for each session.
Use a free forwarded port for stable inbound reachability. Port zero selects
an ephemeral local port. An occupied port fails without changing its owner.

```sh
monarrbt serve --state "$run/bt" --socket "$run/bt.sock" \
  --storage "$run/store.sock" --allow-tracker "$approved_origin"
```

In another terminal, with an admitted job named `episode`, run

```sh
monarrbt --socket "$run/bt.sock" seed episode \
  --tracker "$approved_origin" --listen "$local_ip:$port"
monarrbt --socket "$run/bt.sock" status
monarrbt --socket "$run/bt.sock" unseed episode
```

Activation rechecks all pieces before binding or resolving the approved
origin. The service keeps MonarrBT's existing tracker-policy interlocks and
rejects redirects, reserved announce fields in metainfo, and nonpublic
destinations. It pins the checked DNS results to a session-specific HTTPS
client with certificate validation and no ambient proxies. The client uses
the configured source address for tracker and TCP traffic. System DNS
resolution uses the host resolver. Configure and verify the host's network
policy before enabling this mode.

Each active job has an independent TCP socket, peer ID, session key, tracker
ID and counters. The owner sends `started` with zero left and zero downloaded.
Only completed peer block writes advance uploaded bytes. Reusing an existing
file never emits a `completed` event. Follow-up announces respect the larger
of the tracker interval, its minimum interval and one minute. Peers must come
from the latest tracker response. The service dials up to 16 exact listed
public endpoints in its address family. Incoming connections require the
listed source IP **and** port. Clients whose outgoing port is ephemeral must
accept an outbound connection from this service. A peer also needs the correct
infohash. A tracker listing is endpoint authorization, with no cryptographic
proof of an individual peer's identity. Refreshed peer lists retire revoked
endpoints. Private sessions use plain TCP without DHT, PEX, LSD, uTP, WebSeeds,
extensions or automatic port mapping.

For a private seed, a successful start or refresh needs HTTP 200, a valid
bencoded dictionary, a positive interval and a complete `peers` or `peers6`
field. An empty list authorizes no peer. Duplicate keys, partial tuples,
invalid addresses, ambiguous refusals and malformed delays fail closed.
A stopped reply may also be an empty dictionary or an empty HTTP 204.
Tracker text and credentials stay out of public errors.

The local `status` response includes each session's port, serving state,
announce count, authorized endpoint count and uploaded payload bytes.
`detaching_jobs` lists jobs waiting for local storage release. An activation
or another detach of that job returns `detach_pending`. Other active jobs
can still stop and withdraw restart permission during the wait.
`pending_jobs` lists jobs waiting, verifying or starting. An active or pending
job requires `unseed` before detach. Unseeding closes its peers and reports
`tracker_acknowledged` for the best-effort `stopped` event. If a tracker
accepts a pending start after cancellation, the daemon sends a compensating
stop without enabling peer service. Other jobs can stop independently.

Before a start, an ordinary tracker update or a full bitfield for a new
peer, MonarrBT checks every pinned file in the job, including episodes the
peer never requested. A timestamp change triggers a fresh digest check
against the receipt. Confirmed damage withdraws automatic restart permission
for that job, including during recovery. Local reads, peer handshakes and
pack verification enforce this even on a boot without `--resume-seeding`.
Repair and explicitly reauthorize
the affected job. The [reader checks](../../docs/operations/seed-reader-pins.md#before-reporting-a-complete-seed)
also work while the storage broker is down and assume reliable filesystem
change timestamps and exclusive managed writes.

On HTTP 429 or 503, or a tracker-directed temporary delay, an established
session drops the old peer list and closes all peers. It retains its identity
and counters while it waits for the longer of the requested delay and
the normal announce interval. When the wait ends it verifies every piece
again using its open file descriptors before advertising a complete copy.
A large pack can take appreciable time to read. This check is cancellable,
and other jobs can obtain reader permits between pieces. A failed check
keeps the paused session silent. Only a successful refresh enables peers again.
`tracker_retry_at` gives a Unix deadline per affected job. The journal
reserves the same tracker origin and infohash through the delay even after
restart, unseed or a change of job name. Unseeding during the delay cancels
the wait and revokes permission without contacting the tracker again.
The longest valid HTTP `Retry-After` or BEP 31 delay wins.
Live and restarted jobs check the same rounded-up deadline. A running
wait also tracks elapsed time independently of wall-clock changes. Even a successful
reply carrying an explicit HTTP wait goes through the durable wait path.
A refusal takes precedence. If an opt-out races a refresh, peer access ends
immediately. The owner drains the bounded outstanding reply to honor a
late refusal, a wait or a changed tracker ID before any stop attempt.

A definitive decline ends the session without further credentials being sent.
An unclassified refresh error or integrity failure closes its connections.
Clear the ended session with `unseed`, diagnose the problem, then activate
again only when authorized. SIGTERM and SIGINT request graceful stops. Crashes can
leave a stale entry until the tracker expires it. By default a restart
restores local jobs only, even when the daemon still has an allowlist.

### Optional restart permission

If the tracker permits automatic recovery, add `--resume-on-restart` when
explicitly activating the job. For a job already running in session-only
mode, first run `unseed JOB`. This changes the session identity.

```sh
monarrbt --socket "$run/bt.sock" seed episode --resume-on-restart \
  --tracker "$approved_origin" --listen "$local_ip:$port"
```

Only a successful initial announce can create this permission. On a future
boot start the same profile with the additional `--resume-seeding` flag.

```sh
monarrbt serve --state "$run/bt" --socket "$run/bt.sock" \
  --storage "$run/store.sock" --allow-tracker "$approved_origin" --resume-seeding
```

The daemon starts permitted jobs independently. It checks the original
registration, exact metainfo including credentials, original storage pool,
receipts, complete content, current origin allowlist, fixture policy and
configured listener. A busy port blocks the job. A configured zero port
allows a new ephemeral port. Each new session has fresh peer identity,
session key, counters and peer list. Upgrading a profile creates no grants.

Check `status` for `resume_seeding` (this boot), `resume_jobs` (saved job
names), `waiting_for_storage` (jobs awaiting the broker), `resume_failures`
(per-job startup errors) and `sessions` (actual activity). Recovery runs
alongside local commands. At healthy startup, `checking` means that the
saved file still needs verification. The local socket opens before those
checks finish. Up to two checks run at once, with authorized sessions
scheduled first. A job can serve as soon as its own check passes. A stop
during a check withdraws saved consent and cancels queued starts for that
job. Local verification can still finish. Check `sessions` to see which
jobs actually reached a tracker.

If the storage socket is absent or refuses the
connection at boot, authorized jobs report `storage_unavailable` and share
a retry starting at 250 ms and capped at five seconds. No tracker is
contacted for these jobs until the original pool, registration, receipts
and all pieces pass verification. Use `unseed JOB` to cancel that job and
withdraw its saved permission even while waiting.

A missing pool pin, unexpected endpoint, failed protocol check, different
pool, changed data or withdrawn allowlist stops automatic recovery for the
affected jobs on this boot. Resolve the fault before a new authorized boot
or explicit activation. A successful local recheck alone cannot authorize
a tracker. A tracker decline revokes permission.

During automatic recovery, `tracker_backoff` with a pending job means the
daemon is waiting. It reserves the route through saved and newly directed
delays. After each wait it checks the deadline and restart permission again,
confirms the same job, reads and verifies every piece again, then attempts
a fresh start. An opt-out cancels the wait. Other tracker jobs sharing the
inode can stay active. A manual `seed` returns the backoff immediately and
queues no future work. Check `tracker_retry_at` before retrying manually.
Accurate system time is required across restarts.

If SQLite cannot save a wait, `tracker_wait_unavailable` holds the route
for the rest of the process and the daemon tries to withdraw restart
permission. A second write failure reports `restart_revocation_failed`.
Keep automatic restart disabled until storage is healthy, saved grants
have been inspected and the tracker has cleared any outstanding delay.
A failed disk cannot preserve an in-memory hold across a crash.

The version 3 registry adds durable waits.
Older binaries that cannot enforce them will refuse to open this registry.

To opt out permanently, run `monarrbt --socket "$run/bt.sock" unseed episode`.
This also works while dormant or offline. A successful response confirms
the grant has been removed. Check `resume_revoked` to see whether a grant
was present. The daemon persists revocation before acknowledging success,
even if the tracker does not accept a final announce. If revocation cannot
be persisted, omit `--resume-seeding` until the state directory is repaired
and `unseed` succeeds. A normal shutdown retains grants. Review saved grants
with recovery disabled after restoring any prior state backup.

## Protocol and qualification

Send one newline-terminated JSON request per connection. For example,
`{"action":"piece","job":"season","index":0}` returns a JSON line with the
piece size and digest. `read` returns the same line followed by exactly
`bytes` binary bytes on success. `peer` with `job` returns a JSON protocol
acknowledgment. Wait for it before sending the standard BitTorrent handshake
for that job. A valid handshake permits bitfield, interested, unchoke and
request exchanges for blocks of up to 16 KiB. Private sessions advertise
no extension protocol. Local inspection does not depend on network activation.
The local service admits 32 long-lived peer requests and 30 ordinary
commands concurrently. Two raw replies may be in flight. A saturated
class replies with `peer_capacity`, `command_capacity` or `read_capacity`
before sending any binary data. Retry with backoff. Status and unseed
do not spend ordinary command permits. The limits apply after parsing
a request. Idle connections without a full request time out after ten
seconds.

TCP peers may reuse the last verified piece of a pinned job in RAM, with
a shared 64 MiB limit across connections. Disk payload files remain read-only.

The admitted subset consists of private v1, v2 and aligned hybrid torrents
with one tracker URL, complete nonempty files, at most 512 payload files
per job, and no web seeds. Run
`~/bin/cargo-turn test -p monarr-bt --bins --test standalone` to exercise
live local sessions, restart, duplicate admission, object reuse, rejected
content, multi-file boundaries, virtual padding and storage outages. The
network test starts synthetic HTTP trackers and TCP peers on `127.0.0.1`
under `--allow-loopback-fixtures`. This mutually exclusive test mode accepts
only numeric loopback HTTP origins with nonprivileged ports. It checks tracker
isolation, reannouncing, counters, peer rejection, revocation and restart.
The [recovery tests](tests/support/recovery.rs) cover deferred starts, repeated
delays and changed content. The [withdrawal tests](tests/support/unseed_periodic.rs)
cover late success, refusal and backoff during a refresh.
The [five-job rehearsal](../../scripts/verify_mycelium_tracker_integrity.py)
checks waits and damage with the standalone executables. Run it with
`--bin-dir DIR` or use [the package check](../../scripts/release/mycelium_bundle.md)
with `--tracker-integrity`.
These tests provide no evidence of real tracker approval, live TLS operation, NAT
reachability, sustained throughput or remote seeding credit.

The separate TLS tests in [the tracker client](src/bin/monarrbt/network.rs)
exercise the HTTPS client with a temporary local trust root. They send
started, periodic and stopped events, check counters and tracker identity,
reject untrusted and wrong-name certificates and verify that an HTTP redirect
cannot send the private path to another origin. The local trust override
exists only in the test build.

### Optional two-tracker lab

For a self-contained loopback rehearsal, build the three artifacts in
the same profile and run the checks with Python assertions enabled.

```sh
~/bin/cargo-turn build --locked --offline --no-default-features -p monarr-bt --example lab_tracker --bin monarrbt -p monarr-storage --bin monarr-storaged
python3 -B scripts/verify_mycelium_lab_tracker.py --bin-dir "${CARGO_TARGET_DIR:-target}/debug"
```

Allow two full one-minute tracker intervals. The helper checks received
bytes against the daemon's own counters during a storage outage, after
recovery and after a restart with permission to resume just job B. All
connections are local. The generated payload lives in a temporary pool.

Build the test-only helper with
`~/bin/cargo-turn build -p monarr-bt --example lab_tracker`. Supply a synthetic
file of 1 byte to 16 MiB and a separate, existing private directory outside the
pool. Use at least 16 KiB for a full block test.

```sh
target/debug/examples/lab_tracker "$pool/sample" "$metadata"
```

The [two-host rehearsal](../../scripts/mycelium_lab_node.sh) adds
`--outage-check` with a sample of at least three full pieces. Once each
peer verifies the first piece, it keeps its connection open. The harness
signals `broker_down` and `broker_recovered` using empty files in the
metadata directory. The same peer requests a different piece at each signal.
Run this mode only on the synthetic test setup.

The helper writes only `A.torrent` and `B.torrent` with create-new semantics.
Keep it running. In another shell set `a` and `b` to the corresponding HTTP
origins printed on the first JSON line. Start a fresh fixture owner pointing at
the lab storage service.

```sh
monarrbt serve --state "$run/lab" --socket "$run/lab.sock" \
  --storage "$run/store.sock" --allow-loopback-fixtures \
  --allow-tracker "$a" --allow-tracker "$b"
```

Using the same paths and origins from a third shell, run

```sh
monarrbt --socket "$run/lab.sock" add A "$metadata/A.torrent" "$pool/sample"
monarrbt --socket "$run/lab.sock" add B "$metadata/B.torrent" "$pool/sample"
monarrbt --socket "$run/lab.sock" seed A --tracker "$a" --listen 127.0.0.1:0
monarrbt --socket "$run/lab.sock" seed B --tracker "$b" --listen 127.0.0.1:0
```

Check that both receipts identify the same object and that the helper emits
`started` and `verified` for each job with the same first-block SHA-256.
Run `unseed A` and `unseed B` against the lab socket and check both
`stopped` events before terminating the lab processes.
