"""One-time, operator-directed qBittorrent tag projection through Monarr.

Inputs are a registered immutable Monarr backup, the separately validated
proofs keyed by library path, an unpaged Monarr transfer list, and the current
operator's inspect(hash), instance() and batch(body) callbacks. Preserve the
plan and journal privately. This never adopts a transfer or writes a managed
receipt. The optional loopback adapter only reads inventory. All dry runs
and bounded, add-only edits go through Monarr.
"""

from collections import Counter, defaultdict
from datetime import datetime
import fcntl
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import stat
import time

TAG = "✓ Monarr Verified"
HASH = re.compile(r"[0-9a-f]{40}(?:[0-9a-f]{24})?")
VIDEO = set("mkv mp4 avi m4v mov wmv ts m2ts webm flv mpg mpeg iso".split())
# Do not silently treat an unknown extension as a harmless companion.
SIDECARS = set(("nfo txt srt sub idx ass ssa vtt sup smi scc sfv md5 sha1 sha256 "
                "jpg jpeg webp png gif bmp xml json url log cue par2 ds_store").split())
STAMPS = ("dev", "ino", "size", "ctime_ns", "mtime_ns")


class Hold(ValueError):
    """The operator must resolve a discrepancy before any edit."""


def require(value, reason):
    if not value:
        raise Hold(reason)


def digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True, allow_nan=False,
                                     separators=(",", ":")).encode()).hexdigest()


def canonical(raw):
    require(isinstance(raw, str) and raw.startswith("/") and not raw.startswith("//")
            and "\\" not in raw and "\0" not in raw and ".." not in raw.split("/"),
            "unsafe_path")
    path = Path(raw)
    require(path != Path("/") and path.resolve(strict=True) == path, "unsafe_path")
    return path


def stamp(path):
    # An open descriptor and the named entry must still name the same file.
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    try:
        a = os.fstat(fd)
        b = path.lstat()
        require(stat.S_ISREG(a.st_mode) and stat.S_ISREG(b.st_mode), "not_regular")
        def fields(s):
            return s.st_dev, s.st_ino, s.st_size, s.st_ctime_ns, s.st_mtime_ns
        require(fields(a) == fields(b), "file_changed")
        return fields(a)
    finally:
        os.close(fd)


def client(instance):
    cfg = instance() if callable(instance) else instance
    require(cfg["reachable"] is True and cfg["freshness"]["state"] == "fresh"
            and cfg["freshness"]["consecutive_failures"] == 0, "client_stale")
    require(cfg["instance_id"] and cfg["read_only"] is False
            and cfg["path_mappings"] == [], "unsupported_client_scope")
    return cfg


def route(cfg):
    return digest([cfg[k] for k in ("instance_id", "url", "mode", "read_only",
                                    "allowed_write_categories", "path_mappings")])


def expression(tags):
    require(isinstance(tags, list) and all(isinstance(t, str) and t.strip() == t
            and t and "," not in t for t in tags), "unknown_tags")
    require(len(tags) == len({t.casefold() for t in tags})
            and all(t.casefold() != TAG.casefold() or t == TAG for t in tags),
            "ambiguous_tag")
    return sorted(t for t in tags if t != TAG)


def _inventory(endpoint, h=None):
    """Direct loopback GET only. No redirects, cookies, proxies or credentials."""
    if endpoint == "version" and h is None:
        path = "app/version"
    else:
        require(endpoint in ("info", "files") and isinstance(h, str) and HASH.fullmatch(h),
                "invalid_inventory_request")
        key = "hashes" if endpoint == "info" else "hash"
        path = f"torrents/{endpoint}?{key}={h}"
    conn = http.client.HTTPConnection("127.0.0.1", 8085, timeout=8)
    try:
        conn.request("GET", "/api/v2/" + path)
        with conn.getresponse() as r:
            require(r.status == 200, "inventory_unavailable")
            limit = 16 * 1024 * 1024 if endpoint == "files" else 1024 * 1024
            data = r.read(limit + 1)
            require(0 < len(data) <= limit, "invalid_inventory_length")
        return data.strip() if endpoint == "version" else json.loads(data)
    finally:
        conn.close()


