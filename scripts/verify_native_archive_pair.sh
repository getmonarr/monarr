#!/bin/sh
set -eu
umask 077

die() {
    printf 'verify_native_archive_pair: %s\n' "$1" >&2
    exit 1
}

if [ "$#" -lt 3 ] || [ "$#" -gt 4 ]; then
    die "usage: $0 <abs-docker-cli> <exact-image-id-or-digest> <abs-private-synthetic-tar> [qbit-archive|native-protected]"
fi

docker_bin=$1
image=$2
tar_path=$3
mode="native-archive"
if [ "$#" -eq 4 ]; then
    case "$4" in
        qbit-archive) mode="qbit-archive" ;;
        native-protected) mode="native-protected" ;;
        *) die "unsupported mode: $4 (expected qbit-archive or native-protected)" ;;
    esac
fi

case "$docker_bin" in
    /*) ;;
    *) die "docker CLI path must be absolute" ;;
esac
[ -f "$docker_bin" ] && [ -x "$docker_bin" ] || die "docker CLI is not an executable file: $docker_bin"

case "${DOCKER_HOST:-}" in
    ""|unix://*) ;;
    *) die "remote DOCKER_HOST is not permitted" ;;
esac

case "$image" in
    -*)
        die "image must not start with '-'"
        ;;
    sha256:*)
        image_hex=${image#sha256:}
        ;;
    *@sha256:*)
        image_hex=${image##*@sha256:}
        ;;
    *)
        die "image must be an exact sha256 id or @sha256 digest"
        ;;
esac
[ "${#image_hex}" -eq 64 ] || die "image sha256 digest must be 64 hex characters"
case "$image_hex" in
    *[!0-9a-f]*) die "image sha256 digest must be lowercase hex" ;;
esac

case "$tar_path" in
    /*) ;;
    *) die "synthetic tar path must be absolute" ;;
esac
[ -e "$tar_path" ] || die "synthetic tar does not exist: $tar_path"
[ ! -L "$tar_path" ] || die "synthetic tar must not be a symlink"
[ -f "$tar_path" ] || die "synthetic tar must be a regular file"
[ -r "$tar_path" ] || die "synthetic tar is not readable"
[ -s "$tar_path" ] || die "synthetic tar is empty"

my_uid=$(id -u)
tar_meta=$(stat -c '%u:%a' -- "$tar_path" 2>/dev/null) || die "failed to stat synthetic tar"
tar_uid=${tar_meta%%:*}
tar_mode=${tar_meta#*:}
[ "$tar_uid" = "$my_uid" ] || die "synthetic tar must be owned by current user"
case "$tar_mode" in
    ?00) ;;
    *) die "synthetic tar must have private permissions (no group/other bits)" ;;
esac

"$docker_bin" image inspect -- "$image" >/dev/null 2>&1 || die "exact image not present locally: $image"

tar_list=$(tar -tf "$tar_path" 2>/dev/null) || die "failed to list synthetic tar"
has_monarr=0
monarr_member=""
has_python=0
has_verifier=0
has_torrent_archive=0
has_protected=0
old_ifs=$IFS
IFS='
'
for member in $tar_list; do
    case "$member" in
        /*|..|../*|*/..|*/../*)
            IFS=$old_ifs
            die "synthetic tar contains unsafe path: $member"
            ;;
        monarr)
            has_monarr=1
            monarr_member="monarr"
            ;;
        ./monarr)
            has_monarr=1
            monarr_member="./monarr"
            ;;
        python.tgz|./python.tgz)
            has_python=1
            ;;
        verify_first_library.py|./verify_first_library.py)
            has_verifier=1
            ;;
        first_library_torrent_archive.py|./first_library_torrent_archive.py)
            has_torrent_archive=1
            ;;
        first_library_protected.py|./first_library_protected.py)
            has_protected=1
            ;;
    esac
done
IFS=$old_ifs

[ "$has_monarr" -eq 1 ] || die "synthetic tar missing monarr"
[ "$has_python" -eq 1 ] || die "synthetic tar missing python.tgz"
[ "$has_verifier" -eq 1 ] || die "synthetic tar missing verify_first_library.py"
if [ "$mode" = "qbit-archive" ]; then
    [ "$has_torrent_archive" -eq 1 ] || die "synthetic tar missing first_library_torrent_archive.py"
fi
if [ "$mode" = "native-protected" ]; then
    [ "$has_protected" -eq 1 ] || die "synthetic tar missing first_library_protected.py"
fi

tmp_dir=""
vol_name=""
vol_created=0
worker_cidfile=""
daemon_cidfile=""
worker_pid=""
cleaned_up=0

read_cid() {
    cid_file=$1
    if [ -n "$cid_file" ] && [ -s "$cid_file" ]; then
        cid=$(tr -d ' \t\r\n' < "$cid_file" 2>/dev/null || true)
        if [ "${#cid}" -eq 64 ]; then
            case "$cid" in
                *[!0-9a-f]*) ;;
                *) printf '%s\n' "$cid" ;;
            esac
        fi
    fi
}

remove_owned_file() {
    target=$1
    if [ ! -e "$target" ] && [ ! -L "$target" ]; then
        return 0
    fi
    if [ -L "$target" ] || [ ! -f "$target" ]; then
        printf 'verify_native_archive_pair: unexpected non-regular entry in temp dir: %s\n' "$target" >&2
        return 1
    fi
    if command -v unlink >/dev/null 2>&1; then
        unlink "$target"
    else
        rm -- "$target"
    fi
}

cleanup() {
    set +e
    if [ "$cleaned_up" -eq 1 ]; then
        return 0
    fi
    cleaned_up=1
    cleanup_rc=0

    daemon_cid=$(read_cid "$daemon_cidfile")
    worker_cid=$(read_cid "$worker_cidfile")

    if [ -n "$daemon_cid" ]; then
        "$docker_bin" kill "$daemon_cid" >/dev/null 2>&1 || true
    fi
    if [ -n "$worker_cid" ]; then
        "$docker_bin" stop -t 2 "$worker_cid" >/dev/null 2>&1 || \
            "$docker_bin" kill "$worker_cid" >/dev/null 2>&1 || true
    fi

    if [ -n "$worker_pid" ]; then
        wait "$worker_pid" >/dev/null 2>&1 || true
    fi

    if [ -n "$daemon_cid" ]; then
        "$docker_bin" rm -f "$daemon_cid" >/dev/null 2>&1 || true
    fi
    if [ -n "$worker_cid" ]; then
        "$docker_bin" rm -f "$worker_cid" >/dev/null 2>&1 || true
    fi

    if [ "$vol_created" -eq 1 ] && [ -n "$vol_name" ]; then
        if ! "$docker_bin" volume rm "$vol_name" >/dev/null 2>&1; then
            printf 'verify_native_archive_pair: failed to remove volume %s\n' "$vol_name" >&2
            cleanup_rc=1
        fi
    fi

    if [ -n "$tmp_dir" ]; then
        if [ -L "$tmp_dir" ] || [ ! -d "$tmp_dir" ]; then
            if [ -e "$tmp_dir" ] || [ -L "$tmp_dir" ]; then
                printf 'verify_native_archive_pair: unexpected temp dir type: %s\n' "$tmp_dir" >&2
                cleanup_rc=1
            fi
        else
            for owned_name in worker.tar monarr worker.cid daemon.cid; do
                if ! remove_owned_file "$tmp_dir/$owned_name"; then
                    cleanup_rc=1
                fi
            done
            for entry in "$tmp_dir"/* "$tmp_dir"/.[!.]* "$tmp_dir"/..?*; do
                if [ -e "$entry" ] || [ -L "$entry" ]; then
                    printf 'verify_native_archive_pair: unexpected entry in temp dir: %s\n' "$entry" >&2
                    cleanup_rc=1
                fi
            done
            if ! rmdir -- "$tmp_dir" 2>/dev/null; then
                printf 'verify_native_archive_pair: failed to remove temp dir: %s\n' "$tmp_dir" >&2
                cleanup_rc=1
            fi
        fi
    fi
    return "$cleanup_rc"
}

trap 'cleanup; exit 130' INT
trap 'cleanup; exit 143' TERM
trap 'cleanup; exit 129' HUP
trap 'cleanup' EXIT

tmp_base=${TMPDIR:-/tmp}
case "$tmp_base" in
    /) tmp_template="/monarr-na.XXXXXX" ;;
    *) tmp_template="${tmp_base%/}/monarr-na.XXXXXX" ;;
esac
tmp_dir=$(mktemp -d "$tmp_template") || die "failed to create private temp directory"
chmod 0700 "$tmp_dir"

tar -xf "$tar_path" -C "$tmp_dir" -- "$monarr_member" || die "failed to extract monarr from synthetic tar"
[ -f "$tmp_dir/monarr" ] && [ ! -L "$tmp_dir/monarr" ] && [ -x "$tmp_dir/monarr" ] || \
    die "extracted monarr is not an executable regular file"

tar -C "$tmp_dir" -cf "$tmp_dir/worker.tar" monarr || die "failed to archive monarr for worker"

rand_hex=$(head -c 16 /dev/urandom | sha256sum | cut -c1-24)
[ "${#rand_hex}" -eq 24 ] || die "failed to generate random volume suffix"
case "$rand_hex" in
    *[!0-9a-f]*) die "failed to generate lowercase hex random volume suffix" ;;
esac
vol_name="monarr-na-$$-${rand_hex}"

"$docker_bin" volume create \
    --driver local \
    --opt type=tmpfs \
    --opt device=tmpfs \
    --opt o=size=128m,uid=1000,gid=1000,mode=0700 \
    "$vol_name" >/dev/null || die "failed to create disposable tmpfs volume"
vol_created=1

worker_cidfile="$tmp_dir/worker.cid"
daemon_cidfile="$tmp_dir/daemon.cid"

"$docker_bin" run \
    --rm \
    --pull=never \
    --cidfile "$worker_cidfile" \
    -i \
    --network=none \
    --read-only \
    --cap-drop=ALL \
    --security-opt=no-new-privileges \
    --pids-limit=128 \
    --memory=1024m \
    --memory-swap=1024m \
    --ulimit core=0 \
    --log-driver=none \
    --cpus=2 \
    --user=1000:1000 \
    --tmpfs /work:exec,rw,mode=0700,uid=1000,gid=1000,nosuid,nodev,size=512m \
    --tmpfs /tmp:rw,mode=0700,uid=1000,gid=1000,nosuid,nodev,noexec,size=128m \
    --tmpfs /config:rw,mode=0700,uid=1000,gid=1000,nosuid,nodev,noexec,size=128m \
    --mount "type=volume,source=${vol_name},target=/jobs,volume-nocopy" \
    --workdir=/work \
    -e HOME=/work \
    -e TOKIO_WORKER_THREADS=2 \
    --entrypoint /bin/sh \
    "$image" \
    -ec 'umask 077; tar -xf -; exec ./monarr usenet-worker' \
    < "$tmp_dir/worker.tar" &
worker_pid=$!

wait_count=0
while [ "$wait_count" -lt 50 ]; do
    if [ -s "$worker_cidfile" ]; then
        break
    fi
    if ! kill -0 "$worker_pid" 2>/dev/null; then
        wait "$worker_pid" || true
        die "worker container exited before registering cidfile"
    fi
    sleep 0.1
    wait_count=$((wait_count + 1))
done
[ -s "$worker_cidfile" ] || die "worker container did not write cidfile in time"

case "$mode" in
    native-archive)
        daemon_cmd='umask 077; tar -xf -; tar -xzf python.tgz; ln -s /work/usr/local/bin/python3.12 /work/python3; export PATH=/work:$PATH LD_LIBRARY_PATH=/work/usr/local/lib:/work/usr/lib; exec python3 -Bu /work/verify_first_library.py --native --native-archive'
        ;;
    native-protected)
        daemon_cmd='umask 077; tar -xf -; tar -xzf python.tgz; ln -s /work/usr/local/bin/python3.12 /work/python3; export PATH=/work:$PATH LD_LIBRARY_PATH=/work/usr/local/lib:/work/usr/lib; exec python3 -Bu /work/verify_first_library.py --native --native-archive --protected'
        ;;
    qbit-archive)
        daemon_cmd='umask 077; command -v qbittorrent-nox >/dev/null 2>&1 || { printf "verify_native_archive_pair: missing qbittorrent-nox\n" >&2; exit 1; }; tar -xf -; tar -xzf python.tgz; ln -s /work/usr/local/bin/python3.12 /work/python3; export PATH=/work:$PATH LD_LIBRARY_PATH=/work/usr/local/lib:/work/usr/lib; exec python3 -Bu /work/verify_first_library.py --torrent-archive'
        ;;
    *)
        die "unsupported mode: $mode"
        ;;
esac

daemon_rc=0
"$docker_bin" run \
    --rm \
    --pull=never \
    --cidfile "$daemon_cidfile" \
    -i \
    --network=none \
    --read-only \
    --cap-drop=ALL \
    --security-opt=no-new-privileges \
    --pids-limit=128 \
    --memory=1024m \
    --memory-swap=1024m \
    --ulimit core=0 \
    --log-driver=none \
    --cpus=2 \
    --user=1000:1000 \
    --tmpfs /work:exec,rw,mode=0700,uid=1000,gid=1000,nosuid,nodev,size=512m \
    --tmpfs /tmp:rw,mode=0700,uid=1000,gid=1000,nosuid,nodev,noexec,size=128m \
    --tmpfs /config:rw,mode=0700,uid=1000,gid=1000,nosuid,nodev,noexec,size=128m \
    --tmpfs /jobs:rw,mode=0700,uid=1000,gid=1000,nosuid,nodev,noexec,size=320m \
    --mount "type=volume,source=${vol_name},target=/scratch,volume-nocopy" \
    --workdir=/work \
    -e HOME=/work \
    -e TOKIO_WORKER_THREADS=2 \
    --entrypoint /bin/sh \
    "$image" \
    -ec "$daemon_cmd" \
    < "$tar_path" || daemon_rc=$?

cleanup_rc=0
cleanup || cleanup_rc=$?
if [ "$daemon_rc" -ne 0 ]; then
    exit "$daemon_rc"
fi
exit "$cleanup_rc"
