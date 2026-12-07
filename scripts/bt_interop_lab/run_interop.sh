#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
COMPOSE_FILE="${SCRIPT_DIR}/docker-compose.yml"
PROJECT="monarr-bt-interop-$$"

for bin in docker; do
  if ! command -v "${bin}" >/dev/null 2>&1; then
    echo "ERROR: required command '${bin}' not found in PATH" >&2
    exit 1
  fi
done
if ! docker compose version >/dev/null 2>&1; then
  echo "ERROR: 'docker compose' plugin is required" >&2
  exit 1
fi

LAB_UID="$(id -u)"
LAB_GID="$(id -g)"
export LAB_UID LAB_GID

LAB_DIR="$(mktemp -d "${TMPDIR:-/tmp}/monarr-bt-interop.XXXXXX")"
export LAB_DIR

HOST_PYTHON=""
for py_cand in python3 /opt/bin/python3 /usr/local/bin/python3; do
  if py_path="$(command -v "${py_cand}" 2>/dev/null)" && "${py_path}" -c 'import hashlib, ipaddress, json, pathlib, secrets' >/dev/null 2>&1; then
    HOST_PYTHON="${py_path}"
    break
  fi
done
if [[ -z "${HOST_PYTHON}" ]]; then
  docker image inspect python:3.12-alpine >/dev/null 2>&1 || docker pull -q python:3.12-alpine >/dev/null
fi

run_py() {
  if [[ -n "${HOST_PYTHON}" ]]; then
    "${HOST_PYTHON}" "$@"
  else
    docker run --rm -i -u "${LAB_UID}:${LAB_GID}" -v "${LAB_DIR}:${LAB_DIR}" python:3.12-alpine python3 "$@"
  fi
}

PRESERVE_ON_FAIL="${PRESERVE_ON_FAIL:-1}"

remove_lab_dir() {
  local target="$1"
  if [[ -z "${target}" || ! -d "${target}" ]]; then
    return 0
  fi
  if ! rm -rf "${target}" >/dev/null 2>&1; then
    docker run --rm -v "${target}:/cleanup" alpine:3.21 \
      sh -c 'rm -rf /cleanup/* /cleanup/.[!.]* /cleanup/..?* 2>/dev/null || true' >/dev/null 2>&1 || true
    rm -rf "${target}" >/dev/null 2>&1 || true
  fi
}

cleanup() {
  local rc=$?
  trap - EXIT INT TERM
  if [[ "${rc}" -ne 0 && "${PRESERVE_ON_FAIL}" == "1" ]]; then
    docker compose -p "${PROJECT}" -f "${COMPOSE_FILE}" logs --no-color > "${LAB_DIR}/logs/compose.log" 2>&1 || true
  fi
  docker compose -p "${PROJECT}" -f "${COMPOSE_FILE}" down -v --remove-orphans >/dev/null 2>&1 || true
  if [[ "${rc}" -ne 0 && "${PRESERVE_ON_FAIL}" == "1" ]]; then
    echo "Interop lab failed (exit=${rc}). Preserved logs at: ${LAB_DIR}/logs" >&2
    echo "  - Compose logs     : ${LAB_DIR}/logs/compose.log" >&2
    echo "  - Tracker announces: ${LAB_DIR}/logs/announces.jsonl" >&2
    echo "  - Packet capture   : ${LAB_DIR}/logs/monarr-bt.pcap" >&2
    echo "  - Manifest         : ${LAB_DIR}/logs/manifest.json" >&2
    echo "Cleanup command      : rm -rf '${LAB_DIR}'" >&2
    echo "Replay command       : bash '$0'" >&2
  else
    remove_lab_dir "${LAB_DIR}"
  fi
  exit "${rc}"
}
trap cleanup EXIT INT TERM

mkdir -p \
  "${LAB_DIR}/torrents" \
  "${LAB_DIR}/logs" \
  "${LAB_DIR}/monarr-config/data" \
  "${LAB_DIR}/monarr-config/bt-resume" \
  "${LAB_DIR}/monarr-data" \
  "${LAB_DIR}/qbit-config/qBittorrent" \
  "${LAB_DIR}/qbit-downloads" \
  "${LAB_DIR}/tr-config" \
  "${LAB_DIR}/tr-downloads"

MCP_TOKEN="$(run_py -c 'import secrets; print(secrets.token_hex(32))')"

cat > "${LAB_DIR}/monarr-config/monarr-bt.toml" <<EOF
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
# Isolated lab Docker bridge uses RFC1918 addresses; keep ssrf_mitigation=true in production.
ssrf_mitigation = false
# Plaintext wire framing in lab so PCAP auditor can verify BT handshake + zero BEP-10 bit.
encryption_mode = "disabled"
announce_dual_stack_ip = false
announce_timeout_secs = 10
shutdown_announce_timeout_secs = 3

