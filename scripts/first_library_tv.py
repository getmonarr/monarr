"""Self-contained TV-only offline trial helper for verify_first_library.py."""

import hashlib
import json
import os
import subprocess as sp
import time
import tomllib
import unittest
from pathlib import Path
from urllib.parse import urlencode


def assert_compat_disabled(raw, admin):
    """Assert all compatibility routes return 404 when disabled."""
    auth_hdr = {"Authorization": "Bearer " + admin}
    for name, method, path in (
        ("sonarr", "GET", "/sonarr/api/v3/system/status"),
        ("radarr", "GET", "/radarr/api/v3/system/status"),
        ("seerr", "GET", "/seerr/api/v1/status"),
        ("torznab", "GET", "/torznab/all/api?t=caps"),
        ("sabnzbd", "POST", "/sabnzbd/api"),
        ("nzbget", "POST", "/nzbget/jsonrpc"),
    ):
        headers = {**auth_hdr, "Content-Type": "application/json"} if method == "POST" else auth_hdr
        body = b"{}" if method == "POST" else None
        status, _, _ = raw(8787, method, path, body, headers)
        print("compat probe", name, status, flush=True)
        assert status == 404, (name, method, path, status)
    print("PASS compatibility routes disabled", flush=True)


def tv_policy_digest(query):
    """Hash binary and TV policy tables after daemon stop."""
    snapshot = {
        "binary": hashlib.sha256(Path("monarr").read_bytes()).hexdigest(),
        "profiles": query("SELECT title,quality_profile FROM catalog_items ORDER BY title"),
    }
    assert snapshot["profiles"] == [("Night Ferry", "hd-bluray-web")]
    for table in (
        "quality_profiles",
        "custom_formats",
        "quality_definitions",
        "delay_profiles",
        "release_profiles",
    ):
        snapshot[table] = sorted(query(f"SELECT * FROM {table}"), key=repr)
    return hashlib.sha256(json.dumps(snapshot, sort_keys=True).encode()).hexdigest()


def check_tv_publications(ctx, initial, final, before, after):
    """Verify TV-only client slots, ownership, scoring, history, and media mappings."""
    query = ctx["query"]
    docs = ctx["docs"]
    titles = ctx["titles"]
    scores = ctx["scores"]
    qualities = ctx["qualities"]
    policy_revisions = ctx["policy_revisions"]
    tv = ctx["tv"]

    live = ctx["qb_labels"]()
    assert len(live) == len(titles)
    for key in titles:
        _, torrent_hash = docs[key]
        ctx["check_slots"](ctx["owner"], key)
        (job_id,), = query(
            """SELECT job_id FROM torrent_attempts
               WHERE driver='qbittorrent' AND instance_id='origin' AND info_hash=?
                 AND accepted_at IS NOT NULL AND generation=1 AND explicit_owner=1
                 AND ended_at IS NULL""",
            (torrent_hash,),
        )
        assert "monarr-" + job_id in live[torrent_hash]
        binding, = query(
            """SELECT grab_score,grab_cf_score,grab_explanation_json
               FROM transfer_bindings WHERE id=? AND info_hash=?
               AND indexer_id='fixture' AND catalog_item_id=? AND release_title=?
               AND state='seeding' AND attempt_id=?""",
            (job_id, torrent_hash, tv, titles[key], job_id),
        )
        decision = json.loads(binding[2])
        assert decision["policy_revision"] == policy_revisions[tv]
        assert decision["parsed"]["quality"] == qualities[key]
        quality, rank = {"pack": ("webdl1080p", 2), "better": ("bluray1080p", 3)}[key]
        assert qualities[key]["quality"] == quality and decision["base_quality_score"] == rank * 100
        assert decision["profile"] == "hd-bluray-web"
        assert decision["accepted"] and decision["custom_format_score"] == binding[1] == scores[key]
        assert decision["total_score"] == binding[0] == decision["base_quality_score"] + binding[1]
        assert query(
            """SELECT score FROM grab_history WHERE info_hash=? AND catalog_item_id=?
               AND release_title=? AND indexer_id='fixture' AND outcome='snatched'""",
            (torrent_hash, tv, titles[key]),
        ) == [(binding[0],)]

    ctx["check_slots"](ctx["mirror"], "pack")
    assert not query("SELECT 1 FROM transfer_recovery")
    assert query("SELECT COUNT(*) FROM torrent_attempts") == [(2,)]
    assert query("SELECT COUNT(*) FROM transfer_bindings") == [(2,)]
    assert query("SELECT COUNT(*) FROM grab_history") == [(2,)]
    assert query("SELECT COUNT(*) FROM grab_history WHERE outcome='snatched'") == [(2,)]

    all_ids = dict(initial + final)
    assert len(all_ids) == 3
    samples_by_id = {ident: k for k, (ident, _) in {**before, **after}.items()}
    for ident, path in all_ids.items():
        sample = samples_by_id[ident]
        node = {"e1": "episode-1", "better": "episode-1", "e2": "episode-2"}[sample]
        release = "pack" if sample in ("e1", "e2") else sample
        mapping, = query(
            """SELECT f.catalog_item_id,f.source_info_hash,d.node_ids_json,f.superseded
               FROM media_files f JOIN media_file_details d ON d.media_file_id=f.id
               WHERE f.id=? AND f.path=?""",
            (ident, path),
        )
        assert mapping[:2] == (tv, docs[release][1])
        assert json.loads(mapping[2]) == [node]
        assert mapping[3] == int(sample == "e1")
    print("PASS TV file slots, ownership markers, reviewed scores, history and mappings", flush=True)


def _wait_stage(wait, stage_ref, fn, seconds=135):
    """Poll fn until truthy, printing only a fixed stage label on timeout."""
    try:
        return wait(fn, seconds=seconds)
    except TimeoutError:
        print("TIMEOUT", stage_ref[0], flush=True)
        raise


