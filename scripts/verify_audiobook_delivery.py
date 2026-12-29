#!/usr/bin/env python3
"""Isolated CLI + loopback HTTP verification for `monarr reader-delivery audiobookshelf` (P11).

Exercises the real `monarr` binary against a genuine chaptered M4B imported
through a real `monarr` daemon (`verify_audiobook_acquisition.py` /
`verify_audiobook_import.py` helpers) and a strict loopback-only Audiobookshelf
HTTP stub:
  1. Isolated temp dirs, config, SQLite DB, media, and clean private env.
  2. Unsent local status (`{"action":"status","state":"unsent"}`) with 0 writes
     and 0 HTTP requests.
  3. Pre-request refusals (nonzero exit, 0 HTTP requests, 0 receipt writes, no
     secret/path leaks):
     - wrong kind (`komga` subcommand against an `audiobook` item)
     - invalid duration/progress (`duration_ms=0`, `progress_ms > duration_ms`)
     - missing `--allow-library-scan` on an unsent target
     - `--origin` without `--token-stdin`
  4. Explicit scan with `readback_mismatch` -> `readback_required` local status
     -> corrected progress readback without a second POST (`confirmed`) ->
     confirmed local status -> confirmed after reopen with 0 duplicate POSTs.
  5. Wrong bearer token fails safely (`401`) without leaking credentials or
     making real network requests, leaving `readback_required` (`claimed`) and
     performing readback-only (0 duplicate POSTs) on retry.
"""

from __future__ import annotations

import argparse
import http.server
import json
import os
import secrets
import socketserver
import sys
import tempfile
import threading
import urllib.parse
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import verify_arr_backup as vab  # noqa: E402
import verify_audiobook_acquisition as vaa  # noqa: E402
import verify_audiobook_chapters as vac  # noqa: E402
import verify_audiobook_import as vai  # noqa: E402
import verify_reader_delivery as vrd  # noqa: E402
import verify_reader_import as vri  # noqa: E402


class _ThreadingHTTPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


class FakeAudiobookshelfServer:
    """Strict loopback-only Audiobookshelf HTTP stub recording all requests."""

    def __init__(
        self,
        *,
        bearer_token: str,
        library_id: str,
        item_id: str,
        duration_ms: int,
        progress_ms: int,
    ) -> None:
        self._lock = threading.Lock()
        self._bearer_token = bearer_token
        self._library_id = library_id
        self._item_id = item_id
        self._duration_ms = duration_ms
        self._progress_ms = progress_ms
        self._requests: list[dict[str, Any]] = []
        stub = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: object) -> None:
                return

            def _send_json(self, status: int, payload: dict[str, Any] | None) -> None:
                body = b"" if payload is None else json.dumps(payload).encode("utf-8")
                self.send_response(status)
                if payload is not None:
                    self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Connection", "close")
                self.end_headers()
                if body:
                    self.wfile.write(body)

            def _record_and_check_auth(self, method: str) -> urllib.parse.SplitResult | None:
                parsed = urllib.parse.urlsplit(self.path)
                auth_hdr = self.headers.get("Authorization")
                with stub._lock:
                    expected = f"Bearer {stub._bearer_token}"
                    valid = auth_hdr == expected
                    stub._requests.append(
                        {
                            "method": method,
                            "path": parsed.path,
                            "query": parsed.query,
                            "has_valid_bearer": valid,
                        }
                    )
                if not valid:
                    self._send_json(401, {"error": "unauthorized"})
                    return None
                return parsed

            def do_GET(self) -> None:
                parsed = self._record_and_check_auth("GET")
                if parsed is None:
                    return
                with stub._lock:
                    library_id = stub._library_id
                    item_id = stub._item_id
                    duration_ms = stub._duration_ms
                    progress_ms = stub._progress_ms
                if parsed.path == f"/api/items/{item_id}":
                    if parsed.query != "expanded=1":
                        self._send_json(400, {"error": "expected expanded=1"})
                        return
                    self._send_json(
                        200,
                        {
                            "id": item_id,
                            "libraryId": library_id,
                            "media": {"duration": duration_ms / 1000.0},
                        },
                    )
                    return
                if parsed.path == f"/api/me/progress/{item_id}" and parsed.query == "":
                    self._send_json(
                        200,
                        {
                            "libraryItemId": item_id,
                            "duration": duration_ms / 1000.0,
                            "currentTime": progress_ms / 1000.0,
                            "isFinished": progress_ms == duration_ms,
                        },
                    )
                    return
                self._send_json(404, {"error": "not found"})

            def do_POST(self) -> None:
                parsed = self._record_and_check_auth("POST")
                if parsed is None:
                    return
                with stub._lock:
                    library_id = stub._library_id
                if parsed.path == f"/api/libraries/{library_id}/scan" and parsed.query == "":
                    self._send_json(202, None)
                    return
                self._send_json(404, {"error": "not found"})

        self._server = _ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    @property
    def origin(self) -> str:
        port = int(self._server.server_address[1])
        return f"http://127.0.0.1:{port}"

    def start(self) -> None:
        self._thread.start()

    def stop(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5)

    def set_progress_ms(self, progress_ms: int) -> None:
        with self._lock:
            self._progress_ms = progress_ms

    def reset_requests(self) -> None:
        with self._lock:
            self._requests.clear()

    def snapshot_requests(self) -> list[dict[str, Any]]:
        with self._lock:
            return list(self._requests)