[mcp]
enable_stdio = true
enable_http = true
http_path = "/mcp"
auth_token = "${MCP_TOKEN}"
read_only = false
require_explicit_confirm_for_destructive = true
fence_untrusted_data = true
toolsets = ["core", "bt", "transfers"]
EOF

cat > "${LAB_DIR}/qbit-config/qBittorrent/qBittorrent.conf" <<'EOF'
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

cat > "${LAB_DIR}/tr-config/settings.json" <<'EOF'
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

# Create multi-file payload seeded by qBittorrent -> downloaded by monarr-bt -> relayed to Transmission,
# and check deterministic SHA-256 parity across all three clients.
RELEASE_NAME="Monarr.Interop.Lab.2026"
mkdir -p "${LAB_DIR}/qbit-downloads/${RELEASE_NAME}/Extras"

run_py - "${LAB_DIR}" "${RELEASE_NAME}" <<'PY'
import hashlib
import json
import sys
from pathlib import Path

lab_dir = Path(sys.argv[1])
rel_name = sys.argv[2]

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

file1 = bytes((i * 31 + 7) % 251 for i in range(65536))
file2 = bytes((i * 17 + 3) % 251 for i in range(49152))

rel_dir = lab_dir / "qbit-downloads" / rel_name
(rel_dir / "Extras").mkdir(parents=True, exist_ok=True)
(rel_dir / "video.mkv").write_bytes(file1)
(rel_dir / "Extras" / "subtitles.srt").write_bytes(file2)

piece_len = 16384
combined = file1 + file2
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
        {b"length": len(file1), b"path": [b"video.mkv"]},
        {b"length": len(file2), b"path": [b"Extras", b"subtitles.srt"]},
    ],
}
torrent_bytes = bencode(
    {
        b"announce": b"http://tracker_oracle:6969/announce",
        b"created by": b"monarr-bt-interop-lab",
        b"info": info,
    }
)
torrent_path = lab_dir / "torrents" / "interop.torrent"
torrent_path.write_bytes(torrent_bytes)

info_hash = hashlib.sha1(bencode(info)).hexdigest()
manifest = {
    "info_hash": info_hash,
    "release_name": rel_name,
    "files": {
        "video.mkv": hashlib.sha256(file1).hexdigest(),
        "Extras/subtitles.srt": hashlib.sha256(file2).hexdigest(),
    },
}
(lab_dir / "logs" / "manifest.json").write_text(json.dumps(manifest, indent=2))
print(f"Prepared interop torrent info_hash={info_hash}")
PY

chmod 0700 "${LAB_DIR}/monarr-config" "${LAB_DIR}/monarr-config/data" "${LAB_DIR}/monarr-config/bt-resume"
chmod 0600 "${LAB_DIR}/monarr-config/monarr-bt.toml"
chmod -R a+rX "${LAB_DIR}/torrents"
chmod 0755 "${LAB_DIR}/logs" "${LAB_DIR}/monarr-data"
chmod 0777 "${LAB_DIR}/qbit-config" "${LAB_DIR}/qbit-downloads" "${LAB_DIR}/tr-config" "${LAB_DIR}/tr-downloads"

echo "[1/5] Starting isolated Docker interop lab (project=${PROJECT})..."
if [[ -n "${MONARR_BT_PREBUILT_IMAGE:-}" ]]; then
  export MONARR_BT_LAB_IMAGE="${MONARR_BT_PREBUILT_IMAGE}"
  echo "Using prebuilt monarr-bt image: ${MONARR_BT_LAB_IMAGE}"
  docker compose -p "${PROJECT}" -f "${COMPOSE_FILE}" build tcpdump
  docker compose -p "${PROJECT}" -f "${COMPOSE_FILE}" up -d --no-build
else
  docker compose -p "${PROJECT}" -f "${COMPOSE_FILE}" up -d --build
fi

echo "[2/5] Waiting for per-service readiness and active PCAP capture..."
docker compose -p "${PROJECT}" -f "${COMPOSE_FILE}" exec -T tracker_oracle python3 - <<'PY'
import json
import time
import urllib.error
import urllib.request

