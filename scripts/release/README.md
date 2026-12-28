# Codified Monarr Production Release Pipeline (`scripts/release/`)

**Production activation remains on hold.** A full build includes 27 modules. Swarm stays off unless enabled in the file at startup. The automatic PR verifier stays on the 26-service profile. A manual upgrade needs separate reviewed version IDs for the running and proposed builds. See the [remaining release gates](../../docs/MONARR_RELIABILITY_PLAN.md#release-and-rollout).

## Choose the release pair

The operator supplies a local JSON file with the two 12-character Git IDs reported by Monarr and the bundle. Replace both example values. The file contains no credentials.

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

[Module checks](module_gate.py) reject duplicate or missing IDs, unreviewed versions, unexpected services and incorrect health, state or enablement. Omitting the plan keeps the historical 26-service expectation for both releases. A count of 27 cannot opt in to the upgrade. Counts below 26 apply only to explicitly selected lean builds outside MediaCenter.

After building, verify the plan and manifest locally before preparing a host. This reads files only.

```bash
python3 -IB scripts/release/module_gate.py --plan "$PLAN" --manifest "$BUNDLE/manifest.json"
```

For a rehearsal on a machine that can run both binaries, use absolute binary paths. The candidate must match the manifest. This creates its own profile, credential, and small library on loopback. It exercises the idle check without Plex container inspection, verifies served assets, tests writer exclusion, rotates the disposable key, restores the original files and checks login with the prior version. It never touches a live profile or calls Docker or SSH.

```bash
python3 -IB scripts/release/rehearse.py --previous "$OLD_BINARY" --candidate "$NEW_BINARY" \
  --module-plan "$PLAN" --manifest "$BUNDLE/manifest.json"
```

This rehearsal covers the named transition. Staging still needs to verify the exact image, mounts, Plex drain and stopped-container recovery.

---

## Pipeline Overview

```
1. build.sh       -> Ancestor & clean-tree check, 27-module static musl build, UI gzipped SHA-256 manifest
2. stage-image.sh -> 2-layer candidate image FROM flattened 1-layer monarr:runtime-*, airgapped sha256sum check
3. verify-idle.sh -> Dynamic Plex container PID /proc/*/fd media scan + Monarr session/cleanup idle gate
4. activate.sh    -> Docker socket container clone (100% Config/HostConfig/Mounts parity), .deploy.lock,
                     1200s drain stop, 0-FD exclusive quiescence, coupled DB + .vault.key backup & read-only
                     `monarr db check`, post-start asset/socket/no-shm verification, coupled rollback trap
```

---

## Stage 1: Build Static Musl Release Bundle (`build.sh`)

```bash
CARGO_TARGET_DIR=/path/to/shared-target \
  ./scripts/release/build.sh \
  --require-ancestor origin/main \
  --out-dir /tmp/monarr-release
```

**Enforced invariants:**
- Clean worktree before and after compilation (`git status --porcelain` empty).
- `git merge-base --is-ancestor <ref> HEAD` prevents shipping branches lagging live production.
- `RUSTUP_TOOLCHAIN=1.99.1`, `--no-default-features --features full` (all **27** compiled modules).
- Verifies the static musl ELF and embedded `MONARR_GIT_SHA`. The builder checks all 20 compressed web assets against the staged binary and compares 17 directly packaged files to their sources. The dashboard, boot script and globe loader contain build-time substitutions.
- Writes `<out-dir>/manifest.json` and `<out-dir>/SHA256SUMS` (including decompressed HTTP `/assets/*` digests).

---

## Stage 2: Runtime Base Flattening & Candidate Image Staging (`stage-image.sh`)

### Building / Refreshing `monarr:runtime-YYYYMMDD` (occasional)

Defined in [docker/mediacenter/Dockerfile.runtime](../../docker/mediacenter/Dockerfile.runtime):

```bash
./scripts/release/stage-image.sh \
  --build-runtime-base \
  --runtime-base monarr:runtime-20261225 \
  --ytdlp-sha256 <64-hex-sha256> \
  --deno-sha256 <64-hex-sha256> \
  --host nas-host
```

Flattens the image via `docker create` + `docker export | docker import` (`len .RootFS.Layers == 1`), preventing ZFS zvol BuildKit multi-stage `COPY --from` zeroing bugs and layer accumulation.

### Staging a Candidate Image (every release)

```bash
./scripts/release/stage-image.sh \
  --bundle-dir /tmp/monarr-release \
  --runtime-base "${MONARR_RUNTIME_BASE:-monarr:runtime-20261223}" \
  --host nas-host \
  --deploy-root /var/lib/monarr
```

**Enforced invariants:**
- Verifies `>= 1024 MiB` free Docker disk space before and after build and absence of `.deploy.lock`.
- Asserts `len .RootFS.Layers == 2` and base-layer digest equality with `MONARR_RUNTIME_BASE`.
- Verifies `/monarr` SHA-256 and `ffmpeg`, `ffprobe`, `yt-dlp`, `deno`, `whisper-cli` inside `--network none --read-only --cap-drop ALL --security-opt no-new-privileges`.

---

## Stage 3: Pre-Cutover Idle Gate (`verify-idle.sh`)

```bash
MONARR_API_KEY="$TOKEN" ./scripts/release/verify-idle.sh \
  --host nas-host \
  --monarr-url http://127.0.0.1:8787 \
  --module-plan "$PLAN" --stage previous \
  --plex-container plex
```

- Discovers the live Plex container PID dynamically via `docker inspect` + `docker top` and scans `/proc/<pid>/fd` to confirm zero open video/media files.
- Queries Monarr (`MONARR_API_KEY` passed via stdin, never on CLI argv) to check the previous profile, `phase == "idle"`, `writer_fence == null`, and zero active Plex/HLS/LiveTV/YouTube/postprocess/cleanup jobs.

---

## Stage 4 · Cutover and rollback (`activate.sh`)

```bash
MONARR_API_KEY="$TOKEN" ./scripts/release/activate.sh \
  --module-plan "$PLAN" \
  --bundle-dir /tmp/monarr-release \
  --host nas-host \
  --deploy-root /var/lib/monarr \
  --monarr-url http://127.0.0.1:8787
```

**Enforced invariants:**
1. **Container Cloning & Parity:** Clones the live `monarr` container via `/var/run/docker.sock` (`POST /v1.46/containers/create` with `RestartPolicy=no`) and asserts exact `Config`, `HostConfig`, and `Mounts` parity before stopping anything.
2. **Online Media Read Drain & Graceful Stop:** Waits for open `/data/*` file reads to reach `<= 160 MiB` of EOF while re-checking `verify-idle`, acquires `.deploy.lock`, and stops the old container with `docker stop -t 1200`.
3. **Exclusive SQLite Quiescence:** Scans `/proc/*/fd` by `(st_dev, st_ino)` to prove **0** open descriptors on `monarr.db` and `telemetry.db`, **0** `-wal`/`-shm`/`-journal` files, **0** active `monarr.db.cli.sock` listeners, and **0** RW mount overlaps across running containers.
4. **Coupled DB + `.vault.key` Backup & Read-Only Check:** Copies `monarr.db`, `telemetry.db`, and `.vault.key` via `cp -p` + SHA-256 verification, runs read-only `monarr db check` and `monarr db check --telemetry` against temporary disposable copies, and re-verifies backup SHA-256 invariance.
5. **Check the candidate.** Verify the version, candidate module profile, served asset digests, live CLI socket and absence of `monarr.db-shm`. Use `--stage candidate` for a later idle check.
6. **Rollback after a failed start.** Stop the candidate and exclude all writers. [Restore](restore_set.py) checks the original manifest digest and every backup, then stages all changed files before touching live paths. Failed-run journals and newly created files are retained in a private `.failed-candidate-*` directory. Each file rename is atomic. A power loss can interrupt the sequence. Monarr must stay stopped until the complete set verifies. The script confirms the previous profile after restart before releasing `.deploy.lock`.

**If restoration stops**, keep both containers stopped. Preserve the lock, original manifest, backups and failed-run remnants. Check space on each destination filesystem and compare all files against the pre-start digests, including any separately mounted key. Complete the verified set with no writers, then check the original version, login and library before resuming service. Starting the earlier version on a partially restored set risks a schema or vault mismatch.
