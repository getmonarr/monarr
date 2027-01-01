#!/usr/bin/env python3
"""Explicit two-host lab rehearsal. Never uses the installed Monarr profile or its credentials."""
import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
import hashlib
import io
import ipaddress
import json
from pathlib import Path
import re
import shlex
import subprocess
import tarfile
import tempfile

ROOT = Path(__file__).resolve().parents[1]
LAB = ("monarr-mycelium-node1", "monarr-mycelium-node2")


def execute(*command):
    result = subprocess.run(command, capture_output=True, timeout=240, text=True)
    if result.returncode:
        # Never echo the full command, application environment or credential material.
        raise RuntimeError(f"flyctl failed ({result.returncode}): {result.stderr[-420:]} {result.stdout[-300:]}")
    return result.stdout.strip()


def remote(app, command):
    return execute("flyctl", "ssh", "console", "--app", app, "--command", shlex.join(["sh", "-c", command]))


def archive(target, path, suite, lib_suite):
    checksums = {}
    with tarfile.open(path, "w:gz", compresslevel=2, format=tarfile.USTAR_FORMAT) as tar:
        for name in ("monarr", "monarrbt", "monarr-storaged", "myceliumd", "mycelium-renewald", "examples/lab_tracker", "mycelium_lab_node.sh", "suite", "lib_suite"):
            src = (ROOT / "scripts" if name.endswith(".sh") else target) / name
            src = {"suite": suite, "lib_suite": lib_suite}.get(name, src)
            filename = Path(name).name
            assert src.is_file() and not src.is_symlink()
            data = src.read_bytes()
            if not name.endswith(".sh"):
                assert data[:4] == b"\x7fELF", "Expected Linux binaries"
            checksums[filename] = hashlib.sha256(data).hexdigest()
            info = tarfile.TarInfo(filename)
            info.mode, info.size = 0o755, len(data)
            tar.addfile(info, io.BytesIO(data))
        text = "".join(f"{digest}  {name}\n" for name, digest in checksums.items()).encode()
        info = tarfile.TarInfo("checksums")
        info.mode, info.size = 0o444, len(text)
        tar.addfile(info, io.BytesIO(text))
    return checksums


class Host:
    def __init__(self, app, volume):
        assert app in LAB
        self.app = app
        self.temp = remote(app, "umask 077; mktemp -d /tmp/myc-test.XXXXXXXX")
        assert re.fullmatch(r"/tmp/myc-test\.[A-Za-z0-9]{8}", self.temp)
        self.user = "monarr" if volume else "nobody"
        self.area = ("/config/" if volume else "/dev/shm/") + Path(self.temp).name
        self.initialized = False

    def sh(self, script):
        return remote(self.app, f"set -eu; cd {self.temp}; test ! -L {self.temp}; " + script)

    def upload(self, path):
        execute("flyctl","ssh","sftp","put","-a",self.app,"--mode","0600",str(path),self.temp+"/lab.tgz")
        self.sh("mkdir bin; (cd bin; tar xzf ../lab.tgz; sha256sum -c checksums); "
                f"chmod 755 . bin bin/*; mkdir -m 700 {self.area}; chown {self.user} {self.area}")
        self.initialized = True

    def run(self, *args):
        program = shlex.join([self.temp+"/bin/mycelium_lab_node.sh", *args])
        return self.sh(f"cd {self.area}; exec su -s /bin/sh {self.user} -c " +
                       shlex.quote("exec env -i PATH=/usr/bin:/bin:/sbin " + program))

    def initialize(self, fresh=False):
        descriptor, key = self.run("fresh-init" if fresh else "init").splitlines()
        assert hashlib.sha256(base64.b64decode(key,validate=True)).hexdigest() == json.loads(descriptor)["sha256"]
        return key

    def trust(self, key, fresh=False):
        assert 32 < len(base64.b64decode(key,validate=True)) < 4096
        cert = "fresh-peer.der" if fresh else "peer.der"
        self.sh("test ! -e peer.der; umask 077; printf %s "+shlex.quote(key)+
                f" | base64 -d >peer.der; chown {self.user} peer.der; test ! -e {self.area}/{cert}; "
                f"mv peer.der {self.area}/{cert}")

    def close(self):
        if self.initialized:
            self.run("close")
            self.sh("rm -rf -- "+self.area)
        self.sh("test \"$PWD\" = \"$(pwd -P)\"; cd /tmp; rm -rf -- " + self.temp)

