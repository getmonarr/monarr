"""M0 observations at the filesystem, tracker and peer edges of a disposable lab."""
from contextlib import ExitStack
import hashlib
import os
import re
import stat
import time

from audit_mycelium_pool import audit
from mycelium_service_pool import _Route
from mycelium_timer_seeds import _observe
from verify_mycelium_season_pack import metainfo, write_meta
from verify_mycelium_standalone import BLOCK, MARKER, bencode, changes, rpc
from verify_mycelium_storage_startup import eventually

JOBS = ("a", "b")
SIZE = 3 * BLOCK + 37
PIECES = (SIZE + BLOCK - 1) // BLOCK
ROUNDS = 3


class MissingObservation(RuntimeError):
    """The observer cannot establish the expected result."""


def require(condition, reason):
    if not condition:
        raise MissingObservation(reason)


class PrivateField(ValueError):
    """Never include the field name or its value in a diagnostic."""


def check_announce(headers, fields):
    """Closed schema for these two synthetic, seed-only HTTP origins."""
    required = {"info_hash", "peer_id", "port", "uploaded", "downloaded", "left", "corrupt",
                "compact", "no_peer_id", "numwant", "key"}
    allowed_headers = {"accept", "host", "user-agent", "accept-encoding", "connection"}
    lower = {k.lower(): v for k, v in headers.items()}
    if set(fields) - required - {"event"} or set(lower) - allowed_headers:
        raise PrivateField("Unexpected tracker field")
    require(required <= set(fields) and {"host", "user-agent", "accept"} <= set(lower)
            and len(headers) == len(lower) and not getattr(headers, "defects", ()),
            "Incomplete or repeated tracker fields")
    # MonarrBT derives the peer prefix and User-Agent from the same package version.
    version = re.fullmatch(r"Monarr/([0-9])\.([0-9])\.([0-9]{1,2})", lower["user-agent"])
    if not version:
        raise PrivateField("Unexpected tracker value")
    prefix = f"-MN{version[1]}{version[2]}{version[3].zfill(2)}-".encode("ascii")
    event = fields.get("event")
    # _Route separately checks the exact per-job hash, peer, port, sequence and counters.
    if not (re.fullmatch(r"127\.0\.0\.1:\d{1,5}", lower["host"])
            and lower["accept"] == "*/*" and lower.get("accept-encoding", "gzip") == "gzip"
            and lower.get("connection", "close").lower() == "close"
            and re.fullmatch(prefix + rb"[0-9A-Za-z]{12}", fields["peer_id"])
            and len(fields["info_hash"]) == 20 and re.fullmatch(rb"[0-9A-F]{8}", fields["key"])
            and fields["uploaded"].isdigit() and re.fullmatch(rb"[1-9][0-9]{3,4}", fields["port"])
            and 1024 <= int(fields["port"]) <= 65535
            and fields["downloaded"] == fields["left"] == fields["corrupt"] == b"0"
            and fields["compact"] == fields["no_peer_id"] == b"1"
            and fields["numwant"] == (b"0" if event == b"stopped" else b"50")
            and event in (None, b"started", b"stopped")):
        raise PrivateField("Unexpected tracker value")


def check_distinct_routes(first, second):
    require(first.origin != second.origin and first.peer_id != second.peer_id and first.port != second.port,
            "Tracker jobs must have independent origins, peer identities and listeners")


class AnnounceTrace:
    def __init__(self):
        self.events = []
        self.detected = False

    def observe(self, headers, fields):
        check_announce(headers, fields)
        if not self.events:
            # Mutate a copy in memory. The actual request must be clean.
            try:
                check_announce(headers, dict(fields, local_profile=b"synthetic-private-value"))
            except PrivateField:
                self.detected = True
        self.events.append((fields.get("event", b""), int(fields["uploaded"])))

    def finish(self, events):
        require(self.detected, "Private field control missed")
        require(self.events == events and len(events) >= 3 and events[0] == (b"started", 0)
                and events[-1][0] == b"stopped" and all(not e for e, _ in events[1:-1]),
                "Missing tracker observation")
        return len(self.events)


def transient_copy(root):
    """Check that the event watch can see a duplicate invisible to both end scans."""
    original = root / "original"
    copy = root / "short-lived"
    original.write_bytes(os.urandom(SIZE))
    before = audit(str(root), None)
    with changes(root, original) as changed:
        require(changed() is False, "Unreliable initial watch")
        copy.write_bytes(original.read_bytes())
        during = audit(str(root), before)
        copy.unlink()
        require(changed() is True, "Transient copy missed")
    after = audit(str(root), before)
    require(before["ok"] and during["duplicate_files"] == 1 and during["physical_files"] == 2
            and not during["ok"] and after["ok"] and after["entries"] == before["entries"],
            "Duplicate control was not a transient physical copy")
    return during["duplicate_files"]


