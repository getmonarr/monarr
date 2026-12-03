#!/usr/bin/env python3
"""Pull-based Mac verification gate for Monarr Assistant PRs.

Polls `GET /api/v1/assistant/incidents` on Monarr, checks out any `pr_open` or
`remediated` PR at its exact `head_sha` in an isolated temporary git worktree,
runs scoped tests (`cargo`, `node --check`, Python `unittest`), and posts a
SHA-pinned verification attestation to `POST /api/v1/assistant/incidents/{id}/verification`.

Never uses hosted CI and runs Cargo strictly on Mac (never on the 1.5 GiB NAS).
"""

import argparse
import fcntl
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request


_DIRECT_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def api_request(base_url, path, method="GET", payload=None, api_key="", timeout=15):
    url = base_url.rstrip("/") + path
    headers = {"Accept": "application/json"}
    if api_key:
        headers["Authorization"] = f"Bearer {api_key}"
    data = None
    if payload is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    with _DIRECT_OPENER.open(req, timeout=timeout) as resp:
        return resp.status, json.loads(resp.read().decode("utf-8", "replace"))


def run_cmd(cmd, cwd=None, timeout=600):
    proc = subprocess.run(
        cmd,
        cwd=cwd,
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    return proc.returncode, proc.stdout, proc.stderr


def determine_checks(changed_files):
    crates = set()
    run_web_js = False
    run_assistant_py = False
    root_touched = False

    for path in changed_files:
        p = path.strip()
        if not p:
            continue
        if p == "Cargo.toml" or p == "Cargo.lock":
            root_touched = True
        elif p.startswith("crates/"):
            parts = p.split("/")
            if len(parts) >= 2:
                crates.add(parts[1])
            if p.endswith("crates/monarr-web/src/ui/app.js"):
                run_web_js = True
        elif p.startswith("bin/monarr/"):
            crates.add("monarr-bin")
        elif p.startswith("docker/assistant/"):
            run_assistant_py = True

    commands = []
    if run_assistant_py:
        commands.append(
            ("python unittest", ["python3", "-m", "unittest", "discover", "-s", "docker/assistant", "-p", "test_*.py", "-v"])
        )
    if run_web_js:
        commands.append(("node --check app.js", ["node", "--check", "crates/monarr-web/src/ui/app.js"]))

    cargo_packages = sorted(c for c in crates if c != "monarr-bin")
    if root_touched or "monarr-bin" in crates:
        commands.append(("cargo check --workspace --tests", ["cargo", "check", "--workspace", "--tests"]))
        if "monarr-bin" in crates:
            commands.append(("cargo test --bin monarr", ["cargo", "test", "--bin", "monarr"]))
    elif cargo_packages:
        for pkg in cargo_packages:
            commands.append((f"cargo test -p {pkg}", ["cargo", "test", "-p", pkg, "--lib"]))
    elif not commands:
        commands.append(("cargo check --workspace", ["cargo", "check", "--workspace"]))

    return commands


def verify_incident(repo_dir, monarr_url, api_key, inc):
    inc_id = inc.get("id")
    head_sha = (inc.get("head_sha") or (inc.get("repair") or {}).get("head_sha") or "").strip()
    pr_num = inc.get("pr_number")
    if not inc_id or not head_sha or not pr_num:
        return

    print(f"[verifier] Verifying {inc_id} (PR #{pr_num} @ {head_sha[:12]})...")
    api_request(
        monarr_url,
        f"/api/v1/assistant/incidents/{inc_id}/verification",
        method="POST",
        api_key=api_key,
        payload={
            "head_sha": head_sha,
            "status": "running",
            "runner": os.uname().nodename,
            "summary": f"Verification started on {os.uname().nodename}",
            "tests_run": [],
        },
    )

    tmpdir = tempfile.mkdtemp(prefix=f"monarr-verify-pr{pr_num}-")
    wt_dir = os.path.join(tmpdir, "wt")
    try:
        rc_f, _, err_f = run_cmd(["git", "fetch", "origin", f"pull/{pr_num}/head"], cwd=repo_dir, timeout=60)
        if rc_f != 0:
            raise RuntimeError(f"git fetch pull/{pr_num}/head failed: {err_f}")

        rc_w, _, err_w = run_cmd(["git", "worktree", "add", "--detach", wt_dir, head_sha], cwd=repo_dir, timeout=45)
        if rc_w != 0:
            raise RuntimeError(f"git worktree add {head_sha} failed: {err_w}")

        rc_h, actual_sha, _ = run_cmd(["git", "rev-parse", "HEAD"], cwd=wt_dir, timeout=10)
        if rc_h != 0 or actual_sha.strip() != head_sha:
            raise RuntimeError(f"Checked out SHA {actual_sha.strip()} != expected {head_sha}")

        changed_files = inc.get("changed_files") or []
        if not changed_files:
            _, df_out, _ = run_cmd(["git", "show", "--pretty=", "--name-only", "HEAD"], cwd=wt_dir, timeout=10)
            changed_files = [ln.strip() for ln in df_out.splitlines() if ln.strip()]

        checks = determine_checks(changed_files)
        tests_run = []
        logs = []
        all_ok = True
        env_patch = os.environ.copy()
        env_patch["NO_PROXY"] = "127.0.0.1,localhost,192.168.1.100"

        for label, cmd in checks:
            tests_run.append(label)
            proc = subprocess.run(cmd, cwd=wt_dir, env=env_patch, capture_output=True, text=True, timeout=600)
            logs.append(f"$ {' '.join(cmd)} -> rc={proc.returncode}\n{proc.stdout[-1200:]}\n{proc.stderr[-800:]}")
            if proc.returncode != 0:
                all_ok = False
                break

        status_str = "pass" if all_ok else "fail"
        summary = (
            f"All {len(tests_run)} check(s) passed at {head_sha[:12]}"
            if all_ok
            else f"Verification failed on {tests_run[-1]} at {head_sha[:12]}"
        )
        api_request(
            monarr_url,
            f"/api/v1/assistant/incidents/{inc_id}/verification",
            method="POST",
            api_key=api_key,
            payload={
                "head_sha": head_sha,
                "status": status_str,
                "runner": os.uname().nodename,
                "summary": summary,
                "tests_run": tests_run,
                "log_excerpt": "\n---\n".join(logs)[-4000:],
            },
        )
        print(f"[verifier] {inc_id}: {status_str} ({summary})")
    except Exception as exc:
        try:
            api_request(
                monarr_url,
                f"/api/v1/assistant/incidents/{inc_id}/verification",
                method="POST",
                api_key=api_key,
                payload={
                    "head_sha": head_sha,
                    "status": "fail",
                    "runner": os.uname().nodename,
                    "summary": f"Verifier error: {exc}",
                    "tests_run": [],
                    "log_excerpt": str(exc)[:4000],
                },
            )
        except Exception:
            pass
        print(f"[verifier] {inc_id}: fail ({exc})", file=sys.stderr)
    finally:
        run_cmd(["git", "worktree", "remove", "--force", wt_dir], cwd=repo_dir, timeout=20)
        run_cmd(["git", "worktree", "prune"], cwd=repo_dir, timeout=15)
        shutil.rmtree(tmpdir, ignore_errors=True)


def poll_once(repo_dir, monarr_url, api_key):
    _, data = api_request(monarr_url, "/api/v1/assistant/incidents", method="GET", api_key=api_key)
    for inc in data.get("incidents") or []:
        st = inc.get("status")
        head_sha = (inc.get("head_sha") or (inc.get("repair") or {}).get("head_sha") or "").strip()
        pr_num = inc.get("pr_number")
        ver = inc.get("verification") if isinstance(inc.get("verification"), dict) else {}
        if not pr_num or not head_sha:
            continue
        if st in ("pr_open", "remediated") or (
            st in ("verified_pass", "verified_fail") and ver.get("head_sha") != head_sha
        ):
            verify_incident(repo_dir, monarr_url, api_key, inc)


def main():
    parser = argparse.ArgumentParser(description="Pull-based Mac verifier for Monarr Assistant PRs")
    parser.add_argument("--monarr-url", default=os.environ.get("MONARR_URL", "http://192.168.1.100:8787"))
    parser.add_argument("--api-key", default=os.environ.get("MONARR_API_KEY", ""))
    parser.add_argument("--repo-dir", default=os.environ.get("MONARR_REPO_DIR", os.getcwd()))
    parser.add_argument("--lock-file", default="/tmp/monarr_pr_verifier.lock")
    parser.add_argument("--interval", type=int, default=60)
    parser.add_argument("--once", action="store_true")
    args = parser.parse_args()

    lock_fh = open(args.lock_file, "w", encoding="utf-8")
    try:
        fcntl.flock(lock_fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        print("[verifier] Another verifier instance holds the lock; exiting cleanly.")
        return 0

    if args.once:
        poll_once(args.repo_dir, args.monarr_url, args.api_key)
        return 0

    while True:
        try:
            poll_once(args.repo_dir, args.monarr_url, args.api_key)
        except Exception as exc:
            print(f"[verifier] poll error: {exc}", file=sys.stderr)
        time.sleep(max(args.interval, 15))


if __name__ == "__main__":
    sys.exit(main())
