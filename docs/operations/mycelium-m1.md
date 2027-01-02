# M1 local readers

**Isolated Unix exercise. Production stays on hold.** The standalone `mycelium` CLI and `monarr ecosystem` can now use the same owner for `GetReadiness` and `ListReleases`. Only `myceliumd` opens the private profile. Leave Monarr's embedded `[modules].swarm = false`. The new endpoint is off unless the owner starts with `--read-socket`.

## Run the comparison

Use a short writable local temporary directory, cached workspace dependencies, Python 3.9+ and `~/bin/cargo-turn`. From the repository root run

```sh
python3 -B scripts/verify_mycelium_m1.py
```

The [runner](../../scripts/verify_mycelium_m1.py) checks the two client dependency graphs, runs focused Rust tests and builds locked offline executables. It uses [five synthetic signed manifests](../../crates/monarr-swarm/examples/mycelium_reader_fixture.rs) in a disposable catalog. A quarantined entry and an entry with a withdrawal marker must stay out of both clients' results. The runner compares projections and exercises the permission checks, pagination, storage outage, replacement pool, owner restart, revocation and an unsigned metadata change. It watches the payload directory, one existing file and both reader directories during the comparison. The [M0 baseline](mycelium-m0.md) covers independent tracker reads and additional storage checks.

