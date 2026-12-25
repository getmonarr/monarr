#!/usr/bin/env bash
# Codified production runtime base builder & 2-layer release candidate image stager.
#
# Modes:
#   1. `--build-runtime-base`:
#      Builds `docker/mediacenter/Dockerfile.runtime` and flattens it into a 1-layer
#      runtime base image (`docker create` + `docker export | docker import`) so
#      `len .RootFS.Layers == 1` — eliminating QNAP/ZFS BuildKit `COPY --from` zeroing
#      bugs and unbounded layer growth.
#   2. Candidate staging (default):
#      Stages a minimal 2-layer candidate image (`FROM ${MONARR_RUNTIME_BASE:-monarr:runtime-20261223}`
#      + `COPY monarr /monarr`) locally or over an SSH tar stream, checks `>= 1024 MiB` free disk
#      headroom before and after build, asserts `len .RootFS.Layers == 2` and base-layer parity,
#      and verifies `/monarr` SHA-256 + runtime tool health inside an airgapped
#      `--network none --read-only --cap-drop ALL` container.
set -euo pipefail
umask 077

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

BUILD_RUNTIME_BASE=0
RUNTIME_BASE="${MONARR_RUNTIME_BASE:-monarr:runtime-20261223}"
RUNTIME_BUNDLE_DIR=""
YTDLP_VERSION="${YTDLP_VERSION:-2026.12.12}"
YTDLP_SHA256="${YTDLP_SHA256:-}"
DENO_VERSION="${DENO_VERSION:-2.7.4}"
DENO_SHA256="${DENO_SHA256:-}"
MONARR_USENET_TOOLS="${MONARR_USENET_TOOLS:-false}"

BUNDLE_DIR=""
BINARY_PATH=""
VERSION=""
SSH_HOST="${MONARR_NAS_HOST:-}"
DEPLOY_ROOT="${MONARR_DEPLOY_ROOT:-/var/lib/monarr}"
MIN_FREE_MB="${MONARR_MIN_DOCKER_FREE_MB:-1024}"

usage() {
  cat <<'EOF'
Usage:
  # Stage a 2-layer release candidate image from a scripts/release/build.sh bundle:
  scripts/release/stage-image.sh --bundle-dir <dir> [--host <ssh-host>] [--deploy-root <dir>] [--runtime-base <tag>]

  # Build and flatten a 1-layer monarr:runtime-YYYYMMDD base image:
  scripts/release/stage-image.sh --build-runtime-base --runtime-base monarr:runtime-YYYYMMDD \
    [--runtime-bundle <dir>] [--ytdlp-sha256 <hex>] [--deno-sha256 <hex>] [--host <ssh-host>]

Options:
  --bundle-dir <dir>         Release bundle directory emitted by scripts/release/build.sh
  --binary <path>            Explicit static musl binary path (if --bundle-dir is omitted)
  --version <sha12>          Release version label (read from manifest.json when --bundle-dir is used)
  --runtime-base <tag>       Base runtime image tag (default: monarr:runtime-20261223)
  --host <ssh-host>          Stage remotely over SSH (omit to stage on local Docker daemon)
  --deploy-root <dir>        Remote Monarr private directory (default: /var/lib/monarr)
  --min-free-mb <mib>        Minimum required Docker filesystem free space in MiB (default: 1024)
  --build-runtime-base       Build and single-layer-flatten docker/mediacenter/Dockerfile.runtime
  --runtime-bundle <dir>     Optional directory with pre-verified whisper-cli/models/SHA256SUMS for --build-runtime-base
  --ytdlp-sha256 <hex>       Expected SHA-256 of yt-dlp release binary for --build-runtime-base
  --deno-sha256 <hex>        Expected SHA-256 of deno release zip for --build-runtime-base
  -h, --help                 Show this help text
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --bundle-dir)
      BUNDLE_DIR="$2"
      shift 2
      ;;
    --binary)
      BINARY_PATH="$2"
      shift 2
      ;;
    --version)
      VERSION="$2"
      shift 2
      ;;
    --runtime-base)
      RUNTIME_BASE="$2"
      shift 2
      ;;
    --host)
      SSH_HOST="$2"
      shift 2
      ;;
    --deploy-root)
      DEPLOY_ROOT="$2"
      shift 2
      ;;
    --min-free-mb)
      MIN_FREE_MB="$2"
      shift 2
      ;;
    --build-runtime-base)
      BUILD_RUNTIME_BASE=1
      shift
      ;;
    --runtime-bundle)
      RUNTIME_BUNDLE_DIR="$2"
      shift 2
      ;;
    --ytdlp-sha256)
      YTDLP_SHA256="$2"
      shift 2
      ;;
    --deno-sha256)
      DENO_SHA256="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "ERROR: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

