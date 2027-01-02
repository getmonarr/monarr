"""Synthetic catalog, interactive pairing and private HTTP checks shared by the M1 cases."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import http.client
import json
import socket
import sqlite3
import stat
import subprocess

from verify_mycelium_standalone import rpc


def retain_log(lab, service):
    """Lab.start truncates the service output. Keep all generations for the final audit."""
    log = lab.base / f"{service}.log"
    if log.exists():
        generation = len(list(lab.base.glob(f"{service}.*.log")))
        saved = lab.base / f"{service}.{generation}.log"
        assert not saved.exists()
        log.rename(saved)


def revoke_during_probe(store, admin, grant, run):
    """Wait for a real health probe after authorization, then revoke its grant."""
    if store.exists():
        assert store.is_socket()
        store.unlink()
    with socket.socket(socket.AF_UNIX) as stalled, ThreadPoolExecutor(max_workers=1) as worker:
        stalled.bind(str(store))
        stalled.listen(1)
        stalled.settimeout(10)
        pending = worker.submit(run)
        with stalled.accept()[0] as probe:
            probe.settimeout(5)
            assert probe.recv(1)
            rpc(admin, "revoke_reader", id=grant)
        assert "reader_denied" in pending.result(timeout=10)
    store.unlink()


def seed(catalog, manifests):
    """The owner is stopped. Exercise both policy filters before the first page."""
    assert len(manifests) == 5
    with closing(sqlite3.connect(f"file:{catalog}?mode=rw", uri=True)) as db, db:
        for manifest in manifests:
            envelope = manifest["envelope"]
            p = envelope["payload"]
            seq = p["log_seq"]
            db.execute("""
                INSERT INTO catalog_releases(
                    info_hash_v1,info_hash_v2,raw_info_sha256,log_seq,title,clean_title,category,
                    media_kind,season,episode,total_bytes,piece_length,file_count,uploader_id,
                    published_at,quarantined_state,tombstoned_by_hash,manifest_json,publisher_sig_b64)
                VALUES(:info_hash_v1,:info_hash_v2,:raw_info_sha256,:log_seq,:title,:clean_title,
                    :category,:media_kind,:season,:episode,:total_bytes,:piece_length,1,:uploader_id,
                    :published_at,:state,:tombstone,:manifest,:signature)
            """, dict(p, state="soft_quarantined" if seq == 2 else "active",
                      tombstone="ff" * 32 if seq == 5 else None,
                      manifest=json.dumps(manifest, separators=(",", ":")),
                      signature=envelope["signature_b64"]))
        db.execute("INSERT INTO catalog_sync_state VALUES(1,?,5,?,?)",
                   ("ee" * 32, "2026-01-01T00:00:00Z", "private-fixture-peer"))


def accept(lab, state, invitation, confirm=None, *, operator=False, ok=True):
    args = [lab.executable("mycelium"), "--state", state, "authorize-follows" if operator else "pair"]
    if confirm is not None:
        args += ["--confirm", confirm]
    p = subprocess.run(args, input=json.dumps(invitation), text=True, capture_output=True,
                       env=lab.env, cwd=lab.base, timeout=10)
    assert (p.returncode == 0) == ok, "unexpected pairing result"
    if ok:
        return json.loads(p.stdout)
    assert not p.stdout and "invalid_invitation" in p.stderr


def pair(lab, admin, state, product="mycelium", *, catalog=False, operator=None, owner="myceliumd"):
    client = lab.cli("mycelium", "--state", state, "init", "--product", product)["client"]
    options = ["--catalog"] if catalog else []
    scopes = ["status.read"] + (["catalog.read"] if catalog else [])
    if operator:
        directory, public = operator
        options.append(f"--follow-operator={public}")
        scopes.append("follows.manage")
    invitation = lab.cli(owner, "--socket", admin, "invite-reader", "--product", product,
                         f"--client={client}", *options)
    code = invitation["challenge"]
    shown = accept(lab, state, invitation)
    assert shown["acceptance"] is None and shown["challenge"] == code
    assert shown["scopes"] == scopes
    accept(lab, state, invitation, "wrong", ok=False)
    assert not (state / "grant.json").exists()
    answer = accept(lab, state, invitation, code)
    assert answer == accept(lab, state, invitation, code)  # lost local output
    assert rpc(admin, "approve_reader", confirm=code, acceptance="wrong", ok=False)["error"] == "invalid_invitation"
    approval = []
    if operator:
        assert shown["operator"] == public and shown["client"] == client
        pin = directory / f"{shown['id']}.json"
        review = accept(lab, directory, invitation, operator=True)
        assert review.pop("operator_proof") is None and review == {k: v for k, v in shown.items() if k != "acceptance"}
        accept(lab, directory, invitation, "wrong", operator=True, ok=False)
        assert not pin.exists()
        for fields in ({}, {"operator_proof": answer["acceptance"]}):
            denied = rpc(admin, "approve_reader", confirm=code, acceptance=answer["acceptance"],
                         **fields, ok=False)
            assert denied["error"] == "invalid_invitation"
        consent = accept(lab, directory, invitation, code, operator=True)
        assert consent == accept(lab, directory, invitation, code, operator=True)
        assert pin.read_bytes() == (state / "grant.json").read_bytes()
        assert stat.S_IMODE(pin.stat().st_mode) == 0o600
        approval = [f"--operator-proof={consent['operator_proof']}"]
    result = lab.cli(owner, "--socket", admin, "approve-reader", "--confirm", code,
                     f"--acceptance={answer['acceptance']}", *approval)
    assert result["reader"] == {"id": shown["id"], "product": product, "scopes": scopes}
    assert not rpc(admin, "approve_reader", confirm=code, acceptance=answer["acceptance"], ok=False)["ok"]
    for file in state.iterdir():
        assert stat.S_IMODE(file.stat().st_mode) == 0o600
    assert stat.S_IMODE(state.stat().st_mode) == 0o700
    return shown["id"]


def rejected_http(endpoint, body, *, path="/control/v1/read", origin=False, declared_length=None):
    with socket.socket(socket.AF_UNIX) as stream:
        stream.settimeout(5)
        stream.connect(str(endpoint))
        length = len(body) if declared_length is None else declared_length
        headers = [f"POST {path} HTTP/1.1", "Host: mycelium.local",
                   "Content-Type: application/json", f"Content-Length: {length}"]
        if origin:
            headers.append("Origin: https://untrusted.invalid")
        stream.sendall(("\r\n".join(headers) + "\r\n\r\n").encode() + body)
        with http.client.HTTPResponse(stream) as response:
            response.begin()
            assert response.getheader("Cache-Control") == "no-store"
            assert response.getheader("Connection") == "close"
            assert json.load(response) == {"error": "invalid_request"}
