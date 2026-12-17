#!/usr/bin/env python3
"""Offline P12-C native 6-issue CBZ trade acquisition verification driver.

Exercises a native 6-issue CBZ trade (``Collection`` parent + 6 indexed
``Issue`` nodes with homogeneous revision/language) through real ``monarr``
``interactive-search`` preview, ``grab``, and automatic reader-validated import
in an independent reader-only daemon with loopback Torznab + qBittorrent v2:
  1. Isolated private ``0700`` directories, config, SQLite DB, and environment
     with video, music, and *arr compat modules disabled.
  2. Native ``comic`` item + ``collection`` parent + 6 indexed ``issue`` nodes
     with homogeneous ``revision`` and ``language`` created via HTTP API.
  3. Auth guards, invalid ``interactive-search`` rejection, and explicit
     parent ``node_id`` preview returning exactly 6 canonical child ``node_ids``.
  4. Wrong single-issue, parent, partial, non-canonical, and stale/missing
     ``grab`` rejections with zero client adds, followed by approved exact
     6-node ``grab`` with a single qBittorrent add and ``monarr-...`` owner tag.
  5. Automatic reader-validated CBZ publication authorized across all 6 nodes,
     idempotent receipt, untouched seed bytes, read-only SQLite inspection, and
     post-restart retention without duplicate client adds or imports.

Usage:
    python3 scripts/verify_trade_acquisition.py --binary /absolute/path/to/monarr
"""

from __future__ import annotations

import json
import os
import secrets
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import verify_arr_backup as vb  # noqa: E402
import verify_music_import as vmi  # noqa: E402
import verify_reader_acquisition as vra  # noqa: E402
import verify_reader_check as vrc  # noqa: E402
import verify_reader_import as vri  # noqa: E402
import verify_torrent_archive as vta  # noqa: E402


TRADE_CASES: tuple[dict[str, Any], ...] = (
    {
        "label": "comic-trade-cbz",
        "kind": "comic",
        "title": "Saga",
        "year": 2012,
        "collection_title": "Vol. 1",
        "collection_index": 1,
        "issue_count": 6,
        "child_kind": "issue",
        "language": "en",
        "revision": "r1",
        "release_title": "Saga.Vol.1.TPB.2012.CBZ-EMPIRE",
        "filename": "Saga.Vol.1.TPB.2012.CBZ-EMPIRE.cbz",
        "subdir": "comics",
        "book_catalog": False,
        "illustrated_catalog": True,
        "builder": vrc.build_valid_cbz,
    },
)


def negative_trade_grab_cases(
    *,
    candidate: dict[str, Any],
    collection_id: str,
    issue_ids: list[str],
    policy_revision: str,
) -> tuple[tuple[str, dict[str, Any], tuple[int, ...]], ...]:
    """Build deterministic negative trade grab contract cases with exact HTTP codes."""
    return (
        (
            "grab_wrong_single_issue_rejected",
            {
                "candidate": candidate,
                "node_ids": [issue_ids[0]],
                "policy_revision": policy_revision,
                "instance_id": "origin",
            },
            (403,),
        ),
        (
            "grab_parent_collection_rejected",
            {
                "candidate": candidate,
                "node_ids": [collection_id],
                "policy_revision": policy_revision,
                "instance_id": "origin",
            },
            (403,),
        ),
        (
            "grab_partial_pack_rejected",
            {
                "candidate": candidate,
                "node_ids": issue_ids[:-1],
                "policy_revision": policy_revision,
                "instance_id": "origin",
            },
            (403,),
        ),
        (
            "grab_noncanonical_order_rejected",
            {
                "candidate": candidate,
                "node_ids": [issue_ids[1], issue_ids[0], *issue_ids[2:]],
                "policy_revision": policy_revision,
                "instance_id": "origin",
            },
            (403,),
        ),
        (
            "grab_stale_policy_revision",
            {
                "candidate": candidate,
                "node_ids": issue_ids,
                "policy_revision": "0" * 64,
                "instance_id": "origin",
            },
            (403,),
        ),
        (
            "grab_empty_policy_revision",
            {
                "candidate": candidate,
                "node_ids": issue_ids,
                "policy_revision": "",
                "instance_id": "origin",
            },
            (400,),
        ),
        (
            "grab_missing_policy_revision",
            {
                "candidate": candidate,
                "node_ids": issue_ids,
                "policy_revision": None,
                "instance_id": "origin",
            },
            (400,),
        ),
        (
            "grab_missing_node",
            {
                "candidate": candidate,
                "node_ids": ["missing-node"],
                "policy_revision": policy_revision,
                "instance_id": "origin",
            },
            (404,),
        ),
    )


ALLOWED_IMPORT_EFFECT_STATES: dict[str, str] = {
    "reserved": "reserved",
    "pending": "pending",
    "done": "done",
    "held": "held",
    "suppressed": "suppressed",
    "preview": "preview",
}

