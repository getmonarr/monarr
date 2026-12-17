"""Isolated companion launcher for scripts/verify_globe.cjs."""
import argparse
from contextlib import closing
from http.client import HTTPConnection, HTTPException
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess as sp
import sys
import tempfile
import time

LO = '127.0.0.1'


def check(ok, what):
    if not ok:
        raise RuntimeError(what)


def free_port():
    with socket.socket() as s:
        s.bind((LO, 0))
        return s.getsockname()[1]


def write_config(root, port, token):
    q = json.dumps
    cfg = f"""[general]
data_dir = {q(str(root / 'data'))}
db_path = {q(str(root / 'data' / 'app.db'))}
shutdown_timeout_secs = 8
log_level = "warn"

[modules]
indexers = false
bt_external = false
usenet = false
media_tv = false
media_movies = false
media_subtitles = false
media_feeds = false
music_catalog = false
crossseed = false
guardian = false
racer = false
transcode = false
integrity = false
collections = false
policy_sync = false
requests = false
retention = false
notifications = false
live_tv = false
horizon = false
mediaserver = false
plex = false
web = true
mcp = false

[web]
bind_addr = {q(f'{LO}:{port}')}
auth_token = {q(token)}
auth_bypass_local_lan = false
enable_ui = true
enable_mcp_http = false
enable_sonarr_compat = false
enable_radarr_compat = false

[web.usenet_compat]
enabled = false

[storage]
download_roots = [{q(str(root / 'downloads'))}]
media_roots = [{q(str(root / 'media'))}]
staging_dir = {q(str(root / 'staging'))}

[globe]
enabled = true
auto_detect_wan_home = false
"""
    path = root / 'monarr.toml'
    path.write_text(cfg, encoding='utf-8')
    return path


def wait_live(port, token, proc, timeout=30):
    deadline = time.monotonic() + timeout
    headers = {'Authorization': f'Bearer {token}'}
    while time.monotonic() < deadline:
        check(proc.poll() is None, 'monarr exited before readiness')
        try:
            with closing(HTTPConnection(LO, port, timeout=3)) as conn:
                conn.request('GET', '/livez', headers=headers)
                res = conn.getresponse()
                res.read()
                if res.status == 200:
                    return
        except (OSError, HTTPException):
            pass
        time.sleep(0.2)
    raise RuntimeError('timeout waiting for monarr readiness')


def stop(proc):
    if proc is not None and proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=15)
        except sp.TimeoutExpired:
            proc.kill()
            proc.wait()


def main():
    parser = argparse.ArgumentParser(description='Isolated launcher for verify_globe.cjs')
    parser.add_argument('--binary', required=True, help='Path to the monarr binary')
    args = parser.parse_args()

    os.umask(0o077)
    binary = Path(args.binary)
    check(binary.is_file() and os.access(binary, os.X_OK), 'monarr binary missing or not executable')
    binary = binary.resolve(strict=True)

    helper = Path(__file__).resolve().with_name('verify_globe.cjs')
    check(helper.is_file(), 'missing verify_globe.cjs helper')

    with tempfile.TemporaryDirectory(prefix='monarr-globe-') as tmp_dir:
        root = Path(tmp_dir)
        for folder in ('data', 'downloads', 'media', 'staging', 'tmp'):
            (root / folder).mkdir(parents=True)

        port = free_port()
        token = secrets.token_hex(24)
        cfg_path = write_config(root, port, token)

        base_env = {
            'HOME': str(root),
            'TMPDIR': str(root / 'tmp'),
            'LC_ALL': 'C',
            'PATH': os.environ.get('PATH', '/usr/local/bin:/usr/bin:/bin'),
        }
        node_env = dict(base_env)
        for key in ('NODE_PATH', 'CHROME_BIN'):
            if key in os.environ:
                node_env[key] = os.environ[key]

        proc = None
        with open(root / 'monarr.log', 'wb') as log_file:
            try:
                proc = sp.Popen(
                    [str(binary), '-c', str(cfg_path), 'serve'],
                    stdin=sp.DEVNULL,
                    stdout=log_file,
                    stderr=log_file,
                    cwd=str(root),
                    env=base_env,
                )
                wait_live(port, token, proc)

                payload = json.dumps({'base': f'http://{LO}:{port}', 'token': token})
                res = sp.run(
                    ['node', str(helper), '--use-mock-keychain', '--password-store=basic'],
                    input=payload,
                    text=True,
                    cwd=str(root),
                    env=node_env,
                    timeout=90,
                )
                check(res.returncode == 0, f'verify_globe.cjs exited with status {res.returncode}')
            finally:
                stop(proc)

        check(proc is not None and proc.returncode == 0, 'monarr did not stop cleanly')


if __name__ == '__main__':
    try:
        main()
    except Exception as exc:
        msg = str(exc) if isinstance(exc, RuntimeError) else 'launcher failed'
        print('FAIL', type(exc).__name__, msg, file=sys.stderr)
        sys.exit(1)
