"""Offline P04-B/P07-C/D trial. Run only inside the disposable Linux profile.

Supply /work/monarr, Python 3.12+, official qbittorrent-nox 5.0.4 and
/work/samples from generate_first_library.py. For --transmission provide
/work/transmission-daemon 4.0.6 instead of qbittorrent-nox.
For --qbit-5.2.3 use the LinuxServer image with /app/qbittorrent-nox.
For --nzbget supply /work/nzbget 26.3. For --sabnzbd use the 5.1.3
Python profile in verify_sab_paused.py. Both use a local article fixture.
For --native use two local providers with a primary article missing.
No real accounts or libraries.
"""

import base64
import hashlib
import http.client
import json
import os
import secrets
import shutil
import socket
import sqlite3
import subprocess as sp
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlencode, urlsplit

phase = "isolation"


def failure(kind, value, tb):
    # Never log headers, credentials, executable output or bencoded payloads.
    while tb and tb.tb_next:
        tb = tb.tb_next
    print("FAIL", phase, kind.__name__, Path(tb.tb_frame.f_code.co_filename).name if tb else "",
          "line", tb.tb_lineno if tb else 0, flush=True)


sys.excepthook = failure
args = sys.argv[1:]
qbit_523 = "--qbit-5.2.3" in args
if qbit_523:
    args.remove("--qbit-5.2.3")
qbit_version = "5.2.3" if qbit_523 else "5.0.4"
protected_feed = "--protected" in args
tv_only = "--tv-only" in args
tv_check = "--tv-check" in args
tv_scheduled = "--tv-scheduled" in args
tv_ambiguous = "--tv-ambiguous" in args
qbit_vault = "--qbit-vault" in args
movie_scheduled = "--movie-scheduled" in args
wanted_backlog = "--wanted-backlog" in args
native_archive = "--native-archive" in args
torrent_archive = "--torrent-archive" in args
contention = "--contention" in args
poll_playback = "--poll-playback" in args
rest = [arg for arg in args if arg not in ("--protected", "--tv-only", "--tv-check", "--tv-scheduled", "--tv-ambiguous", "--qbit-vault", "--movie-scheduled", "--wanted-backlog", "--native-archive", "--torrent-archive", "--contention", "--poll-playback")]
if (not __debug__ or sys.platform != "linux" or os.geteuid() == 0
        or Path.cwd() != Path("/work")
        or len(args) != len(rest) + (1 if protected_feed else 0) + (1 if tv_only else 0) + (1 if tv_check else 0) + (1 if tv_scheduled else 0) + (1 if tv_ambiguous else 0) + (1 if qbit_vault else 0) + (1 if movie_scheduled else 0) + (1 if wanted_backlog else 0) + (1 if native_archive else 0) + (1 if torrent_archive else 0) + (1 if contention else 0) + (1 if poll_playback else 0)
        or rest not in ([], ["--transmission"], ["--nzbget"], ["--sabnzbd"], ["--native"])
        or (qbit_523 and rest)
        or (protected_feed and rest not in (["--nzbget"], ["--sabnzbd"], ["--native"]))
        or (tv_only and (protected_feed or rest))
        or (tv_check and not tv_only)
        or (tv_scheduled and not (tv_only and tv_check))
        or (tv_ambiguous and not tv_scheduled)
        or (qbit_vault and not (tv_only and tv_check))
        or (movie_scheduled and (tv_only or protected_feed or rest))
        or (wanted_backlog and not ((tv_only and tv_check and tv_scheduled and not tv_ambiguous) or movie_scheduled))
        or (native_archive and rest != ["--native"])
        or (torrent_archive and (rest or protected_feed or tv_only or tv_check or tv_scheduled or tv_ambiguous or movie_scheduled or native_archive))
        or (contention and (rest not in ([], ["--transmission"]) or protected_feed or tv_only or tv_check or tv_scheduled or tv_ambiguous or movie_scheduled or native_archive or torrent_archive))
        or (poll_playback and (rest != ["--native"] or protected_feed or tv_only or tv_check or tv_scheduled or tv_ambiguous or movie_scheduled or native_archive or torrent_archive or contention))):
    raise SystemExit("unsafe execution environment")
assert {n for _, n in socket.if_nameindex()} == {"lo"}
assert not Path("/proc/net/route").read_text().splitlines()[1:]
assert {d.name for d in Path("/sys/class/net").iterdir() if d.is_dir()} == {"lo"}
assert Path("monarr").is_file() and not Path("monarr").is_symlink()
for folder in ("/config", "/jobs"):
    assert not list(Path(folder).iterdir())
os.umask(0o077)
host = "127.0.0.1"
driver = rest[0][2:] if rest else "qbittorrent"
external = driver in ("nzbget", "sabnzbd")
native = driver == "native"
usenet = native or external
feed_key = secrets.token_hex(20) if protected_feed else None
doc_token = secrets.token_hex(20) if protected_feed else None
if protected_feed:
    import first_library_protected
if tv_only:
    import first_library_tv
if movie_scheduled:
    import first_library_movies
if torrent_archive:
    import first_library_torrent_archive
if contention:
    import first_library_contention
if poll_playback:
    import first_library_polling
archive_log = first_library_torrent_archive.BoundedDaemonLog() if torrent_archive else None
active_contention = None
admin = secrets.token_hex(32)
vault_key = secrets.token_hex(32) if qbit_vault else None
usenet_compat_key = secrets.token_hex(24) if poll_playback else None
compat = {} if tv_only else {domain: secrets.token_hex(24) for domain in ("sonarr", "radarr")}
secrets_by_port = {}
cookies = {}
children = []
services = []
posts = []
adds = []
gets = []
scores = {}
qualities = {}
policy_revisions = {}
tracker_snapshots = {}
lost = threading.Event()
better_visible = threading.Event()
fault = threading.Event()
threading.excepthook = lambda _: fault.set()
db_path = "/work/data/app.db"
dirs = ["data", "cache", "/jobs/source", "/jobs/mirror", "/jobs/tv", "/jobs/staging"]
if not tv_only:
    dirs.append("/jobs/movies")
if torrent_archive:
    dirs.extend(["/jobs/archive", "/jobs/usenet"])
for name in dirs:
    Path(name).mkdir()
if torrent_archive:
    Path("/jobs/archive").chmod(0o700)
    Path("/jobs/usenet").chmod(0o700)
titles = {
    "pack": "Night.Ferry.S01.1080p.WEB-DL-GRP",
    "better": "Night.Ferry.S01E01.1080p.BluRay-GRP",
}
if not tv_only:
    titles["hd"] = "Glass.Harbor.2023.1080p.WEB-DL-GRP"
    titles["uhd"] = "Glass.Harbor.2023.2160p.UHD.BluRay.REMUX-GRP"
names = {k: t + ".mkv" for k, t in titles.items() if k != "pack"}
names.update(e1="Night.Ferry.S01E01.1080p.WEB-DL.mkv",
             e2="Night.Ferry.S01E02.1080p.WEB-DL.mkv")
if not tv_only:
    names["late"] = "Glass.Harbor.2023.720p.WEB-DL.mkv"
samples = {k: Path("samples", k + ".mkv").read_bytes() for k in names}
assert all(1024 < len(b) < 1024**2 for b in samples.values())


def raw(port, method, path, body=None, headers=None):
    conn = http.client.HTTPConnection(host, port, timeout=25)
    try:
        conn.request(method, path, body, headers or {})
        reply = conn.getresponse()
        return reply.status, reply.read(), {k.lower(): v for k, v in reply.getheaders()}
    finally:
        conn.close()


def wait(fn, seconds=20):
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        assert not fault.is_set()
        try:
            found = fn()
            if found:
                return found
        except (ConnectionError, http.client.HTTPException):
            pass
        time.sleep(0.1)
    raise TimeoutError()


def start(*args, env=None, log_capture=None):
    if log_capture is not None:
        p = sp.Popen(args, env=env, stdout=sp.PIPE, stderr=sp.STDOUT)
        log_capture.attach(p)
    else:
        p = sp.Popen(args, env=env, stdout=sp.DEVNULL, stderr=sp.DEVNULL)
    children.append(p)
    return p


def stop(p, crash=False):
    if p.poll() is None:
        p.kill() if crash else p.terminate()
    try:
        p.wait(12)
    except sp.TimeoutExpired:
        p.kill()
        p.wait()
        raise


def query(sql, params=()):
    db = sqlite3.connect("file:" + db_path + "?mode=ro", uri=True)
    try:
        return db.execute(sql, params).fetchall()
    except sqlite3.OperationalError as err:
        msg = str(err).lower()
        frame = sys._getframe(1)
        print(
            "SQLITE OperationalError",
            getattr(err, "sqlite_errorname", None),
            f"{Path(frame.f_code.co_filename).name}:{frame.f_lineno}",
            {
                "no such column": "no such column" in msg,
                "no such table": "no such table" in msg,
                "locked": "locked" in msg,
                "ambiguous": "ambiguous" in msg,
            },
            flush=True,
        )
        raise
    finally:
        db.close()


def api(path, obj=None, expected=(200, 201, 202)):
    verb = "GET" if obj is None else "POST"
    status, data, _ = raw(8787, verb, "/api/v1/" + path, None if obj is None else json.dumps(obj),
                          {"Authorization": "Bearer " + admin, "Content-Type": "application/json"})
    if status not in expected:
        # A fixed vocabulary distinguishes a client read failure from a
        # rejected write without recording any upstream message or URL.
        clues = [v for v in ("unconfirmed", "timeout", "timed out", "refused", "forbidden",
                             "unauthorized", "connection", "indexer", "qbittorrent", "transfer",
                             "credential", "login", "status 403", "status 401", "cooldown")
                 if v.encode() in data.lower()]
        print("HTTP", status, path.split("/")[-1], clues, flush=True)
        raise AssertionError()
    return json.loads(data) if data else None


def q(port, path, data=None, mime="application/x-www-form-urlencoded"):
    code, body, _ = raw(port, "GET" if data is None else "POST", "/api/v2/" + path, data,
                        {"Cookie": cookies[port], "Content-Type": mime})
    assert code == 200
    return body


def client(port, root):
    profile = Path("/config", str(port))
    conf = profile / "qBittorrent" / "config"
    conf.mkdir(parents=True)
    password = secrets.token_hex(24)
    secrets_by_port[port] = password
    salt = os.urandom(16)
    verifier = hashlib.pbkdf2_hmac("sha512", password.encode(), salt, 100000)
    hashed = ":".join(base64.b64encode(x).decode() for x in (salt, verifier))
    (conf / "qBittorrent.conf").write_text(f"""[Preferences]
WebUI\\Password_PBKDF2="@ByteArray({hashed})"
WebUI\\Username=admin
WebUI\\Address=127.0.0.1
WebUI\\LocalHostAuth=true
WebUI\\CSRFProtection=true
WebUI\\HostHeaderValidation=true
WebUI\\Enabled=true
WebUI\\Port={port}
[BitTorrent]
Session\\Port={port + 1000}
Session\\DHTEnabled=false
Session\\LSDEnabled=false
Session\\PeXEnabled=false
Session\\InterfaceName=lo
Session\\DefaultSavePath=/jobs/{root}
Session\\AddTorrentStopped=false
[LegalNotice]
Accepted=true
""")
    env = dict(os.environ, LD_LIBRARY_PATH="", HOME=str(profile), XDG_CONFIG_HOME=str(profile),
               XDG_DATA_HOME=str(profile), XDG_CACHE_HOME=str(profile / "cache"))
    executable = "/app/qbittorrent-nox" if qbit_523 else "/usr/bin/qbittorrent-nox"
    p = start(executable, f"--webui-port={port}", "--profile=" + str(profile), env=env)

    def login():
        assert p.poll() is None
        status, _, h = raw(port, "POST", "/api/v2/auth/login",
                           urlencode(dict(username="admin", password=password)),
                           {"Content-Type": "application/x-www-form-urlencoded"})
        assert status in (200, 204)
        cookies[port] = h["set-cookie"].split(";")[0]
        return True

    wait(login)
    assert q(port, "app/version").strip() == ("v" + qbit_version).encode()
    assert not json.loads(q(port, "torrents/info"))
    if port == owner:
        # Keep all four completed seeds active. The default upload queue
        # can leave the fourth waiting even after verification succeeds.
        q(port, "app/setPreferences", urlencode({"json": json.dumps({
            "max_active_uploads": 6, "max_active_torrents": 8})}))
        prefs = json.loads(q(port, "app/preferences"))
        assert prefs["max_active_uploads"] == 6 and prefs["max_active_torrents"] == 8
    for category in ("tv", "movies"):
        q(port, "torrents/createCategory", urlencode(dict(category=category, savePath="/jobs/" + root)))


