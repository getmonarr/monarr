"""Follow one real paired season into the measured reward fixture on loopback."""
from contextlib import ExitStack
from hashlib import sha256
import json
import os
import time

from mycelium_handoff_profiles import _ROLES, _json, _read
from mycelium_handoff_provider import Providers
from mycelium_handoff_renewal import _publish
from mycelium_handoff_service import ServiceProfiles
from mycelium_service_pool import _stage, service_pool
from verify_mycelium_handoff import offer
from verify_mycelium_standalone import Lab, MARKER, changes, inventory, rpc


class _Mail(Providers):
    members = ("receiver", "sender", "recipient")

    def provider_root(self, profiles):
        return profiles.root.parent


class _Members(ServiceProfiles):
    # The wallet provider has always assigned the credited member index zero.
    roles = {role: (member, peer, (1, 0, 2)[i], scope)
             for role, (member, peer, i, scope) in _ROLES.items()}

    def profile_path(self, member):
        if member == "receiver":
            return self.root.parent / "recipient/award-lab/profile"
        return super().profile_path(member)

    def storage_path(self, member):
        if member == "receiver":
            return self.root.parent / "service/store"
        return super().storage_path(member)

    def __init__(self, suite, binary, root, provider, reviewer, issuer):
        self.root, self.suite, self.binary = root, suite, binary
        assert root.resolve(strict=True) == root and not root.stat().st_mode & 0o077
        assert root.stat().st_uid == os.getuid() and root.name == "incoming"
        self.env = dict(HOME=str(root), TMPDIR=str(root), PATH="/usr/bin:/bin",
                        MYCELIUM_SYNTHETIC_LAB="1", MYCELIUM_SERVICE_RECEIVED="1",
                        TOKIO_WORKER_THREADS="2")
        self.active, self.pools, self.grants, self.baselines = {}, {}, {}, {}
        self.history = {role: [] for role in self.roles}
        self.renewal = self.midnight = False
        self.pins = {r: sha256(_read(root / f"{r}-transport/cert.der")).hexdigest() for r in self.roles}
        assert len(set(self.pins.values())) == 4
        # The private signing key stays in the separate issuer's directory.
        # Move only the four fixture policies, one at a time, before the
        # issuer's normal reward enrollment is permitted to proceed.
        for role in self.roles:
            policy = root / f"{role}-authority/policy.json"
            target = reviewer / "policy.json"
            assert not os.path.lexists(target) and _json(policy)["issuer_key"] == issuer
            policy.rename(target)
            try:
                self._issue(role, reviewer)
            finally:
                target.rename(policy)
        self._check_members()
        self.provider = provider
        self.trust = self.profile_path("receiver") / "capmail-trust.json"
        self.original = _json(self.trust)
        provider.start(self)


def _check_files(pool, expected, bindings):
    paths = inventory(pool)
    assert len(set(paths.values())) == len(paths) == len(bindings) == len(expected) == 3
    for binding, (_, _, digest) in zip(bindings, expected):
        path = pool / f"mycelium-{binding['id']}.bin"
        assert path in paths and path.stat().st_nlink == 1
        assert binding["verified"] and binding["bindings"] == 1 and binding["size"] == path.stat().st_size
        with path.open("rb") as stream:
            checksum = sha256()
            for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                checksum.update(chunk)
        assert checksum.hexdigest() == digest == binding["sha256"]
    return paths


