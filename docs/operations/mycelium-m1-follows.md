# M1 private follows

**Use a disposable Unix profile. Production remains on hold.** A follow saves an exact release ID and signed revision in the owner's private subscription list. It starts no transfer, creates no storage claim, spends no credits and sends no notification. It gives no permission to publish, acquire or import. The [read-only setup](mycelium-m1.md) works independently.

**Compatibility.** Approving the first `follows.manage` grant or [web reader](mycelium-m1-web.md) upgrades that profile's private `bindings.db` from format 1 to 2 in the approval transaction. A reader-only v1 daemon cannot open it afterward. Older clients with existing read grants can still use the current daemon. Starting a listener or reviewing a grant leaves the format alone. Revoking the grant or disabling the listener does not lower the version. Never edit the version or restore an earlier journal over a running owner.

## Start an isolated owner

Run the [M1 comparison](mycelium-m1.md#run-the-comparison) first to build the binaries. Use Bash in the repository root and keep the same shell for the remaining steps. This example initializes a new profile, stops its owner and loads the same five synthetic releases used by the tests. Only use the fixture on this empty, stopped lab.

```sh
umask 077
bin="${CARGO_TARGET_DIR:-$PWD/target}/debug"
lab=$(mktemp -d /tmp/mycelium-follow.XXXXXX)
admin="$lab/admin.sock"
reader="$lab/read.sock"
follows="$lab/follow.sock"
profile="$lab/profile"
"$bin/myceliumd" --socket "$admin" serve --profile "$profile" &
owner_pid=$!
```

Wait for the first command below to report a ready owner before continuing.

```sh
"$bin/myceliumd" --socket "$admin" status
kill -TERM "$owner_pid"
wait "$owner_pid"
python3 -B - "$bin" "$profile" <<'PY'
import json, subprocess, sys
from pathlib import Path
sys.path.insert(0, "scripts")
from mycelium_m1_fixture import seed
bin_dir, profile = map(Path, sys.argv[1:])
seed(profile / "swarm_catalog.db", json.loads(
    subprocess.check_output([bin_dir / "examples/mycelium_reader_fixture"])))
PY
"$bin/myceliumd" --socket "$admin" serve --profile "$profile" \
  --read-socket "$reader" --follow-socket "$follows" &
owner_pid=$!
```

## Approve two independent keys

The administrator controls the admin socket. Each client has its own installation key. The local operator uses a third, separate directory with one operator key and a signed pin for each approved installation. Keep all directories outside storage pools. The following helper prints one field from a private JSON file.

```sh
"$bin/myceliumd" --socket "$admin" status
lab_field() {
  python3 -c 'import json, sys
value = json.load(sys.stdin)
for key in sys.argv[1].split("."):
    value = value[int(key)] if isinstance(value, list) else value[key]
print(value)' "$1" < "$2"
}
operator="$lab/keys"
"$bin/mycelium" --state "$operator" init-operator > "$lab/operator.json"
public=$(lab_field operator "$lab/operator.json")
product=mycelium
state="$lab/$product"
```

Request only the three scopes shown below. The invitation expires in two minutes. Both the operator and the installation can inspect the offer before saving a pin.

```sh
"$bin/mycelium" --state "$state" init --product "$product" > "$lab/client.json"
client=$(lab_field client "$lab/client.json")
offer="$state/invitation.json"
"$bin/myceliumd" --socket "$admin" invite-reader --product "$product" \
  --client="$client" --catalog --follow-operator="$public" > "$offer"
cat "$offer"
"$bin/mycelium" --state "$state" pair < "$offer"
"$bin/mycelium" --state "$operator" authorize-follows < "$offer"
```

Compare the 24-character challenge, installation and operator public keys, profile, pool, product and scopes on all three views. Expect `status.read`, `catalog.read` and `follows.manage`. Stop if any detail differs. After independent approval, type the matching challenge. Protect the two signed replies. The owner requires both.

```sh
printf 'Confirmed challenge > '
IFS= read -r code
"$bin/mycelium" --state "$state" pair --confirm "$code" < "$offer" > "$state/client.json"
"$bin/mycelium" --state "$operator" authorize-follows --confirm "$code" \
  < "$offer" > "$state/operator.json"
grant=$(lab_field id "$state/client.json")
pin="$operator/$grant.json"
"$bin/myceliumd" --socket "$admin" approve-reader --confirm "$code" \
  --acceptance="$(lab_field acceptance "$state/client.json")" \
  --operator-proof="$(lab_field operator_proof "$state/operator.json")"
```

## Preview, commit and replay

Save the first snapshot's cursor before making a change. The client must first list the exact revision through its own reader socket. The following example previews the first active synthetic release.

```sh
lab_follow() {
  "$bin/mycelium" --state "$state" --socket "$follows" follow --operator "$pin" "$@"
}
lab_follow snapshot > "$state/before.json"
cursor=$(lab_field cursor "$state/before.json")
"$bin/mycelium" --state "$state" --socket "$reader" releases Orbit > "$state/page.json"
id=$(lab_field releases.0.id "$state/page.json")
revision=$(lab_field releases.0.revision "$state/page.json")
lab_follow preview "$id" "$revision" > "$state/preview.json"
cat "$state/preview.json"
```

Review the title, action, exact target, purpose, expiry, zero payload bytes and zero credits. Only run the next block if you accept the displayed plan. Keep this request ID and the original confirmation and digest until you know the outcome.

```sh
request=$(lab_field plan.request_id "$state/preview.json")
confirmation=$(lab_field plan.confirmation "$state/preview.json")
digest=$(lab_field digest "$state/preview.json")
lab_follow commit --request "$request" --confirmation "$confirmation" --digest "$digest"
lab_follow operation "$request"
lab_follow events --after "$cursor" --limit 1
lab_follow snapshot
```

The operation and commit return the same receipt. The event ID and sequence match the event in that receipt. For a removal, run `lab_follow preview "$id" "$revision" --remove > "$state/preview.json"`, review the new file and repeat the commit block with the new terms. An absent catalog entry can still be removed by its ID and revision from the current snapshot.

## Connect an independent Monarr installation

Keep the same operator key to share this operator's subscription list. Save `shell_pin="$pin"` before switching. Set `product=monarr` and `state="$lab/$product"`, then repeat the invitation and approval blocks. Use the new `pin` for Monarr. To return to `lab_follow`, restore both `state="$lab/mycelium"` and `pin="$shell_pin"`.

Use a disposable Monarr configuration with `[modules].swarm = false`. Start its daemon with `MONARR_MYCELIUM_READ_SOCKET="$reader"`, `MONARR_MYCELIUM_FOLLOW_SOCKET="$follows"` and `MONARR_MYCELIUM_READER="$state"`. Leave the administrative `MONARR_MYCELIUM_SOCKET` unset.

Run `monarr --config "$CONFIG" ecosystem follow --operator "$pin" snapshot`. The same subcommands work via this prefix. List with `monarr --config "$CONFIG" ecosystem releases Orbit` before a new follow. The invoking CLI signs the exact command. Only its short-lived proof crosses the Monarr relay. The daemon checks the installation, configured owner, transition and mutation policy. A different operator starts with a separate private list. Each grant has its own receipts and cursors, including when the operator is the same.

## Limits and recovery

- **Proof and plan.** [The contract](../../crates/mycelium-api/src/follow.rs) uses a 30-second operator assertion and a one-use, 10-second installation session on `POST /control/v1/follows`. A preview lasts up to 90 seconds. To retry a lost preview, generate and save a fresh 32-character lowercase hexadecimal ID before the first call. Supply it with `--request` on both attempts and keep the same target. The owner holds at most 16 pending plans and the 256 most recently listed releases per grant. A principal can follow up to 64 releases.
- **Lost response.** Look up the request using the original grant. An identical commit retry returns the durable receipt even after restart. Changed terms give `request_conflict`. A consumed confirmation cannot be moved to a new request. For `stale_preview`, review a fresh plan. For `refresh_catalog`, list again with the same installation. A restart discards uncommitted previews.
- **Replay.** Keep the last applied cursor. Deduplicate by event ID and advance only after applying a whole page. Keep polling while `more` is true. The owner accepts a cursor at most 256 events behind. For `snapshot_required`, replace the projection from an authorized snapshot and resume at its cursor. CLI clients keep no background cache or worker.
- **Unavailable broker.** A previously configured broker outage holds new follows. Lookup, replay and removal still work. Evidence of a different pool blocks every call. A profile created without a broker can follow locally.
- **Revocation.** Use `"$bin/myceliumd" --socket "$admin" readers` and `"$bin/myceliumd" --socket "$admin" revoke-reader --id "$grant"` for each installation. Revocation stops future access through that grant. It preserves the operator's subscriptions and other installations. Remove unwanted subscriptions before revoking the last grant.
- **Trust boundary.** Protect the sockets and key directories. Possession of the paired operator key is the local identity. Processes controlled by the same Unix user can still access that user's files. Shared web logins, automation policies, membership authority and transfer permissions are outside this exercise. Keep the lab's keys, previews and responses out of logs and source control.

Stop any disposable Monarr process first. Stop this lab's owner with `kill -TERM "$owner_pid"` followed by `wait "$owner_pid"`. Keep the disposable metadata private.