def _tv_provenance_ready(api, tv, expected_files, expected_bindings, stage_ref):
    """Verify TV provenance via exact item IDs, committed nodes, active files, and bindings."""
    stage_ref[0] = "provenance_item"
    prov = api(f"library/{tv}/provenance")
    item = prov.get("item", {})
    if item.get("id") != tv or item.get("kind") != "tv" or "coverage" in prov:
        return None

    stage_ref[0] = "provenance_nodes"
    nodes = {n["id"]: n for n in prov.get("nodes", [])}
    if set(nodes) != {"episode-1", "episode-2"}:
        return None
    for nid in ("episode-1", "episode-2"):
        node = nodes[nid]
        if (
            node.get("catalog_item_id") != tv
            or node.get("node_kind") != "episode"
            or node.get("status") != "available"
        ):
            return None

    stage_ref[0] = "provenance_files"
    files = prov.get("files", [])
    if len(files) != len(expected_files):
        return None
    files_by_path = {Path(f["path"]): f for f in files}
    if set(files_by_path) != set(expected_files):
        return None
    seen_ids = set()
    for path, (exp_hash, exp_id) in expected_files.items():
        f = files_by_path[path]
        mf_id = f.get("media_file_id")
        if not mf_id or f.get("source_info_hash") != exp_hash:
            return None
        if exp_id is not None and mf_id != exp_id:
            return None
        seen_ids.add(mf_id)
    if len(seen_ids) != len(expected_files):
        return None

    stage_ref[0] = "provenance_bindings"
    bindings = {
        (fb.get("info_hash"), fb.get("catalog_node_id")): fb
        for fb in prov.get("file_bindings", [])
        if fb.get("catalog_item_id") == tv
    }
    for (ih, nid), path in expected_bindings.items():
        fb = bindings.get((ih, nid))
        if not fb or fb.get("media_file_id") != files_by_path[path]["media_file_id"]:
            return None

    return files_by_path


def _monarr_env(ctx):
    """Build child env for Monarr only, keeping MONARR_VAULT_KEY isolated from clients."""
    if not ctx.get("qbit_vault"):
        return None
    assert "MONARR_VAULT_KEY" not in os.environ
    return dict(os.environ, MONARR_VAULT_KEY=ctx["vault_key"])


def _secret_values(ctx):
    values = [
        ctx["admin"],
        ctx["secrets_by_port"][ctx["owner"]],
        ctx["secrets_by_port"][ctx["mirror"]],
    ]
    if ctx.get("vault_key"):
        values.append(ctx["vault_key"])
    return values


def _assert_no_secrets_in_text(ctx, *texts):
    for text in texts:
        for secret in _secret_values(ctx):
            assert secret not in text


def _assert_no_vault_key_or_plaintext_files(ctx):
    secrets_bytes = [s.encode() for s in _secret_values(ctx)]
    for root in (Path("/work/data"), Path("/work/cache")):
        for p in root.rglob("*"):
            if p.is_file():
                assert "key" not in p.name.lower(), p
                raw_bytes = p.read_bytes()
                for secret in secrets_bytes:
                    assert secret not in raw_bytes
    for p in Path("/work").iterdir():
        if p.is_file() and p.name != "monarr":
            assert "key" not in p.name.lower(), p
            if p.name == "monarr.toml":
                raw_bytes = p.read_bytes()
                assert ctx["secrets_by_port"][ctx["owner"]].encode() not in raw_bytes
                assert ctx["secrets_by_port"][ctx["mirror"]].encode() not in raw_bytes
                if ctx.get("vault_key"):
                    assert ctx["vault_key"].encode() not in raw_bytes


def _assert_qbit_vault_sealed(ctx):
    """Require app.db and nonempty sealed vault rows for origin and mirror without plaintext."""
    db_path = Path("/work/data/app.db")
    assert db_path.is_file() and not db_path.is_symlink()
    rows = ctx["query"](
        "SELECT key, ciphertext, nonce FROM secrets_vault WHERE key IN (?, ?) ORDER BY key",
        ("clients.qbittorrent.origin.password", "clients.qbittorrent.mirror.password"),
    )
    assert [r[0] for r in rows] == [
        "clients.qbittorrent.mirror.password",
        "clients.qbittorrent.origin.password",
    ], [r[0] for r in rows]
    secret_bytes = [s.encode() for s in _secret_values(ctx)]
    for key, ciphertext, nonce in rows:
        assert isinstance(ciphertext, (bytes, bytearray)) and len(ciphertext) > 0, key
        assert isinstance(nonce, (bytes, bytearray)) and len(nonce) > 0, key
        for secret in secret_bytes:
            assert secret not in ciphertext and secret not in nonce, key


def _snapshot_data_tree(root=Path("/work/data")):
    """Snapshot relative names, entry types, metadata, and SHA-256 hashes under root."""
    entries = []
    for p in sorted(root.rglob("*"), key=lambda item: item.relative_to(root).as_posix()):
        rel = p.relative_to(root).as_posix()
        st = p.lstat()
        assert not p.is_symlink(), rel
        if p.is_dir():
            entries.append((rel, "dir", st.st_mode, None, None, None))
        elif p.is_file():
            digest = hashlib.sha256(p.read_bytes()).hexdigest()
            entries.append((rel, "file", st.st_mode, st.st_size, st.st_mtime_ns, digest))
        else:
            raise AssertionError(f"unexpected entry type in {root}: {rel}")
    return entries


def seed_qbit_vault(ctx):
    """Seed origin and mirror qBittorrent vault slots via stdin with isolated MONARR_VAULT_KEY."""
    monarr_env = _monarr_env(ctx)
    assert not Path("/work/data/app.db").exists()
    assert not list(Path("/work/data").rglob("*"))
    assert not list(Path("/work/cache").rglob("*"))
    for slot, port in (
        ("clients.qbittorrent.origin.password", ctx["owner"]),
        ("clients.qbittorrent.mirror.password", ctx["mirror"]),
    ):
        proc = sp.run(
            ["/work/monarr", "-c", "/work/monarr.toml", "secrets", "set", slot, "--from-stdin"],
            input=ctx["secrets_by_port"][port] + "\n",
            capture_output=True,
            text=True,
            env=monarr_env,
            timeout=25,
            check=False,
        )
        _assert_no_secrets_in_text(ctx, proc.stdout, proc.stderr)
        if proc.returncode != 0:
            raise AssertionError(f"secrets set {slot} exited {proc.returncode}")
    _assert_qbit_vault_sealed(ctx)
    assert not list(Path("/work/cache").rglob("*"))
    _assert_no_vault_key_or_plaintext_files(ctx)
    print("PASS seeded qBittorrent origin and mirror vault slots in DB without key file or plaintext", flush=True)


