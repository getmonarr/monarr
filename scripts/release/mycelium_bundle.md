# Offline Mycelium bundle rehearsal

[mycelium_bundle.py](mycelium_bundle.py) assembles four local directories from
five previously built, trusted executables. It neither installs services nor
opens a pool, starts a network service, signs artifacts or publishes a release.
The [cutover plan](../../docs/design/mycelium-standalone-cutover.md) and
[live acceptance gates](../../docs/operations/mycelium-qualification.md#live-acceptance-in-order)
still apply.

| Directory | Programs under `bin/` |
|---|---|
| `monarr` | `monarr` |
| `mycelium` | `myceliumd`, `mycelium-renewald` |
| `monarrbt` | `monarrbt` |
| `monarr-storaged` | `monarr-storaged` |

Use Python 3.9 or later on a native x86-64 or ARM64 Linux or macOS build
host. Use physical absolute paths, a quiescent Cargo output directory and a
dedicated, empty directory owned by the operator with mode 0700. Keep both
outside enrolled storage, service profiles and download directories. The
operator must control the paths and trust other processes running as that user.

## Assemble and recheck

From the repository root, choose the directory containing the exact five
programs exercised by the local service checks. The example uses a release
build. A debug rehearsal follows the same steps with `target/debug`.

```sh
BIN=$(cd target/release && pwd -P)
OUT=$(cd "$(mktemp -d)" && pwd -P)
RESULT=$(python3 -IB scripts/release/mycelium_bundle.py assemble \
  --version 0.1.4 --bin-dir "$BIN" --trust-local-binaries --out-dir "$OUT")
printf '%s\n' "$RESULT"
PIN=$(printf '%s\n' "$RESULT" | python3 -IB -c 'import json,sys; print(json.load(sys.stdin)["manifest_sha256"])')
python3 -IB scripts/release/mycelium_bundle.py verify \
  --version 0.1.4 --manifest-sha256 "$PIN" --out-dir "$OUT"
```

`--trust-local-binaries` authorizes running each named **input** with
`--version` in a temporary directory with a minimal environment. Assembly
also checks for `seal-v3` in the storage broker's `--help` output. Both
the old and new broker can identify themselves as 0.1.4. This is
ordinary local execution without sandboxing. Check the build's provenance
before using this option. Compare the five `executable_sha256` entries with
the [service rehearsal](../verify_mycelium_services.py). Its separate
`test_helper` never belongs in a package.

Preserve the printed `manifest_sha256` separately from the directory. The
second command verifies against that digest without the Cargo tree or any
program execution from the set. Verification also accepts the same trusted
input flags as assembly. Repeating assembly checks an existing exact set
without rewriting it. On a mismatch, preserve the rejected set and use a
new empty output directory for an independent rehearsal.

## Start the separate packages together

After verifying the trusted local build, use its separately saved digest.
The following test runs the packaged programs in fresh private directories.
Keep the package directory under exclusive control for the entire test.

```sh
python3 -B scripts/verify_mycelium_coexistence.py \
  --bundle-dir "$OUT" --manifest-sha256 "$PIN" --trust-local-binaries
```

This checks all six orders for starting the three products against one
storage service. It interrupts each process separately and checks two
loopback tracker jobs, peer reads, the file identity and library hard link.
When MonarrBT itself is down, reads pause until its authorized jobs resume.
This exercise uses no live membership. The renewal binary is verified in
the set and exercised separately in the membership tests.

Add `--season-pack` to run the [ten-episode exercise](../../docs/operations/mycelium-season-packs.md)
inside the same package verification. It checks v1, v2 and hybrid layouts,
transfer interruption, refusal before writing, existing readers and the full
pack through a private local tracker. Its evidence appears under `season_pack`.
This option also works together with `--tracker-recovery`.

Add `--tracker-recovery` to the same command for two extra waits in the
first startup order. Allow about three additional minutes. One loopback
tracker responds twice with HTTP 429 and a short `Retry-After`. The client
applies a 60-second minimum. The test stops MonarrBT during each wait.
It checks the time the tracker actually receives the first retry, then
withdraws the second permission during restart and checks that no retry
arrives even after a further restart. A second peer requests data during
each running process. No peer can read from a stopped MonarrBT process.
The test requires the original file and library name to keep pointing to
the same physical file throughout.

Add `--tracker-integrity` to exercise [two simultaneous tracker waits](../verify_mycelium_tracker_integrity.py)
without restarting MonarrBT during the wait. Allow about one extra minute.
The test changes one byte in each of two disposable files. One job must
withdraw after a failed pack check. The other must stay silent after the
delay. A healthy delayed job must resume, and two other tracker peers must
continue reading the same unaffected file. This check also restarts
MonarrBT and repairs the test files in place to check that old sharing
permissions remain withdrawn. It accepts no member content or tracker URL.

The same flag also tests ordinary announcements with the storage broker
offline. The test changes an episode that no peer requested, restores its
modification time and checks that the pack stops advertising availability.
Two other jobs must keep serving the original, unchanged episode.

## Exercise an upgrade

Use an independently trusted, pre-upgrade v3 broker and the checked native
package. This rehearsal executes both builds in temporary directories with
generated files and loopback trackers. It accepts no existing storage pool.

```sh
python3 -B scripts/verify_mycelium_protection_upgrade.py \
  --bundle-dir "$OUT" --manifest-sha256 "$PIN" --trust-local-binaries \
  --legacy-broker "$LEGACY_BROKER" --legacy-sha256 "$LEGACY_SHA256"
```

The test pauses a season, checks a separate v3 snapshot, rejects a wrong
pool, approves the known test pool once and resumes the same file. The
old broker must refuse the upgraded journal. Removing a single protection
entry from the stopped fixture must hold writes while both original seeds
continue serving. Use the [operator procedure](../../docs/operations/seed-reader-pins.md#upgrade-an-audited-v3-pool)
for existing pools. This rehearsal cannot establish a real pool's history.

## What verification establishes

The versioned directory and each product contain `manifest.json` and
`SHA256SUMS`. Verification regenerates every metadata file from the exact
allowlist, platform and binary hashes. It rejects extra entries, mismatched
programs, altered modes, linked output files and mixed builds. The product
manifests share one set digest and identify the same storage executable.
No application gets a private broker.

Version 0.1.4 declares storage protocol 1. Journal v1 permits reads only.
New journals start at v2 and the first protected identity moves the journal
to v4. Existing v3 pools require an independent audit and explicit approval
before writes resume. After upgrading, even rollback requires a v4-capable
broker. A damaged v4 protection set blocks writes and cannot be approved
using the legacy command.
Review the compatibility data in the script before supporting a new version.
The declarations and local checksums do not prove actual migrations,
runtime behavior, build provenance, operator authorization or release approval.

Run the disposable tests with `python3 -B -m unittest scripts.release.test_mycelium_bundle`.
