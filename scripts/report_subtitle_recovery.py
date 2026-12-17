#!/usr/bin/env python3
"""Report one selected subtitle batch without exposing filenames, IDs or messages.

Use a network-disabled container and read-only mounts. Pass a private JSON
Selection[] from refresh_legacy_subtitles and the UTC activation time. By
default --database must be a checkpointed, detached *post-run* copy.

During a live run, pass --jobs-stdin, the detached *pre-run* catalog and the
read-only library. Pipe GET /api/v1/postprocess/jobs?limit=500 or the structured
monarr_postprocess_jobs response into stdin. Jobs outside the page are unknown.
This mode checks only reported files' presence and stability. Only a later
detached report can verify an install, as the API omits publication receipts.
Never point this script at the daemon's database. No video bytes are read.

By default, resolve each item's effective language profile in the snapshot.
For a provisional run with an older snapshot, pass the trusted current policy
as --allowed-languages en,es,fr,ru. For detached verification this option
can only narrow the current item's profile.
"""

import argparse
from collections import Counter
from contextlib import closing
from datetime import datetime
import hashlib
import json
import os
from pathlib import Path
import re
import sqlite3
import sys

from reconcile_legacy_library import opened, stamp


PROVIDERS = ("opensubtitles", "subdl", "podnapisi", "gestdown")
# Compact canonical:alias groups mirror monarr-postprocess/src/subtitle_languages.rs.
# The read-only reporting container has no Rust source or third-party packages.
# This registry validates codes only. It never authorizes any download.
CODES = {code: group[0] for group in (row.split(":") for row in """
aa:aar ab:abk ace ach acm ada ady ae:ave aeb af:afr afa afb afh ain ak:aka akk ale alg alt
am:amh an:arg ang anp apa apc ar:ara arb arc arn arp ars art arw ary arz as:asm ase ast ath aus
av:ava awa ay:aym az:aze azb ba:bak bad bai bal ban bas bat be:bel bej bem ber bfi bg:bul bgc
bho bi:bis bih:bh bik bin bjn bla bm:bam bn:ben bnt bo:tib:bod br:bre bra bs:bos btk bua bug
byn ca:cat cad cai car cau cdo ce:che ceb cel ch:cha chb chg chk chm chn cho chp chr chy cjy
ckb cmc cmn cnh cnr co:cos cop cpe cpf cpp cpx cr:cre crh crp cs:cze:ces csb cu:chu cus cv:chv
cy:wel:cym czh da:dan dak dar day de:ger:deu del den dgr din doi dra dsb dse dua dum dv:div dyu
dz:dzo ee:ewe efi egy eka el:gre:ell elx en:eng enm eo:epo es:spa et:est eu:baq:eus ewo
fa:per:fas fan fat ff:ful fi:fin fil fiu fj:fij fo:fao fon fr:fre:fra frm fro frr frs fsl fur
fy:fry ga:gle gaa gan gay gba gd:gla gem gez gil gl:glg gmh gn:grn goh gon gor got grb grc gsw
gu:guj gv:glv gwi ha:hau hai hak haw he:heb:iw hi:hin hil him hit hmn hne hns ho:hmo hr:hrv hsb
hsn ht:hat hu:hun hup hy:arm:hye hz:her ia:ina iba id:ind:in ie:ile ig:ibo ii:iii ijo ik:ipk
ilo inc ine inh io:ido ira iro is:ice:isl isg it:ita iu:iku ja:jpn jbo jpr jrb jsl jv:jav:jw
ka:geo:kat kaa kab kac kam kar kaw kbd kg:kon kha khi kho ki:kik kj:kua kk:kaz kl:kal km:khm
kmb kmr kn:kan ko:kor kok kos kpe kr:kau krc krl kro kru ks:kas ku:kur kum kut kv:kom kw:cor
ky:kir la:lat lad lah lam lb:ltz lez lg:lug li:lim ln:lin lo:lao lol loz lt:lit lu:lub lua lui
lun luo lus lv:lav mad mag mai mak man map mas mdf mdr men mey mg:mlg mga mh:mah mi:mao:mri mic
min mk:mac:mkd mkh ml:mal mn:mon mnc mni mno moh mos mr:mar ms:may:msa mt:mlt mun mus mwl mwr
my:bur:mya myn myv na:nau nah nai nan nap nb:nob nd:nde nds ne:nep new ng:ndo nia nic niu
nl:dut:nld nn:nno no:nor nog non nqo nr:nbl nso nub nv:nav nwc ny:nya nym nyn nyo nzi oc:oci
oj:oji om:orm or:ori os:oss osa ota oto pa:pan paa pag pal pam pap pau peo pes phi phn pi:pli
pl:pol pnb pon pra pro prs ps:pus pt:por qu:que raj rap rar rm:roh rn:run ro:rum:ron:mo roa rom
ru:rus rup rw:kin sa:san sad sah sai sal sam sas sat sc:srd scn sco sd:snd se:sme sel sem
sg:sag sga sgn sgs sh shn si:sin sid sio sit sk:slo:slk sl:slv sla sm:smo sma smi smj smn sms
sn:sna snk so:som sog son sq:alb:sqi sr:srp srn srr ss:ssw ssa st:sot su:sun suk sus sux sv:swe
sw:swa syc syr ta:tam tai te:tel tem ter tet tg:tgk th:tha ti:tir tig tiv tk:tuk tkl tl:tgl tlh
tli tmh tn:tsn to:ton tog tpi tr:tur ts:tso tsi tt:tat tts tum tup tut tvl tw:twi ty:tah tyv
udm ug:uig uga uk:ukr umb ur:urd uz:uzb uzn vai ve:ven vi:vie vo:vol vot wa:wln wak wal war was
wen wo:wol wuu xal xh:xho yao yap yi:yid:ji yo:yor ypk yue za:zha zap zbl zen zgh zh:chi:zho
znd zu:zul zun zza
""".split()) for code in group}
SIDECAR_SUFFIX = r"\.([a-z]{2,3})(\.sdh)?\.(srt|vtt|ass|ssa|sub|idx)"
STATES = ("planned", "queued", "running", "retry_wait", "blocked", "cancelled", "dead_letter")
SKIPS = ("auto_live_disabled", "subtitle_profile_disabled", "media_revision_changed",
         "channel_feed_without_explicit_profile")
