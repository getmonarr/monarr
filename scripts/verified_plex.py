"""Project a reviewed, pinned inventory to local Plex movies and episodes.

Use a private plan and journal. The caller authenticates the host, supplies its
known machine identifier, pins the serialized preview before applying, and
revalidates current file proof and write policy. A plan is single-use. Resume
with that plan and its journal. Never start a fresh plan to clear uncertainty.
Only the exact label delta is supported, never a general metadata update.
"""
from collections import Counter, defaultdict
from contextlib import contextmanager
import fcntl
import hashlib
import http.client
import json
import os
import re
import stat
from urllib.parse import urlencode
import xml.etree.ElementTree as ET


LABEL = "✓ Monarr Verified"
PAGE = 200
TYPES = {"movie": 1, "tv": 4}


class Hold(RuntimeError):
    """No credentials, titles, paths or response bodies in diagnostics."""


def require(ok, reason):
    if not ok:
        raise Hold(reason)


def digest(value):
    data = json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False)
    return hashlib.sha256(data.encode()).hexdigest()


def number(value, minimum=1):
    require(type(value) in (int, str) and re.fullmatch(r"0|[1-9][0-9]{0,19}", str(value))
            and minimum <= int(value) < 2**64, "invalid_number")
    return int(value)


def clean(value):
    return isinstance(value, str) and value.strip() and all(ord(c) >= 32 and c != "\x7f" for c in value)


def absolute(path):
    return clean(path) and path.startswith("/") and "\\" not in path and all(
        part not in ("", ".", "..") for part in path[1:].split("/"))


def records(obj, name):
    rows = obj.get(name, [])
    require(isinstance(rows, list) and all(isinstance(r, dict) for r in rows), "malformed_metadata")
    return rows


class Plex:
    """Fixed loopback HTTP connection. No proxy, redirects or write retries."""

    def __init__(self, token, machine):
        require(clean(token) and token.isascii() and clean(machine), "invalid_identity")
        self._token = token
        self.machine = machine
        self._http = http.client.HTTPConnection("127.0.0.1", 32400, timeout=15)

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self._http.close()

    def _request(self, path, method="GET", extra=None):
        headers = {"X-Plex-Token": self._token, "Accept": "application/json"}
        try:
            self._http.request(method, path, headers=headers | (extra or {}))
            r = self._http.getresponse()
            size = 16 * 1024**2 if extra else 4 * 1024**2
            data = r.read(size + 1)
            require(len(data) <= size and r.status == 200, "plex_response")
            if method == "PUT":
                return
            if path == "/identity" and data.lstrip().startswith(b"<"):
                root = ET.fromstring(data)
                require(root.tag == "MediaContainer", "invalid_identity")
                return root.attrib
            doc = json.loads(data)
            require(isinstance(doc, dict) and isinstance(doc.get("MediaContainer"), dict), "malformed_response")
            return doc["MediaContainer"]
        except (OSError, http.client.HTTPException, ValueError, ET.ParseError):
            self._http.close()
            raise Hold("plex_unavailable") from None

    def sections(self):
        require(self._request("/identity").get("machineIdentifier") == self.machine, "server_changed")
        result = {}
        for section in records(self._request("/library/sections"), "Directory"):
            if section.get("type") not in ("movie", "show"):
                continue
            roots = sorted({r["path"] for r in records(section, "Location") if absolute(r.get("path"))})
            if not roots:
                continue
            key = str(number(section.get("key")))
            require(key not in result and clean(section.get("uuid")), "invalid_section")
            result[key] = dict(uuid=section["uuid"], roots=roots,
                               kind="tv" if section["type"] == "show" else "movie")
        require(result and len({s["uuid"] for s in result.values()}) == len(result), "incomplete_sections")
        return result

    def listing(self, section, kind):
        total, start = None, 0
        path = f"/library/sections/{number(section)}/all?type={TYPES[kind]}&includeGuids=1"
        while total is None or start < total:
            page = self._request(path, extra={"X-Plex-Container-Start": str(start),
                                             "X-Plex-Container-Size": str(PAGE)})
            rows = records(page, "Metadata")
            count = number(page.get("totalSize"), 0)
            require((total is None or total == count) and count <= 1_000_000
                    and number(page.get("offset", start), 0) == start
                    and number(page.get("size"), 0) == len(rows) <= PAGE
                    and str(number(page.get("librarySectionID", section))) == section
                    and start + len(rows) <= count and (count == 0 or rows), "incomplete_listing")
            total = count
            start += len(rows)
            yield from rows

    def detail(self, entry):
        doc = self._request(f"/library/metadata/{number(entry['rating'])}?includeGuids=1")
        rows = records(doc, "Metadata")
        require(len(rows) == number(doc.get("size")) == 1, "missing_item")
        row = rows[0]
        require(str(number(row.get("librarySectionID", doc.get("librarySectionID")))) == entry["section"]
                and str(number(doc.get("librarySectionID", entry["section"]))) == entry["section"],
                "wrong_section")
        return row

    def _edit(self, entry, add):
        query = urlencode({"type": TYPES[entry["kind"]], "id": number(entry["rating"]),
                           "label[0].tag.tag" if add else "label[].tag.tag-": LABEL})
        self._request(f"/library/sections/{number(entry['section'])}/all?{query}", "PUT")


