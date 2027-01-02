"""Isolated loopback Web sessions for both owner configurations."""
from concurrent.futures import ThreadPoolExecutor
import http.client
import json
import secrets
import socket

from mycelium_m1_fixture import accept, pair, retain_log, seed
from verify_mycelium_standalone import changes, inventory, rpc


def loopback_web(lab):
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
    token = secrets.token_hex(32)
    bind = f"127.0.0.1:{port}"
    lab.config.write_text(lab.config.read_text().replace("web = false", "web = true") + f'''
[web]
bind_addr = "{bind}"
auth_token = "{token}"
auth_bypass_local_lan = false
trusted_proxy_hops = 0
enable_ui = false
''')

    def request(path, payload=None, cookie=None, **extra):
        # Direct HTTP only. No proxy settings, redirects or cookie jar.
        headers = {"Origin": f"http://{bind}", "Content-Type": "application/json",
                   "Sec-Fetch-Site": "same-origin", **extra}
        if cookie:
            headers["Cookie"] = cookie
        connection = http.client.HTTPConnection("127.0.0.1", port, timeout=12)
        try:
            data = None if payload is None else json.dumps(payload).encode()
            connection.request("GET" if data is None else "POST", "/api/v1/" + path, data, headers)
            response = connection.getresponse()
            raw = response.read(128 * 1024)
            if path == "ecosystem/mycelium/read" and response.status == 200:
                assert "no-store" in response.getheader("Cache-Control", "")
            body = json.loads(raw) if response.status < 300 else None
            return response.status, body, response.getheader("Set-Cookie", "").split(";")[0]
        finally:
            connection.close()

    return token, request


