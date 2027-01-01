#!/bin/bash
# Cross-build a lab set, without opening a network connection or running it.
set -euo pipefail
cd "$(dirname "$0")/.."
target=x86_64-unknown-linux-musl
host=$(rustc -vV | awk '/^host: / { print $2 }')
if [[ -z "${ZIG_BIN:-}" && -x "$PWD/target/mycelium-linux-builder/ziglang/zig" ]]; then
    export ZIG_BIN="$PWD/target/mycelium-linux-builder/ziglang/zig"
fi
export CC_x86_64_unknown_linux_musl="$PWD/build-support/zig-cc-x86_64-musl"
export AR_x86_64_unknown_linux_musl="$PWD/build-support/zig-ar-x86_64-musl"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$(rustc --print sysroot)/lib/rustlib/$host/bin/rust-lld"
export RUSTFLAGS="-C linker-flavor=ld.lld -C target-feature=+crt-static --remap-path-prefix=$HOME=/builder"
export CARGO_TARGET_DIR="${MYCELIUM_LAB_TARGET:-$PWD/target/linux-lab}"
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_DEV_STRIP=symbols CARGO_PROFILE_DEV_OPT_LEVEL=1
turn="$HOME/bin/cargo-turn"
args=(--offline --locked --target "$target" --no-default-features)
"$turn" build "${args[@]}" -p monarr -p monarr-bt -p monarr-swarm -p monarr-storage \
    --bin monarr --bin monarrbt --bin myceliumd --bin mycelium-renewald --bin monarr-storaged --example lab_tracker >&2
"$turn" test --no-run "${args[@]}" -p monarr-swarm --lib --bin myceliumd --message-format=json |
    python3 -c '
import json, sys, pathlib
paths = {"monarr_swarm":set(), "myceliumd":set()}
for line in sys.stdin:
    if not line.startswith("{"):
        continue
    item = json.loads(line)
    if item.get("reason") == "compiler-message":
        print(item["message"]["rendered"], file=sys.stderr)
    if (item.get("reason") == "compiler-artifact" and item["target"]["name"] in paths
            and item["profile"]["test"] and item["executable"]):
        paths[item["target"]["name"]].add(item["executable"])
for name, executables in paths.items():
    if len(executables) != 1 or not pathlib.Path(next(iter(executables))).is_file():
        sys.exit("Cannot identify the Mycelium test executable for " + name)
print(paths["myceliumd"].pop())
print(paths["monarr_swarm"].pop())'