def episode_key(row):
    return (number(row.get("grandparentRatingKey")), number(row.get("parentIndex"), 0),
            number(row.get("index"), 0))


def parse_item(row, section, scope):
    kind = scope["kind"]
    require(row.get("type") == ("movie" if kind == "movie" else "episode"), "wrong_kind")
    require(str(number(row.get("librarySectionID", section))) == section, "wrong_section")
    require(clean(row.get("guid")), "no_guid")
    episode = episode_key(row) if kind == "tv" else None
    parts = {}
    for media in records(row, "Media"):
        entries = records(media, "Part")
        require(entries, "missing_part")
        for part in entries:
            path = part.get("file")
            require(absolute(path) and any(path.startswith(root + "/") for root in scope["roots"]),
                    "wrong_location")
            require(path not in parts and len(parts) < 64, "duplicate_or_excess_parts")
            require(all(part.get(k, 1) in (True, 1, "1") for k in ("exists", "accessible")), "offline")
            parts[path] = number(part.get("size"))
    require(parts, "missing_part")
    label = None
    others = {}
    for tag in records(row, "Label"):
        name = tag.get("tag")
        require(clean(name) and name not in others, "invalid_label")
        if name.strip().casefold() == LABEL.casefold():
            require(name == LABEL and label is None, "ambiguous_label")
            label = number(tag.get("id"))
        else:
            others[name] = tag.get("id")
    locked = any(f.get("name") in ("label", "labels") and f.get("locked") not in (False, 0, "0")
                 for f in records(row, "Field"))
    # Some episodes have never been edited. Absence is distinct from an
    # invalid version. The actual write must still return a positive version.
    updated = number(row["updatedAt"]) if row.get("updatedAt") is not None else None
    return dict(section=section, rating=str(number(row.get("ratingKey"))), kind=kind, paths=sorted(parts),
                identity=digest([scope, row["guid"], episode, parts]), sizes=parts,
                updated=updated, others=digest(others), label=label, locked=locked)


def qualify(item, proofs):
    owners = set()
    for path in item["paths"]:
        require(path in proofs, "unverified_part")
        p = proofs[path]
        require(p["kind"] == item["kind"] and clean(p["owner"]) and clean(p["mid"])
                and absolute(p["root"]) and path.startswith(p["root"] + "/")
                and path.startswith("/data/Library/"), "wrong_owner")
        require(number(p["size"]) == item["sizes"][path] and number(p["dev"]) and number(p["ino"])
                and re.fullmatch(r"[0-9a-f]{64}", p["sha256"]) and int(p["sha256"], 16), "file_mismatch")
        owners.add((p["owner"], p["root"]))
    require(len(owners) == 1, "mixed_owners")
    return digest([proofs[path] for path in item["paths"]])