def parse(text):
    """Monarr emits multi-line JSON. The service CLIs emit single-line JSON."""
    items, lines = [], []
    while text.strip():
        text = text.lstrip()
        if text.startswith("{"):
            item, pos = json.JSONDecoder().raw_decode(text)
            items.append(item)
            text = text[pos:]
        else:
            line, _, text = text.partition("\n")
            lines.append(line)
    return items, lines


def check_entries(lines, before, digest, local_id):
    inventory = [line for line in lines if re.fullmatch(r"[0-9]+:[0-9]+:[0-9]+", line)]
    assert inventory == [f"{before}:1048576"] * 2, "unexpected payload or changed physical identity"
    events = [l.split() for l in lines if "\t" in l]
    assert events == [["n", "pool", "mycelium-" + local_id + ".bin"],
                      ["n", "pool/library", "lab.mkv"]], "unexpected payload namespace change"
    if digest:
        assert digest + "  pool/library/lab.mkv" in lines


def reward_roundtrip(settler, recipient):
    """Only synthetic public keys and signed test documents cross over SSH."""
    def decode(doc):
        assert 0 < len(doc) < 32768
        return json.loads(base64.b64decode(doc, validate=True))

    public = settler.run("lab-settler")
    assert re.fullmatch(r"[a-zA-Z0-9_-]{43}", public)
    documents = recipient.run("lab-review", public).splitlines()
    trust, policy, review = map(decode, documents)
    assert set(trust) == {"authority_key", "issuer_key", "swarm_id", "daily_mbp"}
    assert set(policy) == {"terms", "signature"} and set(review) == {"award", "signature"}
    assert public == trust["authority_key"] == policy["terms"]["authority_key"]
    assert trust["daily_mbp"] == 38
    award = review["award"]
    key = award["id"]
    assert re.fullmatch(r"[0-9a-f]{32}", key)
    date = datetime.fromtimestamp(award["opening"]["observation"]["at"], timezone.utc).date().isoformat()
    rows = settler.run("lab-allocate", key, date, *documents).splitlines()
    init, preview, commit, retry, before = map(json.loads, rows[:-1])
    assert init["initialized"] and preview["preview"] and not preview["reserved"]
    assert commit["reserved"] and not commit["replayed"] and retry["replayed"]
    assert before["statement"]["pending_mbp"] == commit["amount_mbp"] == 38
    claim = decode(rows[-1])
    assert set(claim) == {"award", "signature"} and claim["award"] == award
    rows = recipient.run("lab-post", key, rows[-1]).splitlines()
    shadow, posted, again, ack = map(json.loads, rows[:-1])
    assert not shadow["receipt"]["posted"] and posted["receipt"]["posted"]
    assert not posted["receipt"]["replayed"] and again["receipt"]["replayed"]
    assert ack["acknowledged"] and ack["amount_mbp"] == posted["receipt"]["amount_mbp"] == 38
    assert set(decode(rows[-1])) == {"id", "claim_digest", "amount_mbp", "signature"}
    preview, commit, retry, after = map(json.loads, settler.run("lab-reconcile", key, date, rows[-1]).splitlines())
    assert preview["preview"] and not preview["acknowledged"]
    assert commit["acknowledged"] and not commit["replayed"] and retry["replayed"]
    report = after["statement"]
    assert report["reserved_count"] == report["acknowledged_count"] == 1
    assert report["reserved_mbp"] == report["acknowledged_mbp"] == 38
    assert report["pending_count"] == report["pending_mbp"] == 0
    print("PASS  Separate Linux hosts reserved, posted, acknowledged and reconciled one synthetic award", flush=True)
    return {"synthetic": True, "separate_hosts": True, "balanced_legs": 2,
            "pending_mbp_before": before["statement"]["pending_mbp"], "statement": report}


