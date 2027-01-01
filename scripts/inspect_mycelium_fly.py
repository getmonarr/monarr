#!/usr/bin/env python3
"""Read only the two installed Fly lab clients' membership indicators over SSH."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timedelta, timezone
import json
import re
import subprocess
import sys
import shlex

from verify_mycelium_fly import LAB

# Keep the bearer, peer identities, mailbox and all response details on the node.
# BusyBox sh's printf is a builtin. Do not pass an authorization header in argv.
CHECK = r"""
set -eu
test -n "$MONARR_AUTH_TOKEN"
{ printf 'GET /api/v1/swarm/status HTTP/1.1\r\nHost: 127.0.0.1:8787\r\nAuthorization: Bearer %s\r\nConnection: close\r\n\r\n' "$MONARR_AUTH_TOKEN"; sleep 1; } |
  timeout 10 nc 127.0.0.1 8787 |
  grep -Eo 'HTTP/1\.[01] 200 |"(capmail_connected|transport_ready|peer_transport_available|source_configured|transport_key_bound|transport_issuer_activated)":(true|false)|"state":"(not_started|renewing|node_key_missing|not_enrolled_or_held|current|current_no_source|source_invalid|source_missing|pending_rejected|issuer_unavailable|governance_unavailable|governance_rejected|configuration_changed|bundle_rejected|pending_changed|activation_held|newer_bundle_needed|storage_unavailable)"|"(capmail_last_poll_at|last_governance_sync|checked_at|observed_at|transport_lease_issued_at|transport_lease_expires_at|last_attempt|last_installed)":(null|"[0-9T:Z.+-]+")|"lease_standing":"[A-Z_]+"|"(lease_ttl_secs|psk_ttl_secs|governance_generation|transport_epoch_day|transport_epoch_revision|transport_governance_generation)":(null|[0-9]+)|"cryo_active":(true|false)'