def _files(rows, root):
    priority = {0: "do_not_download", 1: "normal", 6: "high", 7: "maximal"}
    require(isinstance(rows, list) and rows, "missing_files")
    for row in rows:
        name = row["name"]
        require(isinstance(name, str) and "\\" not in name and "\0" not in name
                and all(c not in ("", ".", "..") for c in name.split("/")), "invalid_slot_path")
        index, size, progress, p = (row[k] for k in ("index", "size", "progress", "priority"))
        require(type(index) is int and index >= 0 and type(size) is int and size >= 0
                and type(progress) in (float, int) and 0 <= progress <= 1
                and type(p) is int and p in priority, "invalid_file_fields")
        yield dict(path=str(root / name), index=index, size_bytes=size, progress=progress,
                   verified_bytes=size if progress == 1 else 0, priority=priority[p])


def readonly_inspect(instance, transfers):
    """Hydrate approved Monarr rows without fetching peers, trackers or properties.

    Supply the same full Monarr listing to this function and preview. Build a
    new inspector from a fresh listing for each apply invocation. A client
    response can never introduce a new target or supply a verification flag.
    """
    cfg = client(instance)
    require(cfg["instance_id"] == "qbittorrent"
            and cfg["url"] in ("http://127.0.0.1:8085", "http://127.0.0.1:8085/"),
            "wrong_loopback_client")
    require(_inventory("version") in (b"v5.2.3", b"5.2.3"), "wrong_client_version")
    allowed = {}
    for t in transfers:
        h = t["info_hash"]
        require(t["backend"] == "qbittorrent" and t["instance_id"] == cfg["instance_id"]
                and t["id"] == h and HASH.fullmatch(h) and h not in allowed, "wrong_client")
        allowed[h] = dict(t, tags=list(t["tags"]))

    def inspect(h):
        require(h in allowed, "not_in_monarr")
        t = allowed[h]
        results = _inventory("info", h)
        require(isinstance(results, list) and len(results) == 1, "ambiguous_client_row")
        raw = results[0]
        at = datetime.fromisoformat(t["added_at"].replace("Z", "+00:00"))
        require(raw["hash"].lower() == h and (raw.get("infohash_v2") or None) == t.get("info_hash_v2")
                and (not raw.get("infohash_v1") or raw["infohash_v1"].lower() == h)
                and type(raw["added_on"]) is int and raw["added_on"] > 0 and at.tzinfo
                and raw["added_on"] == at.timestamp()
                and (raw["category"] or None) == t["category"]
                and raw["save_path"] == t["save_path"] and raw["name"] == t["name"]
                and (raw["content_path"] or None) == t["content_path"], "client_identity_changed")
        require(type(raw["size"]) is int and raw["size"] == t["total_bytes"] > 0
                and type(raw["progress"]) in (int, float) and raw["progress"] == t["progress"] == 1
                and type(raw["amount_left"]) is int and raw["amount_left"] == t["amount_left"] == 0
                and raw.get("has_metadata") is not False and t["has_metadata"] is not False,
                "client_progress_changed")
        tags = [s.strip() for s in raw["tags"].split(",") if s.strip()]
        require(expression(tags) == expression(t["tags"]), "client_tags_changed")
        detail = dict(t, client_state=raw["state"], tags=tags)
        # Never manufacture a positive Monarr-managed status from client data.
        detail.pop("monarr_verified", None)
        detail["files"] = list(_files(_inventory("files", h), Path(t["save_path"])))
        require(sum(f["size_bytes"] for f in detail["files"]
                    if f["priority"] != "do_not_download") == raw["size"]
                and sum(f["size_bytes"] for f in detail["files"]) == raw["total_size"],
                "client_size_changed")
        return {"info": detail}

    return inspect