PREFIX = "/data/Library/"
MAX_BYTES = 4 * 1024 * 1024


def require(condition):
    if not condition:
        raise ValueError("unverified evidence")


def timestamp(value):
    dt = datetime.fromisoformat(value.replace("Z", "+00:00"))
    require(dt.tzinfo is not None)
    # Job and history times are persisted at whole-second resolution.
    return int(dt.timestamp())


def obj(value):
    out = json.loads(value) if isinstance(value, str) else value
    require(isinstance(out, dict))
    return out


def selections(raw):
    items = json.loads(raw)
    require(isinstance(items, list) and 1 <= len(items) <= 100)
    batch = {}
    for item in items:
        require(set(item) == {"media_file_id", "catalog_item_id", "sha256", "stat_token"})
        mid = item["media_file_id"]
        require(mid not in batch and all(isinstance(s, str) and 0 < len(s) <= 512
                                         and s.isprintable() for s in item.values()))
        require(re.fullmatch("[0-9a-f]{64}", item["sha256"]))
        require(re.fullmatch(r"\d+(?::\d+){6}", item["stat_token"]))
        batch[mid] = item
    return batch


def revision(st):
    dev, ino, size, change, modified = st
    return ":".join(map(str, (dev, ino, *divmod(change, 10**9), size, modified)))


def checked_policy(values):
    require(isinstance(values, (list, tuple, set, frozenset)) and 0 < len(values) <= len(CODES))
    require(all(isinstance(code, str) and CODES.get(code) == code for code in values))
    require(len(set(values)) == len(values))
    return frozenset(values)


def profile_code(raw):
    # Stored profiles may use ISO aliases, scripts and regions. The worker
    # writes only canonical codes in job evidence and destination filenames.
    require(isinstance(raw, str) and raw.isascii() and len(raw) <= 255)
    parts = raw.lower().replace("_", "-").split("-")
    code = CODES[parts.pop(0)]
    if code == "zh" and parts and parts[0] in (
            "cmn", "yue", "nan", "wuu", "hak", "gan", "hsn", "cdo", "cjy", "cpx", "czh"):
        code = parts.pop(0)
    # Match the worker's suffix validation before dropping variants, extension
    # sequences and private-use subtags. Incomplete extensions fail closed.
    require(re.fullmatch(r"(?:-(?:[a-z]{2,3}|[0-9]{3}|[a-z0-9]{4,8}))*"
                         r"(?:-[0-9a-wy-z](?:-[a-z0-9]{2,8})+)*"
                         r"(?:-x(?:-[a-z0-9]{1,8})+)?", "".join("-" + p for p in parts)))
    return code


