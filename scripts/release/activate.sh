#!/usr/bin/env bash
# Codified zero-data-loss production container cutover for Monarr.
#
# Safety & Recovery Invariants:
#   1. Dynamic Plex container PID lookup (`docker inspect` + `docker top` `/proc/<pid>/fd` scan)
#      and full Monarr active-session/HLS/LiveTV/YouTube/postprocess/cleanup drain gate.
#   2. Clones the live `monarr` container configuration verbatim via the Docker Engine Unix socket
#      (`POST /v1.46/containers/create` with `RestartPolicy=no`) and enforces full `Config`,
#      `HostConfig`, and `Mounts` parity (`parity`) — never wiping mounts, memory caps, or env vars.
#   3. Drains `/data/*` open file reads (`read_ready`) while the old service remains online,
#      acquires `<deploy-root>/.deploy.lock`, and stops with `docker stop -t 1200`.
#   4. Verifies exclusive database quiescence (`exclusive`: 0 `/proc/*/fd` open handles on
#      `monarr.db` + `telemetry.db`, 0 `-wal`/`-shm`/`-journal` files, 0 RW container mount overlaps).
#   5. Performs `cp -p` + SHA-256 verified backups of `monarr.db`, `telemetry.db`, and `.vault.key`
#      (both `<data>/.vault.key` and any mounted `MONARR_VAULT_KEY_FILE`), and validates temporary
#      disposable copies via read-only `monarr db check` and `monarr db check --telemetry` while
#      proving the backup digests remain byte-identical.
#   6. Verifies the expected module IDs and health for each release, `git_sha == <version>`, served UI asset SHA-256 parity,
#      live `monarr.db.cli.sock`, and `! -e monarr.db-shm` before enabling `unless-stopped`.
#   7. `trap rollback EXIT` restores `monarr.db` + `telemetry.db` + `.vault.key` together
#      alongside the previous container if candidate startup or post-cutover verification fails.
set -euo pipefail
umask 077

VERSION=""
DIGEST=""
IMAGE_ID=""
BUNDLE_DIR=""
SSH_HOST="${MONARR_NAS_HOST:-}"
DEPLOY_ROOT="${MONARR_DEPLOY_ROOT:-/var/lib/monarr}"
MONARR_URL="${MONARR_URL:-http://127.0.0.1:8787}"
PLEX_CONTAINER="${PLEX_CONTAINER:-plex}"
SKIP_PLEX=0
EXPECTED_MODULES="${MONARR_EXPECTED_MODULES:-26}"
MODULE_PLAN=""
MODULE_GATE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/module_gate.py"
RESTORE_SET="$(cat "$(dirname "$MODULE_GATE")/restore_set.py")"
MODULE_CHECKS="$(sed '/^# Local validation only/,$d' "$MODULE_GATE")"

usage() {
  cat <<'EOF'
Usage:
  scripts/release/activate.sh --bundle-dir <dir> [--image <sha256:...>] [--host <ssh-host>] [--deploy-root <dir>]
  scripts/release/activate.sh --version <sha12> --digest <sha256> --image <sha256:...> [--host <ssh-host>] [--deploy-root <dir>]

Options:
  --bundle-dir <dir>         Release bundle directory from scripts/release/build.sh (reads manifest.json & image-id)
  --version <sha12>          Target git_sha / OCI version label
  --digest <sha256>          Expected 64-hex SHA-256 of /monarr inside candidate image
  --image <sha256:...>       Staged candidate Docker image ID (`monarr:prepared-<version>`)
  --host <ssh-host>          Execute cutover remotely on NAS over SSH (omit to run locally on NAS)
  --deploy-root <dir>        Host directory containing `data/` (`monarr.db`, `telemetry.db`) & `backups/` (default: /var/lib/monarr)
  --monarr-url <url>         Local Monarr base URL on the Docker host (default: http://127.0.0.1:8787)
  --plex-container <name>    Plex container name for dynamic FD drain check (default: plex)
  --skip-plex                Skip Plex FD check (only on hosts without Plex)
  --module-plan <file>       Reviewed previous and candidate versions and module profiles
  --expected-modules <int>   Legacy compiled and running count (default 26, lean builds only below 26)
  -h, --help                 Show this help text

Environment:
  MONARR_API_KEY             Optional Bearer token transmitted via stdin (never on CLI argv).
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --bundle-dir)
      BUNDLE_DIR="$2"
      shift 2
      ;;
    --version)
      VERSION="$2"
      shift 2
      ;;
    --digest)
      DIGEST="$2"
      shift 2
      ;;
    --image)
      IMAGE_ID="$2"
      shift 2
      ;;
    --host)
      SSH_HOST="$2"
      shift 2
      ;;
    --deploy-root)
      DEPLOY_ROOT="$2"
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
    --module-plan)
      MODULE_PLAN="$2"
      shift 2
      ;;
    --expected-modules)
      EXPECTED_MODULES="$2"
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

