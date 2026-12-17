#!/usr/bin/env python3
"""Select an offline subtitle rehearsal batch. No media probes or job changes.

Mount the detached /input/monarr.db, /ledger/results.db, /data/Library and prior
manifests read-only. Supply the original ZFS GUID and repeat --exclude FILE SHA256
for every earlier batch. The default is aggregate counts only. Mount a private
directory at /out for --output /out/one.json or use --batches on an empty /out
to split all candidates by kind into checksum-named batches of up to 100.
Only pass --tv-root after confirming the effective shared TV library root.
The offline refresh worker must still check current revisions, profiles,
audio, subtitle tracks and leases before enqueueing.
"""
import argparse
from collections import Counter, defaultdict
from contextlib import closing, ExitStack
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import sqlite3
import stat
import sys
import tempfile

SOURCE = Path("/input/monarr.db")
LEDGER = Path("/ledger/results.db")
LIBRARY = Path("/data/Library")
FIELDS = {"media_file_id", "catalog_item_id", "sha256", "stat_token"}
PAYLOAD = {"file_name", "episode_code", "season", "episode", "missing_languages",
           "missing_slots", "upgrade_slots", "file_revision", "media_fingerprint"}
SUBS = {".srt", ".ass", ".ssa", ".vtt", ".idx", ".sub", ".sup", ".ttml", ".smi", ".scc"}
REASON = "media file revision unavailable before processing"


def require(ok, reason):
    if not ok:
        raise SystemExit(reason)


def readonly(path):
    require(path.is_absolute() and path.resolve(strict=True) == path and path.is_file()
            and os.statvfs(path).f_flag & os.ST_RDONLY, "expected_read_only_input")


def detached_stamp():
    readonly(SOURCE)
    for suffix in ("-shm", "-wal", "-journal", ".cli.sock"):
        require(not os.path.lexists(str(SOURCE) + suffix), "input_not_detached")
    s = SOURCE.stat()
    return s.st_dev, s.st_ino, s.st_size, s.st_ctime_ns, s.st_mtime_ns


def safe(path):
    return (isinstance(path, str) and path.startswith("/data/") and "\\" not in path
            and all(c.isprintable() for c in path)
            and all(s.strip().lower() not in ("", ".", "..", "adult", "xxx", "whisparr")
                    for s in path.split("/")[1:]))


def token(a):
    return ":".join(map(str, (*a[:3], *divmod(a[3], 10**9), *divmod(a[4], 10**9))))


def exclusions(prior):
    ids, inodes, hashes = set(), set(), set()
    for path, expected in prior:
        p = Path(path)
        readonly(p)
        require(0 < p.stat().st_size < 2**24, "invalid_prior_size")
        raw = p.read_bytes()
        require(hashlib.sha256(raw).hexdigest() == expected, "prior_checksum_mismatch")
        rows = json.loads(raw)
        require(isinstance(rows, list) and rows, "empty_prior")
        for row in rows:
            require(isinstance(row, dict) and set(row) == FIELDS
                    and all(isinstance(v, str) and v for v in row.values())
                    and re.fullmatch("[a-f0-9]{64}", row["sha256"]), "invalid_prior")
            stamp = list(map(int, row["stat_token"].split(":")))
            require(len(stamp) == 7 and min(stamp[:3]) > 0, "invalid_prior_stamp")
            ids.add(row["media_file_id"])
            inodes.add(tuple(stamp[:2]))
            hashes.add(row["sha256"])
    return ids, inodes, hashes


def primary(guid):
    readonly(LEDGER)
    require(guid.isascii() and guid.isdecimal() and int(guid) > 0, "invalid_guid")
    with SOURCE.open("rb") as stream:
        catalog = hashlib.file_digest(stream, "sha256").hexdigest()
    # Take a short, consistent read of the growing ledger. Never use immutable
    # on this connection or hold its read transaction during the file walk.
    with closing(sqlite3.connect(LEDGER.as_uri() + "?mode=ro", uri=True)) as db:
        db.execute("PRAGMA query_only=ON")
        db.execute("PRAGMA temp_store=MEMORY")
        db.execute("PRAGMA trusted_schema=OFF")
        db.execute("BEGIN")
        require(db.execute("SELECT catalog,guid FROM source").fetchall() == [(catalog, guid)],
                "ledger_source_mismatch")
        db.row_factory = sqlite3.Row
        rows = db.execute("""SELECT p.id,p.owner,p.root,p.path,p.size,p.ino,p.dev,c.live_stamp,
            c.reference_stamp,c.sha256 FROM checks c JOIN plan p ON p.seq=c.seq AND p.id=c.id
            AND p.size=c.size WHERE c.result='matched' ORDER BY p.size,p.id""").fetchall()
        require(len(rows) == len({r["id"] for r in rows})
                == db.execute("SELECT count(*) FROM checks WHERE result='matched'").fetchone()[0],
                "unbound_receipt")
    return rows


