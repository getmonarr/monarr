"""P06 SABnzbd 5.1.3 / MCP. Nonroot network-none /work, --disposable [--failed-unpack]."""
import base64, hashlib, http.client, json, os, re, secrets, socket, socketserver
import sqlite3, subprocess, sys, tempfile, threading, time, traceback
from contextlib import closing, ExitStack
from email import policy
from email.parser import BytesParser
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlencode

LO = "127.0.0.1"
children, writes, violations, reads = [], [], [], []
failed_unpack = False
nzb = ('<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">' +
       ''.join(f'<file subject="&quot;Night.Ferry.S01E0{i}.mkv&quot; yEnc (1/1)" '
               f'poster="fixture@example.invalid" date="160000000{i}">'
               '<groups><group>alt.binaries.test</group></groups><segments>'
               f'<segment number="1" bytes="{8192*i}">paused-{i}@fixture.invalid</segment>'
               '</segments></file>' for i in (1,2)) + '</nzb>').encode()


def check(value, stage):
    if not value:
        raise RuntimeError(stage)


def port():
    with socket.socket() as listener:
        listener.bind((LO,0))
        return listener.getsockname()[1]


def post(dest, path, data, typ, bearer=None):
    with closing(http.client.HTTPConnection(LO, dest, timeout=15)) as conn:
        headers = {'Content-Type':typ}
        if bearer:
            headers['Authorization'] = 'Bearer ' + bearer
        conn.request('POST', path, data, headers)
        response = conn.getresponse()
        return response.status, response.read()


def upstream(mode, **args):
    check(ref.poll() is None, 'SAB exited')
    data = urlencode(dict(mode=mode, output='json', apikey=key, **args))
    status, raw = post(sab_port,'/api',data,'application/x-www-form-urlencoded')
    check(status == 200, 'SAB read')
    return json.loads(raw)


class News(socketserver.StreamRequestHandler):
    def handle(self):
        self.wfile.write(b'200 fixture ready\r\n')
        for line in self.rfile:
            cmd = line.split()[0].upper()
            if cmd in (b'ARTICLE', b'BODY', b'HEAD', b'STAT'):
                violations.append('article request')
                self.wfile.write(b'430 unavailable\r\n')
            elif cmd == b'QUIT':
                self.wfile.write(b'205 Bye\r\n')
                break
            else:
                self.wfile.write({b'MODE':b'200 reader mode',b'GROUP':b'211 1 1 1 alt.binaries.test',
                    b'CAPABILITIES':b'101 Capabilities\r\nVERSION 2\r\nREADER\r\n.',
                    b'DATE':b'111 20261211000000'}.get(cmd,b'500 unknown') + b'\r\n')


class Guard(BaseHTTPRequestHandler):
    """Whitelist SAB reads and precisely one add of the generated fixture."""
    def log_message(self, *args):
        pass

    def do_POST(self):
        try:
            check(self.path == '/api', 'unexpected path')
            size = int(self.headers['Content-Length'])
            check(0 < size < 65536, 'size')
            data = self.rfile.read(size)
            typ = self.headers['Content-Type']
            if typ.startswith('multipart/form-data;'):
                parts = BytesParser(policy=policy.default).parsebytes(
                    b'Content-Type: '+typ.encode()+b'\r\nMIME-Version: 1.0\r\n\r\n'+data)
                fields = {}
                for part in parts.iter_parts():
                    k = part.get_param('name',header='content-disposition')
                    check(k not in fields, 'duplicate part')
                    fields[k] = part.get_payload(decode=True)
                marker = fields.pop('nzbname', b'').decode()
                expected = dict(name=nzb, mode=b'addfile', output=b'json', apikey=key.encode(), cat=b'tv')
                if not failed_unpack:
                    expected['priority'] = b'-2'
                check(not writes and re.fullmatch('monarr_[a-f0-9]{32}',marker)
                      and fields == expected, 'unsafe add')
                writes.append(marker)
            else:
                check(typ.startswith('application/x-www-form-urlencoded'), 'unknown request type')
                fields = parse_qs(data.decode(),keep_blank_values=True,strict_parsing=True)
                check(all(len(v)==1 for v in fields.values()) and fields['apikey']==[key] and
                      fields['output']==['json'], 'fields')
                mode = fields['mode'][0]
                permitted = {'version':set(), 'queue':{'start','limit','nzo_ids'},
                             'history':{'start','limit','nzo_ids'}}
                if not failed_unpack:
                    permitted['get_files'] = {'value'}
                check(mode in permitted and set(fields) <= {'mode','apikey','output'} | permitted[mode],
                      'unexpected write')
                reads.append(mode)
            status, result = post(sab_port, '/api', data, typ)
        except Exception:
            violations.append('unexpected SAB request')
            self.send_error(403)
            return
        self.send_response(status)
        self.send_header('Content-Type','application/json')
        self.send_header('Content-Length',str(len(result)))
        self.end_headers()
        self.wfile.write(result)


