#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
COMPOSE_FILE="${SCRIPT_DIR}/docker-compose.soak.yml"
WATCHDOG_PY="${SCRIPT_DIR}/soak_watchdog.py"

MODE="quick"
TARGET="monarr"
DURATION_SECS=""
N_TORRENTS=""
CHAOS_INTERVAL_SECS=""
OUTAGE_SECS=""
INTERVAL_SECS="30"
NAS_SAFE=0
PREBUILT_IMAGE="${MONARR_BT_PREBUILT_IMAGE:-}"
VERDICT_OUT=""
KEEP_LOGS=0

usage() {
  cat <<'EOF'
Usage: scripts/bt_interop_lab/run_soak.sh [OPTIONS]

Multi-day soak and symmetric H2H benchmark harness (monarr-bt vs qBittorrent 5.0.4).

Options:
  --mode [quick|nas-pilot|full72h]   Soak preset (default: quick)
  --target [monarr|qbit|both]        Target client(s) to run sequentially (default: monarr)
  --duration-secs N                  Override soak duration in seconds
  --torrents N                       Override golden hardlinked torrent count (100..5000)
  --chaos-interval-secs N            Override chaos pulse cadence in seconds
  --outage-secs N                    Override simulated 503 tracker outage duration in seconds
  --interval-secs N                  Watchdog polling interval in seconds (default: 30)
  --nas-safe                         Enable host MemAvailable < 1536 MiB / swap-churn abort
  --prebuilt-image TAG               Use prebuilt monarr-bt image instead of building Rust
  --verdict-out PATH                 Copy final JSON verdict/report to PATH before cleanup
  --keep-logs                        Preserve temp soak directory even on exit 0
  -h, --help                         Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --mode)
      MODE="$2"
      shift 2
      ;;
    --target)
      TARGET="$2"
      shift 2
      ;;
    --duration-secs)
      DURATION_SECS="$2"
      shift 2
      ;;
    --torrents)
      N_TORRENTS="$2"
      shift 2
      ;;
    --chaos-interval-secs)
      CHAOS_INTERVAL_SECS="$2"
      shift 2
      ;;
    --outage-secs)
      OUTAGE_SECS="$2"
      shift 2
      ;;
    --interval-secs)
      INTERVAL_SECS="$2"
      shift 2
      ;;
    --nas-safe)
      NAS_SAFE=1
      shift
      ;;
    --prebuilt-image)
      PREBUILT_IMAGE="$2"
      shift 2
      ;;
    --verdict-out)
      VERDICT_OUT="$2"
      shift 2
      ;;
    --keep-logs)
      KEEP_LOGS=1
      shift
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

case "${MODE}" in
  quick)
    DURATION_SECS="${DURATION_SECS:-180}"
    N_TORRENTS="${N_TORRENTS:-100}"
    CHAOS_INTERVAL_SECS="${CHAOS_INTERVAL_SECS:-50}"
    OUTAGE_SECS="${OUTAGE_SECS:-12}"
    ;;
  nas-pilot)
    DURATION_SECS="${DURATION_SECS:-3600}"
    N_TORRENTS="${N_TORRENTS:-1000}"
    CHAOS_INTERVAL_SECS="${CHAOS_INTERVAL_SECS:-1800}"
    OUTAGE_SECS="${OUTAGE_SECS:-120}"
    NAS_SAFE=1
    ;;
  full72h)
    DURATION_SECS="${DURATION_SECS:-259200}"
    N_TORRENTS="${N_TORRENTS:-5000}"
    CHAOS_INTERVAL_SECS="${CHAOS_INTERVAL_SECS:-21600}"
    OUTAGE_SECS="${OUTAGE_SECS:-120}"
    NAS_SAFE=1
    ;;
  *)
    echo "ERROR: Invalid --mode '${MODE}' (expected quick, nas-pilot, or full72h)" >&2
    exit 2
    ;;
esac

case "${TARGET}" in
  monarr|qbit|both) ;;
  *)
    echo "ERROR: Invalid --target '${TARGET}' (expected monarr, qbit, or both)" >&2
    exit 2
    ;;
esac

for p in /opt/bin /usr/local/bin; do
  if [[ -d "${p}" && ":${PATH}:" != *":${p}:"* ]]; then
    PATH="${p}:${PATH}"
  fi
done
export PATH

if ! command -v docker >/dev/null 2>&1; then
  echo "ERROR: required command 'docker' not found in PATH" >&2
  exit 1
fi
if ! docker compose version >/dev/null 2>&1; then
  echo "ERROR: 'docker compose' plugin is required" >&2
  exit 1
fi

SOAK_PYTHON=""
for py_cand in python3 /opt/bin/python3 /usr/local/bin/python3; do
  if py_path="$(command -v "${py_cand}" 2>/dev/null)" && "${py_path}" -c 'import hashlib, ipaddress, json, pathlib, secrets' >/dev/null 2>&1; then
    SOAK_PYTHON="${py_path}"
    break
  fi
done
if [[ -z "${SOAK_PYTHON}" ]]; then
  echo "ERROR: full Python 3 with stdlib modules (hashlib, ipaddress, json, pathlib, secrets) is required for soak orchestration" >&2
  exit 1
fi

SOAK_UID="$(id -u)"
SOAK_GID="$(id -g)"
export SOAK_UID SOAK_GID

ACTIVE_PROJECT=""
SOAK_DIR=""
WATCHDOG_PID=""

remove_soak_dir() {
  local target_dir="$1"
  if [[ -z "${target_dir}" || ! -d "${target_dir}" ]]; then
    return 0
  fi
  if ! rm -rf "${target_dir}" >/dev/null 2>&1; then
    docker run --rm -v "${target_dir}:/cleanup" alpine:3.21 \
      sh -c 'rm -rf /cleanup/* /cleanup/.[!.]* /cleanup/..?* 2>/dev/null || true' >/dev/null 2>&1 || true
    rm -rf "${target_dir}" >/dev/null 2>&1 || true
  fi
}