def run_tv_check(ctx):
    """Run read-only monarr tv-check before first daemon boot and verify zero side effects."""
    q = ctx["q"]
    owner = ctx["owner"]
    mirror = ctx["mirror"]
    cfg_path = Path("/work/monarr.toml")
    monarr_env = _monarr_env(ctx)
    qbit_vault = bool(ctx.get("qbit_vault"))

    assert cfg_path.is_file() and not cfg_path.is_symlink()
    assert (cfg_path.stat().st_mode & 0o777) == 0o600
    cfg_bytes = cfg_path.read_bytes()
    cfg = tomllib.loads(cfg_bytes.decode())
    assert cfg["modules"]["bt_external"] is True and cfg["modules"]["media_tv"] is True
    assert cfg["media"]["tv_root"] == "/jobs/tv"
    assert cfg["media"]["tv_download_category"] == "tv"
    assert cfg["media"]["auto_import_on_complete"] is True
    if ctx.get("tv_scheduled") and not ctx.get("tv_ambiguous"):
        assert cfg["media"].get("tv_torrent_instance") == "origin"
    else:
        assert "tv_torrent_instance" not in cfg["media"]
    assert cfg["storage"]["download_roots"] == ["/jobs/source"]
    qbit_cfg = cfg["clients"]["qbittorrent"]
    assert qbit_cfg["id"] == "origin" and qbit_cfg["read_only"] is True
    assert qbit_cfg["allowed_write_categories"] == ["tv"]
    mirror_cfg, = cfg["clients"]["qbittorrent_instances"]
    assert mirror_cfg["id"] == "mirror" and mirror_cfg["read_only"] is True
    assert not mirror_cfg.get("allowed_write_categories")
    if qbit_vault:
        assert qbit_cfg["password"] == "${secret:clients.qbittorrent.origin.password}"
        assert mirror_cfg["password"] == "${secret:clients.qbittorrent.mirror.password}"
        _assert_no_vault_key_or_plaintext_files(ctx)
        _assert_qbit_vault_sealed(ctx)
        data_before = _snapshot_data_tree()
    else:
        assert not Path("/work/data/app.db").exists()
        assert not list(Path("/work/data").rglob("*"))

    assert not list(Path("/work/cache").rglob("*"))
    jobs_before = sorted(p.relative_to("/jobs").as_posix() for p in Path("/jobs").rglob("*"))
    assert not json.loads(q(owner, "torrents/info"))
    assert not json.loads(q(mirror, "torrents/info"))
    assert not ctx["adds"] and not ctx["gets"]

    proc = sp.run(
        ["/work/monarr", "-c", "/work/monarr.toml", "tv-check", "--instance", "origin"],
        capture_output=True,
        text=True,
        env=monarr_env,
        timeout=25,
        check=False,
    )
    _assert_no_secrets_in_text(ctx, proc.stdout, proc.stderr)
    if proc.returncode != 0:
        raise AssertionError(f"tv-check exited {proc.returncode}")
    report = json.loads(proc.stdout)

    exp_app_ver = q(owner, "app/version").decode().strip()
    exp_api_ver = q(owner, "app/webapiVersion").decode().strip()
    assert report["ready_for_inspection_only"] is True
    assert report["app_version"] == exp_app_ver
    assert report["api_version"] == exp_api_ver
    assert report["hardlink_possible"] is True
    assert report["read_only"] is True
    assert report["write_permitted"] is True
    assert report["tv_category_write_allowed"] is True
    assert report["auto_import_on_complete"] is True
    assert report["counts"] == {
        "download_roots": 1,
        "path_mappings": 0,
        "allowed_write_categories": 1,
        "tv_canary_items": 0,
    }

    def assert_sanitized(payload):
        rendered = json.dumps(payload)
        for secret in (
            *_secret_values(ctx),
            "127.0.0.1",
            "http://",
            "/jobs/",
            "/work/",
        ):
            assert secret not in rendered

    assert_sanitized(report)

    proc_mirror = sp.run(
        ["/work/monarr", "-c", "/work/monarr.toml", "tv-check", "--instance", "mirror"],
        capture_output=True,
        text=True,
        env=monarr_env,
        timeout=25,
        check=False,
    )
    _assert_no_secrets_in_text(ctx, proc_mirror.stdout, proc_mirror.stderr)
    if proc_mirror.returncode != 0:
        raise AssertionError(f"tv-check mirror exited {proc_mirror.returncode}")
    mirror_report = json.loads(proc_mirror.stdout)
    assert mirror_report["ready_for_inspection_only"] is True
    assert mirror_report["read_only"] is True
    assert mirror_report["write_permitted"] is False
    assert mirror_report["tv_category_write_allowed"] is False
    assert mirror_report["counts"] == {
        "download_roots": 1,
        "path_mappings": 0,
        "allowed_write_categories": 0,
        "tv_canary_items": 0,
    }
    assert_sanitized(mirror_report)

    proc_stdin = sp.run(
        [
            "/work/monarr",
            "-c",
            "/work/monarr.toml",
            "tv-check",
            "--instance",
            "origin",
            "--password-stdin",
        ],
        input=ctx["secrets_by_port"][owner] + "\n",
        capture_output=True,
        text=True,
        env=monarr_env,
        timeout=25,
        check=False,
    )
    _assert_no_secrets_in_text(ctx, proc_stdin.stdout, proc_stdin.stderr)
    if proc_stdin.returncode != 0:
        raise AssertionError(f"tv-check --password-stdin exited {proc_stdin.returncode}")
    assert json.loads(proc_stdin.stdout) == report

    if qbit_vault:
        proc_missing_key = sp.run(
            ["/work/monarr", "-c", "/work/monarr.toml", "tv-check", "--instance", "origin"],
            capture_output=True,
            text=True,
            timeout=25,
            check=False,
        )
        assert proc_missing_key.returncode != 0
        _assert_no_secrets_in_text(ctx, proc_missing_key.stdout, proc_missing_key.stderr)

    proc_bad = sp.run(
        ["/work/monarr", "-c", "/work/monarr.toml", "tv-check", "--instance", "nonexistent"],
        capture_output=True,
        text=True,
        env=monarr_env,
        timeout=25,
        check=False,
    )
    assert proc_bad.returncode != 0
    _assert_no_secrets_in_text(ctx, proc_bad.stdout, proc_bad.stderr)

    assert not json.loads(q(owner, "torrents/info"))
    assert not json.loads(q(mirror, "torrents/info"))
    if qbit_vault:
        data_after = _snapshot_data_tree()
        assert data_after == data_before
        _assert_no_vault_key_or_plaintext_files(ctx)
        _assert_qbit_vault_sealed(ctx)
    else:
        assert not Path("/work/data/app.db").exists()
        assert not list(Path("/work/data").rglob("*"))
    assert not list(Path("/work/cache").rglob("*"))
    assert sorted(p.relative_to("/jobs").as_posix() for p in Path("/jobs").rglob("*")) == jobs_before
    assert cfg_path.read_bytes() == cfg_bytes
    assert (cfg_path.stat().st_mode & 0o777) == 0o600
    assert not ctx["adds"] and not ctx["gets"]
    print("PASS tv-check read-only readiness, sanitized JSON, stdin password and zero side effects", flush=True)