def encode(v):
    if isinstance(v, int):
        return b"i%d" % v + b"e"
    if isinstance(v, list):
        return b"l" + b"".join(map(encode, v)) + b"e"
    if isinstance(v, dict):
        return b"d" + b"".join(encode(k) + encode(x) for k, x in sorted(v.items())) + b"e"
    data = v.encode() if isinstance(v, str) else v
    return str(len(data)).encode() + b":" + data


def payload(key, root):
    directory = Path("/jobs", root)
    if key == "pack" and torrent_archive:
        return first_library_torrent_archive.build_pack_payload(
            directory, titles[key], names, samples, encode
        )
    if key == "pack":
        directory /= titles[key]
        directory.mkdir()
        ordered = ["e1", "e2"]
        info = {"name": titles[key], "files": [
            {"length": len(samples[k]), "path": [names[k]]} for k in ordered]}
    else:
        ordered = [key]
        info = {"name": names[key], "length": len(samples[key])}
    for k in ordered:
        (directory / names[k]).write_bytes(samples[k])
    blob = b"".join(samples[k] for k in ordered)
    # Same payload, different hash on Transmission to test colliding numeric IDs.
    piece = 32768 if driver == "transmission" and root == "mirror" else 16384
    info["piece length"] = piece
    info["pieces"] = b"".join(hashlib.sha1(blob[i:i + piece]).digest() for i in range(0, len(blob), piece))
    return encode({"info": info}), hashlib.sha1(encode(info)).hexdigest()


if usenet:
    from first_library_news import News
    if native:
        import first_library_native
        spare = News(names, samples, fault, "backup", archive=native_archive)
    elif driver == "sabnzbd":
        from first_library_sab import Queue
    else:
        from first_library_nzbget import Queue
    news = News(names, samples, fault, "primary" if native else None, archive=native_archive)
    docs = news.docs
else:
    docs = {key: payload(key, "source") for key in titles}
control = payload("pack", "mirror")
owner = 9099
mirror = 9098
pack_hash = docs["pack"][1]
tx = None
if driver == "transmission":
    from first_library_transmission import Transmission
    tx = Transmission(raw, start, stop, wait, owner, mirror, docs, control)
elif not usenet:
    assert control == docs["pack"]


def confirmed_add(reply, expected):
    if not qbit_523:
        assert reply.strip() == b"Ok."
        return
    receipt = json.loads(reply)
    counts = [receipt[k] for k in ("success_count", "failure_count", "pending_count")]
    assert all(type(v) is int for v in counts) and counts == [1, 0, 0]
    ids = receipt["added_torrent_ids"]
    assert isinstance(ids, list) and [v.lower() for v in ids] == [expected.lower()]


def pause_mirror():
    if tx:
        return tx.pause()
    boundary = secrets.token_hex(16)
    data = b""
    for key, value in dict(stopped="true", paused="true", autoTMM="false", savepath="/jobs/mirror",
                           skip_checking="false", contentLayout="Original").items():
        data += (f'--{boundary}\r\nContent-Disposition: form-data; name="{key}"\r\n\r\n{value}\r\n').encode()
    data += (f'--{boundary}\r\nContent-Disposition: form-data; name="torrents"; filename="s.torrent"'
             '\r\nContent-Type: application/x-bittorrent\r\n\r\n').encode()
    data += docs["pack"][0] + f"\r\n--{boundary}--\r\n".encode()
    confirmed_add(q(mirror, "torrents/add", data, "multipart/form-data; boundary=" + boundary), pack_hash)
    # The manual stopped add may defer piece verification. Complete it while
    # Monarr is down, then freeze this profile as the read-only control.
    wait(lambda: json.loads(q(mirror, "torrents/info")))
    if not stopped_mirror():
        q(mirror, "torrents/recheck", urlencode(dict(hashes=pack_hash)))
    wait(stopped_mirror)


def stopped_mirror():
    if native:
        rows = query(
            "SELECT checkpoint,manifest IS NULL,removed "
            "FROM usenet_jobs WHERE info_hash=? AND instance_id='usenet'",
            (docs["hold"][1],),
        )
        if len(rows) != 1:
            return False
        checkpoint_raw, no_manifest, removed = rows[0]
        return (
            first_library_native.checkpoint_state(checkpoint_raw) == "paused"
            and no_manifest == 1
            and removed == 0
        )
    if external:
        return queue.stopped()
    if tx:
        return tx.stopped()
    rows = json.loads(q(mirror, "torrents/info"))
    if not rows:
        return False
    assert len(rows) == 1 and rows[0]["hash"] == pack_hash
    row = rows[0]
    assert row["downloaded"] == 0 and row["uploaded"] == 0
    assert row.get("downloaded_session", 0) == 0 and row.get("uploaded_session", 0) == 0
    assert row["dlspeed"] == 0 and row["upspeed"] == 0
    assert not row["tags"]
    if row["state"] in ("stoppedUP", "pausedUP") and row["progress"] == 1:
        assert row["amount_left"] == 0
        return True
    return False


def accepted(key):
    adds.append(key)
    if key == "pack" and not lost.is_set():
        lost.set()
        return True
    return False


queue = Queue(raw, start, wait, docs, accepted) if external else None


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def respond(self, code, data, kind, extra=()):
        try:
            self.send_response(code)
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Content-Type", kind)
            for k, v in extra:
                self.send_header(k, v)
            self.end_headers()
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def handle_call(self):
        path = urlsplit(self.path).path
        size = int(self.headers.get("Content-Length", 0))
        assert 0 <= size < 1024**2
        body = self.rfile.read(size)
        if path == "/api" and self.command == "GET":
            if protected_feed:
                qargs = parse_qs(urlsplit(self.path).query, keep_blank_values=True)
                if qargs.get("apikey") != [feed_key]:
                    fault.set()
                    return self.respond(403, b"", "text/plain")
            feed = '<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>'
            for key, title in titles.items():
                if tv_scheduled and key == "better" and not better_visible.is_set():
                    continue
                url = "http://127.0.0.1:19099/get/" + key + (f"?token={doc_token}" if protected_feed else "")
                guid_val = f"private-{feed_key}-{key}" if protected_feed else key
                length = {"pack": 8, "hd": 4, "uhd": 32, "better": 5}[key] << 30
                if usenet:
                    feed += (f'<item><title>{title}</title><guid>{guid_val}</guid><link>{url}</link>'
                             f'<size>{length}</size><enclosure url="{url}" length="{length}" '
                             'type="application/x-nzb"/></item>')
                    continue
                feed += (f'<item><title>{title}</title><guid>{guid_val}</guid><link>{url}</link>'
                         f'<enclosure url="{url}" length="{length}" type="application/x-bittorrent"/>'
                         '<torznab:attr name="seeders" value="20"/>'
                         f'<torznab:attr name="infohash" value="{docs[key][1]}"/></item>')
            return self.respond(200, (feed + "</channel></rss>").encode(), "application/xml")
        if path.startswith("/get/"):
            if protected_feed:
                qargs = parse_qs(urlsplit(self.path).query, keep_blank_values=True)
                if self.command != "GET" or qargs != {"token": [doc_token]}:
                    fault.set()
                    return self.respond(403, b"", "text/plain")
            key = path.split("/")[-1]
            if tv_scheduled and key == "better" and not better_visible.is_set():
                fault.set()
                return self.respond(404, b"", "text/plain")
            gets.append(key)
            if key == "better" and active_contention is not None:
                active_contention.on_better_download()
            return self.respond(200, docs[key][0], "application/x-nzb" if usenet else "application/x-bittorrent")
        if path == "/events":
            data = json.loads(body)
            if data.get("event_kind") in ("file_imported", "media_upgraded"):
                posts.append(data["delivery_id"])
                if len(posts) == 1:
                    return
            return self.respond(204, b"", "text/plain")
        if external:
            return queue.relay(self, path, body)
        if tx:
            return tx.relay(self, path, body, accepted)
        assert path.startswith("/api/v2/")
        if path.rstrip("/") == "/api/v2/torrents/delete":
            fault.set()
            raise AssertionError("unexpected qbit delete")
        headers = {k: v for k, v in self.headers.items() if k.lower() in
                   ("cookie", "content-type", "authorization", "accept")}
        status, reply, hdr = raw(owner, self.command, self.path, body or None, headers)
        if status >= 400:
            print("client HTTP", status, "add" if path.endswith("/add") else "read or login", flush=True)
        if path == "/api/v2/torrents/add" and self.command == "POST":
            key, = [k for k, (doc, _) in docs.items() if doc in body]
            assert status == 200
            confirmed_add(reply, docs[key][1])
            if accepted(key):
                return
        self.respond(status, reply, hdr.get("content-type", "application/octet-stream"),
                     [(k, v) for k, v in hdr.items() if k in ("set-cookie", "content-disposition")])

    def do_GET(self):
        try:
            self.handle_call()
        except Exception as err:
            failure(type(err), err, err.__traceback__)
            fault.set()
            self.respond(500, b"", "text/plain")

    do_POST = do_GET


def client_config(stalling_port=None):
    if native:
        if stalling_port is not None:
            return first_library_native.config(
                stalling_port, stalling_port, archive=native_archive,
            )
        return first_library_native.config(
            news.server.server_address[1], spare.server.server_address[1], archive=native_archive,
        )
    if external:
        return queue.config()
    if tx:
        return tx.config()
    read_only = str(tv_check).lower()
    allowed = 'allowed_write_categories=["tv"]\n' if tv_check else ""
    origin_password = "${secret:clients.qbittorrent.origin.password}" if qbit_vault else secrets_by_port[owner]
    mirror_password = "${secret:clients.qbittorrent.mirror.password}" if qbit_vault else secrets_by_port[mirror]
    return f"""[clients]
default_backend="qbittorrent"
sync_interval_secs=2
auto_reannounce_unregistered=false
[clients.qbittorrent]
id="origin"
url="http://127.0.0.1:19099"
username="admin"
password="{origin_password}"
read_only={read_only}
{allowed}tuner_enabled=false
[[clients.qbittorrent_instances]]
id="mirror"
url="http://127.0.0.1:9098"
username="admin"
password="{mirror_password}"
read_only=true
tuner_enabled=false
"""