ALLOWED_IMPORT_EFFECT_REASONS: dict[str | None, str] = {
    None: "none",
    "email_disabled": "email_disabled",
    "retry": "retry",
    "smtp_unconfirmed": "smtp_unconfirmed",
    "owner_changed": "owner_changed",
    "unsupported": "unsupported",
    "policy_changed": "policy_changed",
}


def safe_import_effect_tokens(state: Any, reason: Any) -> tuple[str, str]:
    """Map import_effects state/reason to allowlisted static safe diagnostic tokens."""
    safe_state = (
        ALLOWED_IMPORT_EFFECT_STATES[state]
        if isinstance(state, str) and state in ALLOWED_IMPORT_EFFECT_STATES
        else "unknown_state"
    )
    if reason is None:
        safe_reason = "none"
    elif isinstance(reason, str) and reason in ALLOWED_IMPORT_EFFECT_REASONS:
        safe_reason = ALLOWED_IMPORT_EFFECT_REASONS[reason]
    else:
        safe_reason = "unknown_reason"
    return safe_state, safe_reason


def expected_import_publication_key(
    *,
    item_id: str,
    job_id: str,
    info_hash: str,
    seed_path: Path,
) -> str:
    """Build the exact kv_settings publication.import.v1 key for a bound acquisition."""
    return "publication.import.v1." + json.dumps(
        [item_id, job_id, info_hash, str(seed_path)],
        separators=(",", ":"),
    )


def validate_trade_import_effect(
    *,
    state: Any,
    reason: Any,
    attempts: Any,
    previous_effect: tuple[str, str | None] | None = None,
    label: str,
) -> tuple[str, str | None]:
    """Enforce legitimate terminal/pending import_effects outcomes without raw error leakage."""
    safe_state, safe_reason = safe_import_effect_tokens(state, reason)
    attempts_val = attempts if isinstance(attempts, int) else -1
    legitimate = attempts_val == 0 and (
        (state == "pending" and reason is None)
        or (state == "suppressed" and reason == "email_disabled")
    )
    if not legitimate:
        raise AssertionError(
            f"{label}: invalid import_effects outcome "
            f"state={safe_state} reason={safe_reason} attempts={attempts_val}"
        )
    if previous_effect == ("suppressed", "email_disabled") and (state, reason) != (
        "suppressed",
        "email_disabled",
    ):
        prev_state, prev_reason = safe_import_effect_tokens(
            previous_effect[0], previous_effect[1]
        )
        raise AssertionError(
            f"{label}: import_effects regressed across restart "
            f"prev_state={prev_state} prev_reason={prev_reason} "
            f"state={safe_state} reason={safe_reason}"
        )
    return state, reason


def validate_trade_publication_receipt(
    *,
    key: str,
    receipt: dict[str, Any],
    expected_key: str,
    item_id: str,
    kind: str,
    job_id: str,
    info_hash: str,
    issue_ids: list[str],
    expected_media_file_id: str,
    expected_dest_path: Path,
    expected_seed_path: Path,
    expected_seed_sha: str,
    expected_seed_size: int,
    label: str,
) -> None:
    """Strictly verify publication.import.v1 key and receipt JSON fields without raw payload dumps."""
    if key != expected_key:
        raise AssertionError(f"{label}: publication receipt key mismatch")
    if receipt.get("committed") is not True:
        raise AssertionError(f"{label}: publication receipt not committed")
    if receipt.get("binding") != job_id:
        raise AssertionError(f"{label}: publication receipt binding mismatch")
    if receipt.get("kind") != kind:
        raise AssertionError(f"{label}: publication receipt kind mismatch")
    if receipt.get("mode") != "copy":
        raise AssertionError(f"{label}: publication receipt mode mismatch")
    if receipt.get("rename") is not False or receipt.get("retire") is not False:
        raise AssertionError(f"{label}: publication receipt rename/retire flags mismatch")
    if receipt.get("companions") != []:
        raise AssertionError(f"{label}: publication receipt unexpected companions")

    node_ids = receipt.get("node_ids")
    if (
        not isinstance(node_ids, list)
        or len(node_ids) != len(issue_ids)
        or set(node_ids) != set(issue_ids)
    ):
        count = len(node_ids) if isinstance(node_ids, list) else -1
        raise AssertionError(
            f"{label}: publication receipt node_ids mismatch count={count}"
        )

    file_obj = receipt.get("file") if isinstance(receipt.get("file"), dict) else {}
    if (
        file_obj.get("id") != expected_media_file_id
        or file_obj.get("catalog_item_id") != item_id
        or (file_obj.get("source_info_hash") or "").lower() != info_hash
        or file_obj.get("size_bytes") != expected_seed_size
        or not isinstance(file_obj.get("path"), str)
        or Path(file_obj["path"]).resolve() != expected_dest_path.resolve()
    ):
        raise AssertionError(f"{label}: publication receipt file metadata mismatch")

    video_obj = receipt.get("video") if isinstance(receipt.get("video"), dict) else {}
    if (
        not isinstance(video_obj.get("source"), str)
        or Path(video_obj["source"]).resolve() != expected_seed_path.resolve()
        or not isinstance(video_obj.get("destination"), str)
        or Path(video_obj["destination"]).resolve() != expected_dest_path.resolve()
        or (video_obj.get("sha256") or "").lower() != expected_seed_sha.lower()
    ):
        raise AssertionError(f"{label}: publication receipt video metadata mismatch")


