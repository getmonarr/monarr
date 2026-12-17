#!/usr/bin/env python3
"""Offline P17-D matched local performance measurement driver.

Stdlib-only local matched measurement for comparing a reference and candidate
Monarr executable on disposable loopback sockets with isolated temp profiles,
fresh random tokens, alternating pair order, cold fresh DB vs warm reopen,
bounded authenticated read latencies, and clean worker shutdown.

Measurement only; makes no performance claims. Absent device metrics and mixed
playback/repair metrics are explicitly marked unavailable.

Usage:
    python3 scripts/verify_local_performance.py \
        --reference /abs/path/to/reference/monarr \
        --candidate /abs/path/to/candidate/monarr \
        --pairs 3
"""

import argparse
import hashlib
import io
import json
import math
import os
import platform
import secrets
import statistics
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb
import verify_music_catalog as vm

AUTH_READ_ENDPOINTS = (
    "/api/v1/activity/queue",
    "/api/v1/modules",
    "/api/v1/status",
)

ROUTE_LABELS = {
    "/api/v1/activity/queue": "activity_queue",
    "/api/v1/modules": "modules",
    "/api/v1/status": "status",
}

ISOLATED_CONFIG_TEMPLATE = """[general]
data_dir="{data_dir}"
db_path="{db_path}"
shutdown_timeout_secs=5
log_level="warn"
lock_runtime_mutations=false

[modules]
indexers=false
bt_external=false
usenet=false
media_tv=true
media_movies=false
media_subtitles=false
media_feeds=false
music_catalog=false
crossseed=false
guardian=false
racer=false
transcode=false
integrity=false
collections=false
policy_sync=false
requests=false
retention=false
notifications=false
live_tv=false
horizon=false
mediaserver=false
plex=false
web=true
mcp=false

[globe]
auto_detect_wan_home=false

[web]
bind_addr="{host}:{port}"
auth_token="{auth_token}"
auth_bypass_local_lan=false
enable_mcp_http=false
enable_sonarr_compat=false
enable_radarr_compat=false
enable_requests_portal=false
enable_seerr_compat=false
assistant_auto_triage=false
assistant_native_incidents=false

[storage]
download_roots=["{dl_root}"]
media_roots=["{media_root}"]
staging_dir="{staging_dir}"

[media]
tv_root="{media_root}"
auto_import_on_complete=false
tv_automation_enabled=false
movie_automation_enabled=false
metadata_backfill_enabled=false
"""


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="Run matched local startup and bounded read latency measurements."
    )
    parser.add_argument(
        "--reference",
        help="Absolute path to local reference monarr executable.",
    )
    parser.add_argument(
        "--candidate",
        help="Absolute path to local candidate monarr executable.",
    )
    parser.add_argument(
        "--pairs",
        type=int,
        default=3,
        help="Number of alternating matched pairs to run (default: 3).",
    )
    parser.add_argument(
        "--read-samples",
        type=int,
        default=5,
        help="Bounded authenticated read samples per endpoint per boot (default: 5).",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run stdlib regression checks on measurement helpers without launching binaries.",
    )
    args = parser.parse_args(argv)
    if not args.self_test:
        if not args.reference or not args.candidate:
            parser.error("--reference and --candidate are required unless --self-test is set")
        if args.pairs < 1:
            parser.error("--pairs must be >= 1")
        if args.read_samples < 1 or args.read_samples > 50:
            parser.error("--read-samples must be between 1 and 50")
    return args


def feature_config_digest():
    normalized = ISOLATED_CONFIG_TEMPLATE.format(
        data_dir="<DATA_DIR>",
        db_path="<DB_PATH>",
        host=vb.HOST,
        port="<PORT>",
        auth_token="<TOKEN>",
        dl_root="<DL_ROOT>",
        media_root="<MEDIA_ROOT>",
        staging_dir="<STAGING_DIR>",
    )
    return hashlib.sha256(normalized.encode("utf-8")).hexdigest()


def write_isolated_config(profile_root, port, auth_token, db_path):
    data_dir = profile_root / "data"
    media_root = profile_root / "media"
    dl_root = profile_root / "downloads"
    staging_dir = profile_root / "staging"
    for folder in (data_dir, media_root, dl_root, staging_dir):
        folder.mkdir(mode=0o700, exist_ok=True)
        os.chmod(folder, 0o700)

    config_path = profile_root / "monarr.toml"
    config_path.write_text(
        ISOLATED_CONFIG_TEMPLATE.format(
            data_dir=data_dir,
            db_path=db_path,
            host=vb.HOST,
            port=port,
            auth_token=auth_token,
            dl_root=dl_root,
            media_root=media_root,
            staging_dir=staging_dir,
        ),
        encoding="utf-8",
    )
    os.chmod(config_path, 0o600)
    return config_path


