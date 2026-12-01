# Monarr

**Monarr** is a single-binary, modular Rust monorepo consolidating the `*arr` media stack, indexer aggregation, dual-mode BitTorrent (native Rust engine + external client adapters for strict-whitelist private trackers), Usenet/NZB, in-process cross-seeding, HnR/ratio/hardlink guardianship, IRC/RSS racing, archive unpacking, `.torrent` creation, a built-in self-hosted media server, a zero-Node.js embedded Web UI, and a native Model Context Protocol (MCP) server.

## Modularity (Compile-Time + Runtime)
- **Compile-time Cargo features** on `bin/monarr`: ship everything (`default = ["full"]`) or compile lean single-purpose binaries:
  - `indexers`, `bt-native`, `bt-external`, `usenet`, `media-tv`, `media-movies`, `media-music`, `media-books`, `media-subtitles`, `crossseed`, `guardian`, `racer`, `unpack`, `maker`, `mediaserver`, `web`, `mcp`.
- **Runtime config toggles** (`monarr.toml`, Web UI, or MCP `monarr_module_toggle`): start/stop any compiled module cleanly without restarting unrelated services.

## Quick Start
```bash
# Generate documented safe-by-default config
cargo run -p monarr -- init-config --output monarr.toml

# Validate DB (SQLite WAL) and module wiring
cargo run -p monarr -- check

# Run unified daemon (Web UI + API + HTTP /mcp + /media)
cargo run -p monarr -- serve --bind 127.0.0.1:8787

# Run native MCP over stdio for agentic control
cargo run -p monarr -- mcp

# Explain release quality & custom-format scoring
cargo run -p monarr -- explain-release "Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX.DV.TrueHD.Atmos-FraMeSToR" --profile uhd-remux

# Build a BEP-27 private .torrent with automatic piece sizing
cargo run -p monarr -- make-torrent /path/to/release --announce https://tracker.example/announce --source MYTAG
```

## Verification Gates
```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo check -p monarr --no-default-features
cargo check -p monarr --no-default-features --features "bt-native,mcp"
cargo check -p monarr --no-default-features --features "indexers,media-tv,media-movies,crossseed,guardian,bt-external,web,mcp"
```
