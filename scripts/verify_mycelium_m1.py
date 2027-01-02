#!/usr/bin/env python3
"""Compare both clients on a disposable signed catalog, private follows and replay."""
import argparse
import json
import os
from pathlib import Path
import platform
import sqlite3
import stat
import subprocess
import sys
import time
import traceback
from contextlib import closing

from mycelium_m1_embedded import verify_embedded
from mycelium_m1_fixture import pair, rejected_http, revoke_during_probe, seed
from mycelium_m1_follows import verify_follows
from mycelium_m1_web import verify_web
from verify_mycelium_m0 import cargo_programs, confirmed, revision, rust, write_report
from verify_mycelium_renewal import CARGO
from verify_mycelium_services import executable_files, fingerprint
from verify_mycelium_standalone import REPO, changes, inventory, rpc, run_case

PROGRAMS = {"mycelium", "monarr", "myceliumd", "monarr-storaged", "mycelium_reader_fixture"}


def public_discovery_blocked(result):
    """A missing dependency, broken source or arbitrary failure is not evidence."""
    if result.returncode != 101:
        return False
    errors = []
    finished = []
    for line in result.stdout.splitlines():
        if not line.startswith('{"reason":'):
            continue
        item = json.loads(line)
        if item["reason"] == "compiler-message" and item["message"]["level"] == "error":
            errors.append(item)
        if item["reason"] == "build-finished":
            finished.append(item["success"])
    if len(errors) != 2 or len(finished) != 1 or finished[0] is not False:
        return False
    guard = "!monarr_bt::PUBLIC_DISCOVERY_COMPILED"
    sites = set()
    for error in errors:
        message = error["message"]
        primary = [s for s in message["spans"] if s["is_primary"]]
        if (error["target"]["name"] != "monarr_swarm"
                or (message.get("code") or {}).get("code") != "E0080"
                or guard not in message["message"] or len(primary) != 1
                or not any(guard in part["text"] for part in primary[0]["text"])):
            return False
        sites.add(Path(primary[0]["file_name"]).parts[-3:])
    return sites == {("monarr-swarm", "src", "peer_transport.rs"), ("monarr-swarm", "src", "backend.rs")}


def check_private_transport():
    result = subprocess.run(
        [CARGO, "check", "--locked", "--offline", "-p", "monarr-swarm", "--lib",
         "--features", "monarr-bt/bt-public-discovery", "--message-format=json"],
        cwd=REPO, text=True, capture_output=True)
    if not public_discovery_blocked(result):
        raise RuntimeError("Expected the private transport guard to reject public discovery")
    print("PASS  Both the backend and private transport reject public discovery at compile time", flush=True)
    return {"rejected_public_discovery": True, "diagnostic": "E0080", "guards": 2}


