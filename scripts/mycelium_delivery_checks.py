"""Loopback mutual TLS delivery of the two independently signed rescue observations."""

from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import select
import stat
import subprocess
import tempfile


SIDES = ("opening", "closing")


def _role(directory):
    return dict(cwd=directory, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                env=dict(PATH="/usr/bin:/bin", HOME=str(directory), TMPDIR=str(directory)))


def _snapshot(directory):
    """Include the private keys in the immutability check without reading them."""
    snapshot = {}
    for path in (directory, *directory.rglob("*")):
        info = path.lstat()
        assert info.st_uid == os.getuid() and info.st_mode & 0o077 == 0
        assert stat.S_ISDIR(info.st_mode) or (stat.S_ISREG(info.st_mode) and info.st_nlink == 1)
        snapshot[path] = (info.st_ino, info.st_size, info.st_mtime_ns, info.st_mode)
    return snapshot


def _ready(process):
    assert select.select([process.stdout], [], [], 10)[0], "witness delivery failed to start"
    line = process.stdout.readline(512)
    assert line.endswith(b"\n"), "witness did not report readiness"
    value = json.loads(line)
    assert set(value) == {"ready", "listen"} and value["ready"] is True
    address, port = value["listen"].rsplit(":", 1)
    assert address == "127.0.0.1" and 1024 <= int(port) <= 65535
    return value["listen"]