def percentile(sorted_vals, q):
    if not sorted_vals:
        raise ValueError("percentile requires non-empty values")
    if len(sorted_vals) == 1:
        return sorted_vals[0]
    pos = (len(sorted_vals) - 1) * q
    lo = math.floor(pos)
    hi = math.ceil(pos)
    if lo == hi:
        return sorted_vals[lo]
    frac = pos - lo
    return sorted_vals[lo] * (1.0 - frac) + sorted_vals[hi] * frac


def summarize_ms(samples):
    if not samples:
        raise ValueError("summarize_ms requires at least one sample")
    ordered = sorted(float(x) for x in samples)
    return {
        "count": len(samples),
        "raw_ms": [round(float(x), 3) for x in samples],
        "median_ms": round(statistics.median(ordered), 3),
        "spread_ms": round(ordered[-1] - ordered[0], 3),
        "p95_ms": round(percentile(ordered, 0.95), 3),
        "min_ms": round(ordered[0], 3),
        "max_ms": round(ordered[-1], 3),
    }


def pair_order_for_index(pair_index):
    if pair_index % 2 == 0:
        return ("reference", "candidate")
    return ("candidate", "reference")


def assert_no_host_paths(text, forbidden_values):
    for val in forbidden_values:
        if val and val in text:
            raise AssertionError("output leaked sensitive host path or token")
    for directory in ("Users", "home", "Volumes", "private", "tmp", "var"):
        prefix = f"/{directory}/"
        if prefix in text:
            raise AssertionError(f"output contains host path prefix {prefix}")


def route_label(path):
    return ROUTE_LABELS.get(path, "unknown_route")


def verified_get_json(port, path, headers, secrets_and_paths):
    status, data, _ = vb.raw_http(port, "GET", path, headers=headers)
    label = route_label(path)
    if status != 200:
        print(
            f"HTTP failure route={label} status={int(status)}",
            file=sys.stderr,
            flush=True,
        )
    assert status == 200, f"GET {label} returned HTTP {int(status)}"
    vb.assert_no_leaks(data, secrets_and_paths)
    payload = json.loads(data.decode("utf-8"))
    assert isinstance(payload, (dict, list)), f"GET {label} returned non-container JSON"
    return payload


def measure_boot(binary, profile_root, env, cwd, db_path, phase, read_samples, extra_secrets):
    port = vb.free_loopback_port()
    auth_token = secrets.token_hex(32)
    secrets_and_paths = list(extra_secrets) + [
        auth_token,
        str(profile_root),
        str(db_path),
    ]
    auth_headers = {"Authorization": f"Bearer {auth_token}"}

    db_bytes_before = db_path.stat().st_size if db_path.exists() else 0
    if phase == "cold_fresh_db":
        assert db_bytes_before == 0, "cold_fresh_db requires non-existent DB before boot"
    else:
        assert db_bytes_before > 0, "warm_reopen_db requires existing DB from cold boot"

    cfg_path = write_isolated_config(profile_root, port, auth_token, db_path)
    active_children = []
    verified_responses = 0

    try:
        t_start = time.perf_counter()
        proc = vb.start_monarr(binary, cfg_path, env, cwd, active_children)

        def is_ready():
            if proc.poll() is not None:
                raise RuntimeError(f"monarr exited prematurely with status {proc.returncode}")
            status, data, _ = vb.raw_http(port, "GET", "/readyz")
            if status != 200:
                return False
            vb.assert_no_leaks(data, secrets_and_paths)
            payload = json.loads(data.decode("utf-8"))
            return payload.get("status") == "ok"

        vb.wait_for(is_ready, timeout=20.0)
        t_ready = time.perf_counter()
        verified_responses += 1
        startup_to_ready_ms = (t_ready - t_start) * 1000.0

        verified_get_json(port, "/api/v1/activity/queue", auth_headers, secrets_and_paths)
        t_queue = time.perf_counter()
        verified_responses += 1
        startup_to_queue_ms = (t_queue - t_start) * 1000.0
        authorized_queue_ms = (t_queue - t_ready) * 1000.0

        read_latencies_ms = {}
        for endpoint in AUTH_READ_ENDPOINTS:
            samples = []
            for _ in range(read_samples):
                t0 = time.perf_counter()
                verified_get_json(port, endpoint, auth_headers, secrets_and_paths)
                samples.append((time.perf_counter() - t0) * 1000.0)
                verified_responses += 1
            read_latencies_ms[endpoint] = samples

        t_stop = time.perf_counter()
        vb.stop_monarr(proc, active_children)
        shutdown_ms = (time.perf_counter() - t_stop) * 1000.0
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass

    db_bytes_after = db_path.stat().st_size if db_path.exists() else 0
    return {
        "phase": phase,
        "db_bytes_before": db_bytes_before,
        "db_bytes_after": db_bytes_after,
        "startup_to_ready_ms": startup_to_ready_ms,
        "startup_to_queue_ms": startup_to_queue_ms,
        "authorized_queue_ms": authorized_queue_ms,
        "shutdown_ms": shutdown_ms,
        "read_latencies_ms": read_latencies_ms,
        "verified_responses": verified_responses,
    }