def configure(hold=False, tv_automation=False, tv_canary_ids=(),
              movie_automation=False, movie_canary_ids=(), movie_torrent_instance=None,
              auto_import=True, stalling_port=None,
              daily_quota_bytes=None, max_active_downloads=None, primary_only=False):
    clients = client_config(stalling_port=stalling_port)
    if primary_only:
        assert native
        head, sep, tail = clients.partition('[[usenet.servers]]\nname="backup"\n')
        assert sep
        proc_idx = tail.find("[usenet.processing]")
        clients = head + (tail[proc_idx:] if proc_idx != -1 else "")
    if hold:
        assert native
        clients = clients.replace("[usenet]\n", '[usenet]\npause_until="2099-01-01T00:00:00Z"\n')
    if max_active_downloads is not None:
        assert native
        clients = clients.replace("[usenet]\n", f"[usenet]\nmax_active_downloads={max_active_downloads}\n")
    if daily_quota_bytes is not None:
        assert native
        clients = clients.replace("[usenet]\n", f"[usenet]\ndaily_quota_bytes={daily_quota_bytes}\n")
    tv_sched_cfg = ""
    if tv_automation:
        tv_sched_cfg = (
            "tv_automation_dry_run=false\n"
            f"tv_canary_item_ids={json.dumps(list(tv_canary_ids))}\n"
            "rss_sync_interval_secs=60\n"
        )
    if tv_only:
        tv_instance_cfg = 'tv_torrent_instance="origin"\n' if (tv_scheduled and not tv_ambiguous) else ""
        Path("monarr.toml").write_text(f"""
[general]
data_dir="/work/data"
db_path="{db_path}"
shutdown_timeout_secs=5
log_level="warn"
lock_runtime_mutations=false
[modules]
indexers=true
bt_external=true
usenet=false
media_tv=true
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
mediaserver=true
plex=false
web=true
mcp=false
[globe]
auto_detect_wan_home=false
[web]
bind_addr="127.0.0.1:8787"
auth_token="{admin}"
auth_bypass_local_lan=false
enable_mcp_http=false
enable_sonarr_compat=false
enable_radarr_compat=false
enable_torznab_proxy=false
enable_seerr_compat=false
enable_requests_portal=false
[web.usenet_compat]
enabled=false
{clients}[storage]
download_roots=["/jobs/source"]
media_roots=["/jobs/tv"]
staging_dir="/jobs/staging"
import_mode="hardlink"
[media]
tv_root="/jobs/tv"
tv_download_category="tv"
auto_import_on_complete=true
{tv_instance_cfg}tv_automation_enabled={str(tv_automation).lower()}
{tv_sched_cfg}movie_automation_enabled=false
[[indexers]]
id="fixture"
name="Fixture"
kind="torznab"
url="http://127.0.0.1:19099/api"
ignore_env_proxy=true
""")
        Path("monarr.toml").chmod(0o600)
        return
    movie_instance_cfg = f'movie_torrent_instance="{movie_torrent_instance}"\n' if movie_torrent_instance else ""
    movie_sched_cfg = ""
    if movie_automation:
        movie_sched_cfg = (
            "movie_automation_dry_run=false\n"
            f"movie_canary_item_ids={json.dumps(list(movie_canary_ids))}\n"
            "rss_sync_interval_secs=60\n"
        )
    download_roots = '["/jobs/source","/jobs/archive"]' if torrent_archive else '["/jobs/source"]'
    torrent_archive_cfg = 'torrent_archive_root="/jobs/archive"\n' if torrent_archive else ""
    torrent_processing_cfg = (
        '[usenet]\ndownload_dir="/jobs/usenet"\n'
        '[usenet.processing]\nenabled=true\nworker_dir="/scratch"\narchive_bin="monarr-archive"\n'
        if torrent_archive else ""
    )
    usenet_compat_cfg = (
        "[web.usenet_compat]\n"
        "enabled=true\n"
        f'api_key="{usenet_compat_key}"\n'
        "writable=false\n"
        'categories=["tv"]\n'
        if poll_playback else ""
    )
    # All paths live in private tmpfs. Only the second profile is read-only
    # to Monarr. The fixture operator creates its paused copy separately.
    Path("monarr.toml").write_text(f"""
[general]
data_dir="/work/data"
db_path="{db_path}"
shutdown_timeout_secs=5
log_level="warn"
lock_runtime_mutations=false
[modules]
indexers=true
bt_external={str(not usenet).lower()}
usenet={str(usenet).lower()}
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
requests=true
retention=false
notifications=true
live_tv=false
horizon=false
mediaserver=true
plex=false
web=true
mcp=false
[globe]
auto_detect_wan_home=false
[web]
bind_addr="127.0.0.1:8787"
auth_token="{admin}"
auth_bypass_local_lan=false
enable_mcp_http=false
enable_sonarr_compat=true
enable_radarr_compat=true
sonarr_compat_api_key="{compat['sonarr']}"
radarr_compat_api_key="{compat['radarr']}"
{usenet_compat_cfg}{clients}{torrent_processing_cfg}[storage]
download_roots={download_roots}
media_roots=["/jobs/tv","/jobs/movies"]
staging_dir="/jobs/staging"
import_mode="{'copy' if usenet else 'hardlink'}"
[media]
tv_root="/jobs/tv"
movie_root="/jobs/movies"
{torrent_archive_cfg}auto_import_on_complete={str(auto_import).lower()}
tv_automation_enabled={str(tv_automation).lower()}
{tv_sched_cfg}{movie_instance_cfg}movie_automation_enabled={str(movie_automation).lower()}
{movie_sched_cfg}[[indexers]]
id="fixture"
name="Fixture"
kind="{'newznab' if usenet else 'torznab'}"
url="http://127.0.0.1:19099/api"
{f'api_key="{feed_key}"' + chr(10) if protected_feed else ''}ignore_env_proxy=true
[arr.notifications]
dry_run=false
max_retries=3
request_timeout_secs=2
allow_private_targets=true
[[arr.notifications.channels]]
name="library"
kind="webhook"
target="http://127.0.0.1:19099/events"
allow_local=true
enabled=true
""")


def boot(config="monarr.toml"):
    if archive_log is not None:
        archive_log.clear()
    env = dict(os.environ, MONARR_VAULT_KEY=vault_key) if qbit_vault else None
    p = start("/work/monarr", "-c", config, "serve", env=env, log_capture=archive_log)

    def live():
        assert p.poll() is None
        return raw(8787, "GET", "/livez")[0] == 200

    wait(live)
    return p


def catalog():
    tv = api("library", dict(kind="tv", title="Night Ferry", year=2024, monitored=True,
                             root_path="/jobs/tv", quality_profile="hd-bluray-web"))["id"]
    film = api("library", dict(kind="movie", title="Glass Harbor", year=2023, monitored=True,
                               root_path="/jobs/movies", quality_profile="uhd-remux"))["id"]
    for i in (1, 2):
        api(f"library/{tv}/nodes", dict(id=f"episode-{i}", title=f"Episode {i}",
            node_kind="episode", index_number=1, secondary_index=i, monitored=True,
            air_or_release_at="2024-01-01T00:00:00Z"))
    return tv, film


def seed_config(tv, film):
    # Baseline only, with the daemon stopped. All trial observations are read only.
    db = sqlite3.connect(db_path)
    stamp = "2026-01-01T00:00:00+00:00"
    naming = dict(rename_episodes=True, replace_illegal_characters=True,
                  colon_replacement_format="smart", multi_episode_style="prefixed_range",
                  standard_episode_format="{Original Filename}", daily_episode_format="{Original Filename}",
                  anime_episode_format="{Original Filename}", series_folder_format="{Series Title}",
                  season_folder_format="Season {season:00}", specials_folder_format="Specials")
    try:
        db.execute("INSERT OR REPLACE INTO naming_configs VALUES('tv',?,?)", (json.dumps(naming), stamp))
        db.execute("UPDATE catalog_items SET metadata_json=json_set(metadata_json, '$.allow_dual_version',json('true')) WHERE id=?", (film,))
        db.execute("UPDATE catalog_items SET metadata_json=json_set(metadata_json, '$.season_folder',json('true')) WHERE id=?", (tv,))
        for ident, item, approved, uhd in (("season", tv, True, False), ("hold", tv, False, False),
                                          ("hd", film, False, False), ("uhd", film, True, True)):
            db.execute("""INSERT INTO media_requests
              (id,kind,title,requested_by,status,catalog_item_id,created_at,updated_at,season_numbers_json,
               media_status,is_4k,approved_by)
              SELECT ?,kind,title,?,?,id,?,?,?,?,?,? FROM catalog_items WHERE id=?""",
              (ident, ident, "approved" if approved else "pending", stamp, stamp, "[1]" if item == tv else None,
               "processing" if approved else "pending", uhd, "reviewer" if approved else None, item))
        db.commit()
    finally:
        db.close()


def approve_hd(film):
    # The existing HD catalog link needs moderation without a provisioner call.
    # Stale reviews, invalid input and repeats must leave no new approval.
    route = "request/hd/approve"
    stamp = "2026-01-01T00:00:00Z"
    assert query("SELECT 1 FROM schema_migrations WHERE version=54") == [(1,)]
    current = query("SELECT * FROM media_requests WHERE id='hd'")
    # Monarr holds its WAL exclusively. Inspect SQLite only between boots.
    daemon = boot()
    for bad, code in [("2025-12-31T00:00:00Z", 403), ("invalid", 400), (None, 400)]:
        api(route, dict(expected_revision=bad), expected=(code,))
    stop(daemon)
    assert query("SELECT * FROM media_requests WHERE id='hd'") == current
    assert not query("SELECT 1 FROM request_approvals WHERE request_id='hd'")
    assert not query("SELECT 1 FROM request_reservations WHERE request_id='hd'")
    daemon = boot()
    reply = api(route, dict(expected_revision=stamp, approved_by="spoof", moderator_user_id="spoof"))
    assert reply["id"] == "hd" and reply["catalog_item_id"] == film
    assert reply["status"] == "approved" and reply["approved_by"] == "admin"
    stop(daemon)
    approved = query("SELECT * FROM media_requests WHERE id='hd'")
    daemon = boot()
    api("requests/hd/approve", dict(expected_revision=stamp), expected=(403,))
    stop(daemon)
    assert query("SELECT * FROM media_requests WHERE id='hd'") == approved
    assert query("""SELECT actor_kind,actor_id,state,provision FROM request_approvals
                    JOIN request_reservations USING(request_id) WHERE request_id='hd'""") == [
                        ("service", "admin", "recorded", "none")]
    assert not adds and not query("SELECT 1 FROM transfer_bindings")
    print("PASS stale, malformed and repeated moderation refused, one recorded HD approval")


def policy_digest():
    # Test-side pin. A preset name alone is insufficient if the binary changes.
    snapshot = {"binary": hashlib.sha256(Path("monarr").read_bytes()).hexdigest(),
                "profiles": query("SELECT title,quality_profile FROM catalog_items ORDER BY title")}
    assert snapshot["profiles"] == [("Glass Harbor", "uhd-remux"), ("Night Ferry", "hd-bluray-web")]
    for table in ("quality_profiles", "custom_formats", "quality_definitions", "delay_profiles", "release_profiles"):
        snapshot[table] = sorted(query(f"SELECT * FROM {table}"), key=repr)
    return hashlib.sha256(json.dumps(snapshot, sort_keys=True).encode()).hexdigest()