ASSETS_JSON="{}"
MANIFEST=""
if [ -n "$BUNDLE_DIR" ]; then
  MANIFEST="${BUNDLE_DIR}/manifest.json"
  if [ ! -f "$MANIFEST" ]; then
    echo "ERROR: missing ${MANIFEST}" >&2
    exit 1
  fi
  if [ -z "$VERSION" ]; then
    VERSION="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["git_sha"])' "$MANIFEST")"
  fi
  if [ -z "$DIGEST" ]; then
    DIGEST="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["binary_sha256"])' "$MANIFEST")"
  fi
  if [ -z "$IMAGE_ID" ] && [ -f "${BUNDLE_DIR}/image-id" ]; then
    IMAGE_ID="$(tr -d ' \r\n' < "${BUNDLE_DIR}/image-id")"
  fi
  ASSETS_JSON="$(python3 -c 'import json,sys; print(json.dumps(json.load(open(sys.argv[1])).get("served_assets_sha256") or {}, separators=(",",":")))' "$MANIFEST")"
fi

# Reject incompatible upgrades on the operator machine before any SSH or drain.
PLAN_JSON="$(python3 -IB "$MODULE_GATE" --plan "$MODULE_PLAN" --count "$EXPECTED_MODULES" --manifest "$MANIFEST" --version "$VERSION" --digest "$DIGEST")"

if ! printf '%s\n' "$VERSION" | grep -Eq '^[A-Za-z0-9._-]{6,64}$'; then
  echo "ERROR: invalid --version '${VERSION}'" >&2
  exit 1
fi
if ! printf '%s\n' "$DIGEST" | grep -Eq '^[a-f0-9]{64}$'; then
  echo "ERROR: --digest must be a 64-character lowercase hex SHA-256 (got '${DIGEST}')" >&2
  exit 1
fi
if ! printf '%s\n' "$IMAGE_ID" | grep -Eq '^sha256:[a-f0-9]{64}$'; then
  echo "ERROR: --image must be a full Docker image ID sha256:<64-hex> (got '${IMAGE_ID}')" >&2
  exit 1
fi

REMOTE_ACTIVATE_SCRIPT='
set -eu
umask 077
trap "" HUP

if command -v getcfg >/dev/null 2>&1; then
  cs_dir="$(getcfg container-station Install_Path -f /etc/config/qpkg.conf 2>/dev/null || getcfg container-station Install_Path 2>/dev/null || true)"
  if [ -n "$cs_dir" ] && [ -d "$cs_dir/bin" ]; then
    export PATH="$cs_dir/bin:$PATH"
  fi
fi

version="$1"
digest="$2"
image="$3"
deploy_root="$4"
monarr_url="$5"
plex_container="$6"
skip_plex="$7"
module_plan="$8"
assets_json="$9"
IFS= read -r api_key || api_key=""

PY_BIN="python3"
if [ -x /usr/local/bin/python3 ]; then
  PY_BIN="/usr/local/bin/python3"
fi

cd "$deploy_root"
test ! -L "$deploy_root"
test "$(pwd -P)" = "$(readlink -f "$deploy_root")"
mkdir -p -m 0700 backups

# Discover live monarr container state and data/vault bind mounts dynamically from Docker inspect.
old="$(docker inspect monarr --format '\''{{.Id}}'\'')"
oldimage="$(docker inspect "$old" --format '\''{{.Image}}'\'')"
oldstatus="$(docker inspect "$old" --format '\''{{.State.Status}}'\'')"
if [ "$oldstatus" != "running" ]; then
  echo "ERROR: live monarr container (${old}) is not running (status=${oldstatus})" >&2
  exit 1
fi
if [ "$image" = "$oldimage" ]; then
  echo "ERROR: candidate image ${image} is identical to currently running image ${oldimage}" >&2
  exit 1
fi
olddigest="$(docker exec "$old" sha256sum /monarr | cut -c1-64)"
if [ "$digest" = "$olddigest" ]; then
  echo "ERROR: candidate /monarr digest ${digest} is identical to running digest ${olddigest}" >&2
  exit 1
fi

test "$(docker image inspect "monarr:prepared-${version}" --format '\''{{.Id}}'\'')" = "$image"
test "$(docker image inspect "$image" --format '\''{{index .Config.Labels "org.opencontainers.image.version"}} {{index .Config.Labels "monarr.binary.sha256"}}'\'')" = "${version} ${digest}"

