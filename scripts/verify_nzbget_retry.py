"""Historical fixture for releases supporting remote NZBGet queues.

For current native browser and MCP checks run verify_queue_consumers.py.
verify_retired_clients.py checks that legacy configurations remain rejected.
"""
from pathlib import Path
from http.server import BaseHTTPRequestHandler, HTTPServer
from http.client import HTTPConnection, HTTPException
from contextlib import closing, ExitStack
import base64, hashlib, json, os, re, secrets, shutil, socket, socketserver
import sqlite3, subprocess as sp, sys, tempfile, threading, time, zlib

LO = '127.0.0.1'
ARTICLE = 'retry-1@fixture.invalid'
ARCHIVE = 'pack.7z'
MOVIE = 'Night.Ferry.S01E01.mkv'
PAYLOAD = hashlib.shake_256(b'Monarr disposable P06 unpack').digest(16384)
CHILDREN, CALLS, MUTATIONS, BLOCKED = [], [], [], []
ARMED = None
INTERRUPTED = threading.Event()
MCP_TOKEN = None
MONARR_BIN, NZBGET_BIN = '/work/monarr', '/work/nzbget'
SANDBOX = []
BROWSER = Path(__file__).resolve().with_name('retry_browser.cjs')


def check(ok, what):
    if not ok:
        raise RuntimeError(what)


def free_port():
    with socket.socket() as s:
        s.bind((LO, 0))
        return s.getsockname()[1]


def build_fixture(tool):
    Path(MOVIE).write_bytes(PAYLOAD)
    def run(*args):
        return sp.run([*SANDBOX, tool, *args], stdin=sp.DEVNULL, stdout=sp.PIPE,
                      stderr=sp.STDOUT, timeout=12, env=ENV)
    check(run('a', '-t7z', '-mx=0', '-y', ARCHIVE, MOVIE).returncode == 0,
          'compatible 7z could not generate fixture')
    good = Path(ARCHIVE).read_bytes()
    check(good.count(PAYLOAD) == 1 and run('t', ARCHIVE).returncode == 0,
          'cannot verify uncompressed test archive')
    offset = good.index(PAYLOAD) + 64
    bad = good[:offset] + bytes([good[offset] ^ 1]) + good[offset + 1:]
    Path('broken.7z').write_bytes(bad)
    broken = run('t', 'broken.7z')
    check(broken.returncode == 2 and b'CRC' in broken.stdout,
          'fixture did not produce a deterministic CRC failure')
    return good, bad, offset


def yenc(data):
    out = bytearray(f'=ybegin line=128 size={len(data)} name={ARCHIVE}\r\n'.encode())
    for i in range(0, len(data), 60):
        for byte in data[i:i+60]:
            b = (byte + 42) % 256
            if b in (0, 9, 10, 13, 32, 46, 61):
                out.extend([61, (b + 64) % 256])
            else:
                out.append(b)
        out.extend(b'\r\n')
    return bytes(out) + f'=yend size={len(data)} crc32={zlib.crc32(data):08x}\r\n'.encode()


class NNTP(socketserver.StreamRequestHandler):
    def handle(self):
        write = self.wfile.write
        write(b'200 fixture ready\r\n')
        for line in self.rfile:
            cmd, *args = line.strip().split()
            cmd = cmd.upper()
            if cmd in (b'BODY', b'ARTICLE', b'STAT', b'HEAD'):
                if args != [f'<{ARTICLE}>'.encode()] or ARMED is not None:
                    BLOCKED.append('unexpected article request')
                    write(b'430 absent\r\n')
                    continue
                code = {b'BODY':222, b'ARTICLE':220, b'HEAD':221, b'STAT':223}[cmd]
                write(f'{code} 0 <{ARTICLE}> ok\r\n'.encode())
                if cmd == b'STAT':
                    continue
                if cmd in (b'ARTICLE', b'HEAD'):
                    write(f'Message-ID: <{ARTICLE}>\r\nSubject: {ARCHIVE}\r\n'.encode())
                    if cmd == b'ARTICLE':
                        write(b'\r\n')
                if cmd != b'HEAD':
                    CALLS.append(cmd)
                    write(BODY)
                write(b'.\r\n')
            elif cmd == b'QUIT':
                write(b'205 Bye\r\n')
                return
            else:
                write({b'GROUP':b'211 1 1 1 alt.binaries.test', b'MODE':b'200 reader mode',
                       b'CAPABILITIES':b'101 Capabilities\r\nVERSION 2\r\nREADER\r\n.',
                       b'DATE':b'111 20261211000000'}.get(cmd,b'500 unknown') + b'\r\n')


