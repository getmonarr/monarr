"""P04 independent handoff rehearsal with generated trackerless content.

Run python3 -Bu /work/verify_torrent_handoff.py [MODE]
in a fresh nonroot network-none Linux sandbox. Provide /work/monarr,
/work/transmission-daemon 4.0.6 and /usr/bin/qbittorrent-nox 5.0.4,
plus empty writable /jobs and /config. Never reuse these disposable profiles.

Each --qbit-pair mode substitutes a second isolated qBittorrent for
Transmission. Give /jobs 320 MiB for the 288 MiB payload in 16 KiB pieces.
--qbit-pair uses a 20 ms destination refresh to observe real checking.
--qbit-pair-default keeps the 1500 ms default and time-slices only the
disposable destination for four seconds during verification.
--qbit-pair-hold keeps the default without time-slicing and requires the
unobserved check to stay pending through restart. Exit 3 means the system
observed the check and the missed-observation case was unavailable.
The default interrupts after qBittorrent confirms the source pause.
--interrupt-verification also interrupts during and after verification.
--interrupt-rollback instead interrupts a fresh handoff when the source
accepts a rollback command and holds all writes on a subsequent replay.
"""
from pathlib import Path
import hashlib,base64,sys,os,secrets,time,subprocess as sp,http.client,json,re
from urllib.parse import urlencode
import socket,threading,datetime,signal
from http.server import ThreadingHTTPServer,BaseHTTPRequestHandler
phase='isolation'
def failure(kind,value,tb):
    while tb and tb.tb_next:tb=tb.tb_next
    print('FAIL',phase,kind.__name__,'line',tb.tb_lineno if tb else 0,file=sys.stderr,flush=True)
sys.excepthook=failure
fault=threading.Event()
threading.excepthook=lambda _:fault.set()
if (not __debug__ or sys.platform!='linux' or os.geteuid()==0 or Path.cwd()!=Path('/work')
        or sys.argv[1:] not in ([], ['--interrupt-verification'], ['--interrupt-rollback'],
                              ['--qbit-pair'], ['--qbit-pair-default'], ['--qbit-pair-hold'])):
    raise SystemExit('unsafe execution environment')
interrupt_verification = sys.argv[1:] == ['--interrupt-verification']
pair_default = sys.argv[1:] == ['--qbit-pair-default']
pair_hold = sys.argv[1:] == ['--qbit-pair-hold']
qbit_pair = pair_default or pair_hold or sys.argv[1:] == ['--qbit-pair']
interrupt_rollback = sys.argv[1:] == ['--interrupt-rollback']
assert {name for _,name in socket.if_nameindex()}=={'lo'}
assert {d.name for d in Path('/sys/class/net').iterdir() if d.is_dir()}=={'lo'}
assert not Path('/proc/net/route').read_text().splitlines()[1:]
print('PASS loopback only and empty IPv4 routes')
os.umask(0o077)
addr='127.0.0.1'
admin=secrets.token_hex(32)
secret=secrets.token_hex(23)
salt=os.urandom(16)
enc=lambda s:base64.b64encode(s).decode()
hashed=enc(salt)+':'+enc(hashlib.pbkdf2_hmac('sha512',secret.encode(),salt,100000))
dir=Path('/config/qBittorrent')
assert not dir.exists() and not dir.is_symlink()
assert all(not Path(s).exists() and not Path(s).is_symlink() for s in
           ('data','media','tx-conf','monarr.toml','cache'))
assert Path('monarr').is_file() and not Path('monarr').is_symlink()
dir.mkdir()
(dir/'qBittorrent.conf').write_text(f'''[Preferences]
WebUI\\Password_PBKDF2="@ByteArray({hashed})"
WebUI\\Username=admin
WebUI\\Address=127.0.0.1
WebUI\\LocalHostAuth=true
WebUI\\CSRFProtection=true
WebUI\\HostHeaderValidation=true
WebUI\\Enabled=true
WebUI\\Port=9099
[BitTorrent]
Session\\DHTEnabled=false
Session\\LSDEnabled=false
Session\\PeXEnabled=false
Session\\InterfaceName=lo
Session\\DefaultSavePath=/jobs
Session\\AddTorrentStopped=true
[LegalNotice]
Accepted=true
''')

keys=[admin,secret,hashed]
target_config='''[clients.transmission]
url="http://127.0.0.1:19091/transmission/rpc"
read_only=false
'''
if qbit_pair:
    profile=Path('/config/destination')
    assert not profile.exists() and not profile.is_symlink()
    config=profile/'qBittorrent/config'
    config.mkdir(parents=True)
    dest_secret=secrets.token_hex(23)
    dest_salt=os.urandom(16)
    dest_hashed=enc(dest_salt)+':'+enc(hashlib.pbkdf2_hmac('sha512',dest_secret.encode(),dest_salt,100000))
    assert dest_secret!=secret
    keys.extend((dest_secret,dest_hashed))
    conf=(dir/'qBittorrent.conf').read_text().replace(hashed,dest_hashed).replace('=9099','=9098')
    settings='[BitTorrent]\nSession\\Port=6882'
    if not (pair_default or pair_hold):
        settings+='\nSession\\RefreshInterval=20'
    (config/'qBittorrent.conf').write_text(conf.replace('[BitTorrent]',settings))
    target_config=f'''[[clients.qbittorrent_instances]]
id="destination"
url="http://127.0.0.1:19098"
username="admin"
password="{dest_secret}"
read_only=false
tuner_enabled=false
'''
def info(*a):print(*a,flush=True)

info('monarr',hashlib.sha256(Path('monarr').read_bytes()).hexdigest())
for folder in ('data','media/tv','media/movies','tx-conf','cache'):Path(folder).mkdir(parents=True)
assert not list(Path('/jobs').iterdir())
Path('tx-conf/settings.json').write_text(json.dumps({
 'rpc-enabled':True,'rpc-bind-address':addr,'rpc-port':9091,
 'rpc-whitelist':addr,'rpc-whitelist-enabled':True,'rpc-authentication-required':False,
 'bind-address-ipv4':addr,'dht-enabled':False,'pex-enabled':False,'lpd-enabled':False,
 'port-forwarding-enabled':False,'download-dir':'/jobs','start-added-torrents':False,
 'watch-dir-enabled':False,'incomplete-dir-enabled':False,'default-trackers':''
}))
Path('monarr.toml').write_text(f'''
[general]
data_dir="/work/data"
db_path="/work/data/app.db"
shutdown_timeout_secs=8
log_level="warn"
lock_runtime_mutations=false
[modules]
indexers=false
bt_external=true
usenet=false
media_tv=false
media_movies=false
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
mcp=false
[web]
bind_addr="127.0.0.1:8787"
auth_token="{admin}"
auth_bypass_local_lan=false

enable_mcp_http=false
[clients]
default_backend="qbittorrent"
sync_interval_secs=120
auto_reannounce_unregistered=false
[clients.qbittorrent]
id="origin"
url="http://127.0.0.1:19099"
username="admin"
password="{secret}"
read_only=false
tuner_enabled=false
{target_config}[media]
tv_root="/work/media/tv"
movie_root="/work/media/movies"
''')
def raw(port,method,path,body=None,hdr=None):
    c=http.client.HTTPConnection(addr,port,timeout=90 if port==8787 else 15)
    try:
        c.request(method,path,body,hdr or {})
        r=c.getresponse()
        return r.status,r.read(),dict((k.lower(),v) for k,v in r.getheaders())
    finally:c.close()

