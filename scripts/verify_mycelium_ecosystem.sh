#!/bin/sh
# Build the four executable targets and exercise them in fresh local profiles.
# No running services, live configuration, preexisting payloads or network needed.
set -eu
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-"$PWD/target"}"
"$HOME/bin/cargo-turn" build --locked --offline --no-default-features \
    -p monarr -p monarr-storage -p monarr-swarm -p monarr-bt \
    --bin monarr --bin monarr-storaged --bin myceliumd --bin monarrbt
umask 077
python3 -B scripts/verify_mycelium_standalone.py --bin-dir "$CARGO_TARGET_DIR/debug"
exec python3 -B scripts/verify_mycelium_season_pack.py --bin-dir "$CARGO_TARGET_DIR/debug"