sha256_file() {
  python3 -c 'import hashlib,sys; h=hashlib.sha256(); f=open(sys.argv[1],"rb"); [h.update(c) for c in iter(lambda: f.read(1048576), b"")]; print(h.hexdigest())' "$1"
}

if [ "$BUILD_RUNTIME_BASE" -eq 1 ]; then
  TMP_CTX="$(mktemp -d)"
  trap 'rm -rf "$TMP_CTX"' EXIT
  cp "${REPO_ROOT}/docker/mediacenter/Dockerfile.runtime" "${TMP_CTX}/Dockerfile"
  mkdir -p "${TMP_CTX}/runtime-bundle"
  if [ -n "$RUNTIME_BUNDLE_DIR" ]; then
    cp -p "${RUNTIME_BUNDLE_DIR}"/* "${TMP_CTX}/runtime-bundle/"
  fi

  FLATTEN_SCRIPT='
set -eu
umask 077
if command -v getcfg >/dev/null 2>&1; then
  cs_dir="$(getcfg container-station Install_Path -f /etc/config/qpkg.conf 2>/dev/null || getcfg container-station Install_Path 2>/dev/null || true)"
  if [ -n "$cs_dir" ] && [ -d "$cs_dir/bin" ]; then
    export PATH="$cs_dir/bin:$PATH"
  fi
fi
runtime_tag="$1"
ytdlp_ver="$2"
ytdlp_sha="$3"
deno_ver="$4"
deno_sha="$5"
usenet_tools="$6"
work="$(mktemp -d)"
trap '\''rm -rf "$work"'\'' EXIT
tar -xzf - -C "$work"
raw_tag="${runtime_tag}-unflattened-$$"
DOCKER_BUILDKIT=1 docker build \
  --build-arg "YTDLP_VERSION=${ytdlp_ver}" \
  --build-arg "YTDLP_SHA256=${ytdlp_sha}" \
  --build-arg "DENO_VERSION=${deno_ver}" \
  --build-arg "DENO_SHA256=${deno_sha}" \
  --build-arg "MONARR_USENET_TOOLS=${usenet_tools}" \
  -t "$raw_tag" "$work"
cid="$(docker create "$raw_tag" /monarr)"
cleanup_raw() {
  docker rm -f "$cid" >/dev/null 2>&1 || true
  docker image rm -f "$raw_tag" >/dev/null 2>&1 || true
}
trap '\''cleanup_raw; rm -rf "$work"'\'' EXIT
# Single-layer flatten via docker export | docker import to eliminate multi-layer BuildKit
# COPY --from zeroing on ZFS zvols and guarantee len .RootFS.Layers == 1.
docker export "$cid" | docker import \
  --change "ENV MONARR_WHISPER_MODELS=/opt/monarr-models MIMALLOC_PURGE_DELAY=0 MIMALLOC_PURGE_DECOMMITS=1 MIMALLOC_ARENA_EAGER_COMMIT=0" \
  --change "EXPOSE 8787" \
  --change "STOPSIGNAL SIGTERM" \
  --change '\''ENTRYPOINT ["/monarr"]'\'' \
  --change '\''CMD ["serve"]'\'' \
  - "$runtime_tag" >/dev/null
cleanup_raw
test "$(docker image inspect "$runtime_tag" --format '\''{{len .RootFS.Layers}}'\'')" = "1"
runtime_id="$(docker image inspect "$runtime_tag" --format '\''{{.Id}}'\'')"
echo "RUNTIME_BASE_READY tag=${runtime_tag} id=${runtime_id} layers=1"
'
  if [ -n "$SSH_HOST" ]; then
    COPYFILE_DISABLE=1 tar -czf - -C "$TMP_CTX" Dockerfile runtime-bundle | \
      ssh -o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=10 "$SSH_HOST" \
        "sh -ec $(printf '%q' "$FLATTEN_SCRIPT") -- $(printf '%q ' "$RUNTIME_BASE" "$YTDLP_VERSION" "$YTDLP_SHA256" "$DENO_VERSION" "$DENO_SHA256" "$MONARR_USENET_TOOLS")"
  else
    COPYFILE_DISABLE=1 tar -czf - -C "$TMP_CTX" Dockerfile runtime-bundle | \
      sh -ec "$FLATTEN_SCRIPT" -- "$RUNTIME_BASE" "$YTDLP_VERSION" "$YTDLP_SHA256" "$DENO_VERSION" "$DENO_SHA256" "$MONARR_USENET_TOOLS"
  fi
  exit 0
fi

if [ -n "$BUNDLE_DIR" ]; then
  MANIFEST="${BUNDLE_DIR}/manifest.json"
  if [ ! -f "$MANIFEST" ]; then
    echo "ERROR: missing ${MANIFEST}; run scripts/release/build.sh first" >&2
    exit 1
  fi
  if [ -z "$VERSION" ]; then
    VERSION="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["git_sha"])' "$MANIFEST")"
  fi
  if [ -z "$BINARY_PATH" ]; then
    BIN_NAME="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["binary_name"])' "$MANIFEST")"
    BINARY_PATH="${BUNDLE_DIR}/${BIN_NAME}"
  fi
fi

if [ -z "$BINARY_PATH" ] || [ ! -f "$BINARY_PATH" ]; then
  echo "ERROR: --bundle-dir or existing --binary <path> is required" >&2
  exit 1
fi
if [ -z "$VERSION" ] || ! printf '%s\n' "$VERSION" | grep -Eq '^[A-Za-z0-9._-]{6,64}$'; then
  echo "ERROR: valid --version is required (got '${VERSION}')" >&2
  exit 1
fi

BIN_SHA="$(sha256_file "$BINARY_PATH")"
if [ -n "$BUNDLE_DIR" ] && [ -f "${BUNDLE_DIR}/manifest.json" ]; then
  EXPECTED_SHA="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["binary_sha256"])' "${BUNDLE_DIR}/manifest.json")"
  if [ "$BIN_SHA" != "$EXPECTED_SHA" ]; then
    echo "ERROR: binary SHA-256 ${BIN_SHA} != manifest SHA-256 ${EXPECTED_SHA}" >&2
    exit 1
  fi
fi

TMP_STAGE="$(mktemp -d)"
trap 'rm -rf "$TMP_STAGE"' EXIT
mkdir -m 0700 "${TMP_STAGE}/image"
install -m 0755 "$BINARY_PATH" "${TMP_STAGE}/image/monarr"
cat > "${TMP_STAGE}/image/Dockerfile" <<EOF
FROM ${RUNTIME_BASE}
COPY monarr /monarr
LABEL org.opencontainers.image.version="${VERSION}" monarr.binary.sha256="${BIN_SHA}"
EOF

DOCKERFILE_SHA="$(sha256_file "${TMP_STAGE}/image/Dockerfile")"
printf '%s  Dockerfile\n%s  monarr\n' "$DOCKERFILE_SHA" "$BIN_SHA" > "${TMP_STAGE}/image/inputs"
INPUTS_PIN="$(sha256_file "${TMP_STAGE}/image/inputs")"

REMOTE_STAGE_SCRIPT='
set -eu
umask 077
if command -v getcfg >/dev/null 2>&1; then
  cs_dir="$(getcfg container-station Install_Path -f /etc/config/qpkg.conf 2>/dev/null || getcfg container-station Install_Path 2>/dev/null || true)"
  if [ -n "$cs_dir" ] && [ -d "$cs_dir/bin" ]; then
    export PATH="$cs_dir/bin:$PATH"
  fi
fi
deploy_root="$1"
version="$2"
bin_sha="$3"
inputs_pin="$4"
runtime_base="$5"
min_free_mb="$6"

if [ -n "$deploy_root" ] && [ -d "$deploy_root" ]; then
  cd "$deploy_root"
  test ! -L .
  test ! -e .deploy.lock
  mkdir -p -m 0700 backups
  stage_dir="${deploy_root}/backups/staged-image-${version}"
else
  stage_dir="$(mktemp -d)"
fi

if [ -e "$stage_dir" ]; then
  rm -rf "$stage_dir"
fi
mkdir -m 0700 "$stage_dir"
tar -xzf - -C "$stage_dir"
cd "$stage_dir"

test "$(sha256sum inputs | cut -c1-64)" = "$inputs_pin"
sha256sum -c inputs >/dev/null
test "$(sha256sum monarr | cut -c1-64)" = "$bin_sha"

docker_root="$(docker info --format '\''{{.DockerRootDir}}'\'' 2>/dev/null || printf '\''/var/lib/docker'\'')"
avail_before="$(df -Pm "$docker_root" | awk '\''NR==2 {print $4}'\'')"
test "$avail_before" -ge "$min_free_mb"

runtime_id="$(docker image inspect "$runtime_base" --format '\''{{.Id}}'\'')"
runtime_layers="$(docker image inspect "$runtime_base" --format '\''{{len .RootFS.Layers}}'\'')"
if [ "$runtime_layers" != "1" ]; then
  echo "ERROR: runtime base ${runtime_base} (${runtime_id}) must have 1 flattened layer; found ${runtime_layers}" >&2
  exit 1
fi

tag="monarr:prepared-${version}"
if docker image inspect "$tag" >/dev/null 2>&1; then
  existing_sha="$(docker image inspect "$tag" --format '\''{{index .Config.Labels "monarr.binary.sha256"}}'\'' || true)"
  if [ "$existing_sha" != "$bin_sha" ]; then
    echo "ERROR: candidate tag ${tag} already exists with different binary SHA-256 (${existing_sha})" >&2
    exit 1
  fi
else
  DOCKER_BUILDKIT=1 docker build --pull=false --network=none -t "$tag" . >/dev/null
fi

image_id="$(docker image inspect "$tag" --format '\''{{.Id}}'\'')"
test "$(docker image inspect "$image_id" --format '\''{{index .Config.Labels "org.opencontainers.image.version"}} {{index .Config.Labels "monarr.binary.sha256"}}'\'')" = "${version} ${bin_sha}"
test "$(docker image inspect "$image_id" --format '\''{{len .RootFS.Layers}}'\'')" = "2"
test "$(docker image inspect "$image_id" --format '\''{{range .RootFS.Layers}}{{println .}}{{end}}'\'' | sed '\''/^$/d'\'' | sed '\''$d'\'')" = "$(docker image inspect "$runtime_id" --format '\''{{range .RootFS.Layers}}{{println .}}{{end}}'\'' | sed '\''/^$/d'\'')"

# Airgapped verification inside the staged image: prevents ZFS/BuildKit silent zeroing
# and proves /monarr + out-of-process tools execute cleanly without network or privileges.
actual_bin_sha="$(docker run --rm --network none --pull=never --read-only --cap-drop ALL --security-opt no-new-privileges --entrypoint /usr/bin/sha256sum "$image_id" /monarr | cut -c1-64)"
test "$actual_bin_sha" = "$bin_sha"

docker run --rm --network none --pull=never --read-only --cap-drop ALL --security-opt no-new-privileges --tmpfs /tmp:rw,exec,size=192m --entrypoint /bin/sh "$image_id" -ec '\''
  command -v ffmpeg >/dev/null
  command -v ffprobe >/dev/null
  if [ -n "${MONARR_WHISPER_MODELS:-}" ] && [ -f "${MONARR_WHISPER_MODELS}/SHA256SUMS" ]; then
    cd "$MONARR_WHISPER_MODELS"
    sed "s|  whisper-cli$|  /usr/local/bin/whisper-cli|;s|  yt-dlp$|  /usr/local/bin/yt-dlp|;s|  deno$|  /usr/local/bin/deno|" SHA256SUMS | sha256sum -c - >/dev/null
  fi
  if command -v yt-dlp >/dev/null 2>&1; then yt-dlp --version >/dev/null; fi
  if command -v deno >/dev/null 2>&1; then deno --version >/dev/null; fi
  if command -v whisper-cli >/dev/null 2>&1; then whisper-cli --help >/dev/null 2>&1; fi
  /monarr --version >/dev/null
'\''

avail_after="$(df -Pm "$docker_root" | awk '\''NR==2 {print $4}'\'')"
test "$avail_after" -ge "$min_free_mb"
printf '\''%s\n'\'' "$image_id" > "${stage_dir}/image-id"
echo "STAGED_IMAGE_OK tag=${tag} image=${image_id} sha256=${bin_sha} avail_mb=${avail_after}"
'

if [ -n "$SSH_HOST" ]; then
  STAGE_OUT="$(
    COPYFILE_DISABLE=1 tar -czf - -C "${TMP_STAGE}/image" Dockerfile monarr inputs | \
      ssh -o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=10 "$SSH_HOST" \
        "sh -ec $(printf '%q' "$REMOTE_STAGE_SCRIPT") -- $(printf '%q ' "$DEPLOY_ROOT" "$VERSION" "$BIN_SHA" "$INPUTS_PIN" "$RUNTIME_BASE" "$MIN_FREE_MB")"
  )"
else
  STAGE_OUT="$(
    COPYFILE_DISABLE=1 tar -czf - -C "${TMP_STAGE}/image" Dockerfile monarr inputs | \
      sh -ec "$REMOTE_STAGE_SCRIPT" -- "" "$VERSION" "$BIN_SHA" "$INPUTS_PIN" "$RUNTIME_BASE" "$MIN_FREE_MB"
  )"
fi

printf '%s\n' "$STAGE_OUT"
if [ -n "$BUNDLE_DIR" ] && [ -d "$BUNDLE_DIR" ]; then
  IMAGE_ID="$(printf '%s\n' "$STAGE_OUT" | awk '/^STAGED_IMAGE_OK / {for (i=1;i<=NF;i++) if ($i ~ /^image=/) {sub(/^image=/,"",$i); print $i}}')"
  if [ -n "$IMAGE_ID" ]; then
    printf '%s\n' "$IMAGE_ID" > "${BUNDLE_DIR}/image-id"
  fi
fi
