"""Inspect and edit a paused native Usenet submission on isolated loopback.

No providers, existing credentials, external downloads or real media. Run
verify_retired_clients.py separately for rejected legacy configurations.
"""
import base64
import hashlib
import json
import os
import secrets
import socket
import subprocess
import sys
import tempfile
import time
from http.client import HTTPConnection
from pathlib import Path

from queue_mcp import verify_mcp
from verify_nzbget_retry import monarr_config

HOST = '127.0.0.1'
RAW = (b'<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">'
       b'<file poster="fixture@example.invalid" date="1600000000" subject="&quot;pack.rar&quot; yEnc (1/1)">'
       b'<groups><group>alt.binaries.test</group></groups><segments>'
       b'<segment number="1" bytes="6">retry-1@fixture.invalid</segment></segments></file></nzb>')
ENCODED = base64.b64encode(RAW).decode()
HASH = hashlib.sha256(RAW).hexdigest()[:40]


def check(ok, message):
    if not ok:
        raise RuntimeError(message)


def exercise(binary, root, kind):
    with socket.socket() as reserved:
        reserved.bind((HOST, 0))
        port = reserved.getsockname()[1]
    base = f'http://{HOST}:{port}'
    token, mcp_token = secrets.token_hex(24), secrets.token_hex(24)
    for name in ['complete', 'data', 'media/tv', 'media/movies', 'staging', 'tmp']:
        (root / name).mkdir(parents=True)
    config = monarr_config(root, port, token, None, None, mcp_token, native=True)
    (root / 'monarr.toml').write_text(config)
    endpoint = '/api/v1/transfers/' + HASH + '/usenet/usenet'

    def request(path, body=None):
        check(daemon.poll() is None, 'daemon stopped')
        conn = HTTPConnection(HOST, port, timeout=12)
        try:
            conn.request('POST' if body else 'GET', path, json.dumps(body) if body else None,
                         {'Content-Type':'application/json', 'Authorization':'Bearer ' + token})
            response = conn.getresponse()
            raw = response.read()
            check(200 <= response.status < 300, f'HTTP {response.status} on {path}')
            return json.loads(raw) if path != '/livez' else True
        finally:
            conn.close()

    def wait_for(fn, message):
        deadline = time.monotonic() + 25
        while time.monotonic() < deadline:
            try:
                if fn():
                    return
            except ConnectionRefusedError:
                pass
            time.sleep(.2)
        raise RuntimeError(message)

    env = dict(HOME=str(root), TMPDIR=str(root/'tmp'), LC_ALL='C', PATH='/usr/local/bin:/usr/bin:/bin')
    def run_daemon(restart):
        nonlocal daemon
        with (root / 'private.log').open('ab') as log, subprocess.Popen(
                [binary, '-c', 'monarr.toml', 'serve'], cwd=root, env=env, stdin=subprocess.DEVNULL,
                stdout=log, stderr=log) as daemon:
            try:
                wait_for(lambda: request('/livez'), 'readiness')
                if not restart:
                    added = request('/api/v1/transfers', dict(nzb_base64=ENCODED, preferred_backend='usenet',
                                                               category='tv', paused=True))
                    check(added['info_hash'] == HASH and added['instance_id'] == 'usenet', 'unknown instance')
                wait_for(lambda: any(r.get('info_hash') == HASH and r.get('state') == 'paused'
                                     for r in request('/api/v1/transfers')['transfers']), 'paused job missing')
                before = request(endpoint)
                check(before['schedule']['state'] == 'paused'
                      and set(before['actions']) == {'schedule', 'resume'}, 'unexpected job controls')
                if restart:
                    return before
                check(before['schedule']['priority'] != 37, 'fixture already has target priority')
                if kind == 'browser':
                    subprocess.run(['node', str(Path(__file__).with_name('retry_browser.cjs'))],
                                   input=json.dumps(dict(base=base, hash=HASH, token=token, native=True,
                                                         generation=before['generation'])), text=True,
                                   timeout=90, check=True)
                else:
                    print('PASS HTTP MCP', verify_mcp(base, mcp_token, 'usenet', HASH, action='schedule'))
                after = request(endpoint)
                check(after['schedule']['state'] == 'paused' and after['schedule']['priority'] == 37
                      and after['generation'] == before['generation'], 'incorrect update')
                return after
            finally:
                daemon.terminate()
                try:
                    daemon.wait(15)
                except subprocess.TimeoutExpired:
                    daemon.kill()
                    daemon.wait()

    daemon = None
    saved = run_daemon(False)
    check(run_daemon(True) == saved, 'native controls changed after restart')
    print('PASS', kind, 'native paused job, priority and generation survived restart')


def main():
    if len(sys.argv) != 3 or sys.argv[2] not in ('browser', 'mcp', 'both'):
        sys.exit('usage: verify_queue_consumers.py /path/to/monarr browser|mcp|both')
    binary = Path(sys.argv[1]).resolve(strict=True)
    os.umask(0o077)
    for kind in ['browser', 'mcp'] if sys.argv[2] == 'both' else [sys.argv[2]]:
        with tempfile.TemporaryDirectory(prefix='monarr-consumer-') as directory:
            exercise(binary, Path(directory).resolve(), kind)


if __name__ == '__main__':
    main()