def assert_sqlite_trade_state(
    db_path: Path,
    *,
    item_id: str,
    kind: str,
    collection_id: str,
    issue_ids: list[str],
    info_hash: str,
    job_id: str,
    release_title: str,
    expected_media_file_id: str,
    expected_dest_path: Path,
    expected_seed_path: Path,
    expected_seed_sha: str,
    expected_seed_size: int,
    previous_effect: tuple[str, str | None] | None = None,
    label: str,
) -> tuple[str, str | None]:
    """Verify exact 6-node CBZ trade SQLite persistence and idempotent receipt."""
    assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)], (
        f"{label}: SQLite quick_check failed"
    )

    mf_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT id, path, catalog_item_id, lower(coalesce(source_info_hash, '')), superseded "
        "FROM media_files WHERE catalog_item_id=? ORDER BY id",
        (item_id,),
    )
    assert len(mf_rows) == 1, f"{label}: expected 1 media_files row, got {len(mf_rows)}"
    mf_id, mf_path, cid, src_hash, sup = mf_rows[0]
    assert mf_id == expected_media_file_id, f"{label}: media_file_id mismatch"
    assert Path(mf_path).resolve() == expected_dest_path.resolve(), (
        f"{label}: media_files path mismatch"
    )
    assert cid == item_id and src_hash == info_hash and sup == 0, (
        f"{label}: media_files metadata mismatch"
    )

    detail_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT media_file_id, node_ids_json FROM media_file_details WHERE media_file_id=?",
        (mf_id,),
    )
    assert len(detail_rows) == 1 and detail_rows[0][0] == mf_id, (
        f"{label}: expected 1 media_file_details row, got {detail_rows}"
    )
    assert json.loads(detail_rows[0][1]) == issue_ids, (
        f"{label}: media_file_details node_ids_json mismatch: {detail_rows[0][1]}"
    )

    node_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT id, node_kind, status FROM catalog_nodes WHERE catalog_item_id=? "
        "ORDER BY CASE WHEN parent_node_id IS NULL THEN 0 ELSE 1 END, index_number",
        (item_id,),
    )
    expected_nodes = [(collection_id, "collection", "wanted")] + [
        (nid, "issue", "available") for nid in issue_ids
    ]
    assert node_rows == expected_nodes, f"{label}: unexpected catalog_nodes: {node_rows}"

    attempt_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT job_id, driver, instance_id, lower(info_hash), explicit_owner, accepted_at, ended_at "
        "FROM torrent_attempts WHERE lower(info_hash)=?",
        (info_hash,),
    )
    assert len(attempt_rows) == 1, f"{label}: expected 1 torrent_attempts row"
    db_job_id, drv, inst, db_hash, exp_owner, acc_at, end_at = attempt_rows[0]
    assert (
        db_job_id == job_id
        and drv == "qbittorrent"
        and inst == "origin"
        and db_hash == info_hash
        and exp_owner == 1
        and acc_at is not None
        and end_at is None
    ), f"{label}: torrent_attempts mismatch"

    binding_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT state, attempt_id FROM transfer_bindings "
        "WHERE id=? AND lower(info_hash)=? AND indexer_id='fixture' "
        "AND catalog_item_id=? AND release_title=?",
        (job_id, info_hash, item_id, release_title),
    )
    assert binding_rows == [("seeding", job_id)], (
        f"{label}: transfer_bindings mismatch: {binding_rows}"
    )

    grab_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT outcome FROM grab_history "
        "WHERE lower(info_hash)=? AND catalog_item_id=? AND release_title=? AND indexer_id='fixture'",
        (info_hash, item_id, release_title),
    )
    assert grab_rows == [("snatched",)], f"{label}: grab_history mismatch: {grab_rows}"

    effect_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT media_file_id, catalog_item_id, kind, state, reason, attempts "
        "FROM import_effects WHERE media_file_id=?",
        (mf_id,),
    )
    if len(effect_rows) != 1 or effect_rows[0][:3] != (mf_id, item_id, kind):
        raise AssertionError(
            f"{label}: import_effects row count or identity mismatch count={len(effect_rows)}"
        )
    item_effect_count = vb.query_sqlite_ro(
        db_path,
        "SELECT COUNT(*) FROM import_effects WHERE catalog_item_id=?",
        (item_id,),
    )
    assert item_effect_count == [(1,)], (
        f"{label}: expected 1 import_effects row for item, got {item_effect_count}"
    )
    effect_outcome = validate_trade_import_effect(
        state=effect_rows[0][3],
        reason=effect_rows[0][4],
        attempts=effect_rows[0][5],
        previous_effect=previous_effect,
        label=label,
    )

    expected_pub_key = expected_import_publication_key(
        item_id=item_id,
        job_id=job_id,
        info_hash=info_hash,
        seed_path=expected_seed_path,
    )
    pub_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT key, value_json FROM kv_settings WHERE key LIKE 'publication.import.v1.%' "
        "AND json_extract(value_json, '$.file.catalog_item_id')=?",
        (item_id,),
    )
    if len(pub_rows) != 1:
        raise AssertionError(
            f"{label}: expected 1 publication receipt row, got count={len(pub_rows)}"
        )
    pub_key, pub_value_raw = pub_rows[0]
    try:
        pub_receipt = json.loads(pub_value_raw)
    except Exception as exc:
        raise AssertionError(f"{label}: publication receipt invalid json") from exc
    if not isinstance(pub_receipt, dict):
        raise AssertionError(f"{label}: publication receipt must be a JSON object")
    validate_trade_publication_receipt(
        key=pub_key,
        receipt=pub_receipt,
        expected_key=expected_pub_key,
        item_id=item_id,
        kind=kind,
        job_id=job_id,
        info_hash=info_hash,
        issue_ids=issue_ids,
        expected_media_file_id=mf_id,
        expected_dest_path=expected_dest_path,
        expected_seed_path=expected_seed_path,
        expected_seed_sha=expected_seed_sha,
        expected_seed_size=expected_seed_size,
        label=label,
    )
    return effect_outcome