def assert_tv_scheduled_config(enabled, canary_ids, pinned=False, qbit_vault=False):
    """Verify disposable /work/monarr.toml TV automation settings and 0o600 permissions."""
    cfg_path = Path("/work/monarr.toml")
    assert cfg_path.is_file() and not cfg_path.is_symlink()
    assert (cfg_path.stat().st_mode & 0o777) == 0o600
    cfg = tomllib.loads(cfg_path.read_bytes().decode())
    if qbit_vault:
        assert cfg["clients"]["qbittorrent"]["password"] == "${secret:clients.qbittorrent.origin.password}"
        assert cfg["clients"]["qbittorrent_instances"][0]["password"] == "${secret:clients.qbittorrent.mirror.password}"
    media = cfg["media"]
    assert media["tv_download_category"] == "tv"
    assert media["auto_import_on_complete"] is True
    if pinned:
        assert media.get("tv_torrent_instance") == "origin"
    else:
        assert "tv_torrent_instance" not in media
    assert media["tv_automation_enabled"] is enabled
    assert media["movie_automation_enabled"] is False
    if enabled:
        assert media["tv_automation_dry_run"] is False
        assert media["tv_canary_item_ids"] == canary_ids
        assert media["rss_sync_interval_secs"] == 60
    else:
        assert not media.get("tv_canary_item_ids")


def assert_tv_scheduled_preview(ctx, tv, row, revision, report, preview):
    """Verify nonmutating interactive search matches dry-run TV RSS sync preview."""
    assert len(report["results"]) == 1
    assert preview["dry_run"] is True
    assert preview["canary_only"] is False
    assert preview["grabbed"] == []
    assert not preview["errors"]
    assert preview["monitored_series"] == 1
    assert len(preview["would_grab"]) == 1
    entry = preview["would_grab"][0]
    assert entry["catalog_item_id"] == tv
    assert entry["release_title"] == ctx["titles"]["pack"]
    assert entry["policy_revision"] == revision == ctx["policy_revisions"][tv]
    assert entry["custom_format_score"] == row["custom_format_score"] == ctx["scores"]["pack"]
    assert entry["total_score"] == 200 + ctx["scores"]["pack"]
    assert entry["category"] == "tv"
    assert set(entry["target_node_ids"]) == {"episode-1", "episode-2"} == set(row["target_node_ids"])
    assert not ctx["adds"] and not ctx["gets"] and not ctx["lost"].is_set()


def _is_lowerhex64(value):
    """Return True if value is a 64-character lowercase hexadecimal string."""
    return (
        isinstance(value, str)
        and len(value) == 64
        and all(ch in "0123456789abcdef" for ch in value)
    )


def _assert_tv_wanted_items(items, expected_items):
    """Verify exact TV wanted item tuples while validating optional selection_revision."""
    assert len(items) == len(expected_items)
    for item, expected in zip(items, expected_items):
        allowed_keys = {"catalog_item_id", "node_id", "outcome"}
        if "selection_revision" in item:
            assert _is_lowerhex64(item["selection_revision"]), item["selection_revision"]
            allowed_keys.add("selection_revision")
        assert set(item) == allowed_keys, item
        for key, value in expected.items():
            assert item[key] == value, (item, expected)


def assert_tv_wanted_search_shape(resp, expected_cutoff, expected_preview):
    """Verify native /api/v1/wanted/*/search response structure for TV targets."""
    assert resp.get("kind") == "tv"
    assert resp.get("cutoff") is expected_cutoff
    assert resp.get("preview_only") is expected_preview
    if "selection_revision" in resp:
        assert _is_lowerhex64(resp["selection_revision"]), resp["selection_revision"]
    items = resp.get("items")
    assert isinstance(items, list)
    assert resp.get("count") == len(items)
    has_more = resp.get("has_more")
    assert isinstance(has_more, bool)
    next_after = resp.get("next_after")
    if has_more:
        assert isinstance(next_after, str) and next_after
    else:
        assert next_after is None
    for item in items:
        assert isinstance(item.get("catalog_item_id"), str) and item["catalog_item_id"]
        assert isinstance(item.get("node_id"), str) and item["node_id"]
        assert item.get("outcome") in ("preview", "grabbed", "no_match", "held")
        if "selection_revision" in item:
            assert _is_lowerhex64(item["selection_revision"]), item["selection_revision"]
        if expected_preview:
            assert item["outcome"] == "preview"


def assert_tv_wanted_preview(tv, preview):
    """Verify default TV wanted/missing/search preview lists both missing episodes without mutation."""
    assert_tv_wanted_search_shape(preview, expected_cutoff=False, expected_preview=True)
    assert preview["count"] == 2
    assert preview["has_more"] is False
    _assert_tv_wanted_items(
        preview["items"],
        [
            {"catalog_item_id": tv, "node_id": "episode-1", "outcome": "preview"},
            {"catalog_item_id": tv, "node_id": "episode-2", "outcome": "preview"},
        ],
    )


def _wait_tv_wanted_owner_readback(q, wait, owner, pack_hash, t_boot):
    """Wait before the 60s scheduler interval for singleton origin pack visibility in tv category."""
    remaining = 60.0 - (time.monotonic() - t_boot)
    assert remaining > 0

    def owner_pack_ready():
        rows = json.loads(q(owner, "torrents/info"))
        assert len(rows) <= 1, len(rows)
        return (
            len(rows) == 1
            and rows[0]["hash"] == pack_hash
            and rows[0]["category"] == "tv"
        )

    _wait_stage(wait, ["wanted_pack_add"], owner_pack_ready, seconds=remaining)
    assert time.monotonic() - t_boot < 60
    owner_rows = json.loads(q(owner, "torrents/info"))
    assert len(owner_rows) == 1 and owner_rows[0]["hash"] == pack_hash and owner_rows[0]["category"] == "tv"
    return owner_rows


