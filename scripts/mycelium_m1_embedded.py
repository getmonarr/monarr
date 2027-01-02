"""Exercise a real embedded owner in a separate, disposable household."""
from contextlib import closing
import hashlib
import json
import secrets
import sqlite3

from mycelium_m1_web import loopback_web
from verify_mycelium_standalone import identity


def check_policy(db, token, user):
    """Only inspect the stopped synthetic owner. Keep identities out of reports."""
    def principal(label, value):
        data = f"monarr-principal-v1:{label}:{value}".encode()
        return label + ":" + hashlib.sha256(data).hexdigest()[:16]

    with closing(sqlite3.connect(db.as_uri() + "?mode=rw", uri=True)) as conn:
        conn.execute("PRAGMA query_only=ON")
        raw = conn.execute("SELECT policy_json FROM swarm_controls WHERE singleton=1").fetchone()[0]
    policy = json.loads(raw)
    assert policy["auto_backfill_enabled"] and not policy["auto_publish_enabled"]
    assert policy["max_auto_publishes_per_hour"] == 2
    assert not any(value in raw for value in (token, user, "forged"))
    original = principal("web:swarm:token", token)
    assert policy["schedule"]["authorizer"] == principal("mycelium:ingest", original)
    assert policy["approval"]["authorizer"] == principal("mycelium:ingest", "web:swarm:session:" + user)
    assert policy["approval"]["revision"] != policy["schedule"]["revision"]


def verify_embedded(lab):
    lab.env["MONARR_SWARM_LISTEN_ADDR"] = "127.0.0.1:0"
    lab.config.write_text(lab.config.read_text().replace("swarm = false", "swarm = true"))

    def cli(*args, config=None, ok=True):
        return lab.cli("monarr", "--config", config or lab.config, "mycelium", "--json", *args, ok=ok)

    assert cli("status")["opened"]
    files = [lab.data / "swarm-data" / name for name in ("swarm.db", "swarm_catalog.db")]
    before = list(map(identity, files))
    token, request = loopback_web(lab)
    bearer = dict(Authorization="Bearer " + token)
    # Even with a reader installation present this host has selected its embedded owner.
    web = lab.base / "web"
    lab.cli("mycelium", "--state", web, "init", "--product", "monarr-web")
    env = {"MONARR_MYCELIUM_WEB_READER": str(web), "MONARR_MYCELIUM_READ_SOCKET": str(lab.base / "unused")}

    def ready():
        assert lab.mon("status")["embedded_swarm"]
        assert request("swarm/status")[0] in (401, 403)

    lab.start("mon", "monarr", ["--config", lab.config, "serve"], ready, env)
    assert "disable the embedded swarm" in lab.mon("readiness", ok=False)
    assert "disable the embedded swarm" in lab.mon("releases", ok=False)
    assert cli("search", "Orbit", "--limit", "7")["results"] == []
    assert "exclusive access" in cli("cryo", "--enable", "--execute", ok=False)
    assert "exclusive access" in cli("voucher", "redeem", "--voucher-stdin", ok=False)
    other = lab.directory("other")
    (other / "swarm-data").mkdir(mode=0o700)
    wrong = lab.base / "other.toml"
    wrong.write_text(lab.config.read_text().replace(f'data_dir = "{lab.data}"', f'data_dir = "{other}"'))
    assert "profile mismatch" in cli("status", config=wrong, ok=False)
    assert not list((other / "swarm-data").iterdir())
    projections = {
        "status": ("status",), "standing": ("standing",), "tree": ("tree",),
        "requests": ("request", "list"), "flags": ("flag", "list"),
        "ingest/policy": ("ingest", "policy"), "diagnostics": ("doctor",),
    }
    for endpoint, args in projections.items():
        code, active, _ = request("swarm/" + endpoint, **bearer)
        local = cli(*args)
        assert code == 200 and local.keys() == active.keys()
        for view in (local, active):
            view.pop("observed_at", None)
        assert local == active
    print("PASS  Eight live CLI reads, seven Web comparisons and exclusive profile boundaries", flush=True)

    account = dict(username="local-operator", password=secrets.token_hex(24), bootstrap_token=token)
    status, created, session = request("auth/bootstrap", account, **bearer)
    assert status == 201 and created["authenticated"] and session.startswith("monarr_session=")
    user = created["user"]["id"]
    assert request("ecosystem/mycelium/read", dict(method="pairing"), session)[0] == 503

    rejected = 0

    def edit(payload, cookie=None, status=200):
        nonlocal rejected
        code, value, _ = request("swarm/ingest/policy", payload, cookie, **({} if cookie else bearer))
        assert code == status
        if code == 409:
            rejected += 1
        if code == 200:
            assert not any(s in json.dumps(value) for s in ("authorizer", "forged", token, session, user))
        return value

    def review(patch, cookie=None):
        response = edit(dict(patch, dry_run=True), cookie)
        assert not response["preview"]["applied"]
        return response["preview"]["policy"], dict(patch, dry_run=False, confirm_token=response["confirm_token"])

    # A partial patch would silently adopt the other administrator's new limit.
    plan = dict(auto_backfill_enabled=True, allow_qbittorrent=True, auto_cross_seed_enabled=True,
                auto_publish_enabled=False, actor="forged", policy_revision="forged")
    preview, stale = review(plan)
    assert preview["max_auto_publishes_per_hour"] == 10
    _, change = review(dict(max_auto_publishes_per_hour=1), session)
    assert edit(change, session)["applied"]
    edit(stale, status=409)
    assert not cli("ingest", "policy")["auto_backfill_enabled"]
    updated, approve = review(plan)
    assert updated["max_auto_publishes_per_hour"] == 1
    edit(approve, session, status=409)
    assert edit(approve)["applied"]
    edit(approve, status=409)
    _, revised = review(dict(max_auto_publishes_per_hour=2), session)
    edit(revised, status=409)
    assert edit(revised, session)["applied"]
    lab.stop("mon")
    check_policy(files[0], token, user)
    assert cli("cryo", "--enable")["dry_run"] and not cli("status")["cryo_active"]
    assert list(map(identity, files)) == before
    print("PASS  Rejected stale, wrong-actor and repeated approvals. Preserved the original opt-in.", flush=True)
    return dict(cli_reads=len(projections) + 1, web_reads=len(projections), rejected_approvals=rejected)