def http(port, path, auth, body=None):
    with closing(HTTPConnection(LO, port, timeout=12)) as conn:
        conn.request('POST' if body is not None else 'GET', path, body,
                     {'Authorization':auth,'Content-Type':'application/json'})
        res = conn.getresponse()
        return res.status, res.read()


def rpc(method, args):
    check(REF.poll() is None, 'nzbget stopped')
    status, body = http(REF_PORT, '/jsonrpc', BASIC, json.dumps(dict(method=method,params=args,id=1)))
    check(status == 200, 'reference read failed')
    return json.loads(body)['result']


class Proxy(BaseHTTPRequestHandler):
    """Forward only pinned operations unchanged, count writes, never retry."""
    def log_message(self, *args):
        pass

    def do_POST(self):
        try:
            check(self.path == '/jsonrpc' and self.headers.get('Authorization') == BASIC,
                  'unexpected destination or auth')
            raw = self.rfile.read(int(self.headers['Content-Length']))
            msg = json.loads(raw)
            method, params = msg['method'], msg['params']
            if method == 'append':
                check(not MUTATIONS and ARMED is None and params[1] == ENCODED and params[2] == 'tv',
                      'invalid or repeated submission')
                MUTATIONS.append('append')
            elif method == 'editqueue':
                check(ARMED is not None and MUTATIONS == ['append']
                      and params == ['HistoryProcess','',[ARMED]], 'unsafe edit')
                MUTATIONS.append('HistoryProcess')
            else:
                check(method in ('version','listgroups','listfiles','history','status'), 'unknown method')
            status, data = http(REF_PORT, self.path, BASIC, raw)
            if method == 'editqueue' and '--interrupt-retry' in sys.argv:
                # Only the disposable daemon we started can be interrupted.
                # NZBGet has accepted HistoryProcess. Do not let the reply
                # or a subsequent observation reach Monarr before shutdown.
                check(status == 200 and json.loads(data).get('result') is True,
                      'processing command was not confirmed by NZBGet')
                check(MON in CHILDREN and MON.poll() is None and not INTERRUPTED.is_set(),
                      'missing disposable daemon')
                MON.kill()
                check(MON.wait(timeout=5) == -9, 'interruption did not stop daemon')
                INTERRUPTED.set()
                self.close_connection = True
                return
        except Exception:
            BLOCKED.append('RPC guard')
            self.send_error(403)
            return
        self.send_response(status)
        self.send_header('Content-Type','application/json')
        self.send_header('Content-Length',str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def api(path, body=None, expected=200):
    check(MON.poll() is None, 'monarr stopped')
    code, raw = http(WEB_PORT, path, 'Bearer ' + TOKEN,
                     json.dumps(body) if body is not None else None)
    check(code == expected or (expected == 200 and 200 <= code < 300),
          f'Monarr HTTP {code} expected {expected}')
    if expected == 200 and path != '/livez':
        return json.loads(raw)
    return True


def wait(label, fn, timeout=35):
    until = time.monotonic() + timeout
    while time.monotonic() < until:
        check(not BLOCKED, 'safety guard tripped')
        try:
            result = fn()
            if result:
                return result
        except (OSError, HTTPException):
            pass
        time.sleep(.2)
    raise RuntimeError('timeout waiting for ' + label)


def launch(*cmd):
    p = sp.Popen([*SANDBOX, *cmd], stdin=sp.DEVNULL, stdout=LOG, stderr=LOG, env=ENV)
    CHILDREN.append(p)
    return p


def stop(p):
    if p.poll() is None:
        p.terminate()
        try:
            p.wait(timeout=15)
        except sp.TimeoutExpired:
            p.kill()
            p.wait()


def boot():
    global MON
    MON = launch(MONARR_BIN, '-c', 'monarr.toml', 'serve')
    wait('Monarr readiness', lambda: api('/livez'))


def write_configs(nntp, proxy, tool, delivery=None):
    Path('nzbget.conf').write_text(f"""MainDir={ROOT}/ref
DestDir={ROOT}/complete
InterDir=
DiskSpace=64
ControlIP=127.0.0.1
ControlPort={REF_PORT}
ControlUsername=monarr
ControlPassword={PASSWORD}
WriteLog=none
OutputMode=loggable
ParCheck=manual
DirectUnpack=no
Unpack=yes
UnpackCleanupDisk=no
SevenZipCmd={tool}
Server1.Host=127.0.0.1
Server1.Port={nntp}
Server1.Connections=1
Category1.Name=tv
Category1.DestDir={ROOT}/complete/tv
""")
    config = monarr_config(ROOT, WEB_PORT, TOKEN, proxy, PASSWORD, MCP_TOKEN)
    Path('monarr.toml').write_text(delivery.configure(config) if delivery else config)


def monarr_config(root, port, token, proxy, password, mcp_token=None, *, native=False):
    enabled = 'true' if mcp_token else 'false'
    mcp_config = f"""[mcp]
enable_http=true
http_path="/mcp"
auth_token="{mcp_token}"
toolsets=["transfers"]
read_only=false
require_explicit_confirm_for_destructive=true
fence_untrusted_data=true""" if mcp_token else ''
    common = f"""
[general]
data_dir="{root}/data"
db_path="{root}/data/app.db"
shutdown_timeout_secs=8
log_level="warn"
[modules]
indexers=false
bt_external=false
usenet=true
media_tv=true
media_movies=true
media_subtitles=false
media_feeds=false
crossseed=false
guardian=false
racer=false
transcode=false
integrity=false
collections=false
policy_sync=false
requests=false
retention=false
notifications=false
live_tv=false
horizon=false
mediaserver=false
plex=false
web=true
mcp={enabled}
[web]
bind_addr="127.0.0.1:{port}"
auth_token="{token}"
auth_bypass_local_lan=false
enable_mcp_http={enabled}
{mcp_config}
[web.usenet_compat]
enabled=false
[storage]
download_roots=["{root}/complete"]
media_roots=["{root}/media"]
staging_dir="{root}/staging"
[clients]
default_backend="usenet"
sync_interval_secs=1
[media]
tv_root="{root}/media/tv"
movie_root="{root}/media/movies"
auto_import_on_complete=false
tv_automation_enabled=false
[globe]
enabled=false
auto_detect_wan_home=false
[usenet]
"""
    if native:
        return common + f"""default_instance="usenet"
download_dir="{root}/complete"
"""
    return common + f"""
default_instance="fixture"
[[usenet.queues]]
id="fixture"
enabled=true
driver="nzbget"
url="http://127.0.0.1:{proxy}"
username="monarr"
password="{password}"
categories=["tv"]
local_root="{root}/complete"
remote_root="{root}/complete"
read_only=false
verified_handoff=false
poll_interval_secs=2
"""


def check_history(done=False):
    rows = rpc('history', [False])
    if not rows:
        return None
    check(len(rows) == 1, 'unexpected history cardinality')
    r = rows[0]
    if done and r.get('Status') == 'FAILURE/UNPACK':
        return None
    ident, marker = r.get('NZBID'), r.get('NZBName')
    check(isinstance(ident, int) and ident > 0 and re.fullmatch('monarr_[0-9a-f]{32}', marker or ''),
          'unexpected NZB identity')
    target = ROOT / 'complete' / 'tv' / marker
    expected = dict(Status='SUCCESS/UNPACK' if done else 'FAILURE/UNPACK',
                    UnpackStatus='SUCCESS' if done else 'FAILURE', NZBFilename=marker+'.nzb',
                    ID=ident, DupeKey=marker, Name=marker, Category='tv', Kind='NZB', URL='',
                    TotalArticles=1, SuccessArticles=1, FailedArticles=0, RemainingFileCount=0,
                    FileCount=1, FileSizeHi=0, FileSizeLo=len(BAD), Health=1000,
                    DestDir=str(target), ScriptStatuses=[], ScriptStatus='NONE',
                    Parameters=[{'Name':'*Unpack:', 'Value':'yes'}], DeleteStatus='NONE',
                    MarkStatus='NONE', Deleted=False, ExParStatus='NONE', MoveStatus='NONE')
    mismatches = [k for k, v in expected.items() if r.get(k) != v]
    if r.get('ParStatus') not in ('NONE','SUCCESS') or r.get('FinalDir') not in ('',str(target)):
        mismatches.append('par or final directory')
    print('NZBGet', {k:r.get(k) for k in ('Status','UnpackStatus','MoveStatus','ParStatus',
           'TotalArticles','SuccessArticles','FailedArticles','RemainingFileCount','FileSizeLo',
           'ScriptStatus','RetryData','HistoryTime')}, 'mismatches', mismatches)
    check(not mismatches and r['HistoryTime'] > 0 and not rpc('listgroups', [0]),
          'independent history proof failed')
    check(len(CALLS) == 1 and not BLOCKED and target.resolve() == target, 'unexpected activity or target')
    return ident, marker, target, r['HistoryTime']


def local(state):
    rows = api('/api/v1/transfers')['transfers']
    return len(rows) == 1 and rows[0]['instance_id'] == 'fixture' and rows[0]['state'] == state


def exercise(delivery=None):
    global REF, ARMED
    REF = launch(NZBGET_BIN,'-c',str(ROOT/'nzbget.conf'),'-s')
    check(wait('reference readiness', lambda: rpc('version', [])) == '26.3', 'wrong reference version')
    check(rpc('history',[False]) == [] and rpc('listgroups',[0]) == [], 'queue was not empty')
    boot()
    ih = hashlib.sha256(b'monarr:usenet:v1\0fixture\0' + RAW).hexdigest()[:40]
    if delivery:
        delivery.submit(ih)
    else:
        reply = api('/api/v1/transfers', dict(nzb_base64=ENCODED, preferred_backend='usenet',
                                              category='tv', paused=False))
        check(reply['info_hash'] == ih, 'submission hash mismatch')
    endpoint = '/api/v1/transfers/'+ih+'/usenet/fixture'
    ident, marker, target, failed_at = wait('failed unpack', check_history)
    check(MUTATIONS == ['append'], 'unexpected initial command')
    wait('local failed state', lambda: local('error'))
    first = api(endpoint)
    check(first['remote_id'] == str(ident) and first['state'] == 'error'
          and first['actions'] == ['retry_processing'], 'no exact guarded control')
    if delivery:
        check(first['client_state'] == 'FAILURE/UNPACK'
              and first['state_reason'] == 'external client failed to unpack the archive',
              'unverified processing diagnosis')
    edit = dict(generation=first['generation'], remote_id=str(ident), operation=dict(action='retry_processing'))
    api(endpoint, dict(edit, remote_id=str(ident+1)), expected=403)
    # Repair only the generated single-byte fault, never a path chosen by a response.
    path = target / ARCHIVE
    check(list(target.iterdir()) == [path] and path.is_file() and not path.is_symlink(),
          'unpack left unexpected files')
    with os.fdopen(os.open(path, os.O_RDWR | os.O_NOFOLLOW), 'r+b') as f:
        check(os.fstat(f.fileno()).st_nlink == 1 and f.read() == BAD, 'unexpected input bytes or link')
        f.seek(OFFSET)
        check(f.write(GOOD[OFFSET:OFFSET+1]) == 1, 'failed fixture correction')
        f.flush()
        os.fsync(f.fileno())
    check(path.read_bytes() == GOOD, 'corrected fixture mismatch')
    print('PASS verified failed unpack, one article, wrong ID refused, corrected fixture CRC')
    time.sleep(1.1)
    ARMED = ident
    if '--browser' in sys.argv:
        # The browser must send exactly the generation observed before the
        # correction. It never sees downloader credentials or fixture paths.
        data = dict(base=f'http://127.0.0.1:{WEB_PORT}', hash=ih, token=TOKEN,
                    remoteId=str(ident), generation=first['generation'])
        sp.run(['node', str(BROWSER)], input=json.dumps(data), text=True,
               env={**ENV, **{k: os.environ[k] for k in ('CHROME_BIN', 'NODE_PATH', 'PATH')
                              if k in os.environ}}, timeout=90, check=True)
    elif '--interrupt-retry' in sys.argv:
        try:
            api(endpoint, edit)
        except (ConnectionError, HTTPException):
            pass
        else:
            raise RuntimeError('interrupted request returned a response')
        check(INTERRUPTED.wait(6) and not BLOCKED, 'unconfirmed processing interruption')
        with closing(sqlite3.connect('file:data/app.db?mode=ro', uri=True)) as db:
            rows = db.execute("""SELECT json_extract(checkpoint,'$.processing.claimed'),
                json_extract(checkpoint,'$.info.state'),json_extract(checkpoint,'$.remote_id'),
                json_extract(checkpoint,'$.marker'),manifest IS NULL FROM usenet_jobs
                WHERE instance_id='fixture' AND info_hash=? AND removed=0""", (ih,)).fetchall()
            check(rows == [(1, 'checking', str(ident), marker, 1)],
                  'lost processing reply had no durable claim or published early')
        print('PASS stopped Monarr before retry reply, retained claim without manifest')
        boot()
    elif MCP_TOKEN:
        from queue_mcp import verify_mcp
        summary = verify_mcp(f'http://127.0.0.1:{WEB_PORT}', MCP_TOKEN, 'fixture', ih,
                             check_stage=delivery is not None)
        print('PASS HTTP MCP', summary)
    else:
        view = api(endpoint, edit)
        check(view['actions'] == [] and view['state'] == 'checking', 'unconfirmed retry response')
    finished = wait('successful unpack', lambda: check_history(True))
    check(finished[:3] == (ident,marker,target) and finished[3] > failed_at, 'history identity changed')
    wait('stable local publication', lambda: local('completed'))
    media = target / MOVIE
    check(not media.is_symlink() and media.read_bytes() == PAYLOAD, 'extracted payload mismatch')
    stop(MON)
    check(MON.returncode == 0, 'first Monarr shutdown failed')
    boot()
    api(endpoint, edit, expected=403)
    wait('reopened completion', lambda: local('completed'))
    if delivery:
        delivery.reopened(ih)
    check(check_history(True) == finished, 'remote job changed after restart')
    stop(MON)
    check(MON.returncode == 0, 'second Monarr shutdown failed')
    with closing(sqlite3.connect('file:data/app.db?mode=ro', uri=True)) as db:
        check(db.execute('pragma integrity_check').fetchall() == [('ok',)] and
              not db.execute('pragma foreign_key_check').fetchall(), 'database integrity')
        check(db.execute('select count(*) from transfer_bindings').fetchone() == (0,), 'unexpected binding')
        receipts = db.execute("""select instance_id,info_hash,generation,remote_id,marker,category,
                                 nzb_sha256,binding_id,state from external_usenet_submissions""").fetchall()
        check(len(receipts) == 1, 'multiple submissions')
        generation = receipts[0][2]
        check(receipts == [('fixture',ih,generation,str(ident),marker,'tv',hashlib.sha256(RAW).hexdigest(),
                            None,'accepted')], 'submission identity changed')
        rows = db.execute("""select checkpoint,manifest from usenet_jobs where instance_id='fixture'
                      and info_hash=? and generation=? and removed=0""", (ih,generation)).fetchall()
        check(len(rows) == 1 and rows[0][1], 'missing manifest')
        saved = json.loads(rows[0][0])
        check(saved['processing']['claimed'] is True and len(saved['local_content_sha256']) == 64
              and saved['info']['state'] == 'completed' and saved['marker'] == marker
              and saved['remote_id'] == str(ident) and len(saved['info']['files']) == 1
              and saved['info']['files'][0]['path'] == str(media), 'durable retry evidence missing')
    check(len(CALLS) == 1 and MUTATIONS == ['append','HistoryProcess'] and not BLOCKED, 'unexpected side effect')
    print('PASS one append, one HistoryProcess, one article, one verified output, restart replay refused',
          'payload_sha256', hashlib.sha256(PAYLOAD).hexdigest())


def main():
    global MONARR_BIN, NZBGET_BIN, SANDBOX
    args = sys.argv[1:]
    if args[-1:] == ['--prowlarr']:
        args = args[:-1]
    if sys.platform == 'darwin':
        check(os.geteuid() != 0 and args in (['--disposable', '--browser'], ['--disposable', '--mcp']),
              'macOS requires non-root --disposable and either --browser or --mcp')
        # Never reuse existing downloader profiles. Launch only foreground
        # processes with fresh config, loopback networking and private writes.
        MONARR_BIN, NZBGET_BIN, tool = (
            str(Path(os.environ[key]).resolve(strict=True))
            for key in ('MONARR_BIN', 'NZBGET_BIN', 'SEVENZIP_BIN'))
        work = Path.cwd()
        with tempfile.TemporaryDirectory(prefix='monarr-retry-', dir='/private/tmp') as name:
            profile = """(version 1)
(allow default)
(deny network*)
(allow network-inbound network-bind (local ip "localhost:*"))
(allow network-outbound (remote ip "localhost:*"))
(deny file-write*)
(allow file-write* (subpath (param "ROOT")) (literal "/dev/null"))"""
            SANDBOX = ['/usr/bin/sandbox-exec', '-D', 'ROOT=' + name, '-p', profile]
            try:
                run_fixture(Path(name), tool)
            finally:
                os.chdir(work)
        return
    check(sys.platform == 'linux' and os.geteuid() != 0 and Path.cwd() == Path('/work') and
          args in (['--disposable'], ['--disposable', '--mcp'],
                   ['--disposable', '--interrupt-retry']) and socket.if_nameindex()==[(1,'lo')] and
          [line.split(':')[0].strip() for line in Path('/proc/net/dev').read_text().splitlines()[2:]] == ['lo'] and
          all(line.split()[0]=='lo' for line in Path('/proc/net/route').read_text().splitlines()[1:]),
          'requires nonroot /work in a disposable Linux network-none sandbox with --disposable')
    tools = ['/work/7zz','/work/7z','/work/7za'] + [shutil.which(t) for t in ('7zz','7z','7za')]
    tool = next((t for t in tools if t and Path(t).is_absolute() and os.access(t, os.X_OK)), None)
    run_fixture(Path(tempfile.mkdtemp(prefix='retry-', dir='/work')), tool)


def run_fixture(root, tool):
    global ROOT, LOG, ENV, TOKEN, MCP_TOKEN, PASSWORD, BASIC, WEB_PORT, REF_PORT, GOOD, BAD, OFFSET, BODY, RAW, ENCODED
    os.umask(0o077)
    check(tool and re.fullmatch(r'/[A-Za-z0-9./_-]+', tool), 'compatible trusted 7z executable required')
    for path in (MONARR_BIN, NZBGET_BIN, tool):
        check(Path(path).is_file() and os.access(path,os.X_OK), 'missing executable')
        print(Path(path).name,'sha256',hashlib.sha256(Path(path).read_bytes()).hexdigest())
    ROOT = root
    os.chdir(ROOT)
    for folder in ('ref','data','complete/tv','media/movies','media/tv','staging','tmp'):
        Path(folder).mkdir(parents=True)
    ENV = dict(HOME=str(ROOT), TMPDIR=str(ROOT/'tmp'), LC_ALL='C', PATH='/usr/local/bin:/usr/bin:/bin:/work')
    GOOD, BAD, OFFSET = build_fixture(tool)
    BODY = yenc(BAD)
    RAW = (f'<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">'
           f'<file poster="fixture@example.invalid" date="1600000000" subject="&quot;{ARCHIVE}&quot; yEnc (1/1)">'
           f'<groups><group>alt.binaries.test</group></groups><segments>'
           f'<segment number="1" bytes="{len(BAD)}">{ARTICLE}</segment></segments></file></nzb>').encode()
    ENCODED = base64.b64encode(RAW).decode()
    TOKEN, PASSWORD = secrets.token_hex(24), secrets.token_hex(24)
    if '--mcp' in sys.argv:
        MCP_TOKEN = secrets.token_hex(24)
    BASIC = 'Basic ' + base64.b64encode(('monarr:' + PASSWORD).encode()).decode()
    with socketserver.ThreadingTCPServer((LO,0),NNTP) as nntp, HTTPServer((LO,0),Proxy) as proxy, open('private.log','wb') as LOG:
        nntp.daemon_threads = True
        REF_PORT, WEB_PORT = free_port(), free_port()
        check(REF_PORT != WEB_PORT, 'port collision')
        with ExitStack() as stack:
            delivery = None
            if '--prowlarr' in sys.argv:
                from verify_prowlarr_delivery import Delivery
                delivery = stack.enter_context(Delivery(RAW, api))
            write_configs(nntp.server_address[1], proxy.server_port, tool, delivery)
            for server in (nntp, proxy, delivery):
                if server is not None:
                    threading.Thread(target=server.serve_forever, daemon=True).start()
                    stack.callback(server.shutdown)
            try:
                exercise(delivery)
            finally:
                for child in reversed(CHILDREN):
                    stop(child)
                print('attempted writes', MUTATIONS, 'article bodies', len(CALLS), 'blocked', BLOCKED)


if __name__ == '__main__':
    try:
        main()
    except Exception as e:
        print('FAIL', type(e).__name__, str(e) if isinstance(e, RuntimeError) else 'fixture unavailable',
              'at line',__import__('traceback').extract_tb(e.__traceback__)[-1].lineno)
        sys.exit(1)
