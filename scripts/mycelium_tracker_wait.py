"""Loopback tracker recovery for one already verified two-name coexistence pool."""
from contextlib import contextmanager, ExitStack
import threading
import time

from mycelium_timer_seeds import _observe
from verify_mycelium_standalone import rpc
from verify_mycelium_storage_startup import eventually


def exercise_recovery(bt, routes, interrupt, launch, integrated):
    a, b = routes
    armed = threading.Event()
    requests, refusals, read_counts = [], [], []
    identities = {a.peer_id, b.peer_id}

    def reply(event, received):
        # Keep the tracker-side observations through every process restart.
        seen = time.monotonic()
        requests.append((event, received, seen))
        if not event and armed.is_set():
            refusals.append((received, seen))
            armed.clear()
            return 429, {"Retry-After": "8"}, b""

    def status():
        assert not a.errors and not b.errors, "unexpected tracker request"
        return rpc(bt, "status")

    def fresh_id(route):
        assert route.peer_id not in identities
        identities.add(route.peer_id)

    @contextmanager
    def generation(*, initial=False, final=False):
        # Close only this process's peers. The two HTTP servers, listening
        # peer sockets, broker, household and member retain their identities.
        with ExitStack() as live:
            for route in routes:
                route.events.clear()
                route.uploaded = 0
            if initial:
                for route in routes:
                    route.seed(live, bt, resume=True)
                fresh_id(a)
            else:
                launch("monarrbt")
                b.accept(live)
            fresh_id(b)
            reads = {"b": 0}
            with _observe([b], reads) as fresh:
                fresh()
                integrated()
                yield live, fresh
                integrated()
            read_counts.append(reads["b"])
            count = len(b.events)
            eventually(lambda: len(b.events) > count and b.events[-1] == (b"", b.uploaded))
            assert not a.errors and not b.errors
            if final:
                b.finish(bt)
            else:
                interrupt("monarrbt")

    def delay():
        a.read(1)
        # Confirm the current byte count before changing the next response.
        # A request already in flight could still carry the previous count.
        eventually(lambda: a.events[-1] == (b"", a.uploaded))
        armed.set()
        eventually(lambda: "a" in status()["tracker_retry_at"])
        held = status()
        assert held["resume_jobs"] == ["a", "b"] and not held["pending_jobs"]
        rows = {s["job"]: s for s in held["sessions"]}
        assert rows["b"]["serving"] and not rows["a"]["serving"]
        assert rows["a"]["authorized_endpoints"] == 0
        try:
            assert a.reader.read(1) == b""
        except ConnectionResetError:
            pass
        assert not armed.is_set() and a.events[-1] == (b"", a.uploaded)
        deadline = held["tracker_retry_at"]["a"]
        # The private tracker parser enforces a 60-second minimum even for
        # an eight-second HTTP request. Observe that floor on a real clock.
        assert refusals[-1][0] + 60 <= deadline <= time.time() + 61
        return deadline, len(requests)

    def waiting(deadline, count):
        eventually(lambda: status()["resume_failures"].get("a") == "tracker_backoff")
        held = status()
        assert held["tracker_retry_at"] == {"a": deadline}
        assert held["resume_jobs"] == ["a", "b"] and held["pending_jobs"] == ["a"]
        assert [s["job"] for s in held["sessions"] if s["serving"]] == ["b"]
        assert len(requests) == count and not a.events and time.time() < deadline

    def opted_out(count):
        current = status()
        assert current["resume_jobs"] == ["b"] and not current["pending_jobs"]
        assert [s["job"] for s in current["sessions"]] == ["b"] and current["sessions"][0]["serving"]
        assert "a" not in current["resume_failures"] and len(requests) == count and not a.events

    with ExitStack() as test:
        assert a.http_override is None
        test.callback(setattr, a, "http_override", None)
        a.http_override = reply
        with generation(initial=True) as (_, fresh):
            first, count = delay()
            fresh()
        with generation() as (live, fresh):
            waiting(first, count)
            fresh()
            eventually(lambda: len(requests) > count, seconds=75)
            event, received, seen = requests[count]
            waited = seen - refusals[0][1]
            assert event == b"started" and received >= first and waited >= 60
            a.accept(live)
            fresh_id(a)
            fresh()
            assert not status()["tracker_retry_at"]
            second, count = delay()
            fresh()
        with generation() as (_, fresh):
            waiting(second, count)
            stopped = rpc(bt, "unseed", job="a")
            assert stopped["cancelled_pending"] and stopped["resume_revoked"] and stopped["stopped"]
            eventually(lambda: not status()["pending_jobs"])
            opted_out(count)
            fresh()
        with generation() as (_, fresh):
            opted_out(count)
            assert status()["tracker_retry_at"] == {"a": second}
            denied = rpc(bt, "seed", ok=False, job="a", tracker=a.origin,
                         listen="127.0.0.1:0", resume_on_restart=True)
            assert denied["error"] == "tracker_backoff"
            opted_out(count)
            fresh()
            eventually(lambda: time.time() > second + 1 and
                       time.monotonic() - refusals[1][1] > 61, seconds=75)
            fresh()
            opted_out(count)
            assert not status()["tracker_retry_at"]
        with generation(final=True) as (_, fresh):
            fresh()
            opted_out(count)
        end = status()
        assert not end["sessions"] and not end["resume_jobs"] and not end["network_announces"]
        assert len(requests) == count and len(refusals) == 2
        integrated()
    return dict(periodic_http_429=len(refusals), requested_seconds=8, minimum_wait_seconds=60,
                seconds_to_first_retry=round(waited, 3),
                seconds_after_saved_deadline=round(received - first, 3),
                forced_restarts=4, early_announces=0, automatic_recovery=True,
                new_peer_identity=True, opt_out_persisted=True, announces_after_opt_out=0,
                second_seed_verified_reads_by_process=read_counts,
                original_inode_and_library_alias_preserved=True)
