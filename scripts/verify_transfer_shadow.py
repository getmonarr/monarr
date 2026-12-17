#!/usr/bin/env python3
"""Scoped synthetic TV shadow dry-run helper for P18-C verification."""

from __future__ import annotations

import json
import os
import pathlib
import socket
import sys
import tempfile
from typing import Any
from unittest import mock

SCRIPT_DIR = pathlib.Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import verify_arr_backup as vab  # noqa: E402
import verify_offline_snapshot as vos  # noqa: E402

ZERO_SIDE_EFFECT_TABLES = (
    "torrent_attempts",
    "transfer_bindings",
    "notification_deliveries",
    "import_effects",
    "media_files",
)


def _strip_toml_str(raw: str) -> str:
    val = raw.strip()
    if len(val) >= 2 and val[0] == val[-1] and val[0] in ('"', "'"):
        return val[1:-1]
    return val


def _build_shadow_config(
    orig_text: str,
    *,
    shadow_data_dir: pathlib.Path,
    shadow_port: int,
    tv_id: str,
) -> tuple[str, pathlib.Path | None, str | None]:
    """Derive an isolated dry-run canary config without altering original config files."""
    overrides: dict[str, dict[str, str]] = {
        "general": {
            "data_dir": json.dumps(str(shadow_data_dir)),
            "lock_runtime_mutations": "true",
        },
        "modules": {"notifications": "false"},
        "web": {"bind_addr": json.dumps(f"{vab.HOST}:{shadow_port}")},
        "clients.qbittorrent": {"read_only": "true"},
        "media": {
            "auto_import_on_complete": "false",
            "tv_automation_enabled": "false",
            "tv_automation_dry_run": "true",
            "tv_canary_item_ids": json.dumps([tv_id]),
            "movie_automation_enabled": "false",
            "metadata_backfill_enabled": "false",
        },
    }
    out_lines: list[str] = []
    section: str | None = None
    seen_sections: set[str] = set()
    seen_keys: set[str] = set()
    db_path: pathlib.Path | None = None
    tv_category: str | None = None

    def flush_missing(sec: str | None) -> None:
        if sec in overrides:
            for k, v in overrides[sec].items():
                if k not in seen_keys:
                    out_lines.append(f"{k} = {v}")

    for line in orig_text.splitlines():
        stripped = line.strip()
        if stripped.startswith("[") and stripped.endswith("]") and not stripped.startswith("[["):
            flush_missing(section)
            section = stripped[1:-1].strip()
            seen_sections.add(section)
            seen_keys = set()
            out_lines.append(line)
            continue
        if "=" in line and not stripped.startswith("#"):
            key, raw_val = line.split("=", 1)
            key = key.strip()
            if section == "general" and key == "db_path":
                db_path = pathlib.Path(_strip_toml_str(raw_val))
            elif section == "media" and key == "tv_download_category":
                tv_category = _strip_toml_str(raw_val)
            if section in overrides and key in overrides[section]:
                out_lines.append(f"{key} = {overrides[section][key]}")
                seen_keys.add(key)
                continue
        out_lines.append(line)

    flush_missing(section)
    for sec, kv in overrides.items():
        if sec not in seen_sections:
            out_lines.extend(["", f"[{sec}]", *(f"{k} = {v}" for k, v in kv.items())])
    return "\n".join(out_lines) + "\n", db_path, tv_category


def _assert_zero_side_effects(db_path: pathlib.Path, fixture: Any, *, label: str) -> None:
    assert fixture.add_calls == 0, f"{label}: unexpected fixture add_calls={fixture.add_calls}"
    assert len(fixture.owner_tags) == 0, f"{label}: unexpected fixture owner_tags"
    assert len(fixture.torrents) == 0, f"{label}: unexpected fixture torrents"
    assert getattr(fixture, "failed_login_calls", 0) == 0, f"{label}: unexpected failed logins"
    for table in ZERO_SIDE_EFFECT_TABLES:
        assert vos.query_sqlite_ro(db_path, f"SELECT COUNT(*) FROM {table}") == [(0,)], (
            f"{label}: expected 0 rows in {table}"
        )