class Scope:
    def __init__(self, db, proofs, cfg, roots, pilot):
        self.db, self.proofs, self.cfg, self.pilot = db, proofs, cfg, pilot
        self.roots = tuple(Path(r) for r in roots)
        require(self.roots and all(p.is_absolute() and p != Path("/") and ".." not in p.parts
                                   for p in self.roots), "invalid_roots")
        self.reserved = (Path(pilot["root"]), Path(pilot["save_path"]))
        self.index = defaultdict(list)
        self.by_mid = {}
        for path, proof in proofs.items():
            self.index[proof["dev"], proof["ino"]].append(path)
            require(proof["mid"] not in self.by_mid, "duplicate_proof")
            self.by_mid[proof["mid"]] = path
        self.held = {h.lower() for h, in db.execute("""
            SELECT b.info_hash FROM transfer_bindings b JOIN transfer_resolution_holds r
                ON r.source='binding' AND r.row_key=b.id
            UNION SELECT substr(row_key,1,instr(row_key,':')-1)
                FROM transfer_resolution_holds WHERE source='slot'
            UNION SELECT v.info_hash FROM torrent_attempts_v41 v JOIN transfer_resolution_holds r
                ON r.source='attempt' AND r.row_key=v.job_id
            UNION SELECT row_key FROM transfer_resolution_holds WHERE source='snapshot'""")}
        self.blocked = {h.lower() for h, in db.execute("""
            SELECT info_hash FROM transfer_bindings WHERE blocklisted=1
            UNION SELECT info_hash FROM grab_history WHERE outcome='blocklisted'
            UNION SELECT info_hash FROM blocklist_entries
            UNION SELECT info_hash FROM release_blocklist WHERE active=1""") if h}
        self.titles = {s for s, in db.execute("""
            SELECT source_title FROM blocklist_entries UNION
            SELECT release_title FROM transfer_bindings WHERE blocklisted=1""") if s}
        self.busy = {h.lower() for h, in db.execute("""
            SELECT info_hash FROM release_reservations WHERE ended_at IS NULL AND state!='accepted'
            UNION SELECT failed_info_hash FROM torrent_repair_intents WHERE state='pending'
            UNION SELECT candidate_info_hash FROM crossseed_records
            UNION SELECT source_info_hash FROM crossseed_records""") if h}
        self.slots = defaultdict(dict)
        for row in db.execute("""SELECT lower(info_hash),file_index,media_file_id,binding_id,
                catalog_item_id,dev,ino,size_bytes,relative_path,imported_at
                FROM transfer_file_bindings"""):
            h, i, *slot = row
            if i in self.slots[h]:
                self.held.add(h)
            self.slots[h][i] = slot

    def check_row(self, t):
        h = t["info_hash"]
        require(HASH.fullmatch(h) and t["id"] == h and t["backend"] == "qbittorrent"
                and t["instance_id"] == self.cfg["instance_id"], "wrong_client")
        require(h not in self.held, "resolution_hold")
        require(h not in self.busy, "related_operation")
        require(h not in self.blocked and t["name"].strip() not in self.titles, "blocklist")
        require(self.pilot["category"].casefold() not in {
            c.strip().casefold() for c in re.split(r"[\r\n/\\]", t["category"] or "")
        }, "reserved_pilot")
        categories = self.cfg["allowed_write_categories"]
        require(not categories or (t["category"] or "").casefold() in
                {c.casefold() for c in categories if c}, "outside_categories")
        root = canonical(t["save_path"])
        require(all(not (r.is_relative_to(root) or root.is_relative_to(r))
                    for r in self.reserved), "reserved_pilot")
        require(any(root.is_relative_to(r) for r in self.roots), "outside_roots")
        require(t["state"] in ("seeding", "completed", "paused")
                or t["client_state"] == "queuedUP", "not_complete")
        require(t["client_state"] in ("stalledUP", "uploading", "forcedUP", "pausedUP",
                                      "stoppedUP", "queuedUP")
                and t["progress"] == 1 and t["amount_left"] in (0, None)
                and t["has_metadata"] is not False and t["total_bytes"] > 0, "not_complete")
        require(t["added_at"], "missing_generation")
        expression(t["tags"])
        return root

    def ownership(self, t):
        h = t["info_hash"]
        markers = [x for x in t["tags"] if x.casefold().startswith("monarr-")]
        require(not self.db.execute("SELECT 1 FROM kv_settings WHERE key IN (?,?)",
                    ("bt.crossseed.v1."+h, "bt.handoff.v1."+h)).fetchone(), "related_operation")
        jobs = self.db.execute("""SELECT job_id,driver,instance_id,category,remote_id,
                    generation,ended_at,submission_state,v2_hash FROM torrent_attempts
                    WHERE info_hash=? COLLATE NOCASE""", (h,)).fetchall()
        bindings = self.db.execute("""SELECT id,attempt_id,catalog_item_id,state,
                    blocklisted,hnr_protected,release_title FROM transfer_bindings
                    WHERE info_hash=? COLLATE NOCASE""", (h,)).fetchall()
        if not jobs:
            require(not markers, "unresolved_marker")
        if not bindings:
            require(not jobs and not self.slots.get(h), "unresolved_owner")
            return None
        require(len(bindings) == 1, "multiple_bindings")
        bid, aid, owner, state, blocked, protected, title = bindings[0]
        require(bid and owner != self.pilot["item_id"] and state in ("seeding", "imported")
                and not blocked and not protected and title.strip() not in self.titles
                and self.slots.get(h), "protected_binding")
        if jobs:
            require(len(jobs) == 1, "ambiguous_job")
            job, driver, instance, category, remote, gen, end, status, v2 = jobs[0]
            require(job == bid == aid and driver == t["backend"] and instance == t["instance_id"]
                    and (category or "") == (t["category"] or "") and remote == t["id"]
                    and gen == 1 and end is None and status == "accepted"
                    and (not v2 or v2 == t.get("info_hash_v2"))
                    and markers == ["monarr-" + job] and t.get("monarr_verified") is True,
                    "owner_changed")
        else:
            require(not aid and state == "seeding", "unresolved_owner")
        return bid, owner

    def physical(self, path, f, paths):
        observed = stamp(path)
        require(observed[2] == f["size_bytes"], "size_changed")
        matches = self.index.get(observed[:2], ())
        require(matches, "missing_proof")
        require(len({self.proofs[p]["sha256"] for p in matches}) == 1, "conflicting_proofs")
        for name in matches:
            proof = self.proofs[name]
            expected = tuple(proof[k] for k in STAMPS)
            require(expected == observed and min(expected) > 0 and expected[3] % 10**9
                    and re.fullmatch("[a-f0-9]{64}", proof["sha256"])
                    and proof["sha256"] != "0"*64, "stale_proof")
            library = canonical(name)
            require(proof["kind"] in ("movie", "tv") and proof["owner"] != self.pilot["item_id"]
                    and library.is_relative_to(canonical(proof["root"]))
                    and stamp(library) == observed, "library_changed")
            rows = self.db.execute("""SELECT f.id,f.catalog_item_id,c.kind,c.root_path,
                        f.dev,f.ino,f.size_bytes,r.sha256,r.stat_token
                        FROM media_files f JOIN catalog_items c ON c.id=f.catalog_item_id
                        LEFT JOIN media_file_revisions r ON r.media_file_id=f.id
                        WHERE f.path=? AND f.superseded=0""", (name,)).fetchall()
            require(len(rows) == 1 and tuple(rows[0][:7]) ==
                    (proof["mid"], proof["owner"], proof["kind"], proof["root"], *expected[:3]),
                    "catalog_changed")
            sha, token = rows[0][7:]
            if sha is not None:
                actual = ":".join(map(str, (*expected[:3], *divmod(expected[3], 10**9),
                                            *divmod(expected[4], 10**9))))
                require(sha.hex() == proof["sha256"] and token == actual, "revision_changed")
            paths.add(name)
        return matches

    def evaluate(self, t, paths):
        h = t["info_hash"]
        root = self.check_row(t)
        owner = self.ownership(t)
        remaining = dict(self.slots.get(h, {}))
        manifest, indices, names = [], set(), set()
        total = 0
        reason = None
        for f in t["files"]:
            index = f["index"]
            require(type(index) is int and index >= 0 and index not in indices, "duplicate_index")
            indices.add(index)
            require(f["priority"] in ("normal", "high", "maximal", "do_not_download"),
                    "unknown_priority")
            raw = Path(f["path"])
            require(raw.is_relative_to(root) and ".." not in raw.parts and raw not in names,
                    "invalid_slot_path")
            names.add(raw)
            ext = raw.suffix.lower().lstrip(".")
            companion = ext in SIDECARS
            if f["priority"] == "do_not_download":
                require(companion and index not in remaining, "unselected_media")
                continue
            size = f["size_bytes"]
            require(f["progress"] == 1 and type(size) is int and size >= 0
                    and f["verified_bytes"] == size, "incomplete_slot")
            total += size
            if companion:
                require(index not in remaining, "unexpected_slot")
                continue
            if ext not in VIDEO:
                reason = reason or "other_media"
                continue
            try:
                path = canonical(str(raw))
                matches = self.physical(path, f, paths)
                if owner:
                    require(index in remaining, "missing_slot")
                    mid, bid, cid, dev, ino, n, rel, imported = remaining.pop(index)
                    name = self.by_mid.get(mid)
                    require((bid, cid) == owner and name in matches and imported
                            and self.proofs[name]["owner"] == cid
                            and (dev, ino, n) == tuple(self.proofs[name][k] for k in STAMPS[:3])
                            and rel in (str(path.relative_to(root)), path.name), "slot_changed")
                manifest.append([index, str(path), sorted(matches)])
            except Hold as error:
                reason = reason or str(error)
            except OSError:
                reason = reason or "inaccessible_file"
        if reason:
            raise Hold(reason)
        require(not remaining and manifest and total == t["total_bytes"], "incomplete_manifest")
        # Bind the review to the transfer incarnation, every file slot and all
        # existing tags. Speeds/peer counts are expected to vary between reads.
        files = [[f[k] for k in ("index", "path", "size_bytes", "priority")] for f in t["files"]]
        return digest([route(self.cfg), self.pilot["generation"], owner, identity(t),
                       t.get("info_hash_v2"), expression(t["tags"]), sorted(files),
                       sorted(manifest), [[p, self.proofs[p]] for p in sorted(paths)]])

    def possible(self, t, root):
        # content_path is only a negative filter. Never attest the synthetic
        # one-file row returned by /transfers. Inspect every positive match.
        if not t.get("content_path"):
            return True
        p = canonical(t["content_path"])
        require(p.is_relative_to(root), "outside_roots")
        if p == root:
            return True
        todo = [p]
        while todo:
            path = todo.pop()
            s = path.lstat()
            if stat.S_ISDIR(s.st_mode):
                with os.scandir(path) as entries:
                    todo.extend(Path(e.path) for e in entries if not e.is_symlink())
            elif stat.S_ISREG(s.st_mode) and (s.st_dev, s.st_ino) in self.index:
                return True
        return False