cleanup() {
  local rc=$?
  trap - EXIT INT TERM
  if [[ -n "${WATCHDOG_PID}" ]] && kill -0 "${WATCHDOG_PID}" 2>/dev/null; then
    kill "${WATCHDOG_PID}" 2>/dev/null || true
    wait "${WATCHDOG_PID}" 2>/dev/null || true
  fi
  if [[ -n "${ACTIVE_PROJECT}" ]]; then
    if [[ "${rc}" -ne 0 && -n "${SOAK_DIR}" && -d "${SOAK_DIR}/logs" ]]; then
      docker compose -p "${ACTIVE_PROJECT}" -f "${COMPOSE_FILE}" --profile monarr --profile qbit logs --no-color \
        > "${SOAK_DIR}/logs/compose.log" 2>&1 || true
    fi
    docker compose -p "${ACTIVE_PROJECT}" -f "${COMPOSE_FILE}" --profile monarr --profile qbit down -v --remove-orphans \
      >/dev/null 2>&1 || true
  fi
  if [[ "${rc}" -ne 0 && -n "${SOAK_DIR}" && -d "${SOAK_DIR}" ]]; then
    echo "Soak failed (exit=${rc}). Preserved logs at: ${SOAK_DIR}/logs" >&2
    echo "Cleanup command: rm -rf '${SOAK_DIR}'" >&2
  elif [[ "${KEEP_LOGS}" -eq 1 && -n "${SOAK_DIR}" ]]; then
    echo "Preserved soak workspace (--keep-logs): ${SOAK_DIR}"
  elif [[ -n "${SOAK_DIR}" ]]; then
    remove_soak_dir "${SOAK_DIR}"
  fi
  exit "${rc}"
}
trap cleanup EXIT INT TERM

