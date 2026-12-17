#!/usr/bin/env python3
"""Disposable POSIX verification for `monarr transfer-check` against real `aria2c`."""

from __future__ import annotations

import argparse
import http.client
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import time

COMMAND_TIMEOUT_SECS = 30
ARIA2_START_TIMEOUT_SECS = 10.0
VALID_STATES = {"paused", "active", "queued", "complete", "failed", "stopped"}


class VerificationError(AssertionError):
    """Raised when a real-aria2 verification check fails without sensitive detail."""


def _resolve_executable(raw: str, flag: str, *, require_abs: bool) -> Path:
    if require_abs:
        path = Path(raw)
        if not path.is_absolute():
            raise SystemExit(f"{flag} must be an absolute path")
        if not path.is_file() or not os.access(path, os.X_OK):
            raise SystemExit(f"{flag} is not an executable file")
        return path

    candidate = Path(raw)
    if candidate.is_absolute() or os.sep in raw:
        resolved = candidate
    else:
        found = shutil.which(raw)
        if found is None:
            raise SystemExit(f"{flag} executable not found")
        resolved = Path(found)
    if not resolved.is_file() or not os.access(resolved, os.X_OK):
        raise SystemExit(f"{flag} is not an executable file")
    return resolved


def _reserve_loopback_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def _make_isolated_env(home_dir: Path) -> dict[str, str]:
    env: dict[str, str] = {}
    for key in ("PATH", "LANG", "LC_ALL", "TERM", "TMPDIR"):
        if key in os.environ:
            env[key] = os.environ[key]
    env["HOME"] = str(home_dir)
    env["XDG_CONFIG_HOME"] = str(home_dir / ".config")
    env["XDG_DATA_HOME"] = str(home_dir / ".local" / "share")
    env["XDG_CACHE_HOME"] = str(home_dir / ".cache")
    env["XDG_STATE_HOME"] = str(home_dir / ".local" / "state")
    return env


def _write_private_config(conf_path: Path, secret: str) -> None:
    fd = os.open(conf_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        os.write(fd, f"rpc-secret={secret}\n".encode("utf-8"))
    finally:
        os.close(fd)


def _aria2_rpc(port: int, method: str, params: list[object]) -> object:
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=COMMAND_TIMEOUT_SECS)
    try:
        body = json.dumps(
            {
                "jsonrpc": "2.0",
                "id": "driver",
                "method": method,
                "params": params,
            }
        )
        conn.request(
            "POST",
            "/jsonrpc",
            body=body.encode("utf-8"),
            headers={"Content-Type": "application/json"},
        )
        resp = conn.getresponse()
        raw = resp.read()
    finally:
        conn.close()

    if resp.status != 200:
        raise VerificationError(f"aria2 RPC {method} returned unexpected HTTP status {resp.status}")
    try:
        parsed = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise VerificationError(f"aria2 RPC {method} returned invalid JSON") from exc

    if not isinstance(parsed, dict) or parsed.get("error") is not None:
        raise VerificationError(f"aria2 RPC {method} returned an RPC error")
    if "result" not in parsed:
        raise VerificationError(f"aria2 RPC {method} omitted result")
    return parsed["result"]


def _wait_for_aria2(proc: subprocess.Popen[bytes], port: int, token: str) -> str:
    deadline = time.monotonic() + ARIA2_START_TIMEOUT_SECS
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise VerificationError(f"aria2c exited early with code {proc.returncode}")
        try:
            res = _aria2_rpc(port, "aria2.getSessionInfo", [token])
            if isinstance(res, dict):
                sess = res.get("sessionId")
                if isinstance(sess, str) and sess:
                    return sess
        except (OSError, VerificationError):
            time.sleep(0.05)
    raise VerificationError("aria2c failed to respond on loopback RPC before timeout")


def _stop_aria2(proc: subprocess.Popen[bytes], port: int, token: str) -> None:
    if proc.poll() is None:
        try:
            _aria2_rpc(port, "aria2.forceShutdown", [token])
        except (OSError, VerificationError):
            pass
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=3)


def _run_transfer_check(
    binary: Path, payload: dict[str, object], cwd: Path, env: dict[str, str]
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [str(binary), "transfer-check"],
        input=json.dumps(payload),
        cwd=str(cwd),
        env=env,
        capture_output=True,
        text=True,
        timeout=COMMAND_TIMEOUT_SECS,
        check=False,
    )


def _assert_no_leaks(
    proc: subprocess.CompletedProcess[str],
    sensitive_tokens: tuple[str, ...],
    label: str,
) -> None:
    combined = f"{proc.stdout}\n{proc.stderr}"
    for token in sensitive_tokens:
        if token and token in combined:
            raise VerificationError(f"{label}: sensitive token leaked in process output")