def identity(t):
    return [t[k] for k in ("info_hash", "id", "backend", "instance_id", "category",
                            "save_path", "content_path", "total_bytes", "added_at", "name")]


def preview(db, transfers, proofs, *, instance, roots, pilot, inspect):
    """Only read. Paths may map to several torrents. Count each path once."""
    cfg = client(instance)
    scope = Scope(db, proofs, cfg, roots, pilot)
    rows = []
    by_path = defaultdict(set)
    seen = set()
    for t in transfers:
        h = t["info_hash"]
        require(h not in seen, "duplicate_transfer")
        seen.add(h)
        row, paths = {"info_hash": h}, set()
        try:
            root = scope.check_row(t)
            if not scope.possible(t, root):
                raise Hold("no_inode_match")
            detail = inspect(h)["info"]
            require(identity(t) == identity(detail) and sorted(t["tags"]) == sorted(detail["tags"]),
                    "transfer_changed")
            row["review"] = scope.evaluate(detail, paths)
            reason = "present" if TAG in detail["tags"] else "eligible"
        except Hold as error:
            reason = str(error)
        except OSError:
            reason = "unavailable"
        if h in scope.held:
            # For a held transfer report its historical links separately.
            row["historical_paths"] = sorted({scope.by_mid[s[0]] for s in
                scope.slots.get(h, {}).values() if s[0] in scope.by_mid})
        row.update(reason=reason, paths=sorted(paths))
        rows.append(row)
        for path in paths:
            by_path[path].add(reason)
    return dict(counts=dict(Counter(r["reason"] for r in rows)), rows=rows,
                paths={p: sorted(by_path[p]) or ["unmatched"] for p in proofs})


