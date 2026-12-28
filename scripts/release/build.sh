#!/usr/bin/env bash
# Codified static musl production release builder for Monarr.
#
# Enforces:
#   1. Clean git worktree before and after compilation (`git status --porcelain` empty).
#   2. Optional git ancestor floor (`--require-ancestor <sha>` / `MONARR_REQUIRE_ANCESTOR`)
#      so a branch lagging live production can never build a release candidate.
#   3. Pinned Rust toolchain (`RUSTUP_TOOLCHAIN=1.99.1`), shared or isolated `CARGO_TARGET_DIR`,
#      and full 27-module compilation (`--no-default-features --features full`).
#   4. Static musl ELF verification, embedded `MONARR_GIT_SHA` verification, and byte-exact
#      verification of embedded gzipped UI assets against `crates/monarr-web/src/ui/dist/*`,
#      emitting `<out-dir>/SHA256SUMS` and `<out-dir>/manifest.json`.
set -euo pipefail
umask 077

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

OUT_DIR=""
REQUIRE_ANCESTOR="${MONARR_REQUIRE_ANCESTOR:-}"
TARGET="${MONARR_TARGET:-x86_64-unknown-linux-musl}"
FEATURES="${MONARR_FEATURES:-full}"
OFFLINE="${MONARR_CARGO_OFFLINE:-0}"
ALLOW_DIRTY=0

usage() {
  cat <<'EOF'
Usage: scripts/release/build.sh [options]

Options:
  --out-dir <dir>            Output release bundle directory (default: <CARGO_TARGET_DIR>/release-bundle-<sha12>)
  --require-ancestor <ref>   Require <ref> (e.g. live running git SHA or origin/main) to be an ancestor of HEAD
  --target <triple>          Rust musl target triple (default: x86_64-unknown-linux-musl)
  --features <list>          Cargo feature set for bin/monarr (default: full [all 27 compiled modules])
  --offline                  Pass --offline to cargo build
  -h, --help                 Show this help text
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --out-dir)
      OUT_DIR="$2"
      shift 2
      ;;
    --require-ancestor)
      REQUIRE_ANCESTOR="$2"
      shift 2
      ;;
    --target)
      TARGET="$2"
      shift 2
      ;;
    --features)
      FEATURES="$2"
      shift 2
      ;;
    --offline)
      OFFLINE=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "ERROR: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

cd "$REPO_ROOT"

if [ "$ALLOW_DIRTY" -ne 1 ] && [ -n "$(git status --porcelain)" ]; then
  echo "ERROR: working tree is not clean; commit or stash changes before building a release" >&2
  git status --short >&2
  exit 1
fi

if [ -n "$REQUIRE_ANCESTOR" ]; then
  if ! git merge-base --is-ancestor "$REQUIRE_ANCESTOR" HEAD; then
    echo "ERROR: HEAD ($(git rev-parse --short=12 HEAD)) is not a descendant of required ancestor ${REQUIRE_ANCESTOR}" >&2
    exit 1
  fi
fi

# Production MediaCenter requires all 27 compiled modules (`full`). Reject accidental lean profiles
# unless MONARR_ALLOW_LEAN_RELEASE=1 is explicitly set by the operator.
if [ "$FEATURES" != "full" ] && [ "${MONARR_ALLOW_LEAN_RELEASE:-0}" != "1" ]; then
  echo "ERROR: production release requires --features full (27 compiled modules); got '${FEATURES}'" >&2
  echo "       Set MONARR_ALLOW_LEAN_RELEASE=1 only when intentionally building a lean non-MediaCenter binary." >&2
  exit 1
fi

export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-1.99.1}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${REPO_ROOT}/target/release-musl}"

FULL_COMMIT="$(git rev-parse HEAD)"
SHORT_SHA="$(git rev-parse --short=12 HEAD)"
COMMIT_EPOCH="$(git show -s --format=%ct HEAD)"
BUILD_UTC="$(python3 -c 'import datetime,sys; print(datetime.datetime.fromtimestamp(int(sys.argv[1]), datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"))' "$COMMIT_EPOCH")"

export SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$COMMIT_EPOCH}"
export MONARR_GIT_SHA="$SHORT_SHA"
export MONARR_BUILD_UTC="$BUILD_UTC"

if [ -z "$OUT_DIR" ]; then
  OUT_DIR="${CARGO_TARGET_DIR}/release-bundle-${SHORT_SHA}"
fi
mkdir -p -m 0700 "$OUT_DIR" "$OUT_DIR/assets"

