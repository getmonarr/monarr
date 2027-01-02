# Running Mycelium, MonarrBT and Monarr together

**Local qualification build for Unix.** Three independent applications share one storage service per enrolled pool. This is the executable path for the [standalone design](design/mycelium-standalone-plan.md). Keep the embedded `[modules].swarm = false` for this configuration. No external tracker, membership provider or production credentials are needed.

For embedded deployments, follow the [CAPMail bridge upgrade procedure](operations/mycelium-capmail-privacy.md) on both contacts. Keep existing tracker jobs running under their current owner.

Start with the [M0 local baseline](operations/mycelium-m0.md) for a single command that checks migration, storage, tracker reads, privacy controls and season reuse on disposable fixtures.

For readiness and catalog access alone, use the [M1 reader exercise](operations/mycelium-m1.md). Both CLIs can use scoped grants without configuring Monarr with the operator socket. The [web reader](operations/mycelium-m1-web.md) requires a separate grant for one signed-in administrator on loopback.

To try a confirmed local action with no payload work, use the [M1 private follow exercise](operations/mycelium-m1-follows.md) on a disposable profile. Approving the first follow grant raises the minimum compatible owner version for that profile.

## Check a season with episodes 4 and 9 already seeding

Run the [season exercise](../scripts/verify_mycelium_season_pack.py) with trusted native executables after building the services below. The standard `verify_mycelium_ecosystem.sh` exercise also runs this check. It uses generated files, two isolated households and three private loopback trackers.

```sh
python3 -B scripts/verify_mycelium_season_pack.py --bin-dir "${CARGO_TARGET_DIR:-$PWD/target}/debug"
```