def start(*args,env=None):
    p=sp.Popen(args,stdout=sp.DEVNULL,stderr=sp.DEVNULL,env=env)
    children.append(p)
    return p
def stop(p):
    if p.poll() is None:p.terminate()
    try:p.wait(14)
    except sp.TimeoutExpired:p.kill();p.wait()
def ready(p,port,path):
    for _ in range(140):
        if p.poll()!=None:
            raise RuntimeError(('stopped',port,p.returncode))
        try:
            code,b,_=raw(port,'GET',path,hdr={})
            if code==200:return b
        except (OSError,http.client.HTTPException):pass
        time.sleep(.2)
    raise RuntimeError(('readiness timeout',port))
def boot():
    p=start('/work/monarr','-c','monarr.toml','serve')
    ready(p,8787,'/livez')
    return p

name='offline.bin'
file=Path('/jobs')/name
chunk=(16 if qbit_pair else 256)*1024
h=hashlib.sha256()
pieces=[]
with file.open('xb') as fp:
    for i in range(18432 if qbit_pair else 288):
        block=hashlib.shake_256(str(i).encode()).digest(chunk)
        h.update(block);fp.write(block);pieces.append(hashlib.sha1(block).digest())
def num(n):return str(n).encode()
def bs(b):return num(len(b))+b':'+b
def integer(n):return b'i'+num(n)+b'e'
size=chunk*len(pieces)
inf=b'd6:length'+integer(size)+b'4:name'+bs(name.encode())+b'12:piece length'+integer(chunk)+b'6:pieces'+bs(b''.join(pieces))+b'e'
digest=hashlib.sha1(inf).hexdigest()
torrent=b'd4:info'+inf+b'e'
snapshot=file.stat()
def unchanged():
    current=file.stat()
    assert not file.is_symlink() and list(Path('/jobs').iterdir())==[file]
    assert current.st_ino==snapshot.st_ino and current.st_dev==snapshot.st_dev and current.st_size==size and current.st_nlink==1 and current.st_mtime_ns==snapshot.st_mtime_ns
    with file.open('rb') as f:assert hashlib.file_digest(f,'sha256').digest()==h.digest()
def wait(proc,fn):
    for i in range(180):
        assert proc.poll() is None,('daemon stopped',proc.returncode)
        try:
            r=fn()
            if r:return r
        except (ConnectionError,http.client.HTTPException):pass
        time.sleep(.1)
    raise RuntimeError('timeout '+fn.__name__)
qhead={}
dest_head={}
def login(port=9099,password=secret,headers=qhead):
    code,b,hs=raw(port,'POST','/api/v2/auth/login',urlencode(dict(username='admin',password=password)),{'Content-Type':'application/x-www-form-urlencoded'})
    assert code in (200,204) and 'set-cookie' in hs,code
    headers['Cookie']=hs['set-cookie'].split(';')[0]
    return True
def q(path,body=None,typ=None,*,destination=False):
    if destination:assert qbit_pair and body is None
    code,b,_=raw(9098 if destination else 9099,'GET' if body is None else 'POST','/api/v2/'+path,body,{**(dest_head if destination else qhead),**({'Content-Type':typ or 'application/x-www-form-urlencoded'} if body else {})})
    assert code==200,(path,code)
    return b
def add():
    boundary='test'+secrets.token_hex(16)
    data=b''
    for k,v in dict(stopped='true',paused='true',savepath='/jobs',autoTMM='false',skip_checking='false',contentLayout='Original').items():
        data+=f'--{boundary}\r\nContent-Disposition: form-data; name="{k}"\r\n\r\n{v}\r\n'.encode()
    data+=f'--{boundary}\r\nContent-Disposition: form-data; name="torrents"; filename="offline.torrent"\r\nContent-Type: application/x-bittorrent\r\n\r\n'.encode()+torrent+f'\r\n--{boundary}--\r\n'.encode()
    assert q('torrents/add',data,'multipart/form-data; boundary='+boundary).strip()==b'Ok.'
source_id=None
states=[]
def export_date(raw):
    # Fixture omits creation date. qBit attaches a timestamp on each export.
    prefix=b'd13:creation datei'
    suffix=b'e4:info'+inf+b'e'
    assert raw.startswith(prefix) and raw.endswith(suffix)
    date=raw[len(prefix):-len(suffix)]
    assert re.fullmatch(b'[1-9][0-9]{9}',date)
    assert raw==prefix+str(int(date)).encode()+suffix
    return int(date)
active_states=('stalledUP','uploading','forcedUP')
stopped_states=('stoppedUP','pausedUP')
def source(active=False):
    items=json.loads(q('torrents/info'))
    if not items:return False
    assert len(items)==1
    t=items[0]
    assert t['state'] in active_states+stopped_states+('queuedUP','checkingUP','checkingDL','stoppedDL','pausedDL','checkingResumeData','queuedForChecking')
    if not states or states[-1]!=t['state']:
        states.append(t['state']);info('origin',t['state'],t.get('progress'),t.get('amount_left'),'v2-len',len(t.get('infohash_v2') or ''))
    if source_id is not None:
        assert (t['added_on'],t['save_path'],t['content_path'])==source_id
    assert t['hash']==digest and t['downloaded']==t['uploaded']==0
    if t['state'] not in (active_states if active else stopped_states):return False
    assert t['progress']==1 and t['amount_left']==0 and not t['category'] and not t['tags']
    return True
txhead={'Content-Type':'application/json'}
def rpc(method,**opts):
    for i in range(2):
        code,b,headers=raw(9091,'POST','/transmission/rpc',json.dumps(dict(method=method,arguments=opts)).encode(),txhead)
        if code==409:
            txhead['X-Transmission-Session-Id']=headers['x-transmission-session-id']
            continue
        assert code==200,code
        res=json.loads(b);assert res['result']=='success'
        return res['arguments']
    raise RuntimeError('RPC session')
def version():return rpc('session-get')['version']
def target():
    if qbit_pair:return json.loads(q('torrents/info',destination=True))
    return rpc('torrent-get',fields=['id','hashString','labels','status','percentDone','downloadDir','totalSize','downloadedEver','uploadedEver','error','files','addedDate','trackers','fileStats','leftUntilDone','haveUnchecked','haveValid','metadataPercentComplete'])['torrents']
def active_source():
    return source(active=True)
