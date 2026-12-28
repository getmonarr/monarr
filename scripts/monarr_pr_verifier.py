#!/usr/bin/env python3
"""Pull-based Mac verification, zero-HIL auto-merge, and gated NAS deployer for Monarr Assistant PRs.

Polls `GET /api/v1/assistant/incidents` on Monarr:
1. Checks out any `pr_open` or `remediated` PR at its exact `head_sha` in an isolated
   temporary git worktree, runs scoped tests (`cargo`, `node --check`, Python `unittest`),
   and posts a SHA-pinned verification attestation to
   `POST /api/v1/assistant/incidents/{id}/verification` (with `auto_merge=True` when
   `--auto-merge` is enabled so `monarr-assistant` immediately squash-merges and syncs
   `/home/agent/repo` on `nas-host`).
2. Production auto-deploy is DISABLED by default (`--no-auto-deploy` / `MONARR_AUTO_DEPLOY=0`).
   When `--auto-deploy` (`MONARR_AUTO_DEPLOY=1`) is explicitly enabled by the operator,
   verifies live container config/mount and `compiled_modules == 26` parity fail-closed,
   then delegates strictly to `scripts/release/{build.sh,stage-image.sh,verify-idle.sh,activate.sh}`
   so live mounts, memory settings, runtime tools, SQLite backups, and `.vault.key` coupling
   are preserved atomically without ever running destructive `docker rm` / `docker run` commands.

Never uses hosted CI and runs Cargo strictly on Mac (never on the NAS).
"""

import argparse
import fcntl
import gzip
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

if __package__:
    from .release import module_gate
else:
    from release import module_gate


_DIRECT_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))
_FAILED_DEPLOY_SHAS = set()

NAS_DOCKER = "docker"
NAS_MONARR_DEPLOY_ROOT = "/var/lib/monarr"
NAS_MONARR_DATA_DIR = "/var/lib/monarr/data"
DEFAULT_RUNTIME_BASE = "monarr:runtime-20261223"
EXPECTED_PROD_COMPILED_MODULES = len(module_gate.BASELINE)
MIN_CONTAINER_MEMORY_BYTES = 1024 * 1024 * 1024  # 1 GiB minimum when a memory limit is configured
NAS_ASSISTANT_BUILD_DIR = "/var/lib/monarr-assistant/build"
NAS_ASSISTANT_HOME_DIR = "/var/lib/monarr-assistant/home"
RELEASE_REQUIRED_SCRIPTS = (
    "build.sh",
    "stage-image.sh",
    "verify-idle.sh",
    "activate.sh",
    "module_gate.py",
    "restore_set.py",
)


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