checks = [
    ("monarr-bt", "http://monarr-bt:8790/healthz", (200,)),
    ("qbittorrent", "http://qbittorrent:8080/api/v2/app/version", (200,)),
    ("transmission", "http://transmission:9091/transmission/rpc", (200, 409)),
]
for name, url, expected_codes in checks:
    deadline = time.time() + 90
    last_err = ""
    while time.time() < deadline:
        try:
            with urllib.request.urlopen(url, timeout=3) as resp:
                body = resp.read()
                if resp.status in expected_codes:
                    if name == "monarr-bt":
                        data = json.loads(body.decode("utf-8"))
                        if data.get("status") != "ok" or data.get("public_discovery_compiled") is not False:
                            last_err = f"unexpected /healthz payload: {data}"
                            time.sleep(1)
                            continue
                    break
                last_err = f"HTTP {resp.status}"
        except urllib.error.HTTPError as e:
            if e.code in expected_codes:
                break
            last_err = f"HTTP {e.code}"
        except Exception as e:
            last_err = str(e)
        time.sleep(1)
    else:
        raise RuntimeError(f"timed out waiting for {name} ({url}): {last_err}")
print("All interop clients passed per-service readiness checks.")
PY

pcap_deadline=$(( $(date +%s) + 15 ))
pcap_size=0
while [[ $(date +%s) -lt ${pcap_deadline} ]]; do
  if [[ -f "${LAB_DIR}/logs/monarr-bt.pcap" ]]; then
    pcap_size=$(wc -c < "${LAB_DIR}/logs/monarr-bt.pcap" | tr -d '[:space:]')
    if [[ "${pcap_size}" -ge 24 ]]; then
      echo "PCAP capture initialized (${pcap_size} bytes header written before torrent admission)."
      break
    fi
  fi
  sleep 0.5
done
if [[ "${pcap_size}" -lt 24 ]]; then
  echo "ERROR: tcpdump failed to initialize >= 24-byte PCAP header at ${LAB_DIR}/logs/monarr-bt.pcap" >&2
  exit 1
fi

echo "[3/5] Seeding from qBittorrent -> downloading with monarr-bt -> pausing qBit -> relaying to Transmission..."
docker compose -p "${PROJECT}" -f "${COMPOSE_FILE}" exec -T tracker_oracle python3 - "${MCP_TOKEN}" <<'PY'
import base64
import json
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

mcp_token = sys.argv[1]
manifest = json.loads(Path("/logs/manifest.json").read_text())
info_hash = manifest["info_hash"]
torrent_bytes = Path("/torrents/interop.torrent").read_bytes()
torrent_b64 = base64.b64encode(torrent_bytes).decode("ascii")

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
        headers={
            "Content-Type": "application/json",
            "Authorization": f"Bearer {mcp_token}",
        },
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=15) as resp:
        return json.loads(resp.read().decode("utf-8"))

def authed_get(url: str) -> tuple[int, str]:
    req = urllib.request.Request(url, headers={"Authorization": f"Bearer {mcp_token}"})
    with urllib.request.urlopen(req, timeout=10) as resp:
        return resp.status, resp.read().decode("utf-8")

def qbit_post_with_v5_fallback(primary: str, fallback: str, form: dict[str, str]) -> None:
    data = urllib.parse.urlencode(form).encode("utf-8")
    for path in (primary, fallback):
        req = urllib.request.Request(
            f"http://qbittorrent:8080{path}",
            data=data,
            headers={"Content-Type": "application/x-www-form-urlencoded"},
            method="POST",
        )
        try:
            with urllib.request.urlopen(req, timeout=10) as resp:
                if resp.status == 200:
                    return
        except urllib.error.HTTPError as e:
            if e.code == 404 and path == primary:
                continue
            raise
    raise RuntimeError(f"both {primary} and {fallback} failed")

# 1. Add torrent to qBittorrent (already has files in /downloads -> starts seeding).
boundary = "----MonarrInteropBoundary"
body = (
    f"--{boundary}\r\n"
    'Content-Disposition: form-data; name="torrents"; filename="interop.torrent"\r\n'
    "Content-Type: application/x-bittorrent\r\n\r\n"
).encode("utf-8") + torrent_bytes + f"\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"savepath\"\r\n\r\n/downloads\r\n--{boundary}--\r\n".encode("utf-8")
req_qb = urllib.request.Request(
    "http://qbittorrent:8080/api/v2/torrents/add",
    data=body,
    headers={"Content-Type": f"multipart/form-data; boundary={boundary}"},
    method="POST",
)
with urllib.request.urlopen(req_qb, timeout=10) as resp:
    if resp.status != 200:
        raise RuntimeError(f"qBittorrent /torrents/add returned HTTP {resp.status}")

qbit_deadline = time.time() + 45
while time.time() < qbit_deadline:
    with urllib.request.urlopen("http://qbittorrent:8080/api/v2/torrents/info", timeout=5) as r:
        items = json.loads(r.read().decode("utf-8"))
    if any(t.get("hash", "").lower() == info_hash and float(t.get("progress", 0)) >= 1.0 for t in items):
        break
    time.sleep(1)
