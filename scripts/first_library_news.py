"""Loopback yEnc NNTP and NZB fixture for verify_first_library.py."""

import hashlib
import io
import socketserver
import struct
import threading
import zipfile
import zlib
from xml.sax.saxutils import escape


def _par2_packet(pkt_type: bytes, set_id: bytes, body: bytes) -> bytes:
    assert len(pkt_type) == 16
    assert len(set_id) == 16
    assert len(body) % 4 == 0
    total_len = 64 + len(body)
    tail = set_id + pkt_type + body
    pkt_hash = hashlib.md5(tail).digest()
    return b"PAR2\x00PKT" + struct.pack("<Q", total_len) + pkt_hash + tail


def _build_par2_set(target_name: str, target_bytes: bytes, slice_size: int) -> tuple[bytes, bytes]:
    """Generate an independent PAR2 fixture with one XOR recovery block."""
    assert slice_size > 0 and slice_size % 4 == 0
    pad_name = target_name.encode("utf-8")
    pad_name += b"\x00" * ((4 - len(pad_name) % 4) % 4)
    full_md5 = hashlib.md5(target_bytes).digest()
    head_md5 = hashlib.md5(target_bytes[:16384]).digest()
    file_id = hashlib.md5(head_md5 + struct.pack("<Q", len(target_bytes)) + target_name.encode("utf-8")).digest()

    main_body = struct.pack("<QI", slice_size, 1) + file_id
    set_id = hashlib.md5(main_body).digest()
    main_pkt = _par2_packet(b"PAR 2.0\x00Main\x00\x00\x00\x00", set_id, main_body)
    desc_body = file_id + full_md5 + head_md5 + struct.pack("<Q", len(target_bytes)) + pad_name
    desc_pkt = _par2_packet(b"PAR 2.0\x00FileDesc", set_id, desc_body)

    ifsc_entries = bytearray()
    recv_xor = bytearray(slice_size)
    offset = 0
    while offset < len(target_bytes):
        chunk = target_bytes[offset : offset + slice_size]
        if len(chunk) < slice_size:
            chunk = chunk + b"\x00" * (slice_size - len(chunk))
        ifsc_entries.extend(hashlib.md5(chunk).digest())
        ifsc_entries.extend(struct.pack("<I", zlib.crc32(chunk) & 0xFFFFFFFF))
        for i, b in enumerate(chunk):
            recv_xor[i] ^= b
        offset += slice_size

    ifsc_pkt = _par2_packet(b"PAR 2.0\x00IFSC\x00\x00\x00\x00", set_id, file_id + bytes(ifsc_entries))
    recv_pkt = _par2_packet(b"PAR 2.0\x00RecvSlic", set_id, struct.pack("<I", 0) + bytes(recv_xor))
    index_par2 = main_pkt + desc_pkt + ifsc_pkt
    vol_par2 = main_pkt + desc_pkt + ifsc_pkt + recv_pkt
    return index_par2, vol_par2


def _yenc_encode_bytes(data):
    out = bytearray()
    for i in range(0, len(data), 60):
        for byte in data[i:i + 60]:
            b = (byte + 42) % 256
            if b in (0, 9, 10, 13, 32, 46, 61):
                out.extend((61, (b + 64) % 256))
            else:
                out.append(b)
        out.extend(b"\r\n")
    return bytes(out)


def _yenc(data, name):
    head = f"=ybegin line=128 size={len(data)} name={name}\r\n".encode()
    tail = f"=yend size={len(data)} crc32={zlib.crc32(data):08x}\r\n".encode()
    return head + _yenc_encode_bytes(data) + tail


def _yenc_part(chunk, name, part, total, begin, total_size):
    end = begin + len(chunk) - 1
    head = (
        f"=ybegin part={part} total={total} line=128 size={total_size} name={name}\r\n"
        f"=ypart begin={begin} end={end}\r\n"
    ).encode()
    tail = f"=yend size={len(chunk)} part={part} pcrc32={zlib.crc32(chunk):08x}\r\n".encode()
    return head + _yenc_encode_bytes(chunk) + tail


def _stored_zip(entries):
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_STORED) as zf:
        for name, data in entries:
            zf.writestr(name, data)
    return buf.getvalue()


class _Handler(socketserver.StreamRequestHandler):
    def handle(self):
        news = self.server.news
        write = self.wfile.write
        try:
            write(b"200 fixture ready\r\n")
            for line in self.rfile:
                parts = line.strip().split()
                if not parts:
                    continue
                cmd, args = parts[0].upper(), parts[1:]
                if cmd in (b"BODY", b"ARTICLE", b"STAT", b"HEAD"):
                    aid = args[0] if len(args) == 1 else b""
                    entry = news._articles.get(aid)
                    if entry is None or entry[0] == "hold":
                        news.fault.set()
                        write(b"430 absent\r\n")
                        continue
                    key, name, body = entry
                    if cmd in (b"BODY", b"ARTICLE"):
                        with news._lock:
                            if news._counts[key] != 0:
                                news.fault.set()
                                write(b"430 absent\r\n")
                                continue
                            news._counts[key] += 1
                            if news.role == "primary" and key == "e2":
                                write(b"430 absent\r\n")
                                continue
                            if news.role == "backup" and key != "e2":
                                news.fault.set()
                                write(b"430 absent\r\n")
                                continue
                    code = {b"BODY": 222, b"ARTICLE": 220, b"HEAD": 221, b"STAT": 223}[cmd]
                    write(f"{code} 0 ".encode() + aid + b" ok\r\n")
                    if cmd == b"STAT":
                        continue
                    if cmd in (b"ARTICLE", b"HEAD"):
                        write(b"Message-ID: " + aid + f"\r\nSubject: {name}\r\n".encode())
                        if cmd == b"ARTICLE":
                            write(b"\r\n")
                    if cmd != b"HEAD":
                        write(body)
                    write(b".\r\n")
                elif cmd == b"QUIT":
                    write(b"205 Bye\r\n")
                    return
                else:
                    write({
                        b"GROUP": b"211 1 1 1 alt.binaries.test",
                        b"MODE": b"200 reader mode",
                        b"CAPABILITIES": b"101 Capabilities\r\nVERSION 2\r\nREADER\r\n.",
                        b"DATE": b"111 20261211000000",
                    }.get(cmd, b"500 unknown") + b"\r\n")
        except Exception:
            news.fault.set()