def file_check(path, stamps, links):
    # Walk each component from / without following a single symlink. Only file
    # metadata and neighbouring names are needed. Do not read the media bytes.
    with ExitStack() as scope:
        parent = None
        parts = Path(path).parts
        for i, component in enumerate(parts):
            flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
            if i < len(parts)-1:
                flags |= os.O_DIRECTORY
            fd = os.open(component, flags, dir_fd=parent)
            scope.callback(os.close, fd)
            if i < len(parts)-1:
                parent = fd
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode) or not os.fstatvfs(fd).f_flag & os.ST_RDONLY:
            return "unsafe_mount"
        if [st.st_dev, st.st_ino, st.st_size, st.st_ctime_ns, st.st_mtime_ns] != stamps:
            return "changed_file"
        if st.st_nlink != len(links) or any(row["nlink"] != st.st_nlink for row in links):
            return "unaccounted_link"
        stem = Path(path).stem.casefold()
        for name in os.listdir(parent):
            side = Path(name.casefold())
            if side.name in ("subs", "subtitles") or (side.suffix in SUBS and side.stem.startswith(stem)):
                return "existing_sidecar"
    return None


def holds(db):
    denied, work = set(), set()
    for j in db.execute("SELECT * FROM postprocess_jobs"):
        if (j["lease_owner"] is not None or j["lease_expires_at"] is not None
                or j["status"] in ("queued", "running", "retry_wait")
                or (j["status"] == "planned" and j["dry_run"] != 1)):
            work.add(j["media_file_id"])
        if j["status"] == "corrupt":
            denied.add(j["media_file_id"])
    for (value,) in db.execute("SELECT value_json FROM kv_settings WHERE key GLOB 'publication.subtitle.v1.*'"):
        receipt = json.loads(value)
        require(isinstance(receipt, dict) and receipt.get("media_file_id"), "unknown_publication")
        if receipt.get("state") != "committed":
            denied.add(receipt["media_file_id"])
    denied.update(r[0] for r in db.execute("SELECT media_file_id FROM import_effects"))
    slot_ids, slot_inodes = set(), set()
    for fid, dev, ino in db.execute("""SELECT f.media_file_id,f.dev,f.ino FROM transfer_file_bindings f
        LEFT JOIN transfer_bindings b ON b.id=f.binding_id
        WHERE b.id IS NULL OR b.state='held' OR b.blocklisted<>0 OR
            EXISTS(SELECT 1 FROM transfer_resolution_holds h WHERE
              (h.source='binding' AND h.row_key=f.binding_id) OR
              (h.source='slot' AND h.row_key=f.info_hash||':'||f.file_index COLLATE NOCASE))"""):
        slot_ids.add(fid)
        slot_inodes.add((dev, ino))
    return denied, work, slot_ids, slot_inodes