def membership_roundtrip(authority, member, addr):
    """Only expired fixture membership and isolated TLS setup are provisioned.
    The live fixture grant travels over the relay connection, never via SSH.
    """
    public = member.run("renewal-member-key")
    assert re.fullmatch(r"[a-zA-Z0-9_-]{43}", public)
    relay = authority.run("renewal-authority", str(addr), public)
    ip, port = relay.rsplit(":", 1)
    assert ipaddress.ip_address(ip.strip("[]")) == addr and 0 < int(port) <= 65535
    with tempfile.TemporaryDirectory() as work:
        bootstrap = Path(work)/"bootstrap.json"
        execute("flyctl", "ssh", "sftp", "get", "-a", authority.app, authority.area + "/bootstrap.json", str(bootstrap))
        bootstrap.chmod(0o600)
        assert 32 < bootstrap.stat().st_size <= 262144
        setup = json.loads(bootstrap.read_bytes())
        assert set(setup) == {"token", "tls_root_der", "old"}
        assert set(setup["old"]) == {"lease", "membership", "swarm_id"}
        execute("flyctl", "ssh", "sftp", "put", "-a", member.app, "--mode", "0600", str(bootstrap), member.temp + "/bootstrap.json")
        member.sh(f"chown {member.user} bootstrap.json; test ! -e {member.area}/bootstrap.json; mv bootstrap.json {member.area}/bootstrap.json")
    with ThreadPoolExecutor(2) as workers:
        client = workers.submit(member.run, "renewal-client", relay)
        rotate = workers.submit(authority.run, "renewal-rotate")
        result = json.loads(client.result())
        rotate.result()

    result["relay_requests_accepted"] = int(authority.run("renewal-close"))
    assert result["synthetic"] and result["transport_ready"] and result["denied_wrong_token"]
    assert not result["mailbox_used"] and not result["repeated_request"]
    assert result["state_before"] == "EXPIRED" and result["state_after"] == "ACTIVE"
    assert 0 < result["lease_ttl_secs"] <= 21600 and 0 < result["psk_ttl_secs"] <= 86400
    assert result["relay_requests_accepted"] == 2 and result["epoch_revision"] == 1
    assert result["listener_preserved"] and result["renewed_before_expiry"]
    print("PASS  Wrong token denied, expired member restored over HTTPS, worker renewed before expiry and rotated key without rebinding", flush=True)
    return result


def isolated_endpoint(status, local_der, peer_der, *, prior=None):
    """Check local service identity against independently obtained TLS certificates."""
    assert status["service"] == "myceliumd" and status["version"] == 1
    assert status["ready"] and status["storage_ready"] and status["paired_ready"]
    assert status["isolated_pair"] is True and status["local_only"] is False
    assert status["tls_certificate_sha256"] == hashlib.sha256(local_der).hexdigest()
    assert status["tls_peer_sha256"] == hashlib.sha256(peer_der).hexdigest()
    assert local_der != peer_der
    pool = status["storage_pool_id"]
    assert isinstance(pool, str) and re.fullmatch("[0-9a-f]{32}", pool)
    assert status["profile_id"]
    if prior is not None:
        assert pool == prior["storage_pool_id"] and status["profile_id"] == prior["profile_id"]
    return pool


def tracker_transcript(rows):
    """Validate the fixture's independent wire observations. B crashes without a stop."""
    events = [r for r in rows if "event" in r]
    if not __debug__:
        raise RuntimeError("Run without -O so assertions are enabled")
    assert all(row.get("job") in ("A", "B") for row in events)
    proofs, updates = {}, {}
    for job in ("A", "B"):
        seen = [r for r in events if r["job"] == job]
        sequence = ["started", "verified", "broker_down", "broker_recovered", "periodic"]
        if job == "B":
            sequence += ["started", "verified", "periodic"]
        sequence.append("stopped")
        assert [r["event"] for r in seen] == sequence, "unexpected tracker or peer sequence"
        updates[job] = []
        session, verified = 0, 0
        for r in seen:
            event = r["event"]
            if event == "started":
                session += 1
                verified = 0
            assert type(r["session"]) is int and r["session"] == session
            if event in ("verified", "broker_down", "broker_recovered"):
                assert type(r["bytes"]) is int and type(r["piece"]) is int
                assert r["bytes"] == 16384 and r["piece"] == verified // 16384
                assert re.fullmatch("[0-9a-f]{64}", r["sha256"])
                verified += r["bytes"]
                continue
            for name in ("uploaded", "left", "downloaded", "elapsed_ms", "interval_secs"):
                assert type(r[name]) is int and r[name] >= 0
            assert r["left"] == r["downloaded"] == 0 and r["uploaded"] == verified
            assert r["interval_secs"] == 60
            if event == "started":
                assert r["elapsed_ms"] == 0
            if event == "periodic":
                assert r["elapsed_ms"] >= 1000 * r["interval_secs"]
                updates[job].append({"session": session, "elapsed_ms": r["elapsed_ms"],
                                     "uploaded": verified})
        proofs[job] = [r["sha256"] for r in seen[1:4]]
        assert all(r["sha256"] == proofs[job][0] for r in seen if r["event"] == "verified")
    assert proofs["A"] == proofs["B"] and len(set(proofs["A"])) == 3
    return proofs, updates


