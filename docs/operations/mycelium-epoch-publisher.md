# Automatic daily keys for Mycelium

**Qualification only.** An operator can authorize the same independent witnesses to generate a fresh operational key each UTC day. After the initial setup, no one has to copy a daily key into each member policy. [Member renewal](mycelium-profile-renewal.md) remains a separate decision for each identity, lease and transport permit. CAPMail still checks the account.

## Where each role runs

Use one publication group per swarm. Provision the publisher and each signing authority on independently controlled hosts. Each host can run several per-member roles for its own authority. The signing key stays with that authority. A designated publisher can receive the completed daily secret and must be trusted with it. Running this role on Muddle would require explicit appointment, its own credentials and an approved network path to each signer. The machine's name or SSH access grants no signing power.

| Host | Processes | Local source for the member processes |
|---|---|---|
| Publisher | One `epoch-publish` process and the member coordinators | The publisher's private directory |
| Each signer | One `epoch-witness` listener and that authority's member witnesses | That signer's private directory |
| Profile issuer | Existing independent issuer | No daily key |
| Member | Mycelium with `--auto-renew`, or the configured embedded worker | Receives the key through a verified grant |

Use distinct private directories outside all payloads and download paths. A writer locks its own 0700 directory. Single-link regular files must be owned by its service user and mode 0600. A member reader can pin a different local 0700 directory owned by the same account. There is no remote filesystem requirement. Use a separate operating system trust boundary per authority. Processes sharing the Unix account share its filesystem privileges. Do not mount all signing directories into a publisher or member machine.

## Provision one group

