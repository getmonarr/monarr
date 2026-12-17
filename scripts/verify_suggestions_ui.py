#!/usr/bin/env python3
"""Offline P16 Suggestarr WebKit UI verification driver for scripts/verify_suggestions_ui.cjs.

Usage:
    python3 scripts/verify_suggestions_ui.py --binary /absolute/path/to/monarr [--assets /path/to/assets]
    python3 scripts/verify_suggestions_ui.py --self-test
"""

import argparse
import contextlib
import io
import json
import os
import re
import secrets
import shutil
import subprocess as sp
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb
import verify_catalog_ui as vcu
import verify_request_session as vrs
import verify_request_suggestions as vrsug


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="Isolated disposable P16 Suggestarr WebKit UI verification driver."
    )
    parser.add_argument("--binary", help="Absolute path to local monarr executable.")
    parser.add_argument(
        "--assets",
        default=None,
        help="Optional directory path for UI JS/WASM assets.",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline unit checks without booting monarr.",
    )
    args = parser.parse_args(argv)
    if not args.self_test and not args.binary:
        parser.error("--binary is required unless --self-test is specified")
    return args


def write_suggestions_ui_config(
    profile_root,
    port,
    auth_token,
    seerr_key,
    db_path,
    *,
    horizon_enabled=True,
    requests_enabled=True,
):
    """Reuse verify_request_suggestions config helper with embedded UI enabled."""
    cfg_path = vrsug.write_suggestions_config(
        profile_root,
        port,
        auth_token,
        seerr_key,
        db_path,
        horizon_enabled=horizon_enabled,
        requests_enabled=requests_enabled,
    )
    cfg_text = cfg_path.read_text(encoding="utf-8")
    assert "enable_ui=false" in cfg_text, "expected enable_ui=false in base suggestions config"
    cfg_path.write_text(cfg_text.replace("enable_ui=false", "enable_ui=true", 1), encoding="utf-8")
    os.chmod(cfg_path, 0o600)
    return cfg_path


def build_suggestions_node_env(base_env, assets_dir=None, source_env=None):
    src = os.environ if source_env is None else source_env
    node_env = dict(base_env)
    for key in ("NODE_PATH", "PLAYWRIGHT_BROWSERS_PATH"):
        if key in src:
            node_env[key] = src[key]
    for key in ("MONARR_TEST_URL", "MONARR_TEST_TOKEN", "CHROME_BIN"):
        node_env.pop(key, None)
    if assets_dir is not None:
        node_env["MONARR_TEST_ASSETS"] = assets_dir
    else:
        node_env.pop("MONARR_TEST_ASSETS", None)
    return node_env


def _load_cjs_allowlist(const_name):
    cjs_path = Path(__file__).resolve().with_name("verify_suggestions_ui.cjs")
    text = cjs_path.read_text(encoding="utf-8")
    match = re.search(
        rf"const\s+{re.escape(const_name)}\s*=\s*new\s+Set\(\[(.*?)\]\)",
        text,
        re.DOTALL,
    )
    if not match:
        raise RuntimeError(f"missing {const_name} in {cjs_path.name}")
    items = frozenset(re.findall(r"['\"]([a-z0-9_]+)['\"]", match.group(1)))
    if "unknown" not in items:
        raise RuntimeError(f"{const_name} in {cjs_path.name} must include 'unknown'")
    return items


ALLOWED_BROWSER_PHASES = _load_cjs_allowlist("ALLOWED_PHASES")
ALLOWED_UI_STATUSES = _load_cjs_allowlist("ALLOWED_UI_STATUSES")


class BrowserVerificationError(RuntimeError):
    def __init__(self, message, *, phase="unknown", ui_status="unknown", returncode=1):
        super().__init__(message)
        self.phase = phase if phase in ALLOWED_BROWSER_PHASES else "unknown"
        self.ui_status = ui_status if ui_status in ALLOWED_UI_STATUSES else "unknown"
        self.returncode = int(returncode)


def suggestions_excepthook(kind, value, tb):
    while tb and tb.tb_next:
        tb = tb.tb_next
    fname = Path(tb.tb_frame.f_code.co_filename).name if tb else ""
    lineno = tb.tb_lineno if tb else 0
    if isinstance(value, BrowserVerificationError):
        safe_phase = value.phase if value.phase in ALLOWED_BROWSER_PHASES else "unknown"
        safe_status = value.ui_status if value.ui_status in ALLOWED_UI_STATUSES else "unknown"
        print(
            "FAIL",
            kind.__name__,
            fname,
            "line",
            lineno,
            f"phase={safe_phase}",
            f"ui_status={safe_status}",
            flush=True,
        )
        return
    print("FAIL", kind.__name__, fname, "line", lineno, flush=True)


