#!/usr/bin/env python3
"""30s soak watchdog, telemetry archiver, NAS memory safeguard, and final verdict evaluator."""

from __future__ import annotations

import argparse
import hashlib
import ipaddress
import json
import os
import re
import signal
import struct
import subprocess
import sys
import time
from collections import defaultdict
from pathlib import Path
from typing import Any


NAS_MIN_MEM_AVAILABLE_BYTES = 1536 * 1024 * 1024  # 1,536 MiB
NAS_SWAP_CHURN_PAGES_PER_SEC = 512.0
MAX_RSS_MIB = 220.0
MAX_FD_DRIFT = 32
MIN_GOODPUT_RATIO = 0.90
MAX_WASTE_PCT = 1.0

ALLOWED_DNS_HOSTS = {
    "tracker_oracle",
    "qbittorrent",
    "swarm_peer",
    "monarr-bt",
    "monarr_anchor",
    "qbit_anchor",
    "localhost",
}


class JsonlTailArchiver:
    """Incrementally archives rotating JSONL files (handling .jsonl -> .jsonl.1 rotation)."""

    def __init__(self, src_path: Path, archive_path: Path) -> None:
        self.src_path = src_path
        self.rotated_path = src_path.with_name(src_path.name + ".1")
        self.archive_path = archive_path
        self.archive_path.parent.mkdir(parents=True, exist_ok=True)
        self.last_inode: int | None = None
        self.last_offset: int = 0
        self.lines_archived: int = 0
        self._partial: bytes = b""

    def _drain_file_tail(
        self, path: Path, start_offset: int, archive_fh: Any
    ) -> tuple[int, list[dict[str, Any]]]:
        size = path.stat().st_size
        if size <= start_offset:
            return start_offset, []
        with path.open("rb") as fh:
            fh.seek(start_offset)
            chunk = fh.read(size - start_offset)
        if not chunk:
            return start_offset, []
        combined = self._partial + chunk
        last_nl = combined.rfind(b"\n")
        if last_nl == -1:
            self._partial = combined
            return start_offset + len(chunk), []
        complete = combined[: last_nl + 1]
        self._partial = combined[last_nl + 1 :]
        archive_fh.write(complete)
        self.lines_archived += complete.count(b"\n")
        records: list[dict[str, Any]] = []
        for line in complete.splitlines():
            line = line.strip()
            if not line:
                continue
            try:
                records.append(json.loads(line.decode("utf-8", errors="replace")))
            except json.JSONDecodeError:
                continue
        return start_offset + len(chunk), records

    def poll(self) -> list[dict[str, Any]]:
        records: list[dict[str, Any]] = []
        if not self.src_path.exists():
            return records
        try:
            st = self.src_path.stat()
        except OSError:
            return records

        with self.archive_path.open("ab") as arch_fh:
            if self.last_inode is not None and (
                st.st_ino != self.last_inode or st.st_size < self.last_offset
            ):
                if self.rotated_path.exists():
                    try:
                        rot_st = self.rotated_path.stat()
                        if rot_st.st_ino == self.last_inode and rot_st.st_size > self.last_offset:
                            _, rot_recs = self._drain_file_tail(
                                self.rotated_path, self.last_offset, arch_fh
                            )
                            records.extend(rot_recs)
                    except OSError:
                        pass
                self._partial = b""
                self.last_offset = 0

            self.last_inode = st.st_ino
            self.last_offset, cur_recs = self._drain_file_tail(
                self.src_path, self.last_offset, arch_fh
            )
            records.extend(cur_recs)
        return records


def read_linux_host_memory() -> dict[str, Any]:
    meminfo_path = Path("/proc/meminfo")
    vmstat_path = Path("/proc/vmstat")
    if not meminfo_path.is_file():
        return {"supported": False}

    values_kb: dict[str, int] = {}
    for line in meminfo_path.read_text(encoding="utf-8", errors="replace").splitlines():
        parts = line.split(":", 1)
        if len(parts) != 2:
            continue
        key = parts[0].strip()
        num_part = parts[1].strip().split()
        if num_part and num_part[0].isdigit():
            values_kb[key] = int(num_part[0])

    pswpin = None
    pswpout = None
    if vmstat_path.is_file():
        for line in vmstat_path.read_text(encoding="utf-8", errors="replace").splitlines():
            if line.startswith("pswpin "):
                pswpin = int(line.split()[1])
            elif line.startswith("pswpout "):
                pswpout = int(line.split()[1])

    mem_avail_bytes = values_kb.get("MemAvailable", 0) * 1024
    mem_total_bytes = values_kb.get("MemTotal", 0) * 1024
    swap_total_bytes = values_kb.get("SwapTotal", 0) * 1024
    swap_free_bytes = values_kb.get("SwapFree", 0) * 1024
    return {
        "supported": True,
        "mem_total_bytes": mem_total_bytes,
        "mem_available_bytes": mem_avail_bytes,
        "mem_available_mib": round(mem_avail_bytes / (1024 * 1024), 1),
        "swap_used_bytes": max(0, swap_total_bytes - swap_free_bytes),
        "pswpin": pswpin,
        "pswpout": pswpout,
    }