def assert_trade_provenance_and_files(
    *,
    port: int,
    auth_token: str,
    secrets_and_paths: list[str],
    item_id: str,
    issue_ids: list[str],
    expected_root: Path,
    item_title: str,
    seed_path: Path,
    seed_bytes: bytes,
    seed_sha: str,
    info_hash: str,
    expected_file_id: str | None = None,
    expected_dest_path: Path | None = None,
    label: str,
) -> tuple[str, Path]:
    """Verify API provenance across all 6 nodes, published CBZ bytes, and untouched seed."""
    prov, _ = vmi.api_bearer(
        port,
        "GET",
        f"/api/v1/library/{item_id}/provenance",
        auth_token,
        secrets_and_paths,
        route_template="/api/v1/library/{id}/provenance",
    )
    item = prov.get("item") or {}
    assert item.get("status") == "available", f"{label}: unexpected item status: {item.get('status')}"
    cov = prov.get("coverage") or {}
    files = prov.get("files") or []
    assert cov.get("complete") is True, f"{label}: expected coverage.complete=True: {cov}"
    assert set(cov.get("covered") or []) == set(issue_ids) and len(cov.get("covered") or []) == len(
        issue_ids
    ), f"{label}: unexpected covered: {cov}"
    assert (cov.get("missing") or []) == [], f"{label}: unexpected missing: {cov}"
    assert len(files) == 1, f"{label}: expected 1 provenance file, got {len(files)}"

    file_entry = files[0]
    assert (file_entry.get("source_info_hash") or "").lower() == info_hash, (
        f"{label}: source_info_hash mismatch"
    )
    mf_id = file_entry["media_file_id"]
    dest_path = Path(file_entry["path"])
    if expected_file_id is not None:
        assert mf_id == expected_file_id, f"{label}: media_file_id changed across restart"
    if expected_dest_path is not None:
        assert dest_path.resolve() == expected_dest_path.resolve(), (
            f"{label}: dest_path changed across restart"
        )

    assert dest_path.is_file(), f"{label}: destination file missing"
    assert dest_path.resolve().is_relative_to(expected_root.resolve()), (
        f"{label}: destination outside expected root"
    )
    assert vb.sha256_file(dest_path) == seed_sha and dest_path.read_bytes() == seed_bytes, (
        f"{label}: published bytes differ from seed"
    )
    assert seed_path.is_file() and vb.sha256_file(seed_path) == seed_sha, (
        f"{label}: original seed modified or removed"
    )

    lib_files = vri.list_files_under(expected_root / item_title)
    assert len(lib_files) == 1 and lib_files[0].resolve() == dest_path.resolve(), (
        f"{label}: unexpected library files: {len(lib_files)}"
    )
    return mf_id, dest_path