def language_policy(db, owner, live, allowed):
    if live and allowed is not None:
        # Pre-run DB profiles can be stale. Live evidence is never credited.
        return dict.fromkeys(allowed, "include")
    row = db.execute("""
        SELECT items_json FROM subtitle_language_profiles WHERE cutoff_lang IS NULL
          AND id=coalesce((SELECT profile_id FROM item_subtitle_profiles WHERE catalog_item_id=?),
                          (SELECT id FROM subtitle_language_profiles
                           WHERE is_default=1 ORDER BY created_at ASC LIMIT 1))
          AND NOT EXISTS (SELECT 1 FROM item_subtitle_profiles
                          WHERE catalog_item_id=? AND disabled IS NOT 0)
        """, (owner, owner)).fetchone()
    require(row)
    items = json.loads(row[0])
    require(isinstance(items, list) and 0 < len(items) <= len(CODES))
    policy = {}
    for slot in items:
        require(isinstance(slot, dict) and slot.get("forced", False) is False
                and slot.get("audio_exclude") is True)
        code, hi = profile_code(slot["lang"]), slot.get("hi", "exclude")
        require(code not in policy and hi in ("exclude", "include", "prefer", "only"))
        policy[code] = hi
    return {code: hi for code, hi in policy.items() if allowed is None or code in allowed}


def checked_languages(values, policy):
    require(isinstance(values, list) and 0 < len(values) <= len(policy)
            and all(code in policy for code in values) and len(set(values)) == len(values))
    return {code: policy[code] for code in values}


def bind_job(target, job, policy):
    detail = obj(job["detail_json"])
    dev, ino, size, c, cn, m, mn = map(int, target["stat_token"].split(":"))
    require(job["priority"] == 70 and not any(k in detail for k in ("action", "candidate", "source")))
    require(detail["media_fingerprint"] == dict(dev=dev, ino=ino, size_bytes=size,
                                                sha256=target["sha256"]))
    require(detail["file_revision"] == revision((dev, ino, size, c * 10**9 + cn, m * 10**9 + mn)))
    return checked_languages(detail["missing_languages"], policy)


def current_file(db, library, target, live):
    mid, cid = target["media_file_id"], target["catalog_item_id"]
    media = db.execute("""
        SELECT f.path,f.dev,f.ino,f.size_bytes,c.root_path FROM media_files f
        JOIN catalog_items c ON c.id=f.catalog_item_id AND c.kind IN ('tv','movie')
        WHERE f.id=? AND f.catalog_item_id=? AND f.superseded=0""", (mid, cid)).fetchone()
    require(media and media["root_path"])
    path = media["path"]
    require(path.startswith(PREFIX) and path.startswith(media["root_path"].rstrip("/") + "/"))
    require(not any(p.lower() in {"adult", "xxx", "whisparr"} for p in Path(path).parts))
    with opened(library, path[len(PREFIX):]) as (_, st):
        dev, ino, size, change, modified = st
        require(st[:3] == tuple(media[1:4]) and min(dev, ino, size) > 0)
        token = ":".join(map(str, (*st[:3], *divmod(change, 10**9), *divmod(modified, 10**9))))
        require(target["stat_token"] == token)
    if not live:
        require(db.execute("""SELECT 1 FROM media_file_revisions WHERE media_file_id=?
            AND sha256=? AND stat_token=?""", (mid, bytes.fromhex(target["sha256"]), token)).fetchone())
    return path, st


def receipt(db, job, video, name, sidecar, digest, lang, ext, sdh):
    mid, cid = job["media_file_id"], job["catalog_item_id"]
    tid, dest = mid + ":" + name, str(Path(video).with_name(name))
    start, end = timestamp(job["started_at"]), timestamp(job["finished_at"])
    raw = db.execute("SELECT value_json FROM kv_settings WHERE key=?",
                     ("publication.subtitle.v1." + dest,)).fetchone()
    require(raw)
    rec = obj(raw[0])
    require(rec["state"] == "committed" and not rec.get("hold_reason")
            and rec["job_id"] == job["id"] and rec["media_file_id"] == mid
            and rec["catalog_item_id"] == cid and rec["track_id"] == tid
            and rec["video_path"] == video and rec["dest_path"] == dest
            and rec["video_revision"] == obj(job["detail_json"])["file_revision"]
            and rec["dest_revision"] == revision(sidecar) and rec["staged_sha256"] == digest
            and start <= timestamp(rec["updated_at"]) <= end
            and re.fullmatch(r".+#claim-\d+", rec["owner"]))
    track = db.execute("""
        SELECT provider,provider_sub_id FROM subtitle_tracks WHERE id=? AND media_file_id=?
          AND catalog_item_id=? AND path=? AND language=? AND format=? AND forced=0
          AND hearing_impaired=? AND sha256=? AND size_bytes=?""",
        (tid, mid, cid, dest, lang, ext, sdh, digest, sidecar[2])).fetchone()
    require(track and track[0] in PROVIDERS and track[1])
    history = db.execute("""
        SELECT action,created_at,detail_json FROM subtitle_history WHERE media_file_id=?
          AND catalog_item_id=? AND language=? AND provider=? AND provider_sub_id=?
          AND forced=0 AND hearing_impaired=? AND action IN ('downloaded','upgraded')""",
        (mid, cid, lang, track[0], track[1], sdh))
    matches = [row[0] for row in history if start <= timestamp(row[1]) <= end
               and obj(row[2]).get("path") == dest]
    require(len(matches) == 1)
    require(matches[0] != "downloaded" or rec["old_existed"] is False)
    return matches[0], track[0]