def parse_size_to_mib(raw: str) -> float | None:
    m = re.match(r"^\s*([0-9]+(?:\.[0-9]+)?)\s*([KMGTP]?i?B)\s*$", raw, re.IGNORECASE)
    if not m:
        return None
    val = float(m.group(1))
    unit = m.group(2).lower()
    factors = {
        "b": 1 / (1024 * 1024),
        "kb": 1000 / (1024 * 1024),
        "kib": 1 / 1024,
        "mb": (1000**2) / (1024**2),
        "mib": 1.0,
        "gb": (1000**3) / (1024**2),
        "gib": 1024.0,
    }
    return round(val * factors.get(unit, 1.0), 2)


def run_compose(project: str, compose_file: str, args: list[str], stdin_text: str | None = None) -> subprocess.CompletedProcess[str]:
    cmd = ["docker", "compose", "-p", project, "-f", compose_file] + args
    return subprocess.run(
        cmd,
        input=stdin_text,
        text=True,
        capture_output=True,
        timeout=30,
    )


def inspect_target_container(project: str, compose_file: str, service_name: str) -> dict[str, Any]:
    ps = run_compose(project, compose_file, ["ps", "-a", "-q", service_name])
    cid = ps.stdout.strip().splitlines()[0].strip() if ps.stdout.strip() else ""
    if not cid:
        return {"present": False, "cid": ""}

    insp = subprocess.run(
        [
            "docker",
            "inspect",
            "-f",
            "{{.State.Status}}|{{.State.Running}}|{{.State.ExitCode}}|{{.State.OOMKilled}}|{{.RestartCount}}",
            cid,
        ],
        text=True,
        capture_output=True,
        timeout=15,
    )
    if insp.returncode != 0 or not insp.stdout.strip():
        return {"present": True, "cid": cid, "inspect_error": insp.stderr.strip()}

    parts = insp.stdout.strip().split("|")
    info: dict[str, Any] = {
        "present": True,
        "cid": cid,
        "status": parts[0],
        "running": parts[1] == "true",
        "exit_code": int(parts[2]),
        "oom_killed": parts[3] == "true",
        "restart_count": int(parts[4]),
    }

    if info["running"]:
        stats = subprocess.run(
            ["docker", "stats", "--no-stream", "--format", "{{.MemUsage}}|{{.CPUPerc}}|{{.PIDs}}", cid],
            text=True,
            capture_output=True,
            timeout=15,
        )
        if stats.returncode == 0 and stats.stdout.strip():
            sp = stats.stdout.strip().split("|")
            mem_used_raw = sp[0].split("/")[0].strip()
            info["cgroup_mem_mib"] = parse_size_to_mib(mem_used_raw)
            info["cpu_pct"] = sp[1].strip()
            info["pids"] = int(sp[2]) if sp[2].strip().isdigit() else None

        proc_probe = subprocess.run(
            [
                "docker",
                "exec",
                cid,
                "sh",
                "-c",
                (
                    "for f in /proc/[0-9]*/comm; do "
                    "[ -r \"$f\" ] && grep -qE 'monarr-bt|qbittorrent-nox' \"$f\" 2>/dev/null || continue; "
                    "p=\"${f#/proc/}\"; p=\"${p%/comm}\"; "
                    "fds=$(ls -1 \"/proc/$p/fd\" 2>/dev/null | wc -l); "
                    "rss=$(awk '/^VmRSS:/{print $2}' \"/proc/$p/status\" 2>/dev/null); "
                    "echo \"$p $fds ${rss:-0}\"; break; "
                    "done"
                ),
            ],
            text=True,
            capture_output=True,
            timeout=10,
        )
        if proc_probe.returncode == 0 and proc_probe.stdout.strip():
            toks = proc_probe.stdout.strip().split()
            if len(toks) >= 3:
                info["fd_count"] = int(toks[1])
                info["vmrss_mib"] = round(int(toks[2]) / 1024.0, 2)
    return info


ORACLE_POLL_SCRIPT = r"""
import json
import sys
import urllib.error
import urllib.request

cfg = json.loads(sys.stdin.read())
target = cfg["target"]
mcp_token = cfg.get("mcp_token", "")
qbit_rid = int(cfg.get("qbit_rid", 0))
full_verify = bool(cfg.get("full_verify", False))

out = {}

def get_json(url, headers=None, timeout=8):
    req = urllib.request.Request(url, headers=headers or {})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return resp.status, json.loads(resp.read().decode("utf-8"))

def get_text(url, headers=None, timeout=8):
    req = urllib.request.Request(url, headers=headers or {})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return resp.status, resp.read().decode("utf-8")

try:
    oracle_path = "/verify" if full_verify else "/health"
    _, out["oracle"] = get_json(f"http://127.0.0.1:6969{oracle_path}")
except urllib.error.HTTPError as e:
    try:
        out["oracle"] = json.loads(e.read().decode("utf-8"))
    except Exception:
        out["oracle_error"] = f"HTTP {e.code}"
except Exception as e:
    out["oracle_error"] = str(e)

if target == "monarr" and cfg.get("poll_target", True):
    auth = {"Authorization": f"Bearer {mcp_token}"} if mcp_token else {}
    try:
        _, out["healthz"] = get_json("http://monarr-bt:8790/healthz")
    except Exception as e:
        out["healthz_error"] = str(e)
    try:
        _, out["doctor"] = get_json("http://monarr-bt:8790/api/v1/doctor", headers=auth)
    except Exception as e:
        out["doctor_error"] = str(e)
    try:
        _, metrics_raw = get_text("http://monarr-bt:8790/metrics", headers=auth)
        parsed = {}
        for line in metrics_raw.splitlines():
            if not line or line.startswith("#"):
                continue
            parts = line.split()
            if len(parts) == 2:
                try:
                    parsed[parts[0]] = float(parts[1])
                except ValueError:
                    pass
        out["metrics"] = parsed
    except Exception as e:
        out["metrics_error"] = str(e)
    try:
        payload = json.dumps({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "monarr_bt_telemetry", "arguments": {}},
        }).encode("utf-8")
        req = urllib.request.Request(
            "http://monarr-bt:8790/mcp",
            data=payload,
            headers={"Content-Type": "application/json", **auth},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=10) as resp:
            rpc = json.loads(resp.read().decode("utf-8"))
        out["mcp_telemetry"] = rpc.get("result", {}).get("structuredContent", {})
        out["mcp_is_error"] = bool(rpc.get("result", {}).get("isError"))
    except Exception as e:
        out["mcp_error"] = str(e)

elif target == "qbit" and cfg.get("poll_target", True):
    try:
        _, maindata = get_json(f"http://qbittorrent:8080/api/v2/sync/maindata?rid={qbit_rid}")
        out["qbit_maindata"] = maindata
    except Exception as e:
        out["qbit_error"] = str(e)
    try:
        _, tinfo = get_json("http://qbittorrent:8080/api/v2/torrents/info")
        out["qbit_torrents_count"] = len(tinfo)
        out["qbit_downloaded_sum"] = sum(int(t.get("downloaded", 0)) for t in tinfo)
        out["qbit_uploaded_sum"] = sum(int(t.get("uploaded", 0)) for t in tinfo)
    except Exception as e:
        out["qbit_torrents_error"] = str(e)

print(json.dumps(out))
"""