def private_layout(base, directories, sockets, files):
    """Inspect known fixture locations. No enumeration of the operator's home or other mounts."""
    devices = set()
    for paths, kind, mode in [(directories, stat.S_ISDIR, 0o700),
                              (sockets, stat.S_ISSOCK, 0o600), (files, stat.S_ISREG, 0o600)]:
        for path in paths:
            meta = path.lstat()
            require(kind(meta.st_mode) and meta.st_uid == os.geteuid()
                    and stat.S_IMODE(meta.st_mode) == mode, "Unexpected owner, type or mode")
            devices.add(meta.st_dev)
    require(len(devices) == 1 and all(not os.path.ismount(p) for p in directories),
            "Fixture mount changed")
    volume = os.statvfs(base)
    return dict(devices=len(devices), private_directories=len(directories), private_sockets=len(sockets),
                private_files=len(files), block_bytes=volume.f_frsize,
                available_bytes=volume.f_bavail * volume.f_frsize,
                privileged=os.geteuid() == 0, payload_owner_can_write=os.access(files[0], os.W_OK))


def inspect(lab, store, profile, bt, root, media, library):
    """Only status RPCs, stat calls and reads. Keep physical and profile IDs local."""
    broker, myc, jobs, mon = lab.health(store), rpc(profile, "status"), rpc(bt, "status"), lab.mon("status")
    require(broker["pool_id"] and broker["pool_id"] == myc["storage_pool_id"] == jobs["storage_pool_id"]
            and broker["objects"] == 1 and broker["bindings"] == 2 and broker["writers"] == 0
            and broker["allow_writes"] is False, "Unexpected broker inventory")
    require(myc["profile_id"] and myc["local_only"] and myc["ready"] and myc["storage_ready"]
            and myc["storage_writable"] is False and myc["binding_count"] == 0
            and myc["peer_configured"] is False and myc["capmail"]["configured"] is False
            and myc["local_receive_authorized"] is False and myc["local_export_authorized"] is False,
            "Unexpected profile authority")
    require(mon["embedded_swarm"] is False and mon["shared_pool"] and mon["mycelium_ready"]
            and mon["monarrbt_ready"] and mon["storage_ready"] and mon["ready"],
            "Incomplete household inventory")
    for group in ("jobs", "sessions"):
        require(sorted(item["job"] for item in jobs[group]) == list(JOBS), "Missing incumbent")
    require(all(j["state"] == "verified" and j["pinned"] and j["files"] == 1 and j["pieces"] == PIECES
                for j in jobs["jobs"]) and all(s["serving"] and s["authorized_endpoints"] == 1
                for s in jobs["sessions"]) and jobs["network_announces"] and jobs["storage_ready"]
            and all(jobs[k] == [] for k in ("pending_jobs", "detaching_jobs", "waiting_for_storage", "resume_jobs"))
            and jobs["resume_failures"] == {}, "Incumbents not serving")
    # This is the entire launch set for the newly created private fixture.
    require(set(lab.active) == {"store", "profile", "bt", "mon"}
            and all(p.poll() is None for p in lab.active.values()), "Missing service")
    config = lab.config.read_text().split("[modules]\n", 1)[1].split("[storage]", 1)[0].splitlines()
    require(all(f"{key} = false" in config for key in ("swarm", "bt_native", "bt_external")),
            "An additional transfer route is enabled")
    layout = private_layout(lab.base, [lab.base, store.parent, profile.parent, bt.parent, lab.data, root, library],
                            [store, profile, bt, lab.data / "monarr.db.cli.sock"],
                            [media, root / MARKER, lab.config, store.parent / "payload.db",
                             profile.parent / "swarm.db", profile.parent / "swarm_catalog.db",
                             profile.parent / "bindings.db", bt.parent / "jobs.sqlite3", lab.data / "monarr.db"])
    return dict(layout=layout, profiles=1, active_jobs=len(jobs["sessions"]), pending_jobs=len(jobs["pending_jobs"]),
                broker_objects=broker["objects"], broker_bindings=broker["bindings"], broker_writers=broker["writers"],
                broker_allows_writes=broker["allow_writes"], embedded_swarm=mon["embedded_swarm"],
                external_clients_configured=0, host_writer_exclusion_verified=False)


