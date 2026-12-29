# Public BitTorrent discovery

The embedded [Monarr transport crate](../../Cargo.toml) compiles these modules only for public-swarm benchmarks. Its default feature list is empty. The daemon’s [full and NAS profiles](../../../../bin/monarr/Cargo.toml) include Swarm without enabling `bt-public-discovery`.

## Which behavior applies?

| Build | Public discovery | Private tracker handling |
|---|---|---|
| Default | [`PUBLIC_DISCOVERY_COMPILED`](../lib.rs) is false. Runtime discovery flags have no effect. | Ordinary private-torrent and tracker restrictions apply. |
| Benchmark with `bt-public-discovery` | Compiled. The [per-swarm policy](../policy.rs) still decides which methods are allowed. | Rejects private torrents, restricted domains and recognized passkey URLs, even if discovery flags are switched off at runtime. |

The benchmark restrictions apply at admission, during [swarm processing](../swarm.rs), on [tracker requests](../tracker.rs) and at the [network guard](../net_guard.rs). Keep benchmark builds isolated from private tracker data.

## Module map

| Module | Protocol | Role |
|---|---|---|
| [dht.rs](dht.rs) | BEP 5, 32 and 42 | Find peers through the Mainline distributed hash table. |
| [lsd.rs](lsd.rs) | BEP 14 | Discover nearby peers by multicast. |
| [pex.rs](pex.rs) | BEP 10 and 11 | Negotiate extensions and exchange peer lists via `ut_pex`. |
| [metadata_exchange.rs](metadata_exchange.rs) | BEP 9 | Fetch magnet metadata via `ut_metadata`. |
| [webseed.rs](webseed.rs) | BEP 19 | Fetch content from HTTP or HTTPS `url-list` sources. |

## Check both builds

From the [workspace root](../../../../CONTRIBUTING.md), run the same policy test with and without the benchmark feature. The fixture checks private, passkey-bearing and public examples. Both runs should pass.

```bash
cargo test --locked -p monarr-bt --lib public_discovery_quarantine_and_passkey_url_detection
cargo test --locked -p monarr-bt --features bt-public-discovery --lib public_discovery_quarantine_and_passkey_url_detection
```

For a build that excludes these modules, leave the feature disabled. To inspect a custom profile, use `cargo tree --locked -p monarr -e features` with the same feature selection as your build. Check that no dependency enables `monarr-bt feature "bt-public-discovery"`.