# Resolve host data_dir and optional mounted vault key file directly from the running container mounts
# so DB backups, exclusive FD checks, and coupled .vault.key rollbacks always cover the real files.
MOUNT_META="$(docker inspect "$old" | "$PY_BIN" -IB -c '\''
import json, os, sys
info, = json.load(sys.stdin)
env_map = {}
for item in info.get("Config", {}).get("Env") or []:
    if "=" in item:
        k, v = item.split("=", 1)
        env_map[k] = v
container_data_dir = env_map.get("MONARR_DATA_DIR", "/var/lib/monarr")
container_vault_key = env_map.get("MONARR_VAULT_KEY_FILE", "")
def mounted_path(path, *, exact):
    if not os.path.isabs(path) or os.path.normpath(path) != path or any(c in path for c in "\n\r\t"):
        raise SystemExit("Expected an absolute, normalized container path")
    choices = []
    for m in info.get("Mounts") or []:
        dst = m.get("Destination") or ""
        if dst and (path == dst or (not exact and path.startswith(dst.rstrip("/") + "/"))):
            choices.append((len(dst), m))
    if not choices:
        raise SystemExit("Could not resolve a required data or vault mount")
    _, match = max(choices, key=lambda pair: pair[0])
    src = match.get("Source") or ""
    if not os.path.isabs(src) or any(c in src for c in "\n\r\t"):
        raise SystemExit("Invalid host data or vault mount")
    relative = os.path.relpath(path, match["Destination"])
    return os.path.normpath(os.path.join(src, relative))

host_data_dir = mounted_path(container_data_dir, exact=True)
host_vault_key = mounted_path(container_vault_key, exact=False) if container_vault_key else ""
print(container_data_dir)
print(host_data_dir)
print(host_vault_key)
'\'')"
CONTAINER_DATA_DIR="$(printf '\''%s\n'\'' "$MOUNT_META" | sed -n '\''1p'\'')"
HOST_DATA_DIR="$(printf '\''%s\n'\'' "$MOUNT_META" | sed -n '\''2p'\'')"
HOST_MOUNTED_VAULT_KEY="$(printf '\''%s\n'\'' "$MOUNT_META" | sed -n '\''3p'\'')"

test -d "$HOST_DATA_DIR"
test ! -L "$HOST_DATA_DIR"
test -f "${HOST_DATA_DIR}/monarr.db"

if [ -n "$HOST_MOUNTED_VAULT_KEY" ]; then
  test -f "$HOST_MOUNTED_VAULT_KEY"
  test ! -L "$HOST_MOUNTED_VAULT_KEY"
fi

oldversion="$(MONARR_ACTIVATE_API_KEY="$api_key" "$PY_BIN" -IB - "$monarr_url" "$module_plan" <<'\''PY'\''
import json, os, sys, urllib.request as u
'"$MODULE_CHECKS"'
class NoRedirect(u.HTTPRedirectHandler):
    def redirect_request(self, *args):
        raise RuntimeError("unexpected HTTP redirect")
op = u.build_opener(u.ProxyHandler({}), NoRedirect)
headers = {"Accept": "application/json"}
tok = os.environ.get("MONARR_ACTIVATE_API_KEY", "").strip()
if tok:
    headers["Authorization"] = f"Bearer {tok}"
req = u.Request(sys.argv[1].rstrip("/") + "/api/v1/status", headers=headers)
with op.open(req, timeout=10) as r:
    body = json.load(r)
req = u.Request(sys.argv[1].rstrip("/") + "/api/v1/modules", headers=headers)
with op.open(req, timeout=10) as r:
    check_modules(body, json.load(r), json.loads(sys.argv[2])["previous"])
sha = str(body.get("git_sha") or "").strip()
if not sha:
    raise SystemExit("Live /api/v1/status returned empty git_sha")
print(sha)
PY
)"

if [ "$version" = "$oldversion" ]; then
  echo "ERROR: target version ${version} is already running" >&2
  exit 1
fi

id="${version}"
candidate="monarr-candidate-${id}"
previous="monarr-prev-${id}"
lock="${deploy_root}/.deploy.lock"
CANDIDATE_STARTED=0

exact() {
  test -f "$2"
  test ! -L "$2"
  test "$(sha256sum "$2" | cut -c1-64)" = "$1"
}

absent() {
  test ! -e "$1"
  test ! -L "$1"
}