def root_ownership(db, tv_root):
    # Mirror video_rescan::resolve_owned_video_dir. Compare every other root
    # in both directions, including symlink aliases on different paths. Keep
    # the lexical spelling too, so a dangling link cannot hide a conflict.
    claims = defaultdict(set)
    ancestors = set()
    for owner, raw in db.execute("SELECT id,root_path FROM catalog_items"):
        path = Path(raw)
        require(path.is_absolute() and ".." not in path.parts, "invalid_catalog_root")
        for root in {path, path.resolve(strict=False)}:
            claims[root].add(owner)
            ancestors.update(root.parents)
    configured = None
    if tv_root is not None:
        configured = Path(tv_root)
        require(safe(tv_root) and configured.parent == LIBRARY and configured.is_dir()
                and configured == configured.resolve(strict=True)
                and os.statvfs(configured).f_flag & os.ST_RDONLY, "invalid_shared_root")
        # Narrower than a general rescan: this exception is only for a single
        # TV item pointing at the shared root with no claims of its own.
        matches = db.execute("SELECT id FROM catalog_items WHERE kind='tv' AND root_path=?",
                             (tv_root,)).fetchall()
        require(len(matches) == 1 and claims[configured] == {matches[0][0]},
                "ambiguous_shared_root")
        for table in ("media_files", "postprocess_jobs", "transfer_bindings",
                      "transfer_file_bindings", "import_effects", "subtitle_tracks"):
            require(not db.execute(f"SELECT 1 FROM {table} WHERE catalog_item_id=? LIMIT 1",
                                   (matches[0][0],)).fetchone(), "shared_root_has_claims")

    def status(owner, kind, raw):
        owned = Path(raw)
        if owned == configured or owned in ancestors or claims[owned] != {owner}:
            return "conflict"
        parents = {p for p in owned.parents if p in claims}
        if not parents:
            return "unique"
        if (kind == "tv" and configured is not None and parents == {configured}
                and owned.parent == configured):
            return "configured_child"
        return "conflict"

    return status


