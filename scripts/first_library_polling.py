"""Opt-in native Usenet read-only compat polling during playback and cancellation."""

import base64
import hashlib
import http.client
import json
import secrets
import socketserver
import sys
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlencode


def sab_post(raw, port: int, fields: dict[str, str]):
    """Send an authenticated POST /sabnzbd/api request with form-encoded body only."""
    status, data, _ = raw(
        port,
        "POST",
        "/sabnzbd/api",
        urlencode(fields),
        {"Content-Type": "application/x-www-form-urlencoded"},
    )
    body = None
    if data:
        try:
            body = json.loads(data)
        except (ValueError, UnicodeDecodeError):
            body = None
    return status, body


def nzbget_post(raw, port: int, key: str, method: str, params, req_id=1):
    """Send an authenticated POST /nzbget/jsonrpc request with Basic auth header."""
    creds = base64.b64encode(f"monarr:{key}".encode()).decode()
    payload = json.dumps({"jsonrpc": "2.0", "method": method, "params": params, "id": req_id})
    status, data, _ = raw(
        port,
        "POST",
        "/nzbget/jsonrpc",
        payload,
        {
            "Content-Type": "application/json",
            "Authorization": f"Basic {creds}",
        },
    )
    body = None
    if data:
        try:
            body = json.loads(data)
        except (ValueError, UnicodeDecodeError):
            body = None
    return status, body


class _StallingHandler(socketserver.StreamRequestHandler):
    def handle(self):
        stalling = self.server.stalling
        write = self.wfile.write
        try:
            write(b"200 fixture ready\r\n")
            for line in self.rfile:
                parts = line.strip().split()
                if not parts:
                    continue
                cmd, args = parts[0].upper(), parts[1:]
                if cmd == b"BODY":
                    aid = args[0] if len(args) == 1 else b""
                    if aid == stalling.aid:
                        stalling.body_started.set()
                        if not stalling.release_body.wait(timeout=stalling.deadline_secs):
                            stalling.timed_out.set()
                        try:
                            write(b"430 cancelled\r\n")
                        except OSError:
                            pass
                        return
                    write(b"430 absent\r\n")
                elif cmd in (b"ARTICLE", b"STAT", b"HEAD"):
                    write(b"430 absent\r\n")
                elif cmd == b"QUIT":
                    write(b"205 Bye\r\n")
                    return
                else:
                    write(
                        {
                            b"GROUP": b"211 1 1 1 alt.binaries.test",
                            b"MODE": b"200 reader mode",
                            b"CAPABILITIES": b"101 Capabilities\r\nVERSION 2\r\nREADER\r\n.",
                            b"DATE": b"111 20261213000000",
                        }.get(cmd, b"500 unknown")
                        + b"\r\n"
                    )
        except OSError:
            pass
        except Exception:
            stalling.fault.set()


class StallingNews:
    """Loopback synthetic NNTP server that stalls BODY on a unique standalone NZB."""

    def __init__(self, deadline_secs: float = 30.0):
        self.deadline_secs = deadline_secs
        nonce = secrets.token_hex(8)
        aid_text = f"blocked-{nonce}@fixture.invalid"
        self.aid = f"<{aid_text}>".encode()
        self.nzb = (
            '<?xml version="1.0"?>'
            '<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">'
            f'<file poster="fixture@example.invalid" date="1600000000" '
            f'subject="&quot;Night.Ferry.S01E03.Blocked-{nonce}.mkv&quot; yEnc (1/1)">'
            "<groups><group>alt.binaries.test</group></groups><segments>"
            f'<segment number="1" bytes="4096">{aid_text}</segment>'
            "</segments></file></nzb>"
        ).encode()
        self.info_hash = hashlib.sha256(self.nzb).hexdigest()[:40]
        self.body_started = threading.Event()
        self.release_body = threading.Event()
        self.timed_out = threading.Event()
        self.fault = threading.Event()
        self.server = socketserver.ThreadingTCPServer(("127.0.0.1", 0), _StallingHandler)
        self.server.daemon_threads = True
        self.server.stalling = self


