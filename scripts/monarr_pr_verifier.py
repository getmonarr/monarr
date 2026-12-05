#!/usr/bin/env python3
"""Pull-based Mac verification, zero-HIL auto-merge, and atomic NAS deployer for Monarr Assistant PRs.

Polls `GET /api/v1/assistant/incidents` on Monarr:
1. Checks out any `pr_open` or `remediated` PR at its exact `head_sha` in an isolated
   temporary git worktree, runs scoped tests (`cargo`, `node --check`, Python `unittest`),
   and posts a SHA-pinned verification attestation to
   `POST /api/v1/assistant/incidents/{id}/verification` (with `auto_merge=True` when
   `--auto-merge` is enabled so `monarr-assistant` immediately squash-merges and syncs
   `/home/agent/repo` on `nas-host`).
2. When `--auto-deploy` is enabled and any incident is `pr_merged` whose `merge_commit_sha`
   is not yet live on `nas-host` (`GET /api/v1/status`), builds in an isolated temp
   worktree from `origin/main`, cross-compiles `x86_64-unknown-linux-musl` (and/or rebuilds
   `monarr-assistant`), deploys gracefully (`docker stop -t 20`) with automatic health-check
   rollback on failure, and reconciles incidents to `deployed`.

Never uses hosted CI and runs Cargo strictly on Mac (never on the NAS).
"""

import argparse
import fcntl
import json
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request


_DIRECT_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))
_FAILED_DEPLOY_SHAS = set()

NAS_DOCKER = "docker"
NAS_MONARR_CONTAINER_DIR = "/var/lib/monarr/container"
NAS_MONARR_DATA_DIR = "/var/lib/monarr/data"
NAS_MONARR_CONFIG_DIR = "/var/lib/monarr/config"
NAS_MONARR_VAULT_KEY = "/var/lib/monarr/secrets/monarr.vault.key"
NAS_ASSISTANT_BUILD_DIR = "/var/lib/monarr-assistant/build"
NAS_ASSISTANT_HOME_DIR = "/var/lib/monarr-assistant/home"


def log_json(level, event, **fields):
    rec = {
        "timestamp": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "level": str(level).upper(),
        "target": "monarr_pr_verifier",
        "event": event,
    }
    for k, v in fields.items():
        if v is not None:
            rec[k] = v
    print(json.dumps(rec, separators=(",", ":"), default=str), flush=True)


def api_request(base_url, path, method="GET", payload=None, api_key="", timeout=20):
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


