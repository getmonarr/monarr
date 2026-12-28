# Codified Monarr Production Release Pipeline (`scripts/release/`)

**Hold activation of the merged Swarm build.** A full build now has 27 compiled modules. Swarm stays disabled by default. The existing MediaCenter checks expect 26 compiled and running on both releases. Bundle activation rejects a known mismatch locally before starting a drain. Changing one expected count cannot describe this upgrade and rollback. See the [release plan](../../docs/MONARR_RELIABILITY_PLAN.md#release-and-rollout) before using these scripts.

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
  --plex-container plex
```

- Discovers the live Plex container PID dynamically via `docker inspect` + `docker top` and scans `/proc/<pid>/fd` to confirm zero open video/media files.
- Queries Monarr (`MONARR_API_KEY` passed via stdin, never on CLI argv) to assert `compiled_modules == 26`, `phase == "idle"`, `writer_fence == null`, and zero active Plex/HLS/LiveTV/YouTube/postprocess/cleanup jobs.

---

## Stage 4: Atomic Cutover & Coupled Rollback (`activate.sh`)

```bash
MONARR_API_KEY="$TOKEN" ./scripts/release/activate.sh \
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
5. **Post-Start Verification & Coupled Rollback (`trap rollback EXIT`):** Verifies `git_sha`, `compiled_modules == 26`, served `/assets/*` SHA-256 parity, live `monarr.db.cli.sock`, and `! -e monarr.db-shm`. If any post-start check fails after the candidate container started, `rollback()` stops the candidate, atomically restores `monarr.db` + `telemetry.db` + `.vault.key` together from the verified backups, restarts the previous container, and confirms health before releasing `.deploy.lock`.