def poll_http_via_oracle(
    project: str,
    compose_file: str,
    target: str,
    mcp_token: str,
    qbit_rid: int,
    poll_target: bool = True,
    full_verify: bool = False,
) -> dict[str, Any]:
    cfg_payload = json.dumps(
        {
            "target": target,
            "mcp_token": mcp_token,
            "qbit_rid": qbit_rid,
            "poll_target": poll_target,
            "full_verify": full_verify,
        }
    )
    res = run_compose(
        project,
        compose_file,
        ["exec", "-T", "tracker_oracle", "python3", "-", ],
        stdin_text=ORACLE_POLL_SCRIPT.replace(
            "cfg = json.loads(sys.stdin.read())",
            f"cfg = json.loads({cfg_payload!r})",
        ),
    )
    if res.returncode != 0:
        return {"exec_error": res.stderr.strip() or f"rc={res.returncode}"}
    try:
        return json.loads(res.stdout)
    except json.JSONDecodeError as exc:
        return {"exec_error": f"invalid JSON from oracle poll: {exc}"}


def parse_dns_qname(payload: bytes) -> str | None:
    if len(payload) < 13:
        return None
    idx = 12
    labels = []
    for _ in range(64):
        if idx >= len(payload):
            break
        length = payload[idx]
        idx += 1
        if length == 0:
            break
        if (length & 0xC0) == 0xC0 or idx + length > len(payload):
            break
        labels.append(payload[idx : idx + length].decode("ascii", errors="replace"))
        idx += length
    return ".".join(labels).lower().rstrip(".") if labels else None


def is_allowed_dns_host(qname: str) -> bool:
    if qname in ALLOWED_DNS_HOSTS or qname.endswith(".bt_soak_isolated") or qname.endswith(".arpa"):
        return True
    first = qname.split(".", 1)[0]
    return first in ALLOWED_DNS_HOSTS and qname.count(".") <= 1


