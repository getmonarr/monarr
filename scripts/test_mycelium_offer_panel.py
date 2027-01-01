"""Exercise the built member panel with a synthetic socket. No keys or wallet."""
import json
import os
from pathlib import Path
import pty
import select
import socket
import subprocess
import tempfile
import time
import unittest

PROGRAM = Path(os.environ.get("CARGO_TARGET_DIR") or (Path(__file__).resolve().parents[1] / "target")) / "debug/myceliumd"
SLOT = "12" * 16
OTHER = "34" * 16


class MemberPanel(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        # Keep first-launch binary validation separate from the live socket
        # and approval deadlines, as in verify_mycelium_services.
        with tempfile.TemporaryDirectory(prefix="panel-start-", dir="/tmp") as tmp:
            subprocess.run([PROGRAM, "--help"], cwd=tmp, check=True, timeout=180,
                           stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                           env=dict(HOME=tmp, TMPDIR=tmp, PATH="/usr/bin:/bin"))

    def exercise(self, interactive, *, browse=False):
        with tempfile.TemporaryDirectory(prefix="panel-", dir="/tmp") as tmp:
            path = str(Path(tmp) / "control.sock")
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as server:
                server.bind(path)
                os.chmod(path, 0o600)
                server.listen(1)
                server.settimeout(8)
                master, slave = pty.openpty()
                try:
                    child = subprocess.Popen([PROGRAM, "--socket", path, "ui"],
                                             stdin=slave if interactive else subprocess.PIPE,
                                             stdout=slave, stderr=slave, cwd=tmp,
                                             env=dict(HOME=tmp, TMPDIR=tmp, PATH="/usr/bin:/bin"))
                    try:
                        self.drive(server, master, child, interactive, browse)
                    finally:
                        if child.poll() is None:
                            child.kill()
                        child.wait()
                        if child.stdin:
                            child.stdin.close()
                finally:
                    os.close(slave)
                    os.close(master)

    def drive(self, server, master, child, interactive, browse):
        now = int(time.time())
        token = "dc" * 32
        terms = dict(id=SLOT, edition_id="ef" * 32, info_hash_v1="ab" * 20, size_bytes=65678,
                     files=3, file_index=1, verified_at_acceptance=2, rate_mbp_per_hour=167,
                     maximum_mbp=1, limited=True, batch=True, qualified_at=now,
                     latest_qualification=now + 120, term_end=now + 300,
                     valid_until=now + 60, confirmation_sha256=token, extra="private-value")
        preview = dict(ok=True, accepted=False, committed=False, expired=False, replayed=False, offer=terms)

        def reply(request, response):
            with server.accept()[0] as stream:
                stream.settimeout(5)
                with stream.makefile("rb") as reader:
                    self.assertEqual(json.loads(reader.readline(16384)), request)
                stream.sendall(json.dumps(response).encode() + b"\n")

        def prompt():
            output = bytearray()
            end = time.monotonic() + 8
            while not output.endswith("Mycelium › ".encode()):
                self.assertTrue(select.select([master], [], [], max(0, end - time.monotonic()))[0])
                output.extend(os.read(master, 4096))
            message = output.decode()
            for private in (token, "private-value", terms["edition_id"], terms["info_hash_v1"]):
                self.assertNotIn(private, message)
            return message

        def enter(text):
            os.write(master if interactive else child.stdin.fileno(), (text + "\n").encode())

        def operation(name, **kwargs):
            return dict(action="rewards", command=dict(operation=name, id=SLOT, **kwargs))

        def show_offer():
            enter(f"offer {SLOT}")
            reply(operation("offer"), preview)
            shown = prompt()
            self.assertIn("File 2 of 3", shown)
            self.assertIn("2 of 5 verified seeders at offer", shown)
            self.assertIn("Current availability unknown.", shown)
            self.assertIn("Maximum 1 mBP", shown)
            self.assertIn("167 mBP per verified hour", shown)
            self.assertEqual(f"accept {SLOT} confirm" in shown, interactive)

        status = dict(action="status")
        reply(status, dict(ok=True, service="myceliumd"))
        prompt()
        show_offer()
        if browse:
            # A matching offer on a read-only page cannot reuse the previous
            # confirmation. The panel must reject it without another RPC.
            summary = dict(terms)
            summary.pop("confirmation_sha256")
            page = dict(ok=True, offers=[dict(preview, offer=summary)], next=SLOT,
                        posted=False, transfer_started=False)
            enter("offers")
            reply(dict(action="rewards", command=dict(operation="offers", after=None)), page)
            shown = prompt()
            self.assertIn("2 of 5 verified seeders at offer", shown)
            self.assertIn("Endangered · Needs 3 more · 4× tier", shown)
            self.assertIn("Current availability unknown.", shown)
            self.assertIn("167 mBP per verified hour · Maximum 1 mBP", shown)
            self.assertIn(f"Review · offer {SLOT}", shown)
            self.assertIn(f"Next page · offers {SLOT}", shown)
            self.assertNotIn(" confirm", shown)
            enter(f"accept {SLOT} confirm")
            self.assertIn("Nothing signed", prompt())
            self.assertFalse(select.select([server], [], [], 0)[0])

            restored = dict(summary, id=OTHER, verified_at_acceptance=0)
            enter(f"offers {SLOT}")
            reply(dict(action="rewards", command=dict(operation="offers", after=SLOT)),
                  dict(page, offers=[dict(preview, offer=restored, accepted=True)], next=None))
            shown = prompt()
            self.assertIn("Restoration tier · No verified seeders · 5× tier", shown)
            self.assertIn(f"Consent recorded · offer {OTHER}", shown)
            self.assertNotIn("Funding receipt verified", shown)
            self.assertNotIn("Next page", shown)
            self.assertNotIn(" confirm", shown)
        elif interactive:
            enter("status")
            reply(status, dict(ok=True, service="myceliumd"))
            prompt()
        enter(f"accept {SLOT} confirm")
        self.assertIn("Nothing signed", prompt())
        if interactive:
            show_offer()
            enter(f"accept {OTHER} confirm")
            self.assertIn("Nothing signed", prompt())
            show_offer()
            enter(f"accept {SLOT} confirm")
            reply(operation("accept", confirm=token), dict(preview, accepted=True))
            self.assertIn("Consent signed", prompt())
            enter(f"commitment {SLOT}")
            reply(operation("commitment"), dict(preview, accepted=True, committed=True))
            self.assertIn("Funding receipt verified", prompt())
        enter("quit")
        self.assertEqual(child.wait(timeout=5), 0)
        self.assertFalse(select.select([server], [], [], 0)[0])

    def test_interactive_requires_matching_immediate_confirmation(self):
        self.exercise(True)

    def test_browsing_cancels_confirmation_and_pages_without_signing(self):
        self.exercise(True, browse=True)

    def test_piped_input_cannot_sign(self):
        self.exercise(False)


if __name__ == "__main__":
    unittest.main()