receipt_lock=threading.Lock()
def receipt():
    import sqlite3,tempfile,shutil,signal
    from contextlib import closing
    with receipt_lock, tempfile.TemporaryDirectory(dir='/work') as scratch:
        dbpath=Path('/work/data/app.db')
        # EXCLUSIVE WAL. Never open a second connection against the writer.
        # Freeze only our disposable Monarr at this relay barrier and recover a copy.
        live=m.poll() is None
        if live:
            m.send_signal(signal.SIGSTOP)
        try:
            if live:
                pid,status=os.waitpid(m.pid,os.WUNTRACED)
                assert pid==m.pid and os.WIFSTOPPED(status)
            for suffix in ('','-wal','-journal'):
                part=Path(str(dbpath)+suffix)
                if part.exists():
                    assert part.is_file() and not part.is_symlink()
                    shutil.copyfile(part, Path(scratch)/part.name)
        finally:
            if live:m.send_signal(signal.SIGCONT)
        with closing(sqlite3.connect(str(Path(scratch)/'app.db'),timeout=2)) as db:
            rows=db.execute('select value_json from kv_settings where key=?',('bt.handoff.v1.'+digest,)).fetchall()
    if not rows:return {}
    assert len(rows)==1
    return json.loads(rows[0][0])
# The relay serves only Monarr. Control probes always call the clients directly.
class RelayServer(ThreadingHTTPServer):
    def handle_error(self,request,client_address):
        fault.set()
        failure(*sys.exc_info())


def pair_identity(t):
    assert t['hash']==digest and t['name']==name and t['size']==size
    assert t['downloaded']==t['uploaded']==0 and not t['category']
    assert Path(t['save_path'])==file.parent and Path(t['content_path'])==file
    assert t['tags']==relay.marker and t['added_on']>0
    return t['hash'],t['tags'],t['added_on']


def check_pair_add(content_type,body):
    # Validate the exact trackerless v1 export and every text field before
    # forwarding. No URL, second torrent, skip-check or dynamic path allowed.
    boundary=re.fullmatch(r'multipart/form-data; boundary=([a-zA-Z0-9_-]+)',content_type)
    assert boundary
    parts=body.split(b'--'+boundary[1].encode())
    assert parts[0]==b'' and parts[-1]==b'--\r\n'
    fields={}
    for part in parts[1:-1]:
        assert part.startswith(b'\r\n') and part.endswith(b'\r\n')
        header,value=part[2:-2].split(b'\r\n\r\n',1)
        key=re.search(rb'; name="([a-zA-Z]+)"',header)[1].decode()
        assert key not in fields
        if key=='torrents':
            assert b'filename="'+digest.encode()+b'.torrent"' in header
            assert export_date(value)>=export_date(exported)
        fields[key]=value
    del fields['torrents']
    assert fields.pop('paused',b'true')==b'true'
    assert fields.pop('shareLimitsMode',b'Default')==b'Default'
    for k,src in (('ratioLimit','ratio_limit'), ('seedingTimeLimit','seeding_time_limit'),
                  ('inactiveSeedingTimeLimit','inactive_seeding_time_limit')):
        if k in fields:assert float(fields.pop(k))==origin[src]
    assert fields==dict(tags=relay.marker.encode(),savepath=b'/jobs',autoTMM=b'false',
                        contentLayout=b'Original',stopped=b'true')


def limit_destination(client):
    # Constrain the disposable destination's real compute time. No HTTP
    # sleeps, synthetic inventory, held responses or replayed observations.
    assert pair_default and client is tr and client in children and client.poll() is None
    assert client.args==('/usr/bin/qbittorrent-nox','--webui-port=9098','--profile='+str(profile))
    assert client.pid not in (m.pid,qb.pid,os.getpid())
    cancel=threading.Event()
    def release():
        cancel.set()
        client.send_signal(signal.SIGCONT)
    def failsafe():
        release()
        fault.set()
    watchdog=threading.Timer(5,failsafe)
    watchdog.daemon=True
    def constrain():
        deadline=time.monotonic()+4
        cycles=0
        try:
            while not cancel.wait(.005):
                remaining=deadline-time.monotonic()
                if remaining<=0:break
                try:
                    client.send_signal(signal.SIGSTOP)
                    cancel.wait(min(.095,remaining))
                finally:
                    client.send_signal(signal.SIGCONT)
                cycles+=1
            assert cycles>0 and client.poll() is None
            info('destination CPU time slices',cycles)
        finally:
            release()
            watchdog.cancel()
    relay.release=release
    relay.timer=threading.Thread(target=constrain,daemon=True)
    watchdog.start()
    relay.timer.start()


def pair_write(path,body,content_type):
    with relay.lock:
        assert relay.mode=='recover' and guard.actions==['stop'] and source()
        journal=receipt()
        if path=='torrents/add':
            assert not target() and relay.adds==relay.checks==0
            assert journal==dict(relay.reserved,stage='submitting')
            check_pair_add(content_type,body)
            relay.adds+=1
            return 'add'
        if path in ('torrents/start','torrents/resume'):
            relay.dest_resumes+=1
            raise AssertionError(f'unexpected destination resume: {path}')
        assert path=='torrents/recheck' and body==b'hashes='+digest.encode()
        assert relay.adds==1 and relay.checks==0
        rows=target()
        assert len(rows)==1 and rows[0]['state'] in stopped_states+('stoppedDL','pausedDL')
        relay.identity=pair_identity(rows[0])
        verify_receipt(journal,'rechecking',relay.identity)
        relay.rechecking=journal
        relay.recheck_start=time.monotonic()
        relay.checks+=1
        if pair_default:limit_destination(tr)
        return 'recheck'


def pair_readback(body):
    rows=json.loads(body)
    with relay.lock:
        if relay.mode=='pause' and guard.stopped.is_set():
            assert guard.manifest.wait(3) and guard.acked.is_set() and guard.actions==['stop']
            assert rows==[] and not target() and source() and relay.adds==relay.checks==0
            assert receipt()==relay.reserved
            interrupt(relay.killed)
            return True
        if not rows:return False
        assert len(rows)==1 and relay.adds==1
        t=rows[0]
        assert t['hash']==digest and t['downloaded']==t['uploaded']==0
        state=t['state']
        assert state in stopped_states+('checkingUP','checkingDL','stoppedDL','pausedDL',
                                       'checkingResumeData','queuedForChecking')
        current=(relay.checks,state)
        if current!=relay.last:
            relay.last=current
            info('destination',state,'rechecks',relay.checks,'marked',t['tags']==relay.marker,
                 'elapsed-ms',int(1000*(time.monotonic()-relay.recheck_start)) if relay.checks else 0)
        if relay.checks:
            assert pair_identity(t)==relay.identity
            if state in ('checkingUP','checkingDL'):relay.checking=True
            if relay.checking and state in stopped_states:relay.stopped=True
    return False