def inspect_soak_pcaps(logs_dir: Path, pcap_prefix: str, target: str) -> dict[str, Any]:
    pcap_files = sorted(logs_dir.glob(f"{pcap_prefix}*"))
    leaks: list[str] = []
    total_packets = 0
    total_bytes = 0
    handshakes_seen = 0

    for pcap_path in pcap_files:
        if not pcap_path.is_file():
            continue
        raw = pcap_path.read_bytes()
        total_bytes += len(raw)
        if len(raw) < 24:
            continue
        magic = raw[:4]
        if magic in (b"\xd4\xc3\xb2\xa1", b"\x4d\x3c\xb2\xa1"):
            endian = "<"
        elif magic in (b"\xa1\xb2\xc3\xd4", b"\xa1\xb2\x3c\x4d"):
            endian = ">"
        else:
            leaks.append(f"unknown PCAP magic in {pcap_path.name}: {magic.hex()}")
            continue

        linktype = struct.unpack(endian + "I", raw[20:24])[0]
        offset = 24
        tcp_segments: dict[tuple[str, int, str, int], dict[int, bytes]] = defaultdict(dict)

        while offset + 16 <= len(raw):
            _s, _u, incl_len, _o = struct.unpack(endian + "IIII", raw[offset : offset + 16])
            offset += 16
            if offset + incl_len > len(raw):
                break
            pkt = raw[offset : offset + incl_len]
            offset += incl_len
            total_packets += 1

            ethertype = None
            l3_off = 0
            if linktype == 1 and len(pkt) >= 14:
                l3_off = 14
                ethertype = struct.unpack("!H", pkt[12:14])[0]
                while ethertype in (0x8100, 0x88A8) and len(pkt) >= l3_off + 4:
                    ethertype = struct.unpack("!H", pkt[l3_off + 2 : l3_off + 4])[0]
                    l3_off += 4
            elif linktype == 113 and len(pkt) >= 16:
                ethertype = struct.unpack("!H", pkt[14:16])[0]
                l3_off = 16
            elif linktype == 276 and len(pkt) >= 20:
                ethertype = struct.unpack("!H", pkt[0:2])[0]
                l3_off = 20
            else:
                continue

            if ethertype == 0x0800 and len(pkt) >= l3_off + 20:
                ihl = (pkt[l3_off] & 0x0F) * 4
                if ihl < 20 or len(pkt) < l3_off + ihl:
                    continue
                total_len = struct.unpack("!H", pkt[l3_off + 2 : l3_off + 4])[0]
                end_off = min(len(pkt), l3_off + total_len) if total_len >= ihl else len(pkt)
                proto = pkt[l3_off + 9]
                src_ip = ipaddress.IPv4Address(pkt[l3_off + 12 : l3_off + 16])
                dst_ip = ipaddress.IPv4Address(pkt[l3_off + 16 : l3_off + 20])
                l4_off = l3_off + ihl
            elif ethertype == 0x86DD and len(pkt) >= l3_off + 40:
                payload_len = struct.unpack("!H", pkt[l3_off + 4 : l3_off + 6])[0]
                proto = pkt[l3_off + 6]
                src_ip = ipaddress.IPv6Address(pkt[l3_off + 8 : l3_off + 24])
                dst_ip = ipaddress.IPv6Address(pkt[l3_off + 24 : l3_off + 40])
                l4_off = l3_off + 40
                end_off = min(len(pkt), l4_off + payload_len)
            else:
                continue

            if src_ip.is_global and not src_ip.is_multicast:
                leaks.append(f"WAN src IP {src_ip}")
            if dst_ip.is_global and not dst_ip.is_multicast:
                leaks.append(f"WAN dst IP {dst_ip}")

            if proto == 17 and end_off >= l4_off + 8:
                src_port, dst_port = struct.unpack("!HH", pkt[l4_off : l4_off + 4])
                udp_payload = pkt[l4_off + 8 : end_off]
                if dst_port == 53:
                    qname = parse_dns_qname(udp_payload)
                    if qname and not is_allowed_dns_host(qname):
                        leaks.append(f"DNS query {qname!r}")
                if dst_port == 6771 or src_port == 6771 or b"BT-SEARCH" in udp_payload:
                    leaks.append(f"LSD UDP {src_port}->{dst_port}")
                if dst_port == 1900 or src_port == 1900:
                    leaks.append(f"SSDP UDP {src_port}->{dst_port}")
                if dst_port in (5350, 5351) or src_port in (5350, 5351):
                    leaks.append(f"NAT-PMP/PCP UDP {src_port}->{dst_port}")
                if dst_port == 5353 or src_port == 5353:
                    leaks.append(f"mDNS UDP {src_port}->{dst_port}")
                if (
                    b"find_node" in udp_payload
                    or b"get_peers" in udp_payload
                    or b"announce_peer" in udp_payload
                    or b"1:y1:q" in udp_payload
                    or (udp_payload.startswith(b"d1:") and b"1:t" in udp_payload)
                ):
                    leaks.append(f"DHT KRPC UDP {src_port}->{dst_port}")
            elif proto == 6 and end_off >= l4_off + 20:
                src_port, dst_port, seq = struct.unpack("!HHI", pkt[l4_off : l4_off + 8])
                tcp_off = ((pkt[l4_off + 12] >> 4) & 0x0F) * 4
                if tcp_off >= 20 and l4_off + tcp_off <= end_off:
                    payload = pkt[l4_off + tcp_off : end_off]
                    if payload:
                        flow = (str(src_ip), src_port, str(dst_ip), dst_port)
                        prev = tcp_segments[flow].get(seq)
                        if prev is None or len(payload) > len(prev):
                            tcp_segments[flow][seq] = payload

        for flow, seg_map in tcp_segments.items():
            ordered = sorted(seg_map.items(), key=lambda item: item[0])
            for _seq, seg in ordered:
                if seg.startswith(b"\x13BitTorrent protocol") and len(seg) >= 68:
                    handshakes_seen += 1
                    reserved = seg[20:28]
                    peer_id = seg[48:68]
                    if target == "monarr" and peer_id.startswith(b"-MN") and (reserved[5] & 0x10) != 0:
                        leaks.append(f"Monarr BEP-10 bit set on {flow}: {reserved.hex()}")
                    if len(seg) >= 75:
                        msg_len = struct.unpack("!I", seg[68:72])[0]
                        if (
                            target == "monarr"
                            and 3 <= msg_len <= 16384
                            and seg[72] == 0x14
                            and seg[73] == 0x00
                            and seg[74:75] == b"d"
                        ):
                            leaks.append(f"BEP-10 0x14 0x00 frame after handshake on {flow}")
                elif (
                    target == "monarr"
                    and len(seg) >= 7
                    and seg[4] == 0x14
                    and seg[5] == 0x00
                    and seg[6:7] == b"d"
                    and seg[7:8].isdigit()
                ):
                    msg_len = struct.unpack("!I", seg[:4])[0]
                    if 3 <= msg_len <= 16384:
                        leaks.append(f"BEP-10 0x14 0x00 Extended Handshake on {flow}")

    return {
        "pcap_files": [p.name for p in pcap_files],
        "pcap_total_bytes": total_bytes,
        "pcap_packets": total_packets,
        "handshakes_seen": handshakes_seen,
        "leak_count": len(leaks),
        "leaks": leaks[:50],
    }


