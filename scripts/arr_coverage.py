#!/usr/bin/env python3
"""Validate the versioned discovery and contract inventory without contacting a service."""
import argparse
import csv
import hashlib
import json
import re
import subprocess
import sys
from collections import Counter
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
EVIDENCE = ROOT / "docs/arr-rebuild/evidence"
PHASES = {"Sonarr": "07", "Radarr": "07", "Seerr": "08", "Lidarr": "10", "Prowlarr": "03"}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def nonempty(value):
    return isinstance(value, str) and bool(value.strip())


def valid_sha256(value):
    return isinstance(value, str) and re.fullmatch(r"[0-9a-f]{64}", value)


def fingerprint(record):
    return hashlib.sha256(json.dumps(record, sort_keys=True).encode()).hexdigest()


def rows(name):
    with (EVIDENCE / name).open(encoding="utf-8", newline="") as stream:
        yield from csv.DictReader(stream)


def template(path):
    return re.sub(r"\{[^}]+\}", "{}", path.rstrip("/"))


def local_routes(app):
    """Read literal Axum routes. Fail visibly if the router expression changes shape."""
    name = "prowlarr_routes.rs" if app == "Prowlarr" else app.lower() + "_compat.rs"
    source = ROOT / "crates/monarr-web/src" / name
    if app == "Lidarr" and not source.exists():
        return set()
    text = source.read_text()
    start = text.index("pub fn " + ("prowlarr_router()" if app == "Prowlarr" else "router()"))
    body = text[start:text.index("\n}", start)]
    routes = re.findall(r'\.route\(\s*"([^"]+)"\s*,\s*(.+?)\s*,?\s*\)(?=\s*(?:\.(?:route|layer)\(|$))',
                        body, re.S)
    require(len(routes) == body.count(".route("), f"check {name} router")
    found = set()
    for path, expr in routes:
        verbs = re.findall(r"\b(get|post|put|patch|delete|head|options)\s*\(", expr)
        require(verbs and expr.count("(") == expr.count(")"), f"check {name} {path}")
        if app == "Prowlarr":
            path = path.removeprefix("/prowlarr")
        found.update((verb.upper(), template(path)) for verb in verbs)
    return found


def catalog():
    refs = {r["name"]: r for r in json.loads((EVIDENCE / "specs.json").read_text())}
    require(set(refs) == set(PHASES), "unexpected API scope")
    current = {app: local_routes(app) for app in PHASES}
    folded = {app: {(v, p.lower()) for v, p in paths} for app, paths in current.items()}
    for item in rows("API-matrix.csv"):
        app, verb, path = (item[k] for k in ("Upstream", "Operation", "Versioned API path"))
        ref = refs[app]
        require(ref["revision"] in item["Upstream specification"], f"spec drift for {app}")
        require(valid_sha256(ref["sha256"]), f"invalid specification SHA-256 for {app}")
        matched = bool(item["Monarr router"])
        require(item["Comparison"] == ("Same method and path template" if matched
                                       else "No matching route"), f"invalid observation for {path}")
        exact = (verb, template(path)) in current[app]
        candidate = (verb, template(path).lower()) in folded[app]
        yield dict(key=f"{app.lower()}.{verb.lower()}.{path}", phase=PHASES[app], owner="web",
                   disposition="native" if candidate else "uncovered",
                   case_sensitive=exact, normalized=candidate,
                   version=ref["revision"], source=item["Upstream specification"], spec_sha256=ref["sha256"],
                   precondition="Authenticated scoped consumer on the pinned API",
                   required_result=f"{verb} {path} matches response schema and durable effects",
                   negative_case="Invalid input and missing permission yield the reference error without effects",
                   observation=item["Monarr router"] or "unmatched", evidence="observed",
                   last_verified=None)
    for record in rows("workflows.csv"):
        require(all(record.values()), f"incomplete {record}")
        phase = record["phase"]
        plan, = EVIDENCE.parent.glob(phase + "-*.md")
        yield dict(**record, version=None, source=str(plan.relative_to(ROOT)),
                   evidence="unknown", last_verified=None)


