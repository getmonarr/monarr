# Upgrading the Mycelium mailbox bridge

**Coordinate both ends before switching.** This affects peer discovery, ping replies and catalog delivery in the embedded Monarr swarm. The standalone service still uses [CAPMail to check its own login](mycelium-profile-renewal.md). It has a separate issuer for membership. An authenticated poll cannot sign a lease or supply tomorrow’s key.

## Who can see what

| Surface | Visible after the change |
| --- | --- |
| CAPMail provider and recipient mailbox | Normal delivery fields, including the addresses. The configured address book remains private local configuration. |
| Signed Mycelium messages | New messages use `MYCELIUM_CAPMAIL_V2:` with signing domain `monarr.swarm.capmail.v2`. No delivery address field. A beacon still carries the member certificate, its existing mailbox commitment and an optional peer endpoint. |
| Active peer directory | Member ID, key, certificate, peer endpoint and timing. Schema 8 removes the mailbox column. |
| Control responses | Counts, recent poll and broadcast times, connection state, error presence and wire version where available. Ping receipts contain opaque IDs. |
| Existing records | Earlier messages, private rollback snapshots, operator configuration and old logs can contain addresses. Treat each as private. |

An operator with a candidate mailbox can match it against the existing commitment. Reused keys, endpoints or commitments may link accounts. Use an independent, random profile ID per swarm for [names and rankings](../design/mycelium-rescue-plan.md#a-username-in-each-swarm). Do not publish commitments as anonymous aliases.

The [bridge](../../crates/monarr-swarm/src/capmail_bridge.rs) checks the provider key, mailbox selection, active certificates and signed message domain. Provider protocol epoch 1 is unchanged. The [privacy checks](../../crates/monarr-swarm/src/capmail_privacy.rs) screen obvious mailbox text in catalog metadata, including JSON escapes and URL encoding. The sender can omit a suspect optional torrent attachment. It holds an unsafe signed manifest. The receiver rejects unsafe messages. These checks cannot find arbitrary encodings or hidden identifiers. They never rewrite a torrent, embedded watermark or media file.

## Upgrade procedure

1. Confirm that the incumbent storage owner and tracker jobs can keep serving independently. Record file identities and successful reads for both jobs. Defer the upgrade if it would interrupt an incumbent. Do not launch two writers on the same profile.
2. Before opening the database with the new build, reconcile the approved contacts on **both** machines privately. Each needs the other in its comma-separated `MONARR_SWARM_CAPMAIL_PEERS`. A V1 node could learn a route from inbound mail. V2 only uses explicitly configured destinations. Keep the original enrollment, keys, provider pin and mailbox. Do not copy an old peer list into the allowlist without checking it.
3. Upgrade the communicating bridges together. V2 can verify eligible V1 mail under its original prefix and signature domain. It always sends V2. An older receiver cannot read a V2 reply. Allow old outstanding pings to expire, then issue new challenges. Do not switch to unsigned or legacy sends on timeout.
4. On database open, [migration 8](../../crates/monarr-swarm/src/db.rs) drops stored peer addresses, replaces old error details and tombstones address-bearing receive keys. It preserves trusted keys, certificates, peer endpoints, ordinary replay records and broker reservations. A saved provider URL containing `@` or `%40` is withheld while its key and domain remain pinned. Resolve that case through explicit operator trust review. Never clear a key to make a poll succeed.
5. With the bridge active, preview `capmail_sync` using `{"dry_run":true}` on each side. This action itself sends no messages. The background poller runs separately. Compare `configured_peer_count` with the intended number, since malformed or self addresses are filtered. Confirm `capmail_wire_version` equals 2. `unconfigured_certificates` counts stored member certificates without a matching approved mailbox, including historical records. `withheld_routes` counts configured mailboxes with known certificates and either zero or multiple current trusted identities. Investigate expected contacts in either group. A newly configured contact can receive an initial introduction before a certificate is cached. Neither count proves remote configuration or reachability.
6. In the authorized test environment, exchange beacons and a new ping in each direction. Confirm a verified response, a catalog delivery and continuous tracker reads. A send acknowledgement alone does not establish receipt. Remove a test route and confirm traffic to it stops. Check [membership renewal](mycelium-renewal.md) and peer authorization independently. Removing a mail route does not revoke an otherwise authorized peer transport.

### Recovery

The private metadata backup `swarm.db.pre-v8.bak` preserves the old routes and is mode `0600` on Unix. Protect it with the same controls as the profile. Retain it only under the operator’s recovery policy. The upgrade cannot erase mail already delivered or promise forensic erasure of old storage. A database backup contains no payload copy.

If a contact is missing, correct the private configuration and retest. If a certificate has expired, obtain an approved replacement. Keep conflicting live identities on hold until their authority is reconciled. Avoid restoring a stale snapshot over newer replay history, revocations, broker reservations or ledger activity. Keep storage and seeding running independently during recovery.

## Local verification

The [bridge checks](../../crates/monarr-swarm/src/capmail_privacy_tests.rs) use generated memberships and a loopback mailbox. They cover a pair of version 7 databases reopening at version 8, a ping and reply before another beacon, revocation, changed delivery metadata, overlapping identities, old and new prefixes, reflected text and unsafe catalog fields. [Control tests](../../crates/monarr-swarm/src/control/capmail_tests.rs) check status, diagnostics, preview and execution. The [Monarr test](../../bin/monarr/src/runtime/swarm_bridge/tests/library_backfill.rs) uses a separate mailbox fixture to exercise discovery through authenticated library transfer.

```sh
~/bin/cargo-turn test --offline --locked -p monarr-capmail --lib
~/bin/cargo-turn test --offline --locked -p monarr-swarm --lib -- capmail --test-threads=1
~/bin/cargo-turn test --offline --locked -p monarr --bin monarr -- existing_library_to_authenticated_peer --test-threads=1
```

The [release checklist](mycelium-qualification.md#live-acceptance-in-order) still requires the original remote members, a live provider, an approved tracker and independently controlled reward authority.
