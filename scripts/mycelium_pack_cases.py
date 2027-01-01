"""BEP 52 and padded hybrid fixtures for the isolated ten-episode rehearsal."""
import hashlib

if __package__:
    from .verify_mycelium_standalone import BLOCK, bencode, changes, inventory, rpc, sha
else:
    from verify_mycelium_standalone import BLOCK, bencode, changes, inventory, rpc, sha


def _tree(leaves):
    layer = leaves + [bytes(32)] * ((1 << (len(leaves) - 1).bit_length()) - len(leaves))
    while len(layer) > 1:
        layer = [hashlib.sha256(a + b).digest() for a, b in zip(layer[::2], layer[1::2])]
    return layer[0]


def _metadata(media, route, *, hybrid, change=None, bad_v1=False):
    # Each BEP 52 piece is one 16 KiB leaf. The hybrid SHA-1 layout also
    # includes virtual padding between episodes, never an on-disk file.
    tree, layers, files, pieces = {}, {}, [], bytearray()
    for n, data in sorted(media.items()):
        if n == change:
            data = data[:-1] + bytes([data[-1] ^ 1])
        name = f"S01E{n:02}.mkv"
        leaves = [hashlib.sha256(data[i:i + BLOCK]).digest() for i in range(0, len(data), BLOCK)]
        root = _tree(leaves)
        tree[name] = {"": {"length": len(data), "pieces root": root}}
        if len(leaves) > 1:
            layers[root] = b"".join(leaves)
        if hybrid:
            files.append({"length": len(data), "path": [name]})
            pad = -len(data) % BLOCK if n != max(media) else 0
            if pad:
                files.append({"length": pad, "path": [".pad", str(n)], "attr": "p"})
            for i in range(0, len(data), BLOCK):
                piece = data[i:i + BLOCK]
                if len(piece) < BLOCK:
                    piece += bytes(pad)
                pieces.extend(hashlib.sha1(piece).digest())
    info = {"private": 1, "piece length": BLOCK, "meta version": 2,
            "file tree": tree, "name": "Survey.S01"}
    if hybrid:
        if bad_v1:
            pieces[-1] ^= 1
        info.update(files=files, pieces=bytes(pieces))
    return bencode({"announce": route.origin + "/announce", "info": info, "piece layers": layers})


def _args(state, command, job):
    return ["season-pack", *command[1:], "--job", job, "--metainfo", state / f"{job}.torrent"]


def _jobs(bt):
    return {row["job"]: row["state"] for row in rpc(bt, "status")["jobs"]}


def check_v2(lab, state, bt, command, media, route):
    """Prove wrong files are found before any member allocation or announcement."""
    member = lab.base / "member"
    before = inventory(member)
    incumbents = {"a": "verified", "b": "verified"}
    assert _jobs(bt) == incumbents
    refused = {}
    with changes(member, member / "library", *before) as touched:
        for kind, changed in [("v2", 10), ("hybrid", 9)]:
            for mismatch in (None, changed):
                job = kind + ("-changed" if mismatch else "")
                args = _args(state, command, job)
                raw = _metadata(media, route, hybrid=kind == "hybrid", change=mismatch)
                with args[-1].open("xb") as stream:
                    stream.write(raw)
                plan = lab.mon(*args)
                assert plan["preview"] and plan["received_bytes"] == 0
                pack = plan["pack"]
                assert pack["format"] == kind and not pack["verified"]
                assert pack["torrent_sha256"] == sha(raw)
                assert pack["compatible"] is (mismatch is None), pack
                assert pack["mismatched_slots"] == ([mismatch] if mismatch else []), pack
                if mismatch:
                    lab.mon(*args, "--execute", "--torrent-sha256", sha(raw), ok=False)
                    refused[kind] = mismatch
                assert _jobs(bt) == incumbents
                assert not route.events and not route.errors
        assert not touched() and inventory(member) == before
    with (state / "hybrid-bad-v1.torrent").open("xb") as stream:
        stream.write(_metadata(media, route, hybrid=True, bad_v1=True))
    return dict(rejected_slots=refused, received_bytes=0, pack_announces=0)


def verify_v2(lab, state, bt, command):
    """Register two more layouts over the verified objects, with no new payload."""
    member = lab.base / "member"
    before = inventory(member)
    jobs = _jobs(bt)
    assert len(before) == 10 and jobs["p"] == "verified"
    with changes(member, member / "library", *before) as touched:
        # Matching roots cannot vouch for an inconsistent hybrid SHA-1 stream.
        bad = _args(state, command, "hybrid-bad-v1")
        preview = lab.mon(*bad)["pack"]
        assert preview["compatible"] and not preview["verified"]
        lab.mon(*bad, "--execute", "--torrent-sha256", preview["torrent_sha256"], ok=False)
        assert _jobs(bt) == jobs
        for kind in ("v2", "hybrid"):
            args = _args(state, command, kind)
            result = lab.mon(*args, "--execute", "--torrent-sha256", sha(args[-1].read_bytes()))
            assert result["complete"] and result["received_bytes"] == 0
            assert result["pack"]["verified"] and result["pack"]["format"] == kind
            assert len(set(row["object_id"] for row in result["bindings"])) == 10
            jobs[kind] = "verified"
            assert _jobs(bt) == jobs
        assert not touched() and inventory(member) == before
    return dict(verified=["v2", "hybrid"], rejected_bad_hybrid_v1=True, received_bytes=0)