def verify_trade_acquisition_case(binary: str, case: dict[str, Any]) -> None:
    """Run one parametric 6-issue CBZ trade acquisition + auto-import + restart trial."""
    label = case["label"]
    active_children: list[Any] = []
    root: Path | None = None
    fixture: vta.LoopbackQbitTorznabFixture | None = None
    try:
        root = Path(tempfile.mkdtemp(prefix=f"monarr-trade-acq-{label}-")).resolve()
        os.chmod(root, 0o700)

        home_dir = root / "home"
        tmp_dir = root / "tmp"
        cwd_dir = root / "cwd"
        data_dir = root / "data"
        dl_root = root / "downloads"
        media_root = root / "media"
        book_root = media_root / "books"
        tv_root = media_root / "tv"
        movie_root = media_root / "movies"
        music_root = media_root / "music"
        staging_dir = root / "staging"
        for folder in (
            home_dir,
            tmp_dir,
            cwd_dir,
            data_dir,
            dl_root,
            book_root,
            book_root / "comics",
            book_root / "manga",
            tv_root,
            movie_root,
            music_root,
            staging_dir,
        ):
            folder.mkdir(parents=True, exist_ok=True)
            os.chmod(folder, 0o700)

        db_path = data_dir / "monarr.db"
        cfg_path = root / "monarr.toml"
        port = vb.free_loopback_port()
        auth_token = secrets.token_hex(32)
        bad_token = secrets.token_hex(32)
        env = vb.private_env(tmp_dir, home_dir)

        private_secrets_and_paths = [
            auth_token,
            bad_token,
            str(db_path),
            str(data_dir),
            str(home_dir),
            str(tmp_dir),
            str(cwd_dir),
            str(staging_dir),
            str(cfg_path),
        ]
        auth_secrets_and_paths = private_secrets_and_paths + [str(root)]

        release_title = case["release_title"]
        filename = case["filename"]
        seed_path = dl_root / release_title / filename
        seed_path.parent.mkdir(parents=True, exist_ok=True)
        case["builder"](seed_path)
        seed_bytes = seed_path.read_bytes()
        seed_sha = vb.sha256_file(seed_path)
        torrent_bytes, info_hash = vta.build_pack_torrent(
            release_title, [(filename, seed_bytes)]
        )

        fixture = vta.LoopbackQbitTorznabFixture(
            pack_title=release_title,
            torrent_bytes=torrent_bytes,
            info_hash=info_hash,
            save_path=dl_root,
            file_entries=[(filename, len(seed_bytes))],
        )
        fixture.start()

        vra.write_reader_acquisition_config(
            cfg_path,
            data_dir=data_dir,
            db_path=db_path,
            dl_root=dl_root,
            book_root=book_root,
            tv_root=tv_root,
            movie_root=movie_root,
            music_root=music_root,
            staging_dir=staging_dir,
            port=port,
            fixture_port=fixture.port,
            auth_token=auth_token,
            book_catalog=case["book_catalog"],
            illustrated_catalog=case["illustrated_catalog"],
        )

        proc = vb.boot_monarr(binary, cfg_path, port, env, cwd_dir, active_children)

        # 1. Create comic item, Collection parent, and 6 homogeneous indexed issues.
        expected_root = book_root / case["subdir"] if case["subdir"] else book_root
        item, _ = vmi.api_bearer(
            port,
            "POST",
            "/api/v1/library",
            auth_token,
            private_secrets_and_paths,
            payload={
                "kind": case["kind"],
                "title": case["title"],
                "year": case["year"],
                "monitored": True,
            },
            expected=(201,),
            route_template="/api/v1/library",
        )
        item_id = item["id"]
        assert isinstance(item_id, str) and item_id.strip(), (
            f"{label}: created item missing valid id"
        )
        assert Path(item["root_path"]).resolve() == expected_root.resolve(), (
            f"{label}: unexpected item root_path"
        )

        homogeneous_meta = {"language": case["language"], "revision": case["revision"]}
        col_node, _ = vmi.api_bearer(
            port,
            "POST",
            f"/api/v1/library/{item_id}/nodes",
            auth_token,
            private_secrets_and_paths,
            payload={
                "node_kind": "collection",
                "title": case["collection_title"],
                "index_number": case["collection_index"],
                "monitored": True,
                "status": "wanted",
                "domain_meta": homogeneous_meta,
            },
            expected=(201,),
            route_template="/api/v1/library/{id}/nodes",
        )
        collection_id = col_node["id"]
        assert isinstance(collection_id, str) and collection_id.strip(), (
            f"{label}: created collection node missing valid id"
        )

        issue_ids: list[str] = []
        for idx in range(1, case["issue_count"] + 1):
            child, _ = vmi.api_bearer(
                port,
                "POST",
                f"/api/v1/library/{item_id}/nodes",
                auth_token,
                private_secrets_and_paths,
                payload={
                    "node_kind": case["child_kind"],
                    "parent_node_id": collection_id,
                    "title": f"Issue {idx}",
                    "index_number": idx,
                    "monitored": True,
                    "status": "wanted",
                    "domain_meta": homogeneous_meta,
                },
                expected=(201,),
                route_template="/api/v1/library/{id}/nodes",
            )
            cid = child["id"]
            assert isinstance(cid, str) and cid.strip(), (
                f"{label}: issue {idx} missing valid id"
            )
            assert child.get("catalog_item_id") == item_id, (
                f"{label}: issue {idx} catalog_item_id mismatch"
            )
            assert child.get("parent_node_id") == collection_id, (
                f"{label}: issue {idx} parent_node_id mismatch"
            )
            issue_ids.append(cid)
        assert len(set(issue_ids)) == case["issue_count"] == 6, (
            f"{label}: expected 6 distinct issue IDs"
        )

        # 2. Auth guards and ambiguous/invalid interactive-search rejections.
        vmi.assert_auth_rejected(
            port,
            "POST",
            f"/api/v1/library/{item_id}/interactive-search",
            bad_token,
            auth_secrets_and_paths,
            payload={"node_id": collection_id, "user_invoked": True},
            route_template="/api/v1/library/{id}/interactive-search",
        )
        vmi.assert_auth_rejected(
            port,
            "POST",
            f"/api/v1/library/{item_id}/grab",
            bad_token,
            auth_secrets_and_paths,
            payload={"node_ids": issue_ids},
            route_template="/api/v1/library/{id}/grab",
        )

        for case_name, payload, expected_codes in vra.NEGATIVE_INTERACTIVE_SEARCH_CASES:
            vra._api_bearer_case(
                label=label,
                case_name=case_name,
                port=port,
                method="POST",
                path=f"/api/v1/library/{item_id}/interactive-search",
                auth_token=auth_token,
                secrets_and_paths=private_secrets_and_paths,
                payload=payload,
                expected=expected_codes,
                route_template="/api/v1/library/{id}/interactive-search",
            )
        assert fixture.add_calls == 0 and not fixture.owner_tags, (
            f"{label}: invalid interactive-search must not dispatch to client"
        )

        # 3. Preview via interactive-search with explicit Collection parent node_id -> 6 child ids.
        search, _ = vmi.api_bearer(
            port,
            "POST",
            f"/api/v1/library/{item_id}/interactive-search",
            auth_token,
            private_secrets_and_paths,
            payload={"node_id": collection_id, "user_invoked": True},
            expected=(200,),
            route_template="/api/v1/library/{id}/interactive-search",
        )
        assert not (search.get("errors") or []), (
            f"{label}: interactive-search errors: {search.get('errors')}"
        )
        matches = [
            r
            for r in (search.get("results") or [])
            if (r.get("candidate") or {}).get("title") == release_title
        ]
        assert len(matches) == 1, f"{label}: expected 1 matching candidate, got {len(matches)}"
        row = matches[0]
        assert row.get("approved") is True, f"{label}: expected approved candidate"
        assert row.get("title_matched") is True, f"{label}: expected title_matched=True"
        assert (row.get("candidate") or {}).get("protocol") == "torrent"
        assert row.get("target_node_ids") == issue_ids and len(issue_ids) == 6, (
            f"{label}: unexpected target_node_ids: {row.get('target_node_ids')}"
        )
        policy_revision = row.get("policy_revision") or ""
        assert len(policy_revision) == 64 and all(
            ch in "0123456789abcdef" for ch in policy_revision
        ), f"{label}: invalid policy_revision"

        # 4. Wrong single, parent, partial, non-canonical, and stale/missing grabs -> zero adds.
        for case_name, payload, expected_codes in negative_trade_grab_cases(
            candidate=row["candidate"],
            collection_id=collection_id,
            issue_ids=issue_ids,
            policy_revision=policy_revision,
        ):
            vra._api_bearer_case(
                label=label,
                case_name=case_name,
                port=port,
                method="POST",
                path=f"/api/v1/library/{item_id}/grab",
                auth_token=auth_token,
                secrets_and_paths=private_secrets_and_paths,
                payload=payload,
                expected=expected_codes,
                route_template="/api/v1/library/{id}/grab",
            )
        assert fixture.add_calls == 0 and not fixture.owner_tags, (
            f"{label}: rejected grab must not dispatch to client"
        )
        print(f"PASS {label}_preview_and_negative_guards", flush=True)

        # 5. Approved exact 6-issue grab with policy_revision -> single client acquisition.
        grab, _ = vmi.api_bearer(
            port,
            "POST",
            f"/api/v1/library/{item_id}/grab",
            auth_token,
            private_secrets_and_paths,
            payload={
                "candidate": row["candidate"],
                "node_ids": issue_ids,
                "policy_revision": policy_revision,
                "instance_id": "origin",
            },
            expected=(200,),
            route_template="/api/v1/library/{id}/grab",
        )
        assert (grab.get("info_hash") or "").lower() == info_hash, (
            f"{label}: grab info_hash mismatch"
        )
        attempt = grab.get("attempt") or {}
        assert attempt.get("instance_id") == "origin", f"{label}: grab instance_id mismatch"
        job_id = attempt.get("job_id")
        assert isinstance(job_id, str) and job_id, f"{label}: missing grab attempt job_id"
        assert fixture.add_calls == 1 and fixture.owner_tags == [f"monarr-{job_id}"], (
            f"{label}: expected 1 client add with exact owner tag"
        )

        # 6. Wait for loopback qBittorrent completion and validated CBZ publication across 6 nodes.
        def import_ready() -> dict[str, Any] | None:
            prov_obj, _ = vmi.api_bearer(
                port,
                "GET",
                f"/api/v1/library/{item_id}/provenance",
                auth_token,
                private_secrets_and_paths,
                route_template="/api/v1/library/{id}/provenance",
            )
            cov = prov_obj.get("coverage") or {}
            files = prov_obj.get("files") or []
            if (
                cov.get("complete") is True
                and set(cov.get("covered") or []) == set(issue_ids)
                and len(files) == 1
            ):
                return prov_obj
            return None

        vb.wait_for(import_ready, timeout=30.0)
        mf_id, dest_path = assert_trade_provenance_and_files(
            port=port,
            auth_token=auth_token,
            secrets_and_paths=private_secrets_and_paths,
            item_id=item_id,
            issue_ids=issue_ids,
            expected_root=expected_root,
            item_title=case["title"],
            seed_path=seed_path,
            seed_bytes=seed_bytes,
            seed_sha=seed_sha,
            info_hash=info_hash,
            label=f"{label}:before_restart",
        )
        nodes_after, _ = vmi.api_bearer(
            port,
            "GET",
            f"/api/v1/library/{item_id}/nodes",
            auth_token,
            private_secrets_and_paths,
            route_template="/api/v1/library/{id}/nodes",
        )
        node_statuses = {n["id"]: n["status"] for n in nodes_after}
        expected_statuses = {collection_id: "wanted", **{nid: "available" for nid in issue_ids}}
        assert node_statuses == expected_statuses, (
            f"{label}: unexpected node statuses: {node_statuses}"
        )
        print(f"PASS {label}_grab_and_validated_publication", flush=True)

        # 7. Stop daemon, inspect DB read-only, restart, and verify surviving IDs/provenance.
        vb.stop_monarr(proc, active_children)
        before_effect = assert_sqlite_trade_state(
            db_path,
            item_id=item_id,
            kind=case["kind"],
            collection_id=collection_id,
            issue_ids=issue_ids,
            info_hash=info_hash,
            job_id=job_id,
            release_title=release_title,
            expected_media_file_id=mf_id,
            expected_dest_path=dest_path,
            expected_seed_path=seed_path,
            expected_seed_sha=seed_sha,
            expected_seed_size=len(seed_bytes),
            label=f"{label}:before_restart",
        )

        proc = vb.boot_monarr(binary, cfg_path, port, env, cwd_dir, active_children)

        def transfer_ready() -> list[dict[str, Any]] | None:
            tr_resp, _ = vmi.api_bearer(
                port,
                "GET",
                "/api/v1/transfers",
                auth_token,
                private_secrets_and_paths,
                route_template="/api/v1/transfers",
            )
            matched = [
                r
                for r in (tr_resp.get("transfers") or [])
                if isinstance(r, dict)
                and r.get("instance_id") == "origin"
                and (r.get("info_hash") or "").lower() == info_hash
            ]
            return matched if len(matched) == 1 else None

        vb.wait_for(transfer_ready, timeout=20.0)
        time.sleep(1.5)

        assert_trade_provenance_and_files(
            port=port,
            auth_token=auth_token,
            secrets_and_paths=private_secrets_and_paths,
            item_id=item_id,
            issue_ids=issue_ids,
            expected_root=expected_root,
            item_title=case["title"],
            seed_path=seed_path,
            seed_bytes=seed_bytes,
            seed_sha=seed_sha,
            info_hash=info_hash,
            expected_file_id=mf_id,
            expected_dest_path=dest_path,
            label=f"{label}:after_restart",
        )
        assert fixture.add_calls == 1, f"{label}: duplicate client add after restart"

        vb.stop_monarr(proc, active_children)
        assert_sqlite_trade_state(
            db_path,
            item_id=item_id,
            kind=case["kind"],
            collection_id=collection_id,
            issue_ids=issue_ids,
            info_hash=info_hash,
            job_id=job_id,
            release_title=release_title,
            expected_media_file_id=mf_id,
            expected_dest_path=dest_path,
            expected_seed_path=seed_path,
            expected_seed_sha=seed_sha,
            expected_seed_size=len(seed_bytes),
            previous_effect=before_effect,
            label=f"{label}:after_restart",
        )
        assert list(staging_dir.iterdir()) == [], f"{label}: unexpected files in staging"
        print(f"PASS {label}_post_restart_retained", flush=True)
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        if fixture is not None:
            fixture.stop()
        vb.cleanup_tempdir(root)