def verify_golden_hardlinks(soak_dir: Path) -> dict[str, Any]:
    manifest_path = soak_dir / "golden_manifest.json"
    if not manifest_path.is_file():
        return {"checked": 0, "corruptions": ["missing golden_manifest.json"]}
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    base_dir = soak_dir / "golden_hardlinks"
    corruptions: list[str] = []
    checked = 0
    for rel_path, expected in manifest.get("files", {}).items():
        fp = base_dir / rel_path
        checked += 1
        if not fp.is_file():
            corruptions.append(f"missing {rel_path}")
            continue
        try:
            st = fp.stat()
        except OSError as exc:
            corruptions.append(f"stat error on {rel_path}: {exc}")
            continue
        if st.st_ino != expected["st_ino"]:
            corruptions.append(f"inode changed on {rel_path}: {st.st_ino} != {expected['st_ino']}")
            continue
        actual_sha = hashlib.sha256(fp.read_bytes()).hexdigest()
        if actual_sha != expected["sha256"]:
            corruptions.append(f"sha256 mismatch on {rel_path}: {actual_sha} != {expected['sha256']}")
    return {
        "checked": checked,
        "corruption_count": len(corruptions),
        "corruptions": corruptions[:50],
    }


def evaluate_verdict(metrics: dict[str, Any], target: str) -> dict[str, Any]:
    reasons: list[str] = []
    if metrics.get("aborted_reason"):
        reasons.append(f"aborted: {metrics['aborted_reason']}")
    if metrics.get("unexpected_restarts", 0) != 0:
        reasons.append(f"unexpected_restarts={metrics['unexpected_restarts']} != 0")
    if metrics.get("oom_kills", 0) != 0:
        reasons.append(f"oom_kills={metrics['oom_kills']} != 0")
    if metrics.get("peak_rss_mib") is not None and metrics["peak_rss_mib"] > MAX_RSS_MIB:
        reasons.append(f"peak_rss_mib={metrics['peak_rss_mib']} > {MAX_RSS_MIB}")
    if metrics.get("fd_drift") is not None and metrics["fd_drift"] > MAX_FD_DRIFT:
        reasons.append(f"fd_drift={metrics['fd_drift']} > {MAX_FD_DRIFT}")
    if metrics.get("wire_rx_bytes", 0) > 0:
        if metrics.get("goodput_ratio", 0.0) < MIN_GOODPUT_RATIO:
            reasons.append(f"goodput_ratio={metrics['goodput_ratio']:.4f} < {MIN_GOODPUT_RATIO}")
        if metrics.get("waste_pct", 100.0) > MAX_WASTE_PCT:
            reasons.append(f"waste_pct={metrics['waste_pct']:.4f}% > {MAX_WASTE_PCT}%")
    if metrics.get("oracle_violations", 0) != 0:
        reasons.append(f"oracle_violations={metrics['oracle_violations']} != 0")
    if metrics.get("stopped_pct") is not None and metrics["stopped_pct"] < 100.0:
        reasons.append(f"stopped_pct={metrics['stopped_pct']:.2f}% < 100.0%")
    if metrics.get("pcap_leaks", 0) != 0:
        reasons.append(f"pcap_leaks={metrics['pcap_leaks']} != 0")
    if metrics.get("golden_hardlink_corruptions", 0) != 0:
        reasons.append(
            f"golden_hardlink_corruptions={metrics['golden_hardlink_corruptions']} != 0"
        )
    if target == "monarr":
        if metrics.get("compliance_audit_failures", 0) != 0:
            reasons.append(
                f"compliance_audit_failures={metrics['compliance_audit_failures']} != 0"
            )
        if metrics.get("public_discovery_compiled", 0) != 0:
            reasons.append(
                f"public_discovery_compiled={metrics['public_discovery_compiled']} != 0"
            )

    return {
        "target": target,
        "passed": len(reasons) == 0,
        "failure_reasons": reasons,
        "thresholds": {
            "unexpected_restarts": 0,
            "oom_kills": 0,
            "max_rss_mib": MAX_RSS_MIB,
            "max_fd_drift": MAX_FD_DRIFT,
            "min_goodput_ratio": MIN_GOODPUT_RATIO,
            "max_waste_pct": MAX_WASTE_PCT,
            "oracle_violations": 0,
            "stopped_pct": 100.0,
            "pcap_leaks": 0,
            "golden_hardlink_corruptions": 0,
        },
        "metrics": metrics,
    }


def read_chaos_marker(marker_path: Path | None) -> str | None:
    if marker_path is None or not marker_path.is_file():
        return None
    try:
        data = json.loads(marker_path.read_text(encoding="utf-8"))
        mode = data.get("mode")
        return str(mode) if mode else None
    except Exception:
        return None


