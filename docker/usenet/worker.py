"""Networkless Docker worker for platforms that disallow nested namespaces.

The only writable mount is a private scratch volume. Never mount the library,
credentials, daemon socket, or download root in this container.
"""
import json
import os
import re
import resource
import selectors
import signal
import socket
import stat
import struct
import subprocess
import time
from pathlib import Path

ROOT = Path("/jobs")
SOCKET = ROOT / "worker.sock"
TOOLS = {"bsdtar": "/usr/bin/bsdtar", "par2": "/usr/bin/par2"}


def safe_name(name):
    return (isinstance(name, str) and 0 < len(name) <= 255
            and name not in (".", "..") and not name.startswith(("-", "@"))
            and not any(c in name for c in "/\\\0\r\n"))


def command(req):
    directory = req["dir"]
    if not re.fullmatch(r"\.processing-[A-Za-z0-9_-]{4,64}", directory):
        raise ValueError
    work = ROOT / directory
    if not stat.S_ISDIR(work.lstat().st_mode):
        raise ValueError
    tool, args = req["tool"], req["args"]
    if not isinstance(args, list) or not all(isinstance(arg, str) for arg in args):
        raise ValueError
    if tool == "par2":
        if (len(args) != 4 or args[0] not in ("verify", "repair")
                or args[1:3] != ["-q", "-m256"] or not safe_name(args[3])
                or not args[3].lower().endswith(".par2")
                or req["write"] != (args[0] == "repair")):
            raise ValueError
    elif tool == "bsdtar":
        listing = len(args) == 2 and args[0] in ("-tf", "-tvf")
        extract = (len(args) == 4 and args[0] == "-xOf" and args[2] == "--"
                   and all(safe_name(p) for p in args[3].split("/")))
        if not (listing or extract) or req["write"] or not safe_name(args[1]):
            raise ValueError
    else:
        raise ValueError
    for entry in work.iterdir():
        meta = entry.lstat()
        if not stat.S_ISREG(meta.st_mode) or meta.st_nlink != 1:
            raise ValueError
    return work, [TOOLS[tool], *args]


def handle(client):
    client.settimeout(10)
    with client.makefile("rb") as reader:
        data = reader.readline(8194)
    if len(data) > 8193 or not data.endswith(b"\n"):
        raise ValueError
    req = json.loads(data)
    work, argv = command(req)
    remaining = int(req["limit"])
    if not 0 <= remaining <= 2**63 - 1:
        raise ValueError
    child = subprocess.Popen(argv, cwd=work, stdin=subprocess.DEVNULL,
                             stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                             env={"LC_ALL": "C", "OMP_NUM_THREADS": "1"},
                             start_new_session=True)
    try:
        deadline = time.monotonic() + 1800
        with selectors.DefaultSelector() as sel:
            sel.register(client, selectors.EVENT_READ)
            sel.register(child.stdout, selectors.EVENT_READ)
            while time.monotonic() < deadline:
                for key, _ in sel.select(1):
                    if key.fileobj is client:
                        return  # disconnect or unexpected input
                    chunk = os.read(child.stdout.fileno(), 16384)
                    if not chunk:
                        status = child.wait(timeout=5)
                        client.sendall(struct.pack("!IB", 0, status if status >= 0 else 255))
                        return
                    remaining -= len(chunk)
                    if remaining < 0:
                        return
                    client.sendall(struct.pack("!I", len(chunk)) + chunk)
    finally:
        if child.poll() is None:
            os.killpg(child.pid, signal.SIGKILL)
        child.wait()
        child.stdout.close()


def main():
    if os.getuid() == 0 or ROOT.stat().st_mode & 0o077:
        raise SystemExit("Use a non-root UID and a private /jobs directory (0700)")
    os.umask(0o077)
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    resource.setrlimit(resource.RLIMIT_FSIZE, (64 * 1024**3, 64 * 1024**3))
    if SOCKET.is_socket():
        SOCKET.unlink()
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
        listener.bind(str(SOCKET))
        listener.listen(1)
        while True:
            client, _ = listener.accept()
            with client:
                try:
                    handle(client)
                except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError):
                    print("Worker rejected request or helper failed", flush=True)


if __name__ == "__main__":
    main()
