# Public Discovery & Benchmark-Only Modules (`bt-public-discovery`)

This directory contains all BitTorrent public-swarm discovery and non-tracker peer/content acquisition modules:

- `dht.rs` — BEP-5 / BEP-32 / BEP-42 Mainline DHT
- `lsd.rs` — BEP-14 Local Service Discovery (multicast)
- `pex.rs` — BEP-11 Peer Exchange (`ut_pex`) & BEP-10 extended handshake
- `metadata_exchange.rs` — BEP-9 Magnet metadata exchange (`ut_metadata`)
- `webseed.rs` — BEP-19 HTTP/HTTPS WebSeeds (`url-list`)

## Compile-Time Security Invariants

1. **Disabled by default:** `crates/monarr-bt/Cargo.toml` sets `default = []`. Shipped release binaries compile **zero** code from this directory (`monarr_bt::PUBLIC_DISCOVERY_COMPILED == false`), and all public-discovery config toggles are non-configurable at the software code level.
2. **Mutual-exclusion quarantine in benchmark builds:** When compiled with `--features bt-public-discovery` for public-swarm benchmarking, `monarr-bt` hard-blocks all private torrents (`private=1`), strict-whitelist domains, and private-tracker passkey URLs at admission, swarm announce, and socket guard boundaries.

## How to Remove Public Discovery Completely

To strip all public-discovery code physically from your fork/build:

1. Delete this directory: `rm -rf crates/monarr-bt/src/public_discovery`
2. Remove `bt-public-discovery = []` from `crates/monarr-bt/Cargo.toml` (and `bt-public-bench` from `bin/monarr/Cargo.toml` and `bin/monarr-bt/Cargo.toml` if unused).
3. Remove the `#[cfg(feature = "bt-public-discovery")]` module declaration and re-export in `crates/monarr-bt/src/lib.rs` (plus any `#[cfg(feature = "bt-public-discovery")]` blocks in `swarm.rs` / `tests/swarm_conformance.rs`).