def search_candidate(item, key):
    request = dict(user_invoked=True, include_youtube=False)
    if key == "pack":
        request["season"] = 1
    if key == "better":
        request["node_id"] = "episode-1"
    report = api(f"library/{item}/interactive-search", request)
    matches = [r for r in report["results"] if r["candidate"]["title"] == titles[key]]
    if len(matches) != 1 or not matches[0]["approved"]:
        print("search", key, len(matches), len(report["errors"]),
              [r.get("reason") for row in matches for r in row["rejections"]])
        raise AssertionError()
    row = matches[0]
    assert not report["errors"]
    revision = row["policy_revision"]
    assert len(revision) == 64 and all(ch in "0123456789abcdef" for ch in revision)
    assert policy_revisions.setdefault(item, revision) == revision
    scores[key] = row["custom_format_score"]
    qualities[key] = row["quality"]
    assert row["title_matched"] and row["candidate"]["protocol"] == ("usenet" if usenet else "torrent")
    return row, revision, report


def grab(item, key):
    if driver == "qbittorrent" and key != "pack":
        # A live API socket does not establish that the restarted service
        # has read both profiles. Require their exact inventory before a grab.
        def ready():
            rows = api("transfers")["transfers"]
            observed = sorted((r["instance_id"], r["info_hash"]) for r in rows)
            expected = [("origin", docs[k][1]) for k in adds] + [("mirror", pack_hash)]
            return observed == sorted(expected)

        wait(ready, seconds=25)
    row, revision, _ = search_candidate(item, key)
    obj = dict(candidate=row["candidate"], node_ids=row["target_node_ids"],
               policy_revision=revision, instance_id="usenet" if native else "origin")
    if usenet:
        obj["category"] = "tv" if key in ("pack", "better") else "movies"
    if key == "pack":
        assert set(obj["node_ids"]) == {"episode-1", "episode-2"}
        for bad, expected in [("0" * 64, 403), (None, 400)]:
            invalid = dict(obj, force=True, policy_revision=bad)
            code, _, _ = raw(8787, "POST", f"/api/v1/library/{item}/grab", json.dumps(invalid),
                             {"Authorization": "Bearer " + admin, "Content-Type": "application/json"})
            assert code == expected, (code, expected)
            assert not adds and not gets and not lost.is_set()
    if protected_feed and key == "pack" and native:
        first_library_protected.grab_pack_native(
            raw, api, None, admin, item, pack_hash, obj,
            feed_key, doc_token, adds, gets, lost,
        )
    elif protected_feed and key == "pack":
        first_library_protected.grab_pack(
            raw, admin, item, titles["pack"], obj["node_ids"], revision,
            feed_key, doc_token, adds, gets, lost,
        )
    elif key == "pack" and native:
        conn = http.client.HTTPConnection(host, 8787, timeout=25)
        try:
            conn.request(
                "POST",
                f"/api/v1/library/{item}/grab",
                json.dumps(obj),
                {"Authorization": "Bearer " + admin, "Content-Type": "application/json"},
            )
            reply = conn.getresponse()
            assert reply.status in (200, 201, 202), reply.status
        finally:
            conn.close()
        lost.set()
        adds.append("pack")
        transfers = api("transfers").get("transfers", [])
        assert any(
            isinstance(r, dict) and r.get("info_hash") == pack_hash and r.get("instance_id") == "usenet"
            for r in transfers
        )
        assert gets == ["pack"], gets
    elif key == "pack" and not native:
        code, _, _ = raw(8787, "POST", f"/api/v1/library/{item}/grab", json.dumps(obj),
                        {"Authorization": "Bearer " + admin, "Content-Type": "application/json"})
        if not lost.is_set() or not 400 <= code < 600:
            print("submission", code, lost.is_set(), flush=True)
            raise AssertionError()
    else:
        result = api(f"library/{item}/grab", obj)
        if protected_feed:
            first_library_protected.assert_no_secrets(
                json.dumps(result),
                (feed_key, doc_token, "private-", "127.0.0.1:19099", admin),
            )
        assert result["info_hash"] == docs[key][1]
        if native:
            adds.append(key)
        if usenet:
            assert "attempt" not in result
        else:
            assert result["attempt"]["instance_id"] == "origin"


def active():
    return query("SELECT id,path FROM media_files WHERE superseded=0 ORDER BY path")


def evidence(path):
    s = path.stat()
    return (s.st_dev, s.st_ino, s.st_uid, s.st_gid, s.st_mode, s.st_nlink,
            s.st_mtime_ns, hashlib.sha256(path.read_bytes()).digest())


def playback(expected, rows):
    assert len(rows) == len(expected)
    found = {}
    headers = {"Authorization": "Bearer " + admin}
    for file_id, path in rows:
        data = Path(path).read_bytes()
        key, = [key for key in expected if samples[key] == data]
        root = "/jobs/movies" if key in ("hd", "uhd") else "/jobs/tv"
        assert key not in found and Path(path).resolve().is_relative_to(root)
        url = f"/media/Videos/{file_id}/stream"
        assert raw(8787, "GET", url)[0] == 401
        status, full, _ = raw(8787, "GET", url, headers=headers)
        assert status == 200 and full == samples[key]
        status, part, h = raw(8787, "GET", url, headers={**headers, "Range": "bytes=123-778"})
        assert status == 206 and h["content-range"] == f"bytes 123-778/{len(data)}"
        assert part == full[123:779]
        status, _, _ = raw(8787, "GET", url, headers={**headers, "Range": f"bytes={len(data)}-"})
        assert status == 416
        found[key] = file_id, evidence(Path(path))
    return found


def progress(label):
    print(label, "adds", adds, "downloads", gets, "media", len(active()),
          "states", query("SELECT state FROM transfer_bindings ORDER BY state"),
          "posts", len(posts), flush=True)


def wait_for_delivery(count):
    # Wait for the database acknowledgement through the running service. The
    # receiving socket can see a webhook before the sender has saved its result.
    last_archive_check = 0.0

    def settled():
        nonlocal last_archive_check
        if len(posts) < count:
            if archive_log is not None:
                now = time.monotonic()
                if now - last_archive_check >= 1.0:
                    last_archive_check = now
                    cause = archive_log.fatal_error()
                    if cause is not None:
                        print("FAIL archive", cause, flush=True)
                        raise RuntimeError(cause)
            return False
        assert len(posts) == count
        rows = api("notifications/deliveries")["deliveries"]
        by_id = {row["id"]: (row["status"], row["attempts"]) for row in rows}
        return all(by_id.get(key) == ("sent" if i else "uncertain", 1)
                   for i, key in enumerate(posts))

    # A crash may leave a 90s lease. The recovery loop runs every 30s.
    wait(settled, seconds=135)


def requests():
    return dict(query("SELECT id,status FROM media_requests"))


def qb_labels():
    labels = {}
    for row in json.loads(q(owner, "torrents/info")):
        assert row["progress"] == 1 and row["save_path"] == "/jobs/source"
        assert row["state"] in ("stalledUP", "uploading", "forcedUP")
        assert row["downloaded"] == 0 and row["uploaded"] == 0
        assert row.get("downloaded_session", 0) == 0 and row.get("uploaded_session", 0) == 0
        assert row["dlspeed"] == 0 and row["upspeed"] == 0
        assert row["amount_left"] == 0
        assert row["size"] > 0 and row["total_size"] == row["size"] and row["completed"] == row["size"]
        assert row["hash"] not in labels
        labels[row["hash"]] = [tag.strip() for tag in row["tags"].split(",")]
    return labels


def check_slots(port, key):
    if tx:
        return tx.slots(port, key, names, samples)
    if torrent_archive and key == "pack":
        return first_library_torrent_archive.check_qb_archive_slots(
            q, port, pack_hash, titles["pack"],
            Path("/jobs", "source" if port == owner else "mirror"),
        )
    torrent_hash = docs[key][1]
    selected = ("e1", "e2") if key == "pack" else (key,)
    expected_total = sum(len(samples[k]) for k in selected)
    info_rows = json.loads(q(port, "torrents/info?hashes=" + torrent_hash))
    assert len(info_rows) == 1 and info_rows[0]["hash"] == torrent_hash
    info_row = info_rows[0]
    if port == mirror:
        assert key == "pack" and torrent_hash == pack_hash
        assert info_row["state"] in ("stoppedUP", "pausedUP")
        assert info_row["save_path"] == "/jobs/mirror"
        assert not info_row["tags"]
    else:
        assert port == owner
        assert info_row["state"] in ("stalledUP", "uploading", "forcedUP")
        assert info_row["save_path"] == "/jobs/source"
    assert info_row["progress"] == 1 and info_row["amount_left"] == 0
    assert info_row["downloaded"] == 0 and info_row["uploaded"] == 0
    assert info_row.get("downloaded_session", 0) == 0 and info_row.get("uploaded_session", 0) == 0
    assert info_row["dlspeed"] == 0 and info_row["upspeed"] == 0
    assert info_row["size"] == expected_total
    assert info_row["total_size"] == expected_total
    assert info_row["completed"] == expected_total
    assert info_row.get("trackers_count", 0) == 0

    rows = json.loads(q(port, "torrents/files?hash=" + torrent_hash))
    assert len(rows) == len(selected)
    assert [row["index"] for row in rows] == list(range(len(selected)))
    for i, (row, k) in enumerate(zip(rows, selected)):
        assert row["index"] == i and row["priority"] == 1 and row["progress"] == 1
        assert Path(row["name"]).name == names[k] and row["size"] == len(samples[k])
    assert sum(row["size"] for row in rows) == expected_total

    trackers = json.loads(q(port, "torrents/trackers?hash=" + torrent_hash))
    assert all(t["url"].startswith("**") or t["url"].startswith("http://127.0.0.1") for t in trackers)
    assert not [t for t in trackers if not t["url"].startswith("**")]
    assert len(trackers) == len({t["url"] for t in trackers})
    snapshot = tuple((t["url"], t["tier"]) for t in trackers)
    tracker_key = (port, torrent_hash)
    if tracker_key in tracker_snapshots:
        assert tracker_snapshots[tracker_key] == snapshot
    else:
        tracker_snapshots[tracker_key] = snapshot
    if key == "pack" and (owner, pack_hash) in tracker_snapshots and (mirror, pack_hash) in tracker_snapshots:
        assert tracker_snapshots[(owner, pack_hash)] == tracker_snapshots[(mirror, pack_hash)]


