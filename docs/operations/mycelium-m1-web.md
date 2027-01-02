# M1 standalone web reader

**Disposable Unix profiles only. Production remains on hold.** This is a read-only API for one signed-in Monarr administrator. It has no browser panel. It uses a separate installation key and the same scoped reader socket as the [two CLIs](mycelium-m1.md). The administrator can read readiness and, with a separate scope, active releases. There is no web permission to follow, publish, transfer, pay or import.

**Compatibility** — Confirming the first `monarr-web` grant or [follow delegation](mycelium-m1-follows.md) upgrades that profile's private `bindings.db` to format 2. Older v1 owners cannot open the upgraded journal. Existing v1 read clients can still use the current owner. Revoking a grant does not reverse the upgrade.

## Run a local comparison

The [M1 runner](../../scripts/verify_mycelium_m1.py) can build Monarr with just the `web,requests` features. In the same repository and build environment as the [CLI exercise](mycelium-m1.md#run-the-comparison), run

```sh
python3 -B scripts/verify_mycelium_m1.py --web
```

The [web case](../../scripts/mycelium_m1_web.py) creates a new household, two administrators and a requester on loopback. It checks the disabled integration, pairing, access from each account, separate pagination, logout while a storage check is pending, sign-in and revocation across restart. It uses synthetic data and deletes the disposable household at the end. With `--bin-dir`, the supplied Monarr must include both web and local session support.

## Pair one web account manually

1. Start a disposable owner with an administrative socket and a separate reader socket as in the [reader exercise](mycelium-m1.md#try-a-disposable-profile). Keep the same shell variables. Use a separate disposable Monarr configuration with `[modules].web = true`, `[modules].swarm = false`, a loopback `[web].bind_addr` and zero trusted proxy hops.
2. Initialize a new directory outside storage pools. Keep its private key with the Monarr service account. Save the public `client` value.

   ```sh
   web="$lab/monarr-web"
   "$bin/mycelium" --state "$web" init --product monarr-web
   ```

3. Start Monarr with `MONARR_MYCELIUM_WEB_READER="$web"` and `MONARR_MYCELIUM_READ_SOCKET="$reader"`. Leave the operator and follow sockets unset. If configured, `MONARR_MYCELIUM_PROFILE_ID` must match the grant. The ordinary `MONARR_MYCELIUM_READER` cannot activate web reads.
4. Sign in on loopback as the intended administrator. Send the pairing request below from the same origin. Compare the returned `client` with step 2. Copy the opaque `web_subject` into the shell variable `subject` and the public installation key into `client`. Neither value is a session cookie. A different account or key produces a different subject.
5. As the owner administrator, invite that exact installation and subject. Omit `--catalog` for readiness alone.

   ```sh
   "$bin/myceliumd" --socket "$admin" invite-reader --product monarr-web \
     --client="$client" --web-subject "$subject" --catalog > "$web/invitation.json"
   "$bin/mycelium" --state "$web" pair < "$web/invitation.json"
   ```

6. Compare both public values with the browser response. Compare the 24-character challenge, owner, pool, product and scopes with the administrative invitation. The invitation lasts two minutes. Only if everything matches, enter the challenge and confirm in the shell. The browser has no approval endpoint.

   ```sh
   printf 'Confirmed challenge > '
   IFS= read -r code
   "$bin/mycelium" --state "$web" pair --confirm "$code" \
     < "$web/invitation.json" > "$web/answer.json"
   proof=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["acceptance"])' < "$web/answer.json")
   grant=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])' < "$web/answer.json")
   "$bin/myceliumd" --socket "$admin" approve-reader --confirm "$code" --acceptance="$proof"
   ```

7. Read readiness or list active releases. To withdraw just this grant, run `myceliumd --socket "$admin" revoke-reader --id "$grant"` with its invitation ID. Use a fresh key directory and approval to change accounts. Stop the disposable Monarr and owner when finished.

## Same-origin requests

Use `POST /api/v1/ecosystem/mycelium/read` with `Content-Type: application/json`, the current administrator session cookie and a matching `Origin`. The host and peer must both be local. The [handler](../../crates/monarr-web/src/mycelium_reader.rs) refuses forwarded requests, proxy configuration, shared tokens, setup access, query strings and unknown fields. Keep session cookies in the browser. Each request contains one JSON object.

| Purpose | Body |
|---|---|
| Show local pairing details without contacting Mycelium | `{"method":"pairing"}` |
| Check independent service states | `{"method":"get_readiness"}` |
| Search, returning at most ten releases | `{"method":"list_releases","query":"Orbit","limit":10}` |

For example, a page served by the local Monarr host can get the public pairing details with this request.

```js
const response = await fetch("/api/v1/ecosystem/mycelium/read", {
  method: "POST",
  mode: "same-origin",
  credentials: "same-origin",
  cache: "no-store",
  redirect: "error",
  headers: { "Content-Type": "application/json" },
  body: JSON.stringify({ method: "pairing" })
})
if (!response.ok) throw new Error(`Pairing unavailable (${response.status})`)
const { client, web_subject } = await response.json()
```

For the next page add `"after"` with the previous `next` value and keep the query unchanged. A CLI cursor cannot continue a web search. A stale cursor returns 409. Start again without `after`. An unavailable or disabled reader returns 503. A missing login, unapproved account, missing scope or revoked grant can return 401 or 403.

The [client](../../crates/mycelium-client/src/state.rs) derives the opaque subject from the stable, authenticated user ID and the web installation key. The [owner](../../crates/monarr-swarm/src/bin/myceliumd/control/read_api/grants.rs) checks that subject in each signed session. Monarr validates the login again before delivery and sends private, non-cacheable responses. The owner trusts Monarr to authenticate its users. The pilot cannot protect against a compromised host or another process holding the same Unix account's keys.