The runner also checks that a build with public discovery enabled fails at the [backend](../../crates/monarr-swarm/src/backend.rs#L52) and [peer transport](../../crates/monarr-swarm/src/peer_transport.rs#L63) compile guards. Both compiler diagnostics must match. An unrelated build failure stops the comparison.

Add `--web` for a [separately paired web administrator](mycelium-m1-web.md). The smoke workflow uses this option. It also checks the Monarr dependency graph with only the `web,requests` features. Approving a web grant or a follow delegation upgrades the owner's private journal to format 2. Use a disposable profile.

Add `--embedded` for the extended workflow. This includes the web case, builds Monarr with `web,requests,swarm` and runs a [second household](../../scripts/mycelium_m1_embedded.py) with its own embedded owner. It checks eight live CLI commands, compares seven web responses and changes a limit between a schedule preview and its confirmation. The stale approval, two attempts by the wrong administrator and a replay must all fail. The final check reads only this stopped fixture's private policy record. No member, live tracker or library is required.

To test profile isolation, the runner starts a different owner on the same socket with the same storage pool and signed manifests. Both original clients must lose access. The new owner must reject the original cursor and return different release IDs and revisions to its own reader. Restoring the first owner must restore only its own grants.

The runner also builds Monarr with only the legacy `swarm` feature. It compares [eight embedded commands](#embedded-monarr-compatibility) in process and through the Unix socket. It checks that an active embedded owner refuses remote reads and follows, and that toggling the module off and back on removes and restores exactly one transfer backend.

The [private follow exercise](mycelium-m1-follows.md) uses a second disposable profile and listener. The [socket tests](../../scripts/mycelium_m1_follows.py) drop a successful commit response, restart the owner and retry concurrently. After shutdown they check the two journal entries and scan the disposable Monarr logs from each restart and the data files for the fixture's private values. The scan only covers the selected values in those files. The [owner tests](../../crates/monarr-swarm/src/bin/myceliumd/control/read_api/tests/follows.rs) use the same [synthetic releases](../../crates/monarr-swarm/tests/support/reader_catalog.rs) to check changed revisions, journal failures and replay gaps.

`--bin-dir DIR` skips the graph, build and Rust checks. Use it only with trusted, already built `mycelium`, `myceliumd`, `monarr`, `monarr-storaged` and `examples/mycelium_reader_fixture` from the same candidate. The supplied Monarr must include the features for the selected mode. A default build supports `--embedded`.

If a trusted reader-only v1 build is available, add `--previous-bin-dir DIR` pointing to its `mycelium`, `monarr` and `myceliumd`. This runs both generations of clients against both owners, then verifies that an old owner refuses a journal with a follow delegation. The original read grants must still work with the current owner. This extra check requires separate binaries.

Add `--report FILE` to create a new private JSON report. The [workflow](../../.github/workflows/mycelium.yml) retains this summary separately from M0. It includes the test checkout, executable hashes, timings, fixed synthetic counters and the outcome of each requested case. A prebuilt run labels itself and omits the Rust suite. Its checkout describes the driver and cannot establish where the supplied binaries were built. The extra compatibility case appears only when a previous build was supplied. No result here qualifies production.

## Try a disposable profile

The following commands assume the default debug output directory. Use the same shell for the example. Start with a new private directory outside any managed pool. This owner has no storage broker, membership or external peer.

```sh
umask 077
bin="${CARGO_TARGET_DIR:-$PWD/target}/debug"
lab=$(mktemp -d /tmp/mycelium-reader.XXXXXX)
admin="$lab/operator.sock"
reader="$lab/read.sock"
"$bin/myceliumd" --socket "$admin" serve --profile "$lab/profile" --read-socket "$reader" &
owner_pid=$!
```

Wait for the owner to start. Initialize a new key and request a two-minute invitation on the **operator** socket. The public client ID may be shared with that operator. Keep the private directory and its key with this installation. Omit `--catalog` for the default `status.read` grant.

```sh
state="$lab/standalone"
product=mycelium
client=$("$bin/mycelium" --state "$state" init --product "$product" |
  python3 -c 'import json,sys; print(json.load(sys.stdin)["client"])')
"$bin/myceliumd" --socket "$admin" invite-reader --product "$product" \
  --client="$client" --catalog > "$state/invitation.json"
cat "$state/invitation.json"
"$bin/mycelium" --state "$state" pair < "$state/invitation.json"
```

Compare the product, profile, storage pool, requested scopes and 24-character challenge on both sides. Stop if any differ. The preview leaves the installation unpaired. Once both sides agree, type the matching challenge. The client pins the owner and signs an acceptance. The operator checks the acceptance before saving the grant.

```sh
printf 'Confirmed challenge > '
IFS= read -r code
"$bin/mycelium" --state "$state" pair --confirm "$code" \
  < "$state/invitation.json" > "$state/answer.json"
proof=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["acceptance"])' < "$state/answer.json")
"$bin/myceliumd" --socket "$admin" approve-reader --confirm "$code" --acceptance="$proof"
"$bin/mycelium" --state "$state" --socket "$reader" readiness
"$bin/mycelium" --state "$state" --socket "$reader" releases --limit 10
```

An empty profile returns an empty catalog. A status-only installation receives `scope_required` on the second read. A client may repeat a confirmation with the original invitation to recover its proof within the deadline. If the approval response was lost, check `readers` for the invitation ID. Unused invitations expire on timeout or owner restart. To replace a pin or change permissions, revoke the old ID and pair a new installation directory.

## Connect Monarr

Repeat the key and invitation steps with `state="$lab/monarr"` and `product=monarr`. Confirm both sides and run `approve-reader`. The standalone commands after approval accept only a standalone key. For Monarr, start a **disposable, independently configured** daemon with these settings. Keep the broader `MONARR_MYCELIUM_SOCKET` unset for this exercise.

```sh
MONARR_MYCELIUM_READ_SOCKET="$reader" MONARR_MYCELIUM_READER="$lab/monarr" \
  "$bin/monarr" --config "$CONFIG" serve
```

Use the same configuration in another shell to run `monarr --config "$CONFIG" ecosystem readiness` and `monarr --config "$CONFIG" ecosystem releases "Orbit" --limit 10`. The calling CLI cannot choose the credential or override the daemon's endpoint. An existing `MONARR_MYCELIUM_PROFILE_ID` must also match the pinned profile. The two commands never fall back to the existing operator integration.

List active reader IDs, withdraw an installation by its ID, then stop the disposable owner when finished.

```sh
"$bin/myceliumd" --socket "$admin" readers
"$bin/myceliumd" --socket "$admin" revoke-reader --id "$READER_ID"
kill -TERM "$owner_pid"
wait "$owner_pid"
```

Revocation is durable before acknowledgment. Stopping the reader endpoint alone preserves approved grants. The operator can list and revoke existing grants while the reader endpoint is disabled. New invitations and approvals require the endpoint. Stop the disposable Monarr daemon as well and keep the private lab files out of logs, source control and published evidence.

## Interpret the responses

- **Readiness** reports the local catalog checkpoint, membership session, mailbox configuration, transport and broker separately. `null` means unknown or unavailable. This call never probes a mailbox, reads a payload or tests settlement. An online broker reports its own write policy. Neither grant permits writes.
- **Releases** returns signed-manifest metadata, a profile-specific opaque ID and revision, the total match count and a continuation. Both clients accept the same optional query, `--limit` from 1 through 50 and `--after`. Reuse the same query and installation. On `stale_cursor`, start again from the first page. A restart or catalog change invalidates a continuation. An offline broker can coexist with a local catalog. A different pool blocks both calls.
- **Trust boundary** is a private socket and installation key under the current Unix account. [Client](../../crates/mycelium-client/src/lib.rs) and [owner](../../crates/monarr-swarm/src/bin/myceliumd/control/read_api/mod.rs) check peer credentials, negotiate the [typed contract](../../crates/mycelium-api/src/lib.rs) and use one signed read per connection. Treat everyone who can access the distinct operator socket as an administrator. This pilot does not isolate mutually hostile processes under the same account or authenticate individual humans behind a shared host.
- **Remaining M1 work** includes standalone automation grants, support for more than one paired web account per host and adding the remaining compatibility adapters. Preview, commit, lookup and event replay currently cover only [private follows](mycelium-m1-follows.md). The reader rechecks manifest integrity on the owner's existing active rows. Independent publisher admission and withdrawal governance still need qualification. No live discovery, transfer, publishing or settlement is enabled by this exercise.

## Embedded Monarr compatibility

Use this route only for an existing embedded installation with the `swarm` build feature and `[modules].swarm = true`. Keep its configuration and data separate from the standalone lab. The [legacy CLI](../../bin/monarr/src/swarm_cli.rs) accepts `monarr mycelium`, `monarr myc` and `monarr swarm`. On Unix the following commands use the running Monarr daemon's same-user CLI socket and preserve the existing operator output.

| Commands | What the embedded owner returns |
|---|---|
| `status`, `standing`, `tree` | Enrollment, standing, obligations or membership edges |
| `search QUERY`, `request list`, `flag list` | The legacy local search or operator listings |
| `ingest policy`, `doctor` | Policy and backfill status or database diagnostics |

The CLI and daemon must agree on the profile directory. The [owner](../../crates/monarr-swarm/src/control.rs) checks the open generation and rejects a closed, disabled or replaced profile. A refusal, timeout or malformed response ends the command. A standalone reader grant has no access to this relay.

If the daemon is absent, the legacy CLI retains its offline behavior. It opens a runtime with exclusive access and can run startup recovery. Use a running daemon to inspect a live installation. Other legacy commands, including dry runs and commands that take secrets on stdin, still require exclusive offline access. The relay never forwards them to either owner.

### Embedded user identity

[Monarr’s existing web routes](../../crates/monarr-web/src/swarm_routes.rs) require an administrator session with a user ID or the current configured bearer token. A display name, setup access on loopback or an actor supplied in the body cannot identify a reviewer. Users of the same administrator token share one identity. Rotating that token invalidates its outstanding confirmations.

The [control plane](../../bin/monarr/src/runtime/control.rs#L8831) sends supported web and MCP reads to the same open owner as the CLI. A manual [backfill review](../../bin/monarr/src/runtime/swarm_bridge/backfill.rs) lasts five minutes and belongs to the initiating administrator, the approved policy revision and that open owner. Saving the rules again or freezing and resuming the owner invalidates that review. The worker rechecks the revision after acquiring the import lock. A different administrator needs a new review to start a job. An authorized administrator can still stop a running job. A scheduled pass cannot be submitted as a manual preview.

[Web](../../crates/monarr-web/src/swarm_routes.rs) and [MCP](../../crates/monarr-mcp/src/swarm_tools.rs) confirmations for a sharing policy cover both the requested changes and the settings used to build the preview. Another save, a freeze or reopening the profile invalidates the confirmation, even if the visible values look the same. Preview again and check the new limits before confirming. The owner checks the revision again when saving. Neither client needs to send an extra field.

Each saved [sharing policy](../../crates/monarr-swarm/src/control.rs#L102) keeps its revision, approval time and a pseudonymous authorizer in the private policy row. The offline CLI is a shared local identity. The owner keeps the original opt-in for a recurring scan separate from later edits to its limits. The scheduled worker identifies itself as `monarr:library-backfill`. Its progress includes the schedule ID, the current policy revision and the effective limit. It never returns the authorizer. Turning off a schedule or removing a prerequisite clears the current opt-in.

Existing schedules retain their settings. An older policy can have a null `policy_revision` or `schedule_id`. To record a new opt-in for a legacy schedule, explicitly review and save `auto_backfill_enabled=true`. A legacy owner can read the rules but may discard these extra fields on its next save. Keep the current owner for attribution. This is the current policy record only. There is no historical audit of individual imports or stops.

These checks apply to the existing embedded installation. The [standalone web reader](mycelium-m1-web.md) has its own gate and pairing. An embedded session or MCP principal alone grants no access to that profile. The M1 runner tests the review checks without importing any files.

## Version 1 exchange

The [wire types](../../crates/mycelium-api/src/lib.rs) define the signed encoding. Use the shared Rust client for the protocol. Both messages use HTTP/1.1 `POST /control/v1/read` with JSON on the same private Unix connection. The fixed `Host` value `mycelium.local` is never resolved over the network. Requests are limited to 8 KiB, responses to 96 KiB and a connection to ten seconds. The reader rejects browser origins, query strings, extra fields and unknown methods.

| Step | What the receiver checks |
|---|---|
| Signed `Hello` | The owner matches the active grant, product, installation key and local actor. The protocol range must include version 1, the reader policy must match and the grant must cover the requested scope. A pinned pool requires storage protocol 1 on both sides. |
| Signed `Welcome` | The client checks the owner signature, the exact hello and pinned grant, negotiated version, policy, scope set, storage protocol when configured, running generation, fresh challenge and deadline. The search text stays local until this succeeds. |
| Signed read | The owner consumes the connection challenge once. It checks the session, method, scope and grant before doing work and rechecks authorization before signing the result. |
| Signed view | The client verifies the request digest, owner signature, freshness of the session and expected projection. The connection closes. A lost reply requires a fresh handshake. Neither client persists the view. |

The [fixed v1 exchange](../../crates/mycelium-client/tests/fixtures/reader-v1.json) contains synthetic public keys and signatures from an independent implementation. The client test verifies every message against these original signatures, so a wire change shared by both Rust binaries still fails the compatibility check.

A changed pool or profile requires operator review. For a pagination error, discard the cursor. For a denied grant, inspect the owner’s active list. No failure routes a request to a legacy method.