def check_publications(tv, film, initial, final, before, after):
    # Check independent client, history, media and receipt identities, including
    # the superseded E01. A correct total alone could hide a duplicated movie.
    if native:
        first_library_native.assert_completed(query, docs, titles)
        if native_archive:
            first_library_native.assert_corrupt_unmanifested(query, docs["corrupt"][1])
        if protected_feed:
            assert query("SELECT COUNT(*) FROM grab_history WHERE info_hash=?", (pack_hash,)) == [(1,)]
            assert query("SELECT COUNT(*) FROM transfer_bindings WHERE info_hash=?", (pack_hash,)) == [(1,)]
            assert query("SELECT COUNT(*) FROM usenet_jobs WHERE info_hash=?", (pack_hash,)) == [(1,)]
            first_library_protected.assert_no_db_leaks(
                query, (feed_key, doc_token, "private-", "127.0.0.1:19099", admin),
            )
        news.verify()
        spare.verify()
        print("PASS one missing E02 article, backup supplied only E02")
    elif external:
        queue.verify()
        if driver == "sabnzbd":
            (count, output), = query("""SELECT json_array_length(checkpoint, '$.info.files'),
                json_extract(checkpoint, '$.info.files[0].path') FROM usenet_jobs
                WHERE info_hash=? AND manifest IS NOT NULL""", (docs["hd"][1],))
            assert count == 1 and Path(output) == source_file("hd")
        news.verify()
        assert query("SELECT count(*) FROM external_usenet_submissions") == [(4,)]
        assert query("SELECT count(*) FROM usenet_jobs WHERE removed=0 AND manifest IS NOT NULL") == [(4,)]
    else:
        live = tx.labels() if tx else qb_labels()
        assert len(live) == len(titles)
    for key in titles:
        data, torrent_hash = docs[key]
        item = tv if key in ("pack", "better") else film
        if native:
            (ref,), = query("SELECT id FROM transfer_bindings WHERE info_hash=?", (torrent_hash,))
        elif external:
            record, = query("""SELECT s.marker,s.remote_id,s.nzb_sha256,s.category,b.id
                        FROM external_usenet_submissions s
                        JOIN transfer_bindings b ON b.id=s.binding_id AND b.info_hash=s.info_hash
                        JOIN usenet_jobs j ON j.info_hash=s.info_hash AND j.generation=s.generation
                        WHERE s.driver=? AND s.instance_id='origin' AND s.info_hash=?
                          AND s.state='accepted' AND b.attempt_id='' AND b.state='imported'""",
                        (driver, torrent_hash))
            remote, marker = remote_receipt(key)
            assert record[:4] == (marker, remote, hashlib.sha256(data).hexdigest(),
                                  "tv" if key in ("pack", "better") else "movies")
            ref = record[4]
        else:
            check_slots(owner, key)
            job, = query("""SELECT job_id FROM torrent_attempts
                            WHERE driver=? AND instance_id='origin' AND info_hash=?
                              AND accepted_at IS NOT NULL AND generation=1 AND explicit_owner=1
                              AND ended_at IS NULL""", (driver, torrent_hash))
            assert "monarr-" + job[0] in live[torrent_hash]
            ref = job[0]
        binding, = query("""SELECT grab_score,grab_cf_score,grab_explanation_json
                            FROM transfer_bindings WHERE id=? AND info_hash=?
                            AND indexer_id='fixture' AND catalog_item_id=? AND release_title=?
                            AND state=? AND attempt_id=?""", (ref, torrent_hash, item, titles[key],
                            "imported" if usenet else "seeding", "" if usenet else ref))
        decision = json.loads(binding[2])
        assert decision["policy_revision"] == policy_revisions[item]
        assert policy_revisions[tv] != policy_revisions[film]
        assert decision["parsed"]["quality"] == qualities[key]
        # Check the actual preset order independently of the review and grab APIs.
        quality, rank = {"pack": ("webdl1080p", 2), "better": ("bluray1080p", 3),
                         "hd": ("webdl1080p", 1), "uhd": ("remux2160p", 4)}[key]
        assert qualities[key]["quality"] == quality and decision["base_quality_score"] == rank * 100
        assert decision["profile"] == ("hd-bluray-web" if item == tv else "uhd-remux")
        assert decision["accepted"] and decision["custom_format_score"] == binding[1] == scores[key]
        assert decision["total_score"] == binding[0] == decision["base_quality_score"] + binding[1]
        assert query("""SELECT score FROM grab_history WHERE info_hash=? AND catalog_item_id=?
                         AND release_title=? AND indexer_id='fixture' AND outcome='snatched'""",
                     (torrent_hash, item, titles[key])) == [(binding[0],)]
    if not usenet:
        check_slots(mirror, "pack")
    assert not query("SELECT 1 FROM transfer_recovery")
    assert query("SELECT COUNT(*) FROM torrent_attempts") == [(0 if usenet else 4,)]
    assert query("SELECT COUNT(*) FROM grab_history WHERE outcome='snatched'") == [(4,)]
    all_ids = dict(initial + final)
    assert len(all_ids) == 5
    samples_by_id = {ident: k for k, (ident, _) in {**before, **after}.items()}
    for ident, path in all_ids.items():
        sample = samples_by_id[ident]
        node = {"e1": "episode-1", "better": "episode-1", "e2": "episode-2"}.get(sample)
        release = "pack" if sample in ("e1", "e2") else sample
        mapping, = query("""SELECT f.catalog_item_id,f.source_info_hash,d.node_ids_json,f.superseded
                             FROM media_files f JOIN media_file_details d ON d.media_file_id=f.id
                             WHERE f.id=? AND f.path=?""", (ident, path))
        assert mapping[:2] == (tv if node else film, docs[release][1])
        assert json.loads(mapping[2]) == ([node] if node else [])
        assert mapping[3] == int(sample == "e1")
    effects = query("SELECT media_file_id,state,reason FROM import_effects")
    assert len(effects) == 5 and {i for i, _, _ in effects} == set(all_ids)
    assert sum(state == "done" for _, state, _ in effects) == 4
    assert [(i, reason) for i, state, reason in effects if state == "held"] == [
        (next(i for i in dict(initial) if i not in dict(final)), "check_delivery_history")]
    print("PASS file slots, ownership markers, reviewed scores, history and effects")
    if not usenet and not tx:
        print("PASS qBittorrent file slots, zero-byte traffic counters, and stable trackers", flush=True)


def backup_trial(final):
    copies = []
    for domain, token in compat.items():
        endpoint = f"/{domain}/api/v3/"
        headers = {"X-Api-Key": token, "Content-Type": "application/json"}
        listing = endpoint + "system/backup"
        assert raw(8787, "GET", listing)[0] == 401
        status, data, _ = raw(8787, "GET", listing, headers=headers)
        assert status == 200 and json.loads(data) == []
        status, data, _ = raw(8787, "POST", endpoint + "command", '{"name":"Backup"}', headers)
        assert status == 201
        command = json.loads(data)
        assert command["status"] == "completed" and command["result"] == "successful"
        status, data, _ = raw(8787, "GET", listing, headers=headers)
        assert status == 200
        entry, = json.loads(data)
        assert entry == command["monarrResult"]["backup"]
        assert entry["name"] == f'{domain}-{command["id"]}.sqlite3'
        snapshot = Path(db_path + ".arr-backups") / entry["name"]
        receipt = json.loads(snapshot.with_suffix(".json").read_text())
        assert not snapshot.is_symlink() and snapshot.stat().st_size == entry["size"]
        directory = Path("/work") / (domain + "-restored")
        directory.mkdir()
        copy = directory / "restored.db"
        started = time.monotonic()
        shutil.copyfile(snapshot, copy)
        assert hashlib.sha256(copy.read_bytes()).hexdigest() == receipt["sha256"]
        restored = sqlite3.connect(copy)
        try:
            assert restored.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
            assert restored.execute(
                "SELECT id,path FROM media_files WHERE superseded=0 ORDER BY path").fetchall() == final
            assert restored.execute("SELECT COUNT(*) FROM import_effects").fetchone() == (5,)
        finally:
            restored.close()
        copies.append((copy, time.monotonic() - started))
    print("PASS two domain-scoped listings, private snapshot copies and recovered library")
    return copies


def boot_copies(copies, final, after):
    # The original daemon is stopped. Use separate data directories, preserving
    # the disposable library roots and supplying the same fixture credentials.
    template = Path("monarr.toml").read_text()
    for copy, elapsed in copies:
        started = time.monotonic()
        config = copy.parent / "restore.toml"
        config.write_text(template.replace(db_path, str(copy)).replace('"/work/data"', f'"{copy.parent}"'))
        restored = boot(str(config))
        try:
            handles = list(Path(f"/proc/{restored.pid}/fd").iterdir())
            assert any(fd.exists() and fd.samefile(copy) for fd in handles)
            assert not any(fd.exists() and fd.samefile(db_path) for fd in handles)
            assert playback(["better", "e2", "hd", "uhd"], final) == after
            print("PASS", copy.parent.name, "copy, integrity, boot and playback seconds",
                  round(elapsed + time.monotonic() - started, 3), flush=True)
        finally:
            stop(restored)


def remote_receipt(key):
    if driver == "nzbget":
        remote, marker = queue.ids[key]
    else:
        (_, marker, remote), = [entry for entry in queue.adds if entry[0] == key]
    return str(remote), marker


def source_file(key):
    path, = list(Path("/jobs/source").rglob(names[key]))
    assert not path.is_symlink() and path.read_bytes() == samples[key]
    if usenet:
        assert path.stat().st_nlink == 1
    return path


def pack_receipt():
    if native:
        return query("""SELECT b.id,j.instance_id,j.generation FROM usenet_jobs j
                        JOIN transfer_bindings b ON b.info_hash=j.info_hash
                        WHERE j.info_hash=? AND j.removed=0""", (pack_hash,))
    if external:
        return query("""SELECT binding_id,instance_id,remote_id FROM external_usenet_submissions
                        WHERE info_hash=?""", (pack_hash,))
    return query("SELECT job_id,instance_id,remote_id FROM torrent_attempts WHERE info_hash=?", (pack_hash,))


def start_http():
    server = ThreadingHTTPServer((host, 19099), Handler)
    services.append(server)
    threading.Thread(target=server.serve_forever, daemon=True).start()


def set_phase(name):
    global phase
    phase = name


def check_wanted(
    tv,
    film,
    *,
    tv_missing=(),
    tv_cutoff=(),
    movie_missing=False,
    movie_unreleased=None,
    movie_cutoff=False,
    check_auth_and_filters=False,
):
    if check_auth_and_filters:
        for endpoint in ("missing", "unreleased", "cutoff"):
            assert raw(8787, "GET", f"/api/v1/wanted/{endpoint}")[0] == 401
        api("wanted/missing?kind=unknown_kind", expected=(400,))

    def fetch(endpoint, kind=None):
        path = f"wanted/{endpoint}" + (f"?kind={kind}" if kind else "")
        res = api(path)
        assert res["count"] == len(res["items"])
        return res

    def tv_nodes(items):
        return sorted(
            (r["catalog_item_id"], r["node_id"])
            for r in items
            if r.get("kind") == "tv" and r.get("catalog_item_id") == tv
        )

    def movie_rows(items):
        return [
            r for r in items
            if r.get("kind") == "movie" and r.get("catalog_item_id") == film
        ]

    expected_tv_missing = sorted((tv, n) for n in tv_missing)
    expected_tv_cutoff = sorted((tv, n) for n in tv_cutoff)

    missing_all = fetch("missing")
    missing_tv = fetch("missing", "tv")
    missing_mv = fetch("missing", "movie")
    assert tv_nodes(missing_all["items"]) == expected_tv_missing
    assert tv_nodes(missing_tv["items"]) == expected_tv_missing
    for row in missing_tv["items"]:
        if row["catalog_item_id"] == tv:
            assert row["series_title"] == "Night Ferry"
            assert row["season"] == 1 and row["episode"] in (1, 2)
            assert row["availability_state"] == "missing_released"
            assert row["quality_profile"] == "hd-bluray-web"
    assert bool(movie_rows(missing_all["items"])) is movie_missing
    assert bool(movie_rows(missing_mv["items"])) is movie_missing
    if movie_missing:
        row, = movie_rows(missing_mv["items"])
        assert row["title"] == "Glass Harbor" and row["year"] == 2023
        assert row["availability_state"] == "missing_released"
        assert row["quality_profile"] == "uhd-remux"

    unrel_all = fetch("unreleased")
    unrel_tv = fetch("unreleased", "tv")
    unrel_mv = fetch("unreleased", "movie")
    assert tv_nodes(unrel_all["items"]) == []
    assert tv_nodes(unrel_tv["items"]) == []
    if movie_unreleased is not None:
        row, = movie_rows(unrel_all["items"])
        mv_row, = movie_rows(unrel_mv["items"])
        assert row == mv_row
        assert row["title"] == "Glass Harbor" and row["year"] == 2023
        assert row["availability_state"] == movie_unreleased
        assert row["quality_profile"] == "uhd-remux"
        assert unrel_mv["stage_counts"][movie_unreleased] >= 1
        assert unrel_mv["stage_counts"]["total"] >= 1
        if check_auth_and_filters:
            staged = api(f"wanted/unreleased?kind=movie&stage={movie_unreleased}")
            assert staged["count"] == len(staged["items"])
            assert len(movie_rows(staged["items"])) == 1
            other_stage = "upcoming" if movie_unreleased == "tba" else "tba"
            empty_stage = api(f"wanted/unreleased?kind=movie&stage={other_stage}")
            assert empty_stage["count"] == len(empty_stage["items"]) == 0
    else:
        assert not movie_rows(unrel_all["items"])
        assert not movie_rows(unrel_mv["items"])

    cutoff_all = fetch("cutoff")
    cutoff_tv = fetch("cutoff", "tv")
    cutoff_mv = fetch("cutoff", "movie")
    assert tv_nodes(cutoff_all["items"]) == expected_tv_cutoff
    assert tv_nodes(cutoff_tv["items"]) == expected_tv_cutoff
    for row in cutoff_tv["items"]:
        if row["catalog_item_id"] == tv:
            assert row["series_title"] == "Night Ferry"
            assert row["season"] == 1
            assert row["quality_profile"] == "hd-bluray-web"
            assert isinstance(row.get("current_quality"), str) and row["current_quality"]
    assert bool(movie_rows(cutoff_all["items"])) is movie_cutoff
    assert bool(movie_rows(cutoff_mv["items"])) is movie_cutoff
    if movie_cutoff:
        row, = movie_rows(cutoff_mv["items"])
        assert row["title"] == "Glass Harbor" and row["year"] == 2023
        assert row["quality_profile"] == "uhd-remux"
        assert isinstance(row.get("current_quality"), str) and row["current_quality"]