def _full_candidate(client, item, scope):
    """Fill missing listing fields from the exact item, preserving known constraints."""
    row = client.detail(item)
    detail = _match_detail(row, item, scope)
    if detail["updated"] is None:
        detail["created"] = number(row.get("addedAt"))
    require(item["updated"] is None or item["updated"] == detail["updated"], "metadata_changed")
    require(item["label"] is None or item["label"] == detail["label"], "label_changed")
    require(item["others"] in (digest({}), detail["others"]), "labels_changed")
    require(item["locked"] == detail["locked"] or not item["locked"], "lock_changed")
    require(detail["label"] is not None or not detail["locked"], "locked")
    return detail | dict(proof=item["proof"])


def preview(client, proofs):
    """Read-only. Partition all submitted paths into eligible, present or held."""
    scopes = client.sections()
    candidates, seen, hits, holds = defaultdict(list), set(), Counter(), {}
    for section, scope in scopes.items():
        for row in client.listing(section, scope["kind"]):
            rating = str(number(row.get("ratingKey")))
            require(rating not in seen, "duplicate_rating")
            seen.add(rating)
            touched = {part["file"] for media in records(row, "Media") for part in records(media, "Part")
                       if isinstance(part.get("file"), str) and part["file"] in proofs}
            if not touched:
                continue
            hits.update(touched)
            try:
                item = parse_item(row, section, scope)
                if item["updated"] is None and row.get("addedAt") is not None:
                    item["created"] = number(row["addedAt"])
                item["proof"] = qualify(item, proofs)
                if item["label"] is None:
                    require(not item["locked"], "locked")
                candidates[tuple(item["paths"])].append((item, episode_key(row) if item["kind"] == "tv" else None))
            except Hold as e:
                holds.update(dict.fromkeys(touched, str(e)))
    eligible, present, shared = [], [], {}
    for paths, group in candidates.items():
        try:
            # All occurrences must agree on the entire set of proven parts.
            # A rejected or partially overlapping row must veto the group.
            require(all(hits[p] == len(group) for p in paths), "ambiguous_path")
            if len(group) > 1:
                require(all(episode is not None for _, episode in group), "ambiguous_path")
                require(len({(i["section"], ep[0], ep[1], i["proof"]) for i, ep in group}) == 1
                        and len({ep[2] for _, ep in group}) == len(group), "ambiguous_path")
            checked = [_full_candidate(client, i, scopes[i["section"]])
                       if len(group) > 1 or i["updated"] is None else i for i, _ in group]
        except Hold as e:
            holds.update(dict.fromkeys(paths, str(e)))
            continue
        if len(group) > 1:
            for path in paths:
                shared[path] = [i["rating"] for i in checked]
        for item in checked:
            (eligible if item["label"] is None else present).append(item)
    require(scopes == client.sections(), "scope_changed")
    for path in proofs:
        if not hits[path]:
            holds[path] = "not_in_plex"
    pending = {p for e in eligible for p in e["paths"]}
    complete = {p for e in present for p in e["paths"]} - pending
    summary = dict(items_scanned=len(seen), input_paths=len(proofs), eligible_items=len(eligible),
                   eligible_paths=len(pending), present_items=len(present), shared_paths=len(shared),
                   present_paths=len(complete), held_paths=len(holds),
                   reasons=dict(Counter(holds.values())))
    require(summary["eligible_paths"] + summary["present_paths"] + len(holds) == len(proofs),
            "accounting_mismatch")
    return dict(version=1, server=digest(client.machine), scopes=scopes, eligible=eligible,
                present=present, holds=holds, summary=summary, shared=shared)