# Configure cross-compilation toolchain for musl targets across macOS (zig-cc + rust-lld) and Linux (musl-gcc).
HOST_OS="$(uname -s)"
case "$TARGET" in
  x86_64-unknown-linux-musl)
    if [ "$HOST_OS" = "Darwin" ]; then
      ZIG_CC="${MONARR_ZIG_CC_DIR:-${REPO_ROOT}/build-support}/zig-cc-x86_64-musl"
      ZIG_AR="${MONARR_ZIG_AR_DIR:-${REPO_ROOT}/build-support}/zig-ar-x86_64-musl"
      if [ ! -x "$ZIG_CC" ] || [ ! -x "$ZIG_AR" ]; then
        echo "ERROR: missing executable zig musl wrappers at ${ZIG_CC} / ${ZIG_AR}" >&2
        exit 1
      fi
      SYSROOT="$(rustc --print sysroot)"
      HOST_TRIPLE="$(rustc -vV | awk '/^host:/ {print $2}')"
      RUST_LLD="${SYSROOT}/lib/rustlib/${HOST_TRIPLE}/bin/rust-lld"
      if [ ! -x "$RUST_LLD" ]; then
        echo "ERROR: rust-lld not found at ${RUST_LLD}" >&2
        exit 1
      fi
      export CC_x86_64_unknown_linux_musl="$ZIG_CC"
      export AR_x86_64_unknown_linux_musl="$ZIG_AR"
      export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$RUST_LLD"
      export RUSTFLAGS="${RUSTFLAGS:+${RUSTFLAGS} }-C linker-flavor=ld.lld -C target-feature=+crt-static"
    else
      export CC_x86_64_unknown_linux_musl="${CC_x86_64_unknown_linux_musl:-musl-gcc}"
      export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="${CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER:-musl-gcc}"
      export RUSTFLAGS="${RUSTFLAGS:+${RUSTFLAGS} }-C target-feature=+crt-static"
    fi
    ;;
  aarch64-unknown-linux-musl)
    export CC_aarch64_unknown_linux_musl="${CC_aarch64_unknown_linux_musl:-aarch64-linux-musl-gcc}"
    export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER="${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER:-aarch64-linux-musl-gcc}"
    export RUSTFLAGS="${RUSTFLAGS:+${RUSTFLAGS} }-C target-feature=+crt-static"
    ;;
  *)
    echo "ERROR: unsupported musl release target: ${TARGET}" >&2
    exit 1
    ;;
esac

CARGO_ARGS=(
  build
  --release
  --locked
  --target "$TARGET"
  -p monarr
  --no-default-features
  --features "$FEATURES"
  --bin monarr
)
if [ "$OFFLINE" = "1" ]; then
  CARGO_ARGS+=(--offline)
fi

echo "[release/build] Compiling monarr (${SHORT_SHA}, target=${TARGET}, features=${FEATURES}, toolchain=${RUSTUP_TOOLCHAIN})..."
cargo "${CARGO_ARGS[@]}"

if [ "$ALLOW_DIRTY" -ne 1 ] && [ -n "$(git status --porcelain)" ]; then
  echo "ERROR: build dirtied tracked repository state" >&2
  git status --short >&2
  exit 1
fi

BUILT_BIN="${CARGO_TARGET_DIR}/${TARGET}/release/monarr"
if [ ! -f "$BUILT_BIN" ]; then
  echo "ERROR: expected compiled binary at ${BUILT_BIN}" >&2
  exit 1
fi

STAGE_BIN="${OUT_DIR}/monarr-${TARGET}"
install -m 0755 "$BUILT_BIN" "$STAGE_BIN"

FILE_DESC="$(file "$STAGE_BIN")"
case "$FILE_DESC" in
  *ELF*statically\ linked*|*ELF*static-pie\ linked*) ;;
  *)
    echo "ERROR: compiled binary is not a static ELF executable: ${FILE_DESC}" >&2
    exit 1
    ;;
esac

if ! python3 -c 'import sys; data = open(sys.argv[1], "rb").read(); sys.exit(0 if sys.argv[2].encode() in data else 1)' "$STAGE_BIN" "$SHORT_SHA"; then
  echo "ERROR: MONARR_GIT_SHA (${SHORT_SHA}) not found inside compiled binary ${STAGE_BIN}" >&2
  exit 1
fi

printf '%s\n' "$FULL_COMMIT" > "${OUT_DIR}/commit"
printf '%s %s\n' "$SHORT_SHA" "$BUILD_UTC" > "${OUT_DIR}/build-info"

# Emit deterministic SHA256SUMS and manifest.json (including decompressed SHA-256 digests
# for live HTTP /assets/* verification after container cutover).
python3 -B - "$OUT_DIR" "$STAGE_BIN" "$FULL_COMMIT" "$SHORT_SHA" "$BUILD_UTC" "$TARGET" "$FEATURES" "$RUSTUP_TOOLCHAIN" "$CARGO_TARGET_DIR/$TARGET/release/build" <<'PY'
import gzip
import hashlib
import json
import mmap
import os
from pathlib import Path
import sys
import zlib
from scripts.release.module_gate import FULL, ASSET_ROUTES