class PollPlaybackSession:
    """Runs concurrent 206 playback reads and read-only SABnzbd/NZBGet queue polling."""

    def __init__(
        self,
        raw,
        admin: str,
        compat_key: str,
        e2_file_id: str,
        expected_e2_bytes: bytes,
        fault: threading.Event,
        port: int = 8787,
    ):
        self.raw = raw
        self.admin = admin
        self.compat_key = compat_key
        self.e2_file_id = e2_file_id
        self.expected_e2_bytes = expected_e2_bytes
        self.fault = fault
        self.port = port
        self.range_start = 123 if len(expected_e2_bytes) > 778 else 0
        self.range_end = 778 if len(expected_e2_bytes) > 778 else max(0, len(expected_e2_bytes) // 2)

        self.reader_ready = threading.Event()
        self.in_blocked = threading.Event()
        self.cancelled = threading.Event()
        self.sab_visible = threading.Event()
        self.nzb_visible = threading.Event()
        self.post_cancel_read_done = threading.Event()
        self.stop_polling = threading.Event()
        self._lock = threading.Lock()

        self.sab_nzo_id: str | None = None
        self.nzb_id: int | None = None
        self.total_range_reads = 0
        self.during_blocked_reads = 0
        self.post_cancel_reads = 0
        self.sab_polls = 0
        self.nzb_polls = 0
        self.errors: list[tuple[str, object]] = []
        self._thread: threading.Thread | None = None

    def _record_error(self, tag: str, detail) -> None:
        with self._lock:
            self.errors.append((tag, detail))
        self.fault.set()
        self.reader_ready.set()
        self.sab_visible.set()
        self.nzb_visible.set()
        self.post_cancel_read_done.set()

    def _emit_failure_diagnostic(self, phase: str) -> None:
        with self._lock:
            errors = list(self.errors)
        print(
            "POLL_PLAYBACK_FAIL",
            f"phase={phase}",
            f"fault={int(self.fault.is_set())}",
            f"expected_len={self.range_end - self.range_start + 1}",
            f"total_len={len(self.expected_e2_bytes)}",
            f"errors={errors}",
            file=sys.stderr,
            flush=True,
        )

    def _perform_range_read(self) -> bool:
        url = f"/media/Videos/{self.e2_file_id}/stream"
        headers = {
            "Authorization": "Bearer " + self.admin,
            "Range": f"bytes={self.range_start}-{self.range_end}",
        }
        status, part, hdr = self.raw(self.port, "GET", url, headers=headers)
        if status != 206:
            self._record_error("range_status", status)
            return False
        expected_cr = f"bytes {self.range_start}-{self.range_end}/{len(self.expected_e2_bytes)}"
        if hdr.get("content-range") != expected_cr:
            self._record_error("range_header", len(self.expected_e2_bytes))
            return False
        if part != self.expected_e2_bytes[self.range_start : self.range_end + 1]:
            self._record_error("range_mismatch", len(part))
            return False
        return True

    def _poll_sab(self) -> bool:
        status, body = sab_post(
            self.raw,
            self.port,
            {"apikey": self.compat_key, "mode": "queue", "output": "json"},
        )
        if status != 200:
            self._record_error("sab_status", status)
            return False
        if not isinstance(body, dict) or not isinstance(body.get("queue"), dict):
            self._record_error("sab_shape", status)
            return False
        slots = body["queue"].get("slots")
        if not isinstance(slots, list):
            self._record_error("sab_slots", type(slots).__name__)
            return False
        for slot in slots:
            if not isinstance(slot, dict):
                continue
            if slot.get("status") in ("Downloading", "Queued"):
                nzo_id = slot.get("nzo_id")
                if isinstance(nzo_id, str) and nzo_id.startswith("SABnzbd_nzo_"):
                    if self.sab_nzo_id is None:
                        self.sab_nzo_id = nzo_id
                    self.sab_visible.set()
        return True

    def _poll_nzbget(self) -> bool:
        status, body = nzbget_post(self.raw, self.port, self.compat_key, "listgroups", [0])
        if status != 200:
            self._record_error("nzbget_status", status)
            return False
        if not isinstance(body, dict) or not isinstance(body.get("result"), list):
            self._record_error("nzbget_shape", status)
            return False
        for row in body["result"]:
            if not isinstance(row, dict):
                continue
            if row.get("Status") in ("DOWNLOADING", "QUEUED"):
                nzb_id = row.get("NZBID")
                if isinstance(nzb_id, int) and nzb_id > 0:
                    if self.nzb_id is None:
                        self.nzb_id = nzb_id
                    self.nzb_visible.set()
        return True

    def _loop(self) -> None:
        try:
            while not self.stop_polling.is_set() and not self.fault.is_set():
                if not self._perform_range_read():
                    break
                if not self._poll_sab():
                    break
                if not self._poll_nzbget():
                    break
                self.reader_ready.set()
                with self._lock:
                    self.total_range_reads += 1
                    self.sab_polls += 1
                    self.nzb_polls += 1
                    if self.in_blocked.is_set() and not self.cancelled.is_set():
                        self.during_blocked_reads += 1
                    if self.cancelled.is_set():
                        self.post_cancel_reads += 1
                        self.post_cancel_read_done.set()
        except Exception as err:
            self._record_error("exc", type(err).__name__)

    def start(self) -> None:
        url = f"/media/Videos/{self.e2_file_id}/stream"
        assert self.raw(self.port, "GET", url)[0] == 401
        self._thread = threading.Thread(target=self._loop, daemon=True)
        self._thread.start()
        if not self.reader_ready.wait(timeout=15):
            self._emit_failure_diagnostic("start_timeout")
            raise AssertionError("reader_ready timeout")
        if self.errors or self.fault.is_set():
            self._emit_failure_diagnostic("start")
            raise AssertionError("poll playback start failed")

    def mark_blocked_active(self) -> None:
        self.in_blocked.set()

    def wait_visible(self, timeout: float = 20.0) -> tuple[str, int]:
        if not self.sab_visible.wait(timeout=timeout):
            self._emit_failure_diagnostic("wait_sab_visible")
            raise AssertionError("sab_visible timeout")
        if not self.nzb_visible.wait(timeout=timeout):
            self._emit_failure_diagnostic("wait_nzb_visible")
            raise AssertionError("nzb_visible timeout")
        if self.errors or self.fault.is_set():
            self._emit_failure_diagnostic("wait_visible")
            raise AssertionError("poll playback wait_visible failed")
        assert self.sab_nzo_id is not None and self.nzb_id is not None
        return self.sab_nzo_id, self.nzb_id

    def mark_cancelled(self) -> None:
        self.cancelled.set()
        if not self.post_cancel_read_done.wait(timeout=15):
            self._emit_failure_diagnostic("mark_cancelled_timeout")
            raise AssertionError("post_cancel_read_done timeout")

    def finish(self) -> dict[str, int]:
        self.stop_polling.set()
        if self._thread is not None:
            self._thread.join(timeout=15)
            if self._thread.is_alive():
                self._emit_failure_diagnostic("finish_join")
                raise AssertionError("poll thread alive")
        if self.errors or self.fault.is_set():
            self._emit_failure_diagnostic("finish")
            raise AssertionError("poll playback finish failed")
        if (
            self.total_range_reads < 3
            or self.during_blocked_reads < 1
            or self.post_cancel_reads < 1
            or self.sab_polls < 2
            or self.nzb_polls < 2
        ):
            self._emit_failure_diagnostic("finish_counts")
            raise AssertionError("poll playback counts below minimum")
        return {
            "range_reads": self.total_range_reads,
            "during_blocked_reads": self.during_blocked_reads,
            "post_cancel_reads": self.post_cancel_reads,
            "sab_polls": self.sab_polls,
            "nzb_polls": self.nzb_polls,
        }


def check_readonly_and_policy(
    raw,
    admin: str,
    compat_key: str,
    nzo_id: str,
    nzb_id: int,
    sample_nzb: bytes,
    port: int = 8787,
) -> None:
    """Exercise policy rejections and read-only denied mutations on SABnzbd and NZBGet endpoints."""
    # Query parameters must be rejected (POST body/header only).
    status, _, _ = raw(
        port,
        "POST",
        "/sabnzbd/api?mode=queue",
        urlencode({"apikey": compat_key, "mode": "queue", "output": "json"}),
        {"Content-Type": "application/x-www-form-urlencoded"},
    )
    assert status == 400, status

    status, _, _ = raw(
        port,
        "POST",
        "/nzbget/jsonrpc?x=1",
        json.dumps({"jsonrpc": "2.0", "method": "listgroups", "params": [0], "id": 1}),
        {
            "Content-Type": "application/json",
            "Authorization": "Basic " + base64.b64encode(f"monarr:{compat_key}".encode()).decode(),
        },
    )
    assert status == 400, status

    # Wrong credential or admin token must be rejected with 401.
    for bad_key in ("wrong-key", admin):
        s_sab, _ = sab_post(raw, port, {"apikey": bad_key, "mode": "queue", "output": "json"})
        assert s_sab == 401, s_sab
        s_nzb, _ = nzbget_post(raw, port, bad_key, "listgroups", [0])
        assert s_nzb == 401, s_nzb

    # Verified handoff is disabled; monarr_output must be refused.
    s_out, _ = sab_post(
        raw,
        port,
        {
            "apikey": compat_key,
            "mode": "monarr_output",
            "nzo_id": nzo_id,
            "marker": "monarr_" + "0" * 32,
            "info_hash": "0" * 40,
        },
    )
    assert s_out == 404, s_out

    # Read-only denied mutations return definitive negative acknowledgement.
    for action in ("pause", "resume"):
        st, body = sab_post(
            raw,
            port,
            {"apikey": compat_key, "mode": "queue", "name": action, "value": nzo_id, "output": "json"},
        )
        assert st == 200 and body == {"status": False, "nzo_ids": []}, (action, st, body)

    for action in ("GroupPause", "GroupResume"):
        st, body = nzbget_post(raw, port, compat_key, "editqueue", [action, "", [nzb_id]])
        assert st == 200 and body.get("result") is False, (action, st, body)

    st, body = nzbget_post(
        raw,
        port,
        compat_key,
        "append",
        [
            "monarr_" + "0" * 32 + ".nzb",
            base64.b64encode(sample_nzb).decode(),
            "tv",
            0,
            False,
            False,
            "",
            0,
            "SCORE",
            False,
            [],
        ],
    )
    assert st == 200 and body.get("result") == 0, (st, body)


def assert_queue_clean(raw, compat_key: str, nzo_id: str, nzb_id: int, port: int = 8787) -> None:
    """Assert cancelled job is absent from SABnzbd queue and NZBGet listgroups while hold stays paused."""
    st_sab, sab_body = sab_post(
        raw, port, {"apikey": compat_key, "mode": "queue", "output": "json"}
    )
    assert st_sab == 200, st_sab
    sab_slots = sab_body["queue"]["slots"]
    assert all(s.get("nzo_id") != nzo_id for s in sab_slots)
    assert all(s.get("status") not in ("Downloading", "Queued") for s in sab_slots)
    assert any(s.get("status") == "Paused" for s in sab_slots)

    st_nzb, nzb_body = nzbget_post(raw, port, compat_key, "listgroups", [0])
    assert st_nzb == 200, st_nzb
    nzb_rows = nzb_body["result"]
    assert all(r.get("NZBID") != nzb_id for r in nzb_rows)
    assert all(r.get("Status") not in ("DOWNLOADING", "QUEUED") for r in nzb_rows)
    assert any(r.get("Status") == "PAUSED" for r in nzb_rows)


class _PollingRegressionTests(unittest.TestCase):
    """Focused offline regressions for StallingNews, PollPlaybackSession, and read-only checks."""

    @staticmethod
    def _raw(port, method, path, body=None, headers=None):
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
        try:
            conn.request(method, path, body, headers or {})
            reply = conn.getresponse()
            return reply.status, reply.read(), {k.lower(): v for k, v in reply.getheaders()}
        finally:
            conn.close()

    def test_stalling_news_body_event_and_deadline(self):
        import socket

        stalling = StallingNews(deadline_secs=0.2)
        t = threading.Thread(target=stalling.server.serve_forever, daemon=True)
        t.start()
        try:
            port = stalling.server.server_address[1]
            with socket.create_connection(("127.0.0.1", port), timeout=5) as sock:
                f = sock.makefile("rw", encoding="ascii", newline="\r\n")
                assert f.readline().startswith("200 ")
                f.write("BODY " + stalling.aid.decode() + "\r\n")
                f.flush()
                assert stalling.body_started.wait(timeout=2)
                assert not stalling.release_body.is_set()
                assert f.readline().startswith("430 ")
                assert stalling.timed_out.is_set()
            assert not stalling.fault.is_set()
        finally:
            stalling.server.shutdown()
            stalling.server.server_close()

    def test_poll_playback_and_readonly_policy(self):
        e2_bytes = b"M" * 2048
        admin = "admin-secret"
        compat_key = "compat-secret"
        cancelled = threading.Event()

        class MockHandler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def _send_json(self, code, obj):
                data = json.dumps(obj).encode()
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_GET(self):
                if self.path != "/media/Videos/e2-id/stream":
                    return self._send_json(404, {})
                if self.headers.get("Authorization") != f"Bearer {admin}":
                    return self._send_json(401, {})
                rng = self.headers.get("Range")
                assert rng == "bytes=123-778"
                part = e2_bytes[123:779]
                self.send_response(206)
                self.send_header("Content-Range", f"bytes 123-778/{len(e2_bytes)}")
                self.send_header("Content-Length", str(len(part)))
                self.end_headers()
                self.wfile.write(part)

            def do_POST(self):
                size = int(self.headers.get("Content-Length", 0))
                body = self.rfile.read(size)
                if "?" in self.path:
                    return self._send_json(400, {"error": "query params"})
                if self.path == "/sabnzbd/api":
                    from urllib.parse import parse_qs

                    form = {k: v[0] for k, v in parse_qs(body.decode()).items()}
                    if form.get("apikey") != compat_key:
                        return self._send_json(401, {})
                    if form.get("mode") == "monarr_output":
                        return self._send_json(404, {})
                    if form.get("name") in ("pause", "resume"):
                        return self._send_json(200, {"status": False, "nzo_ids": []})
                    slots = [{"nzo_id": "SABnzbd_nzo_1", "status": "Paused"}]
                    if not cancelled.is_set():
                        slots.append({"nzo_id": "SABnzbd_nzo_2", "status": "Downloading"})
                    return self._send_json(200, {"queue": {"noofslots": len(slots), "slots": slots}})
                if self.path == "/nzbget/jsonrpc":
                    expected_auth = "Basic " + base64.b64encode(f"monarr:{compat_key}".encode()).decode()
                    if self.headers.get("Authorization") != expected_auth:
                        return self._send_json(401, {})
                    rpc = json.loads(body)
                    if not isinstance(rpc, dict):
                        return self._send_json(400, {"error": "invalid rpc"})
                    allowed_keys = {"jsonrpc", "method", "id", "params"}
                    if not set(rpc.keys()).issubset(allowed_keys) or not {"method", "id", "params"}.issubset(rpc.keys()):
                        return self._send_json(400, {"error": "invalid rpc fields"})
                    versioned = False
                    if "jsonrpc" in rpc:
                        if rpc["jsonrpc"] != "2.0":
                            return self._send_json(400, {"error": "unsupported RPC version"})
                        versioned = True
                    if rpc["method"] == "editqueue":
                        reply = {"result": False, "id": rpc["id"]}
                    elif rpc["method"] == "append":
                        reply = {"result": 0, "id": rpc["id"]}
                    else:
                        rows = [{"NZBID": 1, "Status": "PAUSED"}]
                        if not cancelled.is_set():
                            rows.append({"NZBID": 2, "Status": "DOWNLOADING"})
                        reply = {"result": rows, "id": rpc["id"]}
                    if versioned:
                        reply["version"] = "1.1"
                    return self._send_json(200, reply)
                return self._send_json(404, {})

        srv = ThreadingHTTPServer(("127.0.0.1", 0), MockHandler)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        try:
            port = srv.server_address[1]
            fault = threading.Event()
            session = PollPlaybackSession(
                self._raw, admin, compat_key, "e2-id", e2_bytes, fault, port=port
            )
            session.start()
            session.mark_blocked_active()
            nzo_id, nzb_id = session.wait_visible(timeout=5)
            assert nzo_id == "SABnzbd_nzo_2" and nzb_id == 2
            check_readonly_and_policy(
                self._raw, admin, compat_key, nzo_id, nzb_id, b"<nzb/>", port=port
            )
            cancelled.set()
            assert_queue_clean(self._raw, compat_key, nzo_id, nzb_id, port=port)
            session.mark_cancelled()
            stats = session.finish()
            assert stats["during_blocked_reads"] >= 1
            assert stats["post_cancel_reads"] >= 1
        finally:
            srv.shutdown()
            srv.server_close()

    def test_poll_playback_failure_emits_sanitized_stderr_diagnostic(self):
        import contextlib
        import io

        e2_bytes = b"M" * 2048
        admin = "admin-secret-token"
        compat_key = "compat-secret-token"

        class FailingNzbgetHandler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def _send_json(self, code, obj):
                data = json.dumps(obj).encode()
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_GET(self):
                if self.headers.get("Authorization") != f"Bearer {admin}":
                    return self._send_json(401, {})
                part = e2_bytes[123:779]
                self.send_response(206)
                self.send_header("Content-Range", f"bytes 123-778/{len(e2_bytes)}")
                self.send_header("Content-Length", str(len(part)))
                self.end_headers()
                self.wfile.write(part)

            def do_POST(self):
                size = int(self.headers.get("Content-Length", 0))
                self.rfile.read(size)
                if self.path == "/sabnzbd/api":
                    return self._send_json(200, {"queue": {"noofslots": 0, "slots": []}})
                if self.path == "/nzbget/jsonrpc":
                    return self._send_json(400, {"error": "bad-secret-body"})
                return self._send_json(404, {})

        srv = ThreadingHTTPServer(("127.0.0.1", 0), FailingNzbgetHandler)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        try:
            port = srv.server_address[1]
            fault = threading.Event()
            session = PollPlaybackSession(
                self._raw, admin, compat_key, "e2-id-secret", e2_bytes, fault, port=port
            )
            buf = io.StringIO()
            with contextlib.redirect_stderr(buf):
                with self.assertRaises(AssertionError):
                    session.start()
            diag = buf.getvalue()
            self.assertIn("POLL_PLAYBACK_FAIL", diag)
            self.assertIn("phase=start", diag)
            self.assertIn("('nzbget_status', 400)", diag)
            self.assertIn("expected_len=656", diag)
            self.assertIn("total_len=2048", diag)
            self.assertNotIn(admin, diag)
            self.assertNotIn(compat_key, diag)
            self.assertNotIn("e2-id-secret", diag)
            self.assertNotIn("bad-secret-body", diag)
        finally:
            srv.shutdown()
            srv.server_close()


if __name__ == "__main__":
    unittest.main()