generate_golden_hardlinks() {
  local root="$1"
  local count="$2"
  echo "[soak] Generating golden_hardlinks/ (200 pool blobs -> ${count} hardlinked private=1 torrents)..."
  "${SOAK_PYTHON}" - "${root}" "${count}" <<'PY'
import hashlib
import json
import os
import sys
from pathlib import Path

root = Path(sys.argv[1])
n_torrents = int(sys.argv[2])
golden = root / "golden_hardlinks"
pool_dir = golden / "pool"
rel_base = golden / "releases"
torrents_dir = root / "torrents"
pool_dir.mkdir(parents=True, exist_ok=True)
rel_base.mkdir(parents=True, exist_ok=True)
torrents_dir.mkdir(parents=True, exist_ok=True)

def bencode(v):
    if isinstance(v, int):
        return f"i{v}e".encode("ascii")
    if isinstance(v, bytes):
        return f"{len(v)}:".encode("ascii") + v
    if isinstance(v, str):
        b = v.encode("utf-8")
        return f"{len(b)}:".encode("ascii") + b
    if isinstance(v, list):
        return b"l" + b"".join(bencode(x) for x in v) + b"e"
    if isinstance(v, dict):
        items = sorted(((k if isinstance(k, bytes) else k.encode("utf-8")), val) for k, val in v.items())
        return b"d" + b"".join(bencode(k) + bencode(val) for k, val in items) + b"e"
    raise TypeError(type(v))

manifest_files = {}
pool_blobs = []
blob_size = 32768
for idx in range(200):
    name = f"blob_{idx:03d}.bin"
    p = pool_dir / name
    # Deterministic non-trivial 32 KiB payload per pool file
    data = hashlib.sha256(f"monarr-pool-{idx}".encode()).digest() * (blob_size // 32)
    p.write_bytes(data)
    st = p.stat()
    sha = hashlib.sha256(data).hexdigest()
    manifest_files[f"pool/{name}"] = {"st_ino": st.st_ino, "sha256": sha}
    pool_blobs.append((name, p, data, sha, st.st_ino))

canary_path = golden / "cow_canary.bin"
canary_data = b"\x00" * 32768
canary_path.write_bytes(canary_data)
canary_st = canary_path.stat()
manifest_files["cow_canary.bin"] = {
    "st_ino": canary_st.st_ino,
    "sha256": hashlib.sha256(canary_data).hexdigest(),
}

piece_len = 16384
torrent_index = []
for idx in range(n_torrents):
    rel_name = f"Monarr.Soak.{idx:04d}"
    rel_dir = rel_base / rel_name
    rel_dir.mkdir(parents=True, exist_ok=True)
    b1 = pool_blobs[idx % 200]
    b2 = pool_blobs[(idx * 7 + 13) % 200]
    f1_dst = rel_dir / "part_a.bin"
    f2_dst = rel_dir / "part_b.bin"
    os.link(b1[1], f1_dst)
    os.link(b2[1], f2_dst)
    manifest_files[f"releases/{rel_name}/part_a.bin"] = {"st_ino": b1[4], "sha256": b1[3]}
    manifest_files[f"releases/{rel_name}/part_b.bin"] = {"st_ino": b2[4], "sha256": b2[3]}

    combined = b1[2] + b2[2]
    pieces = b"".join(
        hashlib.sha1(combined[i : i + piece_len]).digest()
        for i in range(0, len(combined), piece_len)
    )
    info = {
        b"name": rel_name.encode("utf-8"),
        b"piece length": piece_len,
        b"pieces": pieces,
        b"private": 1,
        b"files": [
            {b"length": len(b1[2]), b"path": [b"part_a.bin"]},
            {b"length": len(b2[2]), b"path": [b"part_b.bin"]},
        ],
    }
    t_bytes = bencode(
        {
            b"announce": b"http://tracker_oracle:6969/announce",
            b"created by": b"monarr-bt-soak-harness",
            b"info": info,
        }
    )
    t_name = f"soak_{idx:04d}.torrent"
    (torrents_dir / t_name).write_bytes(t_bytes)
    ih = hashlib.sha1(bencode(info)).hexdigest()
    torrent_index.append({"idx": idx, "name": rel_name, "torrent": t_name, "info_hash": ih})

(root / "golden_manifest.json").write_text(
    json.dumps({"files": manifest_files, "torrents": torrent_index}, indent=2)
)
print(f"Generated {n_torrents} hardlinked releases ({len(manifest_files)} tracked inode/SHA-256 entries).")
PY
}

prepare_target_workspace() {
  local tgt="$1"
  local root="$2"
  local mcp_token="$3"

  rm -rf \
    "${root}/logs" \
    "${root}/monarr-config" \
    "${root}/monarr-data" \
    "${root}/qbit-config" \
    "${root}/qbit-downloads" \
    "${root}/tr-config" \
    "${root}/tr-downloads"

  mkdir -p \
    "${root}/logs" \
    "${root}/monarr-config/data" \
    "${root}/monarr-config/bt-resume" \
    "${root}/monarr-data" \
    "${root}/qbit-config/qBittorrent" \
    "${root}/qbit-downloads" \
    "${root}/tr-config" \
    "${root}/tr-downloads"

  cat > "${root}/monarr-config/monarr-bt.toml" <<EOF
[daemon]
data_dir = "/config/data"
download_roots = ["/downloads"]
http_bind = "0.0.0.0:8790"
log_format = "json"
require_private_torrents = true
blocked_trackers = []

[bt]
listen_addr = "0.0.0.0:6881"
download_dir = "/downloads"
resume_dir = "/config/bt-resume"
private_tracker_mode = "always_strict"
require_private_torrents = true
use_default_strict_whitelist = true
blocked_trackers = []
approved_private_trackers = []
enable_dht_public = false
enable_pex_public = false
enable_lsd_public = false
enable_webseeds_public = false
enable_port_mapping = false
ssrf_mitigation = false
encryption_mode = "disabled"
announce_dual_stack_ip = false
announce_timeout_secs = 10
shutdown_announce_timeout_secs = 5
telemetry_interval_secs = 30
max_peers_per_torrent = 50

[mcp]
enable_stdio = true
enable_http = true
http_path = "/mcp"
auth_token = "${mcp_token}"
read_only = false
require_explicit_confirm_for_destructive = true
fence_untrusted_data = true
toolsets = ["core", "bt", "transfers"]
EOF

  cat > "${root}/qbit-config/qBittorrent/qBittorrent.conf" <<'EOF'
[BitTorrent]
Session\DHTEnabled=false
Session\DefaultSavePath=/downloads
Session\LSDEnabled=false
Session\PeXEnabled=false
Session\Port=6882

[Downloads]
SavePath=/downloads

[Network]
PortForwardingEnabled=false

[Preferences]
Connection\UPnP=false
WebUI\AuthSubnetWhitelist=0.0.0.0/0
WebUI\AuthSubnetWhitelistEnabled=true
WebUI\CSRFProtection=false
WebUI\HostHeaderValidation=false
WebUI\LocalHostAuth=false
WebUI\ServerDomains=*
EOF

  cat > "${root}/tr-config/settings.json" <<'EOF'
{
  "dht-enabled": false,
  "download-dir": "/downloads",
  "incomplete-dir-enabled": false,
  "lpd-enabled": false,
  "peer-port": 51413,
  "pex-enabled": false,
  "port-forwarding-enabled": false,
  "rpc-authentication-required": false,
  "rpc-bind-address": "0.0.0.0",
  "rpc-enabled": true,
  "rpc-host-whitelist-enabled": false,
  "rpc-port": 9091,
  "rpc-whitelist-enabled": false,
  "utp-enabled": false
}
EOF

  local dl_dst="${root}/monarr-data"
  if [[ "${tgt}" == "qbit" ]]; then
    dl_dst="${root}/qbit-downloads"
  fi
  "${SOAK_PYTHON}" - "${root}/golden_hardlinks/releases" "${dl_dst}" <<'PY'
import os
import sys
from pathlib import Path

src_root = Path(sys.argv[1])
dst_root = Path(sys.argv[2])
for rel_dir in src_root.iterdir():
    if not rel_dir.is_dir():
        continue
    out_dir = dst_root / rel_dir.name
    out_dir.mkdir(parents=True, exist_ok=True)
    for f in rel_dir.iterdir():
        if f.is_file():
            os.link(f, out_dir / f.name)
PY

  chmod 0700 "${root}/monarr-config" "${root}/monarr-config/data" "${root}/monarr-config/bt-resume"
  chmod 0600 "${root}/monarr-config/monarr-bt.toml"
  chmod -R a+rX "${root}/torrents"
  chmod 0755 "${root}/logs" "${root}/monarr-data"
  chmod 0777 "${root}/qbit-config" "${root}/qbit-downloads" "${root}/tr-config" "${root}/tr-downloads"
}

run_single_target() {
  local tgt="$1"
  local verdict_file="${SOAK_DIR}/verdict_${tgt}.json"
  local chaos_marker="${SOAK_DIR}/chaos_marker.json"
  local mcp_token
  mcp_token="$("${SOAK_PYTHON}" -c 'import secrets; print(secrets.token_hex(32))')"

  ACTIVE_PROJECT="monarr-bt-soak-${tgt}-$$"
  prepare_target_workspace "${tgt}" "${SOAK_DIR}" "${mcp_token}"

  local target_service="monarr-bt"
  local tcpdump_service="monarr_tcpdump"
  local pcap_prefix="monarr-soak.pcap"
  if [[ "${tgt}" == "qbit" ]]; then
    target_service="qbittorrent"
    tcpdump_service="qbit_tcpdump"
    pcap_prefix="qbit-soak.pcap"
  fi

  echo "=== [soak:${tgt}] Starting profile=${tgt} mode=${MODE} duration=${DURATION_SECS}s torrents=${N_TORRENTS} ==="
  if [[ -n "${PREBUILT_IMAGE}" ]]; then
    export MONARR_BT_SOAK_IMAGE="${PREBUILT_IMAGE}"
    docker compose -p "${ACTIVE_PROJECT}" -f "${COMPOSE_FILE}" --profile "${tgt}" build "${tcpdump_service}"
    docker compose -p "${ACTIVE_PROJECT}" -f "${COMPOSE_FILE}" --profile "${tgt}" up -d --no-build
  else
    docker compose -p "${ACTIVE_PROJECT}" -f "${COMPOSE_FILE}" --profile "${tgt}" up -d --build
  fi

  # Readiness + PCAP check before torrent admission
  docker compose -p "${ACTIVE_PROJECT}" -f "${COMPOSE_FILE}" --profile "${tgt}" exec -T tracker_oracle python3 - "${tgt}" <<'PY'
import sys, time, urllib.error, urllib.request
tgt = sys.argv[1]
checks = [("swarm_peer", "http://swarm_peer:9091/transmission/rpc", (200, 409))]
if tgt == "monarr":
    checks.append(("monarr-bt", "http://monarr-bt:8790/healthz", (200,)))
else:
    checks.append(("qbittorrent", "http://qbittorrent:8080/api/v2/app/version", (200,)))

for name, url, codes in checks:
    deadline = time.time() + 90
    while time.time() < deadline:
        try:
            with urllib.request.urlopen(url, timeout=3) as resp:
                if resp.status in codes:
                    break
        except urllib.error.HTTPError as e:
            if e.code in codes:
                break
        except Exception:
            pass
        time.sleep(1)
    else:
        raise RuntimeError(f"timed out waiting for {name} ({url})")
PY

  # Verify PCAP header written before pre-loading N torrents
  local pcap_deadline=$(( $(date +%s) + 15 ))
  local pcap_ready=0
  while [[ $(date +%s) -lt ${pcap_deadline} ]]; do
    if "${SOAK_PYTHON}" - "${SOAK_DIR}/logs" "${pcap_prefix}" <<'PY'
import sys
from pathlib import Path
files = sorted(Path(sys.argv[1]).glob(f"{sys.argv[2]}*"))
raise SystemExit(0 if any(f.is_file() and f.stat().st_size >= 24 for f in files) else 1)
PY
    then
      pcap_ready=1
      break
    fi
    sleep 0.5
  done
  if [[ "${pcap_ready}" -ne 1 ]]; then
    echo "ERROR: ${tcpdump_service} failed to initialize >= 24-byte PCAP header" >&2
    exit 1
  fi

  # Pre-load N hardlinked private=1 seeded torrents
  echo "[soak:${tgt}] Pre-loading ${N_TORRENTS} hardlinked seed torrents..."
  docker compose -p "${ACTIVE_PROJECT}" -f "${COMPOSE_FILE}" --profile "${tgt}" exec -T tracker_oracle \
    python3 - "${tgt}" "${mcp_token}" "${N_TORRENTS}" <<'PY'
import base64
import concurrent.futures
import json
import sys
import time
import urllib.request
from pathlib import Path

tgt, mcp_token, n_str = sys.argv[1:4]
n_torrents = int(n_str)
torrents = sorted(Path("/torrents").glob("soak_*.torrent"))[:n_torrents]

def add_monarr(tp: Path) -> None:
    b64 = base64.b64encode(tp.read_bytes()).decode("ascii")
    payload = json.dumps({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "monarr_transfer_add",
            "arguments": {"torrent_base64": b64, "paused": False},
        },
    }).encode("utf-8")
    last_err = None
    for attempt in range(3):
        try:
            req = urllib.request.Request(
                "http://monarr-bt:8790/mcp",
                data=payload,
                headers={"Content-Type": "application/json", "Authorization": f"Bearer {mcp_token}"},
                method="POST",
            )
            with urllib.request.urlopen(req, timeout=20) as resp:
                res = json.loads(resp.read().decode("utf-8"))
            if "error" in res or res.get("result", {}).get("isError"):
                raise RuntimeError(f"add failed for {tp.name}: {res}")
            return
        except Exception as exc:
            last_err = exc
            time.sleep(0.2 * (attempt + 1))
    raise RuntimeError(f"add failed for {tp.name} after retries: {last_err}")

def add_qbit(tp: Path) -> None:
    raw = tp.read_bytes()
    boundary = "----MonarrSoakSeedBoundary"
    body = (
        f"--{boundary}\r\n"
        f'Content-Disposition: form-data; name="torrents"; filename="{tp.name}"\r\n'
        "Content-Type: application/x-bittorrent\r\n\r\n"
    ).encode("utf-8") + raw + f"\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"savepath\"\r\n\r\n/downloads\r\n--{boundary}--\r\n".encode("utf-8")
    last_err = None
    for attempt in range(3):
        try:
            req = urllib.request.Request(
                "http://qbittorrent:8080/api/v2/torrents/add",
                data=body,
                headers={"Content-Type": f"multipart/form-data; boundary={boundary}"},
                method="POST",
            )
            with urllib.request.urlopen(req, timeout=20) as resp:
                if resp.status == 200:
                    return
                last_err = f"HTTP {resp.status}"
        except Exception as exc:
            last_err = exc
        time.sleep(0.2 * (attempt + 1))
    raise RuntimeError(f"qBit add failed for {tp.name} after retries: {last_err}")

fn = add_monarr if tgt == "monarr" else add_qbit
with concurrent.futures.ThreadPoolExecutor(max_workers=8) as ex:
    list(ex.map(fn, torrents))

deadline = time.time() + max(90, n_torrents // 10)
while time.time() < deadline:
    if tgt == "monarr":
        req = urllib.request.Request(
            "http://monarr-bt:8790/metrics",
            headers={"Authorization": f"Bearer {mcp_token}"},
        )
        with urllib.request.urlopen(req, timeout=5) as r:
            txt = r.read().decode("utf-8")
        seeding = 0
        for line in txt.splitlines():
            if line.startswith("monarr_bt_seeding_torrents "):
                seeding = int(float(line.split()[1]))
        if seeding >= n_torrents:
            break
    else:
        with urllib.request.urlopen("http://qbittorrent:8080/api/v2/torrents/info", timeout=10) as r:
            items = json.loads(r.read().decode("utf-8"))
        seeding = sum(1 for t in items if float(t.get("progress", 0)) >= 1.0)
        if seeding >= n_torrents:
            break
    time.sleep(2)
else:
    raise RuntimeError(f"timed out waiting for {n_torrents} torrents to reach seeding on {tgt}")

print(f"All {n_torrents} hardlinked seed torrents verified & seeding on {tgt}.")
PY

  # Launch watchdog in background
  local nas_flag=()
  if [[ "${NAS_SAFE}" -eq 1 ]]; then
    nas_flag+=(--nas-safe)
  fi
  "${SOAK_PYTHON}" "${WATCHDOG_PY}" \
    --project "${ACTIVE_PROJECT}" \
    --compose-file "${COMPOSE_FILE}" \
    --soak-dir "${SOAK_DIR}" \
    --target "${tgt}" \
    --duration-secs "${DURATION_SECS}" \
    --interval-secs "${INTERVAL_SECS}" \
    --mcp-token "${mcp_token}" \
    --chaos-marker "${chaos_marker}" \
    --pcap-prefix "${pcap_prefix}" \
    --verdict "${verdict_file}" \
    "${nas_flag[@]}" &
  WATCHDOG_PID=$!

  # Workload & chaos loop running alongside watchdog
  local start_s now_s next_chaos_s chaos_step cycle_idx
  start_s="$(date +%s)"
  next_chaos_s=$(( start_s + CHAOS_INTERVAL_SECS ))
  chaos_step=0
  cycle_idx=0

  while kill -0 "${WATCHDOG_PID}" 2>/dev/null; do
    now_s="$(date +%s)"
    if [[ $(( now_s - start_s )) -ge $(( DURATION_SECS - 10 )) ]]; then
      sleep 2
      continue
    fi
    cycle_idx=$(( cycle_idx + 1 ))

    # Run seeder read churn + leech churn cycle
    docker compose -p "${ACTIVE_PROJECT}" -f "${COMPOSE_FILE}" --profile "${tgt}" exec -T tracker_oracle \
      python3 - "${tgt}" "${mcp_token}" "${N_TORRENTS}" "${cycle_idx}" <<'PY' || true
import base64
import hashlib
import json
import random
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

tgt, mcp_token, n_str, cyc_str = sys.argv[1:5]
n_torrents = int(n_str)
cyc = int(cyc_str)
rng = random.Random(cyc)

def bencode(v):
    if isinstance(v, int):
        return f"i{v}e".encode("ascii")
    if isinstance(v, bytes):
        return f"{len(v)}:".encode("ascii") + v
    if isinstance(v, str):
        b = v.encode("utf-8")
        return f"{len(b)}:".encode("ascii") + b
    if isinstance(v, list):
        return b"l" + b"".join(bencode(x) for x in v) + b"e"
    if isinstance(v, dict):
        items = sorted(((k if isinstance(k, bytes) else k.encode("utf-8")), val) for k, val in v.items())
        return b"d" + b"".join(bencode(k) + bencode(val) for k, val in items) + b"e"
    raise TypeError(type(v))

def tr_rpc(payload: dict) -> dict:
    raw = json.dumps(payload).encode("utf-8")
    sid = ""
    for _ in range(3):
        req = urllib.request.Request(
            "http://swarm_peer:9091/transmission/rpc",
            data=raw,
            headers={"Content-Type": "application/json", "X-Transmission-Session-Id": sid},
            method="POST",
        )
        try:
            with urllib.request.urlopen(req, timeout=10) as resp:
                return json.loads(resp.read().decode("utf-8"))
        except urllib.error.HTTPError as e:
            if e.code == 409:
                sid = e.headers.get("X-Transmission-Session-Id", "")
                continue
            raise
    raise RuntimeError("swarm_peer RPC failed")

def mcp_call(tool_name: str, arguments: dict) -> dict:
    payload = json.dumps({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": tool_name, "arguments": arguments},
    }).encode("utf-8")
    req = urllib.request.Request(
        "http://monarr-bt:8790/mcp",
        data=payload,
        headers={"Content-Type": "application/json", "Authorization": f"Bearer {mcp_token}"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=15) as resp:
        return json.loads(resp.read().decode("utf-8"))

# A) Seeder read churn: swarm_peer downloads 2 random seeded torrents from target, then deletes local data.
sample_indices = rng.sample(range(n_torrents), min(2, n_torrents))
for idx in sample_indices:
    tp = Path(f"/torrents/soak_{idx:04d}.torrent")
    if not tp.is_file():
        continue
    t_b64 = base64.b64encode(tp.read_bytes()).decode("ascii")
    added = tr_rpc({"method": "torrent-add", "arguments": {"metainfo": t_b64, "download-dir": "/downloads"}})
    tid = added.get("arguments", {}).get("torrent-added", {}).get("id") or added.get("arguments", {}).get("torrent-duplicate", {}).get("id")
    if tid is not None:
        dl_end = time.time() + 25
        while time.time() < dl_end:
            st = tr_rpc({"method": "torrent-get", "arguments": {"ids": [tid], "fields": ["percentDone"]}})
            ts = st.get("arguments", {}).get("torrents", [])
            if ts and float(ts[0].get("percentDone", 0)) >= 1.0:
                break
            time.sleep(1)
        tr_rpc({"method": "torrent-remove", "arguments": {"ids": [tid], "delete-local-data": True}})
PY

    # B) Leech churn (driven from host so payload goes into tr-downloads cleanly)
    "${SOAK_PYTHON}" - "${SOAK_DIR}" "${ACTIVE_PROJECT}" "${COMPOSE_FILE}" "${tgt}" "${mcp_token}" "${cycle_idx}" <<'PY' || true
import base64
import hashlib
import json
import subprocess
import sys
from pathlib import Path

soak_dir = Path(sys.argv[1])
project, compose_file, tgt, mcp_token, cyc = sys.argv[2:7]
rel_name = f"Monarr.Churn.{tgt}.{cyc}"
payload = hashlib.sha256(f"churn-{tgt}-{cyc}".encode()).digest() * 2048  # 64 KiB
tr_rel = soak_dir / "tr-downloads" / rel_name
tr_rel.mkdir(parents=True, exist_ok=True)
(tr_rel / "data.bin").write_bytes(payload)

def bencode(v):
    if isinstance(v, int):
        return f"i{v}e".encode("ascii")
    if isinstance(v, bytes):
        return f"{len(v)}:".encode("ascii") + v
    if isinstance(v, str):
        b = v.encode("utf-8")
        return f"{len(b)}:".encode("ascii") + b
    if isinstance(v, list):
        return b"l" + b"".join(bencode(x) for x in v) + b"e"
    if isinstance(v, dict):
        items = sorted(((k if isinstance(k, bytes) else k.encode("utf-8")), val) for k, val in v.items())
        return b"d" + b"".join(bencode(k) + bencode(val) for k, val in items) + b"e"
    raise TypeError(type(v))

piece_len = 16384
pieces = b"".join(hashlib.sha1(payload[i : i + piece_len]).digest() for i in range(0, len(payload), piece_len))
info = {
    b"name": rel_name.encode("utf-8"),
    b"piece length": piece_len,
    b"pieces": pieces,
    b"private": 1,
    b"files": [{b"length": len(payload), b"path": [b"data.bin"]}],
}
t_bytes = bencode({b"announce": b"http://tracker_oracle:6969/announce", b"info": info})
t_path = soak_dir / "torrents" / f"churn_{tgt}_{cyc}.torrent"
t_path.write_bytes(t_bytes)
ih = hashlib.sha1(bencode(info)).hexdigest()
t_b64 = base64.b64encode(t_bytes).decode("ascii")

driver = r"""
import base64, json, sys, time, urllib.error, urllib.parse, urllib.request
tgt, mcp_token, ih, t_b64 = sys.argv[1:5]

def tr_rpc(payload):
    raw = json.dumps(payload).encode("utf-8")
    sid = ""
    for _ in range(3):
        req = urllib.request.Request("http://swarm_peer:9091/transmission/rpc", data=raw,
            headers={"Content-Type": "application/json", "X-Transmission-Session-Id": sid}, method="POST")
        try:
            with urllib.request.urlopen(req, timeout=10) as r:
                return json.loads(r.read().decode("utf-8"))
        except urllib.error.HTTPError as e:
            if e.code == 409:
                sid = e.headers.get("X-Transmission-Session-Id", "")
                continue
            raise

def mcp_call(name, args):
    req = urllib.request.Request("http://monarr-bt:8790/mcp",
        data=json.dumps({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}}).encode(),
        headers={"Content-Type":"application/json","Authorization":f"Bearer {mcp_token}"}, method="POST")
    with urllib.request.urlopen(req, timeout=15) as r:
        return json.loads(r.read().decode("utf-8"))

added = tr_rpc({"method": "torrent-add", "arguments": {"metainfo": t_b64, "download-dir": "/downloads"}})
tid = added.get("arguments", {}).get("torrent-added", {}).get("id")
if tgt == "monarr":
    mcp_call("monarr_transfer_add", {"torrent_base64": t_b64, "paused": False})
    end = time.time() + 25
    while time.time() < end:
        res = mcp_call("monarr_transfers_list", {"q": ih})
        ts = res.get("result", {}).get("structuredContent", {}).get("transfers", [])
        if any(t.get("info_hash", "").lower() == ih and float(t.get("progress", 0)) >= 1.0 for t in ts):
            break
        time.sleep(1)
    prev = mcp_call("monarr_transfer_control", {"info_hash": ih, "action": "remove", "delete_policy": "safe_hardlink"})
    tok = prev.get("result", {}).get("structuredContent", {}).get("confirm_token")
    if tok:
        mcp_call("monarr_transfer_control", {"info_hash": ih, "action": "remove", "delete_policy": "safe_hardlink", "confirm_token": tok})
else:
    raw_t = base64.b64decode(t_b64)
    bd = "----ChurnBoundary"
    body = (f"--{bd}\r\nContent-Disposition: form-data; name=\"torrents\"; filename=\"c.torrent\"\r\nContent-Type: application/x-bittorrent\r\n\r\n").encode() + raw_t + f"\r\n--{bd}\r\nContent-Disposition: form-data; name=\"savepath\"\r\n\r\n/downloads\r\n--{bd}--\r\n".encode()
    urllib.request.urlopen(urllib.request.Request("http://qbittorrent:8080/api/v2/torrents/add", data=body, headers={"Content-Type": f"multipart/form-data; boundary={bd}"}, method="POST"), timeout=10).read()
    end = time.time() + 25
    while time.time() < end:
        items = json.loads(urllib.request.urlopen("http://qbittorrent:8080/api/v2/torrents/info", timeout=5).read())
        if any(t.get("hash", "").lower() == ih and float(t.get("progress", 0)) >= 1.0 for t in items):
            break
        time.sleep(1)
    urllib.request.urlopen(urllib.request.Request("http://qbittorrent:8080/api/v2/torrents/delete", data=urllib.parse.urlencode({"hashes": ih, "deleteFiles": "true"}).encode(), headers={"Content-Type": "application/x-www-form-urlencoded"}, method="POST"), timeout=10).read()

if tid is not None:
    tr_rpc({"method": "torrent-remove", "arguments": {"ids": [tid], "delete-local-data": True}})
"""
subprocess.run(
    ["docker", "compose", "-p", project, "-f", compose_file, "--profile", tgt, "exec", "-T", "tracker_oracle", "python3", "-", tgt, mcp_token, ih, t_b64],
    input=driver,
    text=True,
    capture_output=True,
    timeout=45,
)
t_path.unlink(missing_ok=True)
PY

    # C) Periodic chaos pulses (SIGTERM restart -> 503 tracker outage -> hardlink CoW drill)
    now_s="$(date +%s)"
    if [[ "${now_s}" -ge "${next_chaos_s}" && $(( now_s - start_s )) -lt $(( DURATION_SECS - OUTAGE_SECS - 15 )) ]]; then
      next_chaos_s=$(( now_s + CHAOS_INTERVAL_SECS ))
      case $(( chaos_step % 3 )) in
        0)
          echo "[soak:${tgt}] Chaos pulse #${chaos_step}: graceful SIGTERM restart..."
          printf '{"mode":"restart"}\n' > "${chaos_marker}"
          docker compose -p "${ACTIVE_PROJECT}" -f "${COMPOSE_FILE}" --profile "${tgt}" stop -t 15 "${target_service}"
          cid="$(docker compose -p "${ACTIVE_PROJECT}" -f "${COMPOSE_FILE}" --profile "${tgt}" ps -a -q "${target_service}")"
          ex_oom="$(docker inspect -f '{{.State.ExitCode}} {{.State.OOMKilled}}' "${cid}")"
          if [[ "${ex_oom}" != "0 false" ]]; then
            echo "ERROR: ${target_service} chaos restart exited '${ex_oom}'" >&2
            exit 1
          fi
          docker compose -p "${ACTIVE_PROJECT}" -f "${COMPOSE_FILE}" --profile "${tgt}" start "${target_service}"
          sleep 3
          rm -f "${chaos_marker}"
          ;;
        1)
          echo "[soak:${tgt}] Chaos pulse #${chaos_step}: ${OUTAGE_SECS}s HTTP 503 tracker outage..."
          printf '{"mode":"outage"}\n' > "${chaos_marker}"
          docker compose -p "${ACTIVE_PROJECT}" -f "${COMPOSE_FILE}" --profile "${tgt}" exec -T tracker_oracle \
            python3 -c "import urllib.request; urllib.request.urlopen(urllib.request.Request('http://127.0.0.1:6969/admin/outage?secs=${OUTAGE_SECS}', method='POST')).read()"
          sleep $(( OUTAGE_SECS + 3 ))
          rm -f "${chaos_marker}"
          ;;
        2)
          if [[ "${tgt}" == "monarr" ]]; then
            echo "[soak:${tgt}] Chaos pulse #${chaos_step}: Hardlink CoW drill against golden_hardlinks/cow_canary.bin..."
            "${SOAK_PYTHON}" - "${SOAK_DIR}" "${ACTIVE_PROJECT}" "${COMPOSE_FILE}" "${mcp_token}" "${chaos_step}" <<'PY'