leftovers=$(find /config /tmp /dev/shm -maxdepth 1 -name 'myc-test.*' -print -quit) || exit 1
test -z "$leftovers" && echo isolated-rehearsal-clean || echo check-rehearsal
date -u '+%Y-%m-%dT%H:%M:%SZ'
"""


def inspect(app):
    result = subprocess.run(
        ["flyctl", "ssh", "console", "--app", app, "--command", shlex.join(["sh", "-c", CHECK])],
        capture_output=True, timeout=45, text=True,
    )
    lines = result.stdout.strip().splitlines()
    if result.returncode or not lines or not re.fullmatch(r"HTTP/1\.[01] 200", lines[0].strip()):
        raise RuntimeError("local status request failed")
    return summarize(lines)


# The status API records TTLs using whole seconds at observed_at. The final
# SSH date is only a clock check. It cannot restart either counter.
CLOCK_TOLERANCE = timedelta(seconds=3)
FRESHNESS = timedelta(seconds=90)


def utc(raw):
    # Preserve microseconds even on Python versions without nanosecond input.
    if not isinstance(raw, str):
        raise ValueError("invalid timestamp")
    moment = datetime.fromisoformat(re.sub(r"(\.\d{6})\d+", r"\1", raw).replace("Z", "+00:00"))
    if moment.tzinfo is None:
        raise ValueError("timezone required")
    return moment.astimezone(timezone.utc)


def recent(fields, field, until):
    raw = fields.get(field)
    return bool(raw) and timedelta(0) <= until - utc(raw) < FRESHNESS


def summarize(lines):
    # Reject ambiguous samples. A nested field must never override the one
    # returned by the membership worker or introduce new output fields.
    fields = {}
    allowed = {
        "capmail_connected", "transport_ready", "peer_transport_available", "source_configured",
        "state", "capmail_last_poll_at", "last_governance_sync", "checked_at", "lease_standing",
        "lease_ttl_secs", "psk_ttl_secs", "governance_generation", "cryo_active", "observed_at",
        "transport_epoch_day", "transport_epoch_revision", "transport_governance_generation",
        "transport_key_bound", "transport_issuer_activated", "transport_lease_issued_at",
        "transport_lease_expires_at", "last_attempt", "last_installed",
    }
    for line in lines[1:-2]:
        (key, value), = json.loads("{" + line + "}").items()
        if key in fields or key not in allowed:
            raise ValueError("ambiguous lab status")
        fields[key] = value
    observed = utc(lines[-1])

    fields["renewal_state"] = fields.pop("state", "unreported")
    fields["observed_utc"] = observed.astimezone(timezone.utc).isoformat()
    fields["rehearsal_clean"] = lines[-2] == "isolated-rehearsal-clean"
    fields["recent_poll"] = fields["capmail_connected"] is True and recent(fields, "capmail_last_poll_at", observed)
    fields["recent_worker_check"] = recent(fields, "checked_at", observed)
    fields["recent_governance_sync"] = recent(fields, "last_governance_sync", observed)
    fields["active_lease_and_epoch"] = (
        fields.get("lease_standing") == "ACTIVE"
        and (fields.get("lease_ttl_secs") or 0) > 0
        and (fields.get("psk_ttl_secs") or 0) > 0
    )
    return fields


def pair_ready(reports, started, decided):
    if set(reports) != set(LAB) or decided < started:
        return False
    # An early respondent can expire while waiting for the other host.
    # Allow for a slightly fast remote clock, including across UTC midnight.
    upper = decided + CLOCK_TOLERANCE
    day = int(decided.timestamp()) // 86400
    if upper.date() != decided.date():
        return False
    first = reports[LAB[0]]
    generation = first.get("governance_generation")
    revision = first.get("transport_epoch_revision")
    if any(type(v) is not int or v < 0 for v in (generation, revision)):
        return False
    for r in reports.values():
        # A pre-upgrade revision-zero pair can still serve existing readers.
        # Require the issuer's verified binding for this lab qualification.
        if not (r.get("transport_key_bound") is True
                and r.get("capmail_connected") is True and r.get("lease_standing") == "ACTIVE"
                and r.get("rehearsal_clean") is True
                and r.get("peer_transport_available") is True and r.get("cryo_active") is False
                and r.get("transport_ready") is True and r.get("source_configured") is True
                and r["renewal_state"] == "current" and r.get("observed_at")):
            return False
        for key, expected in (("governance_generation", generation),
                              ("transport_governance_generation", generation),
                              ("transport_epoch_day", day), ("transport_epoch_revision", revision)):
            if type(r.get(key)) is not int or r[key] != expected:
                return False
        sample, remote = utc(r["observed_at"]), utc(r["observed_utc"])
        if not (started - CLOCK_TOLERANCE <= sample and sample.replace(microsecond=0) <= remote <= upper
                and sample.date() == decided.date()):
            return False
        if not (r.get("transport_lease_issued_at") and r.get("transport_lease_expires_at")
                and utc(r["transport_lease_issued_at"]) <= sample
                and utc(r["transport_lease_expires_at"]) > upper):
            return False
        for key in ("lease_ttl_secs", "psk_ttl_secs"):
            ttl = r[key]
            if type(ttl) is not int or ttl <= int(upper.timestamp()) - int(sample.timestamp()):
                return False
        for key in ("capmail_last_poll_at", "last_governance_sync", "checked_at"):
            if not recent(r, key, remote) or not recent(r, key, upper):
                return False
    return True


def read_record(path):
    """Read a local saved observation without echoing its contents on error."""
    def unique(fields):
        data = dict(fields)
        if len(data) != len(fields):
            raise ValueError("ambiguous report")
        return data

    with open(path, "rb") as stream:
        raw = stream.read(65537)
    if len(raw) > 65536:
        raise ValueError("oversize report")
    return json.loads(raw, object_pairs_hook=unique)


def two_renewals(samples):
    """Compare three trusted local captures. Never infer a peer handshake,
    distinct identities, or a new epoch from a successful lease refresh.
    """
    if len(samples) != 3:
        return False
    previous = None
    for reports in samples:
        if (not isinstance(reports, dict) or set(reports) != set(LAB)
                or not all(isinstance(r, dict) for r in reports.values())):
            return False
        bounds = {(utc(r["inspection_started_at"]), utc(r["inspection_decided_at"]))
                  for r in reports.values()}
        if len(bounds) != 1:
            return False
        started, decided = bounds.pop()
        if (decided - started > timedelta(seconds=50)
                or not pair_ready(reports, started, decided)
                or reports[LAB[0]] == reports[LAB[1]]):
            return False
        if previous is not None:
            for app in LAB:
                old, new = previous[app], reports[app]
                if new.get("transport_issuer_activated") is not True:
                    return False
                prior = utc(old["inspection_decided_at"])
                installed = utc(new["last_installed"])
                issued = utc(new["transport_lease_issued_at"])
                # The worker may legitimately renew both leases under the
                # same key. An observed key or roster rollback is different.
                if not (prior < started
                        and prior + CLOCK_TOLERANCE < utc(new["last_attempt"]) <= installed
                        and installed <= utc(new["observed_at"])
                        and utc(old["transport_lease_issued_at"]) < issued <= installed
                        and new["governance_generation"] >= old["governance_generation"]
                        and (new["transport_epoch_day"], new["transport_epoch_revision"]) >=
                            (old["transport_epoch_day"], old["transport_epoch_revision"])):
                    return False
        previous = reports
    return True


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--execute", action="store_true", help="Read installed client status over approved SSH")
    mode.add_argument("--verify-renewals", nargs=3, metavar=("BASELINE", "FIRST", "SECOND"),
                      help="Compare three trusted --execute JSON reports locally. No SSH or live changes.")
    args = parser.parse_args()
    if args.verify_renewals:
        try:
            samples = [read_record(path) for path in args.verify_renewals]
            verified = two_renewals(samples)
        except (ValueError, KeyError, TypeError, OverflowError, OSError, RecursionError):
            print("Cannot verify the saved lab observations.", file=sys.stderr)
            return 1
        print(json.dumps({"two_issuer_activations_per_host": verified,
                          "local_observations_only": True,
                          "peer_handshake_proven": False}))
        return 0 if verified else 2
    if not args.execute:
        print("No changes. Use --execute for a read-only status check on", *LAB)
        return 0
    try:
        started = datetime.now(timezone.utc)
        with ThreadPoolExecutor(2) as workers:
            by_app = dict(zip(LAB, workers.map(inspect, LAB)))
        decided = datetime.now(timezone.utc)
        ready = pair_ready(by_app, started, decided)
        for report in by_app.values():
            report.update(inspection_started_at=started.isoformat(), inspection_decided_at=decided.isoformat())
    except (ValueError, KeyError, TypeError, OverflowError, RuntimeError, OSError, subprocess.SubprocessError):
        print("Lab status unavailable. Verify SSH and local status availability.", file=sys.stderr)
        return 1
    print(json.dumps(by_app, sort_keys=True))
    return 0 if ready else 2


if __name__ == "__main__":
    sys.exit(main())
