# Mycelium service

`myceliumd` runs the Mycelium module in its own Unix process and profile. Its CLI and terminal panel use the running service's private socket. They never open a profile database. Monarr and the general MonarrBT process can be absent, start later or disconnect.

The default is local operation. A local signature identifies the profile that verified a binding. It cannot confer membership, uploader permissions or service credit. Explicit pairing enables a separate transfer endpoint for a single authorized peer. The examples below use disposable profiles and synthetic files. The [qualification and release restrictions](../../docs/OPERATIONS.md#mycelium-verification-in-an-isolated-installation) still apply.

The embedded Monarr service has a separate [membership worker, renewal coordinator and witnesses](../../docs/operations/mycelium-renewal.md). It can renew an enrolled member's lease and rotate SwarmNoise keys without a working mailbox. It does not issue standalone access grants. [Upgrade both CAPMail contacts together](../../docs/operations/mycelium-capmail-privacy.md) and check the dry run for withheld routes.

For a [funded rescue offer](../../docs/operations/mycelium-rewards.md#review-an-offer-and-confirm-the-maximum), the issuer signs the final terms with `issue-rescue-offer`. Open the terminal panel with `myceliumd --socket "$SOCKET" ui`. Use `offer ID` to see the episode, size, rate, deadline and maximum. Only `accept ID confirm` immediately after a preview signs those terms in the panel. After private delivery, `commitment ID` verifies the funding receipt. None of these steps begins serving or pays the member.

For one approved assignment, [`myceliumd observe-rescue --execute --wait-ready-seconds 30`](../../docs/operations/mycelium-witness.md#arm-one-observation) can wait for the seeder to bind. [`myceliumd collect-rescue`](../../docs/operations/mycelium-collection.md) checks two signed reports against the issuer’s archived jobs and publishes the three review files together. No wallet or signing key is needed for collection.

The [offline issuer](../../docs/operations/mycelium-review.md) runs `myceliumd review-rescue` to check two independent service observations and sign their exact assignments. New [reward journals](../../docs/operations/mycelium-rewards.md#reserve-once-across-installations) can require this evidence before reserving points. The wallet receives no issuer or budget key.

A standalone [proof responder](../../docs/operations/mycelium-responder.md) can serve one approved witness from broker-backed files while MonarrBT continues seeding. It needs an authenticated profile, a signed assignment, independent local consent and an active catalog entry. An empty profile can use `import-rescue-manifest` to admit that exact signed record locally. Only `answer-rescue --id … --execute` opens the temporary proof endpoint. The command grants no publishing permission and cannot post points.

## Run without Monarr

Build from the repository root. Start the server in a private directory. Keep paths short enough for the platform's Unix socket limit.

```sh
~/bin/cargo-turn build --offline -p monarr-swarm --bin myceliumd
~/bin/cargo-turn build --offline -p monarr-storage --bin monarr-storaged
export PATH="$PWD/target/debug:$PATH"
D="$(mktemp -d /tmp/mycelium.XXXXXXXX)"
myceliumd serve --profile "$D/alice" --socket "$D/alice.sock" &
ALICE=$!
```

Once the socket is ready, run `myceliumd status --socket "$D/alice.sock"` or `myceliumd ui --socket "$D/alice.sock"`. The panel accepts `status`, `catalog [text]`, `bindings`, `transfers`, `inspect ID` and `quit`. Closing the panel leaves the service running. A fresh profile has an empty catalog. The `releases` array contains active catalog entries only. The separate `local_matches` array contains verified local references searchable by binding ID, storage object ID or SHA-256. These local files have no implied swarm approval.

Use `kill -TERM "$ALICE"` and `wait "$ALICE"` to stop this instance before reconnecting its profile to storage.

## Verify and serve an existing file

Keep metadata and sockets outside the enrolled file root. Only one broker can own a pool. Wait for each service to be ready before executing its client commands.

```sh
mkdir -m 700 "$D/files"
printf 'Synthetic Mycelium qualification payload\n' > "$D/files/example.bin"
monarr-storaged --state "$D/store" --root "$D/files" --socket "$D/store.sock" &
STORE=$!
monarr-storaged --socket "$D/store.sock" status
monarr-storaged --socket "$D/store.sock" adopt tracker-a example.bin
```

Set `OBJECT` and `SHA` to the returned `object_id` and verified `sha256`. Check the digest against the expected file before authorizing it. A second owner can reference the same physical file.

```sh
monarr-storaged --socket "$D/store.sock" bind tracker-b "$OBJECT"
myceliumd serve --profile "$D/alice" --socket "$D/alice.sock" --storage-socket "$D/store.sock" &
ALICE=$!
myceliumd bind --socket "$D/alice.sock" --object-id "$OBJECT" --sha256 "$SHA"
myceliumd bindings --socket "$D/alice.sock"
```

The binding receipt contains `id`, `object_id`, `size`, `sha256`, `pieces_root`, `public_key` and `signature`. Repeating a bind checks and returns the same binding. The Ed25519 signature covers the UTF-8 compact JSON array `["mycelium.local.binding.v1",id,object_id,sha256,pieces_root,size,public_key]`. Compare its key with the expected profile identity. The broker rechecks file identity, content and ownership for inspection. No private key, broker writer epoch, file path or payload is included in the receipt.

## Verify a local transfer

A recipient uses its own profile and a single operator-configured sender socket. Set `ID` to Alice's binding ID. Reusing the same broker demonstrates a zero-byte local match, even on a read-only pool.

```sh
myceliumd serve --profile "$D/bob" --socket "$D/bob.sock" \
  --storage-socket "$D/store.sock" --peer-socket "$D/alice.sock" &
BOB=$!
myceliumd receive --socket "$D/bob.sock" --id "$ID" --sha256 "$SHA"
myceliumd transfers --socket "$D/bob.sock"
```

For the independent recipient case, the [process tests](tests/myceliumd.rs) start a second isolated storage installation with an empty root and explicit writes enabled. They verify the sender's signed manifest, reject a forged manifest and bad block, pause after one 16 KiB block, kill and restart the recipient, finish in the same inode and verify the resulting bytes. They also show that a third profile reuses that recipient's existing object under its own local object ID. Independent installations represent different members. Never use a second installation to stage a second copy in a managed library.

```sh
~/bin/cargo-turn test --offline -p monarr-swarm --test myceliumd
```

## Receive a season without building a second pack

Supply one signed file ID and expected SHA-256 per episode or required sidecar. Omit `--execute` to check the whole list before writing any file. The terminal panel accepts `season preview ID:SHA256 …` and `season execute ID:SHA256 …`.

```sh
myceliumd season --socket "$D/bob.sock" --file "$ID1:$SHA1" --file "$ID2:$SHA2"
myceliumd season --socket "$D/bob.sock" --file "$ID1:$SHA1" --file "$ID2:$SHA2" --execute
```

The socket equivalent is `{"action":"season","files":[{"id":"…","sha256":"…"}],"execute":false}`. Pass 1–100 entries. Preview authenticates every manifest and checks the inventory without reserving or binding content. `files` shows each initial state in input order. A bound file already has a verified local receipt. An available file belongs to this pool and can acquire another reference. A resumable file has a durable checkpoint. Missing files need acquisition. Distinct content contributes once to `total_bytes`, `reusable_bytes` and `remaining_bytes`.

Execution checks the entire list again, then revalidates the sender as each file starts. Every finished file has an individual binding. A failed or paused transfer leaves completed episodes intact. Retry with the same list to resume. The optional `max_blocks` budget spans the whole operation and counts only newly received blocks. The response includes `received_bytes` for this call and `bindings` for the completed prefix, in input order. No concatenated season file or extra staging copy is created.

After execution, `progress` reports each file’s latest known state and remaining bytes in the same order as `files`. The initial list and `reusable_bytes` stay unchanged. If the broker had already saved a block before the receiver lost its reply, `reconciled_bytes` reports that recovered progress separately. It also includes bytes another profile supplied after the initial check. For each distinct file the service counts each byte once, so `total_bytes = reusable_bytes + received_bytes + reconciled_bytes + remaining_bytes`. Use `complete` and the ordered receipts to confirm that the whole list is bound. Zero bytes left alone cannot confirm a binding.

## Control and recovery

- The service accepts one newline-terminated JSON object per connection over a private Unix socket. It checks the operating system user. The user account is the local trust boundary. Keep the 0700 directories and 0600 socket private. No request can choose a storage root, destination path or peer address.
- `{"action":"status"}` reports protocol version 1, profile identity, local catalog, broker and transport readiness. `{"action":"inspect","id":"…"}` checks the current receipt. `bindings` and `transfers` page with `after` and `next`. Requests are limited to 16 KiB and replies to 512 KiB. The explicit `read` command returns up to 256 KiB of payload as base64. Keep that output out of logs.
- The broker owns all payload writes. A recipient first checks the signed manifest and expected digest, then looks up matching content. Only a confirmed miss permits a reservation on a broker with `--allow-writes`. The client and broker verify each block against the signed file root before writing. Completion requires the full expected SHA-256, file root and length. Unfinished objects stay out of verified bindings.
- To pause after a bounded number of blocks use `receive --max-blocks N`. After a lost reply, inspect `transfers` and repeat the original receive with the same sender ID and SHA-256. The broker checks the durable prefix and owns the write generation. A different sender, storage pool, copied profile directory, missing signer or inconsistent journal requires offline review. Never replace keys or delete locks to bypass a hold.
- `detach --id ID` permanently retires that local ID in this profile. The panel requires `detach ID confirm`. The operation preserves the original files and every other owner's reference. A stale retry cannot reauthorize a retired binding.
- To stop the example, terminate the two Mycelium services first and then the broker. Keep test data isolated from production directories.

```sh
kill -TERM "$BOB" "$ALICE"
wait "$BOB" "$ALICE"
kill -TERM "$STORE"
wait "$STORE"
```

## Send verified files to an explicitly paired recipient

The private Unix socket remains the only operator endpoint. A separate TLS 1.3 endpoint accepts two read-only requests, one for a signed manifest and one for a proof-bearing block. Each installation continues to use its own storage broker and private profile. Local `--peer-socket` and paired transport are mutually exclusive.

1. Generate a dedicated identity on **each** installation. Use a new directory outside the managed file pool. The command refuses to overwrite an existing identity.

   ```sh
   myceliumd tls-init --identity "$D/transport"
   ```

   Exchange only `cert.der` over an authenticated channel. Verify its SHA-256 against the fingerprint printed by the other operator before saving it as `$D/peer.der`. Keep both private keys in the original 0700 directory. Each certificate has a one-year validity period. The directory, remote certificate, transfer mode and dedicated manifest signer are pinned to this profile. Certificate changes need planned re-pairing. This build has no automated rotation or discovery.

2. Select the authorization mode. For an isolated test use `--isolated-pair` on both sides, bound to loopback as below. The CAPMail mode uses `--capmail` on both sides and requires [signed approvals](#issue-a-signed-access-grant-offline) for both transport certificates. The sender needs the `export` scope and the recipient needs `receive`. The two modes negotiate different application protocols. A missing, expired or unauthorized session prevents paired access. No automatic fallback occurs.

3. Configure each service using its own `$D`, private profile, socket and storage owner. For a loopback test use two separate disposable installations with distinct identities. For a separately authorized deployment, the listener and source options take numeric addresses. Wildcards are refused.

   **Sender**

   ```sh
   myceliumd serve --profile "$D/profile" --socket "$D/control.sock" \
     --storage-socket "$D/store.sock" --tls-identity "$D/transport" \
     --tls-peer-cert "$D/peer.der" --isolated-pair --tls-listen 127.0.0.1:48312
   ```

   **Recipient**

   ```sh
   myceliumd serve --profile "$D/profile" --socket "$D/control.sock" \
     --storage-socket "$D/store.sock" --tls-identity "$D/transport" \
     --tls-peer-cert "$D/peer.der" --isolated-pair --tls-peer 127.0.0.1:48312
   ```

4. On the sender, bind an authorized broker object using the earlier procedure. A binding alone is private. Grant access to one binding for up to seven days. The default is 24 hours. Repeating the same active grant preserves its ID and original expiration.

   ```sh
   myceliumd grant --socket "$D/control.sock" --id "$LOCAL_ID" --ttl-seconds 3600
   myceliumd exports --socket "$D/control.sock"
   ```

5. Give the paired recipient only the returned `export_id` and expected `sha256`. Use the export ID for `receive` or each `season --file` argument. A paired manifest is signed with a dedicated key and bound to both transport certificates. In member mode each party supplies its own authenticated swarm ID to the signature check. A mismatch prevents transfer. The manifest omits the swarm ID, local binding ID, storage ID, profile key, member ID, path and tracker data. Both peers verify the certificate presented during mutual TLS against the exact configured certificate.

   ```sh
   myceliumd receive --socket "$D/control.sock" --id "$EXPORT_ID" --sha256 "$SHA"
   ```

6. On the sender, revoke a grant by export ID. Revocation needs no network service. The sender checks authorization and the live binding for each manifest and block, including over established connections. Revocation persists across restarts. Already delivered bytes remain on the recipient. An explicitly issued replacement grant from the same authorized source can resume a matching partial object.

   ```sh
   myceliumd revoke --socket "$D/control.sock" --id "$EXPORT_ID"
   ```

The loopback process test covers unpaired access, wrong certificates in either direction, incompatible modes, rejected operator commands, expiration, revocation on an open connection and after restart, individual and grouped transfers, and uninterrupted access by two other storage owners. It does not certify external network availability, CAPMail deployment, multi-peer swarms or unattended certificate rotation.

## Issue a signed access grant offline

Only a trusted operator with an existing authorized supernode signing key can issue a profile grant. Run the command on the operator's offline machine. It opens no service endpoint, generates no issuer keys and contacts no network service. Give each application two separate, operator-owned 0700 directories outside the payload pool. Keep files 0600. Directory names passed on the command line should contain no mailbox addresses, personal names or secrets.

| Private input | Contents |
|---|---|
| `authority/issuer.pk8` | Existing Ed25519 supernode signing key in PKCS#8 DER. Keep this key in operator custody. |
| `authority/policy.json` | Independently approved pins and exact scopes for one application. Never accept this file from an applicant. |
| `bundle/request.json` | Only `mailbox` and `membership`. Membership contains the signed `genesis`, `certificate` and `subnet_attestations`. The lowercase mailbox must match the certificate commitment. |
| `bundle/standing.scap` | Current private, witness-signed standing lease for that certificate. |

Use the following policy shape. Replace every placeholder with an independently verified value. The root, issuer, member, profile and CAPMail server have distinct public keys. Use the profile's public `profile_id` from the local status command. For any `export` or `receive` scope the operator checks both transport fingerprints and the active governance generation. Zero represents genesis. The two profiles use opposite local and peer pins. For `reward` alone omit both transport pins. The generation may be omitted at genesis. Above zero, include the generation and a `governance` array of every signed checkpoint from generation one through that value for every scope. The complete policy must fit within 256 KiB.

```json
{
  "swarm_id": "<64 lowercase hex characters>",
  "root_key": "<genesis root public key>",
  "issuer_key": "<authorized supernode public key>",
  "member_key": "<certificate public key>",
  "profile_id": "<local profile public key>",
  "server": "https://mail.example.test",
  "server_key": "<CAPMail discovery public key>",
  "scopes": ["receive"],
  "local_sha256": "<own transport certificate SHA-256 in lowercase hex>",
  "peer_sha256": "<other transport certificate SHA-256 in lowercase hex>",
  "governance_generation": 0
}
```

Preview first. Sign only after confirming the approved scope and destination.

```sh
myceliumd issue-access --authority "$AUTHORITY" --bundle "$BUNDLE"
myceliumd issue-access --authority "$AUTHORITY" --bundle "$BUNDLE" --execute
```

The issuer verifies the signed genesis against the approved root and swarm, replays the signed history, checks the issuer against the active roster, and verifies the member certificate, standing, sponsorship and quorum of subnet attestations. Preview checks the existing signing key without issuing a grant. Execution creates a private `bundle/capmail.json` and refuses to replace an existing file. Output contains no mailbox, credential, or key. The offline issuer can process removals of existing witnesses. It cannot observe an update or revocation that the operator has yet to deliver. Current governance, standing and mailbox access are checked again at activation.

### Authorize both endpoints

The issuer includes a separate `transport_permit` in the bundle for paired access. Both installations must pin the same operational issuer and use the same installed governance generation. The [permit](src/bin/myceliumd/permit.rs) is signed for the swarm, the two ordered certificate fingerprints, approved transfer directions, generation, a commitment to the signed profile grant and its validity window. Its lifetime is capped at one hour and ends earlier if the lease or membership certificate expires. This is a conservative limit for offline issuance.

Upgrade both endpoints together. The member protocol uses `mycelium-transfer/2` and refuses the previous wire version. Existing profiles without a permit retain local authentication and require fresh approval before any member transfer. `mycelium-isolated/1` is separate and never supplies member authority.

After mutual TLS, peers verify the reciprocal approval before exchanging any export ID. Neither endpoint forwards its mailbox, tokens, member identifier, standing lease, profile key or storage receipts. Each side checks permissions before and after each request. Losing local authorization, changing grants, installing a different generation or reaching the earlier permit deadline stops use of the connection. When a renewed permit replaces the current one under continuous authorization, the receiver can repeat the same read once with a new TLS handshake. An explicit refusal ends the request. A failed refresh invalidates idle connections even if the same credentials become valid again. An existing, unexpired export keeps its original ID and deadline. The broker retains the partial in place.

The signed receive journal binds an authenticated partial to its member, ordered TLS endpoints, source signer, file root, digest, size and pool. A new export ID from the same authorized source can resume it. A changed identity or a legacy paired partial missing the required pins needs review. Leave the journal and the original payload in place.

Check `member_transport_version`, `local_receive_authorized`, `local_export_authorized` and `capmail.transport_permit_expires_at` on the local status socket. These describe local permission. The service verifies the peer during the connection. Renew the signed bundle before expiry using a fresh private output directory and atomically replace `capmail.json`. Refresh the daemon. A new lease also requires the [lease rotation procedure](#rotate-a-standing-lease).

Offline approval proves what the issuer authorized within its validity window. Each unmodified daemon separately authenticates its own mailbox. A remote operator cannot infer a peer's latest mailbox poll or an undelivered revocation from a permit. Withdraw an export immediately on the sender when needed. Deployments requiring instant global revocation need an online authority and distribution path.

### Hand a verified receipt to a new member

Suppose A sent B a film and three episodes. A has since gone offline. B can serve C from the same profile and pool. Each episode keeps its own receipt. This mode switches the Mycelium connection for B. Keep the broker and any existing MonarrBT jobs running. Do not move, reimport or stage payload files.

1. While the original route is available, record the profile and pool IDs privately. Check the signed receipts with `inspect`. Leave the original transport, enrollment, journal and any active renewal settings intact. The [handoff checks](src/bin/myceliumd/pair/handoff.rs) require a complete receipt with the original member and source recorded. A manual binding alone, an incomplete transfer or a receipt from isolated mode is ineligible. If B has already bound the exact episode, run an approved receive while A is online. Mycelium matches the signed offer to the existing storage object and records the recipient and sender in the private journal. It preserves the original binding and reports zero downloaded bytes. A preview grants no rights. Keep the updated daemon for this profile once it records paired reuse. Earlier versions cannot validate that record.
2. Create a separate transport identity for B with `myceliumd tls-init --identity "$D/downstream"`. Use a fresh receiving identity for C. Exchange the two public certificates over an approved channel. Check the fingerprints independently. Keep all private keys on their owners' machines.
3. Follow [offline issuance](#issue-a-signed-access-grant-offline) for both directions. B's second application must use the **same** member, mailbox, issuer, swarm, profile, standing lease and membership record as B's current receive approval. Request export to C only. Give C its own receive approval for B's new certificate. Both permits must match the active governance generation. Install B's new signed bundle file as `handoff.json` in B's private profile, owned by that user with mode 0600. Use an atomic rename of verified metadata. Keep B's primary `capmail.json` in place.
4. Stop only B's Mycelium receiver before switching modes. Use the same profile and broker. Choose a private numeric listen address. Use the existing `--auto-renew` option as well if B has automatic renewal configured.

```sh
myceliumd serve --profile "$D/profile" --socket "$D/control.sock" \
  --storage-socket "$D/store.sock" --capmail --handoff \
  --tls-identity "$D/downstream" --tls-peer-cert "$D/c.der" \
  --tls-listen "$PRIVATE_LISTEN"
```

5. Confirm `handoff` and `local_export_authorized` are true, `local_receive_authorized` is false, and both IDs match. Start C in ordinary member receive mode pinned to B's downstream certificate. Use `grant` on B separately for each approved binding. Give C only the new export IDs and expected digests. Use `receive` or `season` there. Use `revoke` on B to withdraw the grants. To go back, stop the handoff listener and restart the original Mycelium command with its original transport.

The [supplement](src/bin/myceliumd/auth/handoff.rs) is checked at startup and on authentication refresh. A successful mailbox check alone cannot turn on exports. Initial setup requires current approval. With automatic renewal enabled, a previously approved listener can reopen during an outage only with both original bindings intact. Transfers remain disabled until approval succeeds. A failed check can stop a running transfer. A permit expires within an hour and may expire earlier.

Every new lease needs a fresh signed supplement. An authorized issuer can [renew the handoff automatically](../../docs/operations/mycelium-profile-renewal.md#renew-a-handoff) for the same recipient. Otherwise install a new offline supplement matching the current lease and refresh authentication. Check export permission again. Keep the same downstream identity for a later resume. This procedure authorizes only the selected transfers. It grants no publishing rights or reward by itself.

### Authenticate the member

Before accepting an issued bundle, independently establish the five pins below through the operator's trusted enrollment channel. Keep them in a separate private, single-link 0600 file named `capmail-trust.json` in the member's 0700 profile. Never populate these pins by copying an unverified onboarding response.

```json
{
  "server": "https://mail.example.test",
  "server_key": "<pinned CAPMail discovery Ed25519 public key>",
  "mailbox": "<canonical lowercase mailbox>",
  "swarm_id": "<64 lowercase hex characters>",
  "issuer_key": "<approved roster Ed25519 public key, base64url without padding>"
}
```

**Optional private CAPMail gateway.** Omit `local_gateway` for standard public HTTPS. An operator who already runs a trusted local TLS gateway or tunnel can add this field alongside the five pins in the same private file. The placeholder stands for one independently verified public TLS certificate in standard base64 DER format.

```json
{
  "local_gateway": {
    "hostname": "mail.example.test",
    "port": 4433,
    "tls_root_der": "<base64 DER of the dedicated TLS trust anchor>"
  }
}
```

The [gateway](src/bin/myceliumd/auth/gateway.rs) connects only to `127.0.0.1` on that port. The HTTPS server must have the same hostname and use the standard HTTPS port in its URL. The client preserves that hostname during TLS and requires a certificate valid for it under the supplied anchor. It still verifies the CAPMail discovery key and mailbox. A TLS endpoint that terminates the connection can see the bearer. Use only a provider or tunnel you trust with it. The daemon starts no tunnel. The issuer, tracker and storage routes are independent.

Keep the gateway under local operator control. Never source it from a member invitation, mailbox message, remote grant or renewal. An invalid or unreachable gateway fails its check without switching to ordinary public routing. To change it, replace the private file atomically, rerun `check-mailbox`, then explicitly reauthenticate the running service. Editing the file alone leaves a cached session until refresh or expiry. A successful refresh under changed mailbox credentials or trust requires a new peer connection, including when a lease changes at the same time.

Use a mailbox-bound MCP token with `mail.read` in a private 0600 `capmail.token`. With only that file and the trust record, run `myceliumd check-mailbox --credentials "$D/profile"`. This read-only probe grants no membership. It sends no mail and retrieves no message headers or bodies.

The client checks the pinned HTTPS server's [discovery document](https://github.com/caelator/muddle-box/blob/4452ee30b878ab6c337afde16cafd20bbd986f6f/crates/muddle-capmail/src/lib.rs#L1534-L1559) for the mailbox domain, protocol epoch and Ed25519 public key before sending the token. It sends two [`list_folders` calls](https://github.com/caelator/muddle-box/blob/4452ee30b878ab6c337afde16cafd20bbd986f6f/crates/muddle-mcp/src/tools.rs#L3860-L3905) with the same bearer to the configured origin's `/mcp`, without redirects or proxies.

1. The first call omits the mailbox. Muddle Box rejects an unbound token when no mailbox is specified.
2. The second call specifies the pinned mailbox. The server rejects a token bound to another address. Each successful response must contain an INBOX folder, which may be empty.

This check relies on the provider's [mailbox selection rules](https://github.com/caelator/muddle-box/blob/4452ee30b878ab6c337afde16cafd20bbd986f6f/crates/muddle-mcp/src/tools.rs#L2942-L2984). Its [`list_messages` response](https://github.com/caelator/muddle-box/blob/4452ee30b878ab6c337afde16cafd20bbd986f6f/crates/muddle-mcp/src/tools.rs#L3992-L4000) omits the mailbox address. The [loopback test](src/capmail_access.rs) models the linked server revision. Before deploying a different provider or version, verify that it rejects both an unbound token and a wrong-mailbox selector. A provider that silently ignores the selector is incompatible.

The [embedded Monarr bridge](../../docs/operations/mycelium-renewal.md#what-capmail-proves) uses the same folder checks for polls and sends. Pin its first discovery with `MONARR_SWARM_CAPMAIL_SERVER_KEY`. That setting accepts a public server key. The standalone service uses its own private trust record. Neither the mailbox probe nor the bridge can issue a standing lease.

Deliver the approved `capmail.json` privately to the member. The member's profile also needs its matching `standing.scap`, existing private `member.pk8` and `capmail.token`. The member's private key and CAPMail bearer never go to the issuer. Start with `--capmail` and the approved pair settings. Use `myceliumd authenticate --socket "$D/control.sock"` for a manual refresh. A new lease ID needs a fresh grant from the approved issuer. Revoking a file export remains available locally even if the session has expired.

### Apply a signed roster update

The standalone profile starts with the supernode certificates in its signed genesis. To apply a governance checkpoint, deliver the swarm root's existing `SigEnvelope<GovernanceEpochCheckpoint>` privately. Install it as `governance.json` in the profile. For catch-up or a cold profile, use a nonempty JSON array of signed envelopes from generation one through the expected generation. At most 64 checkpoints are supported. A single envelope remains supported for a one-step update. Use one regular 0600 file within the 256 KiB limit, replace it atomically, then run `myceliumd authenticate --socket "$D/control.sock"`. Check `capmail.governance_generation` in the successful reply against the independently expected generation. Generation zero means genesis. The daemon also checks the file at each periodic refresh.

The [verification path](src/control/membership.rs) accepts the next generation in order or the identical current checkpoint. A full history has to extend the entire installed prefix. On first enrollment the daemon checks the final roster before contacting the mailbox and commits all checkpoints, identity and standing together once the response is accepted. A transition from five to four supernodes permits a current two-witness grant on a new profile. The signed IDs select certificates already pinned to this profile. A new public key requires separate certification. An invented ID, changed signature, older time or skipped generation holds authentication. A changed roster clears cached access before installation. If the issuer or required witnesses are no longer active, supply fresh authorized credentials. Removing the delivery file cannot undo a committed checkpoint or protocol sunset. Existing independent MonarrBT reads retain their storage pins.

Standalone profiles use operator-delivered synchronization by default. An enrolled profile with [automatic renewal](../../docs/operations/mycelium-profile-renewal.md) polls signed history directly. Embedded members can also [poll the coordinator](../../docs/operations/mycelium-renewal.md#synchronize-a-roster-change). A dashboard reporting the latest *installed* generation cannot prove that a later update is absent. Compare against the authority before enabling transfers or payments. Hold deployments requiring automated distribution, root succession or new roster keys. The standing lease and the installed swarm's operational epoch have separate lifetimes.

### Rotate a standing lease

Obtain the new witness-signed lease, fresh subnet attestations and the matching signed access grant before the previous session expires. Keep all files inside the private profile with mode 0600. First install the lease under `standing-<lease_id>.scap`, using its canonical hyphenated UUID. Then install the new grant under a temporary metadata name in that directory and atomically rename it to `capmail.json`. Sync the files and directory. This switches the grant and the lease together on refresh. The service reads only the lease named by the selected grant. It consults the original `standing.scap` only when there is no corresponding named file. It rejects a mismatch, a stale or revoked identity, an old lease replay and an issuer already revoked before the next governance checkpoint. Check `authenticate` and `status` after the switch. Pending transfers and existing seed readers retain their original payloads.

The default mailbox refresh verifies installed credentials. For an enrolled profile with a cooperating quorum and a separately authorized online issuer, [configure standalone renewal](../../docs/operations/mycelium-profile-renewal.md). For automatic key generation across UTC days, separately provision the [swarm publisher and signing services](../../docs/operations/mycelium-epoch-publisher.md). Add `--auto-renew` to the authenticated member service command. This option stores a single private `renewal-active.json` containing the current lease, key, history and profile access. Keep the original enrollment files unchanged. Never edit a lease timestamp, reset local membership state or enable isolated mode to work around an expiry.

The [offline process test](tests/myceliumd_issuer.rs) uses a synthetic signed swarm. It verifies the emitted envelope and rejects changed keys, insufficient witnesses, unsafe permissions, a substituted mailbox, missing peer pins, unauthorized scopes and overwritten output.

Run the daemon and operator tests together using `~/bin/cargo-turn test --offline --locked -p monarr-swarm --bin myceliumd --test myceliumd --test myceliumd_issuer`. The [authenticated pairing test](src/bin/myceliumd/pair_test.rs) activates two distinct members of one synthetic swarm and transfers data over real loopback TLS. It exercises role, peer and swarm checks and denies new blocks after a failed renewal. The synthetic identities exist only in the test build. This test does not log in to an external mailbox.

With `--capmail`, the daemon checks the issued profile grant, current governance roster, membership certificate, standing and subnet signatures before sending the bearer. It rechecks local standing after the network round trip. It normally refreshes every 60 seconds. With [automatic renewal](../../docs/operations/mycelium-profile-renewal.md), a signed renewal deadline or UTC midnight can shorten the wait. An authenticated governance poll can trigger early renewal on a higher same-day revision. Paired transfers require today's standing. Both peers enforce a UTC midnight cutoff even for older permits that specify a later expiry. Check paired authorization separately from mailbox login. A failed mailbox check clears authorization. Each session lasts at most 90 seconds and ends earlier if its certificate or lease expires. Membership revocations can take up to that interval to affect a cached transfer. Direct export revocation is checked per block. The issuer, scope and both keys are independent of any public username. `--isolated-pair` cannot be combined with member authentication or used to earn [signed service rewards](../../docs/operations/mycelium-rewards.md).
