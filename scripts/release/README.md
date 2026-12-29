# MediaCenter release and recovery guide

**Production activation remains on hold.** The proposed full build adds Swarm as a disabled module. The automatic PR verifier still expects the previous 26-service profile. Review the [remaining rollout checks](../../docs/MONARR_RELIABILITY_PLAN.md#release-and-rollout) before scheduling any cutover.

This guide covers the MediaCenter container deployment. For ordinary Docker or native installations, use the [operations guide](../../docs/OPERATIONS.md). For public release artifacts, see the [tagged release workflow](../../.github/workflows/release.yml).

| Step | Where it runs | Evidence of success |
|---|---|---|
| [Build](#build-the-bundle) | Local build machine | Static binary, `manifest.json` and `SHA256SUMS` |
| [Validate and rehearse](#validate-and-rehearse-locally) | Local machine that can run both binaries | Both versions pass and the original state is restored |
| [Prepare the runtime base](#prepare-the-runtime-base) | Docker host, when dependencies change | `RUNTIME_BASE_READY` with one layer |
| [Stage](#stage-the-candidate-image) | Docker host | `STAGED_IMAGE_OK` and an `image-id` in the local bundle |
| [Check for active work](#check-for-active-work) | Docker host | `PLEX_IDLE_OK` and `MONARR_IDLE_OK` on a host with Plex |
| [Activate and verify](#activation-and-rollback) | Live Docker host, after rollout approval | `ACTIVATE_OK` and the expected candidate profile |

Run commands from the repository root. The examples use `nas-host` as an SSH alias and `/var/lib/monarr` as the private deployment directory. Replace both with the intended host and path. Supply the bearer token through the environment only.

## Choose the release pair

Prepare a local JSON plan outside the checkout. Set `PLAN` to its absolute path. Replace the examples with the two **distinct, lowercase 12-character Git IDs** reported by the running service and the candidate manifest. Keep credentials out of this file.

```json
{
  "previous": {"profile": "mediacenter-26", "git_sha": "aaaaaaaaaaaa"},
  "candidate": {"profile": "mediacenter-27-swarm-off", "git_sha": "bbbbbbbbbbbb"}
}
```

| Profile | Compiled | Enabled and healthy | Disabled |
|---|---|---|---|
| `mediacenter-26` | 26 | All 26 named services | None |
| `mediacenter-27-swarm-off` | 27 | The same 26 services | Only `swarm` |

The [module checker](module_gate.py) compares IDs, enabled state, runtime state, health and version. A missing or duplicated service fails the check even when the count is correct. Swarm stays off unless the startup file enables it.

Without a plan, both versions must satisfy the historical 26-service profile. A count of 27 cannot opt into the transition. Lower counts apply only to explicitly selected lean builds outside MediaCenter.

## Build the bundle

Use a clean checkout and a new output directory. The default target is `x86_64-unknown-linux-musl`. The [builder](build.sh) uses the Zig wrappers on macOS or `musl-gcc` on Linux for this target. It also supports `aarch64-unknown-linux-musl` with the corresponding cross-compiler. Install the selected Rust target first.

```bash
BUNDLE="$(mktemp -d)"
./scripts/release/build.sh --require-ancestor origin/main --out-dir "$BUNDLE"
```

Keep `BUNDLE` available for the remaining commands. To reuse a shared compilation cache, set `CARGO_TARGET_DIR` to its absolute path before building.

- The script checks the worktree before and after compilation. The example requires `origin/main` to be an ancestor of `HEAD`. To check against the running release directly, supply its Git ID as the ancestor.
- The default toolchain is Rust 1.99.1. The full build uses `--no-default-features --features full` and records all 27 expected module IDs.
- The builder verifies the static ELF and embedded `MONARR_GIT_SHA`. It compares all 20 compressed assets against the candidate binary and 17 directly packaged files against their sources. The dashboard, boot script and globe loader contain build-time substitutions.
- The bundle contains `SHA256SUMS` for the binary and compressed assets. The manifest also records the decompressed digests for all 19 HTTP asset routes.

## Validate and rehearse locally

The plan check only reads files. Compare the printed versions with your intended release pair.

```bash
python3 -IB scripts/release/module_gate.py --plan "$PLAN" --manifest "$BUNDLE/manifest.json"
```

On a machine that can run **both** binaries, set `OLD_BINARY` and `NEW_BINARY` to their absolute paths. The candidate must match the manifest.

```bash
python3 -IB scripts/release/rehearse.py --previous "$OLD_BINARY" --candidate "$NEW_BINARY" \
  --module-plan "$PLAN" --manifest "$BUNDLE/manifest.json"
```

The [rehearsal](rehearse.py) creates a disposable library, credential and loopback profile. It tests the previous version, upgrades the profile, verifies served assets and writer exclusion, rotates the disposable key and restores the original files. It then checks login and assets on the earlier version. Look for `PASS restored database, telemetry, vault authentication, assets and single-writer ownership`.

This run avoids live data, Docker and SSH. Staging still needs to verify the exact image, mounts, Plex drain and stopped-container recovery.

## Prepare the runtime base

Refresh the [MediaCenter runtime base](../../docker/mediacenter/Dockerfile.runtime) when dependencies, bundled models or packaging change. Rebuild older bases containing Tini or retired helpers. Monarr handles PID 1 signal forwarding and child reaping. Keep the release entrypoint at `/monarr`.

```bash
RUNTIME_BASE="${MONARR_RUNTIME_BASE:-monarr:runtime-20261228}"
./scripts/release/stage-image.sh --build-runtime-base \
  --runtime-base "$RUNTIME_BASE" --host nas-host
```

| Option when building the base | Effect |
|---|---|
| `--runtime-bundle DIR` | Installs optional multilingual GGML weights or `base.apr` and `small.apr`. Include regular model files and `SHA256SUMS` only. Omit the option if no models are needed. |
| `MONARR_FFMPEG=false` | Omits FFmpeg. The default is `true` for compatibility with additional media and hardware. [Check supported workflows](../../docs/NATIVE_MEDIA.md) first. |
| `MONARR_USENET_SANDBOX=true` | Includes Bubblewrap for hosts that allow user namespaces. Native workers use Landlock and seccomp on supported Linux hosts. Remove the obsolete `MONARR_USENET_TOOLS` flag. |

Both `full` and `nas-mediacenter` include [native speech](../../docs/NATIVE_SPEECH.md). Linux uses Rust matrix kernels. Keep BLAS, Metal and whisper-cli out of the image. Native Apple Silicon builds can use Metal. See the [benchmark and caption checks](../../docs/SPEECH_BENCHMARK.md). The [networkless Usenet worker](../../docker-compose.usenet.yml) uses the same Monarr executable.

The script flattens the base with `docker create`, `docker export` and `docker import` to avoid accumulating binary layers and the observed ZFS file-zeroing issue with multi-stage copies. Confirm `RUNTIME_BASE_READY` reports one layer.

## Stage the candidate image

If reusing a verified base, set `RUNTIME_BASE` to its tag. Use the same host and tag for both staging steps.

```bash
./scripts/release/stage-image.sh --bundle-dir "$BUNDLE" \
  --runtime-base "$RUNTIME_BASE" --host nas-host --deploy-root /var/lib/monarr
```

[Staging](stage-image.sh) checks free Docker space before and after the build (1,024 MiB minimum by default) and refuses an existing deployment lock in the remote deployment directory. The candidate must have two layers and the expected base digest.

A read-only container with networking disabled, all capabilities dropped and `no-new-privileges` checks the `/monarr` digest, FFmpeg policy, model checksums and absence of retired programs. Confirm `STAGED_IMAGE_OK` and keep the bundle with its recorded `image-id`.

## Check for active work

Use a private environment variable for `TOKEN`. The [idle check](verify-idle.sh) passes it through standard input to the host. Use `--skip-plex` only on hosts without Plex.

```bash
MONARR_API_KEY="$TOKEN" ./scripts/release/verify-idle.sh \
  --host nas-host --monarr-url http://127.0.0.1:8787 \
  --module-plan "$PLAN" --stage previous --plex-container plex
```

- The script discovers Plex processes with `docker inspect` and `docker top`, then checks `/proc/<pid>/fd` for open media.
- Monarr must match the previous profile, with no mutation lock, no active transition writer fence and a transition phase of `idle`. The script allows at most two unconfirmed torrent submissions.
- Plex, HLS, live TV, YouTube downloads, post-processing and library cleanup must be idle. If a check reports activity, let it finish and repeat the check.

## Activation and rollback

**This step changes the running service. Production activation is still on hold.** The command below documents the reviewed transition for use once the [rollout checks](../../docs/MONARR_RELIABILITY_PLAN.md#release-and-rollout) are complete.

```bash
MONARR_API_KEY="$TOKEN" ./scripts/release/activate.sh \
  --module-plan "$PLAN" --bundle-dir "$BUNDLE" \
  --host nas-host --deploy-root /var/lib/monarr \
  --monarr-url http://127.0.0.1:8787
```

[Activation](activate.sh) performs the following checks in order.

1. **Clone and compare.** Create the candidate through the Docker Engine socket with restart disabled. Verify the image ID, normalized `Config`, `HostConfig` and mounts before stopping anything.
2. **Drain and stop.** Acquire `.deploy.lock`, recheck Monarr and Plex and wait for reads under `/data` to come within 160 MiB of EOF. Stop the previous container with a 1,200-second grace period.
3. **Exclude other writers.** Check for open descriptors on both databases, SQLite `-wal`, `-shm` or `-journal` files, active CLI socket listeners and overlapping writable mounts.
4. **Back up the complete set.** Preserve `monarr.db`, `telemetry.db`, `.vault.key` and any separately mounted key with `cp -p` and SHA-256 verification. Run read-only database checks on disposable copies and recheck the backup digests.
5. **Verify startup.** Check the candidate version and module profile, HTTP asset digests, live CLI socket and absence of `monarr.db-shm`. Look for `ACTIVATE_OK`. Use `--stage candidate` for a later idle check.

### If startup fails

The rollback handler stops the candidate and excludes writers. [Restore verification](restore_set.py) checks the original manifest digest and each backup, then stages changed files before replacing live paths. Failed-run journals and new files stay in a private `.failed-candidate-*` directory. The script verifies the previous profile after restart before releasing the lock.

**If restoration stops, keep both containers stopped.** A single rename is atomic, but a power loss can interrupt the sequence. Preserve the lock, original manifest, backups and failed-run files. Check free space on each destination filesystem. Compare every file, including any separately mounted key, with the pre-start digests. Complete the verified set with no writers before starting the previous version. Check its version, login and library before resuming service.
