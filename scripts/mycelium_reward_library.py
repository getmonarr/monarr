"""Join the scheduled synthetic reward rehearsal through the recipient's own profile."""

import hashlib
import json
import time

from verify_mycelium_standalone import identity, rpc


class RewardLibrary:
    def __init__(self, member, read_private):
        self.member = member
        self.read = read_private
        self.control = member / "library.socket"
        self.renewed = member / "library.renewed"
        self.elapsed = {}
        self.expected_offer = None
        self.offer_checks = {}

    def prepare(self, lab, store, pool, source, object_id):
        self.lab, self.store = lab, store
        self.target = pool / "Library" / "Episode 2.mkv"
        self.source, self.object_id = source, object_id
        self.physical = identity(source)
        self.pool_id = lab.health(store)["pool_id"]
        with source.open("rb") as stream:
            digest = hashlib.sha256()
            for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                digest.update(chunk)
        self.digest = digest.hexdigest()

    def _status(self):
        status = rpc(self.control, "status")
        assert status["profile_id"] == self.profile and status["storage_pool_id"] == self.pool_id
        assert status["control_local_only"] and status["rescue_responder_configured"]
        assert not any(status[k] for k in ("paired_ready", "local_only", "peer_configured",
                                          "local_receive_authorized", "local_export_authorized"))
        login = status["capmail"]
        assert login["authenticated"] and login["scopes"] == ["reward"]
        return status

    def _monarr(self, online):
        state = self.lab.mon("status")
        assert state["ready"] and not state["embedded_swarm"]
        assert state["storage_ready"] and state["monarrbt_ready"]
        assert state["mycelium_ready"] is online
        assert state["shared_pool"] is (True if online else None)
        tracker = self.lab.mon("jobs")
        assert {j["job"] for j in tracker["jobs"]} == {"A", "B"}
        assert len(tracker["sessions"]) == 2 and all(s["serving"] for s in tracker["sessions"])

    def expect_offer(self, report):
        # Use the independently reconstructed terms from the member CLI. The
        # Monarr responder connects only after both witnesses have finished.
        assert self.expected_offer is None and report["accepted"]
        assert report["offer"]["edition_id"] == self.digest
        self.expected_offer = report

    def _rescue_offers(self, *, renewed):
        if self.expected_offer is None:
            return
        terms = self.expected_offer["offer"]
        key = terms["id"]
        deadline = min(terms["term_end"], terms["valid_until"])
        documents = [self.member / "profile" / f"{name}-{key}.json"
                     for name in ("offer", "acceptance", "commitment")]
        before = [self.read(path) for path in documents]
        empty = dict(ok=True, offers=[], next=None, posted=False, transfer_started=False)
        started = int(time.time())
        try:
            listing = self.lab.mon("rescue-offers")
            finished = int(time.time())
            after = self.lab.mon("rescue-offers", "--after", key)
        except AssertionError:
            # The normal CLI helper includes the failed response in diagnostics.
            raise AssertionError("Monarr could not read the private offer list") from None
        visible = bool(listing["offers"])
        expected = dict(empty, offers=[self.expected_offer]) if visible else empty
        assert json.dumps(listing, sort_keys=True) == json.dumps(expected, sort_keys=True)
        assert json.dumps(after, sort_keys=True) == json.dumps(empty, sort_keys=True)
        assert [self.read(path) for path in documents] == before
        if renewed:
            assert not visible
            self.offer_checks["previous_offer_absent_after_renewal"] = True
        else:
            # A slow machine can reach Monarr after the signed 90-second
            # deadline. Never count that empty response as a positive read.
            assert started < deadline if visible else finished >= deadline
            self.offer_checks.update(monarr_accepted_offer_visible=visible,
                                     monarr_offer_expired_before_read=not visible)

    def _file(self):
        item = self.lab.mon("library", self.file_id)
        assert item["verified"] and item["sha256"] == self.digest
        assert (item["device"], item["inode"]) == self.physical == identity(self.target) == identity(self.source)
        assert self.source.stat().st_nlink == 2 and item["size"] == self.source.stat().st_size

    def _bind(self):
        request = dict(action="bind", object_id=self.object_id, sha256=self.digest)
        envelope = dict(expected_profile=self.profile, expected_pool=self.pool_id,
                        expected_transport=dict(mode="responder"), request=request)
        conflicts = [
            (dict(expected_profile="wrong-profile"), "profile_changed"),
            (dict(expected_pool="wrong-pool"), "storage_pool_changed"),
            (dict(expected_transport=dict(mode="local")), "transport_changed"),
            (dict(expected_transport=dict(mode="paired", isolated=False,
                                          local="a" * 64, peer="b" * 64)), "transport_changed"),
        ]
        for change, code in conflicts:
            held = rpc(self.control, None, ok=False, **dict(envelope, **change))
            assert held["error"] == code
        assert self._status()["binding_count"] == 3 and self.lab.health(self.store)["bindings"] == 9
        result = rpc(self.control, None, **envelope)
        b = result["binding"]
        assert result["reused"] and b["verified"] and b["local_only"]
        assert b["public_key"] == self.profile and b["object_id"] == self.object_id
        assert b["bindings"] == 3 and b["sha256"] == self.digest
        return b

    def _no_transfer(self):
        key = self.binding["id"]
        receive = dict(action="receive", id=key, sha256=self.digest)
        season = dict(action="season", files=[dict(id=key, sha256=self.digest)], execute=True)
        for request in [receive, season]:
            refused = rpc(self.control, None, ok=False, expected_profile=self.profile,
                          expected_pool=self.pool_id, expected_transport=dict(mode="responder"), request=request)
            assert refused["error"] in ("transport_changed", "invalid_request", "scope_denied")
        self.lab.mon("receive", key, "--sha256", self.digest, "--execute", ok=False)
        self.lab.mon("season", "--file", f"{key}:{self.digest}", "--execute", ok=False)
        assert not self._status()["local_receive_authorized"]

    def import_episode(self, previewed, linked):
        start = time.monotonic()
        # The enrollment, signed review and daemon must all name the same
        # profile. Never use an ID advertised by the socket as its own pin.
        config = json.loads(self.read(self.member / "profile" / "capmail.json"))
        self.profile = config["access"]["payload"]["profile_id"]
        assert self.profile == self.read(self.member / "library.profile").decode()
        assert self._status()["binding_count"] == 3 and not self.renewed.exists()
        self.env = dict(MONARR_MYCELIUM_PROFILE_ID=self.profile, MONARR_MYCELIUM_SOCKET=str(self.control),
                        MONARR_STORAGE_SOCKET=str(self.store), MONARR_BT_SOCKET=str(self.lab.base / "bt/b"),
                        MONARR_ECOSYSTEM_LIBRARY=str(self.target.parent))
        self.args = ["--config", self.lab.config, "serve"]
        self.lab.start("mon", "monarr", self.args, lambda: self.lab.mon("status"), self.env)
        self._monarr(True)
        self._rescue_offers(renewed=False)
        self.binding = self._bind()
        self._no_transfer()
        command = ["import", self.binding["id"], "--name", self.target.name,
                   "--kind", "tv", "--title", "Winter Survey"]
        self.command = command
        preview = self.lab.mon(*command)
        assert preview["preview"] and preview["method"] == "hardlink"
        assert not preview["destination_exists"] and not preview["registered"] and not self.target.exists()
        previewed()
        begin = time.monotonic()
        result = self.lab.mon(*command, "--execute")
        self.elapsed["link_ms"] = round(1000 * (time.monotonic() - begin))
        assert result["created"] and result["method"] == "hardlink"
        self.file_id = result["file_id"]
        assert self.file_id == preview["file_id"] and result["sha256"] == self.digest
        linked()
        self._file()
        replay = self.lab.mon(*command, "--execute")
        assert not replay["created"] and replay["file_id"] == self.file_id
        self._offer()
        assert not (self.member / "profile/renewal-active.json").exists(), "import ran past renewal"
        self.elapsed["before_renewal_ms"] = round(1000 * (time.monotonic() - start))

    def _offer(self):
        command = ["offer", self.file_id]
        assert self.lab.mon(*command)["preview"]
        offered = self.lab.mon(*command, "--execute")
        assert offered["reused"] and offered["binding"] == dict(self.binding, bindings=4)

    def verify_renewal(self, wallet, deadline):
        while not self.renewed.exists():
            assert wallet.poll() is None, "recipient stopped during renewal"
            assert time.monotonic() < deadline, "renewal confirmation timed out"
            time.sleep(.05)
        status = self._status()
        assert status["binding_count"] == 3 and status["capmail"]["renewal"]["epoch_revision"] == 1
        self._monarr(True)
        self._rescue_offers(renewed=True)
        self._no_transfer()
        self._file()
        self._offer()
        assert not self.lab.mon(*self.command, "--execute")["created"]
        (self.member / "library.done").touch(exist_ok=False)

    def verify_offline(self):
        self._monarr(False)
        self._file()
        self.lab.mon(*self.command, "--execute", ok=False)
        self.lab.stop("mon", crash=True)
        self.lab.start("mon", "monarr", self.args, lambda: self.lab.mon("status"), self.env)
        self._monarr(False)
        if self.expected_offer is not None:
            self.lab.mon("rescue-offers", ok=False)
            self.offer_checks["monarr_offline_offers_held"] = True
        self._file()
        self.lab.stop("mon")
        return dict(self.elapsed, **self.offer_checks, enrollment_matches_award=True,
                    profile_signed_binding=True, original_binding_reused=True,
                    responder_only=True, wrong_mode_or_identity_held=4, disallowed_transfer_checks=8,
                    imported_before_renewal=True, replays_created=0, repeated_offers_reused=2,
                    registered_after_restart=True, offline_import_held=True)