def build(web=False, embedded=False):
    """Check the two client graphs independently of the owner build."""
    web_features = ["--features", "monarr/web,monarr/requests"] if web else []
    graphs = [("mycelium", []), ("monarr", [])]
    if web:
        graphs.append(("monarr", web_features))
    for name, features in graphs:
        tree = subprocess.check_output(
            [CARGO, "tree", "--offline", "--locked", "--no-default-features", "--edges", "normal",
             "--prefix", "none", "-p", name, *features], cwd=REPO, text=True)
        packages = {line.split()[0] for line in tree.splitlines() if line.strip()}
        assert {"mycelium-api", "mycelium-client"} <= packages
        assert not {"monarr-swarm", "monarr-capmail", "monarr-bt", "monarr-clients"} & packages
        if features:
            assert {"monarr-web", "monarr-arr"} <= packages
        if name == "mycelium":
            assert not {"monarr-storage", "monarr-db", "rusqlite", "libsqlite3-sys"} & packages
    tests = {
        "api": rust("mycelium-api", ["--lib"]),
        "client": rust("mycelium-client", ["--lib"]),
        "owner": rust("monarr-swarm", ["--bin", "myceliumd", "control::read_api::"]),
        "journal": rust("monarr-swarm", ["--bin", "myceliumd", "journal::follows::"]),
        "catalog": rust("monarr-swarm", ["--lib", "catalog::reader::"]),
        "lifecycle": rust("monarr-swarm", ["--lib"], (
            "control::tests::embedded_read_never_opens_or_recovers_a_profile",
            "control::tests::embedded_policy_revision_survives_restart_and_invalidates_queued_work",
            "control::tests::scheduled_backfill_records_initiator_separately_from_later_policy_edits",
            "control::tests::sharing_review_fences_parallel_edits_freeze_and_reopen",
        )),
        "web": rust("monarr-web", ["--lib"], (
            "swarm_routes::tests::standalone_reader_requires_a_direct_admin_session_through_delivery",
            "swarm_routes::tests::consent_uses_identified_sessions_and_the_current_admin_credential",
            "swarm_routes::tests::sharing_policy_confirmation_requires_the_reviewed_revision",
            "swarm_routes::tests::unconfigured_auth_and_lan_bypass_cannot_grant_swarm_admin",
            "swarm_routes::tests::swarm_routes_enforce_admin_only_503_when_disabled_and_two_phase_confirm",
        )),
        "mcp": rust("monarr-mcp", ["--lib"], (
            "swarm_tools::tests::swarm_policy_confirmation_expires_with_the_reviewed_settings",
            "swarm_tools::tests::swarm_mcp_tools_fence_untrusted_data_and_reject_raw_tokens",
            "operations::swarm_token_tests::validate_input_rejects_cap1_scap1_and_svch1_tokens",
        )),
        "pool": rust("monarr-storage", ["--test", "storage_owner"],
                     ("pool_pin_survives_socket_replacement_and_original_restart",)),
    }
    # A dev-dependency can hide a missing router in the shipping embedded build.
    owner = ["--no-default-features", "--features", "swarm", "--bin", "monarr"]
    subprocess.run([CARGO, "check", "--locked", "--offline", "-p", "monarr", *owner],
                   cwd=REPO, check=True)
    tests["embedded"] = rust("monarr", owner, (
        "ecosystem::tests::embedded_owner_routes_privately_and_refuses_a_second_profile",
        "runtime::swarm_bridge::backfill::tests::review_is_scoped_to_operator_policy_and_open_owner",
        "swarm_cli::tests::cli_aliases_dry_run_defaults_and_stdin_token_rejection",
        "swarm_cli::tests::embedded_relay_rejects_credentials_mutations_and_extra_fields",
        "swarm_cli::tests::embedded_relay_matches_in_process_reads_and_fails_closed",
    ))
    print("PASS  Client dependency boundaries, embedded owner isolation and focused Rust tests", flush=True)
    # The optional embedded exercise needs one binary that can also run
    # without an embedded profile. Always check the lean graphs above.
    features = ["--features", "monarr/web,monarr/requests,monarr/swarm"] if embedded else web_features
    programs = {}
    for targets in [
        ["-p", "mycelium", "--bin", "mycelium"],
        ["-p", "monarr", "-p", "monarr-storage", "-p", "monarr-swarm", *features, "--bin", "monarr",
         "--bin", "monarr-storaged", "--bin", "myceliumd", "--example", "mycelium_reader_fixture"],
    ]:
        result = subprocess.run([CARGO, "build", "--locked", "--offline", "--no-default-features",
                                 "--message-format=json", *targets], cwd=REPO, text=True,
                                stdout=subprocess.PIPE)
        batch = cargo_programs(result)
        assert not programs.keys() & batch.keys()
        programs.update(batch)
    assert programs.keys() == PROGRAMS
    return programs, tests