def apply(db, plan, proofs, *, instance, roots, pilot, inspect, batch, journal,
          limit=None, group_size=1):
    """Use Monarr to edit at most 16 individually reviewed transfers per call.

    Do not retry an ambiguous response. Inspect the client and journal first.
    A new preview is required if any item, policy, identity or proof changed.
    The instance callback must wait for fresh status after a mutation.
    """
    require(callable(instance), "fresh_instance_required")
    require(type(group_size) is int and 1 <= group_size <= 16, "invalid_group_size")
    require(limit is None or (type(limit) is int and limit >= 0), "invalid_limit")
    scope = Scope(db, proofs, client(instance), roots, pilot)
    pinned = route(scope.cfg)
    eligible = [row for row in plan["rows"] if row["reason"] == "eligible"]
    hashes = [row["info_hash"] for row in eligible]
    require(all(HASH.fullmatch(h) for h in hashes), "invalid_hash")
    require(len(hashes) == len(set(hashes)), "duplicate_transfer")

    def readback(row):
        h = row["info_hash"]
        t = inspect(h)["info"]
        paths = set()
        require(t["info_hash"] == h and scope.evaluate(t, paths) == row["review"]
                and sorted(paths) == row["paths"], "plan_changed")
        return TAG in t["tags"]

    fd = os.open(journal, os.O_CREAT | os.O_RDWR | os.O_APPEND | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "a+", encoding="utf-8") as log:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        st = os.fstat(fd)
        require(stat.S_ISREG(st.st_mode) and st.st_nlink == 1 and not st.st_mode & 0o077
                and st.st_uid == os.geteuid(), "insecure_journal")
        log.seek(0)
        history = {}
        for line in log:
            event = json.loads(line)
            history[event["info_hash"]] = event
        require(all(e["state"] == "confirmed" for e in history.values()), "review_pending")
        results = Counter()
        covered = set()
        instance_id = scope.cfg["instance_id"]

        def record(group, state):
            now = time.time_ns()
            for row in group:
                h = row["info_hash"]
                event = dict(info_hash=h, review=row["review"], instance_id=instance_id,
                             tag=TAG, state=state, at_ns=now)
                log.write(json.dumps(event) + "\n")
                history[h] = event
            log.flush()
            os.fsync(fd)

        def send(group, dry_run):
            expected = sorted(row["info_hash"] for row in group)
            reply = batch(dict(instance_id=instance_id, hashes=expected.copy(),
                               action=dict(action="add_tags", tags=[TAG]), dry_run=dry_run))
            require(isinstance(reply, dict) and reply.get("ok") is True
                    and reply.get("dry_run") is dry_run
                    and type(reply.get("affected_transfers")) is int
                    and reply["affected_transfers"] == len(expected)
                    and isinstance(reply.get("hashes"), list)
                    and sorted(reply["hashes"]) == expected
                    and reply.get("instance_id") == instance_id, "batch_unconfirmed")

        todo = iter(eligible)
        while limit is None or results["added"] < limit:
            group = []
            for row in todo:
                if readback(row):
                    results["present"] += 1
                    covered.update(row["paths"])
                    continue
                require(row["info_hash"] not in history, "removed_externally")
                group.append(row)
                if len(group) == group_size or results["added"] + len(group) == limit:
                    break
            if not group:
                break
            require(route(client(instance)) == pinned, "route_changed")
            send(group, True)
            require(route(client(instance)) == pinned, "route_changed")
            require(not any(readback(row) for row in group), "concurrent_edit")
            # The server may fail partway through a group. Preserve every
            # pending entry until the entire response and readback agree.
            record(group, "pending")
            send(group, False)
            require(route(client(instance)) == pinned, "route_changed")
            require(all(readback(row) for row in group), "tag_unconfirmed")
            record(group, "confirmed")
            results["added"] += len(group)
            for row in group:
                covered.update(row["paths"])
    return {"counts": dict(results), "paths": sorted(covered)}