def _extract_safe_token(stderr_text, field_name, allowed_values):
    if not isinstance(stderr_text, str):
        return "unknown"
    match = re.search(
        rf"\bFAIL\s+verify_suggestions_ui\b[^\r\n]*?\b{re.escape(field_name)}=([a-z0-9_]{{1,64}})\b",
        stderr_text,
    )
    if not match:
        return "unknown"
    candidate = match.group(1)
    return candidate if candidate in allowed_values else "unknown"


def extract_safe_browser_phase(stderr_text):
    return _extract_safe_token(stderr_text, "phase", ALLOWED_BROWSER_PHASES)


def extract_safe_ui_status(stderr_text):
    return _extract_safe_token(stderr_text, "ui_status", ALLOWED_UI_STATUSES)


def build_seed_request_secrets(
    base_secrets,
    *,
    peer_user_id,
    peer_username,
    peer_display_name=None,
):
    """Build per-user seeding redaction list: all shared secrets plus peer identifiers only."""
    secrets_list = list(base_secrets)
    for item in (peer_user_id, peer_username, peer_display_name):
        if item and item not in secrets_list:
            secrets_list.append(item)
    return secrets_list


def run_verification(binary, assets_dir=None):
    helper = Path(__file__).resolve().with_name("verify_suggestions_ui.cjs")
    if not helper.is_file():
        raise RuntimeError("missing verify_suggestions_ui.cjs helper")
    node_bin = shutil.which("node")
    if not node_bin:
        raise RuntimeError("node executable is required on PATH")

    active_children = []
    root = Path(tempfile.mkdtemp(prefix="monarr-p16-ui-")).resolve()
    os.chmod(root, 0o700)

    try:
        home_dir = root / "home"
        tmp_dir = root / "tmp"
        cwd_dir = root / "cwd"
        for folder in (home_dir, tmp_dir, cwd_dir):
            folder.mkdir(mode=0o700)
        env = vb.private_env(tmp_dir, home_dir)

        db_path = root / "data" / "monarr.db"
        movie_root = root / "movies"
        auth_token = secrets.token_hex(32)
        seerr_key = secrets.token_hex(24)
        alice_pw = secrets.token_hex(16)
        bob_pw = secrets.token_hex(16)
        all_secrets = [
            auth_token,
            seerr_key,
            str(root),
            str(db_path),
            str(home_dir),
            str(tmp_dir),
            str(cwd_dir),
            alice_pw,
            bob_pw,
        ]

        # Boot 1: create Alice & Bob and seed HTTP requests.
        port1 = vb.free_loopback_port()
        cfg1 = write_suggestions_ui_config(
            root, port1, auth_token, seerr_key, db_path, horizon_enabled=True
        )
        all_secrets.append(str(cfg1))
        proc1 = vb.boot_monarr(binary, cfg1, port1, env, cwd_dir, active_children)

        alice_user = vrs.create_user(
            port1, auth_token, "alice_p16_u1", "Alice Requester", alice_pw, all_secrets
        )
        bob_user = vrs.create_user(
            port1, auth_token, "bob_p16_u2", "Bob Requester", bob_pw, all_secrets
        )
        alice_sess = vrs.login_user(port1, "alice_p16_u1", alice_pw, all_secrets)
        bob_sess = vrs.login_user(port1, "bob_p16_u2", bob_pw, all_secrets)
        all_secrets.extend([alice_sess, bob_sess])

        alice_seed_secrets = build_seed_request_secrets(
            all_secrets,
            peer_user_id=bob_user["id"],
            peer_username="bob_p16_u2",
            peer_display_name="Bob Requester",
        )
        bob_seed_secrets = build_seed_request_secrets(
            all_secrets,
            peer_user_id=alice_user["id"],
            peer_username="alice_p16_u1",
            peer_display_name="Alice Requester",
        )

        alice_req = vrs.submit_session_request(
            port1,
            alice_sess,
            {"kind": "movie", "title": "Alice Watched Film", "tmdb_id": 550001},
            alice_seed_secrets,
        )
        alice_forged_req = vrs.submit_session_request(
            port1,
            alice_sess,
            {"kind": "movie", "title": "Alice Forged Available Film", "tmdb_id": 550002},
            alice_seed_secrets,
        )
        bob_req = vrs.submit_session_request(
            port1,
            bob_sess,
            {"kind": "movie", "title": "Bob Private Film", "tmdb_id": 603003},
            bob_seed_secrets,
        )
        all_secrets.extend([
            alice_user["id"],
            bob_user["id"],
            "alice_p16_u1",
            "bob_p16_u2",
        ])
        vb.stop_monarr(proc1, active_children)
        print("PASS boot1_seed_users_and_http_requests", flush=True)

        # Offline SQLite seed while stopped.
        vrsug.seed_offline_catalog_and_horizon(
            db_path, movie_root, alice_req["id"], alice_forged_req["id"], bob_req["id"]
        )
        print("PASS offline_sqlite_seed", flush=True)

        # Boot 2: embedded UI enabled over loopback; run WebKit browser verification.
        port2 = vb.free_loopback_port()
        cfg2 = write_suggestions_ui_config(
            root, port2, auth_token, seerr_key, db_path, horizon_enabled=True
        )
        proc2 = vb.boot_monarr(binary, cfg2, port2, env, cwd_dir, active_children)

        node_env = build_suggestions_node_env(env, assets_dir=assets_dir)
        stdin_payload = json.dumps(
            {
                "base": f"http://{vb.HOST}:{port2}",
                "alice": {"username": "alice_p16_u1", "password": alice_pw},
                "bob": {"username": "bob_p16_u2", "password": bob_pw},
            }
        )
        res = sp.run(
            [node_bin, str(helper)],
            input=stdin_payload,
            text=True,
            capture_output=True,
            cwd=str(cwd_dir),
            env=node_env,
            timeout=120,
        )
        vb.assert_no_leaks(res.stdout.encode("utf-8"), all_secrets)
        vb.assert_no_leaks(res.stderr.encode("utf-8"), all_secrets)
        if res.returncode != 0:
            phase = extract_safe_browser_phase(res.stderr)
            ui_status = extract_safe_ui_status(res.stderr)
            raise BrowserVerificationError(
                f"verify_suggestions_ui.cjs exited with status {res.returncode} "
                f"(phase={phase}, ui_status={ui_status})",
                phase=phase,
                ui_status=ui_status,
                returncode=res.returncode,
            )
        if "PASS suggestions_ui_browser" not in res.stdout:
            raise RuntimeError("verify_suggestions_ui.cjs did not report PASS suggestions_ui_browser")
        for line in res.stdout.splitlines():
            if line.strip():
                print(line, flush=True)

        vb.stop_monarr(proc2, active_children)

        # Verify opt-out in UI erased Alice's suggestion tables in SQLite.
        alice_uid = alice_user["id"]
        for table in (
            "requester_suggestion_prefs",
            "requester_watched_requests",
            "requester_dismissed_titles",
        ):
            assert (
                vb.query_sqlite_ro(
                    db_path, f"SELECT COUNT(*) FROM {table} WHERE user_id = ?", (alice_uid,)
                )
                == [(0,)]
            ), f"expected {table} cleared after UI opt-out"
        print("PASS suggestions_ui_opt_out_db_erasure", flush=True)
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        vb.cleanup_tempdir(root)