def aggregate_phase_runs(runs):
    endpoints = list(AUTH_READ_ENDPOINTS)
    read_summary = {
        ep: summarize_ms([val for run in runs for val in run["read_latencies_ms"][ep]])
        for ep in endpoints
    }
    return {
        "boots": len(runs),
        "db_bytes_before": [run["db_bytes_before"] for run in runs],
        "db_bytes_after": [run["db_bytes_after"] for run in runs],
        "startup_to_ready_ms": summarize_ms([run["startup_to_ready_ms"] for run in runs]),
        "startup_to_queue_ms": summarize_ms([run["startup_to_queue_ms"] for run in runs]),
        "authorized_queue_ms": summarize_ms([run["authorized_queue_ms"] for run in runs]),
        "shutdown_ms": summarize_ms([run["shutdown_ms"] for run in runs]),
        "authenticated_read_latencies_ms": read_summary,
        "verified_responses_total": sum(run["verified_responses"] for run in runs),
        "verified_responses_per_boot": [run["verified_responses"] for run in runs],
    }


def run_matched_pairs(ref_bin, cand_bin, pairs, read_samples):
    binaries = {"reference": ref_bin, "candidate": cand_bin}
    collected = {
        "reference": {"cold": [], "warm": []},
        "candidate": {"cold": [], "warm": []},
    }
    pair_orders = []
    extra_secrets = [ref_bin, cand_bin]

    for pair_idx in range(pairs):
        order = pair_order_for_index(pair_idx)
        pair_orders.append(list(order))
        for role in order:
            profile_root = None
            try:
                profile_root, env, cwd = vm.make_profile_env(
                    f"monarr-p17d-{role}-p{pair_idx}-"
                )
                db_path = profile_root / "data" / "monarr.db"
                cold_res = measure_boot(
                    binaries[role],
                    profile_root,
                    env,
                    cwd,
                    db_path,
                    "cold_fresh_db",
                    read_samples,
                    extra_secrets,
                )
                warm_res = measure_boot(
                    binaries[role],
                    profile_root,
                    env,
                    cwd,
                    db_path,
                    "warm_reopen_db",
                    read_samples,
                    extra_secrets,
                )
                collected[role]["cold"].append(cold_res)
                collected[role]["warm"].append(warm_res)
            finally:
                vb.cleanup_tempdir(profile_root)

    return pair_orders, collected


def build_report(ref_bin, cand_bin, pairs, read_samples, pair_orders, collected):
    report = {
        "assignment": "P17-D",
        "mode": "local_matched_measurement",
        "claims": "measurement_only_no_performance_claims",
        "synthetic_latency_injection": False,
        "browser_launched": False,
        "pairs": pairs,
        "read_samples_per_endpoint_per_boot": read_samples,
        "pair_orders": pair_orders,
        "environment": {
            "os": platform.system(),
            "os_release": platform.release(),
            "arch": platform.machine(),
            "cpu_count": os.cpu_count(),
        },
        "isolated_feature_config_sha256": feature_config_digest(),
        "executables": {
            "reference": {"sha256": vb.sha256_file(ref_bin)},
            "candidate": {"sha256": vb.sha256_file(cand_bin)},
        },
        "db_input": {
            "cold": "fresh_empty_sqlite_db",
            "warm": "reopened_cold_sqlite_db",
        },
        "unavailable_metrics": {
            "device_metrics": "unavailable",
            "mixed_playback_repair_metrics": "unavailable",
        },
        "measurements": {
            role: {
                "cold_fresh_db": aggregate_phase_runs(collected[role]["cold"]),
                "warm_reopen_db": aggregate_phase_runs(collected[role]["warm"]),
                "verified_responses_total": (
                    sum(r["verified_responses"] for r in collected[role]["cold"])
                    + sum(r["verified_responses"] for r in collected[role]["warm"])
                ),
            }
            for role in ("reference", "candidate")
        },
    }
    return report