1. Deploy matching binaries. Check UTC clocks, signed genesis, retained certificate IDs, checkpoint history, governance generation and policy end dates. Plan a cutover at the next UTC day or explicitly authorize a higher revision than any already in use for today. Keep earlier journals. Never run two publishers or two independent signing processes using the same authority identity and separate histories.
2. Place an independently approved `epoch-policy.json` in each of the publisher and signing directories. Use only the fields below. The operator must securely provision the original signed envelopes. A mailbox, peer or publisher cannot supply replacements over this endpoint.
3. On each signer supply its own enrolled `witness.der` in PKCS#8, a distinct HTTPS certificate `cert.der` and TLS private key `key.der` in PKCS#8. Use a private `config.json` with only the signer certificate UUID in `id` and a dedicated random publisher credential in `token`. Use a fresh high-entropy printable token of 32 to 4096 characters for each link. Never reuse member tokens, lease collector tokens or mailbox secrets.
4. In the publisher directory put `witnesses.json` with exactly a `witnesses` array. Each entry has `id`, a literal `https://host:port/epoch` URL, that signer's dedicated `token` and the base64 DER trust anchor in `tls_root_der`. Every configured participant must be present. Each requires a distinct ID, origin, TLS public key and token. Keep this directory free of long-term signing keys.
5. On each host use the [daily member policy](mycelium-renewal.md#use-dated-epoch-files) for its ordinary renewal coordinator or witness. Leave its existing credentials, TLS, identity, enrollment, policy and nonce history in its own directory. Point its `--daily-directory` at the local publisher or local signer directory. This option rejects an inline schedule or an unavailable shared source. It never searches a second location.

| Field in epoch-policy.json | Meaning |
|---|---|
| `swarm_id`, `genesis` | Locally pinned swarm ID and signed genesis envelope |
| `governance_generation`, `governance` | Approved generation and complete signed history in order. The array may be omitted at generation zero. |
| `participants` | Sorted array of 3 to 8 distinct active supernode certificate UUIDs with distinct signing keys. Every selected signer must participate. |
| `valid_from`, `valid_until` | Inclusive start and exclusive end in Unix seconds, at most 180 days apart. Each independently chosen interval must cover the common issuance time. Certificate validity and governance still apply. |
| `revision` | Nonnegative 32-bit integer agreed across the panel. Keep it unchanged for unattended daily rotation. To replace a key today increase it explicitly on all hosts. |

### Start the services

Set these shell variables to local directory and private listener addresses only. The commands represent separate service units. Run the first on each witness host and the second on the designated publisher. Use the existing service manager to restart failed processes.

```sh
mycelium-renewald epoch-witness --credentials "$SIGNER_DIR" --listen "$EPOCH_ADDR"
mycelium-renewald epoch-publish --credentials "$PUBLISHER_DIR"
```

For a single supervised attempt add `--once` to the publisher command instead of running the resident publisher. Exit zero means all responses and the published key agreed. A second simultaneous writer is refused. The resident service checks every 15 seconds and at the next UTC boundary. It reports state changes on standard error. A previous successful publication can be checked locally during the same day. To verify all participants afresh, run a supervised single attempt with the resident publisher stopped.

Start the respective per-member roles with their existing configuration.

```sh
mycelium-renewald --role witness --credentials "$MEMBER_WITNESS_DIR" --listen "$APPROVE_ADDR" --daily-directory "$SIGNER_DIR"
mycelium-renewald --role coordinator --credentials "$MEMBER_COORD_DIR" --listen "$RENEW_ADDR" --daily-directory "$PUBLISHER_DIR"
```

## Decision and recovery

The [publisher](../../crates/monarr-swarm/src/bin/mycelium-renewald/rollover/publisher.rs) checks that the panel can agree on the same UTC second before recording a new decision. Clocks more than 60 seconds apart from the publisher are rejected at this step. Each signer checks its own authorization, the same signed governance head and its own certificate. The existing two-round exchange runs in the separate witness processes. The publisher relays commitments and sealed contributions. It never obtains the witnesses' long-term private keys.

Before choosing that second, every host checks its preceding decision in `epoch-round.json`. A new ticket cannot predate any earlier ticket, even after a restart or an interrupted vote. If a clock moves backwards, the panel waits for a common valid time without recording a new proposal. Keep all prior journals. A conflicting ticket already recorded by older software requires an explicitly approved higher revision or the next authorized UTC day.

Each witness verifies its own commitment and vote, derives a key and signs a confirmation covering the secret's digest, full signed summary, exact panel, roster head, day, revision and time. A public beacon by itself cannot authorize publication. Every witness requires all confirmations before installing its local document and returning the key to its authorized publisher. The publisher checks all results, then publishes last. Files are staged, flushed, rechecked and renamed locally. There is no simultaneous rename across machines. The coordinator and member witnesses still independently approve every lease. A partial rollout may temporarily hold new grants.

| Observation | Recovery |
|---|---|
| Missing approval, expired policy, unreachable endpoint or clock mismatch | Restore the authorized inputs or network. Initial preflight does not create a decision. A smaller panel cannot substitute. |
| A request times out | Keep the existing authority directory. The same ticket and cached responses allow a retry. |
| Restart after deriving or publishing the key | A matching request recovers the recorded decision. Identical retries leave the existing dated file in place. |
| A signer loses its temporary keys after any signer votes on that set of commitments and before durable derivation | A new commitment can conflict with another signer’s recorded vote even if the restarting signer had yet to vote. Authorize a higher revision across the retained panel or wait for the next authorized UTC day. |
| A published file disappears, changes unexpectedly or conflicts with a journal | Hold issuance, investigate and restore the exact authorized file only if still approved. Never delete or reset a journal to force a new choice. |
| Roster member removed | Apply the [signed roster change](mycelium-renewal.md#synchronize-a-roster-change) to every role, remove retired credentials, and use a new key and higher revision for a same-day change. Verify loss of access. |

Treat `epoch-round.json`, all dated files and any interrupted private staging files as secrets. The journal includes recovery material for its current decision. Protect crash dumps and backups and retire obsolete key files under the authority's retention policy. Never collect file contents as diagnostics. Removing a generation policy holds new exchanges. Already issued keys and grants retain their signed deadlines. Stop the affected renewal roles and follow signed withdrawal procedures for immediate changes.

## Rehearse locally

Use the [late delivery build procedure](mycelium-profile-renewal.md#verify-late-delivery) to identify the matching helper. Run the following in a private environment.

```sh
umask 077
python3 -B scripts/verify_mycelium_daily.py --bin-dir "$PWD/target/debug" --suite "$SUITE" --quorum --via-monarr
```

Leave off `--via-monarr` to run with standalone Mycelium. With it, the recipient uses the same Monarr process before and after the second key. It previews the partial season, checks the unchanged file identities and transfer record, resumes the original file and verifies all three signed receipts. Revoking one export must block another request. Neither variant provisions a replacement key or next-day file in the fixture.

The [exercise](../../scripts/mycelium_daily_quorum.py) withholds one approval and gives that signer a later start time. It checks two authorized revisions, distinct signers, eight member-specific readers, partial season recovery, cross-seeding and restart replay. It uses disposable loopback credentials. The [release checklist](mycelium-qualification.md#live-acceptance-in-order) still requires real hosts, independent operators, live account checks and the authorized tracker and reward trials.


### Cross UTC midnight

Run the following with the prebuilt set to wait for the next UTC boundary. The command can stay active for nearly a day. It checks the executable fingerprints before waiting and again before starting the services, and cancels if the machine wakes too late. It leaves the system clock alone.

```sh
umask 077
python3 -B scripts/verify_mycelium_daily.py --bin-dir "$BIN_DIR" --suite "$SUITE" --await-midnight-quorum --via-monarr
```

Ten minutes before midnight the rehearsal starts the publisher, three key signers and the per-member services. The test starts with one episode already present. Both members must acquire today's key before the day changes. The next key must appear only on the next UTC date with the same approved revision. The four key documents must agree, and all eight member authority journals must name the new day. Both recipients must install fresh leases and permits before transfer recovery. The test then restarts the receiving service and asks Monarr to resume the original partial. A successful result shows automatic membership renewal and an explicit download resume.

For an immediate start during the final 25 minutes of a UTC day, the build-and-run command is `python3 -B scripts/verify_mycelium_handoff.py --midnight-quorum --via-monarr --prebound-episode`. Allow time for compilation and enrollment. The older `--midnight` option uses prearranged keys.