def _receive(receiver, offers, pool, expected):
    assert not inventory(pool)
    size = sum(path.stat().st_size for path, _, _ in expected)
    with changes(pool) as changed:
        plan = rpc(receiver, "season", files=offers, execute=False)
        assert plan["preview"] and plan["remaining_bytes"] == size and plan["received_bytes"] == 0
        assert not changed() and not inventory(pool)
    received, steps, prior, complete = 0, 0, {}, []
    while True:
        # A partial may grow. Earlier finished episodes must stay untouched.
        # Between episode starts there must be no directory changes either.
        with changes(pool) as changed, ExitStack() as stack:
            written = stack.enter_context(changes(*complete)) if complete else None
            reply = rpc(receiver, "season", files=offers, execute=True, max_blocks=128)
            if written:
                assert not written()
            if len(inventory(pool)) == len(prior):
                assert not changed()
        assert reply["received_bytes"] > 0
        received += reply["received_bytes"]
        steps += 1
        assert received <= size and reply["remaining_bytes"] == size - received
        paths = inventory(pool)
        assert prior.items() <= paths.items() and len(set(paths.values())) == len(paths) <= 3
        complete = [pool / f"mycelium-{b['id']}.bin" for b in reply["bindings"] if b["verified"]]
        assert all(p in paths for p in complete)
        prior = paths
        if reply["complete"]:
            break
    assert received == size and steps > 1
    bindings = reply["bindings"]
    assert _check_files(pool, expected, bindings) == prior
    marker = (pool / MARKER).read_bytes()
    with changes(pool, *prior) as changed:
        replay = rpc(receiver, "season", files=offers, execute=True)
        assert replay["complete"] and replay["bindings"] == bindings and replay["received_bytes"] == 0
        assert not changed() and inventory(pool) == prior and (pool / MARKER).read_bytes() == marker
    return bindings, dict(bytes=received, replay_bytes=0, physical_files=len(prior), steps=steps)


