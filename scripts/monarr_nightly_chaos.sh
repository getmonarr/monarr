#!/usr/bin/env bash
set -euo pipefail

# Nightly Mac-local BT chaos + 10k seeding soak runner for Monarr.
# Never runs hosted CI and never runs Cargo on the NAS.

MODE="nightly"
REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

usage() {
  cat <<'EOF'
Usage: scripts/monarr_nightly_chaos.sh [--local] [--repo-dir PATH]

Options:
  --local           Test current repo HEAD in a disposable temp git worktree
                    without running `git fetch origin main`.
  --repo-dir PATH   Path to Monarr git repository (default: repo containing script).
  -h, --help        Show this help message.

Environment:
  CARGO_TARGET_DIR    Shared Cargo build cache (default: /path/to/monarr/target)
  CHAOS_SEED          Deterministic seed (default: 0xC4A0_YYYYMMDD)
  MONARR_NIGHTLY_LOG  JSONL log path (default: $HOME/.local/state/monarr/nightly-chaos.jsonl)
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --local)
      MODE="local"
      shift
      ;;
    --repo-dir)
      if [[ $# -lt 2 ]]; then
        echo "ERROR: --repo-dir requires a path argument" >&2
        exit 2
      fi
      REPO_DIR="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "ERROR: Unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

REPO_DIR="$(cd "$REPO_DIR" && pwd)"

# Ensure Homebrew and Cargo toolchains are discoverable under launchd.
for p in "$HOME/.cargo/bin" "/opt/homebrew/bin" "/usr/local/bin"; do
  if [[ -d "$p" && ":$PATH:" != *":$p:"* ]]; then
    PATH="$p:$PATH"
  fi
done
export PATH

# Share build cache across worktrees (never cold-build per worktree).
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/path/to/monarr/target}"

# Strip all host proxy env vars so loopback tracker/peer chaos tests never route through a proxy.
unset HTTP_PROXY HTTPS_PROXY http_proxy https_proxy ALL_PROXY all_proxy
export NO_PROXY="127.0.0.1,localhost"
export no_proxy="127.0.0.1,localhost"

# Deterministic daily seed unless caller overrides for replay.
export CHAOS_SEED="${CHAOS_SEED:-0xC4A0_$(date +%Y%m%d)}"

LOG_FILE="${MONARR_NIGHTLY_LOG:-$HOME/.local/state/monarr/nightly-chaos.jsonl}"
START_EPOCH="$(date +%s)"
TMP_DIR=""
WT_DIR=""
GIT_SHA="unknown"
STATUS="pass"
FAILED_STEP=""

cleanup() {
  if [[ -n "${WT_DIR:-}" && -d "${WT_DIR}" ]]; then
    git -C "$REPO_DIR" worktree remove --force "$WT_DIR" >/dev/null 2>&1 || true
  fi
  git -C "$REPO_DIR" worktree prune >/dev/null 2>&1 || true
  if [[ -n "${TMP_DIR:-}" && -d "${TMP_DIR}" ]]; then
    rm -rf "$TMP_DIR" || true
  fi
}
trap cleanup EXIT

append_jsonl() {
  local end_epoch duration_s ts
  end_epoch="$(date +%s)"
  duration_s=$((end_epoch - START_EPOCH))
  ts="$(date -u +%Y-%m-%dT%H:%M:%SZ)"

  python3 - "$LOG_FILE" "$ts" "$GIT_SHA" "$CHAOS_SEED" "$STATUS" "$duration_s" "$FAILED_STEP" <<'PY'
import json
import os
import sys

log_file, ts, git_sha, seed, status, duration_s, failed_step = sys.argv[1:8]
parent = os.path.dirname(os.path.abspath(log_file))
if parent:
    os.makedirs(parent, exist_ok=True)

max_bytes = 10 * 1024 * 1024  # 10 MiB
if os.path.isfile(log_file) and os.path.getsize(log_file) > max_bytes:
    rotated = log_file + ".1"
    os.replace(log_file, rotated)
    try:
        os.chmod(rotated, 0o600)
    except OSError:
        pass

record = {
    "timestamp": ts,
    "git_sha": git_sha,
    "seed": seed,
    "status": status,
    "duration_s": int(duration_s),
    "failed_step": failed_step or None,
}
line = (json.dumps(record, separators=(",", ":")) + "\n").encode("utf-8")

fd = os.open(log_file, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
try:
    os.fchmod(fd, 0o600)
    os.write(fd, line)
finally:
    os.close(fd)
PY
}

if [[ "$MODE" == "nightly" ]]; then
  if ! git -C "$REPO_DIR" fetch origin main; then
    STATUS="fail"
    FAILED_STEP="git_fetch_origin_main"
  else
    TARGET_REF="origin/main"
  fi
else
  TARGET_REF="HEAD"
fi

if [[ "$STATUS" == "pass" ]]; then
  if ! GIT_SHA="$(git -C "$REPO_DIR" rev-parse "$TARGET_REF")"; then
    GIT_SHA="unknown"
    STATUS="fail"
    FAILED_STEP="git_rev_parse"
  fi
fi

echo "==> Monarr Nightly Chaos Runner"
echo "==> Mode      : $MODE (ref=${TARGET_REF:-none}, sha=$GIT_SHA)"
echo "==> Seed      : $CHAOS_SEED"
echo "==> TargetDir : $CARGO_TARGET_DIR"
echo "==> LogFile   : $LOG_FILE"
echo "==> Replay    : CHAOS_SEED=$CHAOS_SEED CARGO_TARGET_DIR=$CARGO_TARGET_DIR bash scripts/monarr_nightly_chaos.sh --local"

if [[ "$STATUS" == "pass" ]]; then
  TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/monarr-nightly-chaos-XXXXXX")"
  WT_DIR="$TMP_DIR/wt"
  if ! git -C "$REPO_DIR" worktree add --detach "$WT_DIR" "$GIT_SHA"; then
    STATUS="fail"
    FAILED_STEP="git_worktree_add"
  fi
fi

if [[ "$STATUS" == "pass" ]]; then
  echo "==> Step 1/2: chaos_conformance (--all-features)"
  if ! (cd "$WT_DIR" && cargo test -p monarr-bt --all-features --test chaos_conformance -- --nocapture); then
    STATUS="fail"
    FAILED_STEP="chaos_conformance"
  fi
fi

if [[ "$STATUS" == "pass" ]]; then
  echo "==> Step 2/2: chaos_10k_seeding_soak (--all-features --ignored)"
  if ! (cd "$WT_DIR" && cargo test -p monarr-bt --all-features --test chaos_conformance chaos_10k_seeding_soak -- --ignored --nocapture); then
    STATUS="fail"
    FAILED_STEP="chaos_10k_seeding_soak"
  fi
fi

append_jsonl

if [[ "$STATUS" != "pass" ]]; then
  echo "==> FAILED step=$FAILED_STEP seed=$CHAOS_SEED sha=$GIT_SHA" >&2
  exit 1
fi

echo "==> PASSED seed=$CHAOS_SEED sha=$GIT_SHA"
exit 0