def tracker_evidence(rows, dest_pool):
    """Cross-check tracker counters against both local proofs and daemon receipts."""
    proofs, updates = tracker_transcript(rows)
    for job in ("A", "B"):
        pieces = [r for r in rows if r.get("job") == job and "index" in r]
        assert len(pieces) == 2
        for piece in pieces:
            assert piece["ok"] is True and piece["index"] == 0 and piece["bytes"] == 16384
            assert piece["sha256"] == proofs[job][0]
    stops = [r for r in rows if "tracker_acknowledged" in r]
    assert [(r["job"], r["uploaded"]) for r in stops] == [("A", 49152), ("B", 16384)]
    assert all(r["tracker_acknowledged"] is True and r["ok"] is True and r["stopped"] is True
               for r in stops)
    assert stops[1]["resume_revoked"] is True
    boots = [item for item in rows if item.get("resume_seeding") is True]
    assert all(item["storage_pool_id"] == dest_pool for item in boots)
    assert [item["resume_jobs"] for item in boots] == [["B"], []]
    assert all(not item["resume_failures"] for item in boots)
    assert [(s["job"], s["announces"], s["uploaded"]) for s in boots[0]["sessions"]] == [
        ("B", 2, 16384)]
    assert boots[0]["network_announces"] is True
    assert boots[0]["sessions"][0]["serving"] is True
    assert boots[0]["sessions"][0]["resume_on_restart"] is True
    assert boots[1]["sessions"] == [] and boots[1]["network_announces"] is False
    return proofs, updates


def check_grant_previews(previews, ids, digest):
    assert len(previews) == len(ids) == 2
    for preview, export_id in zip(previews, ids):
        assert preview["ok"] and preview["preview"]
        assert preview["received_bytes"] == preview["remaining_bytes"] == 0
        file, = preview["files"]
        assert file["id"] == export_id and file["sha256"] == digest and file["state"] == "bound"


def check_grant_denials(denials):
    assert denials == [{"ok": False, "error": "peer_refused"}] * 2