def audiobookshelf_subcommand(
    *,
    library_id: str,
    item_id: str,
    duration_ms: int,
    progress_ms: int,
) -> list[str]:
    """Build `audiobookshelf` subcommand arguments for `monarr reader-delivery`."""
    return [
        "audiobookshelf",
        "--library",
        library_id,
        "--item",
        item_id,
        "--duration-ms",
        str(duration_ms),
        "--progress-ms",
        str(progress_ms),
    ]


def seed_committed_audiobook_m4b(
    *,
    binary: str,
    cfg_path: Path,
    port: int,
    dl_root: Path,
    audiobook_root: Path,
    work_dir: Path,
    ffmpeg_bin: str,
    env: dict[str, str],
    cwd_dir: Path,
    auth_token: str,
    secrets_and_paths: list[str],
    leak_checks: list[str],
    active_children: list[Any],
) -> dict[str, Any]:
    """Generate a genuine chaptered M4B, import it via the real daemon, and return metadata."""
    step_ms = int(vai.PART_DURATION_SEC * 1000)
    full_samples: list[int] = []
    for freq in vac.CHAPTER_FREQS_HZ:
        full_samples.extend(vac.generate_pcm_samples(freq, vai.PART_DURATION_SEC))
    full_wav = work_dir / "full_chapters.wav"
    vac.write_wav(full_wav, full_samples)

    single_m4b = dl_root / "dune-single.m4b"
    vai.build_tagged_chaptered_m4b(
        ffmpeg_bin,
        work_dir,
        full_wav,
        single_m4b,
        chapters_ms=[
            (0, step_ms, "Chapter 1"),
            (step_ms, 2 * step_ms, "Chapter 2"),
            (2 * step_ms, 3 * step_ms, "Chapter 3"),
        ],
        album_title=vaa.ITEM_TITLE,
        label="abs-delivery-m4b",
    )
    src_sha = vab.sha256_file(single_m4b)
    duration_ms = 3 * step_ms

    proc = vab.boot_monarr(binary, cfg_path, port, env, cwd_dir, active_children)
    try:
        vaa.wait_for_book_running(proc, port, auth_token, secrets_and_paths)
        item_id = vaa.seed_single_m4b_audiobook(port, auth_token, secrets_and_paths, audiobook_root)
        resp = vri.submit_manual_import(
            port,
            auth_token,
            secrets_and_paths,
            src_path=single_m4b,
            item_id=item_id,
            node_id=vaa.CHAPTER_ID,
            release_title=vaa.ITEM_TITLE,
        )
        vrd.assert_remaining_no_leaks(resp, leak_checks, allowed_dest_parent=audiobook_root)
        imported = resp.get("imported") or []
        failed = resp.get("failed") or []
        if failed or len(imported) != 1:
            raise AssertionError(
                f"seed_committed_audiobook_m4b: expected 1 import and 0 failures, got {resp!r}"
            )
        imp = imported[0]
        media_file_id = str(imp["media_file_id"])
        dest_path = Path(imp["dest_path"])
        if not dest_path.resolve().is_relative_to(audiobook_root.resolve()):
            raise AssertionError(
                f"seed_committed_audiobook_m4b: unexpected dest_path {dest_path}"
            )
        vai.assert_provenance_complete(
            port,
            auth_token,
            secrets_and_paths,
            item_id,
            [vaa.CHAPTER_ID],
            {media_file_id: dest_path},
            "seed_committed_audiobook_m4b",
        )
        return {
            "item_id": item_id,
            "media_file_id": media_file_id,
            "sha256": src_sha,
            "duration_ms": duration_ms,
        }
    finally:
        vab.stop_monarr(proc, active_children)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Verify `monarr reader-delivery audiobookshelf` against a real M4B import and loopback HTTP."
    )
    parser.add_argument(
        "--binary",
        required=True,
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--keep-temp",
        action="store_true",
        help="Keep temporary verification directory on exit.",
    )
    return parser.parse_args(argv)