def verify(lab):
    base = lab.base
    profile = lab.directory("owner")
    admin, reader = base / "operator", base / "reader"
    root = lab.directory("pool")
    original = root / "private-fixture-file.mkv"
    original.write_bytes(b"private-fixture-data" * 1024)
    # The observer must catch an accidental effect even when storage would
    # have accepted writes from a properly authorized operator.
    store = lab.storage("storage", root, writable=True)
    catalog = profile / "swarm_catalog.db"

    def start(enabled=True, *, owner_profile=profile):
        args = ["--socket", admin, "serve", "--profile", owner_profile, "--storage-socket", store]
        if enabled:
            args += ["--read-socket", reader]
        return lab.start("owner", "myceliumd", args, lambda: rpc(admin, "status"))

    def household(state=None, expected=None):
        env = {}
        if state:
            env.update(MONARR_MYCELIUM_READ_SOCKET=str(reader), MONARR_MYCELIUM_READER=str(state))
        if expected:
            env["MONARR_MYCELIUM_PROFILE_ID"] = expected
        return lab.start("mon", "monarr", ["--config", lab.config, "serve"],
                         lambda: lab.mon("status"), env)

    def read(state, *args, ok=True):
        return lab.cli("mycelium", "--state", state, "--socket", reader, *args, ok=ok)

    for invalid in (admin, root / "forbidden", base / ".monarr-storage-pool"):
        lab.cli("myceliumd", "--socket", admin, "serve", "--profile", base / "unused",
                "--read-socket", invalid, ok=False)
        assert not invalid.exists() and not (base / "unused").exists()
    start(False)
    assert not reader.exists()
    assert rpc(admin, "readers", ok=False)["error"] == "reader_disabled"
    lab.stop("owner")
    manifests = lab.cli("mycelium_reader_fixture")
    seed(catalog, manifests)
    start()
    assert stat.S_IMODE(reader.stat().st_mode) == 0o600
    for action in ("status", "receive", "invite_reader", "approve_reader", "revoke_reader", "rewards"):
        rejected_http(reader, json.dumps({"action": action}).encode())
    rejected_http(reader, b"{}", origin=True)
    rejected_http(reader, b"{}", path="/control/v1/read?title=hidden")
    # The owner must reject the length before reading a body. Sending a
    # large body here can race a correct early close on short socket buffers.
    rejected_http(reader, b"", declared_length=8193)
    assert rpc(admin, "readers")["readers"] == []

    restricted, shell, mon = base / "limited", base / "shell", base / "mon"
    limited_id = pair(lab, admin, restricted)
    assert read(restricted, "readiness")["kind"] == "readiness"
    assert "scope_required" in read(restricted, "releases", ok=False)
    shell_id = pair(lab, admin, shell, catalog=True)
    mon_id = pair(lab, admin, mon, "monarr", catalog=True)
    assert len({limited_id, shell_id, mon_id}) == 3
    assert not list(base.rglob("monarr.db"))
    assert "unsafe_reader_state" in read(mon, "readiness", ok=False)
    print("PASS  Separate operator and reader protocols, paired scopes and installation identity", flush=True)

    household()
    assert "MONARR_MYCELIUM_READ_SOCKET" in lab.mon("readiness", ok=False)
    lab.stop("mon")
    household(mon, "wrong-profile")
    assert "profile_changed" in lab.mon("readiness", ok=False)
    lab.stop("mon")
    household(shell)
    assert "unsafe_reader_state" in lab.mon("readiness", ok=False)
    lab.stop("mon")
    limited_mon = base / "limited-mon"
    limited_mon_id = pair(lab, admin, limited_mon, "monarr")
    household(limited_mon)
    assert lab.mon("readiness") == read(restricted, "readiness")
    assert "scope_required" in lab.mon("releases", ok=False)
    lab.stop("mon")
    household(mon)
    assert "MONARR_MYCELIUM_SOCKET" in lab.mon("bindings", ok=False)
    baseline = inventory(root)
    before = lab.health(store)
    with changes(root, original, shell, mon) as changed:
        status = read(shell, "readiness")
        assert status == lab.mon("readiness")
        assert status == {"kind": "readiness", "catalog": {"sequence": 5, "last_synced_unix": 1767225600},
                          "mailbox_configured": False, "mailbox_reachable": None,
                          "membership_active": None, "transport_live": False, "payload_reads_verified": None,
                          "storage": {"state": "online", "protocol": 1, "writes_allowed": True},
                          "settlement_ready": None}
        page = read(shell, "releases", "Orbit")
        assert page == lab.mon("releases", "Orbit")
        assert set(page) == {"kind", "catalog", "count", "read_only", "next", "releases"}
        assert page["kind"] == "releases" and page["read_only"] and page["count"] == 3
        assert page["next"] is None and page["catalog"] == status["catalog"]
        assert [r["episode"] for r in page["releases"]] == [4, 3, 1]
        for item in page["releases"]:
            assert set(item) == {"id", "revision", "title", "media_kind", "season", "episode", "total_bytes"}
            assert len(item["id"]) == len(item["revision"]) == 32
            assert item["title"] == f"Orbit Survey {item['episode']}"
        assert "private-fixture" not in json.dumps(page)
        assert read(shell, "releases", "???")["count"] == 0
        assert read(shell, "releases", "Unknown")["releases"] == []
        assert "invalid_request" in lab.mon("releases", "--limit", "0", ok=False)
        first = read(shell, "releases", "Orbit", "--limit", "2")
        after = first["next"]
        assert first["releases"] == page["releases"][:2] and after
        assert "stale_cursor" in lab.mon("releases", "Orbit", "--after", after, ok=False)
        assert "stale_cursor" in read(shell, "releases", "Survey", "--after", after, ok=False)
        second = read(shell, "releases", "Orbit", "--after", after)
        assert second["releases"] == page["releases"][2:] and second["next"] is None
        assert not changed(), "a read changed the payload or client state"
    assert before == lab.health(store) and inventory(root) == baseline
    print("PASS  Matching readiness and signed catalog views, stable pages, no observed payload writes", flush=True)

    lab.stop("storage")
    assert read(shell, "readiness")["storage"] == {"state": "offline"}
    assert lab.mon("releases", "Orbit") == page
    # Pause a probe after authentication. A withdrawn grant must not get
    # a view even though the broker outage alone would allow a local read.
    revoke_during_probe(store, admin, limited_id, lambda: read(restricted, "readiness", ok=False))
    lab.storage("other", lab.directory("other-pool"), endpoint=store)
    assert "storage_pool_changed" in read(shell, "readiness", ok=False)
    assert "storage_pool_changed" in lab.mon("releases", ok=False)
    lab.stop("other")
    lab.storage("storage", root)
    assert read(shell, "readiness")["storage"]["writes_allowed"] is False
    lab.stop("owner")

    # Change just the owner. Both installations still point at the same
    # socket, and the new owner serves the same signed records and pool.
    alternate = lab.directory("alternate")
    alternate_shell = base / "alternate-shell"
    start(False, owner_profile=alternate)
    lab.stop("owner")
    seed(alternate / "swarm_catalog.db", manifests)
    start(owner_profile=alternate)
    assert rpc(admin, "readers")["readers"] == []
    pair(lab, admin, alternate_shell, catalog=True)
    with changes(root, original, shell, mon, alternate_shell) as changed:
        assert "reader_denied" in read(shell, "readiness", ok=False)
        assert "reader_denied" in lab.mon("releases", "Orbit", ok=False)
        assert "stale_cursor" in read(alternate_shell, "releases", "Orbit", "--after", after, ok=False)
        other_page = read(alternate_shell, "releases", "Orbit")
        assert other_page["count"] == len(other_page["releases"]) == page["count"]
        for old, new in zip(page["releases"], other_page["releases"]):
            assert old["id"] != new["id"] and old["revision"] != new["revision"]
            assert dict(new, id=old["id"], revision=old["revision"]) == old
        assert not changed(), "switching profiles modified payload or reader state"
    lab.stop("owner")

    start(False)
    assert not reader.exists()
    assert "owner_unavailable" in read(shell, "readiness", ok=False)
    assert "owner_unavailable" in lab.mon("releases", ok=False)
    assert limited_mon_id in {r["id"] for r in rpc(admin, "readers")["readers"]}
    rpc(admin, "revoke_reader", id=limited_mon_id)
    lab.stop("owner")
    start()
    assert "stale_cursor" in read(shell, "releases", "Orbit", "--after", after, ok=False)
    assert read(shell, "releases") == page == lab.mon("releases")
    assert "reader_denied" in read(alternate_shell, "readiness", ok=False)
    print("PASS  Replacing the owner on the same socket and pool isolated grants, cursors and IDs", flush=True)
    for _ in range(2):
        assert rpc(admin, "revoke_reader", id=mon_id)["revoked"] == mon_id
    assert "reader_denied" in lab.mon("readiness", ok=False)
    lab.stop("owner", crash=True)
    start()
    assert "reader_denied" in lab.mon("releases", ok=False)
    assert read(shell, "releases") == page
    assert {r["id"] for r in rpc(admin, "readers")["readers"]} == {shell_id}
    lab.stop("owner")
    with closing(sqlite3.connect(f"file:{catalog}?mode=rw", uri=True)) as db, db:
        db.execute("UPDATE catalog_releases SET title='unsigned replacement' WHERE log_seq=1")
    start()
    assert "catalog_unavailable" in read(shell, "releases", ok=False)
    assert inventory(root) == baseline
    assert not (lab.data / "swarm-data").exists(), "Monarr created a second private profile"
    print("PASS  Offline broker, changed pool, stale generation, durable revocation and altered metadata", flush=True)
    return dict(active=page["count"], first_page=len(first["releases"]), second_page=len(second["releases"]))