def exercise(a, b):
    with ThreadPoolExecutor(2) as workers:
        ka, kb = workers.map(lambda host: host.initialize(), [a, b])
        list(workers.map(lambda pair: pair[0].trust(pair[1]), [(a, kb), (b, ka)]))
    addr = ipaddress.ip_address(a.sh('echo "$FLY_PRIVATE_IP"'))
    assert addr in ipaddress.ip_network("fc00::/7")
    status, grant = map(json.loads, a.run("send", str(addr)).splitlines())
    sender, recipient = (base64.b64decode(key, validate=True) for key in (ka, kb))
    source_pool = isolated_endpoint(status, sender, recipient)
    assert grant["size"] == 1048576
    digest, eid = grant["sha256"], grant["export_id"]
    assert re.fullmatch("[0-9a-f]{64}", digest) and re.fullmatch("[0-9a-f]{32}", eid)
    (destination, services, plan, part), entries = parse(b.run("receive", status["paired_listen"], eid, digest))
    dest_pool = isolated_endpoint(destination, recipient, sender)
    assert source_pool != dest_pool and destination["profile_id"] != status["profile_id"]
    assert services["shared_pool"] is None and not services["monarrbt_ready"]
    assert services["mycelium_ready"] and services["storage_ready"]
    assert plan["preview"] and plan["remaining_bytes"] == 1048576
    assert not part["complete"] and part["offset"] == part["received_bytes"] == 60*16384
    assert len(entries) == 1 and re.fullmatch(r"[0-9]+:[0-9]+:983040", entries[0])
    before = entries[0].rsplit(":", 1)[0]
    print("PASS  Remote TLS peer, 60 of 64 blocks received, receiver and broker stopped", flush=True)
    (restarted, resumed, replay, link, health), entries = parse(b.run("resume", eid, digest))
    isolated_endpoint(restarted, recipient, sender, prior=destination)
    assert health["pool_id"] == dest_pool
    assert resumed["complete"] and resumed["received_bytes"] == 65536
    assert replay["complete"] and replay["received_bytes"] == 0
    assert link["created"] and link["method"] == "hardlink" and link["sha256"] == digest
    assert health["objects"] == 1 and not health["writers"]
    check_entries(entries, before, digest, part["id"])
    print("PASS  Four remaining blocks, replay zero, receiver inode preserved through import", flush=True)
    with ThreadPoolExecutor(2) as workers:
        ka, kb = workers.map(lambda host: host.initialize(fresh=True), [a, b])
        list(workers.map(lambda pair: pair[0].trust(pair[1], fresh=True), [(a, kb), (b, ka)]))
    origin, fresh_grant = map(json.loads, a.run("fresh-send", str(addr), digest).splitlines())
    fresh_id = fresh_grant["export_id"]
    fresh_sender, fresh_recipient = (base64.b64decode(key, validate=True) for key in (ka, kb))
    assert isolated_endpoint(origin, fresh_sender, fresh_recipient) == source_pool
    assert origin["profile_id"] != status["profile_id"]
    assert fresh_grant["sha256"] == digest and fresh_id != eid
    rows, entries = parse(b.run("track", origin["paired_listen"], fresh_id, digest))
    check_entries(entries, before, None, part["id"])
    assert rows[0]["objects"] == rows[1]["objects"] and len(rows[0]["objects"]) == 1
    assert all(rows[4][f"{s}_ready"] for s in ["storage","monarrbt","mycelium"])
    fresh, receipt = rows[5:7]
    assert rows[4]["shared_pool"] is True
    assert isolated_endpoint(fresh, fresh_recipient, fresh_sender) == dest_pool
    assert fresh["profile_id"] != destination["profile_id"] and rows[-1]["pool_id"] == dest_pool
    assert fresh["binding_count"] == 0
    assert receipt["reused"] and receipt["complete"] and receipt["received_bytes"] == 0
    binding = receipt["binding"]
    assert binding["verified"] and binding["sha256"] == digest
    assert binding["object_id"] == resumed["binding"]["object_id"] and binding["id"] != part["id"]
    print("PASS  Fresh profiles reused the live cross-seed with zero transfer and no observed payload writes", flush=True)
    assert rows[-1]["objects"] == 1 and rows[-1]["writers"] == 0
    proofs, updates = tracker_evidence(rows, dest_pool)
    print("PASS  Local fixture trackers verified regular counters, outage reads, B restart and both stops", flush=True)
    routes = [(destination, recipient, sender), (fresh, fresh_recipient, fresh_sender)]
    preview, extra = parse(b.run("preview-grants", eid, fresh_id, digest))
    assert not extra and len(preview) == 4
    check_grant_previews(preview[:2], [eid, fresh_id], digest)
    for status_row, (original, local, peer) in zip(preview[2:], routes):
        assert isolated_endpoint(status_row, local, peer, prior=original) == dest_pool
    revoked = list(map(json.loads, a.run("revoke", eid, fresh_id).splitlines()))
    assert len(revoked) == 2
    assert [r["export_id"] for r in revoked if r["ok"] and r["revoked"]] == [eid, fresh_id]
    state, lines = parse(b.run("denied", eid, fresh_id, digest))
    assert len(state) == 6
    check_grant_denials(state[:2])
    for status_row, (original, local, peer) in zip(state[2:4], routes):
        assert isolated_endpoint(status_row, local, peer, prior=original) == dest_pool
    assert state[4]["shared_pool"] is True and state[4]["mycelium_ready"]
    assert state[5]["pool_id"] == dest_pool and state[5]["objects"] == 1 and not state[5]["writers"]
    assert digest + "  pool/library/lab.mkv" in lines
    print("PASS  Both previously granted routes explicitly refused after revocation, receiver file intact", flush=True)
    renewal = membership_roundtrip(a, b, addr)
    rewards = reward_roundtrip(a, b)
    test = b.run("suite")
    assert "test result: ok." in test and "rewards::tests::" in test and "pair::tests::" in test
    member_checks = ["signed_roster_removes_authority_across_refresh_and_restart",
                     "both_approvals_must_have_one_authority_generation_and_reciprocal_roles",
                     "approval_expires_with_lease_and_cannot_be_substituted",
                     "authenticated_pair_checks_scope_swarm_and_peer_on_a_live_session",
                     "withdrawn_mailbox_session_rolls_back_pending_wallet_commit"]
    for case in member_checks:
        assert f"::{case} ... ok" in test, case
    print("PASS  Separate signed test memberships and funded fixture ledger", test.splitlines()[-1], flush=True)
    legacy = b.run("legacy")
    for case in ("legacy_ingest_never_substitutes_a_copy_for_a_link",
                 "one_inode_per_episode_across_resume_padding_publication_and_reuse",
                 "large_file_reads_only_challenged_pieces_and_proves_partial_tail",
                 "pin_before_bearer",
                 "expired_member_recovers_over_https_without_mailbox_or_restart",
                 "recover_pending_on_either_side_of_commit_and_hold_wrong_key",
                 "live_renewal_and_rollover_preserve_listener_and_peer_directory",
                 "only_a_recent_authenticated_poll_can_clear_mailbox_errors"):
        assert case in legacy, case
    assert "test result: ok." in legacy
    print("PASS  Legacy ingestion, assembly, large file proof and mailbox contract", legacy.splitlines()[-1], flush=True)
    return {"size":grant["size"], "sha256":digest, "resumed":resumed["received_bytes"],
            "reward_roundtrip": rewards, "renewal_roundtrip": renewal,
            "separate_linux_membership_checks": member_checks,
            "profile_and_tls_pins_preserved":True, "pool_identity_preserved":True,
            "replayed":replay["received_bytes"], "physical_files":health["objects"],
            "library_method":link["method"], "tracker_acknowledgements":2, "cold_restart":["B"],
            "fresh_profile_during_seeding":{"same_object":True,"received_bytes":receipt["received_bytes"],
                                            "observed_payload_writes":0},
            "tcp_piece_sha256_before_during_after_broker_outage":proofs,
            "tracker_periodic":updates, "tracker_loopback":True, "independent_tracker_host":False,
            "live_tracker":False, "live_capmail":False, "measured_reward_for_transfer":False,
            "revoked":True, "revoked_routes_refused":2, "live_rewards":False,"live_membership":False,
            "storage":"lab volume" if b.user == "monarr" else "tmpfs", "scope":"two Fly.io lab machines with isolated pinned TLS"}