import base64
import hashlib
import json
import os
import subprocess
import sys
import time
from pathlib import Path

soak_dir = Path(sys.argv[1])
project, compose_file, mcp_token, step = sys.argv[2:6]
canary = soak_dir / "golden_hardlinks" / "cow_canary.bin"
canary_ino_before = canary.stat().st_ino
canary_sha_before = hashlib.sha256(canary.read_bytes()).hexdigest()

rel_name = f"Monarr.CoW.Drill.{step}"
true_bytes = b"\xa5" * 32768
true_sha = hashlib.sha256(true_bytes).hexdigest()

# Seed true bytes on swarm_peer; hardlink stale 0x00 canary into monarr-data so monarr-bt must CoW overwrite!
tr_dir = soak_dir / "tr-downloads" / rel_name
tr_dir.mkdir(parents=True, exist_ok=True)
(tr_dir / "payload.bin").write_bytes(true_bytes)

mn_dir = soak_dir / "monarr-data" / rel_name
mn_dir.mkdir(parents=True, exist_ok=True)
mn_file = mn_dir / "payload.bin"
if mn_file.exists():
    mn_file.unlink()
os.link(canary, mn_file)

def bencode(v):
    if isinstance(v, int):
        return f"i{v}e".encode("ascii")
    if isinstance(v, bytes):
        return f"{len(v)}:".encode("ascii") + v
    if isinstance(v, str):
        b = v.encode("utf-8")
        return f"{len(b)}:".encode("ascii") + b
    if isinstance(v, list):
        return b"l" + b"".join(bencode(x) for x in v) + b"e"
    if isinstance(v, dict):
        items = sorted(((k if isinstance(k, bytes) else k.encode("utf-8")), val) for k, val in v.items())
        return b"d" + b"".join(bencode(k) + bencode(val) for k, val in items) + b"e"
    raise TypeError(type(v))

