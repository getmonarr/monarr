# Connect Transmission and verify routing

[Documentation](README.md) · [qBittorrent](QBITTORRENT_INTEGRATION.md) · [Check installed features](OPERATIONS.md#check-your-dependencies)

Transmission runs as an independent download client. Run it on its own or alongside [qBittorrent](QBITTORRENT_INTEGRATION.md). Both clients keep their own torrents and seeding sessions across Monarr restarts. Enabling one leaves the other available. Embedded MonarrBT continues to handle Mycelium.

## Connect Transmission

Enable Transmission RPC and use an address reachable from the Monarr process. The loopback URL below assumes both programs share a network namespace. For separate containers use a reachable service address. Merge these keys into the existing sections in `monarr.toml`.

```toml
[modules]
bt_external = true

[clients]
default_backend = "transmission"
enable_delta_sync = true
sync_interval_secs = 5

[clients.transmission]
url = "http://127.0.0.1:9091/transmission/rpc"
username = "monarr"
read_only = true
```

This example starts in monitoring mode. For a fresh setup with authenticated RPC, set the primary password through the hidden terminal prompt and check the route while the daemon is stopped. `bt-route` opens the database directly. With a running daemon, inspect authenticated `GET /api/v1/transfers/routing` instead. The report can contain private tracker names.

```sh
monarr -c /path/to/monarr.toml secrets set clients.transmission.password
monarr -c /path/to/monarr.toml bt-route
```

Keep passwords out of URLs. The vault binds a password to the endpoint and username. Set it again when either changes. If Transmission sees the downloads directory under a different name, mount the same files in Monarr, include the local path in `storage.download_roots` and add a mapping.

```toml
[[clients.transmission.path_mappings]]
remote_prefix = "/downloads"
local_prefix = "/data/downloads"
```

## Verify the connection

Start or restart Monarr after editing the file. Check `clients` on `GET /api/v1/transfers/routing` for the expected instance, reachability and read-only state. Compare an existing transfer with the corresponding entry in Transmission. If you want Monarr to submit new downloads, set `read_only = false` for the intended client and restart. Recheck the effective route before submitting.

| Symptom | Check |
| --- | --- |
| Connection refused | Verify the RPC URL from Monarr’s network namespace. In separate containers, loopback points back to Monarr. |
| Password binding mismatch | Check the endpoint and username against the saved [credential binding](../crates/monarr-core/src/config/transmission.rs), then set the password again for the intended target. |
| Transfer completes but import cannot find it | Verify that the mount exists, the prefix translates to the same file and the translated path lies under a local download root. |
| Existing transfers use another client | Routing changes affect new submissions. Check the original instance and hash before considering a migration. |

## Route downloads with both clients

Keep your qBittorrent and Transmission connections configured. For a private tracker on qBittorrent and an authorized public source on Transmission, change the existing default and add explicit tracker routes. Replace the example hosts with the actual announce domains.

```toml
[clients]
default_backend = "qbittorrent"

[clients.tracker_routes]
"private.example.org" = "qbittorrent"
"public.example.org" = "transmission"
```

- A route covers the host and its subdomains. The longest matching domain wins. Explicit client selections on a request take priority. Mycelium and NZB requests have separate routing.
- Explicit routes fail if their client is missing or disabled. A default alone can fall back to another registered external client. Pin private trackers explicitly. Version, privacy and cross-client duplicate checks still apply. An unreachable sibling can prevent a new add if Monarr cannot rule out a duplicate.
- Inspect the effective settings with authenticated `GET /api/v1/transfers/routing`. Check `clients` for the expected instance, reachability and read-only state. Saved routing changes override the file on restart.
- Update an existing saved route with `POST /api/v1/transfers/routing` and a body such as `{"tracker":"public.example.org","backend":"transmission"}`. Routing changes affect new submissions. Existing downloads stay with their original owners.

## Multiple Transmission instances

The primary instance ID is `transmission`. Choose a unique ID for each additional endpoint, up to 64 ASCII characters. Start with a letter or digit and use only letters, digits, dots, hyphens or underscores. The names `transmission`, `qbittorrent`, `usenet` and `all` are reserved.

Enabling Mycelium reserves the instance ID `monarr_swarm` regardless of letter case. An existing external client with that ID can keep running while Mycelium is off. Batch controls for this name require a unique, current external job in Monarr. Before enabling Mycelium, choose a distinct ID for the external client and review its existing jobs and password binding. Monarr leaves the original job ownership intact and rejects a conflicting configuration.

```toml
[[clients.transmission_instances]]
id = "archive"
url = "https://archive.example.org/transmission/rpc"
username = "monarr"
read_only = true
```

Use the authenticated `POST /api/v1/transition/secrets` endpoint for a named password, with a `secrets` array containing `key` and `value`. The example key is `clients.transmission.archive.password`. Use the lowercase ID. Each endpoint has a separate vault binding.

Tracker routes select a client type. To choose a specific writable instance, include `preferred_backend` set to `transmission` and its `instance_id` alongside the source in `POST /api/v1/transfers`. With several Transmission instances and no primary, an explicit ID is required. Inspect one queue using `GET /api/v1/transfers?instance_id=archive`.

The first successful poll records existing completed files quietly. Later polls compare the torrent hash and completion state against saved progress. Session renewal, reloading clients and restarting Monarr all use that history. A reused numeric Transmission ID cannot identify a torrent on its own.