def run_cmd(cmd, cwd=None, timeout=600, env=None, input_text=None):
    proc = subprocess.run(
        cmd,
        cwd=cwd,
        env=env,
        input=input_text,
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    return proc.returncode, proc.stdout, proc.stderr


SHARED_CORE_CRATES = frozenset({"monarr-kernel", "monarr-core", "monarr-db"})
SHARED_DOWNSTREAM_CRATES = ("monarr-web",)
WASM_UI_GZ_CAP_BYTES = 2_097_152
WASM_GLOBE_GZ_CAP_BYTES = 65_536
WASM_DIST_DIR_REL = os.path.join("crates", "monarr-web", "src", "ui", "dist")
WASM_GLOBE_JS_REL = os.path.join("crates", "monarr-web", "src", "ui", "dist", "globe.min.js")
WASM_GLOBE_ASSET_NAME = "globe.min.js"
WASM_GLOBE_ON_DEMAND_ASSET_NAMES = (
    "globe.min.js",
    "monarr_globe.js",
    "monarr_globe_bg.wasm",
)
WASM_DIST_ASSET_NAMES = (
    "monarr_ui_bg.wasm",
    "monarr_ui.js",
    "monarr_ui.css",
    "monarr_boot.js",
)
PROXY_ENV_VARS = (
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "http_proxy",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
)
QBIT_CLIENT_TRIGGER_PREFIXES = (
    "crates/monarr-clients/",
    "crates/monarr-metainfo/",
    "crates/monarr-storage/",
    "crates/monarr-core/",
)
QBIT_CLIENT_TRIGGER_FILES = frozenset({"Cargo.toml", "Cargo.lock"})
QBIT_CLIENT_CHECKS = (
    (
        "cargo clippy -p monarr-clients (--all-targets)",
        [
            "cargo",
            "clippy",
            "-p",
            "monarr-clients",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ],
    ),
    (
        "cargo test -p monarr-clients",
        ["cargo", "test", "-p", "monarr-clients"],
    ),
)
# A source checkout can measure the versioned assets with the exact same
# compressor as monarr-web. Retain a conservative check for standalone dist
# directories, where the Rust renderer and its other input files are absent.
_WASM_BUNDLE_CMD = ["cargo", "run", "--locked", "--quiet", "-p", "xtask", "--", "bundle"]
_WASM_BUNDLE_SRC = os.path.join("bin", "xtask", "src", "bundle.rs")
_WASM_CAP_CHECK_PY = (
    "import gzip, os, sys, subprocess, json; "
    f"d = {WASM_DIST_DIR_REL!r}; "
    f"names = {WASM_DIST_ASSET_NAMES!r}; "
    f"globe = {WASM_GLOBE_JS_REL!r}; "
    f"globe_name = {WASM_GLOBE_ASSET_NAME!r}; "
    f"globe_names = {WASM_GLOBE_ON_DEMAND_ASSET_NAMES!r}; "
    f"limit = {WASM_UI_GZ_CAP_BYTES}; "
    f"globe_limit = {WASM_GLOBE_GZ_CAP_BYTES}; "
    "assets = [(n, os.path.join(d, n)) for n in names] + [(globe_name, globe)]; "
    "missing = [p for _, p in assets if not os.path.isfile(p)]; "
    "assert not missing, f'missing dist/ui files: {missing}'; "
    f"has_xtask = os.path.isfile({_WASM_BUNDLE_SRC!r}); "
    f"report = json.loads(subprocess.check_output({_WASM_BUNDLE_CMD!r})) if has_xtask else None; "
    "sizes = report.get('gzip_bytes') if has_xtask else {n: len(gzip.compress(open(p, 'rb').read(), 9)) for n, p in assets}; "
    "globe_sizes = (report.get('globe_on_demand') or {}).get('gzip_bytes') if (has_xtask and isinstance(report, dict) and isinstance(report.get('globe_on_demand'), dict)) else None; "
    "assert (isinstance(sizes, dict) and set(sizes) == set(names) and all(isinstance(v, int) and not isinstance(v, bool) and v >= 0 for v in sizes.values()) and isinstance(globe_sizes, dict) and set(globe_sizes) == set(globe_names) and all(isinstance(v, int) and not isinstance(v, bool) and v >= 0 for v in globe_sizes.values())) if has_xtask else (set(sizes) == {n for n, _ in assets}), 'incomplete WASM bundle report'; "
    "total = sum(sizes.values()); "
    "globe_total = sum(globe_sizes.values()) if has_xtask else None; "
    "print('WASM_GZ_TOTAL', total, sizes, ('GLOBE_GZ_TOTAL', globe_total, globe_sizes) if has_xtask else ''); "
    "sys.exit(0 if (total <= limit and (not has_xtask or globe_total <= globe_limit)) else 1)"
)


def _merged_no_proxy(existing):
    parts = [p.strip() for p in (existing or "").split(",") if p.strip()]
    for host in ("127.0.0.1", "localhost"):
        if host not in parts:
            parts.append(host)
    return ",".join(parts)


def build_subprocess_env(
    repo_dir=None,
    is_wasm=False,
    preserve_target_dir=False,
    strip_proxies=False,
    is_cargo_test=False,
):
    env = os.environ.copy()
    if strip_proxies:
        for var in PROXY_ENV_VARS:
            env.pop(var, None)
    if is_cargo_test:
        env.setdefault("RUST_TEST_THREADS", "2")
        env.setdefault("CARGO_PROFILE_DEV_DEBUG", "0")
        env.setdefault("CARGO_PROFILE_TEST_DEBUG", "0")
    no_proxy = _merged_no_proxy(env.get("NO_PROXY") or env.get("no_proxy"))
    env["NO_PROXY"] = no_proxy
    env["no_proxy"] = no_proxy
    if preserve_target_dir and env.get("CARGO_TARGET_DIR"):
        if is_wasm:
            wasm_override = env.get("CARGO_WASM_TARGET_DIR")
            if wasm_override:
                env["CARGO_TARGET_DIR"] = wasm_override
            else:
                sibling_wasm = os.path.join(os.path.dirname(env["CARGO_TARGET_DIR"]), "target-wasm")
                if os.path.isdir(sibling_wasm):
                    env["CARGO_TARGET_DIR"] = sibling_wasm
    elif repo_dir:
        target_name = "target-wasm" if is_wasm else "target"
        env["CARGO_TARGET_DIR"] = os.path.join(repo_dir, target_name)
    return env


def _is_wasm_cmd(cmd):
    joined = " ".join(cmd)
    return (
        "wasm32-unknown-unknown" in joined
        or "build_ui_wasm.sh" in joined
        or "crates/monarr-ui/Cargo.toml" in joined
    )


def _is_cargo_test_cmd(cmd):
    return len(cmd) >= 2 and cmd[0] == "cargo" and cmd[1] == "test"


def build_assistant_curl_script(endpoints, assistant_token=""):
    """Build a POSIX shell script to POST to local monarr-assistant endpoints with Bearer auth."""
    token = (assistant_token or "").strip()
    lines = ["set -e"]
    if token:
        lines.append(f"ASSISTANT_AUTH_TOKEN={shlex.quote(token)}")
    else:
        lines.append('ASSISTANT_AUTH_TOKEN="${ASSISTANT_AUTH_TOKEN:-}"')
        lines.append(
            f'if [ -z "$ASSISTANT_AUTH_TOKEN" ] && [ -f {shlex.quote(NAS_ASSISTANT_HOME_DIR + "/.assistant_token")} ]; then '
            f'ASSISTANT_AUTH_TOKEN="$(tr -d "\\r\\n" < {shlex.quote(NAS_ASSISTANT_HOME_DIR + "/.assistant_token")})"; fi'
        )
    for ep in endpoints:
        path = ep if ep.startswith("/") else f"/{ep}"
        url = f"http://127.0.0.1:8788{path}"
        lines.append(
            'if [ -n "$ASSISTANT_AUTH_TOKEN" ]; then '
            f'curl -fsS --max-time 15 -X POST -H "Authorization: Bearer $ASSISTANT_AUTH_TOKEN" {shlex.quote(url)}; '
            "else "
            'echo "ERROR: ASSISTANT_AUTH_TOKEN is required for monarr-assistant calls" >&2; exit 1; '
            "fi"
        )
    return "\n".join(lines) + "\n"


def call_assistant_over_ssh(nas_host, endpoints, assistant_token="", timeout=30):
    script = build_assistant_curl_script(endpoints, assistant_token=assistant_token)
    return run_cmd(
        ["/usr/bin/ssh", "-o", "ConnectTimeout=5", nas_host, "sh", "-s"],
        timeout=timeout,
        input_text=script,
    )


def detect_pr_changed_files(wt_dir, base_ref="origin/main"):
    """Return all files modified across the PR commit range (`merge-base..HEAD`)."""
    rc_mb, mb_out, _ = run_cmd(["git", "merge-base", base_ref, "HEAD"], cwd=wt_dir, timeout=15)
    base_sha = (mb_out or "").strip()
    if rc_mb == 0 and base_sha:
        rc_d, diff_out, _ = run_cmd(
            ["git", "diff", "--name-only", f"{base_sha}..HEAD"],
            cwd=wt_dir,
            timeout=15,
        )
        if rc_d == 0:
            files = [ln.strip() for ln in diff_out.splitlines() if ln.strip()]
            if files:
                return files
    rc_s, df_out, _ = run_cmd(
        ["git", "show", "--pretty=", "--name-only", "HEAD"],
        cwd=wt_dir,
        timeout=10,
    )
    if rc_s == 0:
        return [ln.strip() for ln in df_out.splitlines() if ln.strip()]
    return []


def _valid_size_map(mapping, expected_keys):
    return (
        isinstance(mapping, dict)
        and set(mapping) == set(expected_keys)
        and all(
            isinstance(v, int) and not isinstance(v, bool) and v >= 0
            for v in mapping.values()
        )
    )


def check_wasm_dist_gzip_cap(
    dist_dir=WASM_DIST_DIR_REL,
    limit_bytes=WASM_UI_GZ_CAP_BYTES,
    globe_js_path=None,
    globe_limit_bytes=WASM_GLOBE_GZ_CAP_BYTES,
):
    if globe_js_path is None:
        globe_js_path = os.path.join(os.path.normpath(dist_dir), WASM_GLOBE_ASSET_NAME)
    asset_paths = [(name, os.path.join(dist_dir, name)) for name in WASM_DIST_ASSET_NAMES]
    asset_paths.append((WASM_GLOBE_ASSET_NAME, globe_js_path))

    missing = [path for _, path in asset_paths if not os.path.isfile(path)]
    if missing:
        raise RuntimeError(f"Missing WASM UI asset file(s): {', '.join(missing)}")

    root = os.path.abspath(dist_dir)
    for _ in WASM_DIST_DIR_REL.split(os.sep):
        root = os.path.dirname(root)
    if (os.path.abspath(dist_dir) == os.path.join(root, WASM_DIST_DIR_REL)
            and os.path.abspath(globe_js_path) == os.path.join(root, WASM_GLOBE_JS_REL)
            and os.path.isfile(os.path.join(root, _WASM_BUNDLE_SRC))):
        report = json.loads(subprocess.check_output(_WASM_BUNDLE_CMD, cwd=root))
        breakdown = report.get("gzip_bytes") if isinstance(report, dict) else None
        globe_section = report.get("globe_on_demand") if isinstance(report, dict) else None
        globe_breakdown = globe_section.get("gzip_bytes") if isinstance(globe_section, dict) else None
        if (
            not _valid_size_map(breakdown, WASM_DIST_ASSET_NAMES)
            or not _valid_size_map(globe_breakdown, WASM_GLOBE_ON_DEMAND_ASSET_NAMES)
        ):
            raise RuntimeError("Incomplete WASM bundle report")
        total = sum(breakdown.values())
        if total > limit_bytes:
            raise RuntimeError(
                f"WASM UI gzipped bundle {total} B exceeds {limit_bytes} B limit ({breakdown})"
            )
        globe_total = sum(globe_breakdown.values())
        if globe_total > globe_limit_bytes:
            raise RuntimeError(
                f"On-demand globe gzipped bundle {globe_total} B exceeds {globe_limit_bytes} B limit ({globe_breakdown})"
            )
        return total, breakdown
    else:
        breakdown = {}
        for name, path in asset_paths:
            with open(path, "rb") as fh:
                breakdown[name] = len(gzip.compress(fh.read(), compresslevel=9))
        total = sum(breakdown.values())
        if total > limit_bytes:
            raise RuntimeError(
                f"WASM UI gzipped bundle {total} B exceeds {limit_bytes} B limit ({breakdown})"
            )
        return total, breakdown


def determine_checks(changed_files):
    crates = set()
    run_globe_js = False
    run_ui_wasm_build = False
    run_ui_dist_checks = False
    run_transition_checks = False
    run_transition_web_tests = False
    run_qbit_client_checks = False
    run_nas_feature_check = False
    run_assistant_py = False
    run_verifier_py = False
    run_docs_parity_py = False
    run_unraid_xml = False
    run_ui_fmt_and_host_tests = False
    run_tear_fmt_check = False
    run_root_deny = False
    run_ui_deny = False
    run_tear_deny = False
    run_xtask_tests = False
    run_rust_fmt_check = False
    run_secret_scan = False
    root_touched = False

    for path in changed_files:
        p = path.strip()
        if not p:
            continue
        if p == "deny.toml":
            run_root_deny = True
            run_ui_deny = True
            run_tear_deny = True
        elif p in ("SECURITY.md", "rust-toolchain.toml", "Dockerfile", "scripts/ci/check_docs_parity.py"):
            run_docs_parity_py = True
        elif p in QBIT_CLIENT_TRIGGER_FILES:
            root_touched = True
            run_nas_feature_check = True
            run_qbit_client_checks = True
            run_root_deny = True
            run_rust_fmt_check = True
        elif p in ("crates/monarr-ui/Cargo.toml", "crates/monarr-ui/Cargo.lock"):
            run_ui_wasm_build = True
            run_ui_dist_checks = True
            run_ui_fmt_and_host_tests = True
            run_ui_deny = True
            run_rust_fmt_check = True
        elif p in ("crates/monarr-web/build.rs", "crates/monarr-web/ui_bundle.rs", "crates/monarr-web/src/ui_bundle.rs"):
            crates.add("monarr-web")
            run_ui_dist_checks = True
            run_nas_feature_check = True
            run_rust_fmt_check = True
        elif p in ("scripts/build_ui_wasm.sh", "scripts/monarr_css.rs",
                   "scripts/monarr_js.rs", "scripts/monarr_wasm.rs"):
            run_ui_wasm_build = True
            run_ui_dist_checks = True
        elif p in ("scripts/monarr_pr_verifier.py", "scripts/test_monarr_pr_verifier.py"):
            run_verifier_py = True
        elif p == "docker/unraid/my-monarr.xml":
            run_unraid_xml = True
        elif p.startswith("tools/tear/"):
            run_tear_fmt_check = True
            run_tear_deny = True
            run_secret_scan = True
        elif p.startswith("bin/xtask/"):
            run_xtask_tests = True
            run_rust_fmt_check = True
        elif p.startswith("crates/monarr-ui/"):
            run_ui_wasm_build = True
            run_ui_dist_checks = True
            run_ui_fmt_and_host_tests = True
            run_rust_fmt_check = True
        elif p.startswith("crates/"):
            parts = p.split("/")
            if len(parts) >= 2 and parts[1] != "monarr-ui":
                crates.add(parts[1])
                run_nas_feature_check = True
                run_rust_fmt_check = True
            if p.startswith(QBIT_CLIENT_TRIGGER_PREFIXES):
                run_qbit_client_checks = True
            if p.startswith("crates/monarr-transition/") or p.startswith("crates/monarr-db/"):
                run_transition_checks = True
            if p == "crates/monarr-web/src/ui/globe.js":
                run_globe_js = True
                run_ui_wasm_build = True
            if p.startswith("crates/monarr-web/src/ui/dist/") or p.startswith("crates/monarr-web/src/ui/"):
                run_ui_dist_checks = True
            if p == "crates/monarr-web/src/middleware.rs":
                run_docs_parity_py = True
        elif p.startswith("bin/monarr/"):
            crates.add("monarr-bin")
            run_nas_feature_check = True
            run_rust_fmt_check = True
            if p == "bin/monarr/src/transition.rs":
                run_transition_checks = True
                run_transition_web_tests = True
        elif p.startswith("docker/assistant/"):
            run_assistant_py = True
        if p.endswith((".rs", ".toml", ".lock", ".js", ".mjs", ".cjs", ".py", ".yml", ".yaml", ".sh")):
            run_secret_scan = True

    commands = []
    seen_cmds = set()

    def add_cmd(label, cmd):
        key = tuple(cmd)
        if key not in seen_cmds:
            seen_cmds.add(key)
            commands.append((label, cmd))

    if run_secret_scan:
        add_cmd("gitleaks detect", ["gitleaks", "detect", "--no-banner", "--redact"])
    if run_rust_fmt_check:
        add_cmd("cargo fmt --all --check", ["cargo", "fmt", "--all", "--", "--check"])
    if run_ui_fmt_and_host_tests:
        add_cmd(
            "cargo fmt monarr-ui --check",
            ["cargo", "fmt", "--manifest-path", "crates/monarr-ui/Cargo.toml", "--", "--check"],
        )
    if run_tear_fmt_check:
        add_cmd(
            "cargo fmt tools/tear --check",
            ["cargo", "fmt", "--manifest-path", "tools/tear/Cargo.toml", "--", "--check"],
        )
    if run_root_deny:
        add_cmd("cargo deny --offline check (root)", ["cargo", "deny", "--offline", "check"])
    if run_ui_deny:
        add_cmd(
            "cargo deny --offline check (monarr-ui)",
            ["cargo", "deny", "--offline", "--manifest-path", "crates/monarr-ui/Cargo.toml", "check"],
        )
    if run_tear_deny:
        add_cmd(
            "cargo deny --offline check (tools/tear)",
            ["cargo", "deny", "--offline", "--manifest-path", "tools/tear/Cargo.toml", "check"],
        )
    if run_docs_parity_py:
        add_cmd(
            "check docs/CSP/toolchain parity",
            [sys.executable, "scripts/ci/check_docs_parity.py"],
        )
    if run_xtask_tests:
        add_cmd("cargo test -p xtask", ["cargo", "test", "-p", "xtask"])
    if run_assistant_py:
        add_cmd(
            "python unittest",
            [sys.executable, "-m", "unittest", "discover", "-s", "docker/assistant", "-p", "test_*.py", "-v"],
        )
    if run_verifier_py:
        add_cmd(
            "python py_compile monarr_pr_verifier.py",
            [sys.executable, "-m", "py_compile", "scripts/monarr_pr_verifier.py"],
        )
        add_cmd(
            "python unittest test_monarr_pr_verifier.py",
            [sys.executable, "-m", "unittest", "scripts/test_monarr_pr_verifier.py", "-v"],
        )
    if run_unraid_xml:
        add_cmd(
            "validate unraid XML",
            [sys.executable, "-c", "import xml.etree.ElementTree as ET; ET.parse('docker/unraid/my-monarr.xml')"],
        )
    if run_globe_js:
        add_cmd("node --check globe.js", ["node", "--check", "crates/monarr-web/src/ui/globe.js"])
    if run_ui_fmt_and_host_tests:
        add_cmd(
            "cargo test monarr-ui (host)",
            ["cargo", "test", "--manifest-path", "crates/monarr-ui/Cargo.toml"],
        )
    if run_ui_dist_checks:
        add_cmd(
            "cargo clippy monarr-ui (wasm32)",
            [
                "cargo",
                "clippy",
                "--manifest-path",
                "crates/monarr-ui/Cargo.toml",
                "--target",
                "wasm32-unknown-unknown",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ],
        )
    if run_ui_wasm_build:
        add_cmd("build WASM UI dist", ["bash", "scripts/build_ui_wasm.sh"])
    if run_ui_dist_checks:
        add_cmd("verify WASM dist gzip cap <= 2097152 B", [sys.executable, "-c", _WASM_CAP_CHECK_PY])
        add_cmd(
            "cargo test -p monarr-web (WASM/CSP invariants)",
            ["cargo", "test", "-p", "monarr-web", "--lib", "wasm_ui_bundle_and_csp_invariants_hold"],
        )
        add_cmd(
            "cargo test -p monarr-web (SPA/asset routes)",
            ["cargo", "test", "-p", "monarr-web", "--lib", "wasm_spa_routes_and_assets_serve_with_gzip_etag_and_csp"],
        )

    if run_transition_checks:
        add_cmd(
            "cargo clippy -p monarr-transition",
            ["cargo", "clippy", "-p", "monarr-transition", "--all-targets", "--", "-D", "warnings"],
        )
        add_cmd("cargo test -p monarr-transition", ["cargo", "test", "-p", "monarr-transition"])
    if run_transition_web_tests:
        add_cmd(
            "cargo test -p monarr-web (transition)",
            ["cargo", "test", "-p", "monarr-web", "--lib", "transition"],
        )

    if run_qbit_client_checks:
        for label, cmd in QBIT_CLIENT_CHECKS:
            add_cmd(label, list(cmd))

    cargo_packages = sorted(
        c for c in crates if c not in ("monarr-bin", "monarr-ui", "monarr-transition")
    )
    shared_core_touched = bool(crates & SHARED_CORE_CRATES)

    if root_touched or "monarr-bin" in crates:
        add_cmd("cargo check --workspace --tests", ["cargo", "check", "--workspace", "--tests"])
    for pkg in cargo_packages:
        add_cmd(f"cargo test -p {pkg}", ["cargo", "test", "-p", pkg, "--lib"])
        add_cmd(f"cargo test -p {pkg} (integration)", ["cargo", "test", "-p", pkg, "--tests"])
    if shared_core_touched:
        for downstream in SHARED_DOWNSTREAM_CRATES:
            add_cmd(f"cargo test -p {downstream}", ["cargo", "test", "-p", downstream, "--lib"])
        add_cmd("cargo test --bin monarr", ["cargo", "test", "--bin", "monarr"])
    elif "monarr-bin" in crates:
        add_cmd("cargo test --bin monarr", ["cargo", "test", "--bin", "monarr"])

    if run_nas_feature_check:
        add_cmd(
            "cargo clippy monarr (nas-mediacenter)",
            [
                "cargo",
                "clippy",
                "-p",
                "monarr",
                "--no-default-features",
                "--features",
                "nas-mediacenter",
                "--bins",
                "--",
                "-D",
                "warnings",
            ],
        )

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
        run_cmd(["git", "fetch", "origin", "main"], cwd=repo_dir, timeout=60)
        rc_f, _, err_f = run_cmd(["git", "fetch", "origin", f"pull/{pr_num}/head"], cwd=repo_dir, timeout=60)
        if rc_f != 0:
            raise RuntimeError(f"git fetch pull/{pr_num}/head failed: {err_f}")

        rc_w, _, err_w = run_cmd(["git", "worktree", "add", "--detach", wt_dir, head_sha], cwd=repo_dir, timeout=45)
        if rc_w != 0:
            raise RuntimeError(f"git worktree add {head_sha} failed: {err_w}")

        rc_h, actual_sha, _ = run_cmd(["git", "rev-parse", "HEAD"], cwd=wt_dir, timeout=10)
        if rc_h != 0 or actual_sha.strip() != head_sha:
            raise RuntimeError(f"Checked out SHA {actual_sha.strip()} != expected {head_sha}")

        # Prefer authoritative git range diff (merge-base..HEAD) across all PR commits;
        # fall back to API metadata only if git diff yields nothing.
        changed_files = detect_pr_changed_files(wt_dir, base_ref="origin/main") or (
            inc.get("changed_files") or []
        )

        checks = determine_checks(changed_files)
        tests_run = []
        logs = []
        all_ok = True

        for label, cmd in checks:
            tests_run.append(label)
            is_test = _is_cargo_test_cmd(cmd)
            env_patch = build_subprocess_env(
                repo_dir,
                is_wasm=_is_wasm_cmd(cmd),
                strip_proxies=is_test,
                is_cargo_test=is_test,
            )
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


def deploy_assistant_to_nas(wt_dir, nas_host, monarr_status_url, assistant_token=""):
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

    token_clean = (assistant_token or "").strip()
    token_setup = (
        f"ASSISTANT_AUTH_TOKEN={shlex.quote(token_clean)}"
        if token_clean
        else (
            f'if [ -f {shlex.quote(NAS_ASSISTANT_HOME_DIR + "/.assistant_token")} ]; then '
            f'ASSISTANT_AUTH_TOKEN="$(tr -d "\\r\\n" < {shlex.quote(NAS_ASSISTANT_HOME_DIR + "/.assistant_token")})"; '
            'else ASSISTANT_AUTH_TOKEN=""; fi'
        )
    )
    remote_script = f"""set -e
DOCKER={shlex.quote(NAS_DOCKER)}
{token_setup}
$DOCKER build -t monarr-assistant:local {shlex.quote(NAS_ASSISTANT_BUILD_DIR)}
$DOCKER stop -t 15 monarr-assistant 2>/dev/null || true
$DOCKER rm monarr-assistant 2>/dev/null || true
if [ -n "$ASSISTANT_AUTH_TOKEN" ]; then
  $DOCKER run -d --name monarr-assistant \
    --restart unless-stopped \
    --network host \
    --memory 1536m --memory-swap 1536m \
    --log-driver json-file --log-opt max-size=10m --log-opt max-file=10 \
    -e AUTO_MERGE_ENABLED=1 \
    -e ASSISTANT_AUTH_TOKEN="$ASSISTANT_AUTH_TOKEN" \
    -e MONARR_STATUS_URL={shlex.quote(monarr_status_url)} \
    -v {shlex.quote(NAS_ASSISTANT_HOME_DIR)}:/home/agent \
    monarr-assistant:local
else
  $DOCKER run -d --name monarr-assistant \
    --restart unless-stopped \
    --network host \
    --memory 1536m --memory-swap 1536m \
    --log-driver json-file --log-opt max-size=10m --log-opt max-file=10 \
    -e AUTO_MERGE_ENABLED=1 \
    -e MONARR_STATUS_URL={shlex.quote(monarr_status_url)} \
    -v {shlex.quote(NAS_ASSISTANT_HOME_DIR)}:/home/agent \
    monarr-assistant:local
fi
for i in 1 2 3 4 5 6 7 8 9 10; do
  if curl -fsS --max-time 3 http://127.0.0.1:8788/healthz >/dev/null 2>&1; then
    echo "ASSISTANT_HEALTHY"
    exit 0
  fi
  sleep 1
done
echo "ASSISTANT_HEALTH_TIMEOUT" >&2
exit 1
"""
    rc2, out2, err2 = run_cmd(
        ["/usr/bin/ssh", "-o", "ConnectTimeout=10", nas_host, "sh", "-s"],
        timeout=240,
        input_text=remote_script,
    )
    if rc2 != 0:
        raise RuntimeError(f"deploy assistant failed: {err2 or out2}")
    log_json("info", "deploy_assistant_done", nas_host=nas_host)


def verify_module_health(monarr_url, api_key, status, expected_modules):
    # Automatic deployment stays on the established profile. A transition
    # requires a separate operator-reviewed plan in the release scripts.
    expected = module_gate.release_plan(legacy_count=expected_modules)["previous"]
    code, payload = api_request(monarr_url, "/api/v1/modules", method="GET", api_key=api_key, timeout=10)
    if code != 200:
        raise RuntimeError(f"Live module details unavailable (HTTP {code})")
    module_gate.check_modules(status, payload, expected)


def verify_live_container_parity(
    monarr_url,
    api_key,
    nas_host,
    expected_modules=EXPECTED_PROD_COMPILED_MODULES,
):
    """Fail-closed preflight checking live `compiled_modules == 26` and container mount/config sanity."""
    st_code, st_body = api_request(
        monarr_url, "/api/v1/status", method="GET", api_key=api_key, timeout=10
    )
    if st_code != 200 or not isinstance(st_body, dict):
        raise RuntimeError(f"Live /api/v1/status failed preflight (HTTP {st_code})")

    live_sha = str(st_body.get("git_sha") or "").strip()
    if not live_sha or live_sha == "unknown":
        raise RuntimeError("Live /api/v1/status returned empty/unknown git_sha; refusing auto-deploy")

    compiled = st_body.get("compiled_modules")
    verify_module_health(monarr_url, api_key, st_body, expected_modules)
    if st_body.get("runtime_mutations_locked"):
        raise RuntimeError("Live runtime_mutations_locked is true; refusing auto-deploy")

    inspect_script = """set -eu
if command -v getcfg >/dev/null 2>&1; then
  cs_dir="$(getcfg container-station Install_Path 2>/dev/null || true)"
  if [ -n "$cs_dir" ] && [ -d "$cs_dir/bin" ]; then
    export PATH="$cs_dir/bin:$PATH"
  fi
fi
docker inspect monarr
"""
    rc_i, out_i, err_i = run_cmd(
        ["/usr/bin/ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", nas_host, "sh", "-s"],
        timeout=30,
        input_text=inspect_script,
    )
    if rc_i != 0:
        raise RuntimeError(f"Live docker inspect monarr failed on {nas_host}: {(err_i or out_i).strip()}")

    try:
        parsed = json.loads(out_i)
        info = parsed[0] if isinstance(parsed, list) and parsed else None
    except Exception as exc:
        raise RuntimeError(f"Invalid docker inspect JSON from {nas_host}: {exc}") from exc

    if not isinstance(info, dict):
        raise RuntimeError("docker inspect monarr returned empty container metadata")
    state = info.get("State") or {}
    if not state.get("Running"):
        raise RuntimeError("Live monarr container is not running")

    host_cfg = info.get("HostConfig") or {}
    mem_limit = int(host_cfg.get("Memory") or 0)
    if 0 < mem_limit < MIN_CONTAINER_MEMORY_BYTES:
        raise RuntimeError(
            f"Live monarr container has unsafe memory limit ({mem_limit} B < {MIN_CONTAINER_MEMORY_BYTES} B)"
        )

    mounts = info.get("Mounts") or []
    destinations = {str(m.get("Destination") or "") for m in mounts if isinstance(m, dict)}
    env_list = (info.get("Config") or {}).get("Env") or []
    env_map = dict(item.split("=", 1) for item in env_list if isinstance(item, str) and "=" in item)
    data_dest = env_map.get("MONARR_DATA_DIR", "/var/lib/monarr")
    if data_dest not in destinations:
        raise RuntimeError(
            f"Live monarr container is missing bind mount for MONARR_DATA_DIR ({data_dest}); found {sorted(destinations)}"
        )
    if not any(dst == "/config" or dst.startswith("/config/") for dst in destinations):
        raise RuntimeError(
            f"Live monarr container is missing /config mount; found {sorted(destinations)}"
        )

    host_data_dir = ""
    for m in mounts:
        if isinstance(m, dict) and m.get("Destination") == data_dest:
            host_data_dir = str(m.get("Source") or "")
            break

    return {
        "live_sha": live_sha,
        "compiled_modules": compiled,
        "host_data_dir": host_data_dir or NAS_MONARR_DATA_DIR,
        "destinations": sorted(destinations),
    }


def verify_live_health(
    monarr_url,
    api_key,
    target_sha,
    nas_host,
    warmup_probes=20,
    warmup_interval=1.5,
    confirm_probes=3,
    confirm_interval=2.0,
    expected_modules=EXPECTED_PROD_COMPILED_MODULES,
    host_data_dir=NAS_MONARR_DATA_DIR,
):
    """Verify the release version, module identities and state, and absence of monarr.db-shm."""
    warmed_up = False
    last_err = ""
    for _ in range(max(1, warmup_probes)):
        time.sleep(warmup_interval)
        try:
            st_code, st_body = api_request(
                monarr_url, "/api/v1/status", method="GET", api_key=api_key, timeout=5
            )
            live_sha = str((st_body or {}).get("git_sha") or "")
            compiled = (st_body or {}).get("compiled_modules")
            if st_code == 200 and _sha_matches(live_sha, target_sha):
                verify_module_health(monarr_url, api_key, st_body, expected_modules)
                warmed_up = True
                break
            last_err = f"status={st_code} live_sha={live_sha} compiled_modules={compiled}"
        except Exception as exc:
            last_err = str(exc)

    if not warmed_up:
        return False, last_err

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
                verify_module_health(monarr_url, api_key, st_body, expected_modules)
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
    data_dir_to_check = host_data_dir or NAS_MONARR_DATA_DIR
    for attempt in range(max(1, confirm_probes)):
        if attempt > 0:
            time.sleep(confirm_interval)
        rc_shm, out_shm, err_shm = run_cmd(
            [
                "/usr/bin/ssh",
                "-o",
                "ConnectTimeout=5",
                nas_host,
                f"if [ -e {shlex.quote(data_dir_to_check)}/monarr.db-shm ]; then echo DB_SHM_PRESENT; else echo OK; fi",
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


def deploy_monarr_to_nas(
    repo_dir,
    wt_dir,
    target_sha,
    nas_host,
    monarr_url,
    api_key,
    deploy_root=NAS_MONARR_DEPLOY_ROOT,
    runtime_base=DEFAULT_RUNTIME_BASE,
):
    """Deploy Monarr strictly by delegating to `scripts/release/` after parity verification.

    Never removes or re-creates the live container directly; `scripts/release/activate.sh` clones
    the running container's full `Config`/`HostConfig`/`Mounts` via Docker Engine socket,
    enforces `compiled_modules == 26`, backs up `monarr.db` + `telemetry.db` + `.vault.key`
    with read-only `monarr db check`, and verifies all staged rollback files before replacing the live set.
    """
    release_dir = os.path.join(wt_dir, "scripts", "release")
    missing_scripts = [
        name
        for name in RELEASE_REQUIRED_SCRIPTS
        if not os.path.isfile(os.path.join(release_dir, name))
    ]
    if missing_scripts:
        raise RuntimeError(
            f"Refusing deploy: missing codified release script(s) in {release_dir}: {', '.join(missing_scripts)}"
        )

    parity = verify_live_container_parity(
        monarr_url,
        api_key,
        nas_host,
        expected_modules=EXPECTED_PROD_COMPILED_MODULES,
    )
    live_sha = parity["live_sha"]
    host_data_dir = parity["host_data_dir"]

    bundle_parent = tempfile.mkdtemp(prefix=f"monarr-release-bundle-{target_sha[:12]}-")
    bundle_dir = os.path.join(bundle_parent, "bundle")
    try:
        release_env = build_subprocess_env(repo_dir, is_wasm=False)
        release_env["MONARR_API_KEY"] = api_key or ""
        release_env["MONARR_ZIG_CC_DIR"] = os.path.join(repo_dir, "build-support")
        release_env["MONARR_ZIG_AR_DIR"] = os.path.join(repo_dir, "build-support")

        log_json("info", "deploy_release_build_start", target_sha=target_sha[:12], ancestor=live_sha[:12])
        rc_b, out_b, err_b = run_cmd(
            [
                "bash",
                os.path.join(release_dir, "build.sh"),
                "--out-dir",
                bundle_dir,
                "--require-ancestor",
                live_sha,
                "--features",
                "full",
            ],
            cwd=wt_dir,
            env=release_env,
            timeout=1500,
        )
        if rc_b != 0:
            raise RuntimeError(f"scripts/release/build.sh failed: {(err_b or out_b)[-1500:]}")

        manifest_path = os.path.join(bundle_dir, "manifest.json")
        if not os.path.isfile(manifest_path):
            raise RuntimeError(f"Release manifest missing after build: {manifest_path}")
        manifest = module_gate.read_json(manifest_path)
        module_gate.check_bundle(manifest, module_gate.release_plan()["candidate"],
                                 target_sha[:12], manifest.get("binary_sha256"))

        log_json("info", "deploy_release_stage_start", target_sha=target_sha[:12], runtime_base=runtime_base)
        rc_s, out_s, err_s = run_cmd(
            [
                "bash",
                os.path.join(release_dir, "stage-image.sh"),
                "--bundle-dir",
                bundle_dir,
                "--runtime-base",
                runtime_base,
                "--host",
                nas_host,
                "--deploy-root",
                deploy_root,
            ],
            cwd=wt_dir,
            env=release_env,
            timeout=300,
        )
        if rc_s != 0:
            raise RuntimeError(f"scripts/release/stage-image.sh failed: {(err_s or out_s)[-1500:]}")

        remote_monarr_url = os.environ.get("MONARR_REMOTE_LOCAL_URL", "http://127.0.0.1:8787")

        log_json("info", "deploy_release_verify_idle", target_sha=target_sha[:12])
        rc_i, out_i, err_i = run_cmd(
            [
                "bash",
                os.path.join(release_dir, "verify-idle.sh"),
                "--host",
                nas_host,
                "--monarr-url",
                remote_monarr_url,
                "--expected-modules",
                str(EXPECTED_PROD_COMPILED_MODULES),
            ],
            cwd=wt_dir,
            env=release_env,
            timeout=120,
        )
        if rc_i != 0:
            raise RuntimeError(f"scripts/release/verify-idle.sh blocked cutover: {(err_i or out_i)[-1500:]}")

        log_json("info", "deploy_release_activate_start", target_sha=target_sha[:12])
        rc_a, out_a, err_a = run_cmd(
            [
                "bash",
                os.path.join(release_dir, "activate.sh"),
                "--bundle-dir",
                bundle_dir,
                "--host",
                nas_host,
                "--deploy-root",
                deploy_root,
                "--monarr-url",
                remote_monarr_url,
                "--expected-modules",
                str(EXPECTED_PROD_COMPILED_MODULES),
            ],
            cwd=wt_dir,
            env=release_env,
            timeout=1800,
        )
        if rc_a != 0:
            raise RuntimeError(f"scripts/release/activate.sh stopped. Check the activation and rollback log: {(err_a or out_a)[-1500:]}")

        healthy, last_err = verify_live_health(
            monarr_url,
            api_key,
            target_sha,
            nas_host,
            expected_modules=EXPECTED_PROD_COMPILED_MODULES,
            host_data_dir=host_data_dir,
        )
        if not healthy:
            raise RuntimeError(f"Post-activation live health confirmation failed: {last_err}")

        log_json("info", "deploy_monarr_verified", target_sha=target_sha[:12])
    finally:
        shutil.rmtree(bundle_parent, ignore_errors=True)


def maybe_auto_deploy(
    repo_dir,
    monarr_url,
    api_key,
    nas_host,
    assistant_token="",
    deploy_root=NAS_MONARR_DEPLOY_ROOT,
    runtime_base=DEFAULT_RUNTIME_BASE,
):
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
        call_assistant_over_ssh(nas_host, ["/v1/reconcile"], assistant_token=assistant_token, timeout=20)
        return False

    if target_sha in _FAILED_DEPLOY_SHAS:
        return False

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
            deploy_assistant_to_nas(
                wt_dir,
                nas_host,
                monarr_url.rstrip("/") + "/api/v1/status",
                assistant_token=assistant_token,
            )
        if monarr_changed:
            deploy_monarr_to_nas(
                repo_dir,
                wt_dir,
                target_sha,
                nas_host,
                monarr_url,
                api_key,
                deploy_root=deploy_root,
                runtime_base=runtime_base,
            )

        call_assistant_over_ssh(
            nas_host,
            ["/v1/sync-repo", "/v1/reconcile"],
            assistant_token=assistant_token,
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


def poll_once(
    repo_dir,
    monarr_url,
    api_key,
    auto_merge=False,
    auto_deploy=False,
    nas_host="nas-host",
    assistant_token="",
    deploy_root=NAS_MONARR_DEPLOY_ROOT,
    runtime_base=DEFAULT_RUNTIME_BASE,
):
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
        maybe_auto_deploy(
            repo_dir,
            monarr_url,
            api_key,
            nas_host,
            assistant_token=assistant_token,
            deploy_root=deploy_root,
            runtime_base=runtime_base,
        )


def detect_local_changed_files(repo_dir):
    rc, status_out, _ = run_cmd(["git", "status", "--porcelain"], cwd=repo_dir, timeout=15)
    files = []
    if rc == 0 and status_out.strip():
        for line in status_out.splitlines():
            entry = line[3:].strip()
            if " -> " in entry:
                entry = entry.split(" -> ", 1)[1].strip()
            if entry:
                files.append(entry)
    if not files:
        rc_h, diff_out, _ = run_cmd(["git", "show", "--pretty=", "--name-only", "HEAD"], cwd=repo_dir, timeout=15)
        if rc_h == 0:
            files = [ln.strip() for ln in diff_out.splitlines() if ln.strip()]
    return files


def run_local_checks(repo_dir, changed_files=None):
    files = changed_files if changed_files else detect_local_changed_files(repo_dir)
    checks = determine_checks(files)
    log_json("info", "local_checks_start", repo_dir=repo_dir, files=files, check_count=len(checks))
    for label, cmd in checks:
        is_test = _is_cargo_test_cmd(cmd)
        env_patch = build_subprocess_env(
            repo_dir,
            is_wasm=_is_wasm_cmd(cmd),
            preserve_target_dir=True,
            strip_proxies=is_test,
            is_cargo_test=is_test,
        )
        rc, out, err = run_cmd(cmd, cwd=repo_dir, env=env_patch, timeout=600)
        log_json("info" if rc == 0 else "error", "local_check_result", label=label, rc=rc)
        if rc != 0:
            sys.stderr.write(out[-2000:] + err[-2000:])
            return 1
    return 0


def run_client_checks(repo_dir):
    log_json(
        "info",
        "client_checks_start",
        repo_dir=repo_dir,
        check_count=len(QBIT_CLIENT_CHECKS),
    )
    for label, cmd in QBIT_CLIENT_CHECKS:
        t0 = time.monotonic()
        is_test = _is_cargo_test_cmd(cmd)
        env_patch = build_subprocess_env(
            repo_dir,
            is_wasm=False,
            preserve_target_dir=True,
            strip_proxies=is_test,
            is_cargo_test=is_test,
        )
        rc, out, err = run_cmd(list(cmd), cwd=repo_dir, env=env_patch, timeout=600)
        elapsed_s = round(time.monotonic() - t0, 2)
        log_json(
            "info" if rc == 0 else "error",
            "client_check_result",
            label=label,
            rc=rc,
            duration_s=elapsed_s,
        )
        if rc != 0:
            sys.stderr.write(out[-2000:] + err[-2000:])
            return 1
    return 0


def build_arg_parser():
    parser = argparse.ArgumentParser(
        description="Mac PR verifier, auto-merger & gated scripts/release/ NAS deployer for Monarr Assistant PRs"
    )
    parser.add_argument("--monarr-url", default=os.environ.get("MONARR_URL", "http://127.0.0.1:8787"))
    parser.add_argument("--api-key", default=os.environ.get("MONARR_API_KEY", ""))
    parser.add_argument("--assistant-auth-token", default=os.environ.get("ASSISTANT_AUTH_TOKEN", ""))
    parser.add_argument("--repo-dir", default=os.environ.get("MONARR_REPO_DIR", os.getcwd()))
    parser.add_argument("--nas-host", default=os.environ.get("MONARR_NAS_HOST", "nas-host"))
    parser.add_argument("--deploy-root", default=os.environ.get("MONARR_DEPLOY_ROOT", NAS_MONARR_DEPLOY_ROOT))
    parser.add_argument("--runtime-base", default=os.environ.get("MONARR_RUNTIME_BASE", DEFAULT_RUNTIME_BASE))
    parser.add_argument("--auto-merge", action="store_true", default=os.environ.get("MONARR_AUTO_MERGE", "1") == "1")
    parser.add_argument("--no-auto-merge", dest="auto_merge", action="store_false")
    parser.add_argument(
        "--auto-deploy",
        action="store_true",
        default=os.environ.get("MONARR_AUTO_DEPLOY", "0") == "1",
        help="Explicitly enable delegated production deploy via scripts/release/ (default: disabled / MONARR_AUTO_DEPLOY=0)",
    )
    parser.add_argument("--no-auto-deploy", dest="auto_deploy", action="store_false")
    parser.add_argument("--lock-file", default="/tmp/monarr_pr_verifier.lock")
    parser.add_argument("--interval", type=int, default=45)
    parser.add_argument("--once", action="store_true")
    parser.add_argument("--verify-local", action="store_true", help="Run determine_checks against local repo without contacting NAS/assistant")
    parser.add_argument("--changed-file", action="append", dest="changed_files", default=[], help="Explicit changed file path(s) for --verify-local")
    parser.add_argument("--check-wasm-cap", action="store_true", help="Validate crates/monarr-web/src/ui/dist (incl. globe.min.js) gzipped total <= 2097152 B")
    parser.add_argument("--run-client-checks", "--run-chaos", dest="run_client_checks", action="store_true", help="Run monarr-clients clippy + integration suite directly against --repo-dir")
    return parser


def parse_cli_args(argv=None):
    return build_arg_parser().parse_args(argv)


def main():
    os.environ["NO_PROXY"] = _merged_no_proxy(os.environ.get("NO_PROXY") or os.environ.get("no_proxy"))
    os.environ["no_proxy"] = os.environ["NO_PROXY"]

    args = parse_cli_args()
    repo_dir = os.path.abspath(args.repo_dir)

    if args.check_wasm_cap:
        dist_dir = os.path.join(repo_dir, WASM_DIST_DIR_REL)
        globe_js = os.path.join(repo_dir, WASM_GLOBE_JS_REL)
        total, breakdown = check_wasm_dist_gzip_cap(dist_dir, globe_js_path=globe_js)
        log_json("info", "wasm_cap_ok", total_bytes=total, limit_bytes=WASM_UI_GZ_CAP_BYTES, breakdown=breakdown)
        return 0

    if args.run_client_checks:
        return run_client_checks(repo_dir)

    if args.verify_local:
        return run_local_checks(repo_dir, changed_files=args.changed_files or None)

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
        deploy_root=args.deploy_root,
        runtime_base=args.runtime_base,
        auto_merge=args.auto_merge,
        auto_deploy=args.auto_deploy,
        assistant_auth_configured=bool(args.assistant_auth_token),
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
            assistant_token=args.assistant_auth_token,
            deploy_root=args.deploy_root,
            runtime_base=args.runtime_base,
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
                assistant_token=args.assistant_auth_token,
                deploy_root=args.deploy_root,
                runtime_base=args.runtime_base,
            )
        except Exception as exc:
            log_json("error", "poll_error", error=str(exc))
        time.sleep(max(args.interval, 15))


if __name__ == "__main__":
    sys.exit(main())