else:
    raise RuntimeError("qBittorrent failed to verify seeded payload within 45s")

# Wait for qBittorrent's started announce to register in tracker_oracle before adding to monarr-bt,
# preventing monarr-bt's initial announce from racing ahead of the sole seeder.
qb_announce_deadline = time.time() + 30
while time.time() < qb_announce_deadline:
    with urllib.request.urlopen("http://127.0.0.1:6969/verify", timeout=5) as r:
        verify_data = json.loads(r.read().decode("utf-8"))
    sessions = verify_data.get("sessions", {}).values()
    if any(
        str(s.get("peer_id", "")).startswith("-qB")
        and int(s.get("started_count", 0)) >= 1
        and s.get("active") is True
        for s in sessions
    ):
        break
    time.sleep(0.5)
else:
    raise RuntimeError("tracker_oracle did not observe active qBittorrent started announce within 30s")

# 2. Add torrent to monarr-bt via MCP monarr_transfer_add and wait for 100% completion.
res_add = mcp_call("monarr_transfer_add", {
    "torrent_base64": torrent_b64,
    "paused": False,
})
if "error" in res_add or res_add.get("result", {}).get("isError"):
    raise RuntimeError(f"monarr_transfer_add failed: {res_add}")

monarr_deadline = time.time() + 60
while time.time() < monarr_deadline:
    listed = mcp_call("monarr_transfers_list", {"q": info_hash})
    if "error" in listed or listed.get("result", {}).get("isError"):
        raise RuntimeError(f"monarr_transfers_list failed: {listed}")
    sc = listed.get("result", {}).get("structuredContent", {})
    transfers = sc.get("transfers", [])
    if any(
        t.get("info_hash", "").lower() == info_hash
        and (
            str(t.get("state", "")).lower() == "seeding"
            or float(t.get("progress", 0.0)) >= 1.0
        )
        for t in transfers
    ):
        break
    time.sleep(1)
else:
    raise RuntimeError("monarr-bt failed to complete download from qBittorrent within 60s")

# Verify doctor, metrics, and MCP telemetry compliance on live monarr-bt.
doc_code, doc_raw = authed_get("http://monarr-bt:8790/api/v1/doctor")
doc_json = json.loads(doc_raw)
if doc_code != 200 or doc_json.get("ok") is not True:
    raise RuntimeError(f"/api/v1/doctor check failed: {doc_json}")

met_code, met_raw = authed_get("http://monarr-bt:8790/metrics")
if met_code != 200 or "monarr_bt_public_discovery_compiled 0" not in met_raw:
    raise RuntimeError("monarr_bt_public_discovery_compiled 0 missing in /metrics")

telem_res = mcp_call("monarr_bt_telemetry", {})
if "error" in telem_res or telem_res.get("result", {}).get("isError"):
    raise RuntimeError(f"monarr_bt_telemetry failed: {telem_res}")
telem_sc = telem_res.get("result", {}).get("structuredContent", {})
if telem_sc.get("compliance_audit", {}).get("overall_compliant") is not True:
    raise RuntimeError(f"compliance_audit.overall_compliant is not true: {telem_sc.get('compliance_audit')}")

# 3. Pause qBittorrent BEFORE adding to Transmission so Transmission MUST pull from monarr-bt.
qbit_post_with_v5_fallback("/api/v2/torrents/pause", "/api/v2/torrents/stop", {"hashes": info_hash})
pause_deadline = time.time() + 20
while time.time() < pause_deadline:
    with urllib.request.urlopen("http://qbittorrent:8080/api/v2/torrents/info", timeout=5) as r:
        items = json.loads(r.read().decode("utf-8"))
    if any(
        t.get("hash", "").lower() == info_hash
        and str(t.get("state", "")) in ("pausedUP", "stoppedUP", "pausedDL", "stoppedDL")
        for t in items
    ):
        break
    time.sleep(0.5)
else:
    raise RuntimeError("qBittorrent failed to transition to paused/stopped state before Transmission relay")