def run_self_tests():
    s1 = summarize_ms([10.0])
    assert s1["count"] == 1
    assert s1["median_ms"] == 10.0
    assert s1["spread_ms"] == 0.0
    assert s1["p95_ms"] == 10.0

    s2 = summarize_ms([10.0, 20.0, 30.0, 40.0])
    assert s2["count"] == 4
    assert s2["raw_ms"] == [10.0, 20.0, 30.0, 40.0]
    assert s2["median_ms"] == 25.0
    assert s2["spread_ms"] == 30.0
    assert s2["p95_ms"] == 38.5

    assert [pair_order_for_index(i) for i in range(4)] == [
        ("reference", "candidate"),
        ("candidate", "reference"),
        ("reference", "candidate"),
        ("candidate", "reference"),
    ]

    assert_no_host_paths('{"ok": true, "os": "Darwin"}', ["/abs/secret/bin"])
    leaked = False
    try:
        assert_no_host_paths('{"path": "/Users/alice/monarr"}', [])
    except AssertionError:
        leaked = True
    assert leaked, "expected assert_no_host_paths to reject host path"

    assert len(feature_config_digest()) == 64

    assert "media_tv=true" in ISOLATED_CONFIG_TEMPLATE
    assert "media_movies=false" in ISOLATED_CONFIG_TEMPLATE
    assert "tv_automation_enabled=false" in ISOLATED_CONFIG_TEMPLATE
    assert "auto_import_on_complete=false" in ISOLATED_CONFIG_TEMPLATE
    assert "metadata_backfill_enabled=false" in ISOLATED_CONFIG_TEMPLATE
    assert "auto_detect_wan_home=false" in ISOLATED_CONFIG_TEMPLATE

    assert route_label("/api/v1/activity/queue") == "activity_queue"
    assert route_label("/api/v1/modules") == "modules"
    assert route_label("/api/v1/status") == "status"
    assert route_label("/api/v1/secret/path") == "unknown_route"

    orig_raw_http = vb.raw_http
    orig_stderr = sys.stderr
    try:
        buf = io.StringIO()
        sys.stderr = buf
        vb.raw_http = lambda port, method, path, headers=None: (
            503,
            b'{"error":"/Users/alice/secret_tok"}',
            {},
        )
        failed_503 = False
        try:
            verified_get_json(
                18080,
                "/api/v1/activity/queue",
                {"Authorization": "Bearer secret_tok"},
                ["secret_tok"],
            )
        except AssertionError:
            failed_503 = True
        assert failed_503, "expected verified_get_json to fail on HTTP 503"
        diag = buf.getvalue()
        assert "route=activity_queue" in diag
        assert "status=503" in diag
        assert_no_host_paths(diag, ["secret_tok", "18080", "/api/v1/activity/queue"])

        vb.raw_http = lambda port, method, path, headers=None: (
            200,
            b'{"items": []}',
            {},
        )
        assert verified_get_json(
            18080,
            "/api/v1/activity/queue",
            {"Authorization": "Bearer secret_tok"},
            ["secret_tok"],
        ) == {"items": []}

        vb.raw_http = lambda port, method, path, headers=None: (200, b"null", {})
        failed_null = False
        try:
            verified_get_json(
                18080,
                "/api/v1/activity/queue",
                {"Authorization": "Bearer secret_tok"},
                ["secret_tok"],
            )
        except AssertionError:
            failed_null = True
        assert failed_null, "expected verified_get_json to reject non-container JSON"
    finally:
        vb.raw_http = orig_raw_http
        sys.stderr = orig_stderr

    print("PASS verify_local_performance_self_tests", flush=True)


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    if args.self_test:
        run_self_tests()
        return 0

    ref_bin = vb.validate_environment(args.reference)
    cand_bin = vb.validate_environment(args.candidate)
    os.umask(0o077)

    pair_orders, collected = run_matched_pairs(
        ref_bin, cand_bin, args.pairs, args.read_samples
    )
    report = build_report(
        ref_bin, cand_bin, args.pairs, args.read_samples, pair_orders, collected
    )
    serialized = json.dumps(report, indent=2, sort_keys=True)
    assert_no_host_paths(
        serialized,
        [ref_bin, cand_bin, str(Path.home()), tempfile.gettempdir()],
    )
    print(serialized, flush=True)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