def measure(route):
    """Sequential requests on an already-open peer. Every sample checks the bytes."""
    samples = []
    before = route.uploaded
    started = time.monotonic_ns()
    for _ in range(ROUNDS):
        for index in range(PIECES):
            start = time.monotonic_ns()
            route.read(index)
            samples.append(time.monotonic_ns() - start)
    elapsed = time.monotonic_ns() - started
    total = route.uploaded - before
    require(total == ROUNDS * SIZE and min(samples) > 0, "Incomplete incumbent measurement")
    samples.sort()
    return dict(verified_bytes=total, reads=len(samples), elapsed_ns=elapsed,
                median_ns=(samples[len(samples)//2 - 1] + samples[len(samples)//2]) // 2,
                max_ns=samples[-1], bytes_per_second=total * 1_000_000_000 // elapsed)


def observe_interruption(first, other):
    """The service stopped one seed. Neither observing socket was closed locally."""
    try:
        first.read(1)
    except (BrokenPipeError, ConnectionResetError, EOFError):
        before = other.uploaded
        other.read(1)
        require(other.uploaded - before == BLOCK, "Other reader lost after interruption")
        return True
    raise MissingObservation("Reader interruption missed")


def exercise(lab):
    if not __debug__:
        raise RuntimeError("Run without -O so assertions are enabled")
    duplicate = transient_copy(lab.directory("control"))
    root, state = lab.directory("pool"), lab.directory("bt")
    library, media = lab.directory("pool/library"), root / "seed"
    data = os.urandom(SIZE)
    media.write_bytes(data)
    initial = audit(str(root), None)
    require(initial["ok"] and initial["physical_files"] == 1, "Missing original")
    store = lab.storage("store", root)
    bt = state / "b"
    args = ["serve", "--state", state, "--socket", bt, "--storage", store, "--allow-loopback-fixtures"]
    routes, traces, envelopes, reads, measurements = [], {}, {}, {}, {}
    with ExitStack() as stack, changes(root, library, media, root / MARKER) as changed:
        for number, job in enumerate(JOBS, start=1):
            info, _ = metainfo({number: data})
            traces[job] = AnnounceTrace()
            route = _Route(stack, job, hashlib.sha1(bencode(info)).digest(), False, block_data=data,
                           observe_announce=traces[job].observe)
            args.extend(["--allow-tracker", route.origin])
            envelopes[job] = write_meta(state / (job + ".torrent"), info, route)
            routes.append(route)
            reads[job] = 0
        lab.start("bt", "monarrbt", args, lambda: rpc(bt, "status"))
        objects = []
        for route in routes:
            job = route.job
            added = rpc(bt, "add", job=job, metainfo=envelopes[job], files=[str(media)])
            require(added["verified"] and len(added["objects"]) == 1, "Unverified original")
            objects.extend(added["objects"])
            start = time.monotonic_ns()
            route.seed(stack, bt)
            elapsed = time.monotonic_ns() - start
            require(elapsed > 0 and route.uploaded == BLOCK, "Missing first piece")
            measurements[job] = dict(seed_to_first_piece_ns=elapsed)
        require(len(set(objects)) == 1, "Expected two bindings to one object")
        check_distinct_routes(*routes)
        for route in routes:
            measurements[route.job]["before"] = measure(route)
        with _observe(routes, reads) as fresh:
            fresh()
            profile = lab.myc("profile", store)
            fresh()
            lab.household(store, profile, bt, library)
            fresh()
            observed = inspect(lab, store, profile, bt, root, media, library)
            fresh()
        for route in routes:
            measurements[route.job]["during_service"] = measure(route)
            measurements[route.job]["continuous_reads"] = reads[route.job]
            require(reads[route.job] > 0, "Empty peer observation")
            eventually(lambda: route.events[-1] == (b"", route.uploaded))
        require(changed() is False, "Incumbent namespace or payload changed")
        # Stop exactly one disposable job. An acknowledged RPC alone cannot
        # establish that the observer detected a real reader interruption.
        first, other = routes
        stopped = first.finish(bt)
        interrupted = observe_interruption(first, other)
        for route, result in [(first, stopped), (other, other.finish(bt))]:
            count = traces[route.job].finish(route.events)
            require(count == result["announces"], "Missing announce trace")
            measurements[route.job]["tracker"] = result
        require(rpc(bt, "status")["sessions"] == [] and changed() is False, "Incomplete stop")
    final = audit(str(root), initial)
    require(final["ok"] and final["entries"] == initial["entries"] and final["marker"] is not None
            and final["logical_bytes"] == SIZE and lab.health(store)["writers"] == 0,
            "Physical inventory changed")
    return dict(inventory=observed, peers=measurements, controls=dict(transient_duplicates=duplicate,
                interrupted_reader=interrupted, rejected_private_fields=sum(t.detected for t in traces.values())),
                workload=dict(payload_bytes=SIZE, block_bytes=BLOCK, full_reads_per_window=ROUNDS,
                              concurrent_seeds=len(routes), cache="warm", new_payload_budget_bytes=0,
                              spending_budget_mbp=0), physical_files=final["physical_files"])