def start(*cmd):
    proc = subprocess.Popen(cmd, env=env, stdout=log, stderr=log, stdin=subprocess.DEVNULL)
    children.append(proc)
    return proc


def stop(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def ready(fn, stage='startup', timeout=35):
    deadline = time.monotonic()+timeout
    while time.monotonic() < deadline:
        check(not violations, 'safety guard tripped')
        try:
            result = fn()
            if result:
                return result
        except (OSError,http.client.HTTPException):
            pass
        time.sleep(.25)
    raise RuntimeError(stage+' timeout')


def configure(news, proxy):
    unpack_settings = "enable_7zip = 1\ndirect_unpack = 0\npre_check = 0" if failed_unpack else ""
    Path('test.ini').write_text(f"""[misc]
host = 127.0.0.1
port = {sab_port}
url_base = ""
api_key = {key}
nzb_key = {secrets.token_hex(16)}
auto_browser = 0
check_new_rel = 0
enable_https = 0
ipv6_hosting = 0
inet_exposure = 0
download_dir = {root}/incomplete
complete_dir = {root}/complete
admin_dir = {root}/admin
log_dir = {root}/logs
download_free = 0
enable_tv_sorting = 0
language = en
{unpack_settings}
[servers]
[[loopback]]
name = loopback
host = 127.0.0.1
port = {news}
connections = 1
enable = 1
ssl = 0
priority = 0
[categories]
[[tv]]
name = tv
dir = tv
pp = {2 if failed_unpack else 0}
[[second]]
name = second
dir = second
pp = 0
""")
    Path('monarr.toml').write_text(f"""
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
mcp=true
[web]
bind_addr="127.0.0.1:{web_port}"
auth_token="{web}"
auth_bypass_local_lan=false
enable_mcp_http=true
[web.usenet_compat]
enabled=false
[mcp]
enable_http=true
http_path="/mcp"
auth_token="{operator}"
toolsets=["transfers"]
read_only=false
require_explicit_confirm_for_destructive=true
fence_untrusted_data=true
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
[usenet]
default_instance="fixture"
[[usenet.queues]]
id="fixture"
enabled=true
driver="sabnzbd"
url="http://127.0.0.1:{proxy}"
api_key="{key}"
categories=["tv","second"]
local_root="{root}/complete"
remote_root="{root}/complete"
read_only=false
verified_handoff=false
poll_interval_secs=2
""")


def snapshot():
    check(len(writes)==1 and not violations, 'unexpected mutation or NNTP access')
    queue = upstream('queue')['queue']
    check(len(queue['slots'])==1 and not queue['paused'] and not upstream('history')['history']['slots'],
          'queue must be running with one job and empty history')
    job = queue['slots'][0]
    check(job['status']=='Paused' and job['cat']=='tv' and job['filename'].removesuffix('.nzb')==writes[0]
          and float(job['percentage'])==0, 'individual pause, marker or progress mismatch')
    files = upstream('get_files',value=job['nzo_id'])['files']
    check(len(files)==2, 'expected both synthetic members')
    return job['nzo_id'],job['priority'],[f['nzf_id'] for f in files]


def tool(name,args,rejected=False):
    method = dict(jsonrpc='2.0',id=7,method='tools/call',params=dict(name=name,arguments=args))
    status, raw = post(web_port,'/mcp',json.dumps(method),'application/json',operator)
    check(status==200 and all(v.encode() not in raw for v in [web,operator,key,writes[0]]),
          'MCP transport or secret exposure')
    result = json.loads(raw)['result']
    check(result.get('isError') is rejected and b'confirm_token' not in raw, 'incorrect preview or outcome')
    return result.get('structuredContent')


def boot():
    daemon = start('/work/monarr','-c','monarr.toml','serve')
    def alive():
        check(daemon.poll() is None,'Monarr exited')
        with closing(http.client.HTTPConnection(LO,web_port,timeout=4)) as conn:
            conn.request('GET','/livez',headers={'Authorization':'Bearer '+web})
            return conn.getresponse().status == 200
    ready(alive)
    return daemon


def broken_fixture():
    global nzb, fixture
    import shutil
    import verify_nzbget_retry as fixture
    tool = shutil.which('7zz', path='/work:'+env['PATH'])
    check(tool and Path(tool).is_absolute() and Path(tool).is_file(), '7zz required')
    env['PATH'] = str(Path(tool).parent)+':'+env['PATH']
    print('7zz SHA256',hashlib.sha256(Path(tool).read_bytes()).hexdigest())
    fixture.ENV = env
    _, bad, _ = fixture.build_fixture(tool)
    fixture.BODY = fixture.yenc(bad)
    nzb = (f'<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">'
           f'<file poster="fixture@example.invalid" date="1600000000" '
           f'subject="&quot;{fixture.ARCHIVE}&quot; yEnc (1/1)">'
           f'<groups><group>alt.binaries.test</group></groups><segments>'
           f'<segment number="1" bytes="{len(bad)}">{fixture.ARTICLE}</segment>'
           f'</segments></file></nzb>').encode()
    return fixture.NNTP


def failed_history():
    check(len(writes)==1 and not violations and not fixture.BLOCKED and len(fixture.CALLS)<=1,
          'unexpected write or article request')
    history = upstream('history')['history']
    if not history['slots'] or history['ppslots']:
        return None
    check(len(history['slots'])==history['noofslots']==1, 'unexpected history count')
    row = history['slots'][0]
    check(row['status']=='Failed' and row['loaded'] is False and row['archive'] is False and
          row['report']=='' and not upstream('queue')['queue']['slots'], 'not a terminal failed job')
    check(row['name']==writes[0] and row['nzb_name']==writes[0]+'.nzb' and row['category']=='tv'
          and re.fullmatch('[a-zA-Z0-9_-]+',row['nzo_id']), 'failed job identity')
    message = row['fail_message'].lower()
    # The pinned release reports D for this addfile without a pp override.
    check(row['pp']=='D' and 'unpack' in message and 'crc' in message and 'failed' in message,
          'expected a 7z unpack CRC failure')
    check(fixture.CALLS==[b'BODY'], 'expected exactly one article body')
    return row


def verify_failed(daemon, ih, delivery=None):
    before = ready(failed_history, 'failed unpack', 90)
    fixture.ARMED = before['nzo_id']  # stop the reference server delivering any more articles
    print('PASS terminal SABnzbd unpack CRC failure after one body, no queued jobs')
    endpoint = '/api/v1/transfers/'+ih+'/usenet/fixture'
    target = dict(instance_id='fixture',info_hash=ih)
    def get(path):
        check(daemon.poll() is None, 'Monarr exited')
        status, raw = fixture.http(web_port,path,'Bearer '+web)
        check(status==200, 'transfer inspection failed')
        return json.loads(raw)
    def local_error():
        rows = get('/api/v1/transfers')['transfers']
        return len(rows)==1 and rows[0]['instance_id']=='fixture' and rows[0]['state']=='error'
    for attempt in range(2):
        ready(local_error,'local error')
        view = get(endpoint)
        expected = dict(target,driver='sabnzbd',version='5.1.3',remote_id=before['nzo_id'],
                        state='error',actions=[],category='tv',position=None,files=None,
                        priority=None,pending_category=None)
        check(view['generation'] and all(view[k]==v for k,v in expected.items()),'REST failed job capabilities')
        if attempt:
            check(view==original, 'identity or capabilities changed after restart')
        else:
            original = view
        edit = dict(generation=view['generation'],remote_id=view['remote_id'],
                    operation=dict(action='retry_processing'))
        status, _ = post(web_port,endpoint,json.dumps(edit),'application/json',web)
        check(status==403, 'REST allowed retry')
        inspected = tool('monarr_usenet_job',target)
        check(all(inspected[k]==view[k] for k in ('instance_id','info_hash','generation','remote_id',
              'driver','version','state','actions')), 'MCP inspection mismatch')
        if delivery:
            check(inspected['client_state']==view['client_state']=='Failed'
                  and inspected['state_reason'] is view['state_reason'] is None,
                  'REST/MCP failure stage mismatch')
        tool('monarr_usenet_job_edit',dict(target,**edit),True)
        time.sleep(2.5)
        check(local_error() and get(endpoint)==view and failed_history()==before, 'denial changed job')
        stop(daemon)
        check(daemon.returncode==0, 'Monarr shutdown')
        with closing(sqlite3.connect('file:data/app.db?mode=ro',uri=True)) as db:
            check(db.execute('select count(*) from transfer_bindings').fetchone()==(0,), 'unexpected binding')
            receipts = db.execute('select info_hash,marker,remote_id,state from external_usenet_submissions').fetchall()
            check(receipts==[(ih,writes[0],before['nzo_id'],'accepted')], 'submission receipt')
            saved = db.execute('select checkpoint from usenet_jobs where instance_id=? and info_hash=? and removed=0',
                               ('fixture',ih)).fetchall()
            check(len(saved)==1 and json.loads(saved[0][0])['info']['state']=='error','durable error')
        if not attempt:
            daemon = boot()
            if delivery:
                delivery.reopened(ih)
    check(failed_history()==before and not violations and not fixture.BLOCKED, 'final history changed')
    print('PASS REST and MCP expose no actions, retry refused before and after restart, '
          'one addfile and one BODY, unchanged failed history')


def delivery_api(path, body=None, expected=200):
    code, raw = fixture.http(web_port, path, 'Bearer '+web,
                             json.dumps(body) if body is not None else None)
    check(code == expected or (expected == 200 and 200 <= code < 300),
          f'Monarr HTTP {code} expected {expected}')
    return json.loads(raw) if expected == 200 else True


def run(delivery=None):
    global ref
    # No global pause. A silent job resume must be visible in the independent queue.
    ref = start(sys.executable,'-Bu','/work/app/sabnzbd/SABnzbd.py','--new','-f',str(root/'test.ini'),
                '-s',f'{LO}:{sab_port}','-b','0','--disable-file-log','--console')
    ready(lambda: upstream('version')['version']=='5.1.3')
    check(not upstream('queue')['queue']['slots'] and not upstream('history')['history']['slots'],
          'nonempty initial reference')
    daemon = boot()
    for credential in (None,web):
        status,_ = post(web_port,'/mcp',json.dumps(dict(jsonrpc='2.0',id=1,method='tools/list')),
                        'application/json',credential)
        check(status in (401,403), 'unauthorized MCP request succeeded')
    ih = hashlib.sha256(b'monarr:usenet:v1\0fixture\0'+nzb).hexdigest()[:40]
    if delivery:
        delivery.submit(ih)
    else:
        body = dict(nzb_base64=base64.b64encode(nzb).decode(),preferred_backend='usenet',category='tv',paused=not failed_unpack)
        status, raw = post(web_port,'/api/v1/transfers',json.dumps(body),'application/json',web)
        check(200<=status<300, 'single add refused')
        check(json.loads(raw)['info_hash']==ih, 'local identity')
    if failed_unpack:
        return verify_failed(daemon,ih,delivery)
    before = snapshot()
    target = dict(instance_id='fixture',info_hash=ih)
    view = tool('monarr_usenet_job',target)
    check(view['driver']=='sabnzbd' and view['version']=='5.1.3' and view['remote_id']==before[0]
          and view['instance_id']=='fixture' and view['info_hash']==ih and view['state']=='paused'
          and [m['id'] for m in view['files']]==before[2] and 'resume' in view['actions']
          and not set(view['actions']) & {'priority','category','remove','retry_processing'},
          'MCP discovery or paused capabilities')
    print('PASS authenticated MCP and individual paused job on running SABnzbd 5.1.3 with two members')
    for operation in [dict(action='priority',value=1),dict(action='category',value='second'),
                      dict(action='remove'),dict(action='retry_processing')]:
        cmd = dict(target,generation=view['generation'],remote_id=before[0],operation=operation)
        tool('monarr_usenet_job_edit',cmd,True)
        check(snapshot()==before, 'job changed after denied edit')
        print('PASS blocked',operation['action'],'without submission or preview')
    time.sleep(2.5)
    check(snapshot()==before and tool('monarr_usenet_job',target)==view, 'delayed side effect')
    stop(daemon)
    check(daemon.returncode==0 and not violations and len(writes)==1, 'shutdown or queue guard')
    with closing(sqlite3.connect('file:data/app.db?mode=ro',uri=True)) as db:
        check(db.execute('select count(*) from transfer_bindings').fetchone()==(0,), 'unexpected binding')
        receipts = db.execute('select info_hash,marker,remote_id,state from external_usenet_submissions').fetchall()
        check(receipts==[(ih,writes[0],before[0],'accepted')], 'submission receipt')
        audit = db.execute('select action,outcome,detail from mcp_audit_log where tool=?',
                           ['monarr_usenet_job_edit']).fetchall()
        check(('priority','denied') in [(a,o) for a,o,d in audit] and
              not any(x in str(audit) for x in (web,operator,key)), 'denial audit')
    check(snapshot()==before and not violations, 'final queue guard')
    print('PASS one paused addfile, zero follow-up writes, zero article requests, unchanged priority and order')


def main():
    global root, env, log, key, web, operator, sab_port, web_port, failed_unpack
    check(sys.platform=='linux' and os.geteuid()!=0 and Path.cwd()==Path('/work')
          and sys.argv[1:] in (['--disposable'], ['--disposable','--failed-unpack'],
                              ['--disposable','--failed-unpack','--prowlarr']) and socket.if_nameindex()==[(1,'lo')] and
          [line.split(':')[0].strip() for line in Path('/proc/net/dev').read_text().splitlines()[2:]] == ['lo'] and
          all(line.split()[0]=='lo' for line in Path('/proc/net/route').read_text().splitlines()[1:]),
          'requires nonroot /work in Linux network-none sandbox with --disposable')
    os.umask(0o077)
    failed_unpack = '--failed-unpack' in sys.argv
    check(Path('app/sabnzbd/SABnzbd.py').is_file() and Path('monarr').is_file(), 'missing binaries')
    print('Monarr SHA256',hashlib.sha256(Path('monarr').read_bytes()).hexdigest())
    root = Path(tempfile.mkdtemp(prefix='paused-',dir='/work'))
    os.chdir(root)
    for name in ['complete','incomplete','logs','admin','data','media/tv','media/movies','staging','tmp']:
        Path(name).mkdir(parents=True)
    env = {k:os.environ[k] for k in ('PYTHONPATH','PYTHONHOME','LD_LIBRARY_PATH') if k in os.environ}
    env.update(HOME=str(root),TMPDIR=str(root/'tmp'),PATH='/work/refbin:'+os.environ['PATH'],LANG='C.UTF-8')
    key,web,operator = (secrets.token_hex(24) for _ in range(3))
    handler = broken_fixture() if failed_unpack else News
    with socketserver.ThreadingTCPServer((LO,0),handler) as news, HTTPServer((LO,0),Guard) as guard, open('private.log','wb') as log:
        news.daemon_threads=True
        sab_port,web_port=port(),port()
        check(sab_port!=web_port,'port collision')
        configure(news.server_address[1],guard.server_port)
        with ExitStack() as stack:
            delivery = None
            if '--prowlarr' in sys.argv:
                from verify_prowlarr_delivery import Delivery
                delivery = stack.enter_context(Delivery(nzb, delivery_api))
                config = Path('monarr.toml')
                config.write_text(delivery.configure(config.read_text()))
            for server in (news, guard, delivery):
                if server is not None:
                    threading.Thread(target=server.serve_forever, daemon=True).start()
                    stack.callback(server.shutdown)
            try:
                run(delivery)
            finally:
                for child in reversed(children):
                    stop(child)
                print('addfile attempts',len(writes),'read requests',len(reads),'safety violations',len(violations))
                if failed_unpack:
                    print('article bodies',len(fixture.CALLS),'blocked NNTP requests',len(fixture.BLOCKED))


if __name__ == '__main__':
    try:
        main()
    except Exception as error:
        print('FAIL',type(error).__name__,str(error) if isinstance(error,RuntimeError) else 'fixture unavailable',
              'at line',traceback.extract_tb(error.__traceback__)[-1].lineno)
        sys.exit(1)