# Ensure monarr-bt has recorded completed & active seeding on tracker_oracle (and give qBit up to 10s
# to send event=stopped so Transmission receives only monarr-bt's peer entry).
mn_announce_deadline = time.time() + 15
qb_stop_grace_deadline = time.time() + 10
while time.time() < mn_announce_deadline:
    with urllib.request.urlopen("http://127.0.0.1:6969/verify", timeout=5) as r:
        verify_data = json.loads(r.read().decode("utf-8"))
    sessions = list(verify_data.get("sessions", {}).values())
    mn_seeding = any(
        str(s.get("peer_id", "")).startswith("-MN")
        and int(s.get("completed_count", 0)) >= 1
        and s.get("active") is True
        for s in sessions
    )
    qb_all_stopped = not any(
        str(s.get("peer_id", "")).startswith("-qB") and s.get("active") is True
        for s in sessions
    )
    if mn_seeding and (qb_all_stopped or time.time() >= qb_stop_grace_deadline):
        break
    time.sleep(0.5)
else:
    raise RuntimeError("tracker_oracle did not observe active completed monarr-bt session within 15s")

# 4. Add torrent to Transmission (must download exclusively from monarr-bt).
def tr_rpc(payload: dict) -> dict:
    raw = json.dumps(payload).encode("utf-8")
    session_id = ""
    for _ in range(3):
        req = urllib.request.Request(
            "http://transmission:9091/transmission/rpc",
            data=raw,
            headers={"Content-Type": "application/json", "X-Transmission-Session-Id": session_id},
            method="POST",
        )
        try:
            with urllib.request.urlopen(req, timeout=10) as resp:
                return json.loads(resp.read().decode("utf-8"))
        except urllib.error.HTTPError as e:
            if e.code == 409:
                session_id = e.headers.get("X-Transmission-Session-Id", "")
                continue
            raise
    raise RuntimeError("Transmission RPC session negotiation failed")

tr_add_res = tr_rpc({"method": "torrent-add", "arguments": {"metainfo": torrent_b64, "download-dir": "/downloads"}})
if tr_add_res.get("result") != "success":
    raise RuntimeError(f"Transmission torrent-add failed: {tr_add_res}")

tr_deadline = time.time() + 60
while time.time() < tr_deadline:
    tr_state = tr_rpc({"method": "torrent-get", "arguments": {"fields": ["hashString", "percentDone", "status"]}})
    torrents = tr_state.get("arguments", {}).get("torrents", [])
    if any(t.get("hashString", "").lower() == info_hash and float(t.get("percentDone", 0)) >= 1.0 for t in torrents):
        break
    time.sleep(1)
else:
    raise RuntimeError("Transmission failed to complete download from monarr-bt within 60s")

telem_after = mcp_call("monarr_bt_telemetry", {})
uploaded_bytes = (
    telem_after.get("result", {})
    .get("structuredContent", {})
    .get("counters", {})
    .get("total_flushed_uploaded_bytes", 0)
)
if int(uploaded_bytes) <= 0:
    raise RuntimeError(f"expected monarr-bt total_flushed_uploaded_bytes > 0 after Transmission relay, got {uploaded_bytes}")

print(f"Three-way interop transfer completed (monarr-bt uploaded {uploaded_bytes} bytes to Transmission).")
PY

echo "[4/5] Verifying graceful shutdown, container exit status, SHA-256 parity, and tracker oracle invariants..."
NET_ANCHOR_CID="$(docker compose -p "${PROJECT}" -f "${COMPOSE_FILE}" ps -q net_anchor)"
if [[ -z "${NET_ANCHOR_CID}" ]]; then
  echo "ERROR: could not find net_anchor container ID for IP inspection" >&2
  exit 1
fi
MONARR_IP="$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "${NET_ANCHOR_CID}" | tr -d '[:space:]')"
if [[ -z "${MONARR_IP}" ]]; then
  echo "ERROR: could not resolve net_anchor/monarr-bt container IP before shutdown" >&2
  exit 1
fi
docker compose -p "${PROJECT}" -f "${COMPOSE_FILE}" stop -t 15 monarr-bt

MONARR_CID="$(docker compose -p "${PROJECT}" -f "${COMPOSE_FILE}" ps -a -q monarr-bt)"
if [[ -z "${MONARR_CID}" ]]; then
  echo "ERROR: could not find monarr-bt container ID for inspection" >&2
  exit 1
fi
MONARR_EXIT_OOM="$(docker inspect -f '{{.State.ExitCode}} {{.State.OOMKilled}}' "${MONARR_CID}")"
if [[ "${MONARR_EXIT_OOM}" != "0 false" ]]; then
  echo "ERROR: monarr-bt container exited uncleanly (ExitCode OOMKilled='${MONARR_EXIT_OOM}')" >&2
  exit 1
fi
echo "monarr-bt container shutdown clean: ExitCode=0 OOMKilled=false."

docker compose -p "${PROJECT}" -f "${COMPOSE_FILE}" stop -t 10 tcpdump

run_py - "${LAB_DIR}" <<'PY'
import hashlib
import json
import sys
from pathlib import Path