def assert_tv_wanted_post_recovery(ctx, tv):
    """Verify recovered TV missing targets cannot be re-grabbed while automation is active."""
    api = ctx["api"]
    boot = ctx["boot"]
    stop = ctx["stop"]
    query = ctx["query"]
    q = ctx["q"]
    owner = ctx["owner"]
    mirror = ctx["mirror"]

    ctx["set_phase"]("wanted backlog post-recovery")
    ctx["configure"](tv_automation=True, tv_canary_ids=[tv])
    assert_tv_scheduled_config(True, [tv], pinned=True, qbit_vault=bool(ctx.get("qbit_vault")))
    daemon = boot()
    try:
        preview = api("wanted/missing/search", {"kind": "tv"})
        assert_tv_wanted_search_shape(preview, expected_cutoff=False, expected_preview=True)
        assert preview["count"] == 0 and preview["has_more"] is False and preview["items"] == []

        preview_lim1 = api("wanted/missing/search", {"kind": "tv", "limit": 1})
        assert_tv_wanted_search_shape(preview_lim1, expected_cutoff=False, expected_preview=True)
        assert preview_lim1["count"] == 0 and preview_lim1["has_more"] is False and preview_lim1["items"] == []

        repeat = api(
            "wanted/missing/search",
            {
                "kind": "tv",
                "limit": 1,
                "preview_only": False,
                "expected_selection_revision": preview_lim1["selection_revision"],
            },
        )
        assert_tv_wanted_search_shape(repeat, expected_cutoff=False, expected_preview=False)
        assert repeat["count"] == 0 and repeat["has_more"] is False and repeat["items"] == []
    finally:
        stop(daemon)
    assert ctx["adds"] == ["pack"] and ctx["gets"] == ["pack"]
    assert len(json.loads(q(owner, "torrents/info"))) == 1
    assert len(json.loads(q(mirror, "torrents/info"))) == 1
    assert ctx["stopped_mirror"]()
    assert query("SELECT COUNT(*) FROM torrent_attempts") == [(1,)]
    assert query("SELECT COUNT(*) FROM transfer_bindings") == [(1,)]
    assert len(ctx["active"]()) == 2
    ctx["configure"]()
    assert_tv_scheduled_config(False, [], pinned=True, qbit_vault=bool(ctx.get("qbit_vault")))
    print("PASS TV wanted/missing/search post-recovery repeat returned empty without re-grab", flush=True)


RECONCILE_INTERVAL_SECS = 30
AMBIGUOUS_CYCLE_MAX_SECS = 120


def _assert_tv_ambiguous_state(ctx, attempt, prev_failures, dest, other, original, mirror_root, controls):
    """Verify durable held receipt check_submission and zero imports, effects, or seed mutations."""
    query = ctx["query"]
    pack_hash = ctx["pack_hash"]
    rec_rows = query("SELECT kind, last_outcome, failures, lease_until_ms FROM transfer_recovery")
    assert len(rec_rows) == 1, rec_rows
    kind, last_outcome, failures, lease_until_ms = rec_rows[0]
    assert (
        kind == "receipt"
        and last_outcome == "check_submission"
        and failures > prev_failures
        and lease_until_ms == 0
    ), rec_rows[0]
    assert query(
        """SELECT job_id, instance_id, remote_id, accepted_at, explicit_owner, ended_at
           FROM torrent_attempts WHERE info_hash=?""",
        (pack_hash,),
    ) == [(attempt[0], "origin", None, None, 0, None)]
    assert query("SELECT COUNT(*) FROM torrent_attempts") == [(1,)]
    assert ctx["adds"] == ["pack"] and ctx["gets"] == ["pack"]
    assert not ctx["active"]()
    assert not query("SELECT 1 FROM transfer_bindings")
    assert not query("SELECT 1 FROM transfer_file_bindings")
    assert not query("SELECT 1 FROM import_effects")
    assert not query("SELECT 1 FROM grab_history WHERE outcome='snatched'")
    assert not query("SELECT 1 FROM notification_deliveries")
    assert ctx["stopped_mirror"]()
    assert dest.read_bytes() == b"occupied"
    assert ctx["evidence"](other) == original
    for k in ("e1", "e2"):
        assert ctx["evidence"](mirror_root / ctx["names"][k]) == controls[k]
        ctx["source_file"](k)


def _sleep_daemon_window(ctx, daemon, seconds):
    """Sleep up to `seconds` in bounded increments while daemon remains alive and fault-free."""
    deadline = time.monotonic() + max(0.0, seconds)
    while time.monotonic() < deadline:
        assert not ctx["fault"].is_set()
        assert daemon.poll() is None, f"daemon exited early with {daemon.returncode}"
        time.sleep(min(1.0, deadline - time.monotonic()))


def run_tv_ambiguous_cycles(ctx, tv, attempt, policy, dest, other, original, mirror_root, controls):
    """Verify unpinned ambiguous owner holds receipt check_submission across 2 boot cycles with mirror."""
    api = ctx["api"]
    wait = ctx["wait"]
    boot = ctx["boot"]
    stop = ctx["stop"]
    query = ctx["query"]
    pack_hash = ctx["pack_hash"]

    for cycle in (1, 2):
        ctx["set_phase"](f"ambiguous boot cycle {cycle}")
        rec_before = query(
            "SELECT kind, failures, due_ms, lease_until_ms FROM transfer_recovery"
        )
        assert len(rec_before) == 1, rec_before
        kind_before, prev_failures, target_due_ms, lease_before = rec_before[0]
        assert kind_before == "receipt" and lease_before == 0, rec_before[0]

        for extra_try in range(2):
            cycle_started = time.monotonic()
            daemon = boot()
            try:
                def transfers_ready():
                    rows = api("transfers")["transfers"]
                    observed = sorted((r["instance_id"], r["info_hash"]) for r in rows)
                    return observed == [("mirror", pack_hash), ("origin", pack_hash)]

                _wait_stage(wait, [f"ambiguous_boot_{cycle}"], transfers_ready, seconds=25)
                nodes = {n["id"]: n["status"] for n in api(f"library/{tv}/nodes")}
                assert nodes == {"episode-1": "wanted", "episode-2": "wanted"}, nodes

                now_ms = int(time.time() * 1000)
                due_wait_secs = max(0.0, (target_due_ms - now_ms) / 1000.0)
                desired_wait_secs = due_wait_secs + RECONCILE_INTERVAL_SECS + 2.0
                elapsed_secs = time.monotonic() - cycle_started
                remaining_budget = max(0.0, AMBIGUOUS_CYCLE_MAX_SECS - elapsed_secs)
                _sleep_daemon_window(ctx, daemon, min(desired_wait_secs, remaining_budget))
            finally:
                stop(daemon)

            rec_after = query(
                "SELECT kind, last_outcome, failures, due_ms, lease_until_ms FROM transfer_recovery"
            )
            assert len(rec_after) == 1, rec_after
            kind_after, last_outcome, failures_after, next_due_ms, lease_after = rec_after[0]
            if (
                kind_after == "receipt"
                and last_outcome == "check_submission"
                and failures_after > prev_failures
                and lease_after == 0
            ):
                break
            target_due_ms = next_due_ms
            if extra_try == 1:
                raise AssertionError(
                    f"ambiguous cycle {cycle} missed recovery update: {rec_after[0]}"
                )

        _assert_tv_ambiguous_state(
            ctx, attempt, prev_failures, dest, other, original, mirror_root, controls
        )

    assert tv_policy_digest(query) == policy
    assert not ctx["fault"].is_set()
    print("PASS ambiguous unpinned owner held receipt check_submission across 2 boot cycles, refused without import", flush=True)


