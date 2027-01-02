#!/bin/sh
# Build the four executable targets and exercise them in fresh local profiles.
# No running services, live configuration, preexisting payloads or network needed.
set -eu
cd "$(dirname "$0")/.."
if [ "$#" -ne 0 ]; then
    if [ "$#" -ne 1 ] || [ "$1" != --build-only ]; then
        echo "usage: $0 [--build-only]" >&2
        exit 2
    fi
    # Let the M0 runner use Cargo's exact output paths, including build.target.
    set -- --message-format=json
fi
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-"$PWD/target"}"
"$HOME/bin/cargo-turn" build --locked --offline --no-default-features \
    -p monarr -p monarr-storage -p monarr-swarm -p monarr-bt \
    --bin monarr --bin monarr-storaged --bin myceliumd --bin monarrbt "$@"
if [ "$#" -ne 0 ]; then exit 0; fi
umask 077
python3 -B scripts/verify_mycelium_standalone.py --bin-dir "$CARGO_TARGET_DIR/debug"
exec python3 -B scripts/verify_mycelium_season_pack.py --bin-dir "$CARGO_TARGET_DIR/debug"