def verify_trade_acquisition_helpers_regression() -> None:
    """Focused offline regression for parametric trade cases, contract codes, and config."""
    assert len(TRADE_CASES) == 1
    case = TRADE_CASES[0]
    assert case["kind"] == "comic" and case["issue_count"] == 6
    assert case["title"] == "Saga" and case["collection_index"] == 1
    assert case["language"] and case["revision"]

    issue_ids = [f"iss-{n}" for n in range(1, 7)]
    grab_cases = negative_trade_grab_cases(
        candidate={"title": case["release_title"]},
        collection_id="col-1",
        issue_ids=issue_ids,
        policy_revision="a" * 64,
    )
    grab_expectations = {name: expected for name, _payload, expected in grab_cases}
    assert grab_expectations == {
        "grab_wrong_single_issue_rejected": (403,),
        "grab_parent_collection_rejected": (403,),
        "grab_partial_pack_rejected": (403,),
        "grab_noncanonical_order_rejected": (403,),
        "grab_stale_policy_revision": (403,),
        "grab_empty_policy_revision": (400,),
        "grab_missing_policy_revision": (400,),
        "grab_missing_node": (404,),
    }
    for _name, _payload, expected in grab_cases:
        assert len(expected) == 1

    with tempfile.TemporaryDirectory(prefix="monarr-trade-acq-reg-") as raw_tmp:
        root = Path(raw_tmp).resolve()
        os.chmod(root, 0o700)
        cfg_path = root / "monarr.toml"
        vra.write_reader_acquisition_config(
            cfg_path,
            data_dir=root / "data",
            db_path=root / "data" / "monarr.db",
            dl_root=root / "downloads",
            book_root=root / "books",
            tv_root=root / "tv",
            movie_root=root / "movies",
            music_root=root / "music",
            staging_dir=root / "staging",
            port=18080,
            fixture_port=19090,
            auth_token="test-token",
            book_catalog=case["book_catalog"],
            illustrated_catalog=case["illustrated_catalog"],
        )
        cfg_text = cfg_path.read_text(encoding="utf-8")
        assert "media_tv = false" in cfg_text
        assert "media_movies = false" in cfg_text
        assert "music_catalog = false" in cfg_text
        assert "indexers = true" in cfg_text
        assert "bt_external = true" in cfg_text
        assert "auto_import_on_complete = true" in cfg_text
        assert "book_catalog = false" in cfg_text
        assert "illustrated_catalog = true" in cfg_text

        assert safe_import_effect_tokens("suppressed", "email_disabled") == (
            "suppressed",
            "email_disabled",
        )
        assert safe_import_effect_tokens("pending", None) == ("pending", "none")
        assert safe_import_effect_tokens("raw_err", "raw_payload") == (
            "unknown_state",
            "unknown_reason",
        )

        assert validate_trade_import_effect(
            state="pending",
            reason=None,
            attempts=0,
            label="reg_pending",
        ) == ("pending", None)
        suppressed = validate_trade_import_effect(
            state="suppressed",
            reason="email_disabled",
            attempts=0,
            previous_effect=("pending", None),
            label="reg_suppressed",
        )
        assert suppressed == ("suppressed", "email_disabled")
        assert validate_trade_import_effect(
            state="suppressed",
            reason="email_disabled",
            attempts=0,
            previous_effect=suppressed,
            label="reg_suppressed_retained",
        ) == ("suppressed", "email_disabled")

        for bad_state, bad_reason, bad_attempts, prev in (
            ("done", None, 0, None),
            ("reserved", None, 0, None),
            ("held", "smtp_unconfirmed", 0, None),
            ("held", "owner_changed", 0, None),
            ("pending", "retry", 1, None),
            ("suppressed", "unsupported", 0, None),
            ("pending", None, 0, ("suppressed", "email_disabled")),
            ("weird_raw_state", "secret_raw_payload", 0, None),
        ):
            try:
                validate_trade_import_effect(
                    state=bad_state,
                    reason=bad_reason,
                    attempts=bad_attempts,
                    previous_effect=prev,
                    label="reg_bad",
                )
            except AssertionError as exc:
                msg = str(exc)
                assert "weird_raw_state" not in msg
                assert "secret_raw_payload" not in msg
            else:
                raise AssertionError("expected invalid import_effects outcome to fail")

        seed_path = root / "downloads" / case["release_title"] / case["filename"]
        dest_path = root / "books" / "comics" / case["title"] / "part-01" / case["filename"]
        pub_key = expected_import_publication_key(
            item_id="item-1",
            job_id="job-1",
            info_hash="abcd" * 10,
            seed_path=seed_path,
        )
        assert pub_key == (
            'publication.import.v1.["item-1","job-1",'
            f'"{("abcd" * 10)}","{seed_path}"]'
        )
        receipt = {
            "committed": True,
            "binding": "job-1",
            "kind": "comic",
            "mode": "copy",
            "rename": False,
            "retire": False,
            "companions": [],
            "node_ids": sorted(issue_ids),
            "file": {
                "id": "mf-1",
                "catalog_item_id": "item-1",
                "path": str(dest_path),
                "source_info_hash": "abcd" * 10,
                "size_bytes": 1234,
            },
            "video": {
                "source": str(seed_path),
                "destination": str(dest_path),
                "sha256": "ef" * 32,
            },
        }
        validate_trade_publication_receipt(
            key=pub_key,
            receipt=receipt,
            expected_key=pub_key,
            item_id="item-1",
            kind="comic",
            job_id="job-1",
            info_hash="abcd" * 10,
            issue_ids=issue_ids,
            expected_media_file_id="mf-1",
            expected_dest_path=dest_path,
            expected_seed_path=seed_path,
            expected_seed_sha="ef" * 32,
            expected_seed_size=1234,
            label="reg_pub_ok",
        )


def main(argv: list[str] | None = None) -> int:
    args = vb.parse_args(sys.argv[1:] if argv is None else argv)
    binary = vb.validate_environment(args.binary)
    os.umask(0o077)
    verify_trade_acquisition_helpers_regression()
    for case in TRADE_CASES:
        verify_trade_acquisition_case(binary, case)
    print("PASS all_trade_acquisition_e2e_checks", flush=True)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
