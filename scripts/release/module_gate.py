"""MediaCenter module and asset expectations for the prior and candidate builds.

The same read-only comparison runs in the PR verifier and the remote Python
checks in activate.sh and verify-idle.sh. Only checked-in Python is embedded.
Plan documents are data and contain no credentials.
"""
import json
import re

BASELINE = frozenset("""
    indexers bt-external usenet media-tv media-movies media-subtitles media-feeds
    cross-seed guardian racer transcode integrity collections policy-sync requests
    retention notifications live-tv horizon media-server plex web mcp media-music
    media-books media-illustrated
""".split())
FULL = BASELINE | {"swarm"}
PREVIOUS = "mediacenter-26"
SWARM_OFF = "mediacenter-27-swarm-off"
PROFILES = {PREVIOUS: BASELINE, SWARM_OFF: FULL}


class StartingModule(RuntimeError):
    """The candidate has not finished bringing up the expected services."""


def check_modules(status, payload, expected):
    """Require exact service identities, intent and health. Never print server diagnostics."""
    if not isinstance(status, dict):
        raise RuntimeError("Missing live release status")
    if expected.get("git_sha") and status.get("git_sha") != expected["git_sha"]:
        raise RuntimeError("The live release does not match the reviewed version")
    profile = expected["profile"]
    if profile not in PROFILES and profile != "lean":
        raise RuntimeError("Unknown module profile")
    compiled = PROFILES.get(profile)
    required_count = len(BASELINE) if compiled else expected["count"]
    compiled_count = len(compiled) if compiled else expected["count"]
    for name, n in (("compiled_modules", compiled_count), ("running_modules", required_count)):
        if type(status.get(name)) is not int or status[name] != n:
            error = StartingModule if name == "running_modules" else RuntimeError
            actual = status.get(name) if type(status.get(name)) is int else "unavailable"
            raise error(f"{name}={actual}, expected {n}")
    # Preserve custom count checks for explicitly requested lean non-MediaCenter builds.
    if compiled is None:
        return
    rows = payload.get("modules") if isinstance(payload, dict) else None
    if not isinstance(rows, list):
        raise RuntimeError("Missing module descriptors")
    seen = set()
    for row in rows:
        name = row.get("id") if isinstance(row, dict) else None
        if not isinstance(name, str) or name not in compiled or name in seen:
            raise RuntimeError("Unexpected or duplicate module ID")
        seen.add(name)
        required = name in BASELINE
        want = "running" if required else "disabled"
        if (row.get("compiled") is not True or row.get("enabled") is not required
                or row.get("state") != want or row.get("last_error")
                or (required and row.get("healthy") is not True)
                or (not required and row.get("healthy") is not False)):
            raise RuntimeError(f"{name} must be compiled and {want}")
    if seen != compiled:
        raise RuntimeError("Missing modules: " + ", ".join(sorted(compiled - seen)))


# Local validation only
ASSET_ROUTES = frozenset("/assets/" + name for name in """
    monarr-ui.wasm monarr-admin.wasm monarr-settings.wasm monarr-boot.js
    monarr-ui.css monarr-ui.js monarr-player.js monarr-reader.js monarr-backlog.js
    monarr-workflows.js monarr-swarm.css monarr-swarm.js monarr-swarm.wasm
    globe.js monarr-globe.js monarr-globe.wasm world-land.bin world-borders.bin world-fiber.bin
""".split())


def _unique(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise RuntimeError("Duplicate release document key")
    return result


def read_json(path):
    with open(path, encoding="utf-8") as f:
        return json.load(f, object_pairs_hook=_unique)


def release_plan(path=None, legacy_count=26):
    if not path:
        if not 0 < legacy_count <= 26:
            raise RuntimeError("For the full Swarm-off build provide a reviewed --module-plan")
        role = {"profile": PREVIOUS} if legacy_count == 26 else {"profile": "lean", "count": legacy_count}
        return {"previous": role, "candidate": role}
    if legacy_count != 26:
        raise RuntimeError("Use --module-plan without overriding the legacy count")
    plan = read_json(path)
    if not isinstance(plan, dict) or set(plan) != {"previous", "candidate"}:
        raise RuntimeError("The plan needs previous and candidate releases")
    for stage, spec in plan.items():
        if (not isinstance(spec, dict) or set(spec) != {"profile", "git_sha"}
                or not isinstance(spec["profile"], str) or spec["profile"] not in PROFILES
                or not isinstance(spec["git_sha"], str) or not re.fullmatch("[0-9a-f]{12}", spec["git_sha"])):
            raise RuntimeError(f"Expected a known profile and exact 12-character git_sha for {stage}")
    if plan["previous"]["git_sha"] == plan["candidate"]["git_sha"]:
        raise RuntimeError("The previous and candidate builds must have distinct versions")
    return plan


def check_bundle(manifest, expected, version, digest):
    if not isinstance(manifest, dict):
        raise RuntimeError("Missing release manifest")
    if (not isinstance(digest, str) or not re.fullmatch("[a-f0-9]{64}", digest)
            or manifest.get("git_sha") != version or manifest.get("binary_sha256") != digest):
        raise RuntimeError("Bundle version or binary digest disagrees with activation")
    if expected.get("git_sha", version) != version:
        raise RuntimeError("Bundle version differs from the reviewed candidate")
    profile = expected["profile"]
    ids = PROFILES.get(profile)
    count = manifest.get("expected_compiled_modules")
    if ids is None:
        if count is not None and count != expected["count"]:
            raise RuntimeError("Lean bundle module count differs from the requested count")
        return
    if type(count) is not int or count != len(ids):
        raise RuntimeError(f"Bundle has {count} compiled modules. {profile} requires {len(ids)}. Check --module-plan.")
    # Legacy bundles predate the list of expected IDs.
    if profile == SWARM_OFF or "expected_compiled_module_ids" in manifest:
        if manifest.get("expected_compiled_module_ids") != sorted(ids):
            raise RuntimeError("The compiled module IDs do not match the release profile")
    if profile == SWARM_OFF:
        if manifest.get("features") != "full":
            raise RuntimeError("The full release requires the full build profile")
        assets = manifest.get("served_assets_sha256")
        if (not isinstance(assets, dict) or set(assets) != ASSET_ROUTES
                or not all(isinstance(x, str) and re.fullmatch("[a-f0-9]{64}", x) for x in assets.values())):
            raise RuntimeError("The full release needs all 19 served asset digests")


def main():
    import argparse
    parser = argparse.ArgumentParser(description="Check a module plan locally without contacting a host.")
    parser.add_argument("--plan", default="")
    parser.add_argument("--count", type=int, default=26)
    parser.add_argument("--manifest")
    parser.add_argument("--version")
    parser.add_argument("--digest")
    parser.add_argument("--stage", choices=("previous", "candidate"))
    args = parser.parse_args()
    plan = release_plan(args.plan, args.count)
    if args.manifest:
        bundle = read_json(args.manifest)
        check_bundle(bundle, plan["candidate"], args.version or bundle["git_sha"],
                     args.digest or bundle["binary_sha256"])
    elif args.version and args.plan:
        raise RuntimeError("A versioned plan requires --bundle-dir for local validation")
    print(json.dumps(plan[args.stage] if args.stage else plan, separators=(",", ":")))


if __name__ == "__main__":
    try:
        main()
    except (KeyError, OSError, RuntimeError, ValueError) as e:
        raise SystemExit(f"Release checks failed before contacting the host. {e}") from None
