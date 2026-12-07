#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
COMPOSE_FILE="${SCRIPT_DIR}/docker-compose.yml"

for bin in docker python3; do
  if ! command -v "${bin}" >/dev/null 2>&1; then
    echo "ERROR: required command '${bin}' not found in PATH" >&2
    exit 1
  fi
done
if ! docker compose version >/dev/null 2>&1; then
  echo "ERROR: 'docker compose' plugin is required" >&2
  exit 1
fi

LAB_DIR="$(mktemp -d "${TMPDIR:-/tmp}/monarr-bt-interop.XXXXXX")"
export LAB_DIR

cleanup() {
  local rc=$?
  docker compose -f "${COMPOSE_FILE}" down -v --remove-orphans >/dev/null 2>&1 || true
  rm -rf "${LAB_DIR}"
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

MCP_TOKEN="$(python3 -c 'import secrets; print(secrets.token_hex(32))')"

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
peer_id_prefix = "-MN0100-"
user_agent = "Monarr/0.1.0"
private_tracker_mode = "always_strict"
approved_private_trackers = []
enable_dht_public = false
enable_pex_public = false
enable_lsd_public = false
enable_webseeds_public = false
# Isolated lab Docker bridge uses RFC1918 addresses; keep ssrf_mitigation=true in production.
ssrf_mitigation = false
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
chmod 0600 "${LAB_DIR}/monarr-config/monarr-bt.toml"

cat > "${LAB_DIR}/qbit-config/qBittorrent/qBittorrent.conf" <<'EOF'
[BitTorrent]
Session\DHTEnabled=false
Session\DefaultSavePath=/downloads
Session\LSDEnabled=false
Session\PeXEnabled=false
Session\Port=6882

[Downloads]
SavePath=/downloads

[Preferences]
WebUI\AuthSubnetWhitelist=0.0.0.0/0
WebUI\AuthSubnetWhitelistEnabled=true
WebUI\LocalHostAuth=false
EOF

cat > "${LAB_DIR}/tr-config/settings.json" <<'EOF'
{
  "dht-enabled": false,
  "download-dir": "/downloads",
  "incomplete-dir-enabled": false,
  "lpd-enabled": false,
  "peer-port": 51413,
  "pex-enabled": false,
  "rpc-authentication-required": false,
  "rpc-bind-address": "0.0.0.0",
  "rpc-enabled": true,
  "rpc-port": 9091,
  "rpc-whitelist-enabled": false,
  "utp-enabled": false
}
EOF

# Create multi-file payload seeded by qBittorrent -> downloaded by monarr-bt -> seeded to Transmission,
# and check deterministic SHA-256 parity across all three clients.
RELEASE_NAME="Monarr.Interop.Lab.2026"
mkdir -p "${LAB_DIR}/qbit-downloads/${RELEASE_NAME}/Extras"

python3 - "${LAB_DIR}" "${RELEASE_NAME}" <<'PY'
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

chmod -R a+rX "${LAB_DIR}/torrents"
chmod -R 0777 "${LAB_DIR}/logs" "${LAB_DIR}/monarr-config" "${LAB_DIR}/monarr-data" "${LAB_DIR}/qbit-config" "${LAB_DIR}/qbit-downloads" "${LAB_DIR}/tr-config" "${LAB_DIR}/tr-downloads"

echo "[1/5] Starting isolated Docker interop lab..."
docker compose -f "${COMPOSE_FILE}" up -d --build

echo "[2/5] Waiting for qBittorrent, Transmission, and monarr-bt readiness..."
docker compose -f "${COMPOSE_FILE}" exec -T tracker_oracle python3 - <<'PY'
import time, urllib.request
targets = [
    "http://monarr-bt:8790/healthz",
    "http://qbittorrent:8080/api/v2/app/version",
    "http://transmission:9091/transmission/rpc",
]
deadline = time.time() + 90
for url in targets:
    while time.time() < deadline:
        try:
            urllib.request.urlopen(url, timeout=3).read()
            break
        except urllib.error.HTTPError as e:
            if e.code in (200, 401, 403, 409):
                break
        except Exception:
            time.sleep(1)
    else:
        raise RuntimeError(f"timed out waiting for {url}")
print("All interop clients reachable.")
PY

echo "[3/5] Seeding from qBittorrent -> downloading with monarr-bt -> relaying to Transmission..."
docker compose -f "${COMPOSE_FILE}" exec -T tracker_oracle python3 - "${MCP_TOKEN}" <<'PY'
import base64
import json
import sys
import time
import urllib.error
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
urllib.request.urlopen(req_qb, timeout=10).read()

# Wait briefly until qBittorrent reports seeding/complete.
deadline = time.time() + 45
while time.time() < deadline:
    with urllib.request.urlopen("http://qbittorrent:8080/api/v2/torrents/info", timeout=5) as r:
        items = json.loads(r.read().decode("utf-8"))
    if any(t.get("hash", "").lower() == info_hash and t.get("progress", 0) >= 1.0 for t in items):
        break
    time.sleep(1)
else:
    raise RuntimeError("qBittorrent failed to verify seeded payload")

# 2. Add torrent to monarr-bt via MCP monarr_transfer_add and wait for 100% completion.
res_add = mcp_call("monarr_transfer_add", {
    "torrent_base64": torrent_b64,
    "save_path": "/downloads",
    "paused": False,
})
if "error" in res_add:
    raise RuntimeError(f"monarr_transfer_add failed: {res_add}")

while time.time() < deadline + 45:
    listed = mcp_call("monarr_transfers_list", {})
    text = json.dumps(listed)
    if info_hash in text and ('"Seeding"' in text or '"seeding"' in text or '"progress": 1.0' in text or '"progress":1.0' in text):
        break
    time.sleep(1)
else:
    raise RuntimeError("monarr-bt failed to complete download from qBittorrent")

# 3. Add torrent to Transmission (downloads from qBittorrent + monarr-bt swarm).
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

tr_rpc({"method": "torrent-add", "arguments": {"metainfo": torrent_b64, "download-dir": "/downloads"}})
while time.time() < deadline + 75:
    tr_state = tr_rpc({"method": "torrent-get", "arguments": {"fields": ["hashString", "percentDone", "status"]}})
    torrents = tr_state.get("arguments", {}).get("torrents", [])
    if any(t.get("hashString", "").lower() == info_hash and float(t.get("percentDone", 0)) >= 1.0 for t in torrents):
        break
    time.sleep(1)
else:
    raise RuntimeError("Transmission failed to complete download from swarm")

print("Three-way interop transfer completed.")
PY

echo "[4/5] Verifying SHA-256 parity, graceful stopped announce, and tracker oracle invariants..."
docker compose -f "${COMPOSE_FILE}" stop -t 15 monarr-bt
docker compose -f "${COMPOSE_FILE}" stop -t 10 tcpdump

python3 - "${LAB_DIR}" <<'PY'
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

docker compose -f "${COMPOSE_FILE}" exec -T tracker_oracle python3 - <<'PY'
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
    events = sess.get("events", [])
    if "started" not in events or "completed" not in events or "stopped" not in events:
        raise SystemExit(f"incomplete Monarr announce lifecycle: {events}")
print("Tracker oracle verified: zero violations, Monarr started->completed->stopped confirmed.")
PY

echo "[5/5] Inspecting PCAP for zero DHT/PEX/LSD leaks..."
python3 - "${LAB_DIR}/logs/monarr-bt.pcap" <<'PY'
import struct
import sys
from pathlib import Path

pcap_path = Path(sys.argv[1])
if not pcap_path.is_file() or pcap_path.stat().st_size < 24:
    raise SystemExit(f"missing or empty PCAP at {pcap_path}")

raw = pcap_path.read_bytes()
magic = raw[:4]
endian = "<" if magic in (b"\xd4\xc3\xb2\xa1", b"\x4d\x3c\xb2\xa1") else ">"
offset = 24
leaks = []
packets = 0

while offset + 16 <= len(raw):
    _ts_sec, _ts_usec, incl_len, _orig_len = struct.unpack(endian + "IIII", raw[offset : offset + 16])
    offset += 16
    pkt = raw[offset : offset + incl_len]
    offset += incl_len
    packets += 1

    # Check Ethernet + IPv4 packets + payloads for DHT/PEX/LSD signatures.
    if len(pkt) >= 34 and pkt[12:14] == b"\x08\x00":
        ihl = (pkt[14] & 0x0F) * 4
        proto = pkt[23]
        if proto == 17 and len(pkt) >= 14 + ihl + 8:
            src_port, dst_port = struct.unpack("!HH", pkt[14 + ihl : 14 + ihl + 4])
            udp_payload = pkt[14 + ihl + 8 :]
            if dst_port == 6771 or src_port == 6771 or b"BT-SEARCH" in udp_payload:
                leaks.append(f"LSD packet detected on UDP {src_port}->{dst_port}")
            if b"find_node" in udp_payload or b"get_peers" in udp_payload or b"announce_peer" in udp_payload or b"1:y1:q" in udp_payload:
                leaks.append(f"DHT KRPC packet detected on UDP {src_port}->{dst_port}")
        elif proto == 6 and len(pkt) >= 14 + ihl + 20:
            tcp_off = ((pkt[14 + ihl + 12] >> 4) & 0x0F) * 4
            tcp_payload = pkt[14 + ihl + tcp_off :]
            idx = tcp_payload.find(b"\x13BitTorrent protocol")
            if idx != -1 and len(tcp_payload) >= idx + 68:
                reserved = tcp_payload[idx + 20 : idx + 28]
                peer_id = tcp_payload[idx + 48 : idx + 68]
                if peer_id.startswith(b"-MN") and (reserved[5] & 0x10) != 0:
                    leaks.append(f"Monarr handshake advertised BEP-10 bit: reserved={reserved.hex()}")
            if b"ut_pex" in tcp_payload or b"ut_metadata" in tcp_payload:
                leaks.append("BEP-10 ut_pex/ut_metadata payload detected on TCP stream")

if packets == 0:
    raise SystemExit("PCAP captured 0 packets")
if leaks:
    raise SystemExit("Protocol leak(s) detected in PCAP:\n" + "\n".join(leaks))

print(f"PCAP clean ({packets} packets inspected): 0 DHT, 0 PEX, 0 LSD, 0 BEP-10 leaks.")
PY

echo "Interop lab passed cleanly."