@contextmanager
def _journal(path, plan, new):
    """Persist intent before each PUT and its exact receipt only after readback."""
    fd = os.open(path, os.O_APPEND | os.O_RDWR | os.O_NOFOLLOW | (os.O_CREAT if new else 0), 0o600)
    with os.fdopen(fd, "a+", encoding="ascii") as file:
        st = os.fstat(fd)
        require(stat.S_ISREG(st.st_mode) and st.st_nlink == 1 and st.st_uid == os.geteuid()
                and stat.S_IMODE(st.st_mode) == 0o600, "unsafe_journal")
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        state = {}
        changes = {"adding": None, "added": "adding", "observed": "adding",
                   "removing": "added", "removed": "removing"}

        def record(event, append):
            rating, action = event["rating"], event["action"]
            require(action in changes and state.get(rating, {}).get("action") == changes[action],
                    "invalid_journal_sequence")
            if append:
                file.write(json.dumps(event, separators=(",", ":")) + "\n")
                file.flush()
                os.fsync(fd)
            state[rating] = event

        file.seek(0)
        header = json.dumps({"version": 1, "preview": digest(plan), "label": LABEL}) + "\n"
        first = file.readline()
        if new and not first:
            file.write(header)
            file.flush()
            os.fsync(fd)
            parent = os.open(os.path.dirname(os.path.abspath(path)), os.O_RDONLY | os.O_DIRECTORY)
            try:
                os.fsync(parent)
            finally:
                os.close(parent)
        else:
            require(first == header, "different_plan")
            for line in file:
                require(line.endswith("\n"), "partial_journal")
                record(json.loads(line), False)
        yield state, lambda **event: record(event, True)


def _check_scope(client, plan):
    require(plan["version"] == 1 and digest(client.machine) == plan["server"]
            and client.sections() == plan["scopes"], "scope_changed")


def _match_detail(row, entry, scope):
    item = parse_item(row, entry["section"], scope)
    require(all(item[k] == entry[k] for k in ("rating", "section", "kind", "paths", "identity", "sizes")),
            "item_changed")
    if "created" in entry:
        item["created"] = number(row.get("addedAt"))
        require(item["created"] == entry["created"], "item_changed")
    return item


def _detail(client, entry, scope):
    return _match_detail(client.detail(entry), entry, scope)


def _check_siblings(client, plan, index, state, entry):
    """Require every other episode to match the same parts and preview identity."""
    shared = plan.get("shared", {})
    ratings = shared.get(entry["paths"][0], [])
    if not ratings:
        return
    require(entry["rating"] in ratings and all(shared.get(p) == ratings for p in entry["paths"]),
            "invalid_group")
    for rating in ratings:
        if rating == entry["rating"]:
            continue
        sibling = index[rating]
        require(sibling["kind"] == entry["kind"] == "tv" and sibling["section"] == entry["section"]
                and sibling["paths"] == entry["paths"] and sibling["proof"] == entry["proof"],
                "invalid_group")
        current = _detail(client, sibling, plan["scopes"][sibling["section"]])
        receipt = state.get(rating)
        if receipt:
            require(receipt["action"] in ("added", "observed") and digest(current) == receipt["receipt"],
                    "sibling_changed")
        else:
            require(current == {k: v for k, v in sibling.items() if k != "proof"}, "sibling_changed")