parity() {
  docker inspect "$old" "$new" | "$PY_BIN" -IB -c '\''
import json, sys
a, b = json.load(sys.stdin)
expected_image = sys.argv[1]
actual_image = b["Image"]
assert actual_image == expected_image, f"candidate image {actual_image} != {expected_image}"
for x in (a, b):
    c = x["Config"]
    c.pop("Image", None)
    if c.get("Hostname") == x["Id"][:12]:
        c["Hostname"] = "AUTO"
    labels = c.get("Labels") or {}
    for label in ("org.opencontainers.image.version", "monarr.binary.sha256"):
        labels.pop(label, None)
    c["Labels"] = labels
    if c.get("Env"):
        c["Env"].sort()
    hc = x["HostConfig"]
    hc.pop("RestartPolicy", None)
    if hc.get("Binds"):
        hc["Binds"].sort()
    if x.get("Mounts"):
        x["Mounts"].sort(key=lambda m: m.get("Destination", ""))
for part in ("Config", "HostConfig"):
    dx, dy = a[part], b[part]
    diff = [k for k in (dx.keys() | dy.keys()) if dx.get(k) != dy.get(k)]
    if diff:
        diff_list = ", ".join(sorted(diff))
        raise SystemExit(f"{part} parity mismatch: {diff_list}")
assert a["Mounts"] == b["Mounts"], "Mounts parity mismatch"
'\'' "$image"
}

plex_clear() {
  if [ "$skip_plex" = "1" ]; then
    return 0
  fi
  plex_state="$(docker inspect "$plex_container" --format '\''{{.State.Status}} {{.State.Pid}}'\'')"
  plex_status="${plex_state%% *}"
  plex_root_pid="${plex_state#* }"
  test "$plex_status" = "running"
  printf '\''%s\n'\'' "$plex_root_pid" | grep -Eq '\''^[0-9]+$'\''
  test "$plex_root_pid" -gt 1
  docker top "$plex_container" -eo pid,comm | "$PY_BIN" -IB -c '\''
import os, sys
n = 0
for line in sys.stdin.readlines()[1:]:
    parts = line.strip().split()
    if not parts:
        continue
    pid = parts[0]
    assert pid.isdecimal()
    n += 1
    try:
        fds = list(os.scandir(f"/proc/{pid}/fd"))
    except (FileNotFoundError, ProcessLookupError):
        continue
    for fd in fds:
        try:
            path = os.readlink(fd.path)
        except (FileNotFoundError, ProcessLookupError):
            continue
        assert not path.startswith(("/data/", "/tv/", "/movies/", "/media/", "/share/")), f"open media path: {path}"
        assert not path.lower().endswith((".mkv", ".mp4", ".m4v", ".avi", ".ts", ".mov", ".mpeg", ".webm", ".mpg")), f"open video file: {path}"
assert n >= 1
'\''
}

health() {
  target_ver="$1"
  mode="$2"
  check_assets="${3:-0}"
  MONARR_ACTIVATE_API_KEY="$api_key" "$PY_BIN" -IB - "$monarr_url" "$target_ver" "$mode" "$module_plan" "$assets_json" "$check_assets" <<'\''PY'\''
import hashlib
import json
import os
import sys
import time
import urllib.request as u
import zlib

base_url = sys.argv[1].rstrip("/")
target_ver = sys.argv[2]
mode = sys.argv[3]
'"$MODULE_CHECKS"'
module_plan = json.loads(sys.argv[4])
assets_map = json.loads(sys.argv[5]) if sys.argv[5] else {}
check_assets = sys.argv[6] == "1"
expected = module_plan["candidate" if check_assets else "previous"]
api_key = os.environ.get("MONARR_ACTIVATE_API_KEY", "").strip()


class NoRedirect(u.HTTPRedirectHandler):
    def redirect_request(self, *args):
        raise RuntimeError("unexpected HTTP redirect")


op = u.build_opener(u.ProxyHandler({}), NoRedirect)


def open_path(path: str, timeout: float = 8.0):
    headers = {"Accept": "application/json"}
    if api_key:
        headers["Authorization"] = f"Bearer {api_key}"
    req = u.Request(base_url + path, headers=headers, method="GET")
    return op.open(req, timeout=timeout)


def get_json(path: str, timeout: float = 8.0):
    with open_path(path, timeout=timeout) as r:
        assert r.status == 200, f"{path} status={r.status}"
        return json.load(r)


deadline = time.monotonic() + (180.0 if mode == "running" else 660.0)
while True:
    try:
        assert get_json("/api/v1/health")["status"] == "ok"
        s = get_json("/api/v1/status")
        actual_sha = s.get("git_sha")
        assert actual_sha == target_ver, f"git_sha={actual_sha} != {target_ver}"
        check_modules(s, get_json("/api/v1/modules"), expected)
        assert not s["runtime_mutations_locked"], "runtime_mutations_locked"
        unconfirmed = s.get("unconfirmed_torrent_submissions", 0)
        assert isinstance(unconfirmed, int) and unconfirmed <= 2
        t = get_json("/api/v1/transition/status")
        assert t["phase"] == "idle" and t["writer_fence"] is None
        if check_assets and assets_map:
            for route, expected_hex in assets_map.items():
                with open_path(route, timeout=15.0) as r:
                    assert r.status == 200
                    body = r.read()
                    if r.headers.get("Content-Encoding") == "gzip":
                        body = zlib.decompress(body, 16 + zlib.MAX_WBITS)
                    actual_hex = hashlib.sha256(body).hexdigest()
                    assert actual_hex == expected_hex, f"asset {route} sha256 {actual_hex} != {expected_hex}"
        if mode == "drain":
            yt = get_json("/api/v1/youtube/status")
            yt_stats = yt.get("stats") or {}
            assert not yt.get("active_downloads") and not yt_stats.get("videos_downloading")
            p = get_json("/api/v1/plex/sessions")
            tv = get_json("/api/v1/livetv/sessions")
            assert not p["count"] and not p["defer_maintenance"]
            assert not get_json("/media/hls/sessions")["sessions"]
            assert not tv["active_clients"] and not tv["sessions"]
            assert not get_json("/api/v1/postprocess/jobs?status=running&limit=10")["jobs"]
            job = get_json("/api/v1/library/cleanup", timeout=45.0).get("job")
            assert not job or job.get("state") not in ("running", "waiting", "stopping"), "library cleanup active"
        break
    except (OSError, ValueError, AssertionError, KeyError, StartingModule) as exc:
        if time.monotonic() >= deadline:
            raise SystemExit(f"Monarr {mode} check timed out ({type(exc).__name__}: {exc})")
        time.sleep(1.0)
PY
}