piece_len = 16384
pieces = b"".join(hashlib.sha1(true_bytes[i : i + piece_len]).digest() for i in range(0, len(true_bytes), piece_len))
info = {
    b"name": rel_name.encode("utf-8"),
    b"piece length": piece_len,
    b"pieces": pieces,
    b"private": 1,
    b"files": [{b"length": len(true_bytes), b"path": [b"payload.bin"]}],
}
t_bytes = bencode({b"announce": b"http://tracker_oracle:6969/announce", b"info": info})
t_path = soak_dir / "torrents" / f"cow_drill_{step}.torrent"
t_path.write_bytes(t_bytes)
ih = hashlib.sha1(bencode(info)).hexdigest()
t_b64 = base64.b64encode(t_bytes).decode("ascii")

driver_add = r"""
import json, sys, time, urllib.error, urllib.request
mcp_token, ih, t_b64 = sys.argv[1:4]
def tr_rpc(payload):
    raw = json.dumps(payload).encode("utf-8")
    sid = ""
    for _ in range(3):
        req = urllib.request.Request("http://swarm_peer:9091/transmission/rpc", data=raw,
            headers={"Content-Type": "application/json", "X-Transmission-Session-Id": sid}, method="POST")
        try:
            with urllib.request.urlopen(req, timeout=10) as r:
                return json.loads(r.read().decode("utf-8"))
        except urllib.error.HTTPError as e:
            if e.code == 409:
                sid = e.headers.get("X-Transmission-Session-Id", "")
                continue
            raise
def mcp_call(name, args):
    req = urllib.request.Request("http://monarr-bt:8790/mcp",
        data=json.dumps({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}}).encode(),
        headers={"Content-Type":"application/json","Authorization":f"Bearer {mcp_token}"}, method="POST")
    with urllib.request.urlopen(req, timeout=15) as r:
        return json.loads(r.read().decode("utf-8"))
added = tr_rpc({"method": "torrent-add", "arguments": {"metainfo": t_b64, "download-dir": "/downloads"}})
tid = added.get("arguments", {}).get("torrent-added", {}).get("id")
mcp_call("monarr_transfer_add", {"torrent_base64": t_b64, "paused": False})
end = time.time() + 30
while time.time() < end:
    res = mcp_call("monarr_transfers_list", {"q": ih})
    ts = res.get("result", {}).get("structuredContent", {}).get("transfers", [])
    if any(t.get("info_hash", "").lower() == ih and float(t.get("progress", 0)) >= 1.0 for t in ts):
        break
    time.sleep(1)
else:
    raise RuntimeError("CoW drill download timed out")
print(tid if tid is not None else "")
"""
res_add = subprocess.run(
    ["docker", "compose", "-p", project, "-f", compose_file, "--profile", "monarr", "exec", "-T", "tracker_oracle", "python3", "-", mcp_token, ih, t_b64],
    input=driver_add,
    text=True,
    check=True,
    capture_output=True,
    timeout=45,
)
tid_str = res_add.stdout.strip()