class Origin(BaseHTTPRequestHandler):
    # Permit a single stop of the exact source. Only a fresh rollback
    # trial can restore it, after independent checks of the receipt and copy.
    protocol_version='HTTP/1.1'
    def log_message(self,*args):pass
    def do_GET(self):self.forward()
    def do_POST(self):self.forward()
    def forward(self):
        self.close_connection=True
        destination=qbit_pair and self.server is relay
        assert self.client_address[0]==addr
        assert self.headers['Host']==('127.0.0.1:19098' if destination else '127.0.0.1:19099')
        if qbit_pair and self.headers.get('Cookie'):
            assert self.headers['Cookie'] in self.server.sessions
        assert self.headers.get('Transfer-Encoding') is None
        n=int(self.headers.get('Content-Length',0))
        assert 0<=n<=(len(torrent)+4096 if destination and self.path=='/api/v2/torrents/add' else 4096)
        body=self.rfile.read(n) if n else None
        route=self.path.split('?',1)[0]
        assert route.startswith('/api/v2/')
        path=route[len('/api/v2/'):]
        assert path!='torrents/delete'
        action=None
        if self.command=='GET':
            assert not n
            if path not in ('app/version','app/webapiVersion','app/buildInfo','app/preferences',
                    'sync/maindata','sync/torrentPeers','transfer/info','transfer/speedLimitsMode',
                    'transfer/downloadLimit','transfer/uploadLimit','torrents/info','torrents/properties',
                    'torrents/files','torrents/trackers','torrents/tags','torrents/categories',
                    'torrents/webseeds','torrents/pieceStates','torrents/export'):
                self.send_error(403)
                return
        elif qbit_pair and path=='auth/login':
            assert self.path==route and body==urlencode(dict(username='admin',
                password=dest_secret if destination else secret)).encode()
        elif destination:
            assert self.path==route and body and len(body)==n
            action=pair_write(path,body,self.headers.get('Content-Type'))
        elif interrupt_rollback and path in ('torrents/start', 'torrents/resume'):
            assert self.path == route and body == b'hashes=' + digest.encode()
            with relay.lock:
                assert relay.mode == 'recover' and self.server.actions == ['stop']
                assert relay.injected == 1 and relay.confirmed
                assert relay.checking and relay.stopped and relay.adds == relay.checks == 1
                assert source() and complete_target() == relay.identity
                restoring = receipt()
                assert restoring == dict(relay.observed, stage='restoring')
                verify_receipt(restoring, 'restoring', relay.identity)
                relay.restoring = restoring
                self.server.actions.append('start')
                action = 'start'
        elif path!='auth/login':
            assert self.path==route and body==b'hashes='+digest.encode()
            assert path in ('torrents/pause','torrents/stop')
            with relay.lock:
                assert relay.mode=='pause' and not self.server.actions
                assert active_source() and not target()
                reserved=receipt()
                assert reserved['stage']=='reserved' and reserved['originally_active'] is True
                assert reserved['remote_id'] is None and reserved['target_added_at'] is None
                assert re.fullmatch('qbt-export-v2:[0-9a-f]{64}',reserved['fingerprint'])
                assert re.fullmatch('monarr-handoff-[0-9a-f]{32}',reserved['marker'])
                relay.reserved=reserved
                relay.marker=reserved['marker']
                self.server.actions.append('stop')
                action='stop'
        headers={k:v for k,v in self.headers.items() if k.lower() in (
            'authorization','cookie','content-type','accept','user-agent')}
        headers['Accept-Encoding']='identity'
        code,b,hs=raw(9098 if destination else 9099,self.command,self.path,body,headers)
        if qbit_pair and path=='auth/login':
            assert code==200 and b.strip()==b'Ok.'
            # A repeat login with a valid SID can return Ok. without
            # rotating it. Only accept a previously observed local session.
            if 'set-cookie' in hs:
                sid=hs['set-cookie'].split(';')[0]
                assert sid.startswith('SID=') and len(sid)>4
                assert sid not in (guard if destination else relay).sessions
                self.server.sessions.add(sid)
            else:
                assert self.headers.get('Cookie') in self.server.sessions
        event=None
        if action == 'start':
            # qBittorrent accepted exactly one restore. Withhold all response
            # bytes so the coordinator cannot record a confirmed rollback.
            assert code == 200 and interrupt_rollback
            with relay.lock:
                assert relay.mode == 'recover' and self.server.actions == ['stop', 'start']
                interrupt(relay.restore_killed)
            info('PASS qBittorrent acknowledged the single restore, reply withheld')
            return
        if destination:
            if action:
                assert code==200
                if action=='add':assert b.strip()==b'Ok.'
                info('destination accepted',action)
            elif path=='torrents/info' and code==200 and pair_readback(b):
                return
        elif action:
            assert code==200
            event=self.server.acked
        elif code==200 and relay.mode=='pause' and self.server.acked.is_set():
            if self.path=='/api/v2/torrents/info?hashes='+digest:
                rows=json.loads(b)
                assert len(rows)==1
                t=rows[0]
                assert t['hash']==digest and (t['added_on'],t['save_path'],t['content_path'])==source_id
                assert t['progress']==1 and t['amount_left']==0 and t['state'] in stopped_states
                assert t['downloaded']==t['uploaded']==0
                event=self.server.stopped
            elif self.path=='/api/v2/torrents/files?hash='+digest:
                assert self.server.stopped.wait(2)
                rows=json.loads(b)
                assert len(rows)==1 and rows[0]['name']==name and rows[0]['size']==size
                assert rows[0]['priority']==1 and rows[0]['progress']==1
                event=self.server.manifest
        try:
            self.send_response_only(code)
            for k,v in hs.items():
                if k in ('content-type','set-cookie','content-encoding','cache-control'):
                    self.send_header(k,v)
            self.send_header('Content-Length',str(len(b)))
            self.send_header('Connection','close')
            self.end_headers()
            self.wfile.write(b)
            if event is not None:
                self.wfile.flush()
                event.set()
                if action:info('PASS qBittorrent accepted stop and acknowledgement forwarded')
        except ConnectionError:
            if self.command=='POST' or event is not None:raise