writers() {
  "$PY_BIN" -IB - "$HOST_DATA_DIR" "$1" <<'\''PYFILES'\''
import os, sys
data_dir = sys.argv[1]
expected_pids = set(sys.argv[2].split())


def key(path):
    st = os.stat(path)
    return (st.st_dev, st.st_ino)


targets = set()
for name in ("monarr.db", "telemetry.db"):
    p = os.path.join(data_dir, name)
    if os.path.exists(p):
        targets.add(key(p))
assert targets, f"No SQLite database files found in {data_dir}"
found = set()
scanned = 0
for pid in os.listdir("/proc"):
    if not pid.isdigit():
        continue
    fd_root = f"/proc/{pid}/fd/"
    try:
        fds = os.listdir(fd_root)
    except (FileNotFoundError, ProcessLookupError, PermissionError):
        continue
    for fd in fds:
        try:
            tag = key(fd_root + fd)
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            continue
        scanned += 1
        if tag in targets:
            found.add(pid)
assert scanned > 50, f"Insufficient /proc/*/fd visibility (scanned={scanned})"
assert found == expected_pids, f"Unexpected database user PIDs: found={sorted(found)} expected={sorted(expected_pids)}"
PYFILES
}

exclusive() {
  writers ""
  for db_name in monarr.db telemetry.db; do
    db_file="${HOST_DATA_DIR}/${db_name}"
    if [ -e "$db_file" ]; then
      test -f "$db_file"
      test ! -L "$db_file"
      test "$(stat -c '\''%h'\'' "$db_file")" = "1"
      for ext in -wal -shm -journal; do
        absent "${db_file}${ext}"
      done
    fi
  done
  if [ -S "${HOST_DATA_DIR}/monarr.db.cli.sock" ]; then
    if grep -q '\''monarr.db.cli.sock'\'' /proc/net/unix; then
      echo "ERROR: monarr.db.cli.sock is still active in /proc/net/unix" >&2
      return 1
    fi
  fi
  running_ids="$(docker ps -q)"
  if [ -n "$running_ids" ]; then
    docker inspect $running_ids --format '\''{{json .Mounts}}'\'' | "$PY_BIN" -IB -c '\''
from pathlib import PurePosixPath as P
import json, sys
data_root = P(sys.argv[1])
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    for m in json.loads(line) or []:
        if m.get("RW") and m.get("Source"):
            src = P(m["Source"])
            assert not (src.is_relative_to(data_root) or data_root.is_relative_to(src)), f"RW mount overlap on {src}"
'\'' "$HOST_DATA_DIR"
  fi
}

release_lock() {
  if [ -d "$lock" ] && [ -f "$lock/owner" ] && [ "$(cat "$lock/owner")" = "$new" ]; then
    mv "$lock/owner" "$run/lock-owner"
    rmdir "$lock"
  fi
}