def assert_shadow_winner_equivalence(
    winner: dict[str, Any],
    *,
    approved: dict[str, Any],
    label: str = "shadow",
) -> None:
    """Verify shadow winner preserves policy revision and score fields present on approved row."""
    exp_policy = approved.get("policy_revision")
    if exp_policy is None:
        exp_policy = (approved.get("explanation") or {}).get("policy_revision")
    if exp_policy is not None:
        assert winner.get("policy_revision") == exp_policy, (
            f"{label}: planned winner policy_revision mismatch"
        )
    if approved.get("custom_format_score") is not None:
        assert winner.get("custom_format_score") == approved["custom_format_score"], (
            f"{label}: custom_format_score mismatch"
        )
    exp_total = (approved.get("explanation") or {}).get("total_score")
    if exp_total is not None:
        assert winner.get("total_score") == exp_total, (
            f"{label}: planned winner total_score mismatch"
        )


def _compare_rss_winner(
    report: dict[str, Any],
    *,
    tv_id: str,
    approved: dict[str, Any],
    expected_category: str | None,
) -> dict[str, Any]:
    assert report.get("dry_run") is True, "shadow rss-sync must report dry_run=true"
    assert report.get("canary_only") is True, "shadow rss-sync must report canary_only=true"
    assert report.get("searched_canary_items") == 1, "expected 1 searched canary item"
    assert report.get("monitored_series") == 1, "expected 1 monitored canary series"
    assert report.get("grabbed") == [], "shadow dry-run must not grab"
    assert not (report.get("errors") or {}), f"shadow rss-sync errors: {report.get('errors')!r}"

    would_grab = report.get("would_grab")
    assert isinstance(would_grab, list) and len(would_grab) == 1, (
        f"expected 1 planned winner in would_grab, got {len(would_grab or [])}"
    )
    winner = would_grab[0]
    assert isinstance(winner, dict), "planned winner must be a JSON object"
    assert winner.get("catalog_item_id") == tv_id, "planned winner catalog_item_id mismatch"
    expected_title = (approved.get("candidate") or {}).get("title")
    assert winner.get("release_title") == expected_title, "planned winner title mismatch"
    assert winner.get("target_node_ids") == approved.get("target_node_ids"), "target_node_ids mismatch"

    cat = winner.get("category")
    assert isinstance(cat, str) and cat.strip(), "planned winner missing category"
    if expected_category:
        assert cat == expected_category, f"category={cat!r}, expected {expected_category!r}"

    assert_shadow_winner_equivalence(winner, approved=approved, label="shadow_rss_sync")
    return winner


def _assert_port_closed(
    port: int,
    *,
    label: str = "shadow daemon",
    timeout: float = 1.0,
) -> None:
    """Verify a loopback TCP port explicitly refuses connections."""
    assert vab.HOST == "127.0.0.1", f"non-loopback HOST refused: {vab.HOST}"
    try:
        with socket.create_connection((vab.HOST, port), timeout=timeout):
            raise AssertionError(f"{label} still reachable after stop")
    except ConnectionRefusedError:
        return
    except OSError as exc:
        raise AssertionError(
            f"{label} port {port} did not refuse connections after stop: "
            f"{type(exc).__name__}: {exc}"
        ) from None


def compare_shadow(
    binary: str,
    cfg_path: pathlib.Path,
    root: pathlib.Path,
    tv_id: str,
    approved: dict,
    auth_token: str,
    fixture,
    secrets_and_paths: list[str],
    env: dict,
    cwd: pathlib.Path,
    active_children: list,
) -> dict[str, Any]:
    """Boot an isolated dry-run canary Monarr against the original DB and compare rss-sync winner."""
    orig_cfg_bytes = cfg_path.read_bytes()
    shadow_dir = root / "shadow"
    shadow_data_dir = shadow_dir / "data"
    for folder in (shadow_dir, shadow_data_dir):
        folder.mkdir(mode=0o700, exist_ok=True)
        os.chmod(folder, 0o700)

    shadow_port = vab.free_loopback_port()
    shadow_text, db_path, expected_category = _build_shadow_config(
        orig_cfg_bytes.decode("utf-8"),
        shadow_data_dir=shadow_data_dir,
        shadow_port=shadow_port,
        tv_id=tv_id,
    )
    assert db_path is not None and db_path.is_file(), "original config missing valid db_path"
    shadow_cfg = shadow_dir / "monarr.toml"
    shadow_cfg.write_text(shadow_text, encoding="utf-8")
    os.chmod(shadow_cfg, 0o600)

    _assert_zero_side_effects(db_path, fixture, label="shadow_before")
    proc = vab.boot_monarr(binary, shadow_cfg, shadow_port, env, cwd, active_children)
    try:
        status, raw_bytes, _ = vab.raw_http(
            shadow_port,
            "POST",
            "/api/v1/tv/rss-sync?dry_run=true",
            headers={"Authorization": f"Bearer {auth_token}"},
        )
        vab.assert_no_leaks(raw_bytes, secrets_and_paths)
        assert status == 200, f"shadow /api/v1/tv/rss-sync?dry_run=true returned HTTP {status}"
        report = json.loads(raw_bytes.decode("utf-8"))
        winner = _compare_rss_winner(
            report, tv_id=tv_id, approved=approved, expected_category=expected_category
        )
    finally:
        vab.stop_monarr(proc, active_children)

    assert proc.poll() is not None, "shadow daemon process remained alive after stop"
    _assert_port_closed(shadow_port, label="shadow daemon")

    assert cfg_path.read_bytes() == orig_cfg_bytes, "original config was modified"
    _assert_zero_side_effects(db_path, fixture, label="shadow_after")
    return winner


