#!/usr/bin/env bash
# Codified static musl production release builder for Monarr.
#
# Enforces:
#   1. Clean git worktree before and after compilation (`git status --porcelain` empty).
#   2. Optional git ancestor floor (`--require-ancestor <sha>` / `MONARR_REQUIRE_ANCESTOR`)
#      so a branch lagging live production can never build a release candidate.
#   3. Pinned Rust toolchain (`RUSTUP_TOOLCHAIN=1.99.1`), shared or isolated `CARGO_TARGET_DIR`,
#      and full 26-module compilation (`--no-default-features --features full`).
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
  --features <list>          Cargo feature set for bin/monarr (default: full [all 26 compiled modules])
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

# Production MediaCenter requires all 26 compiled modules (`full`). Reject accidental lean profiles
# unless MONARR_ALLOW_LEAN_RELEASE=1 is explicitly set by the operator.
if [ "$FEATURES" != "full" ] && [ "${MONARR_ALLOW_LEAN_RELEASE:-0}" != "1" ]; then
  echo "ERROR: production release requires --features full (26 compiled modules); got '${FEATURES}'" >&2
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

# Locate the exact monarr-web OUT_DIR matching crates/monarr-web/src/ui/dist/* and verify
# every embedded gzipped UI asset byte-for-byte.
MATCHED_OUT=""
for cand in "${CARGO_TARGET_DIR}/${TARGET}/release/build"/monarr-web-*/out; do
  [ -d "$cand" ] || continue
  [ -f "$cand/monarr_ui_bg.wasm.gz" ] || continue
  [ -f "$cand/monarr_admin.wasm.gz" ] || continue
  [ -f "$cand/monarr_settings.wasm.gz" ] || continue
  [ -f "$cand/monarr_ui.css.gz" ] || continue
  [ -f "$cand/monarr_ui.js.gz" ] || continue
  [ -f "$cand/monarr_boot.js.gz" ] || continue
  if gzip -dc "$cand/monarr_ui_bg.wasm.gz" | cmp -s - "${REPO_ROOT}/crates/monarr-web/src/ui/dist/monarr_ui_bg.wasm" \
    && gzip -dc "$cand/monarr_admin.wasm.gz" | cmp -s - "${REPO_ROOT}/crates/monarr-web/src/ui/dist/monarr_admin.wasm" \
    && gzip -dc "$cand/monarr_settings.wasm.gz" | cmp -s - "${REPO_ROOT}/crates/monarr-web/src/ui/dist/monarr_settings.wasm" \
    && gzip -dc "$cand/monarr_ui.css.gz" | cmp -s - "${REPO_ROOT}/crates/monarr-web/src/ui/dist/monarr_ui.css" \
    && gzip -dc "$cand/monarr_ui.js.gz" | cmp -s - "${REPO_ROOT}/crates/monarr-web/src/ui/dist/monarr_ui.js"; then
    MATCHED_OUT="$cand"
    break
  fi
done

if [ -z "$MATCHED_OUT" ]; then
  echo "ERROR: could not find monarr-web build output matching crates/monarr-web/src/ui/dist/*" >&2
  exit 1
fi

rm -f "$OUT_DIR/assets"/*
for asset_gz in \
  monarr_ui_bg.wasm.gz \
  monarr_admin.wasm.gz \
  monarr_settings.wasm.gz \
  monarr_boot.js.gz \
  monarr_ui.css.gz \
  monarr_ui.js.gz \
  globe.js.gz \
  dashboard.html.gz; do
  if [ ! -s "${MATCHED_OUT}/${asset_gz}" ]; then
    echo "ERROR: missing or empty embedded UI asset ${MATCHED_OUT}/${asset_gz}" >&2
    exit 1
  fi
  cp -p "${MATCHED_OUT}/${asset_gz}" "$OUT_DIR/assets/${asset_gz}"
done

printf '%s\n' "$FULL_COMMIT" > "${OUT_DIR}/commit"
printf '%s %s\n' "$SHORT_SHA" "$BUILD_UTC" > "${OUT_DIR}/build-info"

# Emit deterministic SHA256SUMS and manifest.json (including decompressed SHA-256 digests
# for live HTTP /assets/* verification after container cutover).
python3 - "$OUT_DIR" "$STAGE_BIN" "$FULL_COMMIT" "$SHORT_SHA" "$BUILD_UTC" "$TARGET" "$FEATURES" "$RUSTUP_TOOLCHAIN" <<'PY'
import gzip
import hashlib
import json
import os
import sys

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
    "/assets/globe.js": "globe.js.gz",
}

gzip_digests = {}
served_digests = {}
checksum_lines = [f"{bin_sha}  {bin_name}"]

for gz_name in sorted(os.listdir(os.path.join(out_dir, "assets"))):
    gz_path = os.path.join(out_dir, "assets", gz_name)
    if not os.path.isfile(gz_path):
        continue
    with open(gz_path, "rb") as fh:
        gz_raw = fh.read()
    gz_sha = sha256_bytes(gz_raw)
    gzip_digests[gz_name] = gz_sha
    checksum_lines.append(f"{gz_sha}  assets/{gz_name}")

for route, gz_name in asset_route_map.items():
    gz_path = os.path.join(out_dir, "assets", gz_name)
    with open(gz_path, "rb") as fh:
        decompressed = gzip.decompress(fh.read())
    served_digests[route] = sha256_bytes(decompressed)

with open(os.path.join(out_dir, "SHA256SUMS"), "w", encoding="utf-8") as fh:
    fh.write("\n".join(checksum_lines) + "\n")

manifest = {
    "schema_version": 1,
    "commit": full_commit,
    "git_sha": short_sha,
    "build_utc": build_utc,
    "target": target,
    "features": features,
    "expected_compiled_modules": 26 if features == "full" else None,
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