restore_coupled_backups() {
  # The manifest digest comes from before candidate startup. A partial
  # backup or any restore failure must leave the service stopped and locked.
  echo "Verifying and restoring coupled SQLite and vault backups..." >&2
  "$PY_BIN" -IB - "$run/backup" "$backup_manifest_sha" "$HOST_DATA_DIR" "$HOST_MOUNTED_VAULT_KEY" <<'\''PYRESTORE'\''
'"$RESTORE_SET"'
import sys
restore(Path(sys.argv[1]), sys.argv[2], Path(sys.argv[3]), sys.argv[4])
PYRESTORE
}

rollback() {
  trap - EXIT INT TERM
  echo "Activation failed; initiating coupled rollback to previous release (${oldversion})." >&2
  if [ "$(docker inspect "$new" --format '\''{{.HostConfig.RestartPolicy.Name}}'\'' 2>/dev/null || echo no)" != "no" ]; then
    docker update --restart=no "$new" >/dev/null 2>&1 || true
  fi
  if [ "$(docker inspect "$new" --format '\''{{.State.Running}}'\'' 2>/dev/null || echo false)" = "true" ]; then
    docker stop -t 1200 "$new" >/dev/null
  fi
  if docker inspect "$new" >/dev/null 2>&1; then
    docker rename "$new" "${candidate}-failed-$$" >/dev/null 2>&1 || true
  fi
  if docker image inspect monarr:local >/dev/null 2>&1; then
    if [ "$(docker image inspect monarr:local --format '\''{{.Id}}'\'')" = "$image" ]; then
      docker tag "$oldimage" monarr:local
    fi
  fi
  if [ -f container/monarr ] && [ -f "$run/previous-binary" ]; then
    if [ "$(sha256sum container/monarr | cut -c1-64)" = "$digest" ]; then
      exact "$olddigest" "$run/previous-binary"
      mv -f "$run/previous-binary" container/monarr
    fi
  fi
  if [ "$(docker inspect "$old" --format '\''{{.State.Running}}'\'')" = "false" ]; then
    if [ "$CANDIDATE_STARTED" -eq 1 ]; then
      writers ""
      restore_coupled_backups || {
        echo "ERROR: rollback incomplete. Keep Monarr stopped and retain $run and the deployment lock." >&2
        exit 1
      }
    fi
    exclusive
    if [ "$(docker inspect "$old" --format '\''{{.Name}}'\'')" = "/${previous}" ]; then
      docker rename "$old" monarr
    fi
    test "$(docker inspect monarr --format '\''{{.Id}}'\'')" = "$old"
    docker start "$old" >/dev/null
  fi
  docker update --restart=unless-stopped "$old" >/dev/null
  health "$oldversion" running 0
  release_lock
  echo "Rollback complete: previous version ${oldversion} restored and healthy." >&2
  exit 1
}

absent "$lock"
absent "${deploy_root}/deploy.lock"
test -z "$(docker ps -aq --filter "name=^/${previous}$")"
test -z "$(docker ps -aq --filter "name=^/${candidate}$")"

health "$oldversion" drain 0
for _ in 1 2 3 4 5; do
  if (set -eu; plex_clear); then
    break
  fi
  sleep 10
  health "$oldversion" drain 0
done
plex_clear

run="$(mktemp -d "${deploy_root}/backups/cutover-${id}.XXXXXXXX")"
chmod 0700 "$run"
echo "Cutover state directory: ${run}"
writers "$(docker inspect "$old" --format '\''{{.State.Pid}}'\'')"

# Clone live container spec directly via Docker Engine API socket with RestartPolicy=no.
new="$(docker inspect "$old" | "$PY_BIN" -IB -c '\''
import http.client, json, socket, sys


class DockerSock(http.client.HTTPConnection):
    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(self.timeout)
        self.sock.connect("/var/run/docker.sock")


old_info, = json.load(sys.stdin)
image, name, version, digest = sys.argv[1:5]
assert old_info["Name"] == "/monarr" and old_info["State"]["Running"]
cfg = dict(old_info["Config"])
cfg["Image"] = image
labels = dict(cfg.get("Labels") or {})
labels["org.opencontainers.image.version"] = version
labels["monarr.binary.sha256"] = digest
cfg["Labels"] = labels
hc = dict(old_info["HostConfig"])
hc["RestartPolicy"] = {"Name": "no", "MaximumRetryCount": 0}
cfg["HostConfig"] = hc
client = DockerSock("localhost", timeout=45)
client.request(
    "POST",
    f"/v1.46/containers/create?name={name}",
    body=json.dumps(cfg).encode("utf-8"),
    headers={"Content-Type": "application/json"},
)
res = client.getresponse()
body = res.read().decode("utf-8", "replace")
if res.status != 201:
    raise SystemExit(f"Docker container create failed: HTTP {res.status}: {body}")