def classify(db, receipts, previous, tv_root):
    require(db.execute("SELECT max(version) FROM schema_migrations").fetchone()[0] == 71
            and not db.execute("SELECT 1 FROM catalog_items WHERE kind IS NULL OR kind NOT IN ('tv','movie') LIMIT 1").fetchone()
            and not db.execute("PRAGMA foreign_key_check").fetchone(), "unexpected_catalog")
    denied, work, slot_ids, slot_inodes = holds(db)
    ownership = root_ownership(db, tv_root)
    roots = Counter((r[0] or "").rstrip("/") for r in db.execute("SELECT root_path FROM catalog_items"))
    profiles = {r[0] for r in db.execute("""SELECT catalog_item_id FROM item_subtitle_profiles b
        WHERE disabled<>0 OR (profile_id IS NOT NULL AND NOT EXISTS
          (SELECT 1 FROM subtitle_language_profiles p WHERE p.id=b.profile_id))""")}
    profiles_default = db.execute("SELECT count(*) FROM subtitle_language_profiles WHERE is_default=1").fetchone()[0]
    require(profiles_default == 1, "ambiguous_default_profile")
    episodes = {(r[0], r[1]) for r in db.execute("""SELECT catalog_item_id,id FROM catalog_nodes
        WHERE node_kind='episode' AND monitored=1 AND index_number>0 AND secondary_index>0""")}
    external = defaultdict(list)
    used = Counter()
    for owner, scheme, value in db.execute("SELECT catalog_item_id,lower(scheme),value FROM external_ids"):
        external[owner, scheme].append(value)
        used[scheme, value] += 1
    files, nodes = {}, {}
    owners, paths, inodes, sizes, uses = Counter(), Counter(), Counter(), Counter(), Counter()
    bad_owners = set()
    for r in db.execute("""SELECT f.id,f.catalog_item_id owner,f.path,f.dev,f.ino,f.size_bytes size,
        f.superseded,f.source_info_hash,c.kind,c.monitored,c.root_path root,d.node_ids_json
        FROM media_files f JOIN catalog_items c ON c.id=f.catalog_item_id
        LEFT JOIN media_file_details d ON d.media_file_id=f.id"""):
        fid, owner = r["id"], r["owner"]
        files[fid] = r
        paths[r["path"]] += 1
        inodes[r["dev"], r["ino"]] += 1
        if r["superseded"] not in (0, 1):
            bad_owners.add(owner)
        if r["superseded"] != 0:
            continue
        owners[owner] += 1
        sizes[owner, r["size"]] += 1
        raw = json.loads(r["node_ids_json"] or "[]")
        if not isinstance(raw, list) or not all(isinstance(n, str) and n for n in raw):
            bad_owners.add(owner)
            continue
        nodes[fid] = raw
        uses.update((owner, node) for node in raw)
    jobs = {j["media_file_id"]: j for j in db.execute("""SELECT * FROM postprocess_jobs
        WHERE id='bazarr:fetch:'||media_file_id AND module_id='subtitles' AND job_kind='subtitle_fetch'
          AND status='blocked' AND dry_run=0 AND last_error=?""", (REASON,))}
    tracks = {r[0] for r in db.execute("SELECT media_file_id FROM subtitle_tracks")}
    revisions = {r[0] for r in db.execute("SELECT media_file_id FROM media_file_revisions")}
    links = defaultdict(list)
    for row in db.execute("SELECT dev,ino,path,nlink,size_bytes,source_transfer_hash FROM inode_index"):
        key = row["dev"], row["ino"]
        if key in inodes:
            links[key].append(row)
    counts, reasons, result = Counter(), Counter(), []
    all_hashes = Counter(r["sha256"] for r in receipts)
    for p in receipts:
        fid, owner, path, root = (p[k] for k in ("id", "owner", "path", "root"))
        key = p["dev"], p["ino"]
        size = p["size"]
        f = files.get(fid)
        a, b = json.loads(p["live_stamp"]), json.loads(p["reference_stamp"])
        require(isinstance(p["sha256"], bytes) and len(p["sha256"]) == 32 and
                isinstance(a, list) and isinstance(b, list) and len(a) == len(b) == 5
                and all(type(v) is int for v in a+b) and min(*key, size, b[0]) > 0
                and a[:3] == [*key, size] and a[0] != b[0] and b[1:3] == a[1:3], "invalid_receipt")
        digest = p["sha256"].hex()
        j = jobs.get(fid)
        scheme = "tvdb" if f and f["kind"] == "tv" else "tmdb"
        ids = external[owner, scheme]
        indexes = links[key]
        if not all(isinstance(k, str) and 0 < len(k) <= 512 and k.strip() and k.isprintable()
                   for k in (fid, owner)):
            reason = "invalid_identifier"
        elif fid in previous[0] or key in previous[1] or digest in previous[2]:
            reason = "prior_batch"
        elif not f or f["superseded"] != 0 or any(p[k] != f[k] for k in ("owner", "root", "path", "size", "dev", "ino")):
            reason = "mapping_changed"
        elif not (safe(path) and safe(root) and root.startswith(str(LIBRARY) + "/")
                  and path.startswith(root.rstrip("/") + "/")):
            reason = "outside_owner"
        elif paths[path] != 1 or inodes[key] != 1 or sizes[owner, size] != 1 or all_hashes[p["sha256"]] != 1:
            reason = "duplicate_mapping_or_content"
        elif owner in bad_owners or fid in denied or fid in revisions:
            reason = "held_or_already_recorded"
        elif fid in slot_ids or key in slot_inodes:
            reason = "transfer_hold"
        elif f["source_info_hash"] or any(row["source_transfer_hash"] for row in indexes):
            reason = "transfer_ownership_review"
        elif (sum(row["path"] == path for row in indexes) != 1
              or len({row["path"] for row in indexes}) != len(indexes)
              or any(row["size_bytes"] != size or not safe(row["path"])
                     or (row["path"] != path and (row["path"].startswith(str(LIBRARY)+"/")
                         or paths[row["path"]] or any(roots[str(v)] for v in Path(row["path"]).parents)))
                     for row in indexes)):
            reason = "unsafe_indexed_link"
        elif fid in work:
            reason = "active_or_leased_job"
        elif not j or j["catalog_item_id"] != owner:
            reason = "no_canonical_blocked_job"
        elif not isinstance(detail := json.loads(j["detail_json"]), dict) or set(detail) - PAYLOAD:
            reason = "job_payload_review"
        elif owner in profiles or f["monitored"] != 1:
            reason = "disabled_or_unmonitored"
        elif len(ids) != 1 or not re.fullmatch("[1-9][0-9]*", ids[0] or "") or used[scheme, ids[0]] != 1:
            reason = "missing_or_shared_external_id"
        elif scheme == "tvdb" and (len(nodes[fid]) != 1 or (owner, nodes[fid][0]) not in episodes
                                  or uses[owner, nodes[fid][0]] != 1):
            reason = "ambiguous_episode"
        elif scheme == "tmdb" and owners[owner] != 1:
            reason = "multiple_movie_files"
        elif fid in tracks:
            reason = "existing_track"
        elif Path(path).suffix.lower() not in (".mp4", ".mkv", ".m4v", ".avi", ".webm", ".mov"):
            reason = "container_review"
        else:
            try:
                reason = file_check(path, a, indexes)
            except OSError:
                reason = "inaccessible_or_symlink"
            # Count an overlapping catalog root as the blocker only after all
            # other checks have passed. Never emit it as a provisional match.
            if not reason:
                status = ownership(owner, f["kind"], root)
                if status == "conflict":
                    reason = "overlapping_catalog_root"
                elif status == "configured_child":
                    counts["configured_tv_child"] += 1
        if reason:
            reasons[reason] += 1
            continue
        counts["single_link" if len(indexes) == 1 else "multiple_links"] += 1
        counts[f["kind"]] += 1
        result.append((f["kind"], dict(media_file_id=fid, catalog_item_id=owner,
                                       sha256=digest, stat_token=token(a))))
    return result, dict(counts), dict(reasons)