def inventories(records):
    known = {}
    for record in records:
        key = record["key"]
        require(key not in known, f"duplicate operation {key}")
        require(record["disposition"] in {"native", "adapter", "retained", "uncovered"}, key)
        known[key] = dict(record)
    source = (ROOT / "crates/monarr-transition/src/types.rs").read_text()
    variants = source.split("impl UpstreamAppKind {", 1)[1].split("];", 1)[0]
    detected = {s.lower() for s in re.findall(r"Self::(\w+)", variants)}
    covered = {r["key"].split(".")[0].replace("_", "") for r in known.values() if r["owner"] != "web"}
    require(detected and detected <= covered, f"missing workflow for {detected - covered}")
    files = {}
    for row in rows("fixtures.csv"):
        key, source, name = (row[k] for k in ("key", "path", "test"))
        require(key in known, f"unknown fixture key {key}")
        path = (ROOT / source).resolve()
        require(path.is_relative_to(ROOT) and path.suffix == ".rs", "unexpected test location")
        if source not in files:
            data = path.read_bytes()
            files[source] = data.decode(), hashlib.sha256(data).hexdigest()
        text, digest = files[source]
        require(re.search(r"\bfn\s+" + re.escape(name) + r"\s*\(", text),
                f"missing fixture {source} {name}")
        locations = known[key].setdefault("tests", [])
        test = dict(path=source, test=name, sha256=digest)
        require(test not in locations, f"duplicate fixture {key} {name}")
        locations.append(test)
    for record in known.values():
        if "tests" in record:
            record["tests"].sort(key=lambda row: (row["path"], row["test"]))
        record["fingerprint"] = fingerprint(record)
    return known, detected


def backup_outcome(proof):
    if not isinstance(proof, dict):
        return "unknown"
    if proof.get("after_sha256", "") is None or proof.get("restored_sha256", "") is None:
        return "failed"
    after = proof.get("after_sha256")
    before = proof.get("before_sha256", "")
    if not valid_sha256(after) or (before is not None and not valid_sha256(before)):
        return "unknown"
    if before == after:
        return "failed"
    source, restored = proof.get("source_sha256"), proof.get("restored_sha256")
    if not valid_sha256(source) or not valid_sha256(restored):
        return "unknown"
    return "passed" if source == restored else "failed"


def overlay(path, known):
    """The optional local file is site evidence, never an authorization to apply."""
    path = path.resolve()
    require(not path.is_relative_to(ROOT), "installation overlay must be outside the checkout")
    rows = json.loads(path.read_text())
    require(isinstance(rows, list), "overlay must be an array")
    seen, ready, consumers, observations = set(), [], {}, []
    for item in rows:
        key = item["key"]
        identity = (item["instance"], item["consumer"], key)
        require(all(map(nonempty, identity)) and identity not in seen, "invalid or duplicate scope")
        seen.add(identity)
        require(key in known, f"unknown capability {key}")
        require(item["inventory"] in {"unknown", "denied", "partial", "unavailable",
                                      "missing_root", "disabled", "empty", "complete"},
                "unrecognized inventory state")
        outcome = item.get("outcome", "unknown")
        require(outcome in {"passed", "failed", "unsupported", "unknown"}, "unrecognized outcome")
        current = (item.get("fingerprint") == known[key]["fingerprint"]
                   and all(nonempty(item.get(k)) and item[k] == item.get("tested_" + k)
                           for k in ("version", "inputs_digest")))
        state = item.get("evidence", "unknown") if current else "unknown"
        require(state in {"unknown", "observed", "fixture", "isolated", "target"}, "unknown evidence")
        if item["inventory"] not in {"empty", "complete"} or not nonempty(item.get("verified_revision")):
            state = "unknown"
        if state == "unknown" or item["inventory"] == "empty" or (state == "observed" and outcome == "passed"):
            outcome = "unknown"
        backup = key in {"sonarr.v3.command.backup", "radarr.v3.command.backup"}
        if backup and outcome == "passed":
            outcome = backup_outcome(item.get("backup"))
        deps = item.get("depends_on", [])
        require(isinstance(deps, list) and all(map(valid_sha256, deps))
                and len(set(deps)) == len(deps), "invalid or duplicate dependency")
        result = dict(key=key, instance=item["instance"], consumer=item["consumer"],
                      inventory=item["inventory"], evidence=state, outcome=outcome,
                      revision=item.get("verified_revision") if state != "unknown" else None,
                      disposition=known[key]["disposition"])
        pending = set(deps)
        if outcome == "passed":
            digest = fingerprint(dict(result=result, fingerprint=known[key]["fingerprint"],
                                      version=item["version"], inputs_digest=item["inputs_digest"],
                                      depends_on=sorted(deps), backup=item.get("backup") if backup else None))
            result["observation_sha256"] = digest
            if not pending:
                ready.append(digest)
            for dep in pending:
                consumers.setdefault(dep, []).append((pending, digest))
        observations.append((pending, result))
    while ready:
        dependency = ready.pop()
        for pending, digest in consumers.pop(dependency, []):
            pending.remove(dependency)
            if not pending:
                ready.append(digest)
    for pending, result in observations:
        if pending and result["outcome"] == "passed":
            result.update(evidence="unknown", outcome="unknown", revision=None)
            del result["observation_sha256"]
        yield result