def verify_web(lab):
    base = lab.base
    profile = lab.directory("owner")
    admin, reader = base / "admin", base / "read"
    cli, web = base / "cli", base / "web"
    root = lab.directory("pool")
    original = root / "sentinel"
    original.write_bytes(b"synthetic" * 1024)
    store = lab.storage("storage", root, writable=True)

    def owner():
        retain_log(lab, "owner")
        args = ["--socket", admin, "serve", "--profile", profile,
                "--read-socket", reader, "--storage-socket", store]
        lab.start("owner", "myceliumd", args, lambda: rpc(admin, "status"))

    owner()
    lab.stop("owner")
    seed(profile / "swarm_catalog.db", lab.cli("mycelium_reader_fixture"))
    owner()
    pair(lab, admin, cli, "monarr", catalog=True)
    product = "monarr-web"
    public = lab.cli("mycelium", "--state", web, "init", "--product", product)["client"]
    token, post = loopback_web(lab)
    account = dict(username="synthetic-admin", password=secrets.token_hex(24))

    def start(enabled):
        retain_log(lab, "mon")
        env = {"MONARR_MYCELIUM_READ_SOCKET": str(reader), "MONARR_MYCELIUM_READER": str(cli)}
        if enabled:
            env["MONARR_MYCELIUM_WEB_READER"] = str(web)

        def ready():
            assert not lab.mon("status")["embedded_swarm"]
            assert post("ecosystem/mycelium/read", {"method": "pairing"})[0] in (401, 403)
        lab.start("mon", "monarr", ["--config", lab.config, "serve"], ready, env)

    def read(method, *, session, status=200, headers=None, **fields):
        result, value, _ = post("ecosystem/mycelium/read", dict(method=method, **fields),
                                session, **(headers or {}))
        assert result == status, (method, result, status)
        return value

    start(False)
    status, created, session = post("auth/bootstrap", dict(account, bootstrap_token=token))
    assert status == 201 and created["authenticated"] and session.startswith("monarr_session=")
    user_id = created["user"]["id"]
    assert isinstance(user_id, str) and user_id
    read("pairing", session=session, status=503)
    assert lab.mon("releases")["count"] == 3
    lab.stop("mon")
    start(True)
    read("pairing", session=None, headers={"Authorization": "Bearer " + token}, status=403)
    identity = read("pairing", session=session)
    subject = identity["web_subject"]
    assert identity == dict(product=product, client=public, web_subject=subject)
    assert len(subject) == 32 and not (web / "grant.json").exists()
    read("get_readiness", session=session, status=403)
    invitation = lab.cli("myceliumd", "--socket", admin, "invite-reader", "--product", product,
                         "--web-subject", subject, f"--client={public}", "--catalog")
    preview = accept(lab, web, invitation)
    assert preview["web_subject"] == subject and preview["client"] == public
    assert preview["scopes"] == ["status.read", "catalog.read"]
    assert not (web / "grant.json").exists()
    answer = accept(lab, web, invitation, preview["challenge"])
    read("get_readiness", session=session, status=403)
    approved = rpc(admin, "approve_reader", confirm=preview["challenge"], acceptance=answer["acceptance"])
    assert approved["reader"]["id"] == answer["id"]
    for role in ("admin", "requester"):
        other = dict(username="other-" + role, password=secrets.token_hex(24))
        assert post("users", dict(other, enabled=True, role=role), session)[0] == 201
        result, _, cookie = post("auth/login", other)
        assert result == 200 and cookie.startswith("monarr_session=")
        if role == "admin":
            assert read("pairing", session=cookie)["web_subject"] != subject
        else:
            read("pairing", session=cookie, status=403)
        read("get_readiness", session=cookie, status=403, headers={"X-Actor": subject})
        read("list_releases", session=cookie, status=403)
        assert post("auth/logout", {}, cookie)[1]["revoked"]
    before = inventory(root)
    with changes(root, original, cli, web) as changed:
        assert read("get_readiness", session=session) == lab.mon("readiness")
        page = read("list_releases", session=session, query="Orbit")
        assert page == lab.mon("releases", "Orbit") and page["count"] == 3
        first = read("list_releases", session=session, query="Orbit", limit=1)
        cursor = first["next"]
        rest = read("list_releases", session=session, query="Orbit", after=cursor)
        assert first["releases"] + rest["releases"] == page["releases"]
        assert "stale_cursor" in lab.mon("releases", "Orbit", "--after", cursor, ok=False)
        read("list_releases", session=session, query="changed", after=cursor, status=409)
        read("list_releases", session=session, limit=0, status=400)
        read("list_releases", session=session, actor=subject, status=400)
        read("commit_action", session=session, status=400)
        read("pairing", session=session, headers={"Origin": "https://elsewhere.invalid"}, status=403)
        read("pairing", session=session, headers={"X-Forwarded-For": "127.0.0.1"}, status=403)
        assert not changed()
    print("PASS  Dedicated Web pairing, three account boundaries, CLI parity and isolated pagination", flush=True)
    lab.stop("owner")
    read("get_readiness", session=session, status=503)
    owner()
    read("list_releases", session=session, query="Orbit", after=cursor, status=409)
    assert read("list_releases", session=session, query="Orbit") == page

    # Block the owner's broker health read. Revoke the household session
    # after the request left Monarr and before that response is delivered.
    lab.stop("storage")
    if store.exists():
        assert store.is_socket()
        store.unlink()
    with socket.socket(socket.AF_UNIX) as stalled, ThreadPoolExecutor(max_workers=1) as worker:
        stalled.settimeout(10)
        stalled.bind(str(store))
        stalled.listen(1)
        waiting = worker.submit(read, "get_readiness", session=session, status=403)
        with stalled.accept()[0] as client:
            client.settimeout(5)
            assert client.recv(1)
            status, logout, _ = post("auth/logout", {}, session)
            assert status == 200 and logout["revoked"]
        assert waiting.result(timeout=12) is None
    store.unlink()
    lab.storage("storage", root, writable=True)
    status, _, new_session = post("auth/login", account)
    assert status == 200 and new_session.startswith("monarr_session=") and new_session != session
    assert read("pairing", session=new_session) == identity
    assert read("list_releases", session=new_session, query="Orbit") == page
    rpc(admin, "revoke_reader", id=answer["id"])
    read("get_readiness", session=new_session, status=403)
    lab.stop("owner")
    owner()
    read("list_releases", session=new_session, status=403)
    assert lab.mon("releases", "Orbit") == page
    assert inventory(root) == before and not (lab.data / "swarm-data").exists()
    remaining = rpc(admin, "readers")["readers"]
    assert len(remaining) == 1 and remaining[0]["product"] == "monarr"
    lab.stop("mon")
    lab.stop("owner")
    web_key = (web / "monarr-web.pk8").read_bytes()
    assert web_key and (lab.data / "monarr.db").is_file()
    release = page["releases"][0]
    private = [subject, release["id"], release["revision"], cursor, "Orbit Survey", "private-fixture"]
    assert len(list(base.glob("mon*.log"))) == 2
    for path in [*base.glob("mon*.log"), *lab.data.rglob("*")]:
        if path.is_file():
            raw = path.read_bytes()
            assert web_key not in raw
            assert not any(field.encode() in raw for field in private)
    # The owner receives a pseudonym. A user's household identity, login
    # credentials and private Web installation key must stay on the host.
    household = [user_id, account["username"], account["password"], token,
                 session.partition("=")[2], new_session.partition("=")[2]]
    assert len(list(base.glob("owner*.log"))) == 4
    for path in [web / "grant.json", *base.glob("owner*.log"), *profile.rglob("*")]:
        if path.is_file():
            raw = path.read_bytes()
            assert web_key not in raw
            assert not any(field.encode() in raw for field in household)
    print("PASS  In-flight logout, same-account sign-in, independent durable Web revocation", flush=True)
    return dict(active=page["count"], first_page=len(first["releases"]),
                second_page=len(rest["releases"]), remaining_grants=len(remaining))