def check_sidecar(db, library, job, video, name, live, languages):
    match = re.fullmatch(re.escape(Path(video).stem) + SIDECAR_SUFFIX, name)
    require(match)
    lang, sdh, ext = match.groups()
    require(lang in languages)
    require(languages[lang] != ("exclude" if sdh else "only"))
    relative = str(Path(video[len(PREFIX):]).with_name(name))
    with opened(library, relative) as (fd, initial):
        require(0 < initial[2] <= MAX_BYTES and os.fstat(fd).st_nlink == 1)
        with os.fdopen(os.dup(fd), "rb") as f:
            data = f.read(initial[2] + 1)
        require(len(data) == initial[2])
        digest = hashlib.sha256(data).hexdigest()
        outcome = None if live else receipt(
            db, job, video, name, initial, digest, lang, ext, bool(sdh))
        with opened(library, relative) as (_, after):
            require(initial == stamp(os.fstat(fd)) == after)
    return initial[:2], outcome


def diagnostics(messages, errors, reasons):
    # Never expose provider error bodies. They can contain URLs and credentials.
    if not any(messages):
        return
    for provider in PROVIDERS:
        if any(re.search(r"(?:^|;\s*)" + provider + ":", m.lower()) for m in messages):
            errors[provider] += 1
    text = " ".join(messages).lower()
    for category, pattern in (
        ("audio_review", "audio exclusion"), ("cooldown", "cooldown"),
        ("rate_limit", r"rate.limit|quota|\b429\b"), ("timeout", "timed out|timeout"),
        ("network", "network|http|connect"), ("revision", "media revision|file revision"),
    ):
        if re.search(pattern, text):
            reasons[category] += 1
            return
    reasons["other"] += 1