def candidate():
    """Fingerprint local build inputs without reading installation configuration."""
    import tomllib

    def git(*args):
        return subprocess.check_output(["git", *args], cwd=ROOT).decode().strip()

    profiles = tomllib.loads((ROOT / "bin/monarr/Cargo.toml").read_text())["features"]

    def modules(profile):
        active = set()
        pending = profile.split(",")
        while pending:
            name = pending.pop()
            if name in profiles and name not in active:
                active.add(name)
                pending.extend(profiles[name])
        return sorted(active)

    manifest = ["Cargo.toml", "Cargo.lock", "Dockerfile", "docker-compose.yml",
                "docker-compose.usenet.yml", "scripts/build_ui_wasm.sh", "scripts/monarr_css.rs",
                "scripts/monarr_js.rs", "scripts/monarr_wasm.rs",
                "crates/monarr-mcp/operations.txt", "crates/monarr-mcp/workflows.json",
                "crates/monarr-ui/Cargo.lock", "crates/monarr-web/src/ui/world_land.bin",
                "crates/monarr-web/src/ui/world_borders.bin", "crates/monarr-web/src/ui/world_fiber.bin"]
    dirty = bool(git("status", "--porcelain", "--", "crates", "bin", "docker/usenet", *manifest))
    paths = git("ls-files", "-z", "--cached", "--others", "--exclude-standard",
                "--", "crates", "bin", "docker/usenet").split("\0")
    for name in paths:
        path = ROOT / name
        if name and path.is_file() and not path.is_symlink() and (
                name.endswith((".rs", ".sql", ".wasm", ".js", ".css", ".html"))
                or path.name in {"Cargo.toml", "Dockerfile"}):
            manifest.append(name)
    digest = hashlib.sha256()
    for name in sorted(set(manifest)):
        path = ROOT / name
        if path.is_symlink() or not path.is_file() or not path.resolve().is_relative_to(ROOT):
            raise ValueError(f"invalid candidate source {name}")
        digest.update(name.encode() + b"\0")
        digest.update(hashlib.sha256(path.read_bytes()).digest())
    return dict(base=git("rev-parse", "HEAD"),
                dirty=dirty,
                rustc=subprocess.check_output(["rustc", "-vV"], cwd=ROOT, text=True).splitlines(),
                source_sha256=digest.hexdigest(),
                lock_sha256=hashlib.sha256((ROOT / "Cargo.lock").read_bytes()).hexdigest(),
                declared_features={name: modules(name) for name in
                                   ["default", "nas-mediacenter", "arr-ecosystem", "web"]})


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    output = cli.add_mutually_exclusive_group()
    output.add_argument("--json", action="store_true", help="emit all materialized rows")
    output.add_argument("--unmatched-csv", action="store_true",
                        help="emit the case-sensitive gaps against the pinned specifications")
    cli.add_argument("--overlay", type=Path, help="local versioned observations outside the repo")
    cli.add_argument("--candidate", action="store_true",
                     help="include local source fingerprint and profile graph (Python 3.11+)")
    opts = cli.parse_args()
    known, detected = inventories(catalog())
    api = [row for row in known.values() if row["owner"] == "web"]
    totals = Counter(row["key"].split(".")[0] for row in api)
    require(totals == dict(sonarr=226, radarr=228, prowlarr=118, seerr=217, lidarr=226),
            f"review API baseline change {totals}")
    matches = sum(r["observation"] != "unmatched" for r in api)
    require(matches == 196, "review API match baseline")
    result = dict(discovered=len(detected), workflows=len(known)-len(api),
                  workflows_with_tests=sum(bool(r.get("tests")) for r in known.values() if r["owner"] != "web"),
                  api=len(api), baseline_path_candidates=matches,
                  path_candidates=sum(r["normalized"] for r in api),
                  unmatched=sum(not r["normalized"] for r in api),
                  case_sensitive=sum(r["case_sensitive"] for r in api))
    result["routers"] = {}
    for name in PHASES:
        entries = [r for r in api if r["key"].startswith(name.lower()+".")]
        result["routers"][name] = dict(operations=len(entries),
                                      case_sensitive=sum(r["case_sensitive"] for r in entries))
    if opts.candidate:
        result["candidate"] = candidate()
    if opts.overlay:
        result["observations"] = list(overlay(opts.overlay, known))
    if opts.unmatched_csv:
        writer = csv.writer(sys.stdout, lineterminator="\n")
        writer.writerow(["Application", "Method", "Pinned path"])
        writer.writerows(row["key"].split(".", 2) for row in api if not row["case_sensitive"])
        return
    if opts.json:
        result["capabilities"] = list(known.values())
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