def verify_previous(lab):
    """Upgrade a v1 profile and retain both previous clients' original read grants."""
    base = lab.base
    profile = lab.directory("profile")
    admin, reader, follows = base / "admin", base / "read", base / "follows"
    shell, mon = base / "standalone", base / "monarr"
    args = ["--socket", admin, "serve", "--profile", profile, "--read-socket", reader]
    env = {"MONARR_MYCELIUM_READ_SOCKET": str(reader), "MONARR_MYCELIUM_READER": str(mon)}

    def start(previous=False):
        daemon = "previous_myceliumd" if previous else "myceliumd"
        sockets = [] if previous else ["--follow-socket", follows]
        lab.start("owner", daemon, args + sockets, lambda: rpc(admin, "status"))

    def views(prefix):
        def cli(*action):
            return lab.cli(prefix + "monarr", "--config", lab.config, "ecosystem", *action)

        lab.start("mon", prefix + "monarr", ["--config", lab.config, "serve"], lambda: cli("status"), env)
        results = []
        for action in (["readiness"], ["releases", "Orbit"]):
            direct = lab.cli(prefix + "mycelium", "--state", shell, "--socket", reader, *action)
            assert direct == cli(*action)
            results.append(direct)
        assert results[1]["count"] == 3
        lab.stop("mon")
        return results

    start(previous=True)
    lab.stop("owner")
    seed(profile / "swarm_catalog.db", lab.cli("mycelium_reader_fixture"))
    start(previous=True)
    # Use the old administrative client on its own socket. Only the public
    # signed reader exchange needs to work across versions.
    pair(lab, admin, shell, catalog=True, owner="previous_myceliumd")
    pair(lab, admin, mon, "monarr", catalog=True, owner="previous_myceliumd")
    original = views("")
    lab.stop("owner")
    start()
    assert original == views("previous_")
    lab.stop("owner")
    start(previous=True)
    assert original == views("previous_")
    lab.stop("owner")
    start()
    directory = base / "operator"
    key = lab.cli("mycelium", "--state", directory, "init-operator")["operator"]
    pair(lab, admin, base / "new-reader", catalog=True, operator=(directory, key))
    lab.stop("owner")
    assert "unsupported binding journal" in lab.cli("previous_myceliumd", *args, ok=False)
    start()
    assert original == views("previous_") == views("")
    readers = rpc(admin, "readers")["readers"]
    assert len(readers) == 3
    print("PASS  Both v1 client generations, owner upgrade and refusal of an unsafe downgrade", flush=True)
    return dict(grants_after_upgrade=len(readers))