lab_dir = Path(sys.argv[1])
manifest = json.loads((lab_dir / "logs" / "manifest.json").read_text())
rel = manifest["release_name"]

for client_dir in ["qbit-downloads", "monarr-data", "tr-downloads"]:
    for rel_path, expected_sha256 in manifest["files"].items():
        fp = lab_dir / client_dir / rel / rel_path
        if not fp.is_file():
            raise SystemExit(f"missing output file {fp}")
        actual = hashlib.sha256(fp.read_bytes()).hexdigest()
        if actual != expected_sha256:
            raise SystemExit(f"SHA-256 mismatch on {fp}: {actual} != {expected_sha256}")

print("SHA-256 parity verified across qBittorrent, monarr-bt, and Transmission.")
PY

docker compose -p "${PROJECT}" -f "${COMPOSE_FILE}" exec -T tracker_oracle python3 - <<'PY'
import json
import urllib.request

with urllib.request.urlopen("http://127.0.0.1:6969/verify", timeout=5) as resp:
    data = json.loads(resp.read().decode("utf-8"))
if not data.get("ok"):
    raise SystemExit(f"tracker_oracle reported violations: {data.get('violations')}")

mn_sessions = [v for v in data.get("sessions", {}).values() if v.get("peer_id", "").startswith("-MN")]
if not mn_sessions:
    raise SystemExit("tracker_oracle recorded zero Monarr (-MN) announce sessions")
for sess in mn_sessions:
    if (
        sess.get("started_count", 0) < 1
        or sess.get("completed_count", 0) != 1
        or sess.get("stopped_count", 0) < 1
        or sess.get("first_event") != "started"
        or sess.get("last_event") != "stopped"
        or sess.get("active") is not False
    ):
        raise SystemExit(f"incomplete/invalid Monarr announce lifecycle: {sess}")
print("Tracker oracle verified: zero violations, Monarr started->completed->stopped confirmed.")
PY

echo "[5/5] Inspecting PCAP (Ethernet/SLL/SLL2, IPv4/IPv6, DNS/SSDP/NAT-PMP/mDNS/WAN/DHT/BEP-10)..."
run_py - "${LAB_DIR}/logs/monarr-bt.pcap" "${MONARR_IP}" <<'PY'
import ipaddress
import struct
import sys
from collections import defaultdict
from pathlib import Path

pcap_path = Path(sys.argv[1])
monarr_ip = sys.argv[2].strip() if len(sys.argv) > 2 else ""
if not pcap_path.is_file() or pcap_path.stat().st_size < 24:
    raise SystemExit(f"missing or empty PCAP at {pcap_path}")

raw = pcap_path.read_bytes()
magic = raw[:4]
if magic in (b"\xd4\xc3\xb2\xa1", b"\x4d\x3c\xb2\xa1"):
    endian = "<"
elif magic in (b"\xa1\xb2\xc3\xd4", b"\xa1\xb2\x3c\x4d"):
    endian = ">"
else:
    raise SystemExit(f"unrecognized PCAP magic: {magic.hex()}")

linktype = struct.unpack(endian + "I", raw[20:24])[0]
if linktype not in (1, 113, 276):
    raise SystemExit(f"unsupported PCAP linktype: {linktype}")

ALLOWED_DNS_HOSTS = {
    "tracker_oracle",
    "qbittorrent",
    "transmission",
    "net_anchor",
    "monarr-bt",
    "localhost",
}

def parse_dns_qname(payload: bytes) -> str | None:
    if len(payload) < 13:
        return None
    idx = 12
    labels = []
    seen = 0
    while idx < len(payload) and seen < 64:
        seen += 1
        length = payload[idx]
        idx += 1
        if length == 0:
            break
        if (length & 0xC0) == 0xC0:
            break
        if idx + length > len(payload):
            break
        labels.append(payload[idx : idx + length].decode("ascii", errors="replace"))
        idx += length
    return ".".join(labels).lower().rstrip(".") if labels else None

def is_allowed_dns_host(qname: str) -> bool:
    if qname in ALLOWED_DNS_HOSTS:
        return True
    if qname.endswith(".bt_lab_isolated") or qname.endswith(".arpa"):
        return True
    first = qname.split(".", 1)[0]
    return first in ALLOWED_DNS_HOSTS and qname.count(".") <= 1

def check_ip_addr(ip_obj: ipaddress.IPv4Address | ipaddress.IPv6Address, role: str, leaks: list[str]) -> None:
    if ip_obj.is_global and not ip_obj.is_multicast:
        leaks.append(f"WAN global {role} IP detected: {ip_obj}")