def verify_movie_scheduled_availability_gate(film):
    global phase
    adds_before = list(adds)
    gets_before = list(gets)
    attempts_before = query("SELECT COUNT(*) FROM torrent_attempts")[0][0]
    bindings_before = query("SELECT COUNT(*) FROM transfer_bindings")[0][0]
    history_before = query("SELECT COUNT(*) FROM grab_history")[0][0]
    owner_count_before = len(json.loads(q(owner, "torrents/info")))
    mirror_count_before = len(json.loads(q(mirror, "torrents/info")))

    phase = "movie uhd availability gate"
    daemon = boot()
    try:
        report = api(
            f"library/{film}/interactive-search",
            dict(user_invoked=True, include_youtube=False),
        )
        assert not report["errors"]
        permitted = [
            r for r in report["results"]
            if r.get("approved") and not r.get("temporarily_rejected")
        ]
        assert permitted and permitted[0]["candidate"]["title"] == titles["uhd"]
        assert permitted[0]["title_matched"] and permitted[0]["candidate"]["protocol"] == "torrent"
        revision = permitted[0]["policy_revision"]
        assert len(revision) == 64 and all(ch in "0123456789abcdef" for ch in revision)
        assert policy_revisions.setdefault(film, revision) == revision

        preview = api("movies/rss-sync?dry_run=true", {})
        assert preview["dry_run"] is True
        assert preview["grabbed"] == [] and preview["would_grab"] == []
        assert not preview["errors"]
        assert preview["monitored_movies"] == 1
        skipped = [
            s for s in (preview.get("skipped") or [])
            if isinstance(s, dict) and s.get("catalog_item_id") == film
        ]
        assert len(skipped) == 1
        assert skipped[0].get("reason") in ("no_approved_candidate", "not_yet_available")
        assert adds == adds_before and gets == gets_before
        assert len(json.loads(q(owner, "torrents/info"))) == owner_count_before
        assert len(json.loads(q(mirror, "torrents/info"))) == mirror_count_before
        assert stopped_mirror()
    finally:
        stop(daemon)

    assert query("SELECT COUNT(*) FROM torrent_attempts")[0][0] == attempts_before
    assert query("SELECT COUNT(*) FROM transfer_bindings")[0][0] == bindings_before
    assert query("SELECT COUNT(*) FROM grab_history")[0][0] == history_before

    db = sqlite3.connect(db_path)
    try:
        db.execute(
            "UPDATE catalog_items SET metadata_json=json_set(metadata_json, '$.digital_release', ?) WHERE id=?",
            ("2023-06-01T00:00:00Z", film),
        )
        db.commit()
    finally:
        db.close()
    assert query(
        "SELECT json_extract(metadata_json, '$.allow_dual_version'), json_extract(metadata_json, '$.digital_release') FROM catalog_items WHERE id=?",
        (film,),
    ) == [(1, "2023-06-01T00:00:00Z")]
    print("PASS movie scheduled dry-run withheld without release date, then seeded digital_release", flush=True)