def run_self_tests():
    default_args = parse_args(["--binary", "/usr/bin/true"])
    assert default_args.assets is None and default_args.self_test is False
    assert parse_args(["--self-test"]).self_test is True

    with tempfile.TemporaryDirectory(prefix="monarr-p16-ui-selftest-") as tmp:
        root = Path(tmp).resolve()
        db_path = root / "data" / "monarr.db"
        db_path.parent.mkdir(parents=True, exist_ok=True)
        cfg = write_suggestions_ui_config(
            root, 18091, "tok-selftest", "seerr-selftest", db_path, horizon_enabled=True
        )
        cfg_text = cfg.read_text(encoding="utf-8")
        for expected in (
            "enable_ui=true",
            "enable_requests_portal=true",
            "horizon=true",
            "requests=true",
            "auto_detect_wan_home=false",
            "auth_bypass_local_lan=false",
        ):
            assert expected in cfg_text, f"missing expected config line: {expected}"
        assert (cfg.stat().st_mode & 0o777) == 0o600

        node_env = build_suggestions_node_env(
            {
                "PATH": "/usr/bin:/bin",
                "MONARR_TEST_URL": "http://stale",
                "MONARR_TEST_TOKEN": "stale",
                "CHROME_BIN": "/usr/bin/false",
            },
            assets_dir=str(root),
            source_env={"PLAYWRIGHT_BROWSERS_PATH": "/opt/pw", "CHROME_BIN": "/opt/chrome"},
        )
        assert "MONARR_TEST_URL" not in node_env
        assert "MONARR_TEST_TOKEN" not in node_env
        assert "CHROME_BIN" not in node_env
        assert node_env["MONARR_TEST_ASSETS"] == str(root)
        assert node_env["PLAYWRIGHT_BROWSERS_PATH"] == "/opt/pw"

        assert "alice_watched_render" in ALLOWED_BROWSER_PHASES
        for expected_status in ("requests_disabled", "empty", "row_hidden", "watched_absent", "unknown"):
            assert expected_status in ALLOWED_UI_STATUSES

        assert extract_safe_browser_phase("FAIL verify_suggestions_ui phase=alice_watched err=Error\n") == "alice_watched"
        assert extract_safe_browser_phase("FAIL verify_suggestions_ui phase=alice_opt_in_render err=Error\n") == "alice_opt_in_render"
        assert extract_safe_browser_phase("FAIL verify_suggestions_ui phase=alice_opt_in_request err=Error\n") == "alice_opt_in_request"
        assert extract_safe_browser_phase("FAIL verify_suggestions_ui phase=not_an_enum_phase err=Error\n") == "unknown"
        assert extract_safe_browser_phase("FAIL verify_suggestions_ui phase=../secret\n") == "unknown"
        assert extract_safe_browser_phase("raw stderr /tmp/secret\n") == "unknown"

        assert extract_safe_ui_status("FAIL verify_suggestions_ui phase=alice_watched_render ui_status=requests_disabled err=TimeoutError\n") == "requests_disabled"
        assert extract_safe_ui_status("FAIL verify_suggestions_ui phase=alice_watched_render ui_status=empty err=TimeoutError\n") == "empty"
        assert extract_safe_ui_status("FAIL verify_suggestions_ui phase=alice_watched_render ui_status=row_hidden err=TimeoutError\n") == "row_hidden"
        assert extract_safe_ui_status("FAIL verify_suggestions_ui phase=alice_watched_render ui_status=watched_absent err=TimeoutError\n") == "watched_absent"
        assert extract_safe_ui_status("FAIL verify_suggestions_ui phase=alice_watched_render ui_status=raw_token_leak\n") == "unknown"
        assert extract_safe_ui_status("raw stderr /tmp/secret\n") == "unknown"

        buf = io.StringIO()
        try:
            raise BrowserVerificationError(
                "secret_pw",
                phase="alice_opt_in_request",
                ui_status="requests_disabled",
                returncode=1,
            )
        except BrowserVerificationError as exc:
            with contextlib.redirect_stdout(buf):
                suggestions_excepthook(type(exc), exc, exc.__traceback__)
        hook_out = buf.getvalue()
        assert "FAIL BrowserVerificationError" in hook_out
        assert "phase=alice_opt_in_request" in hook_out
        assert "ui_status=requests_disabled" in hook_out
        assert "secret_pw" not in hook_out

        buf_bad = io.StringIO()
        try:
            raise BrowserVerificationError(
                "secret_pw",
                phase="forged_secret_phase",
                ui_status="forged_secret_status",
                returncode=1,
            )
        except BrowserVerificationError as exc:
            with contextlib.redirect_stdout(buf_bad):
                suggestions_excepthook(type(exc), exc, exc.__traceback__)
        hook_bad = buf_bad.getvalue()
        assert "phase=unknown" in hook_bad
        assert "ui_status=unknown" in hook_bad
        assert "forged_secret_phase" not in hook_bad
        assert "forged_secret_status" not in hook_bad
        assert "secret_pw" not in hook_bad

        buf_rt = io.StringIO()
        try:
            raise RuntimeError("secret_pw")
        except RuntimeError as exc:
            with contextlib.redirect_stdout(buf_rt):
                suggestions_excepthook(type(exc), exc, exc.__traceback__)
        hook_rt = buf_rt.getvalue()
        assert "FAIL RuntimeError" in hook_rt
        assert "secret_pw" not in hook_rt
        assert "phase=" not in hook_rt

        base_secrets = ["tok-selftest", "seerr-selftest", "sess-alice", "sess-bob", str(root)]
        alice_seed = build_seed_request_secrets(
            base_secrets,
            peer_user_id="uid-bob",
            peer_username="bob_p16_u2",
            peer_display_name="Bob Requester",
        )
        for expected_secret in (*base_secrets, "uid-bob", "bob_p16_u2", "Bob Requester"):
            assert expected_secret in alice_seed
        for own_ident in ("uid-alice", "alice_p16_u1", "Alice Requester"):
            assert own_ident not in alice_seed
        vb.assert_no_leaks(
            json.dumps({"id": "req-1", "user_id": "uid-alice", "username": "alice_p16_u1"}).encode("utf-8"),
            alice_seed,
        )
        for leaked_val in ("uid-bob", "tok-selftest"):
            try:
                vb.assert_no_leaks(leaked_val.encode("utf-8"), alice_seed)
            except AssertionError:
                pass
            else:
                raise AssertionError(f"expected assert_no_leaks to reject {leaked_val}")

    print("PASS suggestions_ui_self_test", flush=True)


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    os.umask(0o077)
    if args.self_test:
        run_self_tests()
        return 0
    binary = vb.validate_environment(args.binary)
    assets_dir = vcu.validate_assets_dir(args.assets)
    run_verification(binary, assets_dir=assets_dir)
    return 0


if __name__ == "__main__":
    sys.excepthook = suggestions_excepthook
    raise SystemExit(main())