class Relay(BaseHTTPRequestHandler):
    protocol_version='HTTP/1.1'
    def log_message(self,*args):pass
    def do_POST(self):
        self.close_connection=True
        assert self.client_address[0]==addr and self.path=='/transmission/rpc'
        assert self.headers['Host']=='127.0.0.1:19091'
        assert self.headers.get('Transfer-Encoding') is None
        n=int(self.headers['Content-Length'])
        assert 0<n<=1024*1024
        body=self.rfile.read(n)
        assert len(body)==n
        doc=json.loads(body)
        method=doc['method']
        args=doc['arguments']
        if method=='port-test':
            # Connectivity diagnostics would ask a remote service to probe a port.
            self.send_error(403)
            return
        if method in ('torrent-start','torrent-start-now'):
            with self.server.lock:
                self.server.dest_resumes+=1
            raise AssertionError(f'unexpected destination resume RPC: {method}')
        assert method in ('session-get','session-stats','torrent-get','torrent-add','torrent-verify')
        headers={k:v for k,v in self.headers.items() if k.lower() in (
            'x-transmission-session-id','authorization','content-type','accept','user-agent')}
        headers['Accept-Encoding']='identity'
        gateway=self.server
        with gateway.lock:
            if method=='torrent-add':
                assert gateway.mode=='recover' and gateway.adds==gateway.checks==0
                assert args['paused'] is True and args['download-dir']=='/jobs'
                assert set(args)=={'paused','download-dir','metainfo','labels'}
                actual=base64.b64decode(args['metainfo'],validate=True)

                assert export_date(actual)>=export_date(exported)
                assert source() and guard.actions==['stop']
                journal=receipt()
                assert journal['stage']=='submitting' and journal['marker']==gateway.marker
                assert journal['fingerprint']==gateway.reserved['fingerprint']
                labels=args['labels']
                assert labels==[gateway.marker]
            elif method=='torrent-verify':
                assert gateway.mode=='recover' and gateway.adds==1 and gateway.checks==0
                assert args=={'ids':[digest]} and source()
                r=receipt()
                assert r['stage']=='rechecking' and r['remote_id']==digest
                assert r['marker']==gateway.marker and r['originally_active'] is True
            # Never forward a client-supplied path, host or port.
            code,b,hs=raw(9091,'POST','/transmission/rpc',body,headers)
            if code==409:
                assert hs.get('x-transmission-session-id')
            else:
                assert code==200
                res=json.loads(b)
                assert res['result']=='success'
                result=res['arguments']
                # handoff() re-inspects the stopped source (info and files)
                # before observing the destination and advancing the receipt.
                # Withhold exactly this read while killing only our own child.
                if method=='torrent-get' and gateway.mode=='pause' and guard.stopped.is_set():
                    assert guard.manifest.wait(3) and guard.acked.is_set()
                    assert guard.actions==['stop'] and result['torrents']==[]
                    assert source() and not target() and gateway.adds==gateway.checks==0
                    assert receipt()==gateway.reserved and not fault.is_set()
                    if interrupt_rollback:
                        # Automatic rollback is valid only within the original
                        # fresh handoff. Let this read return and continue it.
                        gateway.mode = 'recover'
                    else:
                        interrupt(gateway.killed)
                        return
                if method=='torrent-add':
                    added=result['torrent-added']
                    assert 'torrent-duplicate' not in result
                    assert added['hashString'].lower()==digest and isinstance(added['id'],int)
                    gateway.adds+=1
                    gateway.remote=added['id']
                    info('Transmission accepted one stopped add')
                if method=='torrent-verify':
                    gateway.checks+=1
                    info('Transmission accepted one recheck')
                elif method=='torrent-get' and gateway.checks:
                    for t in result['torrents']:
                        assert t['hashString']==digest and t['status'] in (0,1,2)
                        if t['status']==2:gateway.checking=True
                        if not gateway.checking or t['status']!=0:continue
                        assert ('labels' not in args['fields'] or t['labels']==[gateway.marker]) and t['downloadDir']=='/jobs'
                        # Monarr requests the hash and timestamp, not the
                        # numeric ID. complete_target checks that directly.
                        assert isinstance(t['addedDate'],int) and t['addedDate']>0
                        gateway.stopped=True
                        if interrupt_rollback and gateway.mode == 'recover':
                            if 'fileStats' in args['fields']:
                                # Corrupt only a copy of the final reply to
                                # Monarr. The daemon, verified file and SQLite
                                # journal are never modified by this relay.
                                assert not gateway.injected
                                assert len(result['torrents']) == 1 and args['ids'] == [digest]
                                assert source() and gateway.checks == gateway.adds == 1
                                observed = receipt()
                                identity = complete_target()
                                verify_receipt(observed, 'checking_seen', identity)
                                assert t['addedDate'] == identity[2]
                                assert t['totalSize'] == t['haveValid'] == size
                                assert t['haveUnchecked'] == t['leftUntilDone'] == t['error'] == 0
                                assert t['metadataPercentComplete'] == t['percentDone'] == 1
                                assert len(t['fileStats']) == 1
                                item = t['fileStats'][0]
                                assert item['priority'] == 0 and item['wanted'] and item['bytesCompleted'] == size
                                assert hs.get('content-encoding', 'identity') == 'identity'
                                gateway.observed = observed
                                gateway.identity = identity
                                item['priority'] = 1
                                b = json.dumps(res).encode()
                                gateway.injected += 1
                                info('INJECT priority mismatch in one verified stopped readback only')
                            elif gateway.injected:
                                assert t['addedDate'] == gateway.identity[2]
                                gateway.confirmed = True
                        if interrupt_verification and gateway.mode=='recover':
                            # Withhold the first completed read after the
                            # coordinator has persisted actual checking. The
                            # next process must inspect the same stopped copy.
                            observed = receipt()
                            if observed['stage'] == 'rechecking':
                                continue
                            assert len(result['torrents']) == 1
                            assert t['error'] == t['leftUntilDone'] == 0
                            assert t['metadataPercentComplete'] == t['percentDone'] == 1
                            assert t['totalSize'] == size and source()
                            assert gateway.adds == gateway.checks == 1
                            identity = complete_target()
                            assert t['addedDate'] == identity[2]
                            verify_receipt(observed, 'checking_seen', identity)
                            gateway.observed = observed
                            gateway.identity = identity
                            interrupt(gateway.check_killed)
                            return
        try:
            self.send_response_only(code)
            for k,v in hs.items():
                if k in ('content-type','x-transmission-session-id','x-transmission-rpc-version',
                         'www-authenticate','content-encoding','cache-control'):
                    self.send_header(k,v)
            self.send_header('Content-Length',str(len(b)))
            self.send_header('Connection','close')
            self.end_headers()
            self.wfile.write(b)
        except ConnectionError:
            if method in ('torrent-add','torrent-verify'):raise


def complete_target():
    rows=target()
    assert len(rows)==1
    t=rows[0]
    if qbit_pair:
        assert pair_identity(t)==relay.identity and t['state'] in stopped_states
        assert t['progress']==1 and t['amount_left']==0 and not t['tracker']
        files=json.loads(q('torrents/files?hash='+digest,destination=True))
        assert len(files)==1 and files[0]['name']==name and files[0]['size']==size
        assert files[0]['index']==0 and files[0]['priority']==1 and files[0]['progress']==1
        assert not json.loads(q('torrents/webseeds?hash='+digest,destination=True))
        assert export_date(q('torrents/export?hash='+digest,destination=True))>=export_date(exported)
        return relay.identity
    assert t['id']==relay.remote and t['hashString']==digest and t['status']==0
    assert t['totalSize']==t['haveValid']==size and t['leftUntilDone']==t['haveUnchecked']==0
    assert not t['trackers'] and t['downloadedEver']==t['uploadedEver']==t['error']==0
    assert t['percentDone']==t['metadataPercentComplete']==1
    assert t['labels']==[relay.marker] and t['downloadDir']=='/jobs'
    assert len(t['files'])==len(t['fileStats'])==1 and t['files'][0]['name']==name
    assert t['files'][0]['length']==t['files'][0]['bytesCompleted']==t['fileStats'][0]['bytesCompleted']==size
    assert t['fileStats'][0]['wanted'] and t['fileStats'][0]['priority']==0
    return t['id'],t['labels'],t['addedDate']