def main():
    if not __debug__:
        raise SystemExit("Run without -O so assertions are enabled")
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--bin-dir", required=True, type=Path)
    p.add_argument("--suite", required=True, type=Path, help="Linux myceliumd unit test executable")
    p.add_argument("--lib-suite", required=True, type=Path, help="Linux monarr-swarm library test executable")
    p.add_argument("--execute", action="store_true", help="Run the authorized two-host lab")
    p.add_argument("--volume", action="store_true", help="Use a new private temporary directory on each lab data volume")
    args = p.parse_args()
    if not args.execute:
        print("No changes. Use --execute for an approved rehearsal on", *LAB)
        return
    with tempfile.TemporaryDirectory() as output:
        bundle = Path(output)/"test.tgz"
        hashes = archive(args.bin_dir.resolve(), bundle, args.suite.resolve(), args.lib_suite.resolve())
        hosts = []
        try:
            for app in LAB:
                hosts.append(Host(app, args.volume))
            print("Staging verified test binaries in two temporary directories", flush=True)
            with ThreadPoolExecutor(2) as workers:
                list(workers.map(lambda h:h.upload(bundle), hosts))
            result = exercise(*hosts)
        finally:
            with ThreadPoolExecutor(2) as workers:
                list(workers.map(lambda h:h.close(), hosts))
        print(json.dumps({"result":result,"binaries":hashes,"cleanup":True},sort_keys=True))


if __name__ == "__main__":
    main()