out_dir, stage_bin, full_commit, short_sha, build_utc, target, features, toolchain = sys.argv[1:9]


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


bin_name = os.path.basename(stage_bin)
bin_sha = sha256_file(stage_bin)
bin_size = os.path.getsize(stage_bin)

asset_route_map = {
    "/assets/monarr-ui.wasm": "monarr_ui_bg.wasm.gz",
    "/assets/monarr-admin.wasm": "monarr_admin.wasm.gz",
    "/assets/monarr-settings.wasm": "monarr_settings.wasm.gz",
    "/assets/monarr-boot.js": "monarr_boot.js.gz",
    "/assets/monarr-ui.css": "monarr_ui.css.gz",
    "/assets/monarr-ui.js": "monarr_ui.js.gz",
    "/assets/monarr-player.js": "player.js.gz",
    "/assets/monarr-reader.js": "reader.js.gz",
    "/assets/monarr-backlog.js": "backlog.js.gz",
    "/assets/monarr-workflows.js": "workflows.js.gz",
    "/assets/monarr-swarm.css": "monarr_swarm.css.gz",
    "/assets/monarr-swarm.js": "monarr_swarm.js.gz",
    "/assets/monarr-swarm.wasm": "monarr_swarm_bg.wasm.gz",
    "/assets/globe.js": "globe.js.gz",
    "/assets/monarr-globe.js": "monarr_globe.js.gz",
    "/assets/monarr-globe.wasm": "monarr_globe_bg.wasm.gz",
    "/assets/world-land.bin": "world_land.bin.gz",
    "/assets/world-borders.bin": "world_borders.bin.gz",
    "/assets/world-fiber.bin": "world_fiber.bin.gz",
}

# Many OUT_DIRs can coexist. The startup WASM alone cannot identify a build
# when only a lazy module changed. Check the exact compressed bytes linked
# into the candidate, including the three files rendered with asset hashes.
ui = Path("crates/monarr-web/src/ui")
rendered = {"monarr_boot.js.gz", "dashboard.html.gz", "globe.js.gz"}
required = sorted([*asset_route_map.values(), "dashboard.html.gz"])


def matching_assets(binary):
    for candidate in sorted(Path(sys.argv[9]).glob("monarr-web-*/out")):
        assets = {}
        for name in required:
            path = candidate / name
            if not path.is_file():
                break
            compressed = path.read_bytes()
            if not compressed or binary.find(compressed) < 0:
                break
            try:
                raw = gzip.decompress(compressed)
            except (OSError, EOFError, zlib.error):
                break
            if not raw:
                break
            if name not in rendered:
                source_dir = ui / "dist" if name.startswith("monarr_") else ui
                if raw != (source_dir / name[:-3]).read_bytes():
                    break
            assets[name] = (compressed, sha256_bytes(raw))
        else:
            return assets
    raise SystemExit("No monarr-web output matches both the UI sources and the release binary")


with open(stage_bin, "rb") as fh, mmap.mmap(fh.fileno(), 0, access=mmap.ACCESS_READ) as binary:
    assets = matching_assets(binary)

asset_dir = Path(out_dir) / "assets"
for old in asset_dir.glob("*.gz"):
    old.unlink()
gzip_digests = {}
checksum_lines = [f"{bin_sha}  {bin_name}"]
for name, (compressed, _) in assets.items():
    (asset_dir / name).write_bytes(compressed)
    gzip_digests[name] = sha256_bytes(compressed)
    checksum_lines.append(f"{gzip_digests[name]}  assets/{name}")
served_digests = {route: assets[name][1] for route, name in asset_route_map.items()}

with open(os.path.join(out_dir, "SHA256SUMS"), "w", encoding="utf-8") as fh:
    fh.write("\n".join(checksum_lines) + "\n")

if set(asset_route_map) != ASSET_ROUTES:
    raise SystemExit("The served routes changed. Update the release checks with the bundle.")
manifest = {
    "schema_version": 1,
    "commit": full_commit,
    "git_sha": short_sha,
    "build_utc": build_utc,
    "target": target,
    "features": features,
    "expected_compiled_modules": len(FULL) if features == "full" else None,
    "expected_compiled_module_ids": sorted(FULL) if features == "full" else None,
    "rust_toolchain": toolchain,
    "binary_name": bin_name,
    "binary_sha256": bin_sha,
    "binary_size_bytes": bin_size,
    "embedded_assets_gzip_sha256": gzip_digests,
    "served_assets_sha256": served_digests,
}
with open(os.path.join(out_dir, "manifest.json"), "w", encoding="utf-8") as fh:
    json.dump(manifest, fh, indent=2, sort_keys=True)
    fh.write("\n")

print(f"[release/build] OK binary={stage_bin} sha256={bin_sha} size={bin_size}B out_dir={out_dir}")
PY