def parse_l2(pkt: bytes, lt: int) -> tuple[int, int] | None:
    if lt == 1:
        if len(pkt) < 14:
            return None
        off = 12
        ethertype = struct.unpack("!H", pkt[off : off + 2])[0]
        off += 2
        while ethertype in (0x8100, 0x88A8) and len(pkt) >= off + 4:
            ethertype = struct.unpack("!H", pkt[off + 2 : off + 4])[0]
            off += 4
        return ethertype, off
    if lt == 113:  # Linux SLL
        if len(pkt) < 16:
            return None
        ethertype = struct.unpack("!H", pkt[14:16])[0]
        return ethertype, 16
    if lt == 276:  # Linux SLL2
        if len(pkt) < 20:
            return None
        ethertype = struct.unpack("!H", pkt[0:2])[0]
        return ethertype, 20
    return None

def parse_ipv6_l4(pkt: bytes, off: int) -> tuple[int, int, ipaddress.IPv6Address, ipaddress.IPv6Address, int] | None:
    if len(pkt) < off + 40:
        return None
    payload_len = struct.unpack("!H", pkt[off + 4 : off + 6])[0]
    next_hdr = pkt[off + 6]
    src_ip = ipaddress.IPv6Address(pkt[off + 8 : off + 24])
    dst_ip = ipaddress.IPv6Address(pkt[off + 24 : off + 40])
    l4_off = off + 40
    end_off = min(len(pkt), l4_off + payload_len)
    for _ in range(8):
        if next_hdr in (0, 43, 60):
            if l4_off + 2 > end_off:
                return None
            next_hdr = pkt[l4_off]
            hdr_len = (pkt[l4_off + 1] + 1) * 8
            l4_off += hdr_len
        elif next_hdr == 44:
            if l4_off + 8 > end_off:
                return None
            next_hdr = pkt[l4_off]
            l4_off += 8
        else:
            break
    return next_hdr, l4_off, src_ip, dst_ip, end_off

offset = 24
leaks: list[str] = []
packets = 0
tcp_segments: dict[tuple[str, int, str, int], dict[int, bytes]] = defaultdict(dict)

while offset + 16 <= len(raw):
    _ts_sec, _ts_usec, incl_len, _orig_len = struct.unpack(endian + "IIII", raw[offset : offset + 16])
    offset += 16
    if offset + incl_len > len(raw):
        break
    pkt = raw[offset : offset + incl_len]
    offset += incl_len
    packets += 1

    l2 = parse_l2(pkt, linktype)
    if l2 is None:
        continue
    ethertype, l3_off = l2

    if ethertype == 0x0800:
        if len(pkt) < l3_off + 20:
            continue
        ihl = (pkt[l3_off] & 0x0F) * 4
        if ihl < 20 or len(pkt) < l3_off + ihl:
            continue
        total_len = struct.unpack("!H", pkt[l3_off + 2 : l3_off + 4])[0]
        end_off = min(len(pkt), l3_off + total_len) if total_len >= ihl else len(pkt)
        proto = pkt[l3_off + 9]
        src_ip = ipaddress.IPv4Address(pkt[l3_off + 12 : l3_off + 16])
        dst_ip = ipaddress.IPv4Address(pkt[l3_off + 16 : l3_off + 20])
        l4_off = l3_off + ihl
    elif ethertype == 0x86DD:
        parsed_v6 = parse_ipv6_l4(pkt, l3_off)
        if parsed_v6 is None:
            continue
        proto, l4_off, src_ip, dst_ip, end_off = parsed_v6
    else:
        continue

    src_str = str(src_ip)
    dst_str = str(dst_ip)
    involves_monarr = (not monarr_ip) or src_str == monarr_ip or dst_str == monarr_ip
    from_monarr = (not monarr_ip) or src_str == monarr_ip

    if involves_monarr:
        check_ip_addr(src_ip, f"src ({src_str}->{dst_str})", leaks)
        check_ip_addr(dst_ip, f"dst ({src_str}->{dst_str})", leaks)

    if from_monarr and proto == 17 and end_off >= l4_off + 8:
        src_port, dst_port = struct.unpack("!HH", pkt[l4_off : l4_off + 4])
        udp_payload = pkt[l4_off + 8 : end_off]
        flow_tag = f"{src_str}:{src_port}->{dst_str}:{dst_port}"
        if dst_port == 53 or src_port == 53:
            if dst_port == 53:
                qname = parse_dns_qname(udp_payload)
                if qname and not is_allowed_dns_host(qname):
                    leaks.append(f"Unauthorized DNS query for {qname!r} on UDP {flow_tag}")
        if dst_port == 6771 or src_port == 6771 or b"BT-SEARCH" in udp_payload:
            leaks.append(f"LSD packet detected on UDP {flow_tag}")
        if dst_port == 1900 or src_port == 1900:
            leaks.append(f"SSDP packet detected on UDP {flow_tag}")
        if dst_port in (5350, 5351) or src_port in (5350, 5351):
            leaks.append(f"NAT-PMP/PCP packet detected on UDP {flow_tag}")
        if dst_port == 5353 or src_port == 5353:
            leaks.append(f"mDNS packet detected on UDP {flow_tag}")
        if (
            b"find_node" in udp_payload
            or b"get_peers" in udp_payload
            or b"announce_peer" in udp_payload
            or b"sample_infohashes" in udp_payload
            or b"1:y1:q" in udp_payload
            or (udp_payload.startswith(b"d1:") and b"1:t" in udp_payload)
        ):
            leaks.append(f"DHT KRPC packet detected on UDP {flow_tag}")

    elif proto == 6 and end_off >= l4_off + 20:
        src_port, dst_port, seq = struct.unpack("!HHI", pkt[l4_off : l4_off + 8])
        tcp_off = ((pkt[l4_off + 12] >> 4) & 0x0F) * 4
        if tcp_off < 20 or l4_off + tcp_off > end_off:
            continue
        tcp_payload = pkt[l4_off + tcp_off : end_off]
        if tcp_payload:
            flow = (str(src_ip), src_port, str(dst_ip), dst_port)
            existing = tcp_segments[flow].get(seq)
            if existing is None or len(tcp_payload) > len(existing):
                tcp_segments[flow][seq] = tcp_payload