def verify_receipt(journal, stage, identity):
    assert journal['stage'] == stage and journal['remote_id'] == digest
    assert journal['marker'] == relay.marker and journal['originally_active'] is True
    assert all(journal[k] == v for k, v in relay.reserved.items()
               if k not in ('stage', 'remote_id', 'target_added_at'))
    stamp = datetime.datetime.fromisoformat(journal['target_added_at'].replace('Z', '+00:00'))
    assert stamp.timestamp() == identity[2]


def interrupt(event):
    # Called under the relay lock only while the relevant response is outstanding.
    assert not fault.is_set() and not event.is_set()
    assert relay.victim is m and m in children and m.args[0] == '/work/monarr'
    assert m.poll() is None
    relay.mode = 'read'
    m.kill()
    event.set()


def expect_disconnect(event):
    try:
        run(False)
    except (ConnectionError, http.client.HTTPException):
        pass
    else:
        raise AssertionError('unexpected handoff response')
    assert event.wait(5) and m.wait(timeout=10) == -signal.SIGKILL


def effects(added):
    with relay.lock:
        assert not fault.is_set()
        assert guard.actions==['stop'] and guard.acked.is_set() and guard.stopped.is_set()
        assert guard.manifest.is_set() and relay.killed.is_set()
        assert relay.adds==relay.checks==int(added)
        if added and pair_hold:
            assert not relay.checking and not relay.stopped
            assert relay.last[0]==1 and relay.last[1] in stopped_states
        elif added:
            assert relay.checking and relay.stopped
    assert source()
    unchanged()
    if added:return complete_target()
    assert not target()

def rollback_effects():
    with relay.lock:
        assert not fault.is_set() and relay.mode == 'read'
        assert relay.injected == 1 and relay.confirmed and relay.restore_killed.is_set()
        assert not relay.killed.is_set() and not relay.check_killed.is_set()
        assert guard.actions == ['stop', 'start']
        assert guard.acked.is_set() and guard.stopped.is_set() and guard.manifest.is_set()
        assert relay.adds == relay.checks == 1 and relay.checking and relay.stopped
    assert active_source() and complete_target() == relay.identity
    assert receipt() == relay.restoring
    verify_receipt(relay.restoring, 'restoring', relay.identity)
    unchanged()


def run(preview, *, restoring_replay=False):
    payload=dict(source_backend='qbittorrent',source_instance_id='origin',target_backend='transmission',target_instance_id='transmission',info_hashes=[digest],dry_run=preview,remove_source=False,skip_hash_check=False,start_paused=True,flip_tracker_route=False,settle_ms=12000)
    if qbit_pair:
        payload.update(target_backend='qbittorrent',target_instance_id='destination')
    code,body,_=raw(8787,'POST','/api/v1/transfers/migrate',json.dumps(payload).encode(),{'Authorization':'Bearer '+admin,'Content-Type':'application/json'})
    assert code==200
    assert not any(k.encode() in body for k in keys)
    report=json.loads(body)
    info('preview' if preview else 'stage',report['planned'],report['migrated'],report['failed'])

    if qbit_pair:
        assert report['source_backend']==report['target_backend']=='qbittorrent'
        if report['failed']:
            detail=report['items'][0]['detail']
            known=('stopped recheck incomplete','destination ownership','destination rejected',
                   'destination not stopped','existing handoff fenced','destination identity changed',
                   'payload or source changed','source transfer absent','handoff could not be verified')
            info('HELD',next((msg for msg in known if msg in detail),'other policy'),
                 'adds',relay.adds,'checks',relay.checks,'observed',relay.checking)
    if restoring_replay or (pair_hold and not preview):
        if restoring_replay:
            assert interrupt_rollback and not preview and relay.mode == 'read'
        else:
            if relay.mode=='recover' and relay.checking and relay.stopped and report['migrated']==1:
                info('INELIGIBLE destination checking observed during unrestricted control')
                raise SystemExit(3)
            assert not relay.checking and not relay.stopped
        assert report['dry_run'] is False and not report['flipped_routes']
        assert report['total_candidates'] == report['failed'] == len(report['items']) == 1
        assert report['planned'] == report['migrated'] == 0
        row = report['items'][0]
        assert row['info_hash'] == digest and row['status'] == 'failed'
        if restoring_replay:
            assert 'existing handoff fenced' in row['detail']
        else:
            assert row['detail']=='stopped recheck incomplete, receipt retained for reconciliation'
        return
    assert report['total_candidates']==1 and report['failed']==0 and not report['flipped_routes']
    assert len(report['items'])==1 and report['items'][0]['info_hash']==digest and report['dry_run']==preview
    row=report['items'][0]
    if preview:
        assert not target() and not receipt() and active_source()
        assert not fault.is_set() and not guard.actions and relay.adds==relay.checks==0
        unchanged()
        assert report['planned']==1 and report['migrated']==0 and row['status']=='planned'
        return
    assert report['migrated']==1 and row['status']=='migrated'

def snapshot_qbit_candidate(*,destination=False):
    rows=json.loads(q('torrents/info?hashes='+digest,destination=destination))
    if not rows:
        return dict(present=False,state=None,progress=None,amount_left=None,files=[],trackers=[])
    assert len(rows)==1
    t=rows[0]
    raw_files=json.loads(q('torrents/files?hash='+digest,destination=destination))
    files=[
        dict(
            path=f['name'],
            length=f['size'],
            priority=f['priority'],
            normalized_priority='normal' if f['priority']==1 else ('skip' if f['priority']==0 else f"qbit:{f['priority']}"),
            progress=f['progress'],
        )
        for f in raw_files
    ]
    raw_trackers=json.loads(q('torrents/trackers?hash='+digest,destination=destination))
    trackers=[
        dict(tier=tr['tier'],url=tr['url'])
        for tr in raw_trackers
        if isinstance(tr.get('tier'),int)
        and tr['tier']>=0
        and not str(tr.get('url','')).startswith('** [')
    ]
    return dict(
        present=True,
        state=t['state'],
        progress=t['progress'],
        amount_left=t['amount_left'],
        files=files,
        trackers=trackers,
    )


def snapshot_transmission_candidate():
    rows=[t for t in target() if t['hashString']==digest]
    if not rows:
        return dict(present=False,state=None,progress=None,amount_left=None,files=[],trackers=[])
    assert len(rows)==1
    t=rows[0]
    tx_state={0:'stopped',1:'checkWait',2:'check',3:'downloadWait',4:'download',5:'seedWait',6:'seed'}.get(
        t['status'],f"status:{t['status']}"
    )
    files=[
        dict(
            path=f['name'],
            length=f['length'],
            priority=fs['priority'],
            wanted=fs['wanted'],
            normalized_priority='skip' if not fs['wanted'] else ('normal' if fs['priority']==0 else f"tx:{fs['priority']}"),
            progress=(fs['bytesCompleted']/f['length'] if f['length'] else 1.0),
        )
        for f,fs in zip(t['files'],t['fileStats'])
    ]
    trackers=[dict(tier=tr['tier'],url=tr['announce']) for tr in t.get('trackers',[])]
    return dict(
        present=True,
        state=tx_state,
        progress=t['percentDone'],
        amount_left=t['leftUntilDone'],
        files=files,
        trackers=trackers,
    )


