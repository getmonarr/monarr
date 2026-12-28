#!/usr/bin/env bash
# Read-only pre-cutover idle verification gate for Monarr + Plex.
#
# Replaces brittle hardcoded container IDs / PIDs with dynamic `docker inspect`
# discovery (`{{.State.Status}} {{.State.Pid}}` + `docker top` `/proc/<pid>/fd` media scan)
# and verifies Monarr has zero active streaming sessions, HLS transcodes, LiveTV clients,
# YouTube downloads, post-processing jobs, transition writer fences, or library cleanup deletions.
set -euo pipefail

SSH_HOST="${MONARR_NAS_HOST:-}"
MONARR_URL="${MONARR_URL:-http://127.0.0.1:8787}"
PLEX_CONTAINER="${PLEX_CONTAINER:-plex}"
SKIP_PLEX=0
EXPECTED_MODULES="${MONARR_EXPECTED_MODULES:-26}"
MODULE_PLAN=""
MODULE_STAGE="previous"
MODULE_GATE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/module_gate.py"
MODULE_CHECKS="$(sed '/^# Local validation only/,$d' "$MODULE_GATE")"
TIMEOUT_SECS="${MONARR_IDLE_TIMEOUT_SECS:-15}"

usage() {
  cat <<'EOF'
Usage: scripts/release/verify-idle.sh [options]

Options:
  --host <ssh-host>          Run Plex FD scan (and Monarr check if loopback) on remote NAS via SSH
  --monarr-url <url>         Monarr base URL (default: http://127.0.0.1:8787)
  --plex-container <name>    Plex Docker container name (default: plex)
  --skip-plex                Skip Plex container FD check (only for hosts without Plex)
  --module-plan <file>       Reviewed previous and candidate versions and module profiles
  --stage previous|candidate Choose the version under verification (default previous)
  --expected-modules <int>   Legacy compiled and running count (default 26, lean builds only below 26)
  --timeout <secs>           HTTP check timeout in seconds (default: 15)
  -h, --help                 Show this help text

Environment:
  MONARR_API_KEY             Optional Bearer token for authenticated Monarr API checks
                             (transmitted via stdin/env, never exposed on command-line argv).
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --host)
      SSH_HOST="$2"
      shift 2
      ;;
    --monarr-url)
      MONARR_URL="$2"
      shift 2
      ;;
    --plex-container)
      PLEX_CONTAINER="$2"
      shift 2
      ;;
    --skip-plex)
      SKIP_PLEX=1
      shift
      ;;
    --stage)
      MODULE_STAGE="$2"
      shift 2
      ;;
    --module-plan)
      MODULE_PLAN="$2"
      shift 2
      ;;
    --expected-modules)
      EXPECTED_MODULES="$2"
      shift 2
      ;;
    --timeout)
      TIMEOUT_SECS="$2"
      shift 2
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

EXPECTED_JSON="$(python3 -IB "$MODULE_GATE" --plan "$MODULE_PLAN" --count "$EXPECTED_MODULES" --stage "$MODULE_STAGE")"

REMOTE_SCRIPT='
set -eu
if command -v getcfg >/dev/null 2>&1; then
  cs_dir="$(getcfg container-station Install_Path -f /etc/config/qpkg.conf 2>/dev/null || getcfg container-station Install_Path 2>/dev/null || true)"
  if [ -n "$cs_dir" ] && [ -d "$cs_dir/bin" ]; then
    export PATH="$cs_dir/bin:$PATH"
  fi
fi

plex_container="$1"
skip_plex="$2"
monarr_url="$3"
expected_json="$4"
timeout_secs="$5"
IFS= read -r api_key || api_key=""

PY_BIN="python3"
if [ -x /usr/local/bin/python3 ]; then
  PY_BIN="/usr/local/bin/python3"
fi

if [ "$skip_plex" != "1" ]; then
  plex_state="$(docker inspect "$plex_container" --format '\''{{.State.Status}} {{.State.Pid}}'\'')"
  plex_status="${plex_state%% *}"
  plex_root_pid="${plex_state#* }"
  if [ "$plex_status" != "running" ] || ! printf '\''%s\n'\'' "$plex_root_pid" | grep -Eq '\''^[0-9]+$'\'' || [ "$plex_root_pid" -le 1 ]; then
    echo "ERROR: Plex container '\''${plex_container}'\'' is not running cleanly (state=${plex_state})" >&2
    exit 1
  fi
  docker top "$plex_container" -eo pid,comm | "$PY_BIN" -IB -c '\''