def verify_delivery(daemon, key, states, inputs, seconds, expected, *,
                    private_read, publish, changed_input, canonical, witness_cli):
    """Return only the fetched evidence and aggregate checks. Never ship witness keys or payloads."""
    archive = f"collection-{key}.json"
    assert set(inputs) == {archive, "reward-trust.json", "rewards-policy.json"}
    jobs = json.loads(inputs[archive])
    ids = {side: jobs[side]["payload"]["id"] for side in SIDES}
    assert len(set(ids.values())) == len(states) == 2
    with ExitStack() as stack:
        def private_root():
            return Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="mydel-", dir="/tmp"))).resolve()

        def identity(home):
            folder = home / "identity"
            run = subprocess.run([daemon, "tls-init", "--identity", folder, "--observation-only"], **_role(home), timeout=5)
            assert run.returncode == 0 and not run.stderr
            assert {p.name for p in folder.iterdir()} == {"tls.pk8", "cert.der", "pair.owner"}
            certificate = private_read(folder / "cert.der")
            assert json.loads(run.stdout) == dict(ok=True, certificate="cert.der",
                                                  sha256=hashlib.sha256(certificate).hexdigest())
            return certificate

        client = private_root()
        inbox, routes, wrong = (client / name for name in ("inbox", "routes", "wrong-collector"))
        for directory in (inbox, routes, wrong):
            directory.mkdir(mode=0o700)
        for name, data in inputs.items():
            publish(inbox / name, data)
        trusted = _snapshot(inbox)
        evidence = inbox / f"evidence-{key}"
        client_pin, wrong_pin = identity(routes), identity(wrong)
        endpoints, pins, commands = {}, {}, {}
        snapshots = {side: states[side] / f"snapshot-{ids[side]}.json" for side in SIDES}
        archived = {side: private_read(path) for side, path in snapshots.items()}
        parked = {side: private_root() for side in SIDES}
        tampered = {}
        replay_denials = 0

        def held_before_listen(side):
            before = _snapshot(states[side])
            held = subprocess.run([*commands[side], "1"], **_role(endpoints[side]), timeout=5)
            assert held.returncode == 1 and not held.stdout
            assert held.stderr == b"myceliumd: observation delivery held\n"
            assert _snapshot(states[side]) == before

        def witness_files(state):
            # The fixture rotates entries in the directory. All observations
            # and actual witness files must keep their original inode and mtime.
            files = _snapshot(state)
            del files[state]
            return files

        for side in SIDES:
            state = states[side]
            assert json.loads(private_read(state / f"job-{ids[side]}.json")) == jobs[side]
            home = endpoints[side] = private_root()
            pins[side] = identity(home)
            publish(home / "collector.der", client_pin)
            for directory in (routes, wrong):
                publish(directory / f"{side}.der", pins[side])
            commands[side] = [
                daemon, "serve-observation", "--state", state, "--id", ids[side],
                "--identity", home / "identity", "--collector-cert", home / "collector.der",
                "--listen", "127.0.0.1:0", "--execute", "--wait-seconds",
            ]
            # A corrupt completed report must be held before announcing any listener.
            receipt = state / f"receipt-{ids[side]}.json"
            with changed_input(receipt, private_read(receipt)[:-1]):
                held_before_listen(side)

            # Keep current trust and all credentials valid. Neither the delivery
            # service nor an explicit retry may silently regenerate a lost seal.
            forged = json.loads(archived[side])
            forged["trust"]["revoked"].append("0" * 32)
            forged["seal"]["payload"]["trust_sha256"] = hashlib.sha256(canonical(forged["trust"])).hexdigest()
            tampered[side] = canonical(forged)
            other = "closing" if side == "opening" else "opening"
            before = witness_files(state)
            for replacement in (None, tampered[side], archived[other]):
                with changed_input(snapshots[side], replacement, park=parked[side]):
                    held_before_listen(side)
                    witness_cli(state, "observe-rescue", "--id", ids[side], "--execute", denied=True)
                    replay_denials += 1
                assert witness_files(state) == before
                assert private_read(snapshots[side]) == archived[side]
        assert len({client_pin, wrong_pin, *pins.values()}) == 4
        # The operator has enrolled another endpoint. Both the first delivery
        # and a fresh-process retry must use the sealed trust at observation time.
        offline = ("standing.scap", "epoch.key", "metainfo.torrent", "observer.pk8", "witness.pk8")
        for side, state in states.items():
            path = state / "trust.json"
            live = json.loads(private_read(path))
            assert live["endpoint"] == jobs[side]["payload"]["endpoint"]
            rotated = dict(live, endpoint="127.0.0.1:1")
            stack.enter_context(changed_input(path, canonical(rotated), park=parked[side]))
            for name in offline:
                stack.enter_context(changed_input(state / name, None, park=parked[side]))
            assert all(not (state / name).exists() for name in offline)
        original = {side: witness_files(state) for side, state in states.items()}
        cmd = [daemon, "collect-rescue", "--collector", inbox, "--id", key, "--execute", "--fetch-from"]
        denials = 0

        def collect(directory, *, deny=False, retry=False):
            nonlocal denials
            before = _snapshot(inbox)
            run = subprocess.run([*cmd, directory], **_role(client), timeout=20)
            if deny:
                assert run.returncode == 1 and not run.stdout
                assert run.stderr == b"myceliumd: rescue collection held\n"
                assert _snapshot(inbox) == before
                # Neither witness may consume the delivery on a partial fetch.
                assert not select.select([p.stdout for p in serving.values()], [], [], .1)[0]
                assert all(p.poll() is None for p in serving.values())
                denials += 1
                return
            assert run.returncode == 0 and not run.stderr, "authenticated collection failed"
            reply = dict(ok=True, preview=False, collected=True, replayed=retry, observed_seconds=seconds, fetched=2)
            assert canonical(json.loads(run.stdout)) == canonical(reply)
            after = _snapshot(inbox)
            if retry:
                assert after == before, "delivery replay rewrote evidence"
            assert set(after) == trusted.keys() | {evidence} | {evidence / name for name in expected}
            assert all(after[p] == stamp for p, stamp in trusted.items() if p != inbox)
            assert all(private_read(inbox / name) == data for name, data in inputs.items())
            delivered = {name: private_read(evidence / name) for name in expected}
            assert delivered == expected, "remote evidence differs from local collection"
            return delivered

        for retry in (False, True):
            # Restart only the two servers, preserving both archive and TLS identities.
            with ExitStack() as servers:
                serving = {}
                for side in SIDES:
                    proc = servers.enter_context(subprocess.Popen(
                        [*commands[side], "120"], **_role(endpoints[side]), bufsize=0))
                    servers.callback(lambda p=proc: p.kill() if p.poll() is None else None)
                    serving[side] = proc
                addresses = {side: _ready(p) for side, p in serving.items()}
                assert len(set(addresses.values())) == 2
                mapping = {side: dict(id=ids[side], endpoint=addresses[side]) for side in SIDES}
                route_file = routes / "routes.json"
                if retry:
                    route_file.unlink()
                publish(route_file, canonical(mapping))
                if not retry:
                    publish(wrong / "routes.json", canonical(mapping))
                    collect(wrong, deny=True)
                    # A previously approved collector can be withdrawn while the
                    # listener waits. Even a valid prior handshake may not release it.
                    with changed_input(endpoints["opening"] / "collector.der", None):
                        collect(routes, deny=True)
                    # The valid snapshot was loaded at bind time. Replacing it
                    # while the listener waits must also withhold the evidence.
                    with changed_input(snapshots["closing"], tampered["closing"], park=parked["closing"]):
                        collect(routes, deny=True)
                    # No fallback to a local reply or half-delivered file. This
                    # inbox is only for the two named authenticated connections.
                    extra = inbox / f"receipt-{ids['opening']}.json"
                    publish(extra, b"partial")
                    try:
                        collect(routes, deny=True)
                    finally:
                        extra.unlink()
                    swapped_ids = {side: dict(mapping[side], id=ids[other])
                                   for side, other in zip(SIDES, reversed(SIDES))}
                    with changed_input(route_file, canonical(swapped_ids)):
                        collect(routes, deny=True)
                    # The opening peer is valid. An unrelated closing pin must
                    # leave both reports retrievable and the inbox untouched.
                    with changed_input(routes / "closing.der", wrong_pin):
                        collect(routes, deny=True)
                    with changed_input(routes / "opening.der", pins["closing"]), \
                            changed_input(routes / "closing.der", pins["opening"]):
                        collect(routes, deny=True)
                        # Matching swapped endpoints now authenticate correctly
                        # but request each server's unknown job.
                        swapped = {side: dict(mapping[side], endpoint=addresses[other])
                                   for side, other in zip(SIDES, reversed(SIDES))}
                        with changed_input(route_file, canonical(swapped)):
                            collect(routes, deny=True)
                result = collect(routes, retry=retry)
                for proc in serving.values():
                    stdout, stderr = proc.communicate(timeout=10)
                    assert proc.returncode == 0 and not stderr
                    assert canonical(json.loads(stdout)) == canonical(dict(ok=True, delivered=True))
                assert all(witness_files(states[side]) == original[side] for side in SIDES)
                assert all(private_read(snapshots[side]) == archived[side] for side in SIDES)
        assert denials == 8 and replay_denials == 6
        return result, dict(loopback=True, fetched=2, replay_fetched=2, deliveries=4,
                            exact_replay=True, offline_evidence_matched=True, witness_state_unchanged=True,
                            malformed_reports_held=2, collector_denials=denials, partial_publications=0,
                            signed_trust_snapshots=2, missing_snapshots_held=2, tampered_snapshots_held=2,
                            wrong_job_snapshots_held=2, snapshot_replay_denials=replay_denials,
                            snapshot_changed_while_serving_denied=True, deliveries_after_trust_rotation=4,
                            signing_keys_offline=True,
                            withdrawn_collector_denied=True, mixed_inbox_denied=True, export_signers_created=0)