def run_poll_loop(args: argparse.Namespace) -> int:
    soak_dir = Path(args.soak_dir)
    logs_dir = soak_dir / "logs"
    logs_dir.mkdir(parents=True, exist_ok=True)
    verdict_path = Path(args.verdict)
    chaos_marker = Path(args.chaos_marker) if args.chaos_marker else None
    service_name = "monarr-bt" if args.target == "monarr" else "qbittorrent"

    telem_archiver = JsonlTailArchiver(
        soak_dir / "monarr-config" / "bt-resume" / "telemetry.jsonl",
        logs_dir / "archive_telemetry.jsonl",
    )
    sec_archiver = JsonlTailArchiver(
        soak_dir / "monarr-config" / "bt-resume" / "security_events.jsonl",
        logs_dir / "archive_security_events.jsonl",
    )

    stop_requested = False

    def _handle_stop(_signum: int, _frame: Any) -> None:
        nonlocal stop_requested
        stop_requested = True

    signal.signal(signal.SIGTERM, _handle_stop)
    signal.signal(signal.SIGINT, _handle_stop)

    start_mono = time.monotonic()
    deadline = start_mono + args.duration_secs
    last_vmstat: tuple[float, int, int] | None = None
    consecutive_swap_spikes = 0

    baseline_fds: int | None = None
    peak_rss_mib: float = 0.0
    max_fd_count: int = 0
    last_fd_count: int = 0
    unexpected_restarts = 0
    intentional_restarts = 0
    oom_kills = 0
    compliance_audit_failures = 0
    public_discovery_compiled = 0
    oracle_violations = 0
    last_restart_count: int | None = None
    in_intentional_restart = False
    qbit_rid = 0
    qbit_dl_info_data = 0
    qbit_total_wasted = 0
    qbit_downloaded_sum = 0
    monarr_verified_rx = 0
    monarr_wire_rx = 0
    monarr_dup_bytes = 0
    monarr_corrupt_bytes = 0
    monarr_announces = 0
    monarr_announces_failed = 0
    aborted_reason: str | None = None
    samples = 0

    while not stop_requested:
        now_mono = time.monotonic()
        elapsed = now_mono - start_mono
        samples += 1

        # 1. NAS-safe host memory & swap churn check
        host_mem = read_linux_host_memory()
        if args.nas_safe and host_mem.get("supported"):
            mem_avail = int(host_mem["mem_available_bytes"])
            if mem_avail < NAS_MIN_MEM_AVAILABLE_BYTES:
                aborted_reason = (
                    f"NAS-safe abort: MemAvailable={host_mem['mem_available_mib']} MiB < 1536 MiB"
                )
                break
            pswpin = host_mem.get("pswpin")
            pswpout = host_mem.get("pswpout")
            if pswpin is not None and pswpout is not None:
                if last_vmstat is not None:
                    dt = max(1.0, now_mono - last_vmstat[0])
                    pages_per_s = ((pswpin - last_vmstat[1]) + (pswpout - last_vmstat[2])) / dt
                    if pages_per_s >= NAS_SWAP_CHURN_PAGES_PER_SEC:
                        consecutive_swap_spikes += 1
                    else:
                        consecutive_swap_spikes = 0
                    if consecutive_swap_spikes >= 2:
                        aborted_reason = (
                            f"NAS-safe abort: sustained swap churn {pages_per_s:.1f} pages/s >= "
                            f"{NAS_SWAP_CHURN_PAGES_PER_SEC}"
                        )
                        break
                last_vmstat = (now_mono, pswpin, pswpout)

        # 2. Incremental JSONL tail archiving (before 10 MiB rotation overwrites)
        if args.target == "monarr":
            telem_archiver.poll()
            sec_events = sec_archiver.poll()
            for ev in sec_events:
                if ev.get("severity") in ("error", "critical"):
                    ev_name = str(ev.get("event", ""))
                    if "bep10" in ev_name or "bep9" in ev_name or "bep27" in ev_name:
                        compliance_audit_failures += 1

        # 3. Container runtime stats (VmRSS, FDs, RestartCount, OOMKilled)
        chaos_mode = read_chaos_marker(chaos_marker)
        cinfo = inspect_target_container(args.project, args.compose_file, service_name)
        if cinfo.get("oom_killed"):
            oom_kills += 1
        rc = cinfo.get("restart_count")
        if rc is not None:
            if last_restart_count is not None and rc > last_restart_count:
                if chaos_mode == "restart":
                    intentional_restarts += rc - last_restart_count
                else:
                    unexpected_restarts += rc - last_restart_count
            last_restart_count = rc

        if cinfo.get("present") and not cinfo.get("running"):
            if chaos_mode == "restart":
                if not in_intentional_restart:
                    in_intentional_restart = True
                    intentional_restarts += 1
            elif now_mono < deadline:
                aborted_reason = (
                    f"{service_name} stopped unexpectedly (exit={cinfo.get('exit_code')}, "
                    f"oom={cinfo.get('oom_killed')})"
                )
                break
        elif cinfo.get("running"):
            in_intentional_restart = False

        rss_mib = cinfo.get("vmrss_mib") or cinfo.get("cgroup_mem_mib") or 0.0
        if rss_mib > peak_rss_mib:
            peak_rss_mib = rss_mib
        fd_cnt = cinfo.get("fd_count")
        if fd_cnt is not None:
            last_fd_count = fd_cnt
            if fd_cnt > max_fd_count:
                max_fd_count = fd_cnt
            if baseline_fds is None and samples >= 2:
                baseline_fds = fd_cnt

        # 4. Isolated network HTTP telemetry poll
        poll_target = chaos_mode != "restart"
        http_res = poll_http_via_oracle(
            args.project,
            args.compose_file,
            args.target,
            args.mcp_token,
            qbit_rid=qbit_rid,
            poll_target=poll_target,
            full_verify=False,
        )

        oracle = http_res.get("oracle", {})
        if oracle:
            oracle_violations = max(oracle_violations, int(oracle.get("violations", 0)))
        oracle_ann = int(oracle.get("announce_count", 0)) if oracle else 0

        dl_rate_kib = 0.0
        ul_rate_kib = 0.0
        peers = 0
        torrents_n = 0

        if args.target == "monarr" and poll_target:
            healthz = http_res.get("healthz", {})
            if healthz and healthz.get("public_discovery_compiled"):
                public_discovery_compiled = 1
            metrics = http_res.get("metrics", {})
            if metrics:
                if metrics.get("monarr_bt_public_discovery_compiled", 0) != 0:
                    public_discovery_compiled = int(metrics["monarr_bt_public_discovery_compiled"])
                torrents_n = int(metrics.get("monarr_bt_active_torrents", 0))
                peers = int(metrics.get("monarr_bt_connected_peers", 0))
                dl_rate_kib = metrics.get("monarr_bt_download_rate_bytes_per_sec", 0.0) / 1024.0
                ul_rate_kib = metrics.get("monarr_bt_upload_rate_bytes_per_sec", 0.0) / 1024.0
                monarr_announces = int(metrics.get("monarr_bt_announces_total", monarr_announces))
                monarr_announces_failed = int(
                    metrics.get("monarr_bt_announces_failed", monarr_announces_failed)
                )
            telem = http_res.get("mcp_telemetry", {})
            if telem:
                ca = telem.get("compliance_audit", {})
                if ca and ca.get("overall_compliant") is False:
                    compliance_audit_failures += 1
                cnt = telem.get("counters", {})
                if cnt:
                    monarr_verified_rx = int(cnt.get("total_verified_downloaded_bytes", monarr_verified_rx))
                    monarr_wire_rx = int(cnt.get("total_wire_rx_bytes", monarr_wire_rx))
                    monarr_dup_bytes = int(cnt.get("total_duplicate_block_bytes", monarr_dup_bytes))
                    monarr_corrupt_bytes = int(cnt.get("total_corrupt_bytes", monarr_corrupt_bytes))
                host_mem_telem = telem.get("host_memory", {})
                if not cinfo.get("vmrss_mib") and host_mem_telem.get("process_rss_bytes"):
                    trss = round(int(host_mem_telem["process_rss_bytes"]) / (1024 * 1024), 2)
                    if trss > peak_rss_mib:
                        peak_rss_mib = trss
        elif args.target == "qbit" and poll_target:
            md = http_res.get("qbit_maindata", {})
            if md:
                qbit_rid = int(md.get("rid", qbit_rid))
                ss = md.get("server_state", {})
                dl_rate_kib = float(ss.get("dl_info_speed", 0)) / 1024.0
                ul_rate_kib = float(ss.get("up_info_speed", 0)) / 1024.0
                qbit_dl_info_data = max(qbit_dl_info_data, int(ss.get("dl_info_data", 0)))
                qbit_total_wasted = max(qbit_total_wasted, int(ss.get("total_wasted_session", 0)))
            torrents_n = int(http_res.get("qbit_torrents_count", torrents_n))
            qbit_downloaded_sum = max(qbit_downloaded_sum, int(http_res.get("qbit_downloaded_sum", 0)))

        if args.target == "monarr":
            wire_rx = monarr_wire_rx
            verified_rx = monarr_verified_rx
            waste_bytes = monarr_dup_bytes + monarr_corrupt_bytes
        else:
            wire_rx = max(qbit_dl_info_data, qbit_downloaded_sum + qbit_total_wasted)
            verified_rx = qbit_downloaded_sum
            waste_bytes = qbit_total_wasted

        goodput = (min(1.0, verified_rx / wire_rx)) if wire_rx > 0 else 1.0
        waste_pct = ((waste_bytes / wire_rx) * 100.0) if wire_rx > 0 else 0.0
        fd_drift_cur = (last_fd_count - baseline_fds) if (baseline_fds is not None and last_fd_count) else 0
        nas_avail_str = (
            f"{host_mem['mem_available_mib']:.0f}MiB" if host_mem.get("supported") else "n/a"
        )

        print(
            f"[soak {args.target} t={int(elapsed)}s/{args.duration_secs}s] "
            f"rss={rss_mib:.1f}MiB(peak={peak_rss_mib:.1f}) fds={last_fd_count}(drift={fd_drift_cur:+d}) "
            f"torrents={torrents_n} peers={peers} dl={dl_rate_kib:.1f}KiB/s ul={ul_rate_kib:.1f}KiB/s "
            f"goodput={goodput:.3f} waste={waste_pct:.2f}% oracle_ann={oracle_ann} viol={oracle_violations} "
            f"mem_avail={nas_avail_str}",
            flush=True,
        )

        if oracle_violations > 0:
            aborted_reason = f"tracker_oracle reported {oracle_violations} invariant violation(s)"
            break

        if now_mono >= deadline:
            break
        sleep_s = min(float(args.interval_secs), max(0.5, deadline - time.monotonic()))
        time.sleep(sleep_s)

    # Flush final JSONL tails before writing pre-finalize verdict
    if args.target == "monarr":
        telem_archiver.poll()
        sec_archiver.poll()

    if args.target == "monarr":
        wire_rx = monarr_wire_rx
        verified_rx = monarr_verified_rx
        waste_bytes = monarr_dup_bytes + monarr_corrupt_bytes
    else:
        wire_rx = max(qbit_dl_info_data, qbit_downloaded_sum + qbit_total_wasted)
        verified_rx = qbit_downloaded_sum
        waste_bytes = qbit_total_wasted

    fd_drift = (last_fd_count - baseline_fds) if (baseline_fds is not None and last_fd_count) else 0
    metrics = {
        "duration_secs_actual": round(time.monotonic() - start_mono, 2),
        "samples": samples,
        "unexpected_restarts": unexpected_restarts,
        "intentional_restarts": intentional_restarts,
        "oom_kills": oom_kills,
        "peak_rss_mib": round(peak_rss_mib, 2),
        "baseline_fds": baseline_fds,
        "max_fd_count": max_fd_count,
        "end_fd_count": last_fd_count,
        "fd_drift": fd_drift,
        "verified_rx_bytes": verified_rx,
        "wire_rx_bytes": wire_rx,
        "waste_bytes": waste_bytes,
        "goodput_ratio": round(min(1.0, verified_rx / wire_rx), 4) if wire_rx > 0 else 1.0,
        "waste_pct": round((waste_bytes / wire_rx) * 100.0, 4) if wire_rx > 0 else 0.0,
        "oracle_violations": oracle_violations,
        "compliance_audit_failures": compliance_audit_failures,
        "public_discovery_compiled": public_discovery_compiled,
        "telemetry_lines_archived": telem_archiver.lines_archived,
        "security_events_archived": sec_archiver.lines_archived,
        "aborted_reason": aborted_reason,
    }
    verdict = evaluate_verdict(metrics, args.target)
    verdict_path.write_text(json.dumps(verdict, indent=2) + "\n", encoding="utf-8")
    return 0 if (aborted_reason is None and verdict["passed"]) else 1