def verify_audiobookshelf_cli_self_check() -> None:
    """Focused regression for CLI arg parsing and audiobookshelf subcommand formatting."""
    parsed = parse_args(["--binary", "/tmp/monarr-check"])
    if parsed.binary != "/tmp/monarr-check" or parsed.keep_temp is not False:
        raise AssertionError(f"parse_args self-check failed: {parsed!r}")
    sub = audiobookshelf_subcommand(
        library_id="lib-1",
        item_id="abs-item-1",
        duration_ms=1500,
        progress_ms=750,
    )
    if sub != [
        "audiobookshelf",
        "--library",
        "lib-1",
        "--item",
        "abs-item-1",
        "--duration-ms",
        "1500",
        "--progress-ms",
        "750",
    ]:
        raise AssertionError(f"audiobookshelf_subcommand self-check failed: {sub!r}")


def run_verification(binary: str, keep_temp: bool) -> None:
    verify_audiobookshelf_cli_self_check()
    ffmpeg_bin = os.path.abspath(vac.resolve_binary("ffmpeg", "ffmpeg"))

    tmp_root = Path(tempfile.mkdtemp(prefix="monarr-audiobook-delivery-")).resolve()
    os.chmod(tmp_root, 0o700)
    active_children: list[Any] = []
    stub: FakeAudiobookshelfServer | None = None
    try:
        home_dir = tmp_root / "home"
        tmp_dir = tmp_root / "tmp"
        cwd_dir = tmp_root / "cwd"
        work_dir = tmp_root / "work"
        for d in (home_dir, tmp_dir, cwd_dir, work_dir):
            d.mkdir(parents=True, exist_ok=True)
            os.chmod(d, 0o700)

        data_dir = tmp_root / "data"
        db_path = data_dir / "monarr.db"
        port = vab.free_loopback_port()
        auth_token = secrets.token_hex(32)
        abs_token = f"abs-secret-{secrets.token_hex(16)}"
        env = vab.private_env(tmp_dir, home_dir)
        # The fixture generator runs in Python's environment. The daemon
        # and all its children get no external media tools.
        env["PATH"] = str(Path(env["HOME"]) / "no-helpers")

        cfg_path, (audiobook_root, dl_root, _staging_dir, _book_root) = (
            vaa.write_audiobook_acquisition_config(
                tmp_root,
                port=port,
                auth_token=auth_token,
                db_path=db_path,
                fixture_port=0,
                book_catalog=True,
                acquisition_enabled=False,
            )
        )
        secrets_and_paths = [
            auth_token,
            abs_token,
            str(db_path),
            str(cfg_path),
            str(home_dir),
        ]
        leak_checks = [*secrets_and_paths, str(tmp_root)]

        pub = seed_committed_audiobook_m4b(
            binary=binary,
            cfg_path=cfg_path,
            port=port,
            dl_root=dl_root,
            audiobook_root=audiobook_root,
            work_dir=work_dir,
            ffmpeg_bin=ffmpeg_bin,
            env=env,
            cwd_dir=cwd_dir,
            auth_token=auth_token,
            secrets_and_paths=secrets_and_paths,
            leak_checks=leak_checks,
            active_children=active_children,
        )

        principal = "abs-user-1"
        instance_primary = "abs-main"
        library_id = "lib-audiobooks-1"
        abs_item_id = "abs-item-1"
        duration_ms = int(pub["duration_ms"])
        progress_ms = duration_ms // 2

        stub = FakeAudiobookshelfServer(
            bearer_token=abs_token,
            library_id=library_id,
            item_id=abs_item_id,
            duration_ms=duration_ms,
            progress_ms=progress_ms - 250,  # Start mismatched for readback_mismatch.
        )
        stub.start()

        base_shared = vrd.shared_flags(
            file_id=pub["media_file_id"],
            sha256_hex=pub["sha256"],
            principal=principal,
            instance=instance_primary,
            identity=pub["item_id"],
            edition=vaa.EDITION_ID,
        )
        abs_args = audiobookshelf_subcommand(
            library_id=library_id,
            item_id=abs_item_id,
            duration_ms=duration_ms,
            progress_ms=progress_ms,
        )
        origin_flags = ["--origin", stub.origin, "--token-stdin", "--loopback-fixture"]

        # 1. Unsent local status: JSON only, 0 writes, 0 HTTP requests.
        vrd.verify_wal_ro_verifier_regression(tmp_root)
        before_unsent_fp = vrd.fingerprint_sqlite_state(db_path, confined_root=data_dir)
        vrd.assert_receipt_count(db_path, 0, "pre-unsent-status", confined_root=data_dir)
        stub.reset_requests()
        proc = vrd.run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=leak_checks,
            args=[*base_shared, *abs_args],
        )
        status_payload = vrd.parse_json_stdout(proc, "unsent-status")
        if status_payload != {"action": "status", "state": "unsent"}:
            raise AssertionError(f"unsent-status: unexpected payload {status_payload!r}")
        if stub.snapshot_requests():
            raise AssertionError("unsent-status: unexpected HTTP requests")
        if vrd.fingerprint_sqlite_state(db_path, confined_root=data_dir) != before_unsent_fp:
            raise AssertionError("unsent-status: unexpected persistent SQLite write")
        vrd.assert_receipt_count(db_path, 0, "unsent-status", confined_root=data_dir)

        # 2. Refusals: wrong kind (komga on audiobook), invalid duration/progress,
        #    missing --token-stdin, and missing --allow-library-scan.
        wrong_kind_args = vrd.komga_subcommand(
            library_id=library_id,
            series_id="ser-1",
            book_id="book-1",
            page_count=10,
            saved_page=5,
        )
        refusal_cases: tuple[tuple[str, list[str], str | None], ...] = (
            ("wrong-kind-komga", [*base_shared, *wrong_kind_args], None),
            (
                "zero-duration",
                [
                    *base_shared,
                    *audiobookshelf_subcommand(
                        library_id=library_id,
                        item_id=abs_item_id,
                        duration_ms=0,
                        progress_ms=0,
                    ),
                ],
                None,
            ),
            (
                "progress-exceeds-duration",
                [
                    *base_shared,
                    *audiobookshelf_subcommand(
                        library_id=library_id,
                        item_id=abs_item_id,
                        duration_ms=duration_ms,
                        progress_ms=duration_ms + 1,
                    ),
                ],
                None,
            ),
            (
                "missing-token-stdin",
                [*base_shared, "--origin", stub.origin, "--loopback-fixture", "--allow-library-scan", *abs_args],
                None,
            ),
            (
                "missing-scan-opt-in",
                [*base_shared, *origin_flags, *abs_args],
                abs_token,
            ),
        )
        for label, cli_args, stdin_text in refusal_cases:
            stub.reset_requests()
            proc = vrd.run_cli(
                binary=binary,
                cfg_path=cfg_path,
                env=env,
                cwd_dir=cwd_dir,
                leak_checks=leak_checks,
                args=cli_args,
                stdin_text=stdin_text,
            )
            vrd.assert_cli_refused(proc, stub, db_path, 0, label, confined_root=data_dir)

        # 3. Explicit scan with readback_mismatch -> status readback_required.
        stub.reset_requests()
        proc = vrd.run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=leak_checks,
            args=[*base_shared, *origin_flags, "--allow-library-scan", *abs_args],
            stdin_text=abs_token,
        )
        mismatch_payload = vrd.parse_json_stdout(proc, "deliver-readback-mismatch")
        if mismatch_payload != {"action": "deliver", "state": "readback_mismatch"}:
            raise AssertionError(
                f"deliver-readback-mismatch: unexpected payload {mismatch_payload!r}"
            )
        reqs = stub.snapshot_requests()
        if (
            [(r["method"], r["path"], r["query"]) for r in reqs]
            != [
                ("POST", f"/api/libraries/{library_id}/scan", ""),
                ("GET", f"/api/items/{abs_item_id}", "expanded=1"),
                ("GET", f"/api/me/progress/{abs_item_id}", ""),
            ]
            or not all(r["has_valid_bearer"] for r in reqs)
        ):
            raise AssertionError(f"deliver-readback-mismatch: unexpected requests {reqs!r}")

        stub.reset_requests()
        proc = vrd.run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=leak_checks,
            args=[*base_shared, *abs_args],
        )
        req_status = vrd.parse_json_stdout(proc, "readback-required-status")
        if req_status != {"action": "status", "state": "readback_required"}:
            raise AssertionError(f"readback-required-status: unexpected payload {req_status!r}")
        if stub.snapshot_requests():
            raise AssertionError("readback-required-status: unexpected HTTP requests")

        # 4. Correct progress -> readback without second POST -> confirmed + reopen confirmed.
        stub.set_progress_ms(progress_ms)
        stub.reset_requests()
        proc = vrd.run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=leak_checks,
            args=[*base_shared, *origin_flags, *abs_args],
            stdin_text=abs_token,
        )
        recovered = vrd.parse_json_stdout(proc, "readback-only-recovery")
        if recovered != {"action": "deliver", "state": "confirmed"}:
            raise AssertionError(f"readback-only-recovery: unexpected payload {recovered!r}")
        reqs = stub.snapshot_requests()
        if (
            any(r["method"] == "POST" for r in reqs)
            or [(r["method"], r["path"], r["query"]) for r in reqs]
            != [
                ("GET", f"/api/items/{abs_item_id}", "expanded=1"),
                ("GET", f"/api/me/progress/{abs_item_id}", ""),
            ]
            or not all(r["has_valid_bearer"] for r in reqs)
        ):
            raise AssertionError(
                f"readback-only-recovery: expected authenticated GETs and 0 POSTs, got {reqs!r}"
            )

        stub.reset_requests()
        proc = vrd.run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=leak_checks,
            args=[*base_shared, *abs_args],
        )
        if vrd.parse_json_stdout(proc, "confirmed-status") != {"action": "status", "state": "confirmed"}:
            raise AssertionError("confirmed-status: expected confirmed")
        if stub.snapshot_requests():
            raise AssertionError("confirmed-status: unexpected HTTP requests")

        stub.reset_requests()
        proc = vrd.run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=leak_checks,
            args=[*base_shared, *origin_flags, "--allow-library-scan", *abs_args],
            stdin_text=abs_token,
        )
        reopen = vrd.parse_json_stdout(proc, "reopen-same-target")
        if reopen != {"action": "deliver", "state": "confirmed"}:
            raise AssertionError(f"reopen-same-target: unexpected payload {reopen!r}")
        reopen_reqs = stub.snapshot_requests()
        if any(r["method"] == "POST" for r in reopen_reqs) or not all(
            r["has_valid_bearer"] for r in reopen_reqs
        ):
            raise AssertionError(
                f"reopen-same-target: unexpected duplicate POST or unauthenticated request {reopen_reqs!r}"
            )

        # 5. Wrong bearer token fails safely without leaking credentials or making duplicate POSTs.
        bad_auth_shared = vrd.shared_flags(
            file_id=pub["media_file_id"],
            sha256_hex=pub["sha256"],
            principal=principal,
            instance="abs-bad-auth",
            identity=pub["item_id"],
            edition=vaa.EDITION_ID,
        )
        bad_abs_token = f"abs-wrong-{secrets.token_hex(12)}"
        bad_leak_checks = [*leak_checks, bad_abs_token]
        stub.reset_requests()
        proc = vrd.run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=bad_leak_checks,
            args=[*bad_auth_shared, *origin_flags, "--allow-library-scan", *abs_args],
            stdin_text=bad_abs_token,
        )
        if proc.returncode == 0:
            raise AssertionError("bad-bearer: expected nonzero exit on 401")
        bad_reqs = stub.snapshot_requests()
        if (
            len(bad_reqs) != 1
            or bad_reqs[0]["method"] != "POST"
            or bad_reqs[0]["has_valid_bearer"]
        ):
            raise AssertionError(f"bad-bearer: unexpected requests {bad_reqs!r}")
        vrd.assert_receipt_count(db_path, 2, "bad-bearer-claimed", confined_root=data_dir)
        claimed_rows = vrd.query_sqlite_ro_wal(
            db_path,
            "SELECT media_file_id, hex(target), hex(revision), state, confirmed_at, updated_at "
            "FROM reader_deliveries WHERE state != 'confirmed'",
            (),
            confined_root=data_dir,
            stopped_fixture=True,
        )
        if (
            len(claimed_rows) != 1
            or claimed_rows[0][0] != pub["media_file_id"]
            or claimed_rows[0][3] != "claimed"
            or claimed_rows[0][4] is not None
        ):
            raise AssertionError(f"bad-bearer-claimed: unexpected receipt row {claimed_rows!r}")

        stub.reset_requests()
        proc = vrd.run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=bad_leak_checks,
            args=[*bad_auth_shared, *abs_args],
        )
        if vrd.parse_json_stdout(proc, "bad-bearer-status") != {
            "action": "status",
            "state": "readback_required",
        }:
            raise AssertionError("bad-bearer-status: expected readback_required after 401")
        if stub.snapshot_requests():
            raise AssertionError("bad-bearer-status: unexpected HTTP requests")

        stub.reset_requests()
        proc = vrd.run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=bad_leak_checks,
            args=[*bad_auth_shared, *origin_flags, "--allow-library-scan", *abs_args],
            stdin_text=bad_abs_token,
        )
        if proc.returncode == 0:
            raise AssertionError("bad-bearer-retry: expected nonzero exit on 401")
        retry_reqs = stub.snapshot_requests()
        if (
            len(retry_reqs) != 1
            or any(r["method"] == "POST" for r in retry_reqs)
            or retry_reqs[0]["method"] != "GET"
            or retry_reqs[0]["path"] != f"/api/items/{abs_item_id}"
            or retry_reqs[0]["has_valid_bearer"]
        ):
            raise AssertionError(
                f"bad-bearer-retry: expected 1 unauthenticated GET and 0 POSTs, got {retry_reqs!r}"
            )
        retry_rows = vrd.query_sqlite_ro_wal(
            db_path,
            "SELECT media_file_id, hex(target), hex(revision), state, confirmed_at, updated_at "
            "FROM reader_deliveries WHERE state != 'confirmed'",
            (),
            confined_root=data_dir,
            stopped_fixture=True,
        )
        if retry_rows != claimed_rows:
            raise AssertionError(
                f"bad-bearer-retry: receipt row changed ({claimed_rows!r} -> {retry_rows!r})"
            )

        print("PASS: audiobookshelf reader-delivery CLI and loopback HTTP verification succeeded.")
    finally:
        if stub is not None:
            stub.stop()
        for child in list(active_children):
            try:
                if child.poll() is None:
                    child.terminate()
                    child.wait(timeout=12)
            except Exception:
                try:
                    child.kill()
                    child.wait(timeout=5)
                except Exception:
                    pass
        if not keep_temp:
            vab.cleanup_tempdir(tmp_root)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    os.umask(0o077)
    binary = vab.validate_environment(args.binary)
    run_verification(binary, keep_temp=args.keep_temp)
    return 0


if __name__ == "__main__":
    sys.excepthook = vab.redacted_excepthook
    raise SystemExit(main())