assert canary.stat().st_ino == canary_ino_before, "cow_canary inode mutated!"
assert hashlib.sha256(canary.read_bytes()).hexdigest() == canary_sha_before, "cow_canary bytes corrupted!"
assert mn_file.is_file(), "CoW drill output payload missing before cleanup!"
assert mn_file.stat().st_ino != canary_ino_before, "CoW did not break hardlink inode!"
assert hashlib.sha256(mn_file.read_bytes()).hexdigest() == true_sha, "CoW output payload SHA-256 mismatch!"

driver_cleanup = r"""
import json, sys, urllib.error, urllib.request
mcp_token, ih, tid_str = sys.argv[1:4]
def tr_rpc(payload):
    raw = json.dumps(payload).encode("utf-8")
    sid = ""
    for _ in range(3):
        req = urllib.request.Request("http://swarm_peer:9091/transmission/rpc", data=raw,
            headers={"Content-Type": "application/json", "X-Transmission-Session-Id": sid}, method="POST")
        try:
            with urllib.request.urlopen(req, timeout=10) as r:
                return json.loads(r.read().decode("utf-8"))
        except urllib.error.HTTPError as e:
            if e.code == 409:
                sid = e.headers.get("X-Transmission-Session-Id", "")
                continue
            raise
def mcp_call(name, args):
    req = urllib.request.Request("http://monarr-bt:8790/mcp",
        data=json.dumps({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}}).encode(),
        headers={"Content-Type":"application/json","Authorization":f"Bearer {mcp_token}"}, method="POST")
    with urllib.request.urlopen(req, timeout=15) as r:
        return json.loads(r.read().decode("utf-8"))
prev = mcp_call("monarr_transfer_control", {"info_hash": ih, "action": "remove", "delete_policy": "safe_hardlink"})
tok = prev.get("result", {}).get("structuredContent", {}).get("confirm_token")
if tok:
    mcp_call("monarr_transfer_control", {"info_hash": ih, "action": "remove", "delete_policy": "safe_hardlink", "confirm_token": tok})
if tid_str:
    tr_rpc({"method": "torrent-remove", "arguments": {"ids": [int(tid_str)], "delete-local-data": True}})
"""
subprocess.run(
    ["docker", "compose", "-p", project, "-f", compose_file, "--profile", "monarr", "exec", "-T", "tracker_oracle", "python3", "-", mcp_token, ih, tid_str],
    input=driver_cleanup,
    text=True,
    check=True,
    timeout=30,
)
t_path.unlink(missing_ok=True)
assert canary.stat().st_ino == canary_ino_before, "cow_canary inode mutated after remove!"
assert hashlib.sha256(canary.read_bytes()).hexdigest() == canary_sha_before, "cow_canary bytes corrupted after remove!"
print("Hardlink CoW drill verified: CoW broke inode to new copy while sibling cow_canary.bin inode & SHA-256 stayed intact.")
PY
          fi
          ;;
      esac
      chaos_step=$(( chaos_step + 1 ))
    fi
    sleep 5
  done

  local wd_rc=0
  wait "${WATCHDOG_PID}" || wd_rc=$?
  WATCHDOG_PID=""

  echo "[soak:${tgt}] Graceful shutdown and final PCAP/oracle/hardlink verification..."
  docker compose -p "${ACTIVE_PROJECT}" -f "${COMPOSE_FILE}" --profile "${tgt}" stop -t 15 "${target_service}"
  docker compose -p "${ACTIVE_PROJECT}" -f "${COMPOSE_FILE}" --profile "${tgt}" stop -t 10 "${tcpdump_service}"

  local fin_rc=0
  "${SOAK_PYTHON}" "${WATCHDOG_PY}" \
    --project "${ACTIVE_PROJECT}" \
    --compose-file "${COMPOSE_FILE}" \
    --soak-dir "${SOAK_DIR}" \
    --target "${tgt}" \
    --mcp-token "${mcp_token}" \
    --pcap-prefix "${pcap_prefix}" \
    --verdict "${verdict_file}" \
    --finalize || fin_rc=$?

  docker compose -p "${ACTIVE_PROJECT}" -f "${COMPOSE_FILE}" --profile "${tgt}" down -v --remove-orphans >/dev/null 2>&1 || true
  ACTIVE_PROJECT=""

  if [[ "${wd_rc}" -ne 0 || "${fin_rc}" -ne 0 ]]; then
    return 1
  fi
  return 0
}