def trial():
    global phase, active_contention
    if tv_only:
        return first_library_tv.run_tv_only_trial(dict(
            raw=raw, api=api, wait=wait, boot=boot, stop=stop, query=query, q=q,
            client=client, cookies=cookies, start_http=start_http, configure=configure,
            owner=owner, mirror=mirror, admin=admin, titles=titles, names=names,
            samples=samples, docs=docs, pack_hash=pack_hash, adds=adds, gets=gets,
            active=active, evidence=evidence, playback=playback, grab=grab,
            search_candidate=search_candidate,
            pause_mirror=pause_mirror, stopped_mirror=stopped_mirror,
            source_file=source_file, pack_receipt=pack_receipt,
            check_slots=check_slots, qb_labels=qb_labels, scores=scores,
            qualities=qualities, policy_revisions=policy_revisions,
            lost=lost, better_visible=better_visible,
            fault=fault, set_phase=set_phase,
            tv_check=tv_check, tv_scheduled=tv_scheduled, tv_ambiguous=tv_ambiguous,
            qbit_vault=qbit_vault, vault_key=vault_key,
            wanted_backlog=wanted_backlog,
            secrets_by_port=secrets_by_port,
        ))
    phase = "clients"
    if usenet:
        for provider in ([news, spare] if native else [news]):
            services.append(provider.server)
            threading.Thread(target=provider.server.serve_forever, daemon=True).start()
        if external:
            queue.start(news.server.server_address[1])
    elif tx:
        tx.client(owner, "source")
        tx.client(mirror, "mirror")
        assert not tx.rows(owner) and not tx.rows(mirror)
    else:
        client(owner, "source")
        client(mirror, "mirror")
        assert cookies[owner] != cookies[mirror]
    server = ThreadingHTTPServer((host, 19099), Handler)
    services.append(server)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    version = "Transmission 4.0.6" if tx else f"qBittorrent {qbit_version}"
    if usenet:
        print("PASS disconnected nonroot sandbox,", driver, "and paused control", flush=True)
    else:
        print("PASS disconnected nonroot sandbox, two", version, "profiles", flush=True)
    if native_archive or torrent_archive:
        phase = "usenet worker"
        wait(
            first_library_native.worker_ready
            if native_archive
            else first_library_torrent_archive.worker_socket_ready
        )
        sp.run(
            ["/work/monarr", "usenet-worker", "--healthcheck"],
            env={"MONARR_USENET_WORKER_DIR": "/scratch"},
            stdin=sp.DEVNULL,
            stdout=sp.DEVNULL,
            stderr=sp.DEVNULL,
            check=True,
            timeout=5,
        )
    phase = "configuration"
    configure(hold=native)
    daemon = boot()
    if native:
        phase = "paused control"
        usenet_control = api("transfers", dict(nzb_base64=base64.b64encode(docs["hold"][0]).decode(),
                                               category="tv", instance_id="usenet", paused=True))
        assert usenet_control["info_hash"] == docs["hold"][1] and usenet_control["state"] == "paused"
    phase = "catalog"
    tv, film = catalog()
    stop(daemon)
    seed_config(tv, film)
    policy = policy_digest()
    print("policy inputs", policy)
    dest = Path("/jobs/tv/Night Ferry/Season 01") / names["e2"]
    dest.parent.mkdir(parents=True, exist_ok=True)
    dest.write_bytes(b"occupied")
    other = dest.with_name("unrelated.mkv")
    other.write_bytes(b"unrelated")
    original = evidence(other)
    if torrent_archive:
        archive_name = first_library_torrent_archive.archive_filename(titles["pack"])
        raw_archive_path = Path("/jobs/source") / archive_name
        raw_archive_evidence = evidence(raw_archive_path)
        controls = {"pack": evidence(Path("/jobs/mirror") / archive_name)}
    else:
        mirror_root = Path("/jobs/mirror") / titles["pack"]
        controls = {k: evidence(mirror_root / names[k]) for k in ("e1", "e2")}
    # A second, independent protected seed. Keep its two links outside the
    # download and library roots even for profiles without a torrent daemon.
    protected = Path("/jobs/mirror/protected.mkv")
    protected.write_bytes(samples["late"])
    alias = protected.with_name("seed.mkv")
    os.link(protected, alias)
    seed_identity = evidence(protected)
    assert seed_identity[5] == 2
    assert isinstance(protected_feed, bool) and protected_feed == ("--protected" in args)
    phase = "review HD request"
    approve_hd(film)
    daemon = boot()
    check_wanted(
        tv,
        film,
        tv_missing=("episode-1", "episode-2"),
        movie_unreleased="tba",
        check_auth_and_filters=True,
    )
    if native and native_archive and protected_feed:
        phase = "policy denials before pack grab"
        row, revision, _ = search_candidate(tv, "pack")
        denied_obj = dict(
            candidate=row["candidate"],
            node_ids=row["target_node_ids"],
            policy_revision=revision,
            instance_id="usenet",
            category="tv",
        )
        guarded = (feed_key, doc_token, "private-", "127.0.0.1:19099", admin)
        grab_path = f"/api/v1/library/{tv}/grab"
        unauth_code, unauth_body, _ = raw(
            8787, "POST", grab_path, json.dumps(denied_obj), {"Content-Type": "application/json"},
        )
        assert unauth_code == 401, unauth_code
        first_library_protected.assert_no_secrets(
            unauth_body.decode("utf-8", errors="replace"), guarded,
        )
        for bad, expected in [("0" * 64, 403), (None, 400)]:
            invalid = dict(denied_obj, force=True, policy_revision=bad)
            code, reply, _ = raw(
                8787,
                "POST",
                grab_path,
                json.dumps(invalid),
                {"Authorization": "Bearer " + admin, "Content-Type": "application/json"},
            )
            assert code == expected, (code, expected)
            first_library_protected.assert_no_secrets(
                reply.decode("utf-8", errors="replace"), guarded,
            )
            assert not adds and not gets and not lost.is_set()
        stop(daemon)
        first_library_protected.assert_pre_grab_policy_denials_clean(
            query, pack_hash, docs["hold"][1],
        )
        assert stopped_mirror()
        assert not any(news._counts.values()) and not any(spare._counts.values())
        assert policy_digest() == policy
        daemon = boot()
    phase = "search and lost reply"
    grab(tv, "pack")
    assert adds == ["pack"]
    stop(daemon, crash=True)
    attempt, = pack_receipt()
    assert not active()
    phase = "paused control"
    if native:
        assert attempt[1] == "usenet" and attempt[2]
        assert query("SELECT COUNT(*) FROM external_usenet_submissions") == [(0,)]
        assert gets == ["pack"], gets
        if protected_feed:
            assert query("SELECT COUNT(*) FROM grab_history WHERE info_hash=?", (pack_hash,)) == [(1,)]
            assert query("SELECT COUNT(*) FROM transfer_bindings WHERE info_hash=?", (pack_hash,)) == [(1,)]
            assert query("SELECT COUNT(*) FROM usenet_jobs WHERE info_hash=?", (pack_hash,)) == [(1,)]
            first_library_protected.assert_no_db_leaks(
                query, (feed_key, doc_token, "private-", "127.0.0.1:19099", admin),
            )
        assert stopped_mirror() and not any(news._counts.values()) and not any(spare._counts.values())
        if native_archive:
            if protected_feed:
                print("PASS durable native intent before provider access and untouched paused sibling")
                phase = "native archive mid-download quota crash"
                configure(
                    auto_import=False,
                    daily_quota_bytes=16 * 1024 * 1024,
                    max_active_downloads=1,
                    primary_only=True,
                )
                daemon = boot()

                def _quota_paused():
                    rows = [
                        r for r in api("transfers").get("transfers", [])
                        if isinstance(r, dict)
                        and r.get("info_hash") == pack_hash
                        and r.get("instance_id") == "usenet"
                    ]
                    if (
                        len(rows) == 1
                        and rows[0].get("client_state") == "daily_quota"
                        and isinstance(rows[0].get("downloaded_bytes"), int)
                        and rows[0]["downloaded_bytes"] > 0
                    ):
                        return rows[0]
                    return None

                wait(_quota_paused)
                stop(daemon, crash=True)
                assert not active() and not posts
                assert stopped_mirror()
                first_library_protected.assert_mid_download_quota_crash(
                    query, pack_hash, docs["hold"][1], attempt[2],
                )
                first_library_protected.assert_no_db_leaks(
                    query, (feed_key, doc_token, "private-", "127.0.0.1:19099", admin),
                )
                assert news._counts["e1"] == 1 and news._counts["e2"] == 0
                assert news._counts["corrupt"] == 0
                assert spare._counts["e1"] == 0 and spare._counts["e2"] == 0 and spare._counts["corrupt"] == 0
                print("PASS mid-download daily_quota crash preserved [[0,0]] segment checkpoint before E2")
            configure(auto_import=False)
            if not protected_feed:
                print("PASS durable native intent before provider access and untouched paused sibling")
            phase = "native archive pre-publication"
            daemon = boot()
            bad = api("transfers", dict(nzb_base64=base64.b64encode(docs["corrupt"][0]).decode(),
                                        category="tv", instance_id="usenet"))
            assert bad["info_hash"] == docs["corrupt"][1]
            try:
                wait(lambda: first_library_native.pre_publication_ready(
                    api, pack_hash, docs["corrupt"][1], docs["hold"][1],
                ))
            except TimeoutError:
                print("TIMEOUT", phase, json.dumps(
                    first_library_native.pre_publication_diagnostics(
                        query, api, pack_hash, docs["corrupt"][1], docs["hold"][1],
                    ),
                    sort_keys=True,
                ), flush=True)
                raise
            stop(daemon)
            assert not active() and not posts
            assert stopped_mirror()
            pack_manifest = first_library_native.assert_pre_publication(
                query, pack_hash, docs["corrupt"][1], docs["hold"][1],
            )
            assert news._counts["e1"] == 1 and news._counts["e2"] == 1 and news._counts["corrupt"] == 1
            assert spare._counts["e2"] == 1 and spare._counts["corrupt"] == 0
            if protected_feed:
                corrupt_before = query(
                    "SELECT generation,checkpoint FROM usenet_jobs WHERE info_hash=?",
                    (docs["corrupt"][1],),
                )
                assert len(corrupt_before) == 1 and corrupt_before[0][0]
                corrupt_gen = corrupt_before[0][0]
                corrupt_client_state = json.loads(corrupt_before[0][1])["info"]["client_state"]
                phase = "native archive corrupt replay"
                daemon = boot()
                wait(lambda: first_library_native.pre_publication_ready(
                    api, pack_hash, docs["corrupt"][1], docs["hold"][1],
                ))
                first_library_protected.replay_corrupt_pre_publication(
                    raw,
                    api,
                    admin,
                    docs["corrupt"][0],
                    docs["corrupt"][1],
                    (feed_key, doc_token, "private-", "127.0.0.1:19099", admin),
                )
                stop(daemon)
                assert not active() and not posts
                assert stopped_mirror()
                first_library_protected.assert_corrupt_replay_unchanged(
                    query, docs["corrupt"][1], corrupt_gen, corrupt_client_state,
                )
                first_library_native.assert_immutable_manifest(
                    query, pack_hash, docs["corrupt"][1], pack_manifest,
                )
                first_library_protected.assert_no_db_leaks(
                    query, (feed_key, doc_token, "private-", "127.0.0.1:19099", admin),
                )
                assert news._counts["e1"] == 1 and news._counts["e2"] == 1 and news._counts["corrupt"] == 1
                assert spare._counts["e2"] == 1 and spare._counts["corrupt"] == 0
                print("PASS corrupt archive replay refused or held with same identity and zero repeated NNTP")
            configure()
            print("PASS native ZIP verified manifest before publication and corrupt ZIP rejected")
        else:
            configure()
            print("PASS durable native intent before provider access and untouched paused sibling")
    else:
        assert attempt[1] == "origin" and attempt[2] is None
        if external:
            assert query("SELECT state FROM external_usenet_submissions") == [("unknown",)]
            assert not query("SELECT 1 FROM grab_history WHERE outcome='snatched'")
            assert stopped_mirror()
        else:
            pause_mirror()
        print("PASS lost reply left durable unconfirmed origin, sibling paused", flush=True)
    if tx:
        phase = "incomplete inventory"
        tx.disconnect()
        daemon = boot()
        wait(tx.outage.is_set)
        time.sleep(4)
        stop(daemon)
        assert not active() and not posts and adds == ["pack"]
        assert query("SELECT remote_id FROM torrent_attempts") == [(None,)]
        assert query("SELECT last_outcome FROM transfer_recovery") == [("offline",)]
        tx.reconnect()
        print("PASS unavailable sibling held the original submission")
    phase = "episode one"
    daemon = boot()
    wait_for_delivery(1)
    stop(daemon, crash=True)
    first, = active()
    if torrent_archive:
        archive_state_e01 = first_library_torrent_archive.assert_e01_archive_state(
            query, Path("/jobs/archive"), pack_hash, first, names, samples,
            evidence, raw_archive_evidence, raw_archive_path,
        )
        assert Path(first[1]).read_bytes() == samples["e1"]
        original_episode = evidence(Path(first[1]))
        assert dest.read_bytes() == b"occupied"
        assert stopped_mirror()
    else:
        source_one = evidence(source_file("e1"))
        assert Path(first[1]).samefile(source_file("e1")) == (not usenet)
        assert Path(first[1]).read_bytes() == samples["e1"]
        original_episode = evidence(Path(first[1]))
        assert original_episode[5] == (1 if usenet else 2) and dest.read_bytes() == b"occupied"
        assert stopped_mirror()
        assert query("SELECT file_index,catalog_node_id,media_file_id FROM transfer_file_bindings ORDER BY file_index") == [
            (0, "episode-1", first[0]), (1, "episode-2", None)]
    if protected_feed:
        first_library_protected.assert_post_manifest_e01(
            query, driver, tv, titles["pack"], pack_hash, docs["pack"][0],
            None if native else remote_receipt("pack")[0], names, samples,
        )
    progress("E01 committed")
    if native_archive:
        first_library_native.assert_immutable_manifest(
            query, pack_hash, docs["corrupt"][1], pack_manifest,
        )
    print("work", query("SELECT kind,last_outcome,failures,lease_until_ms>0 FROM transfer_recovery"))
    assert requests()["season"] == "partially_available"
    dest.unlink()
    phase = "episode two"
    daemon = boot()
    wait_for_delivery(2)
    stop(daemon, crash=True)
    assert len(active()) == 2
    if torrent_archive:
        assert dest.read_bytes() == samples["e2"]
    else:
        assert dest.samefile(source_file("e2")) == (not usenet) and dest.read_bytes() == samples["e2"]
    assert evidence(Path(first[1])) == original_episode
    confirmed, = pack_receipt()
    assert confirmed[:2] == attempt[:2] and confirmed[2]
    assert set(query("SELECT catalog_node_id,media_file_id FROM transfer_file_bindings WHERE info_hash=?", (pack_hash,))) == {
        ("episode-1", first[0]), ("episode-2", next(i for i, p in active() if i != first[0]))}
    assert adds == ["pack"] and gets == ["pack"] and stopped_mirror()
    assert requests()["season"] == "available"
    assert requests()["hold"] == "pending"
    if native:
        assert confirmed == attempt
        if native_archive:
            first_library_native.assert_immutable_manifest(
                query, pack_hash, docs["corrupt"][1], pack_manifest,
            )
    elif external:
        assert confirmed[2] == remote_receipt("pack")[0]
    else:
        check_slots(owner, "pack")
        check_slots(mirror, "pack")
        if torrent_archive:
            second_id = next(i for i, p in active() if i != first[0])
            first_library_torrent_archive.assert_e02_receipt_reuse(
                query, Path("/jobs/archive"), pack_hash, first[0], second_id,
                names, samples, evidence, archive_state_e01, raw_archive_evidence, raw_archive_path,
            )
    progress("E02 recovered")
    for key, count in [("hd", 3), ("uhd", 4)]:
        if movie_scheduled and key == "uhd":
            verify_movie_scheduled_availability_gate(film)
            first_library_movies.run_movie_scheduled_grab(
                dict(
                    api=api, wait=wait, boot=boot, stop=stop, query=query, q=q,
                    owner=owner, mirror=mirror, configure=configure, docs=docs,
                    adds=adds, gets=gets, lost=lost, stopped_mirror=stopped_mirror,
                    set_phase=set_phase, policy_revisions=policy_revisions,
                    scores=scores, qualities=qualities, titles=titles,
                    wait_for_delivery=wait_for_delivery, active=active,
                    requests=requests,
                    wanted_backlog=wanted_backlog,
                ),
                film,
                key="uhd",
                expected_deliveries=count,
                expected_active=count,
            )
            assert requests()["uhd"] == "available"
            progress(key)
            continue
        phase = "movie " + key
        daemon = boot()
        if key == "hd":
            check_wanted(tv, film, tv_cutoff=("episode-1", "episode-2"), movie_unreleased="tba")
        else:
            check_wanted(tv, film, tv_cutoff=("episode-1", "episode-2"), movie_cutoff=True)
        grab(film, key)
        if driver == "sabnzbd" and key == "hd":
            phase = "SAB single-file grant and replaced mount"
            queue.challenge(api)
        wait_for_delivery(count)
        stop(daemon)
        assert len(active()) == count
        assert requests()[key] == "available"
        if key == "hd":
            assert requests()["uhd"] != "available"
        progress(key)
    assert requests()["hold"] == "pending"
    assert stopped_mirror()
    phase = "initial playback"
    initial = active()
    initial_requests = requests()
    daemon = boot()
    check_wanted(tv, film, tv_cutoff=("episode-1", "episode-2"))
    if tx:
        phase = "session change"
        tx.rotate(lambda: api("transfers/" + pack_hash))
    phase = "initial playback"
    before = playback(["e1", "e2", "hd", "uhd"], initial)
    phase = "upgrade"
    contention_before = None
    contention_session = None
    if contention:
        assert dict(initial)[before["e2"][0]] == str(dest)
        contention_before = first_library_contention.capture_state(
            tx=tx, q=q, owner=owner, mirror=mirror, docs=docs, control=control,
            titles=titles, names=names, evidence=evidence, source_file=source_file,
            e2_library_path=dest, other_path=other, protected_path=protected,
            alias_path=alias, stopped_mirror=stopped_mirror,
            requests=lambda: initial_requests,
        )
        contention_session = first_library_contention.ContentionSession(
            raw, admin, before["e2"][0], samples["e2"], fault,
        )
        contention_session.start()
        active_contention = contention_session
    try:
        grab(tv, "better")
        wait_for_delivery(5)
        contention_stats = contention_session.finish() if contention_session is not None else None
    finally:
        active_contention = None
    stop(daemon)
    assert len(active()) == 4 and first[0] not in dict(active())
    progress("replaced E01")
    final = active()
    if contention:
        contention_after = first_library_contention.capture_state(
            tx=tx, q=q, owner=owner, mirror=mirror, docs=docs, control=control,
            titles=titles, names=names, evidence=evidence, source_file=source_file,
            e2_library_path=dest, other_path=other, protected_path=protected,
            alias_path=alias, stopped_mirror=stopped_mirror, requests=requests,
        )
        first_library_contention.assert_preserved(contention_before, contention_after)
        new_better_paths = [p for i, p in final if i not in dict(initial)]
        assert len(new_better_paths) == 1
        assert Path(new_better_paths[0]).samefile(source_file("better"))
        assert source_file("better").stat().st_nlink == 2
        print(
            "PASS contention E02 concurrent 200/206 reads during E01 replacement, "
            "preserved inodes/slots/mirror/flags/trackers",
            contention_stats,
            flush=True,
        )
    daemon = boot()
    check_wanted(tv, film, tv_cutoff=("episode-2",))
    phase = "late 720p manual import"
    late = Path("/jobs/source") / names["late"]
    late.write_bytes(samples["late"])
    late_id = evidence(late)
    result = api("manual-import", [{"path": str(late), "catalog_item_id": film, "release_title": late.stem}])
    assert not result["imported"] and len(result["failed"]) == 1
    assert "late downgrade" in result["failed"][0]["error"] and evidence(late) == late_id
    print("PASS late movie held, unchanged source", flush=True)
    phase = "stale E01 manual import"
    stale_candidates = list(Path("/jobs/source").rglob(names["e1"]))
    if stale_candidates:
        stale_e1 = source_file("e1")
        stale_e1_id = evidence(stale_e1)
        assert stale_e1_id == source_one
        stale_preserved = True
    else:
        stale_e1 = Path("/jobs/source") / ("stale-" + names["e1"])
        stale_e1.write_bytes(samples["e1"])
        stale_e1_id = evidence(stale_e1)
        stale_preserved = False
    assert stale_e1.read_bytes() == samples["e1"]
    stale_result = api(
        "manual-import",
        [{"path": str(stale_e1), "catalog_item_id": tv, "release_title": Path(names["e1"]).stem}],
    )
    assert not stale_result["imported"] and len(stale_result["failed"]) == 1
    assert stale_result["failed"][0].get("error")
    assert evidence(stale_e1) == stale_e1_id and stale_e1.read_bytes() == samples["e1"]
    if stale_preserved:
        assert evidence(stale_e1) == source_one
    else:
        stale_e1.unlink()
    if not usenet and not tx:
        q(owner, "torrents/recheck", urlencode(dict(hashes=pack_hash)))
        wait(lambda: any(
            r["hash"] == pack_hash and r["state"] in ("stalledUP", "uploading", "forcedUP") and r["progress"] == 1
            for r in json.loads(q(owner, "torrents/info"))
        ), seconds=25)
        assert pack_hash in qb_labels()
        time.sleep(2.5)
    assert adds == gets == ["pack", "hd", "uhd", "better"]
    assert len(posts) == len(set(posts)) == 5
    print("PASS stale E01 manual import held, unchanged source", flush=True)
    phase = "replay after late arrival"
    after = playback(["better", "e2", "hd", "uhd"], final)
    for key in ("hd", "uhd", "e2"):
        assert before[key] == after[key]
    assert raw(8787, "GET", "/media/Videos/" + first[0] + "/stream",
               headers={"Authorization": "Bearer " + admin})[0] == 404
    stop(daemon)
    assert active() == final
    assert query("SELECT COUNT(*) FROM transfer_bindings") == [(4,)]
    assert query("SELECT COUNT(*) FROM grab_history") == [(4,)]
    assert query("SELECT COUNT(*) FROM media_files") == [(5,)]
    assert query("SELECT COUNT(*) FROM import_effects") == [(5,)]
    assert adds == gets == ["pack", "hd", "uhd", "better"]
    assert len(posts) == len(set(posts)) == 5
    phase = "replay after reboot"
    daemon = boot()
    check_wanted(tv, film, tv_cutoff=("episode-2",))
    paged_tv = api("wanted/cutoff?q=Night%20Ferry&limit=10&offset=0")
    assert paged_tv["total"] == 1 and paged_tv["count"] == 1
    assert paged_tv["offset"] == 0 and paged_tv["limit"] == 10
    assert [(r["catalog_item_id"], r["node_id"]) for r in paged_tv["items"]] == [(tv, "episode-2")]
    paged_mv = api("wanted/cutoff?q=Glass%20Harbor&limit=10&offset=0")
    assert paged_mv["total"] == 0 and paged_mv["count"] == 0 and paged_mv["items"] == []
    print("PASS native wanted missing, unreleased, and cutoff transitions before/after import and reboot", flush=True)
    assert playback(["better", "e2", "hd", "uhd"], final) == after
    assert raw(8787, "GET", "/media/Videos/" + first[0] + "/stream",
               headers={"Authorization": "Bearer " + admin})[0] == 404
    assert adds == gets == ["pack", "hd", "uhd", "better"]
    assert len(posts) == len(set(posts)) == 5
    phase = "database recovery"
    copies = backup_trial(final)
    stop(daemon)
    phase = "check publications"
    assert policy_digest() == policy
    assert query("SELECT state,actor_id FROM request_approvals WHERE request_id='hd'") == [
        ("recorded", "admin")]
    print("PASS reviewed scoring revisions, stale force rejected and approval retained")
    check_publications(tv, film, initial, final, before, after)
    phase = "boot isolated backups"
    boot_copies(copies, final, after)
    phase = "final controls"
    assert active() == final
    assert requests() == {"season": "available", "hold": "pending", "hd": "available", "uhd": "available"}
    assert stopped_mirror()
    assert evidence(other) == original
    assert evidence(protected) == evidence(alias) == seed_identity
    if torrent_archive:
        assert evidence(Path("/jobs/mirror") / archive_name) == controls["pack"]
        first_library_torrent_archive.assert_e02_receipt_reuse(
            query, Path("/jobs/archive"), pack_hash, first[0], second_id,
            names, samples, evidence, archive_state_e01, raw_archive_evidence, raw_archive_path,
        )
    else:
        for k in ("e1", "e2"):
            assert evidence(mirror_root / names[k]) == controls[k]
            source_file(k)
    for key in ("hd", "uhd", "better"):
        assert source_file(key).stat().st_nlink == (1 if usenet else 2)
    assert len(posts) == len(set(posts)) == 5
    receipts = query("""SELECT id,status,attempts FROM notification_deliveries
                        WHERE event_kind IN ('file_imported','media_upgraded')""")
    results = {i: (state, count) for i, state, count in receipts}
    assert results == {k: ("uncertain" if j == 0 else "sent", 1) for j, k in enumerate(posts)}
    if not torrent_archive:
        assert evidence(source_file("e1")) == source_one
        if not usenet:
            assert source_one == original_episode
    assert adds == gets == ["pack", "hd", "uhd", "better"]
    assert not fault.is_set()
    progress("PASS replay with four matching videos, seed controls and five receipts")
    if poll_playback:
        phase = "native usenet compat poll during playback and cancel"
        stalling = first_library_polling.StallingNews(deadline_secs=30.0)
        services.append(stalling.server)
        threading.Thread(target=stalling.server.serve_forever, daemon=True).start()
        configure(stalling_port=stalling.server.server_address[1])
        daemon = boot()
        session = first_library_polling.PollPlaybackSession(
            raw, admin, usenet_compat_key, after["e2"][0], samples["e2"], fault,
        )
        session.start()
        session.mark_blocked_active()
        blocked = api(
            "transfers",
            dict(
                nzb_base64=base64.b64encode(stalling.nzb).decode(),
                category="tv",
                instance_id="usenet",
            ),
        )
        assert blocked["info_hash"] == stalling.info_hash
        assert stalling.body_started.wait(timeout=20)
        nzo_id, nzb_id = session.wait_visible(timeout=20)
        first_library_polling.check_readonly_and_policy(
            raw, admin, usenet_compat_key, nzo_id, nzb_id, stalling.nzb,
        )
        ctrl = api(
            f"transfers/{stalling.info_hash}/control",
            dict(action="remove", delete_policy="force_delete"),
        )
        assert ctrl == {"ok": True}
        stalling.release_body.set()
        wait(
            lambda: not any(
                r.get("info_hash") == stalling.info_hash for r in api("transfers")["transfers"]
            ),
            seconds=20,
        )
        first_library_polling.assert_queue_clean(raw, usenet_compat_key, nzo_id, nzb_id)
        session.mark_cancelled()
        poll_stats = session.finish()
        stop(daemon)
        assert not stalling.timed_out.is_set() and not stalling.fault.is_set()
        first_library_native.assert_cancelled_cleanup(query, stalling.info_hash, docs["hold"][1])
        first_library_native.assert_completed(query, docs, titles)
        assert active() == final
        assert requests() == {"season": "available", "hold": "pending", "hd": "available", "uhd": "available"}
        daemon = boot()
        try:
            first_library_polling.assert_queue_clean(raw, usenet_compat_key, nzo_id, nzb_id)
            assert playback(["better", "e2", "hd", "uhd"], final) == after
        finally:
            stop(daemon)
        assert not fault.is_set()
        print(
            "PASS native read-only SABnzbd/NZBGet polling during E02 206 playback, cancel and restart",
            poll_stats,
            flush=True,
        )