def report(db, library, batch, since, exported=None, *, allowed_languages=None):
    live = exported is not None
    allowed = checked_policy(allowed_languages) if allowed_languages is not None else None
    jobs = {}
    if live:
        for job in exported:
            mid = job.get("media_file_id")
            if mid in batch and job.get("id") == "bazarr:fetch:" + mid:
                require(mid not in jobs)
                jobs[mid] = job
    else:
        for mid in batch:
            row = db.execute("SELECT * FROM postprocess_jobs WHERE id=?", ("bazarr:fetch:" + mid,)).fetchone()
            if row:
                jobs[mid] = dict(row)

    outcomes, errors, sources, files, reasons = Counter(), Counter(), Counter(), Counter(), Counter()
    identities = set()
    verified_jobs = 0
    invalid = (ValueError, TypeError, KeyError, IndexError, OSError, AttributeError, OverflowError)
    for mid, target in batch.items():
        job = jobs.get(mid)
        if not job:
            outcomes["not_observed"] += 1
            continue
        try:
            require(job["module_id"] == "subtitles" and job["job_kind"] == "subtitle_fetch"
                    and job["media_file_id"] == mid and job["catalog_item_id"] == target["catalog_item_id"]
                    and job["dry_run"] == 0)
            if timestamp(job["updated_at"]) < since:
                outcomes["unchanged_since_start"] += 1
                continue
            policy = language_policy(db, target["catalog_item_id"], live, allowed)
            languages = bind_job(target, job, policy)
            state = job["status"]
            if state in STATES:
                diagnostics([job.get("last_error") or ""], errors, reasons)
                outcomes[state] += 1
                continue
            require(state == "succeeded" and not job["lease_owner"] and not job["lease_expires_at"]
                    and since <= timestamp(job["started_at"]) <= timestamp(job["finished_at"]))
            result = obj(job["result_json"])
            acquired, warnings = result.get("acquired"), result.get("errors", [])
            require(isinstance(warnings, list) and all(isinstance(w, str) for w in warnings))
            diagnostics(warnings, errors, reasons)
            skip = result.get("skipped")
            if skip and not acquired:
                outcomes[skip if skip in SKIPS else "skipped_other"] += 1
                continue
            video, initial = current_file(db, library, target, live)
            if result.get("status") == "all_slots_satisfied" and acquired == 0 and not warnings:
                outcomes["worker_reports_covered"] += 1
                continue
            require(isinstance(acquired, list) and len(set(acquired)) == len(acquired))
            if not acquired:
                outcomes["errors_without_install" if warnings else "no_acquisition_search_unconfirmed"] += 1
                continue
            # A retry can evaluate a newer profile. Only older results lack this evidence.
            if "evaluated_languages" in result:
                languages = checked_languages(result["evaluated_languages"], policy)
            checks = []
            for name in acquired:
                try:
                    checks.append(check_sidecar(db, library, job, video, name, live, languages))
                except invalid:
                    checks.append(None)
            with opened(library, video[len(PREFIX):]) as (_, final):
                require(final == initial)
        except invalid:
            outcomes["unbound_or_invalid"] += 1
            continue
        outcomes["acquired_and_skipped" if skip else "acquired_with_errors" if warnings
                 else "reported_acquisition"] += 1
        credited = False
        for check in checks:
            if not check or check[0] in identities:
                files["unverified"] += 1
                continue
            identities.add(check[0])
            if live:
                files["present_without_receipt"] += 1
            else:
                action, provider = check[1]
                files[action] += 1
                sources[provider] += 1
                credited = True
        verified_jobs += int(credited)
    return dict(mode="provisional" if live else "detached", selected=len(batch), jobs=outcomes,
                files=files, verified_installs=sum(sources.values()), jobs_with_verified_install=verified_jobs,
                verified_acquisitions=files["downloaded"], verified_upgrades=files["upgraded"],
                verified_by_provider=sources, jobs_with_provider_diagnostics=errors, diagnostics=reasons)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", required=True, type=Path)
    parser.add_argument("--manifest-sha256", help="Pinned digest if manifest is not named <sha256>.json")
    parser.add_argument("--since", required=True, help="Batch start in RFC3339, including time zone")
    parser.add_argument("--database", required=True, type=Path, help="Detached checkpointed copy")
    parser.add_argument("--library", type=Path, default=Path("/data/Library"))
    parser.add_argument("--jobs-stdin", action="store_true", help="Provisional API page, no verified totals")
    parser.add_argument("--allowed-languages", type=lambda value: value.split(","),
                        help="Comma-separated canonical language codes for this setup")
    args = parser.parse_args()
    for path in (args.database, args.manifest, args.library):
        require(path.resolve(strict=True) == path and os.statvfs(path).f_flag & os.ST_RDONLY)
    require(args.library.is_dir() and args.manifest.is_file() and args.manifest.stat().st_size <= 262144)
    raw = args.manifest.read_bytes()
    digest = hashlib.sha256(raw).hexdigest()
    require(digest == args.manifest_sha256 if args.manifest_sha256
            else args.manifest.name == digest + ".json")
    batch, since = selections(raw), timestamp(args.since)
    exported = None
    if args.jobs_stdin:
        payload = obj(json.loads(sys.stdin.buffer.read(32 * 1024 * 1024)))
        exported = payload["jobs"]
        require(isinstance(exported, list) and len(exported) <= 500)
    path = args.database
    require(path.is_file() and path.stat().st_nlink == 1)
    require(not any(os.path.lexists(str(path) + ext) for ext in ("-wal", "-shm", "-journal", ".cli.sock")))
    before = stamp(path.stat())
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro&immutable=1", uri=True)) as db:
        db.row_factory = sqlite3.Row
        db.executescript("PRAGMA query_only=ON; PRAGMA temp_store=MEMORY; PRAGMA trusted_schema=OFF;")
        result = report(db, args.library, batch, since, exported, allowed_languages=args.allowed_languages)
    require(stamp(path.stat()) == before)
    print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    try:
        main()
    except (OSError, sqlite3.Error, TypeError, AttributeError, ValueError, KeyError, OverflowError, RecursionError):
        sys.exit("Recovery report stopped. Check the read-only snapshot, manifest and job export.")