def _assert_no_disk_work(cwd: Path, home_dir: Path, label: str) -> None:
    for directory, name in ((cwd, "cwd"), (home_dir, "HOME")):
        if any(directory.iterdir()):
            raise VerificationError(f"{label}: unexpected filesystem writes in {name}")


def _assert_positive(
    proc: subprocess.CompletedProcess[str],
    sensitive_tokens: tuple[str, ...],
    label: str,
) -> dict[str, object]:
    _assert_no_leaks(proc, sensitive_tokens, label)
    if proc.returncode != 0:
        raise VerificationError(f"{label}: expected exit 0, got {proc.returncode}")

    try:
        out = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        raise VerificationError(f"{label}: stdout is not valid JSON") from exc

    if not isinstance(out, dict):
        raise VerificationError(f"{label}: expected JSON object")
    if out.get("provider") != "aria2":
        raise VerificationError(f"{label}: unexpected provider")
    if out.get("read_only") is not True or out.get("writes_enabled") is not False:
        raise VerificationError(f"{label}: read_only/writes_enabled mismatch")
    if out.get("state") != "paused":
        raise VerificationError(f"{label}: expected paused state")
    if out.get("file_count") != 1 or out.get("selected_count") != 1:
        raise VerificationError(f"{label}: unexpected file/selected count")

    digest = out.get("manifest_sha256")
    if (
        not isinstance(digest, str)
        or len(digest) != 64
        or any(ch not in "0123456789abcdef" for ch in digest)
    ):
        raise VerificationError(f"{label}: invalid manifest_sha256")
    return out


def _assert_refused(
    proc: subprocess.CompletedProcess[str],
    sensitive_tokens: tuple[str, ...],
    label: str,
) -> None:
    _assert_no_leaks(proc, sensitive_tokens, label)
    if proc.returncode == 0:
        raise VerificationError(f"{label}: expected nonzero exit, got 0")


def _assert_rpc_requires_auth(port: int, wrong_token: str) -> None:
    for label, params in (
        ("unauthenticated", []),
        ("wrong_secret", [wrong_token]),
    ):
        try:
            _aria2_rpc(port, "aria2.getSessionInfo", params)
        except VerificationError:
            continue
        raise VerificationError(
            f"rpc_auth_precondition: {label} RPC read was accepted"
        )