def run_finalize(args: argparse.Namespace) -> int:
    soak_dir = Path(args.soak_dir)
    logs_dir = soak_dir / "logs"
    verdict_path = Path(args.verdict)
    service_name = "monarr-bt" if args.target == "monarr" else "qbittorrent"

    if verdict_path.is_file():
        prior = json.loads(verdict_path.read_text(encoding="utf-8"))
        metrics = prior.get("metrics", {})
    else:
        metrics = {}

    cinfo = inspect_target_container(args.project, args.compose_file, service_name)
    if cinfo.get("oom_killed"):
        metrics["oom_kills"] = metrics.get("oom_kills", 0) + 1
    if cinfo.get("present") and cinfo.get("exit_code") not in (None, 0):
        metrics["final_exit_code"] = cinfo.get("exit_code")
        metrics["aborted_reason"] = (
            metrics.get("aborted_reason") or f"{service_name} exit_code={cinfo.get('exit_code')}"
        )

    # Query full tracker_oracle /verify for 100% stopped check
    http_res = poll_http_via_oracle(
        args.project,
        args.compose_file,
        args.target,
        args.mcp_token,
        qbit_rid=0,
        poll_target=False,
        full_verify=True,
    )
    oracle = http_res.get("oracle", {})
    if not oracle:
        metrics["aborted_reason"] = metrics.get("aborted_reason") or (
            f"failed to fetch oracle /verify: {http_res.get('oracle_error') or http_res.get('exec_error')}"
        )
    else:
        metrics["oracle_violations"] = max(
            int(metrics.get("oracle_violations", 0)),
            int(oracle.get("violations_total", len(oracle.get("violations", [])))),
        )
        sessions = oracle.get("sessions", {}).values()
        if args.target == "monarr":
            target_sessions = [s for s in sessions if str(s.get("peer_id", "")).startswith("-MN")]
        else:
            target_sessions = [s for s in sessions if str(s.get("peer_id", "")).startswith("-qB")]
        if target_sessions:
            stopped_ok = sum(
                1
                for s in target_sessions
                if (not s.get("active")) and int(s.get("stopped_count", 0)) >= int(s.get("started_count", 0))
            )
            metrics["target_sessions"] = len(target_sessions)
            metrics["target_sessions_stopped"] = stopped_ok
            metrics["stopped_pct"] = round((stopped_ok / len(target_sessions)) * 100.0, 2)
        else:
            metrics["target_sessions"] = 0
            metrics["target_sessions_stopped"] = 0
            metrics["stopped_pct"] = 0.0

    pcap_res = inspect_soak_pcaps(logs_dir, args.pcap_prefix, args.target)
    metrics["pcap_leaks"] = pcap_res["leak_count"]
    metrics["pcap_details"] = pcap_res

    golden_res = verify_golden_hardlinks(soak_dir)
    metrics["golden_hardlink_corruptions"] = golden_res.get("corruption_count", 0)
    metrics["golden_hardlink_details"] = golden_res

    verdict = evaluate_verdict(metrics, args.target)
    verdict_path.write_text(json.dumps(verdict, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(verdict, indent=2))
    return 0 if verdict["passed"] else 1


def main() -> int:
    parser = argparse.ArgumentParser(description="monarr-bt multi-day soak watchdog")
    parser.add_argument("--project", default="")
    parser.add_argument("--compose-file", default="")
    parser.add_argument("--soak-dir", required=True)
    parser.add_argument("--target", choices=["monarr", "qbit"], default="monarr")
    parser.add_argument("--duration-secs", type=int, default=180)
    parser.add_argument("--interval-secs", type=int, default=30)
    parser.add_argument("--nas-safe", action="store_true")
    parser.add_argument("--mcp-token", default="")
    parser.add_argument("--chaos-marker", default="")
    parser.add_argument("--pcap-prefix", default="monarr-soak.pcap")
    parser.add_argument("--verdict", required=True)
    parser.add_argument("--finalize", action="store_true")
    args = parser.parse_args()

    if args.finalize:
        return run_finalize(args)
    return run_poll_loop(args)


if __name__ == "__main__":
    sys.exit(main())