def _reconcile(client, plan, journal, limit, proofs=None, revalidate=None, undo=False,
               observe_unversioned=False):
    require(limit is None or (type(limit) is int and limit >= 0), "invalid_limit")
    entries = plan["eligible"]
    index = {e["rating"]: e for e in entries + plan["present"]}
    require(len(index) == len(entries) + len(plan["present"]), "duplicate_rating")
    _check_scope(client, plan)
    edits = 0
    with _journal(journal, plan, not undo) as (state, record):
        for entry in entries:
            if limit is not None and edits >= limit:
                break
            rating, paths = entry["rating"], entry["paths"]
            result = dict(rating=rating, paths=paths, reason="")
            prior = state.get(rating, {})
            action = prior.get("action")
            if undo and not action:
                continue
            scope = plan["scopes"][entry["section"]]
            if action == "removed":
                yield result | dict(status="held", reason="already_rolled_back")
                continue

            # A previous PUT with no verified receipt can only be inspected.
            # A fresh matching label could have been applied by another actor.
            row = client.detail(entry)
            try:
                before = _match_detail(row, entry, scope)
                require(entry["label"] is None and not entry["locked"], "invalid_candidate")
                # Some episodes never expose an edit clock, even after a successful
                # label PUT. Record presence only. Never claim these labels for undo.
                if action == "observed":
                    require(not undo and digest(before) == prior["receipt"], "unmanaged_label")
                    require(qualify(before, proofs) == entry["proof"] and
                            all(revalidate(p, proofs[p]) is True for p in paths), "proof_changed")
                    yield result | dict(status="present")
                    continue
                if (observe_unversioned and not undo and action == "adding" and
                        entry["updated"] is None and before["updated"] is None and
                        before["label"] is not None and "created" in entry):
                    original = {k: v for k, v in entry.items() if k != "proof"}
                    require(digest(original) == prior["prior"] and before == original | {"label": before["label"]}
                            and qualify(before, proofs) == entry["proof"]
                            and all(revalidate(p, proofs[p]) is True for p in paths)
                            and _detail(client, entry, scope) == before, "unconfirmed_label_change")
                    _check_scope(client, plan)
                    record(rating=rating, action="observed", receipt=digest(before))
                    yield result | dict(status="present")
                    continue
                if action in ("adding", "removing"):
                    raise Hold("uncertain_present" if before["label"] else "uncertain_absent")
                if not undo:
                    require(qualify(before, proofs) == entry["proof"], "proof_changed")
                    _check_siblings(client, plan, index, state, entry)
                if action == "added":
                    require(digest(before) == prior["receipt"], "receipt_changed")
                    if not undo:
                        require(all(revalidate(p, proofs[p]) is True for p in paths), "proof_changed")
                        yield result | dict(status="confirmed")
                        continue
                elif before["label"] is not None:
                    require(all(revalidate(p, proofs[p]) is True for p in paths), "proof_changed")
                    yield result | dict(status="present")
                    continue
                else:
                    require(before == {k: v for k, v in entry.items() if k != "proof"}, "metadata_changed")
                require(not before["locked"], "locked")
            except Hold as e:
                yield result | dict(status="held", reason=str(e))
                continue

            _check_scope(client, plan)
            require(_detail(client, entry, scope) == before, "metadata_changed_during_check")
            if not undo and not all(revalidate(p, proofs[p]) is True for p in paths):
                yield result | dict(status="held", reason="proof_changed")
                continue
            record(rating=rating, action="removing" if undo else "adding", prior=digest(before))
            client._edit(entry, not undo)
            after = _detail(client, entry, scope)
            if (observe_unversioned and not undo and "created" in entry and
                    before["updated"] is None and after["updated"] is None):
                require(after["label"] is not None and after == before | {"label": after["label"]}
                        and _detail(client, entry, scope) == after
                        and all(revalidate(p, proofs[p]) is True for p in paths), "unconfirmed_label_change")
                _check_scope(client, plan)
                record(rating=rating, action="observed", receipt=digest(after))
                edits += 1
                yield result | dict(status="present")
                continue
            require((after["label"] is None) == undo and after["updated"] is not None
                    and (before["updated"] is None or after["updated"] >= before["updated"])
                    and after == before | dict(label=after["label"], updated=after["updated"]),
                    "unconfirmed_label_change")
            _check_scope(client, plan)
            status = "removed" if undo else "added"
            record(rating=rating, action=status, receipt=digest(after))
            if not undo:
                require(all(revalidate(p, proofs[p]) is True for p in paths), "proof_changed_after_write")
            edits += 1
            yield result | dict(status=status)


def apply(client, plan, proofs, journal, revalidate, *, limit=None, observe_unversioned=False):
    """Yield one result per candidate. The limit bounds new writes, including on resume.

    'added' and 'confirmed' have a verified receipt. 'present' belongs to a
    different writer. 'held' needs review. The caller supplies a private journal
    path and a revalidate(path, proof) predicate that must return exactly True.
    Count covered_paths for unique coverage. A shared path appears only when
    all its candidate episodes are confirmed, including on a resumed run.
    """
    require(callable(revalidate) and proofs is not None, "proof_required")
    remaining = Counter(path for entry in plan["eligible"] for path in entry["paths"])
    for result in _reconcile(client, plan, journal, limit, proofs, revalidate,
                             observe_unversioned=observe_unversioned):
        covered = []
        if result["status"] in ("added", "confirmed", "present"):
            for path in result["paths"]:
                remaining[path] -= 1
                if remaining[path] == 0:
                    covered.append(path)
        yield result | dict(covered_paths=covered)


def rollback(client, plan, journal, *, limit=None):
    """Remove only individually acknowledged labels with an unchanged receipt."""
    yield from _reconcile(client, plan, journal, limit, undo=True)