def reassemble_stream(seg_map: dict[int, bytes]) -> bytes:
    if not seg_map:
        return b""
    handshake_seqs = [seq for seq, data in seg_map.items() if data.startswith(b"\x13BitTorrent protocol")]
    base_seq = handshake_seqs[0] if handshake_seqs else min(seg_map)
    ordered = sorted(seg_map.items(), key=lambda item: (item[0] - base_seq) & 0xFFFFFFFF)
    buf = bytearray()
    cur_end = 0
    for seq, data in ordered:
        rel = (seq - base_seq) & 0xFFFFFFFF
        if rel > 64 * 1024 * 1024:
            continue
        if rel < cur_end:
            overlap = cur_end - rel
            if overlap >= len(data):
                continue
            buf.extend(data[overlap:])
            cur_end += len(data) - overlap
        else:
            if rel > cur_end:
                buf.extend(b"\x00" * (rel - cur_end))
                cur_end = rel
            buf.extend(data)
            cur_end += len(data)
    return bytes(buf)

monarr_handshakes = 0
for flow, seg_map in tcp_segments.items():
    stream = reassemble_stream(seg_map)
    if not stream.startswith(b"\x13BitTorrent protocol"):
        continue
    if len(stream) < 68:
        continue
    reserved = stream[20:28]
    peer_id = stream[48:68]
    is_mn = peer_id.startswith(b"-MN")
    if is_mn:
        monarr_handshakes += 1
        if (reserved[5] & 0x10) != 0:
            leaks.append(f"Monarr handshake advertised BEP-10 bit on {flow}: reserved={reserved.hex()}")

    pos = 68
    while pos + 4 <= len(stream):
        msg_len = struct.unpack("!I", stream[pos : pos + 4])[0]
        pos += 4
        if msg_len == 0:
            continue
        if msg_len > 2 * 1024 * 1024 or pos + msg_len > len(stream):
            break
        msg_id = stream[pos]
        if msg_id == 0x14:
            ext_id = stream[pos + 1] if msg_len >= 2 else None
            if ext_id == 0x00:
                leaks.append(f"BEP-10 Extended Handshake (0x14 0x00) frame detected on {flow}")
            else:
                leaks.append(f"BEP-10 Extended message (0x14 {ext_id!r}) detected on {flow}")
        pos += msg_len

if packets == 0:
    raise SystemExit("PCAP captured 0 packets")
if monarr_handshakes == 0:
    raise SystemExit("PCAP observed 0 Monarr (-MN) BitTorrent handshakes on the wire")
if leaks:
    raise SystemExit("Protocol leak(s) detected in PCAP:\n" + "\n".join(leaks))

print(
    f"PCAP clean ({packets} packets, linktype={linktype}, {monarr_handshakes} -MN handshake(s)): "
    "0 DNS/SSDP/NAT-PMP/mDNS/WAN/DHT/PEX/LSD/BEP-10 leaks."
)
PY

echo "Interop lab passed cleanly."