def verify_local_regressions() -> None:
    with tempfile.TemporaryDirectory(prefix="monarr-shadow-reg-") as tmp:
        root = pathlib.Path(tmp)
        sample = '[general]\ndata_dir = "/tmp/d"\ndb_path = "/tmp/d/m.db"\nlock_runtime_mutations = false\n[modules]\nnotifications = true\n[web]\nbind_addr = "127.0.0.1:9"\n[clients.qbittorrent]\nread_only = false\n[media]\ntv_download_category = "tv"\nauto_import_on_complete = true\n'
        cfg, db_p, cat = _build_shadow_config(sample, shadow_data_dir=root / "sd", shadow_port=12345, tv_id="tv-1")
        assert db_p == pathlib.Path("/tmp/d/m.db") and cat == "tv"
        for needle in ('lock_runtime_mutations = true', 'tv_automation_dry_run = true', 'tv_canary_item_ids = ["tv-1"]', 'auto_import_on_complete = false', 'notifications = false', 'read_only = true'):
            assert needle in cfg, f"missing {needle}"
        approved = {"candidate": {"title": "Show.S01"}, "target_node_ids": ["ep-1"], "policy_revision": "r1", "custom_format_score": 10, "explanation": {"total_score": 510}}
        ok_rep = {"dry_run": True, "canary_only": True, "searched_canary_items": 1, "monitored_series": 1, "grabbed": [], "errors": {}, "would_grab": [{"catalog_item_id": "tv-1", "release_title": "Show.S01", "target_node_ids": ["ep-1"], "category": "tv", "policy_revision": "r1", "custom_format_score": 10, "total_score": 510}]}
        assert _compare_rss_winner(ok_rep, tv_id="tv-1", approved=approved, expected_category="tv")["release_title"] == "Show.S01"

        for bad_key in ("policy_revision", "custom_format_score", "total_score"):
            bad_winner = {k: v for k, v in ok_rep["would_grab"][0].items() if k != bad_key}
            bad_rep = dict(ok_rep, would_grab=[bad_winner])
            missing_failed = False
            try:
                _compare_rss_winner(bad_rep, tv_id="tv-1", approved=approved, expected_category="tv")
            except AssertionError:
                missing_failed = True
            assert missing_failed, f"expected rejection when shadow winner misses {bad_key}"

    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as srv_sock:
        srv_sock.bind((vab.HOST, 0))
        srv_sock.listen(socket.SOMAXCONN)
        busy_port = srv_sock.getsockname()[1]
        busy_failed = False
        try:
            _assert_port_closed(busy_port, label="reg_shadow_port", timeout=0.2)
        except AssertionError:
            busy_failed = True
        assert busy_failed, "expected _assert_port_closed to fail while port is listening"
    _assert_port_closed(busy_port, label="reg_shadow_port", timeout=0.5)

    for exc in (TimeoutError("timed out"), PermissionError("unexpected")):
        with mock.patch("socket.create_connection", side_effect=exc):
            err_failed = False
            try:
                _assert_port_closed(busy_port, label="reg_shadow_port_err", timeout=0.05)
            except AssertionError:
                err_failed = True
            assert err_failed, f"expected _assert_port_closed to reject {type(exc).__name__}"


if __name__ == "__main__":
    verify_local_regressions()