print(json.loads(body)["Id"])
'\'' "$image" "$candidate" "$version" "$digest")"

test "$(docker inspect "$candidate" --format '\''{{.Id}} {{.Image}} {{.State.Status}} {{.HostConfig.RestartPolicy.Name}}'\'')" = "${new} ${image} created no"
printf '\''%s\n'\'' "$new" > "$run/new-id"
printf '\''%s\n'\'' "$old" > "$run/old-id"

trap '\''docker rename "$new" "${candidate}-preflight-$$" >/dev/null 2>&1 || true'\'' EXIT
trap '\''exit 1'\'' INT TERM

parity
docker cp "${new}:/monarr" "$run/candidate-binary"
chmod 0755 "$run/candidate-binary"
exact "$digest" "$run/candidate-binary"
if [ -f container/monarr ]; then
  cp -p container/monarr "$run/previous-binary"
  exact "$olddigest" "$run/previous-binary"
fi

mkdir -m 0700 "$lock"
printf '\''%s\n'\'' "$new" > "$lock/owner"
trap rollback EXIT
trap '\''exit 1'\'' INT TERM
absent "${deploy_root}/deploy.lock"

# Drain active /data/* file reads while previous service remains online (bounded to 20 minutes).
pid="$(docker inspect "$old" --format '\''{{.State.Pid}}'\'')"
test "$pid" -gt 0
read_ready() {
  test -d "/proc/${pid}/fd" || return 1
  for fd in "/proc/${pid}/fd/"*; do
    case "$(readlink "$fd" 2>/dev/null || true)" in
      /data/*)
        test -f "$fd" || continue
        size="$(stat -L -c '\''%s'\'' "$fd" 2>/dev/null)" || continue
        pos="$(awk '\''/^pos:/ {print $2}'\'' "/proc/${pid}/fdinfo/${fd##*/}" 2>/dev/null)" || continue
        test -n "$pos" || return 1
        test "$((size - pos))" -le 167772160 || return 1
        ;;
    esac
  done
  return 0
}

deadline="$(($(date +%s) + 1200))"
while true; do
  test "$(date +%s)" -lt "$deadline"
  health "$oldversion" drain 0
  for _ in 1 2 3 4 5; do
    if (set -eu; plex_clear); then
      break
    fi
    sleep 10
    health "$oldversion" drain 0
  done
  plex_clear
  if read_ready; then
    break
  fi
  echo "Waiting for active /data/* file read to drain within <=160 MiB of EOF..."
  until read_ready; do
    test "$(date +%s)" -lt "$deadline"
    sleep 1
  done
  writers "$(docker inspect "$old" --format '\''{{.State.Pid}}'\'')"
done

echo "Idle & parity checks passed; stopping previous container (${oldversion}) with 1200s grace..."
docker update --restart=no "$old" >/dev/null
docker stop -t 1200 "$old" >/dev/null
test "$(docker inspect "$old" --format '\''{{.State.ExitCode}} {{.State.Running}} {{.State.OOMKilled}}'\'')" = "0 false false"
docker rename "$old" "$previous"

exclusive
parity

# Coupled cp -p backup of monarr.db, telemetry.db, and .vault.key (both data/.vault.key and
# any mounted MONARR_VAULT_KEY_FILE) + read-only `monarr db check` on disposable copies.
mkdir -m 0700 "$run/backup"
: > "$run/backup/manifest.tsv"
backup_item() {
  b_name="$1"
  b_src="$2"
  test ! -L "$b_src"
  if [ -e "$b_src" ]; then
    test -f "$b_src"
    src_sha="$(sha256sum "$b_src" | cut -c1-64)"
    cp -p "$b_src" "$run/backup/$b_name"
    exact "$src_sha" "$run/backup/$b_name"
    printf '\''%s\t%s\t%s\n'\'' "$src_sha" "$b_name" "$b_src" >> "$run/backup/manifest.tsv"
  fi
}

backup_item "monarr.db" "${HOST_DATA_DIR}/monarr.db"
backup_item "telemetry.db" "${HOST_DATA_DIR}/telemetry.db"
backup_item "data.vault.key" "${HOST_DATA_DIR}/.vault.key"
if [ -n "$HOST_MOUNTED_VAULT_KEY" ] && [ "$HOST_MOUNTED_VAULT_KEY" != "${HOST_DATA_DIR}/.vault.key" ]; then
  test -f "$HOST_MOUNTED_VAULT_KEY"
  backup_item "mounted.vault.key" "$HOST_MOUNTED_VAULT_KEY"