def source():
    # Pin these files explicitly, including untracked files in a working tree.
    drivers = ("verify_mycelium_m1.py", "mycelium_m1_fixture.py", "mycelium_m1_follows.py",
               "mycelium_m1_web.py", "mycelium_m1_embedded.py")
    info = revision() if (REPO / ".git").exists() else {}
    info["m1_sha256"] = fingerprint({name: REPO / "scripts" / name for name in drivers})
    return info


def compare(bin_dir=None, previous_bin_dir=None, web=False, embedded=False):
    """Record only exact synthetic counters, never a service reply or exception text."""
    if not __debug__:
        raise RuntimeError("Run without -O so assertions are enabled")
    jobs = {
        "readers": (verify, dict(active=3, first_page=2, second_page=1)),
        "follows": (verify_follows, dict(retries=3, events=2, last_sequence=2, remaining=0)),
    }
    if web or embedded:
        jobs["web"] = (verify_web, dict(active=3, first_page=1, second_page=2, remaining_grants=1))
    if embedded:
        jobs["embedded"] = (verify_embedded, dict(cli_reads=8, web_reads=7, rejected_approvals=4))
    if previous_bin_dir:
        jobs["previous"] = (verify_previous, dict(grants_after_upgrade=3))
    cases = {key: {"status": "skipped"} for key in jobs}
    report = dict(format=1, suite="m1", synthetic=True, production_qualified=False,
                  prebuilt=bool(bin_dir), started_utc=int(time.time()), ok=False, cases=cases,
                  platform=dict(system=platform.system(), release=platform.release(), arch=platform.machine()))
    stage = "build"
    try:
        report["source"] = source()
        if bin_dir:
            base = bin_dir.resolve()
            programs = {name: base / name for name in PROGRAMS}
            programs["mycelium_reader_fixture"] = base / "examples" / "mycelium_reader_fixture"
        else:
            report["private_transport"] = check_private_transport()
            programs, report["rust"] = build(web or embedded, embedded)
        if previous_bin_dir:
            previous = previous_bin_dir.resolve()
            for name in ("mycelium", "myceliumd", "monarr"):
                programs["previous_" + name] = previous / name
        report["executable_sha256"] = fingerprint(executable_files(programs))
        for stage, (check, expected) in jobs.items():
            start = time.monotonic_ns()
            result = run_case(programs.__getitem__, check)
            observed = confirmed(result, **expected)
            assert fingerprint(executable_files(programs)) == report["executable_sha256"]
            cases[stage] = dict(status="passed", elapsed_ns=time.monotonic_ns() - start, observed=observed)
        stage = "completion"
        assert source() == report["source"] and all(case["status"] == "passed" for case in cases.values())
        report["ok"] = True
    except Exception as exc:
        if stage in cases:
            cases[stage] = {"status": "failed"}
        report["failed_stage"] = stage
        loc = traceback.extract_tb(exc.__traceback__)[-1]
        print(f"M1 failed at {stage} ({type(exc).__name__}, {Path(loc.filename).name} line {loc.lineno})",
              file=sys.stderr)
    return report


def main():
    if not __debug__:
        raise SystemExit("Run without -O so assertions are enabled")
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, help="Use prebuilt executables and skip build and Rust checks")
    parser.add_argument("--previous-bin-dir", type=Path, help="Also exercise a trusted reader-only v1 build")
    parser.add_argument("--web", action="store_true", help="Include loopback Web sessions with a dedicated reader")
    parser.add_argument("--embedded", action="store_true",
                        help="Include --web and a separate embedded Monarr profile with policy confirmations")
    parser.add_argument("--report", type=Path, help="Write a redacted summary to a new private JSON file")
    args = parser.parse_args()
    if args.report and os.path.lexists(args.report):
        parser.error("Choose a new report path for each run")
    # Keep the embedded-owner test off any configured services or live listener.
    for name in list(os.environ):
        if name.startswith("MONARR_"):
            del os.environ[name]
    os.environ["MONARR_SWARM_LISTEN_ADDR"] = "127.0.0.1:0"
    report = compare(args.bin_dir, args.previous_bin_dir, args.web, args.embedded)
    if args.report:
        write_report(args.report, report)
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