try:
    trial()
except BaseException:
    for process in children:
        if process.args[0] == "/work/monarr" and process.poll() is None:
            stop(process, crash=True)
    if Path(db_path).is_file():
        progress("diagnostics")
        print("work", query("SELECT kind,last_outcome,failures,lease_until_ms>0 FROM transfer_recovery"))
        if usenet:
            print("receipts", query("SELECT state,driver,remote_id IS NOT NULL FROM external_usenet_submissions"),
                  "outputs", len(list(Path("/jobs/source").rglob("*.mkv"))),
                  "articles", news._counts, "fault", fault.is_set(), flush=True)
        if tx:
            for port, proc in tx.clients.items():
                if proc.poll() is None:
                    print("profile", port, [(r["id"], r["status"], r["error"], r["percentDone"],
                                             len(r["labels"])) for r in tx.rows(port)])
        for port in cookies:
            print("profile", port, [(r["state"], r["progress"], r["save_path"], r["category"])
                                    for r in json.loads(q(port, "torrents/info"))], flush=True)
        print("slots", query("SELECT file_index,catalog_node_id,media_file_id IS NOT NULL FROM transfer_file_bindings"),
              "effects", query("SELECT state,reason FROM import_effects"), flush=True)
        print("attempts", query("SELECT instance_id,remote_id IS NOT NULL FROM torrent_attempts"),
              "requests", requests(), "entries", [Path(p).name for _, p in active()], flush=True)
    if torrent_archive:
        print(
            "archive",
            json.dumps(
                first_library_torrent_archive.safe_archive_diagnostics(
                    Path("/jobs/archive"),
                    log_buffer=archive_log,
                ),
                sort_keys=True,
            ),
            flush=True,
        )
    raise
finally:
    for process in reversed(children):
        if process.poll() is None:
            stop(process)
    for service in services:
        service.shutdown()
        service.server_close()