import os, sys
media_prefixes = ("/data/", "/tv/", "/movies/", "/media/", "/share/")
media_exts = (".mkv", ".mp4", ".m4v", ".avi", ".ts", ".mov", ".mpeg", ".webm", ".mpg", ".flac", ".m4b")
root_pid = sys.argv[1]
seen = 0
for line in sys.stdin.readlines()[1:]:
    parts = line.strip().split()
    if not parts:
        continue
    pid = parts[0]
    if not pid.isdecimal():
        raise SystemExit(f"Non-numeric PID from docker top: {pid!r}")
    seen += 1
    fd_dir = f"/proc/{pid}/fd"
    try:
        entries = list(os.scandir(fd_dir))
    except (FileNotFoundError, ProcessLookupError):
        continue
    for fd in entries:
        try:
            target = os.readlink(fd.path)
        except (FileNotFoundError, ProcessLookupError):
            continue
        if target.startswith(media_prefixes) or target.lower().endswith(media_exts):
            raise SystemExit(f"Plex busy: pid={pid} (root_pid={root_pid}) has open media descriptor {target}")
if seen < 1:
    raise SystemExit("Plex docker top returned zero processes")
print(f"PLEX_IDLE_OK container_root_pid={root_pid} processes_checked={seen}")
'\'' "$plex_root_pid"
fi

MONARR_IDLE_API_KEY="$api_key" "$PY_BIN" -IB - "$monarr_url" "$expected_json" "$timeout_secs" <<'\''PY'\''
import json
import os
import sys
import urllib.request as u

base_url = sys.argv[1].rstrip("/")
'"$MODULE_CHECKS"'
expected = json.loads(sys.argv[2])
timeout_secs = float(sys.argv[3])
api_key = os.environ.get("MONARR_IDLE_API_KEY", "").strip()


class NoRedirect(u.HTTPRedirectHandler):
    def redirect_request(self, *args):
        raise RuntimeError("unexpected HTTP redirect during idle verification")


opener = u.build_opener(u.ProxyHandler({}), NoRedirect)


def get_json(path: str, timeout: float = timeout_secs):
    headers = {"Accept": "application/json"}
    if api_key:
        headers["Authorization"] = f"Bearer {api_key}"
    req = u.Request(base_url + path, headers=headers, method="GET")
    with opener.open(req, timeout=timeout) as resp:
        if resp.status != 200:
            raise AssertionError(f"{path} returned HTTP {resp.status}")
        return json.load(resp)


health = get_json("/api/v1/health")
assert health.get("status") == "ok", f"/api/v1/health not ok: {health}"

status = get_json("/api/v1/status")
compiled = status.get("compiled_modules")
running = status.get("running_modules")
check_modules(status, get_json("/api/v1/modules"), expected)
assert not status.get("runtime_mutations_locked"), "runtime_mutations_locked is true"
unconfirmed = status.get("unconfirmed_torrent_submissions", 0)
assert isinstance(unconfirmed, int) and unconfirmed <= 2, f"unconfirmed_torrent_submissions={unconfirmed}"

transition = get_json("/api/v1/transition/status")
transition_phase = transition.get("phase")
assert transition_phase == "idle", f"transition phase={transition_phase}"
assert transition.get("writer_fence") is None, "transition writer_fence active"

plex = get_json("/api/v1/plex/sessions")
plex_count = plex.get("count")
assert not plex_count, f"active plex sessions: {plex_count}"
assert not plex.get("defer_maintenance"), "plex defer_maintenance is active"

hls = get_json("/media/hls/sessions")
assert not hls.get("sessions"), "active HLS transcode sessions"

livetv = get_json("/api/v1/livetv/sessions")
assert not livetv.get("active_clients") and not livetv.get("sessions"), "active LiveTV sessions"

yt = get_json("/api/v1/youtube/status")
yt_stats = yt.get("stats") or {}
assert not yt.get("active_downloads") and not yt_stats.get("videos_downloading"), "active YouTube downloads"

pp = get_json("/api/v1/postprocess/jobs?status=running&limit=10")
assert not pp.get("jobs"), "running postprocess jobs"

cleanup = get_json("/api/v1/library/cleanup", timeout=max(timeout_secs, 30.0))
job = cleanup.get("job")
assert not job or job.get("state") not in ("running", "waiting", "stopping"), f"library cleanup active: {job}"

git_sha_val = status.get("git_sha")
print(
    f"MONARR_IDLE_OK git_sha={git_sha_val} "
    f"compiled_modules={compiled} running_modules={running}"
)
PY
'

API_KEY_LINE="${MONARR_API_KEY:-}"
if [ -n "$SSH_HOST" ]; then
  printf '%s\n' "$API_KEY_LINE" | \
    ssh -o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=10 "$SSH_HOST" \
      "sh -ec $(printf '%q' "$REMOTE_SCRIPT") -- $(printf '%q ' "$PLEX_CONTAINER" "$SKIP_PLEX" "$MONARR_URL" "$EXPECTED_JSON" "$TIMEOUT_SECS")"
else
  printf '%s\n' "$API_KEY_LINE" | \
    sh -ec "$REMOTE_SCRIPT" -- "$PLEX_CONTAINER" "$SKIP_PLEX" "$MONARR_URL" "$EXPECTED_JSON" "$TIMEOUT_SECS"
fi