The [ten-episode walkthrough](operations/mycelium-season-packs.md) explains why downloading eight files can produce a complete ten-file seed. The test pauses after one block, finishes, retries and activates the verified pack after the sender stops. It checks two original readers, a third reader of the whole pack, one-byte mismatches, changed tracker metadata and an incompletely supplied season. See [the measured results](operations/mycelium-qualification.md#checking-a-pack-before-downloading).

### Check the torrent before receiving a season

Use `ecosystem season-pack` when the intended result is a specific private torrent. The existing `ecosystem season` command collects an ordered set of Mycelium files without making a tracker claim. This new command requires paired Mycelium and MonarrBT services on the same healthy storage pool. Keep the original private .torrent on the MonarrBT host under the operator's control.

1. Identify the signed Mycelium files for **all** non-padding entries in torrent order, including extras, from one approved holder. Supply one `--file ID:SHA256` per entry, up to 100. Repeat entries if the release references the same file twice. Padding needs no file. File names can differ. An omitted entry changes the layout.
2. For v1, have the trusted origin recheck its registered pack using `monarrbt --socket "$ORIGIN_BT" pack-proof "$ORIGIN_JOB"`. Obtain the returned `source_proof` through an authenticated, trusted channel. It covers piece length, ordered v1 hashes, real file sizes and SHA-256 values, and virtual padding. Tracker and path differences alone do not change it. **This digest is reproducible by anyone with the metadata and file hashes.** It supplies a comparison against a trusted reference. It cannot prove who supplied it, grant permission, verify possession or award credit. Never exchange private torrents. V2 uses per-file roots and takes no source proof. A hybrid uses per-file roots and accepts an optional trusted proof for the v1 layout.
3. Preview the plan on the recipient. This two-file v1 example uses shell positional parameters to keep the exact same selection across calls. Omit the entire `--source-proof` pair for v2.

```sh
set -- season-pack --job "$JOB" --metainfo "$ABSOLUTE_TORRENT" \
  --source-proof "$TRUSTED_PROOF" \
  --file "$ID_ONE:$SHA_ONE" --file "$ID_TWO:$SHA_TWO"
monarr --config "$CONFIG" ecosystem "$@"
```

4. Check `reusable_bytes`, `remaining_bytes` and the ordered file list. Inspect `pack.check` and `pack.compatible`. Mismatched slots are numbered starting at one, excluding padding. A v1 proof mismatch can implicate the whole layout without locating the episode. Stop if the pack is incompatible. From a compatible preview keep the **recipient's** `pack.torrent_sha256` locally as `TORRENT_DIGEST`. This pins the complete original .torrent including its tracker information.
5. Authorize the transfer and registration with that pin.

```sh
monarr --config "$CONFIG" ecosystem "$@" --execute --torrent-sha256 "$TORRENT_DIGEST"
```

Append `--max-blocks N` to bound each run. A paused attempt leaves verified episodes and resumable progress in the same pool. Repeat the original command and identifiers. The sender must remain available for signed manifest checks. A failure after transfer may leave every episode present without a registered pack. Review the original tracker file and existing job before retrying. Never move files or clear ownership records to obtain a match.

**Registration and sharing are separate.** During execution Monarr compares an authenticated preview with MonarrBT's layout. It sends the ordered file identities back to Mycelium for a fresh check before storage changes. After all signed receipts match, MonarrBT verifies the actual pieces using the pinned torrent and existing storage objects. Only a confirmed registration sets `pack.verified` and `pack.registered` in this response. A preview or partial response gives no confirmation of registration. Use `ecosystem jobs` for current jobs. An exact retry verifies the same registration and reports `pack.replayed`. Starting the tracker session requires separate explicit seeding consent. This command sends no announcements, issues no rewards and makes no change to search preferences.

## Run the proof

From the repository root, with the workspace toolchain, cached crate dependencies, Python 3.9+ and the local build wrapper available, run

```sh
scripts/verify_mycelium_ecosystem.sh
```

The [build script](../scripts/verify_mycelium_ecosystem.sh) uses the locked dependencies and a minimal Monarr profile. The [process test](../scripts/verify_mycelium_standalone.py) accepts `--bin-dir DIR` to test an existing set of executables. It uses private temporary profiles, local sockets and generated data. It runs on macOS and Linux with a short writable temporary path. A process, assertion or protocol failure exits nonzero. The script stops only its own children and discards its temporary lab.

| What to check | Evidence from the running processes |
|---|---|
| Independent installations | Mycelium opens a fresh catalog without creating a Monarr DB. Monarr serves an unpaired library. MonarrBT verifies two jobs with only storage connected. |
| Pool replacement | A working broker for another pool occupies the old socket after a crash. Check that the other pool stays empty, the original partial keeps its inode and normal operation resumes once the original broker returns. |
| Cross-seeding | Two private metainfo envelopes use different synthetic trackers with the same info hash. Separate local BitTorrent handshakes and requests return the expected bytes. Additional reads exercise a piece crossing two files. |
| Pairing and ownership | Both inspectors see the same signed binding. Incorrect digests and a mismatched profile pin are refused. A local match stays separate from approved releases. |
| Import | Preview makes no link. Execution verifies the source identity and registers a hardlink. Exact retries leave one catalog revision. Path escapes, occupied names and conflicting titles are held. No private tracker hash is copied to the household row. |
| Outage and exit | The test kills the storage owner, reads the original jobs via pinned descriptors, checks refusal of new work, restarts storage and detaches the private binding. It then verifies the household record with the other services down. |
| Receiver | A second profile and pool receive 47 of 50 blocks. Both receiver processes are killed. The restarted member fetches only three blocks, retains the original inode and can serve the result with the sender gone. |
| Season | One of ten files already serves two trackers. A bad final manifest stops the entire request before any file is acquired. The valid plan needs nine more files. At 94% of the missing bytes the test stops both receiver processes and races the season replay with an individual episode request. The remaining three blocks transfer once. The ten receipts feed an independent MonarrBT pack verification. Importing episode six gives eleven file names and ten distinct device/inode pairs. |

The tests compare bytes, SHA-256, filesystem identity, owner counts, broker state, SQLite rows and actual read responses. They sample file names during the run. A separate kqueue or inotify check first detects a throwaway file created and removed between scans, then rejects directory changes during the measured resume and replay operations. The detector watches the test payload directories. It cannot certify every filesystem, every instruction in the initial acquisition, or a program running outside this boundary.

After the build, run `python3 -B scripts/verify_mycelium_relay.py --via-monarr` with a private umask to include Monarr in the TLS source-loss rehearsal. The first receiver accepts only the expected transport mode and both certificates. Monarr starts a bounded transfer. The receiver then restarts, completes the same file and supplies the remaining members after the publisher shuts down. The TLS pairs have synthetic identities on a single host. This exercise cannot prove membership or reward eligibility.

### Hand a film and season to a third member

Run `python3 -B scripts/verify_mycelium_handoff.py` from the repository root. The [rehearsal](../scripts/verify_mycelium_handoff.py) uses three temporary profiles, four signed approvals, synthetic HTTPS mailboxes and two loopback trackers. It kills the original publisher and its broker. The same recipient then serves a third member, who loses access and restarts mid-season. The script checks file identities and contents in all three private pools and watches the middle member's storage throughout the switch. It needs no live accounts. The [operator guide](../crates/monarr-swarm/README.md#hand-a-verified-receipt-to-a-new-member) explains the separate downstream permission.

Use `--service` to run the ordinary `myceliumd serve` process against a separate [loopback CAPMail provider](../scripts/mycelium_handoff_provider.py) with per-profile TLS roots. The issuer and enrollment use disposable test identities. The driver tries a wrong TLS root, a different discovery key and a different mailbox before allowing a successful login on each profile. The [operator gateway](../crates/monarr-swarm/README.md#authenticate-the-member) lives only in the temporary trust files.

Use `--via-monarr` to include `--service` and direct the third member's preview, resume, replay and revoked-grant checks through [Monarr](../scripts/mycelium_handoff_monarr.py). The middle member runs its two independent tracker jobs throughout. Either mode may be combined with the renewal options below.

Use `python3 -B scripts/verify_mycelium_handoff.py --via-monarr --prebound-episode` to start with an existing first episode at the middle member. The script registers that file once before requesting the season. It checks a refused request, a preview, an approved zero-byte receive and its retry. The local binding, file identity, storage marker and file contents must remain unchanged. After the publisher exits, the middle member needs a separate export approval to serve that same episode to the third member. This test issues no points.

For [automatic handoff renewal](operations/mycelium-profile-renewal.md#renew-a-handoff), use a private umask and choose one of these runs. Each uses fresh synthetic profiles, local issuer and witness processes, test mailboxes and two private loopback trackers. No live credentials or payments are involved.

* `python3 -B scripts/verify_mycelium_handoff.py --renew` tests a reordered set of permissions and interrupts the issuer. The first automatic renewal restores only reward access on the listener. The test checks a denied early repair and an immediate retry, then restores the approved recipient at the issuer. The scheduled check must restore sharing on the same epoch and key. The issuer then signs for a different recipient, restores the original recipient and withdraws downstream approval. The test checks that B refuses the mismatched permission and can reopen its original receive route. Run away from UTC midnight.
* `python3 -B scripts/verify_mycelium_handoff.py --midnight` must reach setup within the last 25 minutes of a UTC day. Warm the build first. Leave several minutes for startup and keep the machine awake past midnight. Both receiving members have tomorrow's key staged at their authorities. The third member pauses with a partial season. The script waits on the real clock, checks both automatic renewals, restarts the third member and verifies the exact remaining bytes. It never advances the system clock.

### Exercise a smaller reward offer

Run `python3 -B scripts/verify_mycelium_rewards.py --batch` with a private umask. This local rehearsal uses the three applications, one storage service, a synthetic mailbox and two loopback trackers. It makes an eight-unit request against a one-unit practice fund. It checks the exact offer, renewed consent, commitment recovery, separate witness observations, library import, renewal and wallet replay. No live profiles or funds are involved. The [authority guide](operations/mycelium-rewards.md#divide-a-limited-budget-among-volunteers) covers multi-member operation. Use `--integrated` for the original single-offer protocol in a separate temporary directory.

Use `--wallet-service` to repeat the smaller offer with [four launches of the ordinary wallet](../scripts/mycelium_wallet_service.py). The test exercises a refusal after mailbox withdrawal, a fresh login for payment, a retry and a separate acknowledgment. The test provider and measurement phase still use synthetic helpers. See the [audit procedure](operations/mycelium-rewards.md#rehearse-locally).

Use `--received --corrections` to follow the same helper through a [three-member handoff and a measured award](operations/mycelium-rewards.md#follow-the-helper-from-receipt-to-reward). The source starts with three synthetic episodes. The other pools start empty. The helper serves the third member while two tracker jobs continue to read the received files. A separate pair of witness checks determines which episode qualifies for practice credit.

### Check the five programs together

From the repository root, keep the machine awake and run away from UTC midnight. The [combined check](../scripts/verify_mycelium_services.py) uses the Rust turnstile to build once. It starts each program with `--help` before timed work. The six scenarios run in separate private directories with separate generated identities. The driver compares executable hashes after each and emits one combined JSON result only after all six pass.

```sh
umask 077
python3 -B scripts/verify_mycelium_services.py
```

| Scenario | Equivalent individual check |
|---|---|
| An append would duplicate an existing episode | [Request the longer release through Mycelium, then through Monarr after restart](../scripts/mycelium_prefix_check.py) |
| Direct handoff | `python3 -B scripts/verify_mycelium_handoff.py --service` |
| Handoff with Monarr and issuer downtime | `python3 -B scripts/verify_mycelium_handoff.py --via-monarr --renew` |
| Both members renew twice while a season is paused, then the recipient seeds a verified pack | `python3 -B scripts/verify_mycelium_daily.py --bin-dir "$D" --suite "$SUITE" --quorum --via-monarr --recipient-pack` |
| Same membership throughout the episode measurement and payment | `python3 -B scripts/verify_mycelium_rewards.py --pack` |
| Membership renewed before payment by the standalone wallet | `python3 -B scripts/verify_mycelium_rewards.py --wallet-service` |
| Received season, onward handoff, renewed wallet, reversal and appeal | `python3 -B scripts/verify_mycelium_rewards.py --received --corrections` |

For the [renewal and recipient test](operations/mycelium-qualification.md#sharing-a-received-season-after-automatic-renewal), set `D` to the absolute directory of the built programs and `SUITE` to that build’s `myceliumd` test executable in `$D/deps`. Use a private umask. The scenario needs two revisions on the same UTC date. The overnight runner uses a separate mode.

These are local tests. Each practice award belongs only to its separately observed episode. The same-membership case runs the wallet inside a test process. The last two cases start the normal wallet program. The real UTC transition and the cross-machine acceptance run are separate.

To run a trusted build on its target platform without compiling again, supply both `--bin-dir` and `--suite`. Use the directory containing all five programs and the exact `deps/myceliumd-<16 hex digits>` test executable from the same build. The [Linux build script](../scripts/build_mycelium_lab.sh) prints the test executable first. Keep the directory private and verify the build independently before running it. The launcher checks for changes during the test. It cannot authenticate the original build. Use a disposable environment. Never supply the path to a member's media or profile.

The matching [membership checks](../scripts/verify_mycelium_quorum.py) also accept prebuilt programs. Supply the two exact test executable paths emitted by the same Cargo build. The driver checks all seven executable hashes again after the rehearsal. Use synthetic data on an isolated host and trust the local build before executing it.

```sh
python3 -B scripts/verify_mycelium_quorum.py --governance \
  --bin-dir "$BIN" --suite "$MYCELIUMD_TEST" --membership-suite "$SWARM_TEST"
```

### Run from separate product directories

Use the [local packaging rehearsal](../scripts/release/mycelium_bundle.md) to assemble and verify the four unsigned packages. Keep one storage owner for each pool, even when all three applications are installed. Run the [startup and interruption checks](../scripts/verify_mycelium_coexistence.py) with the separately saved manifest digest to exercise the exact programs from their separate directories. These tests use isolated generated files, test trackers and a local-only Mycelium profile. Add `--tracker-recovery` to exercise saved tracker waits, automatic restart and withdrawal of restart permission with the other job serving the original file.

### Exercise delayed storage startup

After the local build, run the [startup rehearsal](../scripts/verify_mycelium_storage_startup.py) against the same four binaries.

```sh
umask 077
python3 -B scripts/verify_mycelium_storage_startup.py --bin-dir "$PWD/target/debug"
```

The test withholds storage twice, for 70 seconds each time. First it checks existing cross-seeds and tracker updates. Then it restarts MonarrBT before storage and checks for silence until the original pool returns. Both jobs must resume and serve fresh reads, and both must stay stopped after permission is withdrawn. Use `--delay-seconds 2` for a quick smoke test. See [recovery checks and limits](operations/mycelium-qualification.md#storage-startup-and-tracker-recovery).

## Choose a configuration

| Process | Independent entry point | Optional connections |
|---|---|---|
| [Mycelium](../crates/monarr-swarm/README.md) | `myceliumd serve --profile DIR --socket PATH` and `myceliumd ui --socket PATH` | `--storage-socket PATH` for local availability. Add `--peer-socket PATH` on a receiver for trusted local transfers. |
| [MonarrBT](../crates/monarr-bt/README.md) | `monarrbt serve --state DIR --socket PATH --storage PATH` | Add `--mycelium PATH` to inspect signed bindings and verify ranges. |
| Monarr | `monarr --config FILE serve` | Set the variables below on the daemon. The CLI uses Monarr's existing same-user command channel. |
| [Storage owner](../crates/monarr-storage/src/payload/mod.rs) | `monarr-storaged --state DIR --socket PATH --root POOL` | Existing-file adoption, reads and hardlinks work by default. Only enable `--allow-writes` on a dedicated, controlled receiving pool. |

Use separate **0700** directories for each process's private state and sockets, outside the payload root. Use an existing single-device payload root. Every file and directory must be owned by the operator and inaccessible to other writers. Every existing hardlink to a pooled file must be inside the pool. Nested pools, symlinks, unknown external aliases, unsupported mounts and identity conflicts require review. Keep Monarr metadata, application logs, metainfo and sidecars produced by external tools outside the pool. No other client or operator may write to enrolled payloads independently.

### Pair Monarr

Follow the Mycelium guide to start a local sender and authorize its synthetic file. Set the profile pin from the expected sender's `myceliumd status` output through a trusted channel. Use the same broker for the library and binding.

```sh
export MONARR_STORAGE_SOCKET="$D/store.sock"
export MONARR_MYCELIUM_SOCKET="$D/alice.sock"
export MONARR_MYCELIUM_PROFILE_ID="$ALICE_PROFILE_ID"
export MONARR_BT_SOCKET="$D/bt.sock"
export MONARR_ECOSYSTEM_LIBRARY="$D/files/library"
monarr --config "$CONFIG" serve
```

Use absolute paths. Create the library directory within the pool before starting storage. Omit unused connectors. The optional profile pin makes Monarr reject a different signer at the configured socket. The operating system user remains the local trust boundary. Run these commands from another terminal with the same config path. Set `ID` to an authorized local binding ID.

```sh
monarr --config "$CONFIG" ecosystem status
monarr --config "$CONFIG" ecosystem jobs
monarr --config "$CONFIG" ecosystem catalog
monarr --config "$CONFIG" ecosystem bindings
monarr --config "$CONFIG" ecosystem import "$ID" --name "Survey.mkv" --title "Survey"
monarr --config "$CONFIG" ecosystem import "$ID" --name "Survey.mkv" --title "Survey" --execute
monarr --config "$CONFIG" ecosystem library "$FILE_ID"
```

Use the returned `file_id` for the library read. `offer FILE_ID` verifies an existing library record. With `--execute` it binds the authorized file for local Mycelium reads. `receive ID --sha256 DIGEST` authenticates a peer manifest and previews reuse. `season --file ID:SHA256 --file ID:SHA256` previews an ordered list. Append `--execute` to transfer. Use `--max-blocks N` to stop after a block budget and `transfers` to inspect progress. The server honors the Monarr mutation lock. A library import is a separate choice. No local action grants permission to publish a release or changes membership or score.

### Browse private rescue offers

Use the member's local socket to see [signed offers already delivered to this profile](operations/mycelium-rewards.md#browse-delivered-offers). The member needs a current CAPMail login and `reward` permission. Standalone Mycelium can list offers without Monarr or a storage broker.

```sh
myceliumd --socket "$SOCKET" rewards offers
myceliumd --socket "$SOCKET" ui
```

In the terminal panel type `offers`, then `offers CURSOR` if another page is available. The count and bonus tier describe the original quote. They do not measure current swarm health. Use `offer SLOT` in this panel to review one proposal before deciding whether to sign.

For the same read-only list through Monarr, set `MONARR_MYCELIUM_PROFILE_ID` on the daemon even for a local profile. Configure both Mycelium and storage sockets as above. Monarr checks the shared pool, including any connected MonarrBT, and binds the request to the selected profile and transport. A normal TLS pair also needs `MONARR_MYCELIUM_TLS_PEER_SHA256`. A responder without a transfer partner uses the settings below. Isolated test pairs cannot use this command.

```sh
monarr --config "$CONFIG" ecosystem rescue-offers
monarr --config "$CONFIG" ecosystem rescue-offers --after "$NEXT"
```

Run the second command only when the first returns a non-null `next`. Use that value as `NEXT`. Each page holds up to 20 offers. Monarr can neither prepare consent nor sign through the responder. Browsing starts no request, transfer or payment.

### See private service progress

Enter `progress` in Mycelium's terminal panel or run `myceliumd --socket "$SOCKET" rewards progress`. This requires active reward permission and a [signed record from the authority](operations/mycelium-rewards.md#show-a-member-their-own-progress). The record shows your service totals, annual history, qualifying weeks and months, First Watch and Long Service. The record stays private and confers no publishing rights. To bind your local rescue ledger to that card for offline authority verification, see [Audit a wallet against a progress card](operations/mycelium-rewards.md#audit-a-wallet-against-a-progress-card).

### Verify the shared pool before receiving

Inspect `ecosystem status` alongside the individual service results. `shared_pool` is true when there is a storage identity to compare and all configured peers report it. False means at least one peer identifies a different pool. Null means the comparison is incomplete or there is no peer to compare. A matching identity alone does not establish that the service is online or able to write. A missing optional MonarrBT socket or a refused connection allows operation without it. A live wrong service, a stalled connection, an incompatible response or an unreadable identity holds the operation.

For receive, season, inspect and bind, Monarr sends the profile and pool identities it just checked, the connection mode and, for a paired connection, both TLS certificate fingerprints and the isolation flag. Mycelium checks them again before dispatch. A library offer retains the original profile selection through adoption and binding. The storage client pins an approved identity or learns the pool on its first successful health check. Every file operation names that pool. The broker checks the name before touching a slot. Existing Mycelium journal entries and MonarrBT registrations carry the expected pool across a restart. A fresh setup still needs a trusted initial pairing. Verify the intended sockets and set `MONARR_MYCELIUM_PROFILE_ID` before first use.

**Upgrade the broker and clients as a compatible set.** A health probe can succeed across versions that reject each other's file requests. Check actual reads and a disposable transfer in isolation before switching any service. Preserve existing seed readers, markers, journals and signer state. If you see `storage_pool_changed`, restore the original broker and recheck the partial there. Never clear a pin, initialize another receiving pool or copy a partial to get past this check.

### Storage and failure behavior

The owner records claims in a private SQLite journal and creates a `.monarr-storage-pool` enrollment marker. Broker object IDs are local to the pool. A content match requires the per-file Merkle root, length and SHA-256. A path or title cannot authorize reuse. New arrivals need 16 KiB block proofs. They write to the single final object with a fenced writer and checked prefix. Incomplete files cannot become verified bindings. The current proof tree has a 2 TiB per-file implementation limit. Large-tree logic has reduced-scale tests. A full-size deployment has not been qualified.

**Storage upgrade for individual files and season packs.** Upgrade the broker before receiving. A new direct receive on a writable pool registers the approved identity before saving its transfer record. A season that needs writes registers the entire plan before the first block. The first new protected identity advances the storage journal to [version 4](operations/seed-reader-pins.md#recover-storage-metadata), even if the transfer then has to wait. An older broker cannot reopen that journal. Existing v3 journals keep verified readers while new writes wait for an [independent audit and explicit upgrade](operations/seed-reader-pins.md#upgrade-an-audited-v3-pool). A damaged v4 protection set holds new writes and cannot be resealed by that command. Previews and reuse of registered complete files leave the version and pool marker unchanged. Preserve both the current journal and the matching pool marker across upgrades.

If a response is lost, inspect the owner and repeat the original request with the same identifiers. The import operation checks the signed statement, broker object, restricted scope, destination and catalog before linking. It rechecks the linked file before an atomic catalog update. The filesystem link and SQLite commit are separate steps. An interrupted or conflicting operation can retain a pinned name pending review. Never remove an incumbent, move the pool, delete a key, or start a second owner to resolve a hold. One season consists of ordered per-file commits. Already verified files remain available after an interruption. Detach retires a reference and preserves the file. A retired Mycelium ID cannot be replayed to re-enable service.

### Optional network connections

For a previously enrolled member, [standalone renewal](operations/mycelium-profile-renewal.md) uses `serve --capmail --auto-renew` with two private HTTPS services. Run the coordinator and profile issuer under independent policies. Automatic renewal keeps the original profile, membership, mailbox and TLS pairing. Inspect the renewal state separately from mailbox access.

For member transfers Monarr checks protocol version 2 and local receive permission before asking for a preview or download. Both peers need [current issuer approvals](../crates/monarr-swarm/README.md#authorize-both-endpoints) for the same swarm, governance generation and certificate pair. A local status check cannot establish a remote peer's authorization.

For a local rehearsal with expiring membership and a witness removal, run `python3 -B scripts/verify_mycelium_quorum.py --governance` from the workspace. The production mailbox verifier connects to a test HTTPS provider on loopback with two synthetic identities. The standalone profiles use signed grants and distinct storage pools. The test revokes the sender mid-transfer, checks that the next block is refused, restores access and verifies that resume and replay use the original file. See [local evidence and remaining release gates](operations/mycelium-qualification.md#signed-roster-changes-and-standalone-transfers).

Use `python3 -B scripts/verify_mycelium_quorum.py --wall-clock` to exercise normal polling intervals in separate standalone member processes. This tests automatic same-day key rotation, a coordinator outage, mailbox denial, automatic recovery and restart while a transfer is incomplete. See [renewal diagnostics and local verification](operations/mycelium-profile-renewal.md#find-the-point-of-failure).

Run `python3 -B scripts/verify_mycelium_quorum.py --integrated-timers` to repeat with both Monarr households and a real MonarrBT serving two loopback tracker jobs. Check the [combined results](operations/mycelium-qualification.md#automatic-renewal-on-normal-service-timers) for peer reads at every transition, including when both Mycelium services are offline.

Monarr uses a same-user Unix control socket even when Mycelium talks to a paired machine. Set both `MONARR_MYCELIUM_PROFILE_ID` and `MONARR_MYCELIUM_TLS_PEER_SHA256` on the Monarr daemon from the trusted installation record. The latter is the lowercase SHA-256 of the remote peer's DER certificate. A different profile, peer or unpaired service fails the check. For disposable labs only, using Mycelium's `--isolated-pair` also requires `MONARR_MYCELIUM_ISOLATED_PAIR=1`. Omit this from a member deployment. Use the [profile enrollment procedure](../crates/monarr-swarm/README.md#issue-a-signed-access-grant-offline) and check that authentication is current.

An ordinary job has no tracker session. [MonarrBT](../crates/monarr-bt/README.md) requires an allowed tracker origin and an explicit seed action. [Active seed handles](operations/seed-reader-pins.md) preserve reads during a storage restart. The [signed reward importer](operations/mycelium-rewards.md) requires an independent authorization, observed service and a funded allocation. No reward is triggered by import, transfer, tracker response or starting a listener.

The optional [one-use proof responder](operations/mycelium-responder.md) requires `serve --capmail --storage-socket ... --rescue-dir ...`. First [bind each real file](operations/mycelium-responder.md#check-the-members-receipts) to the assigned member's profile in the same pool. An empty local catalog can then admit the exact issuer-approved release through `import-rescue-manifest --id ... --execute`. Both preview and execution check the signed receipts. Only `answer-rescue --id ... --execute` opens a short-lived proof listener. It cannot serve ordinary file transfers.

**Monarr with a rescue responder and no transfer partner.** Set `MONARR_MYCELIUM_PROFILE_ID` from the trusted enrollment, configure both local sockets and use the same enrolled pool for the library and any connected MonarrBT. Leave `MONARR_MYCELIUM_TLS_PEER_SHA256` and `MONARR_MYCELIUM_ISOLATED_PAIR` unset for this installation. Preserve these settings on installations expecting a transfer partner. A missing partner there is an error.

Monarr checks the profile, current CAPMail login, reward permission and absence of a transfer endpoint. It can import a verified local binding or offer a verified library file back to that profile. Use the same-user Mycelium CLI to list bindings. The responder connection accepts local inspection, binding and the [read-only rescue offer list](#browse-private-rescue-offers) from Monarr. Receiving an episode or a season requires a separately configured source. A library entry remains readable from Monarr if Mycelium goes offline. See [the integrated exercise](operations/mycelium-rewards.md#library-import-during-renewal).

For a broker-backed three-episode pack, run `python3 -B scripts/verify_mycelium_rewards.py --independent`. The two [witnesses](operations/mycelium-witness.md) measure the middle episode while both MonarrBT jobs serve the same three files. Each observer waits for the matching seeder after a mailbox refresh. The [collector](operations/mycelium-collection.md) validates both signed reports and publishes the three review files together. The test compares offline delivery with a [mutually authenticated fetch](operations/mycelium-collection.md#fetch-both-reports-over-mutual-tls) from both witnesses on loopback. Only the fetched evidence proceeds to review. The [issuer review](operations/mycelium-review.md) signs the assignment pair offline. The budget authority checks the same pair before reserving points. The temporary member profile holds neither signing key.

Run `python3 -B scripts/verify_mycelium_rewards.py --pack` to [check episode rewards on a shared season](operations/mycelium-broker-seeding.md#rehearse-a-season-pack). The pack uses a contiguous tracker layout and a padded Mycelium layout. Both read from the same three files. The verifier checks the middle episode independently and tests the effect of taking its storage binding offline.

To [exercise the shared object during reward measurement](operations/mycelium-broker-seeding.md), run `python3 -B scripts/verify_mycelium_rewards.py --managed`. Two independent loopback trackers and the Mycelium reader share one generated file. This rehearsal runs the embedded transport inside a test process alongside standalone storage and MonarrBT. Leave the embedded module disabled in the standalone deployment above.

To [measure a synthetic service interval and reconcile the wallet](operations/mycelium-rewards.md#rehearse-locally), run `python3 -B scripts/verify_mycelium_rewards.py --measured`. This uses a separate temporary seed outside the broker pool. The signed observations bind the exact profile and lease verified for that interval. Keep earlier observations in the audit history and start a fresh measurement after lease renewal.

### Scope of the evidence

The local proof uses one OS identity. Two local profiles cannot establish two independent contributors. The [two-machine rehearsal](operations/mycelium-qualification.md) uses temporary installations with separate pools. Neither procedure migrates an existing tracker client or assumes its obligations. Existing installations and externally managed files remain subject to the [cutover and release gates](design/mycelium-standalone-cutover.md). Keep original clients running outside the test pool.