def _assert_paused_intact(port: int, token: str, gid: str, expected_path: str, label: str) -> None:
    status = _aria2_rpc(port, "aria2.tellStatus", [token, gid, ["gid", "status", "files"]])
    if not isinstance(status, dict):
        raise VerificationError(f"{label}: tellStatus returned non-object")
    if status.get("gid") != gid or status.get("status") != "paused":
        raise VerificationError(f"{label}: download is not paused with intact GID")
    files = status.get("files")
    if not isinstance(files, list) or len(files) != 1 or not isinstance(files[0], dict):
        raise VerificationError(f"{label}: download file list altered")
    if files[0].get("path") != expected_path:
        raise VerificationError(f"{label}: download local path altered")

    active = _aria2_rpc(port, "aria2.tellActive", [token, ["gid"]])
    stopped = _aria2_rpc(port, "aria2.tellStopped", [token, 0, 10, ["gid"]])
    waiting = _aria2_rpc(port, "aria2.tellWaiting", [token, 0, 10, ["gid"]])
    if active != [] or stopped != []:
        raise VerificationError(f"{label}: unexpected active or stopped jobs")
    if not isinstance(waiting, list) or not any(
        isinstance(item, dict) and item.get("gid") == gid for item in waiting
    ):
        raise VerificationError(f"{label}: paused job missing from waiting queue")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Verify `monarr transfer-check` against an isolated real aria2c process."
    )
    parser.add_argument("--binary", required=True, help="Absolute path to the monarr binary.")
    parser.add_argument("--aria2c", required=True, help="Path or command name for aria2c.")
    args = parser.parse_args(argv)

    binary = _resolve_executable(args.binary, "--binary", require_abs=True)
    aria2c = _resolve_executable(args.aria2c, "--aria2c", require_abs=False)

    with tempfile.TemporaryDirectory(prefix="monarr-aria2-check-") as tmp:
        root = Path(tmp)
        os.chmod(root, 0o700)

        aria2_home = root / "aria2_home"
        aria2_cwd = root / "aria2_cwd"
        dl_dir = root / "downloads"
        monarr_home = root / "monarr_home"
        monarr_cwd = root / "monarr_cwd"
        for directory in (aria2_home, aria2_cwd, dl_dir, monarr_home, monarr_cwd):
            directory.mkdir(mode=0o700)

        secret = secrets.token_hex(24)
        wrong_secret = f"wrong-{secret}"
        token = f"token:{secret}"
        wrong_token = f"token:{wrong_secret}"
        conf_path = aria2_home / "aria2.conf"
        _write_private_config(conf_path, secret)

        rpc_port = _reserve_loopback_port()
        dummy_source_port = _reserve_loopback_port()
        endpoint = f"http://127.0.0.1:{rpc_port}/jsonrpc"
        source_url = f"http://127.0.0.1:{dummy_source_port}/synthetic/item.bin"
        expected_file_path = str(dl_dir / "synthetic-item.bin")

        aria2_cmd = [
            str(aria2c),
            f"--conf-path={conf_path}",
            "--enable-rpc=true",
            "--rpc-listen-all=false",
            f"--rpc-listen-port={rpc_port}",
            "--rpc-allow-origin-all=false",
            "--disable-ipv6=true",
            "--enable-dht=false",
            "--enable-dht6=false",
            "--bt-enable-lpd=false",
            "--enable-peer-exchange=false",
            "--auto-save-interval=0",
            f"--dir={dl_dir}",
            "--quiet=true",
        ]

        aria2_proc = subprocess.Popen(
            aria2_cmd,
            cwd=str(aria2_cwd),
            env=_make_isolated_env(aria2_home),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

        try:
            session_id = _wait_for_aria2(aria2_proc, rpc_port, token)
            _assert_rpc_requires_auth(rpc_port, wrong_token)
            print("PASS rpc_auth_precondition")

            gid_result = _aria2_rpc(
                rpc_port,
                "aria2.addUri",
                [
                    token,
                    [source_url],
                    {
                        "dir": str(dl_dir),
                        "out": "synthetic-item.bin",
                        "pause": "true",
                    },
                ],
            )
            if not isinstance(gid_result, str) or not gid_result:
                raise VerificationError("aria2.addUri did not return a valid GID")
            gid = gid_result

            _assert_paused_intact(rpc_port, token, gid, expected_file_path, "fixture_setup")

            sensitive_tokens = (
                secret,
                wrong_secret,
                endpoint,
                f"127.0.0.1:{rpc_port}",
                source_url,
                gid,
                session_id,
                str(root),
                str(dl_dir),
                str(conf_path),
                "synthetic-item.bin",
                "aria2-real-smoke",
            )

            monarr_env = _make_isolated_env(monarr_home)
            target: dict[str, object] = {
                "provider": "aria2",
                "instance": "aria2-real-smoke",
                "endpoint": endpoint,
                "job_id": gid,
                "secret": secret,
            }

            proc1 = _run_transfer_check(binary, target, monarr_cwd, monarr_env)
            out1 = _assert_positive(proc1, sensitive_tokens, "positive_call_1")
            _assert_no_disk_work(monarr_cwd, monarr_home, "positive_call_1")
            print("PASS positive_call_1")

            proc2 = _run_transfer_check(binary, target, monarr_cwd, monarr_env)
            out2 = _assert_positive(proc2, sensitive_tokens, "positive_call_2")
            _assert_no_disk_work(monarr_cwd, monarr_home, "positive_call_2")
            if out1["manifest_sha256"] != out2["manifest_sha256"]:
                raise VerificationError("digest_stability: manifest_sha256 changed across calls")
            print("PASS positive_call_2_stable_digest")

            digest = str(out2["manifest_sha256"])
            pinned_target = dict(target, expected_manifest_sha256=digest)
            proc_pin_ok = _run_transfer_check(binary, pinned_target, monarr_cwd, monarr_env)
            out_pin = _assert_positive(proc_pin_ok, sensitive_tokens, "positive_pin_match")
            if out_pin["manifest_sha256"] != digest:
                raise VerificationError("positive_pin_match: digest mismatch")
            _assert_no_disk_work(monarr_cwd, monarr_home, "positive_pin_match")
            print("PASS positive_pin_match")

            bad_digest = ("1" * 64) if digest == ("0" * 64) else ("0" * 64)
            bad_pin_target = dict(target, expected_manifest_sha256=bad_digest)
            proc_pin_bad = _run_transfer_check(binary, bad_pin_target, monarr_cwd, monarr_env)
            _assert_refused(proc_pin_bad, sensitive_tokens, "negative_pin_mismatch")
            _assert_no_disk_work(monarr_cwd, monarr_home, "negative_pin_mismatch")
            print("PASS negative_pin_mismatch")

            bad_secret_target = dict(target, secret=wrong_secret)
            proc_secret_bad = _run_transfer_check(
                binary, bad_secret_target, monarr_cwd, monarr_env
            )
            _assert_refused(proc_secret_bad, sensitive_tokens, "negative_wrong_secret")
            _assert_no_disk_work(monarr_cwd, monarr_home, "negative_wrong_secret")
            print("PASS negative_wrong_secret")

            _assert_paused_intact(rpc_port, token, gid, expected_file_path, "final_intact")
            print("PASS paused_job_intact")
        finally:
            _stop_aria2(aria2_proc, rpc_port, token)

    print("ALL real aria2 transfer-check verifications passed.")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except VerificationError as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        raise SystemExit(1)