def run_tv_only_trial(ctx):
    """Execute self-contained TV-only qBittorrent 5.0.4 trial with native /api/v1 only."""
    raw = ctx["raw"]
    api = ctx["api"]
    wait = ctx["wait"]
    boot = ctx["boot"]
    stop = ctx["stop"]
    query = ctx["query"]
    q = ctx["q"]
    owner = ctx["owner"]
    mirror = ctx["mirror"]
    admin = ctx["admin"]
    titles = ctx["titles"]
    names = ctx["names"]
    samples = ctx["samples"]
    docs = ctx["docs"]
    pack_hash = ctx["pack_hash"]
    adds = ctx["adds"]
    gets = ctx["gets"]
    active = ctx["active"]
    evidence = ctx["evidence"]
    playback = ctx["playback"]
    grab = ctx["grab"]
    pause_mirror = ctx["pause_mirror"]
    stopped_mirror = ctx["stopped_mirror"]
    source_file = ctx["source_file"]
    pack_receipt = ctx["pack_receipt"]
    check_slots = ctx["check_slots"]
    qb_labels = ctx["qb_labels"]
    fault = ctx["fault"]
    set_phase = ctx["set_phase"]

    set_phase("clients")
    ctx["client"](owner, "source")
    ctx["client"](mirror, "mirror")
    assert ctx["cookies"][owner] != ctx["cookies"][mirror]
    ctx["start_http"]()
    print("PASS disconnected nonroot sandbox, two qBittorrent 5.0.4 profiles", flush=True)

    set_phase("configuration")
    ctx["configure"]()
    if ctx.get("qbit_vault"):
        set_phase("qbit-vault")
        seed_qbit_vault(ctx)
    if ctx.get("tv_check"):
        set_phase("tv-check")
        run_tv_check(ctx)
    daemon = boot()
    assert_compat_disabled(raw, admin)

    set_phase("catalog")
    tv = api(
        "library",
        dict(
            kind="tv",
            title="Night Ferry",
            year=2024,
            monitored=True,
            root_path="/jobs/tv",
            quality_profile="hd-bluray-web",
        ),
    )["id"]
    ctx["tv"] = tv
    for i in (1, 2):
        api(
            f"library/{tv}/nodes",
            dict(
                id=f"episode-{i}",
                title=f"Episode {i}",
                node_kind="episode",
                index_number=1,
                secondary_index=i,
                monitored=True,
                air_or_release_at="2024-01-01T00:00:00Z",
            ),
        )
    naming = dict(
        rename_episodes=True,
        replace_illegal_characters=True,
        colon_replacement_format="smart",
        multi_episode_style="prefixed_range",
        standard_episode_format="{Original Filename}",
        daily_episode_format="{Original Filename}",
        anime_episode_format="{Original Filename}",
        series_folder_format="{Series Title}",
        season_folder_format="Season {season:00}",
        specials_folder_format="Specials",
    )
    status, _, _ = raw(
        8787,
        "PUT",
        "/api/v1/naming/tv",
        json.dumps(naming),
        {"Authorization": "Bearer " + admin, "Content-Type": "application/json"},
    )
    assert status == 200
    stop(daemon)
    policy = tv_policy_digest(query)
    print("policy inputs", policy, flush=True)

    dest = Path("/jobs/tv/Night Ferry/Season 01") / names["e2"]
    dest.parent.mkdir(parents=True, exist_ok=True)
    dest.write_bytes(b"occupied")
    other = dest.with_name("unrelated.mkv")
    other.write_bytes(b"unrelated")
    original = evidence(other)
    mirror_root = Path("/jobs/mirror") / titles["pack"]
    controls = {k: evidence(mirror_root / names[k]) for k in ("e1", "e2")}

    wanted_backlog = bool(ctx.get("wanted_backlog"))
    if wanted_backlog:
        assert ctx.get("tv_scheduled") and ctx.get("tv_check") and not ctx.get("tv_ambiguous")

    if ctx.get("tv_scheduled"):
        assert ctx.get("tv_check")
        set_phase("scheduled preview")
        daemon = boot()
        row, revision, report = ctx["search_candidate"](tv, "pack")
        preview = api("tv/rss-sync?dry_run=true", {})
        assert_tv_scheduled_preview(ctx, tv, row, revision, report, preview)
        if wanted_backlog:
            wanted_preview = api("wanted/missing/search", {"kind": "tv"})
            assert_tv_wanted_preview(tv, wanted_preview)
        stop(daemon)
        assert not adds and not gets and not ctx["lost"].is_set()
        assert not pack_receipt() and not active()
        assert not query("SELECT 1 FROM transfer_bindings")
        assert not query("SELECT 1 FROM grab_history")
        assert not json.loads(q(owner, "torrents/info"))
        assert not json.loads(q(mirror, "torrents/info"))
        print("PASS interactive search and dry-run tv/rss-sync preview matched with zero grabs", flush=True)

        set_phase("wanted backlog pack grab and lost reply" if wanted_backlog else "scheduled pack grab and lost reply")
        pinned = not ctx.get("tv_ambiguous")
        ctx["configure"](tv_automation=True, tv_canary_ids=[tv])
        assert_tv_scheduled_config(True, [tv], pinned=pinned, qbit_vault=bool(ctx.get("qbit_vault")))
        t_boot = time.monotonic()
        daemon = boot()

        if wanted_backlog:
            assert not adds and not gets and not ctx["lost"].is_set()
            assert not json.loads(q(owner, "torrents/info"))
            assert not json.loads(q(mirror, "torrents/info"))
            pre_exec = api("wanted/missing/search", {"kind": "tv", "limit": 1})
            assert_tv_wanted_search_shape(pre_exec, expected_cutoff=False, expected_preview=True)
            code, _, _ = raw(
                8787,
                "POST",
                "/api/v1/wanted/missing/search",
                json.dumps(
                    {
                        "kind": "tv",
                        "limit": 1,
                        "preview_only": False,
                        "expected_selection_revision": pre_exec["selection_revision"],
                    }
                ),
                {"Authorization": "Bearer " + admin, "Content-Type": "application/json"},
            )
            assert code == 502, code
            assert ctx["lost"].is_set() and adds == ["pack"] and gets == ["pack"]
            assert time.monotonic() - t_boot < 60
            _wait_tv_wanted_owner_readback(q, wait, owner, pack_hash, t_boot)
            assert ctx["lost"].is_set() and adds == ["pack"] and gets == ["pack"]
            assert not json.loads(q(mirror, "torrents/info"))

            pre_retry = api("wanted/missing/search", {"kind": "tv", "limit": 1})
            assert_tv_wanted_search_shape(pre_retry, expected_cutoff=False, expected_preview=True)
            retry_resp = api(
                "wanted/missing/search",
                {
                    "kind": "tv",
                    "limit": 1,
                    "preview_only": False,
                    "expected_selection_revision": pre_retry["selection_revision"],
                },
            )
            assert_tv_wanted_search_shape(retry_resp, expected_cutoff=False, expected_preview=False)
            assert retry_resp["count"] == 1 and retry_resp["has_more"] is True and retry_resp["next_after"]
            _assert_tv_wanted_items(
                retry_resp["items"],
                [{"catalog_item_id": tv, "node_id": "episode-1", "outcome": "held"}],
            )
            assert adds == ["pack"] and gets == ["pack"]
            retry_owner_rows = json.loads(q(owner, "torrents/info"))
            assert (
                len(retry_owner_rows) == 1
                and retry_owner_rows[0]["hash"] == pack_hash
                and retry_owner_rows[0]["category"] == "tv"
            )
            assert not json.loads(q(mirror, "torrents/info"))
            assert time.monotonic() - t_boot < 60
            print("PASS TV wanted/missing/search lost reply returned 502 and immediate retry held without re-grab", flush=True)
        else:
            def scheduled_add_ready():
                if not (ctx["lost"].is_set() and adds == ["pack"] and gets == ["pack"]):
                    return False
                rows = json.loads(q(owner, "torrents/info"))
                return len(rows) == 1 and rows[0]["hash"] == pack_hash and rows[0]["category"] == "tv"

            _wait_stage(wait, ["scheduled_pack_add"], scheduled_add_ready, seconds=120)
        stop(daemon, crash=True)
        attempt, = pack_receipt()
        assert attempt[1] == "origin" and attempt[2] is None
        assert query(
            "SELECT explicit_owner FROM torrent_attempts WHERE job_id=? AND info_hash=?",
            (attempt[0], pack_hash),
        ) == [(1 if pinned else 0,)]
        assert query("SELECT COUNT(*) FROM torrent_attempts") == [(1,)]
        assert not active()
        ctx["configure"]()
        assert_tv_scheduled_config(False, [], pinned=pinned, qbit_vault=bool(ctx.get("qbit_vault")))
    else:
        set_phase("search and lost reply")
        daemon = boot()
        grab(tv, "pack")
        assert adds == ["pack"]
        stop(daemon, crash=True)
        attempt, = pack_receipt()
        assert attempt[1] == "origin" and attempt[2] is None
        assert not active()

    set_phase("paused control")
    pause_mirror()
    print("PASS lost reply left durable unconfirmed origin, sibling paused", flush=True)
    if ctx.get("tv_ambiguous"):
        return run_tv_ambiguous_cycles(
            ctx, tv, attempt, policy, dest, other, original, mirror_root, controls
        )

    set_phase("episode one")
    daemon = boot()

    e01_stage = ["episode_one_nodes"]

    def e01_ready():
        nodes = {n["id"]: n["status"] for n in api(f"library/{tv}/nodes")}
        return nodes.get("episode-1") == "available" and nodes.get("episode-2") == "wanted"

    _wait_stage(wait, e01_stage, e01_ready, seconds=135)
    stop(daemon, crash=True)
    first, = active()
    source_one = evidence(source_file("e1"))
    assert Path(first[1]).samefile(source_file("e1"))
    assert Path(first[1]).read_bytes() == samples["e1"]
    original_episode = evidence(Path(first[1]))
    assert original_episode[5] == 2 and dest.read_bytes() == b"occupied"
    assert stopped_mirror()
    assert query(
        "SELECT file_index,catalog_node_id,media_file_id FROM transfer_file_bindings ORDER BY file_index"
    ) == [(0, "episode-1", first[0]), (1, "episode-2", None)]
    print("PASS E01 imported with seed hardlink, E02 held at occupied destination", flush=True)

    dest.unlink()
    set_phase("episode two")
    daemon = boot()

    e02_stage = ["episode_two_nodes"]

    def e02_ready():
        e02_stage[0] = "episode_two_dest"
        if not dest.is_file():
            return False
        e02_stage[0] = "episode_two_nodes"
        nodes = {n["id"]: n["status"] for n in api(f"library/{tv}/nodes")}
        if nodes.get("episode-1") != "available" or nodes.get("episode-2") != "available":
            return False
        return bool(
            _tv_provenance_ready(
                api,
                tv,
                {Path(first[1]): (pack_hash, first[0]), dest: (pack_hash, None)},
                {(pack_hash, "episode-1"): Path(first[1]), (pack_hash, "episode-2"): dest},
                e02_stage,
            )
        )

    _wait_stage(wait, e02_stage, e02_ready, seconds=135)
    stop(daemon, crash=True)
    assert len(active()) == 2
    e2_id = next(i for i, _ in active() if i != first[0])
    assert dest.samefile(source_file("e2")) and dest.read_bytes() == samples["e2"]
    assert dest.stat().st_nlink == 2
    assert evidence(Path(first[1])) == original_episode
    confirmed, = pack_receipt()
    assert confirmed[:2] == attempt[:2] and confirmed[2]
    assert set(
        query(
            "SELECT catalog_node_id,media_file_id FROM transfer_file_bindings WHERE info_hash=?",
            (pack_hash,),
        )
    ) == {("episode-1", first[0]), ("episode-2", e2_id)}
    assert adds == ["pack"] and gets == ["pack"] and stopped_mirror()
    check_slots(owner, "pack")
    check_slots(mirror, "pack")
    print("PASS E02 recovered with seed hardlink and paused mirror preserved", flush=True)
    if wanted_backlog:
        assert_tv_wanted_post_recovery(ctx, tv)

    set_phase("initial playback")
    initial = active()
    daemon = boot()
    before = playback(["e1", "e2"], initial)

    if ctx.get("tv_scheduled"):
        ctx["better_visible"].set()
    set_phase("upgrade")
    grab(tv, "better")
    better_dest = Path("/jobs/tv/Night Ferry/Season 01") / names["better"]

    upgrade_stage = ["upgrade_dest"]

    def upgrade_ready():
        upgrade_stage[0] = "upgrade_dest"
        if not better_dest.is_file() or not dest.is_file():
            return False
        upgrade_stage[0] = "upgrade_transfers"
        rows = api("transfers")["transfers"]
        if not any(
            r["instance_id"] == "origin" and r["info_hash"] == docs["better"][1] for r in rows
        ):
            return False
        prov_files = _tv_provenance_ready(
            api,
            tv,
            {better_dest: (docs["better"][1], None), dest: (pack_hash, e2_id)},
            {(docs["better"][1], "episode-1"): better_dest, (pack_hash, "episode-2"): dest},
            upgrade_stage,
        )
        return bool(prov_files and prov_files[better_dest]["media_file_id"] != first[0])

    _wait_stage(wait, upgrade_stage, upgrade_ready, seconds=135)

    set_phase("stale completion after upgrade")
    stale_e1 = source_file("e1")
    stale_e1_id = evidence(stale_e1)
    stale_result = api(
        "manual-import",
        [{"path": str(stale_e1), "catalog_item_id": tv, "release_title": Path(names["e1"]).stem}],
    )
    assert not stale_result["imported"] and len(stale_result["failed"]) == 1
    assert evidence(stale_e1) == stale_e1_id
    q(owner, "torrents/recheck", urlencode(dict(hashes=pack_hash)))
    _wait_stage(wait, ["recheck_qb_labels"], lambda: pack_hash in qb_labels(), seconds=25)
    time.sleep(2.5)
    print("PASS stale E01 completion and manual import refused after upgrade", flush=True)

    stop(daemon)
    final = active()
    assert len(final) == 2 and first[0] not in dict(final)

    set_phase("replay after restart")
    daemon = boot()
    after = playback(["better", "e2"], final)
    assert before["e2"] == after["e2"]
    assert raw(
        8787,
        "GET",
        "/media/Videos/" + first[0] + "/stream",
        headers={"Authorization": "Bearer " + admin},
    )[0] == 404
    stop(daemon)

    daemon = boot()
    assert playback(["better", "e2"], final) == after
    stop(daemon)

    set_phase("check publications")
    assert tv_policy_digest(query) == policy
    check_tv_publications(ctx, initial, final, before, after)

    set_phase("final controls")
    assert active() == final
    assert stopped_mirror()
    assert evidence(other) == original
    for k in ("e1", "e2"):
        assert evidence(mirror_root / names[k]) == controls[k]
        source_file(k)
    assert source_file("better").stat().st_nlink == 2
    assert evidence(source_file("e1")) == source_one == original_episode
    assert adds == gets == ["pack", "better"]
    assert not fault.is_set()
    print("PASS TV-only replay, hardlinks, stale completion guard and seed controls", flush=True)