def publish(records, path=None):
    require(1 <= len(records) <= 100, "invalid_batch")
    folder = Path("/out")
    raw = (json.dumps(records, separators=(",", ":")) + "\n").encode()
    digest = hashlib.sha256(raw).hexdigest()
    target = Path(path) if path else folder / (digest + ".json")
    require(target.parent == folder and target.suffix == ".json", "private_output_required")
    with tempfile.NamedTemporaryFile(dir=folder) as tmp:
        tmp.write(raw)
        tmp.flush()
        os.fsync(tmp.fileno())
        os.link(tmp.name, target)
    return digest


def write_manifests(result, args):
    folder = Path("/out")
    require(folder.resolve(strict=True) == folder and folder.is_dir()
            and stat.S_IMODE(folder.stat().st_mode) == 0o700, "private_output_required")
    fd = os.open(folder, os.O_DIRECTORY | os.O_NOFOLLOW | os.O_RDONLY)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if args.batches:
            require(not os.listdir(fd), "batch_directory_not_empty")
            counts = Counter()
            for kind in ("tv", "movie"):
                records = [r for k, r in result if k == kind]
                for pos in range(0, len(records), args.limit):
                    publish(records[pos:pos + args.limit])
                    counts[kind] += 1
            report = dict(emitted=len(result), batches=dict(counts))
        elif result:
            records = [r for _, r in result[:args.limit]]
            report = dict(emitted=len(records), manifest_sha256=publish(records, args.output))
        else:
            report = dict(emitted=0)
        os.fsync(fd)
        return report
    finally:
        os.close(fd)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source-guid", required=True)
    parser.add_argument("--tv-root", help="Confirmed effective shared TV root (opt-in, exact match)")
    parser.add_argument("--exclude", nargs=2, action="append", required=True, metavar=("FILE", "SHA256"))
    output = parser.add_mutually_exclusive_group()
    output.add_argument("--output")
    output.add_argument("--batches", action="store_true")
    parser.add_argument("--limit", type=int, default=100)
    args = parser.parse_args()
    os.umask(0o077)
    require(1 <= args.limit <= 100, "invalid_limit")
    require(LIBRARY.resolve(strict=True) == LIBRARY and LIBRARY.is_dir()
            and os.statvfs(LIBRARY).f_flag & os.ST_RDONLY, "read_only_library_required")
    previous = exclusions(args.exclude)
    pinned = detached_stamp()
    receipts = primary(args.source_guid)
    with closing(sqlite3.connect(SOURCE.as_uri()+"?mode=ro&immutable=1", uri=True)) as db:
        db.execute("PRAGMA query_only=ON")
        db.execute("PRAGMA temp_store=MEMORY")
        db.execute("PRAGMA trusted_schema=OFF")
        db.row_factory = sqlite3.Row
        result, eligible, reasons = classify(db, receipts, previous, args.tv_root)
    require(detached_stamp() == pinned, "input_changed")
    report = dict(primary_matches=len(receipts), eligible=len(result), breakdown=eligible,
                  held_by_first_reason=reasons, emitted=0)
    if args.output or args.batches:
        report.update(write_manifests(result, args))
    print(json.dumps(report, sort_keys=True))


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        sys.exit("selection_failed: " + type(error).__name__)