def run_cmd(cmd, cwd=None, timeout=600, env=None):
    proc = subprocess.run(
        cmd,
        cwd=cwd,
        env=env,
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    return proc.returncode, proc.stdout, proc.stderr


SHARED_CORE_CRATES = frozenset({"monarr-kernel", "monarr-core", "monarr-db"})
SHARED_DOWNSTREAM_CRATES = ("monarr-web",)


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
    seen_cmds = set()

    def add_cmd(label, cmd):
        key = tuple(cmd)
        if key not in seen_cmds:
            seen_cmds.add(key)
            commands.append((label, cmd))

    if run_assistant_py:
        add_cmd(
            "python unittest",
            ["python3", "-m", "unittest", "discover", "-s", "docker/assistant", "-p", "test_*.py", "-v"],
        )
    if run_web_js:
        add_cmd("node --check app.js", ["node", "--check", "crates/monarr-web/src/ui/app.js"])

    cargo_packages = sorted(c for c in crates if c != "monarr-bin")
    shared_core_touched = bool(crates & SHARED_CORE_CRATES)

    if root_touched or "monarr-bin" in crates:
        add_cmd("cargo check --workspace --tests", ["cargo", "check", "--workspace", "--tests"])
    for pkg in cargo_packages:
        add_cmd(f"cargo test -p {pkg}", ["cargo", "test", "-p", pkg, "--lib"])
    if shared_core_touched:
        for downstream in SHARED_DOWNSTREAM_CRATES:
            add_cmd(f"cargo test -p {downstream}", ["cargo", "test", "-p", downstream, "--lib"])
        add_cmd("cargo test --bin monarr", ["cargo", "test", "--bin", "monarr"])
    elif "monarr-bin" in crates:
        add_cmd("cargo test --bin monarr", ["cargo", "test", "--bin", "monarr"])

    if not commands:
        add_cmd("cargo check --workspace", ["cargo", "check", "--workspace"])

    return commands


def verify_incident(repo_dir, monarr_url, api_key, inc, auto_merge=False):
    inc_id = inc.get("id")
    head_sha = (inc.get("head_sha") or (inc.get("repair") or {}).get("head_sha") or "").strip()
    pr_num = inc.get("pr_number")
    if not inc_id or not head_sha or not pr_num:
        return None

    log_json("info", "verify_start", incident_id=inc_id, pr_number=pr_num, head_sha=head_sha[:12])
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
    ver_resp = None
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
        env_patch["NO_PROXY"] = "127.0.0.1,localhost"
        env_patch["CARGO_TARGET_DIR"] = os.path.join(repo_dir, "target")

        for label, cmd in checks:
            tests_run.append(label)
            rc, out, err = run_cmd(cmd, cwd=wt_dir, env=env_patch, timeout=600)
            logs.append(f"$ {' '.join(cmd)} -> rc={rc}\n{out[-1200:]}\n{err[-800:]}")
            if rc != 0:
                all_ok = False
                break

        status_str = "pass" if all_ok else "fail"
        summary = (
            f"All {len(tests_run)} check(s) passed at {head_sha[:12]}"
            if all_ok
            else f"Verification failed on {tests_run[-1]} at {head_sha[:12]}"
        )
        _, ver_resp = api_request(
            monarr_url,
            f"/api/v1/assistant/incidents/{inc_id}/verification",
            method="POST",
            api_key=api_key,
            payload={
                "head_sha": head_sha,
                "status": status_str,
                "auto_merge": bool(auto_merge and all_ok),
                "runner": os.uname().nodename,
                "summary": summary,
                "tests_run": tests_run,
                "log_excerpt": "\n---\n".join(logs)[-4000:],
            },
            timeout=90,
        )
        log_json(
            "info" if all_ok else "warn",
            "verify_done",
            incident_id=inc_id,
            pr_number=pr_num,
            status=status_str,
            auto_merge_result=(ver_resp or {}).get("auto_merge"),
        )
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
        log_json("error", "verify_error", incident_id=inc_id, pr_number=pr_num, error=str(exc))
    finally:
        run_cmd(["git", "worktree", "remove", "--force", wt_dir], cwd=repo_dir, timeout=20)
        run_cmd(["git", "worktree", "prune"], cwd=repo_dir, timeout=15)
        shutil.rmtree(tmpdir, ignore_errors=True)
    return ver_resp


def _sha_matches(a, b):
    a = (a or "").strip().lower()
    b = (b or "").strip().lower()
    if not a or not b or a == "unknown" or b == "unknown":
        return False
    return a.startswith(b) or b.startswith(a)


def deploy_assistant_to_nas(wt_dir, nas_host, monarr_status_url):
    dockerfile = os.path.join(wt_dir, "docker", "assistant", "Dockerfile")
    server_py = os.path.join(wt_dir, "docker", "assistant", "assistant_server.py")
    log_json("info", "deploy_assistant_start", nas_host=nas_host)
    rc, _, err = run_cmd(
        [
            "/usr/bin/scp",
            "-o",
            "ConnectTimeout=10",
            dockerfile,
            server_py,
            f"{nas_host}:{NAS_ASSISTANT_BUILD_DIR}/",
        ],
        timeout=60,
    )
    if rc != 0:
        raise RuntimeError(f"scp assistant files failed: {err}")

    remote_script = f"""set -e
DOCKER={shlex.quote(NAS_DOCKER)}
$DOCKER build -t monarr-assistant:local {shlex.quote(NAS_ASSISTANT_BUILD_DIR)}
$DOCKER stop -t 15 monarr-assistant 2>/dev/null || true
$DOCKER rm monarr-assistant 2>/dev/null || true
$DOCKER run -d --name monarr-assistant \
  --restart unless-stopped \
  --network host \
  --memory 1536m --memory-swap 1536m \
  --log-driver json-file --log-opt max-size=10m --log-opt max-file=10 \
  -e AUTO_MERGE_ENABLED=1 \
  -e MONARR_STATUS_URL={shlex.quote(monarr_status_url)} \
  -v {shlex.quote(NAS_ASSISTANT_HOME_DIR)}:/home/agent \
  monarr-assistant:local
for i in 1 2 3 4 5 6 7 8 9 10; do
  if curl -fsS --max-time 3 http://127.0.0.1:8788/health >/dev/null 2>&1; then
    echo "ASSISTANT_HEALTHY"
    exit 0
  fi
  sleep 1
done
echo "ASSISTANT_HEALTH_TIMEOUT" >&2
exit 1
"""
    rc2, out2, err2 = run_cmd(["/usr/bin/ssh", "-o", "ConnectTimeout=10", nas_host, remote_script], timeout=240)
    if rc2 != 0:
        raise RuntimeError(f"deploy assistant failed: {err2 or out2}")
    log_json("info", "deploy_assistant_done", nas_host=nas_host)


def verify_live_health(
    monarr_url,
    api_key,
    target_sha,
    nas_host,
    warmup_probes=20,
    warmup_interval=1.5,
    confirm_probes=3,
    confirm_interval=2.0,
):
    """Verify live status, SHA match, and absence of monarr.db-shm with bounded retry.

    Phase 1 waits for container bind warmup; Phase 2 runs `confirm_probes` (default 3)
    spaced `confirm_interval` (default 2s) apart, tolerating a single transient probe
    network hiccup while failing immediately on SHA mismatch or repeated failures;
    Phase 3 verifies `monarr.db-shm` absence with bounded retry on transient SSH blips.
    """
    warmed_up = False
    last_err = ""
    for _ in range(max(1, warmup_probes)):
        time.sleep(warmup_interval)
        try:
            st_code, st_body = api_request(
                monarr_url, "/api/v1/status", method="GET", api_key=api_key, timeout=5
            )
            live_sha = str((st_body or {}).get("git_sha") or "")
            if st_code == 200 and _sha_matches(live_sha, target_sha):
                warmed_up = True
                break
            last_err = f"status={st_code} live_sha={live_sha}"
        except Exception as exc:
            last_err = str(exc)

    if not warmed_up:
        return False, last_err

    # Bounded confirmation probes to absorb transient single-probe network hiccups
    ok_probes = 0
    for idx in range(max(1, confirm_probes)):
        if idx > 0:
            time.sleep(confirm_interval)
        try:
            st_code, st_body = api_request(
                monarr_url, "/api/v1/status", method="GET", api_key=api_key, timeout=5
            )
            live_sha = str((st_body or {}).get("git_sha") or "")
            if st_code == 200 and _sha_matches(live_sha, target_sha):
                ok_probes += 1
            elif st_code == 200 and live_sha:
                return False, f"SHA mismatch during confirmation: live_sha={live_sha}"
            else:
                last_err = f"status={st_code} live_sha={live_sha}"
        except Exception as exc:
            last_err = str(exc)

    required_ok = 2 if confirm_probes >= 3 else 1
    if ok_probes < required_ok:
        return False, f"health confirmation failed ({ok_probes}/{confirm_probes} ok): {last_err}"

    shm_ok = False
    for attempt in range(max(1, confirm_probes)):
        if attempt > 0:
            time.sleep(confirm_interval)
        rc_shm, out_shm, err_shm = run_cmd(
            [
                "/usr/bin/ssh",
                "-o",
                "ConnectTimeout=5",
                nas_host,
                f"if [ -e {shlex.quote(NAS_MONARR_DATA_DIR)}/monarr.db-shm ]; then echo DB_SHM_PRESENT; else echo OK; fi",
            ],
            timeout=15,
        )
        if "DB_SHM_PRESENT" in (out_shm or ""):
            return False, "monarr.db-shm unexpectedly present after restart"
        if rc_shm == 0 and "OK" in (out_shm or ""):
            shm_ok = True
            break
        last_err = f"ssh db-shm check failed (rc={rc_shm}): {(err_shm or out_shm or '').strip()}"

    if not shm_ok:
        return False, last_err

    return True, ""


def deploy_monarr_to_nas(repo_dir, wt_dir, target_sha, nas_host, monarr_url, api_key):
    zig_cc = os.path.join(repo_dir, "scripts", "zig-cc-x86_64-musl")
    zig_ar = os.path.join(repo_dir, "scripts", "zig-ar-x86_64-musl")
    if not (os.path.isfile(zig_cc) and os.path.isfile(zig_ar)):
        raise RuntimeError("Missing scripts/zig-cc-x86_64-musl or scripts/zig-ar-x86_64-musl")

    rc_sr, sysroot_out, _ = run_cmd(["rustc", "--print", "sysroot"], timeout=15)
    rc_vv, vv_out, _ = run_cmd(["rustc", "-vV"], timeout=15)
    host_triple = ""
    for line in (vv_out or "").splitlines():
        if line.startswith("host:"):
            host_triple = line.split(":", 1)[1].strip()
            break
    rust_lld = os.path.join((sysroot_out or "").strip(), "lib", "rustlib", host_triple, "bin", "rust-lld")
    if rc_sr != 0 or rc_vv != 0 or not os.path.isfile(rust_lld):
        raise RuntimeError(f"Could not locate rust-lld at {rust_lld}")

    build_env = os.environ.copy()
    build_env["CC_x86_64_unknown_linux_musl"] = zig_cc
    build_env["AR_x86_64_unknown_linux_musl"] = zig_ar
    build_env["CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER"] = rust_lld
    build_env["RUSTFLAGS"] = "-C linker-flavor=ld.lld -C target-feature=+crt-static"
    build_env["CARGO_TARGET_DIR"] = os.path.join(repo_dir, "target")
    build_env["MONARR_GIT_SHA"] = target_sha[:12]
    build_env["MONARR_BUILD_UTC"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())

    log_json("info", "deploy_monarr_build_start", target_sha=target_sha[:12])
    rc_b, out_b, err_b = run_cmd(
        [
            "cargo", "build", "--release", "--target", "x86_64-unknown-linux-musl",
            "--no-default-features", "--features", "nas-mediacenter", "--bin", "monarr",
        ],
        cwd=wt_dir,
        env=build_env,
        timeout=1200,
    )
    if rc_b != 0:
        raise RuntimeError(f"musl cross-compile failed: {(err_b or out_b)[-1500:]}")

    bin_path = os.path.join(repo_dir, "target", "x86_64-unknown-linux-musl", "release", "monarr")
    if not os.path.isfile(bin_path):
        raise RuntimeError(f"Built binary not found at {bin_path}")

    log_json("info", "deploy_monarr_upload", target_sha=target_sha[:12], size_bytes=os.path.getsize(bin_path))
    rc_u, _, err_u = run_cmd(
        [
            "/usr/bin/scp",
            "-o",
            "ConnectTimeout=10",
            bin_path,
            f"{nas_host}:{NAS_MONARR_CONTAINER_DIR}/monarr.new",
        ],
        timeout=120,
    )
    if rc_u != 0:
        raise RuntimeError(f"scp monarr binary failed: {err_u}")

    swap_script = f"""set -e
DOCKER={shlex.quote(NAS_DOCKER)}
CDIR={shlex.quote(NAS_MONARR_CONTAINER_DIR)}
chmod +x "$CDIR/monarr.new"
if [ -f "$CDIR/monarr" ]; then
  cp -f "$CDIR/monarr" "$CDIR/monarr.prev"
fi
mv -f "$CDIR/monarr.new" "$CDIR/monarr"
$DOCKER build -t monarr:local "$CDIR"
$DOCKER stop -t 20 monarr 2>/dev/null || true
$DOCKER rm monarr 2>/dev/null || true
$DOCKER run -d --name monarr \
  --restart unless-stopped \
  --network host \
  --read-only \
  --cap-drop ALL \
  --security-opt no-new-privileges \
  --tmpfs /tmp:rw,nosuid,nodev,size=32m \
  --memory 256m --memory-swap 256m \
  --log-driver json-file --log-opt max-size=10m --log-opt max-file=10 \
  -e MIMALLOC_PURGE_DELAY=0 \
  -e MIMALLOC_PURGE_DECOMMITS=1 \
  -e MIMALLOC_ARENA_EAGER_COMMIT=0 \
  -e MONARR_VAULT_KEY_FILE=/run/secrets/monarr_vault_key \
  -v {shlex.quote(NAS_MONARR_VAULT_KEY)}:/run/secrets/monarr_vault_key:ro \
  -v {shlex.quote(NAS_MONARR_DATA_DIR)}:/var/lib/monarr \
  -v {shlex.quote(NAS_MONARR_CONFIG_DIR)}:/config \
  -v /data:/data \
  monarr:local
"""
    rc_s, out_s, err_s = run_cmd(["/usr/bin/ssh", "-o", "ConnectTimeout=10", nas_host, swap_script], timeout=180)
    if rc_s != 0:
        raise RuntimeError(f"NAS monarr swap failed: {err_s or out_s}")

    # Verify live status & SHA + absence of monarr.db-shm; auto-rollback on failure
    healthy, last_err = verify_live_health(monarr_url, api_key, target_sha, nas_host)

    if not healthy:
        log_json("error", "deploy_monarr_rollback", target_sha=target_sha[:12], reason=last_err)
        rollback_script = f"""set -e
DOCKER={shlex.quote(NAS_DOCKER)}
CDIR={shlex.quote(NAS_MONARR_CONTAINER_DIR)}
mv -f "$CDIR/monarr.prev" "$CDIR/monarr"
$DOCKER build -t monarr:local "$CDIR"
$DOCKER stop -t 20 monarr 2>/dev/null || true
$DOCKER rm monarr 2>/dev/null || true
$DOCKER run -d --name monarr \
  --restart unless-stopped \
  --network host \
  --read-only \
  --cap-drop ALL \
  --security-opt no-new-privileges \
  --tmpfs /tmp:rw,nosuid,nodev,size=32m \
  --memory 256m --memory-swap 256m \
  --log-driver json-file --log-opt max-size=10m --log-opt max-file=10 \
  -e MIMALLOC_PURGE_DELAY=0 \
  -e MIMALLOC_PURGE_DECOMMITS=1 \
  -e MIMALLOC_ARENA_EAGER_COMMIT=0 \
  -e MONARR_VAULT_KEY_FILE=/run/secrets/monarr_vault_key \
  -v {shlex.quote(NAS_MONARR_VAULT_KEY)}:/run/secrets/monarr_vault_key:ro \
  -v {shlex.quote(NAS_MONARR_DATA_DIR)}:/var/lib/monarr \
  -v {shlex.quote(NAS_MONARR_CONFIG_DIR)}:/config \
  -v /data:/data \
  monarr:local
"""
        run_cmd(["/usr/bin/ssh", "-o", "ConnectTimeout=10", nas_host, rollback_script], timeout=180)
        raise RuntimeError(f"New build failed verification ({last_err}); rolled back to previous binary")

    log_json("info", "deploy_monarr_verified", target_sha=target_sha[:12])


def maybe_auto_deploy(repo_dir, monarr_url, api_key, nas_host):
    _, inc_data = api_request(monarr_url, "/api/v1/assistant/incidents", method="GET", api_key=api_key)
    merged_incidents = [
        inc for inc in (inc_data.get("incidents") or []) if inc.get("status") == "pr_merged"
    ]
    if not merged_incidents:
        return False

    _, st_body = api_request(monarr_url, "/api/v1/status", method="GET", api_key=api_key)
    running_sha = str((st_body or {}).get("git_sha") or "").strip()

    rc_f, _, err_f = run_cmd(["git", "fetch", "origin", "main"], cwd=repo_dir, timeout=60)
    if rc_f != 0:
        log_json("warn", "deploy_fetch_failed", error=err_f)
        return False
    rc_h, target_sha_out, _ = run_cmd(["git", "rev-parse", "origin/main"], cwd=repo_dir, timeout=10)
    target_sha = target_sha_out.strip()
    if rc_h != 0 or not target_sha:
        return False

    if _sha_matches(running_sha, target_sha):
        # Already deployed; poke assistant reconciler to transition pr_merged -> deployed
        run_cmd(
            ["/usr/bin/ssh", "-o", "ConnectTimeout=5", nas_host, "curl -sS -X POST http://127.0.0.1:8788/v1/reconcile"],
            timeout=20,
        )
        return False

    if target_sha in _FAILED_DEPLOY_SHAS:
        return False

    # Check what changed since running_sha
    changed_files = []
    if running_sha and running_sha != "unknown":
        rc_d, diff_out, _ = run_cmd(
            ["git", "diff", "--name-only", f"{running_sha}..{target_sha}"],
            cwd=repo_dir,
            timeout=15,
        )
        if rc_d == 0:
            changed_files = [ln.strip() for ln in diff_out.splitlines() if ln.strip()]

    assistant_changed = any(p.startswith("docker/assistant/") for p in changed_files)
    monarr_changed = (not changed_files) or any(
        p.startswith(("bin/", "crates/", "Cargo.toml", "Cargo.lock")) for p in changed_files
    )

    tmpdir = tempfile.mkdtemp(prefix=f"monarr-deploy-{target_sha[:8]}-")
    wt_dir = os.path.join(tmpdir, "wt")
    try:
        rc_w, _, err_w = run_cmd(["git", "worktree", "add", "--detach", wt_dir, target_sha], cwd=repo_dir, timeout=45)
        if rc_w != 0:
            raise RuntimeError(f"git worktree add {target_sha} failed: {err_w}")

        if assistant_changed:
            deploy_assistant_to_nas(wt_dir, nas_host, monarr_url.rstrip("/") + "/api/v1/status")
        if monarr_changed:
            deploy_monarr_to_nas(repo_dir, wt_dir, target_sha, nas_host, monarr_url, api_key)

        # Ensure /home/agent/repo on NAS is synced and reconcile pr_merged -> deployed
        run_cmd(
            [
                "/usr/bin/ssh",
                "-o",
                "ConnectTimeout=5",
                nas_host,
                "curl -sS -X POST http://127.0.0.1:8788/v1/sync-repo && curl -sS -X POST http://127.0.0.1:8788/v1/reconcile",
            ],
            timeout=45,
        )
        log_json(
            "info",
            "auto_deploy_complete",
            target_sha=target_sha[:12],
            monarr_deployed=monarr_changed,
            assistant_deployed=assistant_changed,
        )
        return True
    except Exception as exc:
        _FAILED_DEPLOY_SHAS.add(target_sha)
        log_json("error", "auto_deploy_failed", target_sha=target_sha[:12], error=str(exc))
        return False
    finally:
        run_cmd(["git", "worktree", "remove", "--force", wt_dir], cwd=repo_dir, timeout=20)
        run_cmd(["git", "worktree", "prune"], cwd=repo_dir, timeout=15)
        shutil.rmtree(tmpdir, ignore_errors=True)


def poll_once(repo_dir, monarr_url, api_key, auto_merge=False, auto_deploy=False, nas_host="nas-host"):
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
            verify_incident(repo_dir, monarr_url, api_key, inc, auto_merge=auto_merge)
        elif auto_merge and st == "verified_pass" and ver.get("head_sha") == head_sha:
            try:
                _, m_res = api_request(
                    monarr_url,
                    f"/api/v1/assistant/incidents/{inc['id']}/merge",
                    method="POST",
                    api_key=api_key,
                    payload={"head_sha": head_sha, "auto_merge": True},
                    timeout=90,
                )
                log_json("info", "auto_merge_verified_pass", incident_id=inc["id"], pr_number=pr_num, result=m_res)
            except Exception as exc:
                log_json("warn", "auto_merge_verified_pass_failed", incident_id=inc["id"], pr_number=pr_num, error=str(exc))

    if auto_deploy:
        maybe_auto_deploy(repo_dir, monarr_url, api_key, nas_host)


def main():
    parser = argparse.ArgumentParser(description="Zero-HIL Mac verifier, auto-merger & NAS deployer for Monarr Assistant PRs")
    parser.add_argument("--monarr-url", default=os.environ.get("MONARR_URL", "http://192.168.1.100:8787"))
    parser.add_argument("--api-key", default=os.environ.get("MONARR_API_KEY", ""))
    parser.add_argument("--repo-dir", default=os.environ.get("MONARR_REPO_DIR", os.getcwd()))
    parser.add_argument("--nas-host", default=os.environ.get("MONARR_NAS_HOST", "nas-host"))
    parser.add_argument("--auto-merge", action="store_true", default=os.environ.get("MONARR_AUTO_MERGE", "1") == "1")
    parser.add_argument("--no-auto-merge", dest="auto_merge", action="store_false")
    parser.add_argument("--auto-deploy", action="store_true", default=os.environ.get("MONARR_AUTO_DEPLOY", "1") == "1")
    parser.add_argument("--no-auto-deploy", dest="auto_deploy", action="store_false")
    parser.add_argument("--lock-file", default="/tmp/monarr_pr_verifier.lock")
    parser.add_argument("--interval", type=int, default=45)
    parser.add_argument("--once", action="store_true")
    args = parser.parse_args()

    lock_fh = open(args.lock_file, "w", encoding="utf-8")
    try:
        fcntl.flock(lock_fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        log_json("info", "already_running_exit")
        return 0

    log_json(
        "info",
        "verifier_started",
        monarr_url=args.monarr_url,
        repo_dir=args.repo_dir,
        nas_host=args.nas_host,
        auto_merge=args.auto_merge,
        auto_deploy=args.auto_deploy,
        interval=args.interval,
    )

    if args.once:
        poll_once(
            args.repo_dir,
            args.monarr_url,
            args.api_key,
            auto_merge=args.auto_merge,
            auto_deploy=args.auto_deploy,
            nas_host=args.nas_host,
        )
        return 0

    while True:
        try:
            poll_once(
                args.repo_dir,
                args.monarr_url,
                args.api_key,
                auto_merge=args.auto_merge,
                auto_deploy=args.auto_deploy,
                nas_host=args.nas_host,
            )
        except Exception as exc:
            log_json("error", "poll_error", error=str(exc))
        time.sleep(max(args.interval, 15))


if __name__ == "__main__":
    sys.exit(main())