def canonical_file_tuples(files):
    return [(f['path'],f['length'],f['normalized_priority'],f['progress']) for f in files]


gate2_snapshots={}


def emit_gate2_snapshot(label):
    src_snap=snapshot_qbit_candidate(destination=False)
    dst_snap=snapshot_qbit_candidate(destination=True) if qbit_pair else snapshot_transmission_candidate()
    journal=receipt()
    with relay.lock:
        actions=dict(
            origin_stops=guard.actions.count('stop'),
            origin_starts=guard.actions.count('start'),
            dest_adds=relay.adds,
            dest_checks=relay.checks,
            dest_resumes=relay.dest_resumes,
        )
    assert actions['dest_resumes']==0
    expected_files=[dict(path=name,length=size,normalized_priority='normal',progress=1.0)]
    expected_trackers=[]
    src_files_ok=src_snap['present'] and canonical_file_tuples(src_snap['files'])==canonical_file_tuples(expected_files)
    dst_files_ok=(not dst_snap['present']) or canonical_file_tuples(dst_snap['files'])==canonical_file_tuples(expected_files)
    src_trackers_ok=src_snap['present'] and src_snap['trackers']==expected_trackers
    dst_trackers_ok=(not dst_snap['present']) or dst_snap['trackers']==expected_trackers
    assert src_files_ok and dst_files_ok and src_trackers_ok and dst_trackers_ok
    dst_stopped_states=stopped_states if qbit_pair else ('stopped',)
    rollback_verified=bool(
        interrupt_rollback
        and label!='before_interruption'
        and src_snap['present']
        and src_snap['state'] in active_states
        and dst_snap['present']
        and dst_snap['state'] in dst_stopped_states
        and actions['dest_resumes']==0
    )
    forward_verified_stopped=bool(
        (not interrupt_rollback)
        and dst_snap['present']
        and dst_snap['state'] in dst_stopped_states
        and actions['dest_resumes']==0
    )
    snap=dict(
        label=label,
        mode=('interrupt-rollback' if interrupt_rollback else
              'interrupt-verification' if interrupt_verification else
              'qbit-pair-default' if pair_default else
              'qbit-pair-hold' if pair_hold else
              'qbit-pair' if qbit_pair else 'default'),
        candidate_hash=digest,
        receipt_stage=journal.get('stage'),
        source=src_snap,
        target=dst_snap,
        actions=actions,
        expected_files=expected_files,
        expected_trackers=expected_trackers,
        comparisons=dict(
            selected_files_match=src_files_ok and dst_files_ok,
            trackers_match=src_trackers_ok and dst_trackers_ok,
            zero_destination_resume_authority=actions['dest_resumes']==0,
            rollback_restored_active_source_with_stopped_destination=rollback_verified,
            forward_proven_stopped_destination=forward_verified_stopped,
        ),
    )
    encoded=json.dumps(snap,sort_keys=True)
    assert not any(k in encoded for k in keys)
    gate2_snapshots[label]=snap
    info('GATE2_SNAPSHOT',label,encoded)


def emit_gate2_compare():
    s0=gate2_snapshots['before_interruption']
    s1=gate2_snapshots['after_start_1']
    s2=gate2_snapshots['after_start_2']
    assert canonical_file_tuples(s0['source']['files'])==canonical_file_tuples(s1['source']['files'])==canonical_file_tuples(s2['source']['files'])
    assert canonical_file_tuples(s0['source']['files'])==canonical_file_tuples(s1['target']['files'])==canonical_file_tuples(s2['target']['files'])
    assert s0['source']['trackers']==s1['source']['trackers']==s2['source']['trackers']==s1['target']['trackers']==s2['target']['trackers']==[]
    assert s1['actions']==s2['actions']
    assert s1['actions']['dest_resumes']==s2['actions']['dest_resumes']==0
    assert s1['receipt_stage']==s2['receipt_stage']
    assert s1['target']['state']==s2['target']['state']
    compare=dict(
        candidate_hash=digest,
        mode=s2['mode'],
        before_stage=s0['receipt_stage'],
        start1_stage=s1['receipt_stage'],
        start2_stage=s2['receipt_stage'],
        before_source_state=s0['source']['state'],
        start1_source_state=s1['source']['state'],
        start2_source_state=s2['source']['state'],
        start1_target_state=s1['target']['state'],
        start2_target_state=s2['target']['state'],
        start1_actions=s1['actions'],
        start2_actions=s2['actions'],
        selected_files_identical=True,
        tracker_tiers_identical=True,
        zero_destination_resume_authority=True,
        rollback_authority=s2['comparisons']['rollback_restored_active_source_with_stopped_destination'],
        forward_stopped_authority=s2['comparisons']['forward_proven_stopped_destination'],
    )
    encoded=json.dumps(compare,sort_keys=True)
    assert not any(k in encoded for k in keys)
    info('GATE2_COMPARE',encoded)


