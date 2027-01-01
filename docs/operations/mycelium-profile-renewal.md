# Standalone membership renewal

**Release status — private qualification only.** Enable separately per member. The member process can retrieve a quorum-approved lease and operational epoch, request matching profile permissions from an authorized issuer, then check CAPMail before activation. The issuer cannot choose the member's endpoint, expand its existing grants or redirect a mailbox. No renewal operation acquires a payload or changes a tracker job.

[Embedded Monarr renewal](mycelium-renewal.md) · [Initial enrollment](../../crates/monarr-swarm/README.md#issue-a-signed-access-grant-offline) · [Release gates](mycelium-qualification.md)

## Authority and setup

The coordinator and witnesses can use [dated epoch files](mycelium-renewal.md#use-dated-epoch-files) for automatic selection across UTC days. The [automatic publisher](mycelium-epoch-publisher.md) can run the daily exchange on behalf of an authorized panel. The member coordinator and witnesses use the resulting daily files. Each member still receives its key inside an independently authorized renewal. The online profile issuer still needs a current policy.

1. Enroll the original member using the existing profile, node key, offline grant and pinned CAPMail trust. Keep the original `capmail.json` and its standing file. They define the initial identity, access scopes and pairing. Confirm one successful authenticated login and a durable enrollment. A fresh empty database cannot reconstruct enrollment from a renewal alone.
2. Configure the [coordinator and independent witnesses](mycelium-renewal.md#issue-fresh-leases-using-separate-witnesses) for that member. They must agree on the exact signed history, member certificate, operational epoch material and duration. Rotate the upstream epoch material on schedule. The coordinator serves `/governance` and `/renew`. For overnight operation [run the publisher](mycelium-epoch-publisher.md#start-the-services) or [stage the next UTC epoch](mycelium-renewal.md#stage-the-next-utc-epoch) on those authorities. Keep both keys out of the profile issuer policy.
3. Authorize an operational supernode to sign profile grants for this specific member. This service requires **online access to the pinned profile issuer signing key**. Use a separately protected issuer host. Only enable this role for an identity explicitly approved for online signing. Preserve any offline-only key offline. If the current issuer is restricted to offline use, continue manual grants unless the operator separately re-enrolls with an approved online issuer. Never give this key to members, a public web service or a tracker. The signing key itself may carry authority beyond this service's policy. Deployment review must address key isolation, audit, revocation and recovery.
4. Create a separate private 0700 directory on the issuer. Use single-link 0600 regular files outside payload storage. Provide a distinct TLS identity (`cert.der`, `key.der`), the issuer's Ed25519 PKCS#8 key (`issuer.pk8`), and `config.json` with the same member ID, node public key, swarm and governance generation as the coordinator and a **different**, independently random token. The [relay configuration](mycelium-renewal.md) lists the exact fields.
5. In the same directory create `policy.json` using the [offline profile policy](../../crates/monarr-swarm/README.md#issue-a-signed-access-grant-offline) with an explicit `governance_generation`, the full ordered `governance` and two additional required fields. Use `mailbox` for the exact lowercase enrolled address and `expires_at` for a UTC Unix timestamp in seconds. The remaining authorization may span at most 31 days. It must cover the complete lease. The member and issuer must agree on the exact set of scopes and both TLS pins. Scope order may differ. Unknown or repeated scopes fail validation. Keep the original signed bytes and enrollment pins intact. Preserve the private `nonces.json` replay journal across restarts. Removing the policy stops new approvals. Restart with reviewed configuration after changing any pin.

```sh
mycelium-renewald --role profile-issuer --credentials "$ISSUER_DIR" --listen "$PRIVATE_ADDR"
```

This role serves only `POST /profile`. Each request requires both the per-member service token and the enrolled member's signature over a domain-specific, timestamped request with a fresh nonce. The issuer verifies the grant policy and enrollment evidence. The signed request contains the new standing lease, genesis, certificate and subnet attestations. The member keeps the epoch key, mailbox token and signing key local. An answer contains only the approved profile configuration. Request and reply are limited to 128 KiB. Never log them. The signed request time has a tolerance of 60 seconds within the same UTC day. A lease has its own strict start. If the issuer clock trails both the member and coordinator, the [issuer](../../crates/monarr-swarm/src/bin/mycelium-renewald/service.rs) authenticates the pinned member's request and waits up to three seconds for that signed start. During this interval it holds no credential directory lock and consumes no nonce. It then checks local time, policy, signer, request and standing again. Withdrawing the policy during the wait blocks issuance. The issuer durably records the nonce before returning a grant.

## Member

Place `renewal.json` in the private profile. Use independently provisioned credentials for the two HTTPS origins. Replace every placeholder below through the normal secret provisioning mechanism. Do not pass tokens as command arguments. Each TLS trust anchor is standard Base64 DER. The host must match the certificate.

```json
{
  "coordinator": {
    "url": "https://coordinator.example.test/renew",
    "token": "<dedicated renewal bearer>",
    "tls_root_der": "<coordinator trust anchor>",
    "sync_governance": true
  },
  "issuer": {
    "url": "https://issuer.example.test/profile",
    "token": "<separate issuer bearer>",
    "tls_root_der": "<issuer trust anchor>"
  }
}
```

Add `--auto-renew` to the existing authenticated service command. Retain the original storage and paired transport arguments if configured.

```sh
myceliumd --socket "$CONTROL" serve --profile "$PROFILE" --capmail --auto-renew
myceliumd --socket "$CONTROL" status
myceliumd --socket "$CONTROL" authenticate
```

The service checks at startup. With `--auto-renew`, the normal interval is 60 seconds measured from the start of the previous pass. It wakes earlier for UTC midnight, half of the signed lease lifetime or the transport permit renewal window. For a short permit the scheduling lead is capped at half its lifetime from lease issuance. Refreshing CAPMail alone cannot move the lease midpoint. An unauthenticated profile retries after 15 seconds. A failed renewal with a still-valid session shortens retries as expiry approaches. A manual `authenticate` uses the same checks and reschedules the timer.

A [paired transfer permit](../../crates/monarr-swarm/src/profile_issue/permit.rs) ends at the earliest of its signed expiry, one hour from issuance or the next UTC midnight. Both peers enforce the day boundary on older permits too. An original signature can still identify a predecessor during renewal. Before approving a new pair, both the offline and online issuer require today's standing and operational day. The worker waits for the day change instead of trying to obtain tomorrow's permit early. Other lease and governance deadlines still apply.

A successful mailbox check can leave paired access unavailable. If a signed grant includes transfer privileges, yesterday's standing leaves `capmail.scopes` empty even before the first automatic renewal. The member can finish enrollment. Reward claims on that mixed grant must wait for current standing, even if the transport permit file field is missing. Offline grants for rewards alone retain their signed lease limits. Inspect the active permit and standing before sending or receiving. Both members need current grants. Existing MonarrBT tracker jobs can continue using their storage bindings during a Mycelium renewal gap.

If a slow check spans UTC midnight or crosses the applicable renewal time, the scheduler requests a follow-up within one second of finishing. A newer grant with a later renewal time supersedes the earlier one. A pass that starts after the boundary resumes ordinary retry timing. This prevents a failed attempt from causing a tight retry loop.

After enrollment the service polls signed governance on each refresh. It requests a successor when no bound epoch exists, half the lease has elapsed, the day changes or a transport permit expiring before midnight enters its renewal window. That window covers the last five minutes or the last half of the permit lifetime, whichever is shorter. A four-minute lease with a matching permit first becomes due at two minutes. A forty-second permit on a six-hour lease becomes due at twenty seconds. A verified governance change or an [advisory higher same-day revision](mycelium-renewal.md#learn-about-a-same-day-revision) can bring the request forward. A first enrollment must finish before the next check requests a successor. No timer extends a signed deadline. Allow for coordinator, witness, issuer and mailbox request time when choosing the lease duration.

A coordinator or permit issuer whose clock runs slightly ahead can give a member a new document that is not valid yet on every poll. For each such response on the same UTC day the [member](../../crates/monarr-swarm/src/live/timing.rs) can wait up to three seconds for its own clock to reach the signed start. It then checks the real time again and applies the normal verification rules. A larger gap, day mismatch or expired response fails. No lease starts early or gains extra lifetime. Keep the clocks synchronized. This wait cannot supply missing mailbox approval, epoch keys or an unavailable signer.

On a renewal pass the member verifies a signed history before requesting standing. It validates the complete package against its own database before asking the profile issuer for a new grant. It requires the same member key and ID, profile, issuer, mailbox, server key, scopes and endpoint pins. A changed approval requires separate operator review. A new permit requires a fresh handshake. A receiver can retry a read once on a new connection when a cached channel closes during renewal. An explicit refusal ends the request. A failed authorization check invalidates even idle connections. Restoring access requires fresh verification. A proof job retains its original authorization limits. A closed interval can still reach the wallet after renewal under the [historical service checks](mycelium-rewards.md#lease-changes-and-older-evidence). Keep the original profile database. Never change the lease on a signed job or claim.

Use `capmail.authenticated`, `capmail.renewal.state`, `checked_at`, `last_installed`, `epoch_day`, `epoch_revision`, and the endpoint authorization fields together. The timestamps are local observations. `last_installed` records an installation during the current process. `renewal_unavailable` means no successor was accepted on that pass. A still-valid credential can continue after its ordinary CAPMail check. A failed check or an expired lease holds privileged operations. A running control socket alone proves no membership.

### Renew a handoff

When A goes offline, B can temporarily switch from receiving from A to serving C. B keeps the same profile, verified files and storage pool. B's independent MonarrBT jobs can keep serving. The switch changes the direction of B's Mycelium connection. It does not open both directions at once.

1. Upgrade the issuer and both clients before enabling the policy. Start with the [signed handoff setup](../../crates/monarr-swarm/README.md#hand-a-verified-receipt-to-a-new-member). Keep B's original `capmail.json`, standing record and signed `handoff.json` in the private profile. Record the original IDs. Keep the downstream transport identity separate.
2. Keep B's primary online policy set to `receive` with its original TLS fingerprints. It can retain a previously approved `reward` scope. It must exclude `export`. Merge the following optional object into **B's online issuer policy.json**. Replace both placeholders with the verified SHA-256 fingerprints of the downstream TLS certificates. The two incoming and two downstream fingerprints must all differ. This object is rejected in offline policies and member requests.

```json
{
  "handoff": {
    "local_sha256": "<B downstream certificate fingerprint>",
    "peer_sha256": "<C receive certificate fingerprint>"
  }
}
```

3. Restart the authorized issuer with the reviewed policy, same address and intact nonce journal. Give C its own approval to receive from B and its own renewal services. Stage tomorrow's approved epoch for both members. Use `--capmail --auto-renew --handoff` on B with the downstream identity and C's certificate. Use `--capmail --auto-renew` on C in ordinary receive mode. Keep credentials and policy outside the managed pools.
4. Check B's `handoff` and `local_export_authorized` and C's `local_receive_authorized` before and after renewal. B's original profile and pool IDs must match. Issue a separate grant on B for each approved file. Renewal cannot lengthen a file grant, create publishing rights or earn points. Reissue an expired grant only after review. Resume with the same identities and partial file.

The [issuer](../../crates/monarr-swarm/src/profile_issue/permit.rs) signs the export permit against the exact receive permit, with the same governance generation, issuance time and deadline. Both expire by UTC midnight. The member verifies both signatures before installing the lease, epoch and permissions together in private `renewal-active.json`. B's [local checks](../../crates/monarr-swarm/src/bin/myceliumd/auth/handoff.rs) also require the original signed choice of recipient. An older handoff file can establish this choice but cannot authorize a transfer on an expired lease. A manually issued supplement remains usable only for its matching current membership and validity window.

**Restoring an existing handoff.** If the issuer omits the route or approves a different peer, B can keep its authorized reward access while export stays off. After the enrolled listener opens, a normal check can request a new signed grant for the original route before the primary lease is due. It still needs the online authorities and the signed local enrollment. An unsuccessful optional retry on the same day, key revision and governance generation leaves the valid primary grant in place. Correcting the issuer policy for C can restore service on a scheduled check without changing the epoch or restarting B.

The first unsuccessful retry sets a 45-second minimum interval. Repeated attempts double that interval up to 15 minutes within a process. Checks continue on their usual schedule. Manual checks share this limit. Ordinary lease, day, governance and key changes take priority. For a first handoff, obtain an approved grant before opening the listener. An unapproved listener cannot trigger an early repair.

**Withdrawal and rollback.** Revoke individual file grants on B for an immediate local stop. Remove the entire `handoff` field from B's issuer policy and restart the issuer with its journal intact. The policy change takes effect on the next successful issuance. Confirm B's renewed profile no longer authorizes downstream transfers and that the original receive mode can reopen. An issuer outage can leave an earlier approval usable until its deadline if all other checks still pass. Mailbox denial suspends access. Older clients may reject the additional field. Verify a fresh primary-only renewal before downgrading. Keep the enrollment, journals, tracker jobs and payloads in place.

### Find the point of failure

When a successor request fails or times out, inspect `capmail.renewal.held_at`. It identifies the step being attempted. It cannot establish why a remote service refused the request. The next check clears the field. The daemon keeps endpoints, identifiers, credentials and response bodies out of this diagnostic.

| Step | Check first |
|---|---|
| `enrollment` | Original enrollment, member signing key, local standing, governance and ability to construct the signed request |
| `configuration` | Private renewal file, permissions, separate pinned coordinator and issuer settings |
| `governance_request` | Coordinator availability, TLS, poll authorization and response to the governance request |
| `governance_check` | Signed history, consistency with the local head and any removals |
| `quorum_request` | Coordinator renewal response, available witnesses and staged policy |
| `quorum_check` | Membership evidence, successor lease, epoch material and preparation of the issuer request |
| `issuer_request` | Independent issuer availability, TLS and request authorization |
| `issuer_check` | Returned profile, endpoint permissions, identity pins and consistency with the package |

The `checking` state has no completion time. It can coexist with an earlier session that still meets the ordinary checks. The daemon publishes a completed decision with the resulting permissions. A failed governance request can leave a valid member authenticated. A mailbox denial withdraws access. The `capmail_timeout` code identifies the mailbox probe deadline. The `membership_check_timeout` code covers the whole attempt, including local checks and activation.

If both renewal and authentication fail, follow the authentication state and the operation-specific authorization fields before acting on the renewal diagnostic. Resolve the cause and let the next check run. Preserve existing storage bindings, trust pins and grant deadlines.

## Recovery and limits

The daemon syncs and atomically publishes one private `renewal-active.json` before committing new lease and epoch metadata in the profile database. This file contains a **secret** operational key and standing token. Preserve the directory, original bootstrap, trust pins and journal together. The database stores fingerprints and signed metadata. Recovery revalidates the complete candidate, mailbox and lease before reuse. If publication succeeded and the database still holds the previous standing, a fingerprint of that predecessor identifies the original enrollment. Even if the staged grant expired during the interruption, the daemon can request a fresh successor. The fingerprint alone never authorizes a session. A replay of an earlier grant fails after supersession. Never delete or replace the original standing record, reset the replay journal or copy a member profile to a second host to bypass a hold.

Dropping `--auto-renew` stops new requests. The last published record remains subject to all validity checks. A verified governance removal can take effect even if later issuance fails. In an emergency revoke grants through governance, withdraw the issuer policy and rotate the affected keys. The renewal path cannot detect a remote revocation until it is delivered. New epoch material must be provided to the quorum in time. An interrupted rollout can leave a gap around midnight. Verify these conditions on independent hosts before live activation.

## Verify locally

Run `umask 077` and then `python3 -B scripts/verify_mycelium_quorum.py --wall-clock` from the repository root. Allow about four minutes after the build. Two separate test processes run the standalone service loop with the normal timer and a loopback HTTPS mailbox fixture. The test pauses a synthetic transfer, checks two automatic renewals per member, withholds coordinator policy for one member and denies the other mailbox. It checks recovery without manual authentication, restarts the services, resumes on the original partial file and replays the transfer. The operator supplies a new same-day revision to the authorities. This exercise cannot prove that a live authority will publish tomorrow's key.

Use `python3 -B scripts/verify_mycelium_quorum.py --integrated-timers` to repeat the same sequence with Monarr running for both households and MonarrBT serving the original file to two independent test peers. The sender's Monarr checks signed bindings and tracker jobs. The receiver's Monarr checks its pinned profile and resumes the standalone transfer after restart. Each checkpoint waits for new reads on both original connections. Both trackers must confirm their own final byte count before stopping. The test issues no rewards. For a reward-only member, [exercise scheduled renewal before settlement](mycelium-rewards.md#automatic-renewal-before-settlement) with two active tracker jobs.

Run `umask 077` and then `python3 -B scripts/verify_mycelium_quorum.py --governance` from the repository root. This accelerated exercise uses loopback HTTPS mailboxes, independent witness processes, profile issuers and two enrolled members. It advances the scheduler's elapsed wait while keeping the validity clock and six-hour issuance policy unchanged. After both members install revision 1, the operator releases a signed revision 2 to the active witnesses and then to the coordinators. The retired witness must keep its original journal. The [earlier local results](mycelium-local-transfer-continuity.json) used a four-minute grant and predate this change.

Look for `revisions` equal to `[0, 1, 2]` and `epoch_permit_replacements` equal to `2`. Both members must install the same new epoch key before lease half-life. The issuer replaces the sender's permit after the first committed block and the receiver's after the second. Both permits can retain the same UTC midnight deadline. Look for two new TLS connections during the same receive, one writer, the original export deadline and no new allocation. A separate revocation check requires the next block to be withheld and the idle channel to stay invalid after access returns.

The recovery check constructs a separate metadata database at the point just before committing the replacement. It confirms that mailbox denial preserves the previous standing, a subsequent valid check installs the published grant, the old grant is then refused and altered epoch material is rejected. It does not simulate power loss.

Review the [responder checks](mycelium-responder.md) separately for proof jobs, tracker continuity and reward replay. Before activation, repeat enrollment and a subsequent automatic renewal with the actual scheduled service, an independently operated issuer and both original hosts. Test across UTC midnight with the next authorized epoch available. Keep production on hold until the [release checks](mycelium-qualification.md#live-acceptance-in-order) pass.

### Verify late delivery

Use [the two-member exercise](../../scripts/verify_mycelium_daily.py) on a machine that has the five programs and their matching test helper. From the repository root with the default Cargo output directory, run the following. The build helper uses the Rust turnstile and identifies the test executable from the build result.

```sh
umask 077
SUITE=$(PYTHONPATH=scripts python3 -B -c 'import contextlib, sys
from verify_mycelium_handoff import build
with contextlib.redirect_stdout(sys.stderr):
    suite = build(via_monarr=True)
print(suite)') &&
python3 -B scripts/verify_mycelium_daily.py --bin-dir "$PWD/target/debug" --suite "$SUITE"
```

With a prebuilt set, pass its private binary directory and exact matching helper under `deps` directly. The harness verifies the files and hashes them before and after the run. It uses generated media and separate loopback mail, witness and tracker services. It waits for the next UTC day before enrollment if fewer than 330 seconds remain. Expect about three minutes of real polling after startup.

The original sender gives three episodes to the middle member, who switches to a handoff listener before the recovery interval. Both remaining members start with tomorrow's approved file and no file for today. They must hold renewal. Supplying today's document then a replacement revision must trigger two automatic installs each. A partial season must finish over the same route and preserve every destination file identity. Both tracker jobs must continue serving. See the [local results](mycelium-qualification.md#late-delivery-of-a-daily-key) for the distinction between this test and a real UTC change.

To generate both keys through three separate signer processes, run the [independent witness exercise](mycelium-epoch-publisher.md#rehearse-locally) with the same helper and add `--quorum`. This mode requires a helper built for a daily policy with no replacement keys. Add `--via-monarr` to exercise the app through a key change or run the [UTC rollover rehearsal](mycelium-epoch-publisher.md#cross-utc-midnight) separately. In this mode the harness waits before starting if fewer than 450 seconds remain in the current UTC day.