SOAK_DIR="$(mktemp -d "${SOAK_BASE_DIR:-${TMPDIR:-/tmp}}/monarr-bt-soak.XXXXXX")"
export SOAK_DIR

generate_golden_hardlinks "${SOAK_DIR}" "${N_TORRENTS}"

if [[ "${TARGET}" == "both" ]]; then
  run_single_target "monarr"
  run_single_target "qbit"
  "${SOAK_PYTHON}" - "${SOAK_DIR}/verdict_monarr.json" "${SOAK_DIR}/verdict_qbit.json" "${SOAK_DIR}/verdict_h2h.json" <<'PY'
import json, sys
from pathlib import Path
vm = json.loads(Path(sys.argv[1]).read_text())
vq = json.loads(Path(sys.argv[2]).read_text())
h2h = {
    "passed": bool(vm.get("passed") and vq.get("passed")),
    "monarr": vm,
    "qbittorrent": vq,
}
Path(sys.argv[3]).write_text(json.dumps(h2h, indent=2) + "\n")
print("=== Symmetric H2H Summary ===")
print(json.dumps(h2h, indent=2))
if not h2h["passed"]:
    raise SystemExit(1)
PY
  if [[ -n "${VERDICT_OUT}" ]]; then
    cp "${SOAK_DIR}/verdict_h2h.json" "${VERDICT_OUT}"
  fi
else
  run_single_target "${TARGET}"
  if [[ -n "${VERDICT_OUT}" ]]; then
    cp "${SOAK_DIR}/verdict_${TARGET}.json" "${VERDICT_OUT}"
  fi
fi

echo "Soak completed cleanly with zero-residue teardown."