children=[]
relay=None
guard=None
servers=[]
try:
    phase='clients'
    env={**os.environ,'LD_LIBRARY_PATH':'','XDG_CONFIG_HOME':'/config','XDG_DATA_HOME':'/config','XDG_CACHE_HOME':'/work/cache'}
    qb=start('/usr/bin/qbittorrent-nox','--webui-port=9099',env=env)
    wait(qb,login)
    v=q('app/version').decode().strip()
    assert v=='v5.0.4'
    if qbit_pair:
        phase='second profile'
        dest_env={**env,'HOME':str(profile),'XDG_CONFIG_HOME':str(profile),
                  'XDG_DATA_HOME':str(profile),'XDG_CACHE_HOME':str(profile/'cache')}
        tr=start('/usr/bin/qbittorrent-nox','--webui-port=9098','--profile='+str(profile),env=dest_env)
        wait(tr,lambda:login(9098,dest_secret,dest_head))
        assert qb.pid!=tr.pid and qhead!=dest_head and q('app/version',destination=True).strip()==b'v5.0.4'
        info('clients origin and destination qBittorrent 5.0.4, independent credentials and sessions')
        if pair_default or pair_hold:
            refresh=json.loads(q('sync/maindata?rid=0',destination=True))['server_state']['refresh_interval']
            assert refresh==1500
            info('PASS destination default refresh ms',refresh)
    else:
        tr=start('/work/transmission-daemon','-f','-g','/work/tx-conf',env=env)
        tv=wait(tr,version)
        assert tv.startswith('4.0.6')
        info('clients qBittorrent 5.0.4 Transmission 4.0.6')
    assert not target() and not json.loads(q('torrents/info'))
    add()
    time.sleep(.5)
    if not source():q('torrents/recheck',urlencode(dict(hashes=digest)))
    wait(qb,source)
    origin=json.loads(q('torrents/info'))[0]
    source_id=(origin['added_on'],origin['save_path'],origin['content_path'])
    assert Path(origin['save_path'])==file.parent and Path(origin['content_path'])==file
    for obs in (json.loads(q('torrents/info'))[0],json.loads(q('torrents/properties?hash='+digest))):
        info('v2 field', 'absent' if 'infohash_v2' not in obs else ('empty' if obs['infohash_v2']=='' else 'other'))
    files=json.loads(q('torrents/files?hash='+digest))
    assert len(files)==1 and files[0]['priority']==1 and files[0]['size']==size and files[0]['name']==name
    exported=q('torrents/export?hash='+digest)
    info('export',len(exported),'exact-info',inf in exported,'announce-key',b'8:announce' in exported)
    assert inf in exported and b'8:announce' not in exported and b'13:announce-list' not in exported

    phase='activate source'
    q('torrents/start',urlencode(dict(hashes=digest)))
    try:wait(qb,active_source)
    except RuntimeError:
        assert qb.poll() is None and states[-1] in stopped_states+('queuedUP',)
        unchanged()
        assert not target()
        info('INELIGIBLE origin not in active seeding state')
        raise SystemExit(3)
    assert not json.loads(q('torrents/webseeds?hash='+digest))
    unchanged()
    phase='preview'
    relay=RelayServer((addr,19098),Origin) if qbit_pair else RelayServer((addr,19091),Relay)
    relay.last=None
    relay.lock=threading.Lock()
    relay.mode='read'
    relay.adds=relay.checks=relay.dest_resumes=0
    relay.checking=relay.stopped=False
    relay.killed=threading.Event()
    relay.check_killed=threading.Event()
    relay.restore_killed=threading.Event()
    relay.injected=0
    relay.confirmed=False
    guard=RelayServer((addr,19099),Origin)
    guard.actions=[]
    guard.acked=threading.Event()
    guard.stopped=threading.Event()
    guard.manifest=threading.Event()
    for server in (relay,guard):
        server.sessions=set()
        worker=threading.Thread(target=server.serve_forever,daemon=True)
        worker.start()
        servers.append((server,worker))
    m=boot()
    run(True)
    if qbit_pair:
        assert relay.sessions and guard.sessions and relay.sessions.isdisjoint(guard.sessions)
    emit_gate2_snapshot('before_interruption')
    info('PASS active source, preview only, neither client changed')

    phase='interrupt accepted rollback' if interrupt_rollback else 'interrupt after confirmed pause'
    with relay.lock:
        relay.victim=m
        relay.mode='pause'
    if interrupt_rollback:
        expect_disconnect(relay.restore_killed)
        phase = 'restoring readback'
        assert receipt() == relay.restoring
        wait(qb, active_source)
        rollback_effects()
        info('PASS durable restoring fence after exit, active source and verified stopped copy')
        phase = 'reopen restoring and require refusal'
        time.sleep(1.2)
        m = boot()
        rollback_effects()
        run(False, restoring_replay=True)
        rollback_effects()
        stop(m)
        assert m.returncode == 0
        rollback_effects()
        emit_gate2_snapshot('after_start_1')
        phase = 'second reopen restoring and require refusal'
        time.sleep(1.2)
        m = boot()
        rollback_effects()
        run(False, restoring_replay=True)
        rollback_effects()
        stop(m)
        assert m.returncode == 0
        rollback_effects()
        emit_gate2_snapshot('after_start_2')
        emit_gate2_compare()
        info('PASS restoring replay fenced, one stop, one add, one verify, one start, no retirement or payload traffic')
    else:
        expect_disconnect(relay.killed)
        phase='reserved readback'
        pending=receipt()
        assert pending==relay.reserved and pending['stage']=='reserved'
        assert pending['marker']==relay.marker and pending['originally_active'] is True
        assert pending['remote_id'] is None and pending['target_added_at'] is None
        effects(False)
        info('PASS interrupted after stopped inspection, original reserved receipt, no add or recheck')

        phase='recover'
        time.sleep(1.2)
        m=boot()
        effects(False)
        with relay.lock:
            relay.victim = m
            relay.mode = 'recover'
        if interrupt_verification:
            phase = 'interrupt after checking_seen'
            expect_disconnect(relay.check_killed)
            checking = receipt()
            assert checking == relay.observed
            assert effects(True) == relay.identity
            verify_receipt(checking, 'checking_seen', relay.identity)
            info('PASS checking_seen survived exit before stopped readback reached Monarr')

            phase = 'recover from checking_seen'
            time.sleep(1.2)
            m = boot()
            # All further client writes are fenced, even during daemon startup.
            assert relay.mode == 'read' and receipt() == checking
            assert effects(True) == relay.identity
        run(False)
        with relay.lock:
            relay.mode = 'read'
        if pair_default:
            relay.timer.join(timeout=6)
            assert not relay.timer.is_alive() and not fault.is_set()
        if pair_hold:
            assert receipt()==relay.rechecking and effects(True)==relay.identity
        if interrupt_verification:
            phase = 'interrupt after verified'
            verified = receipt()
            assert verified == dict(checking, stage='verified')
            assert effects(True) == relay.identity
            verify_receipt(verified, 'verified', relay.identity)
            assert m in children and m.args[0] == '/work/monarr' and m.poll() is None
            m.kill()
            assert m.wait(timeout=10) == -signal.SIGKILL
            assert receipt() == verified and effects(True) == relay.identity
            emit_gate2_snapshot('after_start_1')
            info('PASS verified receipt survived abrupt exit without a repeated check')
        else:
            stop(m)
            assert m.returncode == 0
            emit_gate2_snapshot('after_start_1')
        journal = receipt()
        identity = effects(True)
        if pair_hold:
            assert journal==relay.rechecking and identity==relay.identity
            verify_receipt(journal, 'rechecking', identity)
            info('PASS missed observation held at rechecking despite complete stopped file')
        else:
            verify_receipt(journal, 'verified', identity)
            info('PASS original marker, observed checking followed by verified stopped destination')

        phase='held replay' if pair_hold else 'verified replay'
        time.sleep(1.2)
        m=boot()
        if pair_hold:
            assert receipt()==journal and effects(True)==identity
        run(False)
        stop(m)
        assert m.returncode==0 and receipt()==journal and effects(True)==identity
        emit_gate2_snapshot('after_start_2')
        emit_gate2_compare()
        if pair_hold:
            info('PASS restart held at rechecking, one stop, one add, one verify, no resume, retirement or payload traffic')
        else:
            info('PASS restart verified, one stop, one add, one verify, no resume, retirement or payload traffic')
finally:
    if pair_default and hasattr(relay,'release'):
        relay.release()
    for p in reversed(children):stop(p)
    for server,worker in reversed(servers):
        server.shutdown()
        worker.join(timeout=5)
        server.server_close()