class FirstLibraryTvWantedBacklogTests(unittest.TestCase):
    def test_wait_tv_wanted_owner_readback_waits_for_async_visibility(self):
        pack_hash = "a" * 40
        polls = [
            [],
            [],
            [{"hash": pack_hash, "category": "tv"}],
        ]
        calls = []

        def q(port, endpoint):
            self.assertEqual(port, 9099)
            self.assertEqual(endpoint, "torrents/info")
            calls.append(endpoint)
            idx = min(len(calls) - 1, len(polls) - 1)
            return json.dumps(polls[idx]).encode()

        def wait(fn, seconds=20):
            self.assertGreater(seconds, 0)
            self.assertLessEqual(seconds, 60)
            for _ in range(5):
                if fn():
                    return True
            raise TimeoutError()

        rows = _wait_tv_wanted_owner_readback(q, wait, 9099, pack_hash, time.monotonic())
        self.assertEqual(rows, [{"hash": pack_hash, "category": "tv"}])
        self.assertEqual(len(calls), 4)

    def test_wait_tv_wanted_owner_readback_rejects_second_torrent(self):
        pack_hash = "a" * 40

        def q(port, endpoint):
            return json.dumps([
                {"hash": pack_hash, "category": "tv"},
                {"hash": "b" * 40, "category": "tv"},
            ]).encode()

        def wait(fn, seconds=20):
            return fn()

        with self.assertRaises(AssertionError):
            _wait_tv_wanted_owner_readback(q, wait, 9099, pack_hash, time.monotonic())

    def test_wait_tv_wanted_owner_readback_respects_60s_budget(self):
        pack_hash = "a" * 40
        seen_seconds = []

        def q(port, endpoint):
            return b"[]"

        def wait(fn, seconds=20):
            seen_seconds.append(seconds)
            fn()
            raise TimeoutError()

        with self.assertRaises(TimeoutError):
            _wait_tv_wanted_owner_readback(q, wait, 9099, pack_hash, time.monotonic() - 45.0)
        self.assertEqual(len(seen_seconds), 1)
        self.assertGreater(seen_seconds[0], 0.0)
        self.assertLessEqual(seen_seconds[0], 15.1)

        with self.assertRaises(AssertionError):
            _wait_tv_wanted_owner_readback(q, wait, 9099, pack_hash, time.monotonic() - 60.0)

    def test_wanted_search_shape_and_items_accept_optional_selection_revision(self):
        rev = "0123456789abcdef" * 4
        legacy_preview = {
            "kind": "tv",
            "cutoff": False,
            "preview_only": True,
            "count": 2,
            "has_more": False,
            "next_after": None,
            "items": [
                {"catalog_item_id": "tv-1", "node_id": "episode-1", "outcome": "preview"},
                {"catalog_item_id": "tv-1", "node_id": "episode-2", "outcome": "preview"},
            ],
        }
        assert_tv_wanted_preview("tv-1", legacy_preview)

        modern_preview = {
            "kind": "tv",
            "cutoff": False,
            "preview_only": True,
            "count": 2,
            "has_more": False,
            "next_after": None,
            "selection_revision": rev,
            "items": [
                {
                    "catalog_item_id": "tv-1",
                    "node_id": "episode-1",
                    "outcome": "preview",
                    "selection_revision": rev,
                },
                {
                    "catalog_item_id": "tv-1",
                    "node_id": "episode-2",
                    "outcome": "preview",
                    "selection_revision": rev,
                },
            ],
        }
        assert_tv_wanted_preview("tv-1", modern_preview)

        bad_rev_resp = dict(modern_preview, selection_revision="Z" * 64)
        with self.assertRaises(AssertionError):
            assert_tv_wanted_preview("tv-1", bad_rev_resp)

        bad_rev_item = dict(
            legacy_preview,
            items=[
                {
                    "catalog_item_id": "tv-1",
                    "node_id": "episode-1",
                    "outcome": "preview",
                    "selection_revision": "abcd",
                },
                {"catalog_item_id": "tv-1", "node_id": "episode-2", "outcome": "preview"},
            ],
        )
        with self.assertRaises(AssertionError):
            assert_tv_wanted_preview("tv-1", bad_rev_item)


if __name__ == "__main__":
    unittest.main()