fi
backup_manifest_sha="$(sha256sum "$run/backup/manifest.tsv" | cut -c1-64)"

mkdir -m 0700 "$run/db-verify"
cp -p "$run/backup/monarr.db" "$run/db-verify/monarr.db"
if [ -f "$run/backup/telemetry.db" ]; then
  cp -p "$run/backup/telemetry.db" "$run/db-verify/telemetry.db"
fi
cat > "$run/db-verify/verify.toml" <<'\''TOML'\''
[general]
data_dir = "/verify"
TOML
chmod 0755 "$run/db-verify"
chmod 0644 "$run/db-verify/verify.toml" "$run/db-verify"/*.db

# Run read-only `monarr --config /verify/verify.toml db check` (and `--telemetry` when supported)
# against the temporary disposable copies mounted strictly `:ro` in an airgapped container, then
# prove original backups & live DBs remain byte-identical.
db_check_help="$(docker run --rm --network none --pull=never --read-only --cap-drop ALL --entrypoint /monarr "$image" db check --help 2>&1 || true)"
if printf '\''%s\n'\'' "$db_check_help" | grep -qi "check"; then
  docker run --rm --network none --pull=never --read-only --cap-drop ALL \
    -v "$run/db-verify:/verify:ro" \
    --entrypoint /monarr "$image" --config /verify/verify.toml db check >/dev/null
  if [ -f "$run/db-verify/telemetry.db" ] && printf '\''%s\n'\'' "$db_check_help" | grep -q -- "--telemetry"; then
    docker run --rm --network none --pull=never --read-only --cap-drop ALL \
      -v "$run/db-verify:/verify:ro" \
      --entrypoint /monarr "$image" --config /verify/verify.toml db check --telemetry >/dev/null
  fi
fi
rm -rf "$run/db-verify"

exact "$backup_manifest_sha" "$run/backup/manifest.tsv"
while IFS="$(printf '\''\t'\'')" read -r expected_sha backup_name dest_path; do
  [ -n "$expected_sha" ] || continue
  exact "$expected_sha" "$run/backup/$backup_name"
  exact "$expected_sha" "$dest_path"
done < "$run/backup/manifest.tsv"
exclusive

echo "Exclusive quiescence & coupled DB/vault backups verified; starting candidate (${version})..."
CANDIDATE_STARTED=1
docker rename "$new" monarr
docker start "$new" >/dev/null

health "$version" running 1
parity
test "$(docker exec "$new" sha256sum /monarr | cut -c1-64)" = "$digest"
docker exec "$new" sh -ec "test -S $(printf '\''%q'\'' "${CONTAINER_DATA_DIR}/monarr.db.cli.sock"); test ! -e $(printf '\''%q'\'' "${CONTAINER_DATA_DIR}/monarr.db-shm")"
writers "$(docker inspect "$new" --format '\''{{.State.Pid}}'\'')"

if [ -d container ]; then
  exact "$digest" "$run/candidate-binary"
  mv -f "$run/candidate-binary" container/monarr
  exact "$digest" container/monarr
fi
docker tag "$image" monarr:local
docker update --restart=unless-stopped "$new" >/dev/null
test "$(docker inspect monarr --format '\''{{.Id}} {{.Image}} {{.State.Status}} {{.RestartCount}} {{.HostConfig.RestartPolicy.Name}}'\'')" = "${new} ${image} running 0 unless-stopped"
health "$version" running 1

trap - EXIT INT TERM
release_lock
echo "ACTIVATE_OK version=${version} image=${image} previous=${previous}"
'

API_KEY_LINE="${MONARR_API_KEY:-}"
if [ -n "$SSH_HOST" ]; then
  printf '%s\n' "$API_KEY_LINE" | \
    ssh -o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=10 "$SSH_HOST" \
      "sh -ec $(printf '%q' "$REMOTE_ACTIVATE_SCRIPT") -- $(printf '%q ' "$VERSION" "$DIGEST" "$IMAGE_ID" "$DEPLOY_ROOT" "$MONARR_URL" "$PLEX_CONTAINER" "$SKIP_PLEX" "$PLAN_JSON" "$ASSETS_JSON")"
else
  printf '%s\n' "$API_KEY_LINE" | \
    sh -ec "$REMOTE_ACTIVATE_SCRIPT" -- "$VERSION" "$DIGEST" "$IMAGE_ID" "$DEPLOY_ROOT" "$MONARR_URL" "$PLEX_CONTAINER" "$SKIP_PLEX" "$PLAN_JSON" "$ASSETS_JSON"
fi