class News:
    def __init__(self, names, samples, fault, role=None, archive=False):
        self.role = role
        self.fault = fault
        self.archive = archive
        self._lock = threading.Lock()
        self._articles = {}
        count_keys = ["e1", "e2", "hd", "uhd", "better", "hold"]
        if archive:
            count_keys.append("corrupt")
        self._counts = {k: 0 for k in count_keys}
        self.docs = {}
        specs = {
            "hd": [("hd", "hd")],
            "uhd": [("uhd", "uhd")],
            "better": [("better", "better")],
            "hold": [("hold", "late")],
        }
        if not archive:
            specs["pack"] = [("e1", "e1"), ("e2", "e2")]
        for doc_key, items in specs.items():
            files = []
            for art_key, sample_key in items:
                name = names[sample_key]
                data = samples[sample_key]
                aid = f"{art_key}@fixture.invalid"
                self._articles[f"<{aid}>".encode()] = (art_key, name, _yenc(data, name))
                safe_name = escape(name)
                files.append(
                    f'<file poster="fixture@example.invalid" date="1600000000" '
                    f'subject="&quot;{safe_name}&quot; yEnc (1/1)">'
                    f'<groups><group>alt.binaries.test</group></groups><segments>'
                    f'<segment number="1" bytes="{len(data)}">{aid}</segment>'
                    f'</segments></file>'
                )
            nzb = (
                '<?xml version="1.0"?>'
                '<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">'
                + "".join(files)
                + "</nzb>"
            ).encode()
            prefix = b"" if role else b"monarr:usenet:v1\0origin\0"
            local_hash = hashlib.sha256(prefix + nzb).hexdigest()[:40]
            self.docs[doc_key] = (nzb, local_hash)
        if archive:
            pack_name = "Night.Ferry.S01.1080p.WEB-DL-GRP.zip"
            pack_zip = _stored_zip([(names["e1"], samples["e1"]), (names["e2"], samples["e2"])])
            mid = len(pack_zip) // 2
            part1, part2 = pack_zip[:mid], pack_zip[mid:]
            self._articles[b"<e1@fixture.invalid>"] = (
                "e1", pack_name, _yenc_part(part1, pack_name, 1, 2, 1, len(pack_zip)),
            )
            self._articles[b"<e2@fixture.invalid>"] = (
                "e2", pack_name, _yenc_part(part2, pack_name, 2, 2, mid + 1, len(pack_zip)),
            )
            safe_pack = escape(pack_name)
            pack_nzb = (
                '<?xml version="1.0"?>'
                '<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">'
                f'<file poster="fixture@example.invalid" date="1600000000" '
                f'subject="&quot;{safe_pack}&quot; yEnc (1/2)">'
                '<groups><group>alt.binaries.test</group></groups><segments>'
                f'<segment number="1" bytes="{len(part1)}">e1@fixture.invalid</segment>'
                f'<segment number="2" bytes="{len(part2)}">e2@fixture.invalid</segment>'
                '</segments></file></nzb>'
            ).encode()
            self.docs["pack"] = (pack_nzb, hashlib.sha256(pack_nzb).hexdigest()[:40])

            corrupt_name = "Night.Ferry.S01.Corrupt.zip"
            corrupt_zip = bytearray(_stored_zip([(names["e1"], samples["e1"])]))
            pos = corrupt_zip.index(samples["e1"])
            corrupt_zip[pos] ^= 0xFF
            corrupt_bytes = bytes(corrupt_zip)
            self._articles[b"<corrupt@fixture.invalid>"] = (
                "corrupt", corrupt_name, _yenc(corrupt_bytes, corrupt_name),
            )
            safe_corrupt = escape(corrupt_name)
            corrupt_nzb = (
                '<?xml version="1.0"?>'
                '<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">'
                f'<file poster="fixture@example.invalid" date="1600000000" '
                f'subject="&quot;{safe_corrupt}&quot; yEnc (1/1)">'
                '<groups><group>alt.binaries.test</group></groups><segments>'
                f'<segment number="1" bytes="{len(corrupt_bytes)}">corrupt@fixture.invalid</segment>'
                '</segments></file></nzb>'
            ).encode()
            self.docs["corrupt"] = (corrupt_nzb, hashlib.sha256(corrupt_nzb).hexdigest()[:40])
        self.server = socketserver.ThreadingTCPServer(("127.0.0.1", 0), _Handler)
        self.server.daemon_threads = True
        self.server.news = self

    def verify(self):
        assert not self.fault.is_set()
        with self._lock:
            if self.role == "backup":
                expected = {"e1": 0, "e2": 1, "hd": 0, "uhd": 0, "better": 0, "hold": 0}
                if self.archive:
                    expected["corrupt"] = 0
                assert self._counts == expected
            else:
                expected = {"e1": 1, "e2": 1, "hd": 1, "uhd": 1, "better": 1, "hold": 0}
                if self.archive:
                    expected["corrupt"] = 1
                assert self._counts == expected