class ReceivedSeason:
    """Isolate all material in the caller's disposable private workspace."""

    def __init__(self, root, suite, binary, member):
        self.root, self.suite, self.binary, self.member = root, suite, binary, member
        assert member == root / "recipient/award-lab"
        self.incoming = root / "incoming"
        self.incoming.mkdir(mode=0o700)
        self.pool = self.incoming / "pool"
        self.pool.mkdir(mode=0o700)
        self.files, _ = _stage(self.pool, True)
        self.original = inventory(self.pool)
        assert len(self.original) == len(set(self.original.values())) == 3
        self.result = {}

    def prepare(self, stack, proc, state, issuer, library):
        deadline = time.monotonic() + 120
        while not (self.member / "incoming.ready").exists():
            assert proc.poll() is None, "received-season enrollment failed"
            assert time.monotonic() < deadline, "received-season enrollment timed out"
            time.sleep(.05)
        self.publication = {name: sha256(_read(self.member / name)).digest()
                            for name in ("published.torrent", "published.json")}
        service = self.root / "service"
        service.mkdir(mode=0o700)
        middle_pool = service / "pool"
        middle_pool.mkdir(mode=0o700)
        last_pool = self.incoming / "recipient-pool"
        last_pool.mkdir(mode=0o700)
        # Keep the empty legacy seed folder under observation through payment.
        seeds = self.member / "profile/seeds"
        assert not list(seeds.iterdir())
        self.legacy_changed = stack.enter_context(changes(seeds))
        with ExitStack() as live:
            upstream = Lab(self.incoming, self.binary.parent)
            middle = Lab(service, self.binary.parent)
            live.callback(upstream.close)
            live.callback(middle.close)
            provider = _Mail()
            live.callback(provider.close)
            members = _Members(self.suite, self.binary, self.incoming, provider, state / "reviewer", issuer)
            live.callback(members.close)
            self.grant = members.grants["receiver"]
            self.publisher = members.grants["sender"]
            source = upstream.storage("sender-store", self.pool)
            store = middle.storage("store", middle_pool, writable=True)
            a, status = members.start("sender")
            b, _ = members.start("receiver", status["paired_listen"])
            bindings = []
            for path, owner, digest in self.files:
                obj = upstream.cli("monarr-storaged", "--socket", source, "adopt", owner, path)
                assert obj["sha256"] == digest
                bindings.append(rpc(a, "bind", object_id=obj["object_id"], sha256=digest)["binding"])
            self.bindings, first = _receive(b, offer(a, bindings), middle_pool, self.files)
            assert middle.health(store)["writers"] == 0
            self.middle = inventory(middle_pool)
            members.stop("sender", crash=True)
            upstream.stop("sender-store", crash=True)
            members.stop("receiver")
            middle.stop("store")
            assert inventory(self.pool) == self.original
            env, checkpoint = stack.enter_context(service_pool(
                self.root, self.binary.parent, pack=True, checkpointed=True,
                library=library, received=self.bindings))
            assert env["MYCELIUM_SERVICE_PROFILE"] == self.grant["access"]["payload"]["profile_id"]
            assert env["MYCELIUM_SERVICE_POOL"] == members.pools["receiver"]
            checkpoint("before_onward_transfer")
            upstream.storage("recipient-store", last_pool, writable=True)
            relay, status = members.start("relay")
            c, _ = members.start("recipient", status["paired_listen"])
            downstream = offer(relay, self.bindings)
            last, second = _receive(c, downstream, last_pool, self.files)
            assert [r["sha256"] for r in last] == [r["sha256"] for r in self.bindings]
            current = inventory(last_pool)
            marker = (last_pool / MARKER).read_bytes()
            with changes(last_pool, *current) as modified:
                assert rpc(relay, "revoke", id=downstream[1]["id"])["revoked"]
                denied = rpc(c, "season", files=downstream, execute=True, ok=False)
                assert denied["error"] == "peer_refused", denied
                other = rpc(c, "season", files=downstream[:1], execute=True)
                assert other["complete"] and other["bindings"] == last[:1] and other["received_bytes"] == 0
                assert not modified() and inventory(last_pool) == current
                assert (last_pool / MARKER).read_bytes() == marker
            members.stop("recipient")
            members.stop("relay")
            upstream.stop("recipient-store")
            checkpoint("after_onward_transfer")
            assert inventory(middle_pool) == self.middle
            self.result.update(sender_to_helper=first, helper_to_recipient=second,
                               publisher_offline=True, revoked_offer_refused=True,
                               revocation_error=denied["error"], adjacent_episode_still_allowed=True,
                               auth=members.report(), mail=provider.probes)
            _publish(members.trust, members.original)
        return env, checkpoint

    def audit(self, award, access, source, check):
        # Resolve the original claimed member independently of the wallet,
        # then pin it to the verified award and the same physical file.
        assert all(sha256(_read(self.member / name)).digest() == expected
                   for name, expected in self.publication.items())
        before = self.grant["access"]["payload"]
        after = access["access"]["payload"]
        assert before["scopes"] == ["receive", "reward"] and after["scopes"] == ["reward"]
        assert self.grant["membership"] == access["membership"]
        assert all(before[k] == after[k] for k in ("member_id", "member_key", "lease_id", "profile_id"))
        assert self.grant["issuer_key"] == access["issuer_key"]
        assert self.grant["swarm_id"] == access["swarm_id"] == award["grant"]["swarm_id"]
        assert self.publisher["access"]["payload"]["member_id"] != before["member_id"]
        assert award["grant"]["member_id"] == before["member_id"]
        assert award["grant"]["member_key"] == before["member_key"]
        assert award["profile_id"] == before["profile_id"] and award["lease_id"] == before["lease_id"]
        episode = self.bindings[1]
        assert episode["sha256"] == award["grant"]["edition_id"]
        assert episode["pieces_root"] == award["grant"]["pieces_root"]
        assert episode["size"] == award["grant"]["size_bytes"]
        pool = self.root / "service/pool"
        assert source == pool / f"mycelium-{episode['id']}.bin"
        final = inventory(pool)
        assert self.middle.items() <= final.items() and len(set(final.values())) == 3
        assert final[source] == self.middle[source]
        assert inventory(self.pool) == self.original
        assert not self.legacy_changed() and not list((self.member / "profile/seeds").iterdir())
        check("received_episode_settled")
        return dict(self.result, same_member_profile_and_lease_at_acceptance=True,
                    same_episode_at_payment=True, original_helper_inodes_preserved=True,
                    distinct_publisher_and_helper=True, unchanged_publication_at_both_witnesses=True,
                    measured_episode=2, total_episodes=3)

