#!/bin/sh
# Runs only in the throwaway lab working directory, with a clean environment.
set -eu
umask 077
case "$PWD" in /dev/shm/myc-test.????????|/config/myc-test.????????) ;; *) exit 2 ;; esac
export HOME=$PWD TMPDIR=$PWD TOKIO_WORKER_THREADS=2
bin="/tmp/${PWD##*/}/bin"
test -f "$bin/checksums"
store="$PWD/store/s"
myc="$PWD/portal/m"
bt="$PWD/bt/b"
st() { "$bin/monarr-storaged" --socket "$store" "$@"; }
client() { "$bin/myceliumd" --socket "$myc" "$@"; }
fresh_client() { "$bin/myceliumd" --socket "$PWD/fresh/m" "$@"; }
award() { "$bin/myceliumd" --socket "$PWD/award-lab/socket" rewards "$@"; }
encode_doc() { base64 "$1" | tr -d '\n'; echo; }
receive_doc() {
  test ! -e "$1"
  printf '%s' "$2" | base64 -d >"$1"
  test -s "$1"
}
jobs() { "$bin/monarrbt" --socket "$bt" "$@"; }
mon() { "$bin/monarr" --config "$PWD/config.toml" ecosystem "$@"; }
field() { sed -n 's/.*"'"$1"'":[[:space:]]*"\([^"]*\)".*/\1/p'; }
start() {
  name=$1
  shift
  setsid "$@" >"$name.log" 2>&1 </dev/null &
  echo "$!" >"$name.pid"
}
stop() {
  test -s "$1.pid" || return 0
  pid=$(cat "$1.pid")
  case "$pid" in *[!0-9]*|'') exit 3;; esac
  test "$(readlink "/proc/$pid/cwd" || :)" = "$PWD" || return 0
  kill "-${2:-TERM}" "$pid" || return 0
  i=0
  while test "$(readlink "/proc/$pid/cwd" || :)" = "$PWD"; do
    i=$((i+1)); test "$i" -lt 100 || return 1
    sleep .1
  done
}
waitfor() {
  name=$1
  shift
  i=0
  until "$@" >/dev/null 2>&1; do
    i=$((i+1))
    if test "$i" -ge 120; then
      echo "Failed to start $name" >&2
      tail -c 400 "$name.log" >&2
      exit 1
    fi
    sleep .1
  done
}
wait_peers() {
  n=0
  while :; do
    kill -0 "$(cat tracker.pid)"
    if grep -q '"event":"rejected"' tracker.log; then return 5; fi
    seen=$(grep -c "\"event\":\"$1\"" tracker.log || :)
    test "$seen" -eq "$2" && return 0
    test "$seen" -lt "$2" || return 5
    n=$((n+1)); test "$n" -lt "${3:-100}" || return 5
    sleep "${4:-.1}"
  done
}
wait_announces() {
  # A tracker row precedes processing of the reply. Wait for every active
  # session to acknowledge its first refresh and return that exact snapshot.
  n=0
  while :; do
    snapshot=$(jobs status) || return 5
    if printf '%s\n' "$snapshot" | awk -v expected="$1" '
        { ready += gsub(/"announces":2[,}]/, "&"); total += gsub(/"announces":/, "&") }
        END { exit !(ready == expected && total == expected) }'; then
      printf '%s\n' "$snapshot"
      return 0
    fi
    n=$((n+1)); test "$n" -lt 100 || return 5
    sleep .1
  done
}
watch_marker() {
  # BusyBox inotifyd queues the marker on the same descriptor, after any
  # earlier payload events. The marker directory is outside the pool.
  n=0
  until test -s "$1.log" && grep -Eq "^w[[:space:]]+metadata/$1[[:space:]]+$2[[:space:]]*$" "$1.log"; do
    kill -0 "$(cat "$1.pid")"
    n=$((n+1)); test "$n" -lt 50 || return 7
    printf 'probe\n' >"metadata/$1/$2"
    sleep .1
  done
  kill -0 "$(cat "$1.pid")"
}
watch_start() {
  watcher=$1
  shift
  mkdir "metadata/$watcher"
  # Register the marker last so its first close proves the watches are armed.
  start "$watcher" inotifyd - "$@" "metadata/$watcher:w"
  watch_marker "$watcher" ready
}
watch_events() {
  awk -v dir="metadata/$1" '
    $1 == "w" && $2 == dir && NF == 3 && $3 ~ /^(ready|snapshot|end)$/ { next }
    { print }' "$1.log"
}
broker() {
  start storage "$bin/monarr-storaged" --state "$PWD/store" --socket "$store" --root "$PWD/pool" "$@"
  waitfor storage st status
}
portal() {
  start portal "$bin/myceliumd" serve --profile "$PWD/portal" --socket "$myc" --storage-socket "$store" \
      --tls-identity "$PWD/tls" --tls-peer-cert "$PWD/peer.der" --isolated-pair "$@"
  waitfor portal client status
}
fresh_portal() {
  start fresh "$bin/myceliumd" serve --profile "$PWD/fresh" --socket "$PWD/fresh/m" --storage-socket "$store" \
      --tls-identity "$PWD/fresh-tls" --tls-peer-cert "$PWD/fresh-peer.der" --isolated-pair "$@"
  waitfor fresh fresh_client status
  test "$(client status | field profile_id)" != "$(fresh_client status | field profile_id)"
  fresh_client status
}
case "$1" in
  init)
    mkdir store pool pool/library portal bt household metadata
    "$bin/myceliumd" tls-init --identity "$PWD/tls"
    base64 tls/cert.der | tr -d '\n'
    echo
    ;;
  send)
    test ! -e pool/test
    dd if=/dev/urandom of=pool/test bs=16384 count=64 2>/dev/null
    broker
    portal --tls-listen "[$2]:0"
    client status
    object=$(st adopt source:one "$PWD/pool/test" | field object_id)
    printf '%s\n' "$object" >source.object
    binding=$(client bind --object-id "$object" --sha256 "$(sha256sum pool/test | cut -d' ' -f1)" | field id)
    client grant --id "$binding" --ttl-seconds 1800
    ;;
  receive)
    echo "$2" > peer.addr
    broker --allow-writes
    portal --tls-peer "$2"
    client status
    profile=$(client status | field profile_id)
    cat >config.toml <<EOF
[general]
data_dir = "$PWD/household"
db_path = "$PWD/household/monarr.db"
log_level = "warn"
[modules]
web = false
mcp = false
swarm = false
bt_native = false
bt_external = false
media_tv = false
media_movies = false
guardian = false
crossseed = false
mediaserver = false
plex = false
horizon = false
[storage]
download_roots = []
media_roots = []
EOF
    export MONARR_STORAGE_SOCKET="$store" MONARR_MYCELIUM_SOCKET="$myc" MONARR_BT_SOCKET="$bt"
    export MONARR_ECOSYSTEM_LIBRARY="$PWD/pool/library" MONARR_MYCELIUM_PROFILE_ID="$profile"
    export MONARR_MYCELIUM_ISOLATED_PAIR=1 MONARR_MYCELIUM_TLS_PEER_SHA256="$(sha256sum peer.der|cut -d' ' -f1)"
    start monarr "$bin/monarr" --config "$PWD/config.toml" serve
    waitfor monarr mon status
    mon status
    watch_start watch pool:nmyd pool/library:nmyd
    mon receive "$3" --sha256 "$4"
    mon receive "$3" --sha256 "$4" --max-blocks 60 --execute
    stop portal KILL
    stop storage KILL
    find pool -type f ! -name '.monarr-storage-pool' -exec stat -c '%d:%i:%s' {} \;
    ;;
  resume)
    broker --allow-writes
    portal --tls-peer "$(cat peer.addr)"
    client status
    mon receive "$2" --sha256 "$3" --execute >completed
    cat completed
    mon receive "$2" --sha256 "$3" --execute
    id=$(field id <completed)
    mon import "$id" --name lab.mkv --title "Test episode" --kind tv --execute
    st status
    find pool -type f ! -name '.monarr-storage-pool' -exec stat -c '%d:%i:%s' {} \;
    sha256sum pool/library/lab.mkv
    watch_marker watch snapshot
    watch_events watch
    ;;
  fresh-init)
    mkdir fresh
    "$bin/myceliumd" tls-init --identity "$PWD/fresh-tls"
    base64 fresh-tls/cert.der | tr -d '\n'
    echo
    ;;
  fresh-send)
    fresh_portal --tls-listen "[$2]:0"
    id=$(fresh_client bind --object-id "$(cat source.object)" --sha256 "$3" | field id)
    fresh_client grant --id "$id" --ttl-seconds 900
    ;;
  track)
    start tracker "$bin/lab_tracker" "$PWD/pool/library/lab.mkv" "$PWD/metadata" --outage-check
    waitfor tracker grep -q '^{"[ab]":.*}$' tracker.log
    a=$(head -n 1 tracker.log | field a)
    b=$(head -n 1 tracker.log | field b)
    test -n "$a" && test -n "$b" || exit 5
    start bt "$bin/monarrbt" serve --storage "$store" --socket "$bt" --state "$PWD/bt" --mycelium "$myc" \
      --allow-loopback-fixtures --allow-tracker "$a" --allow-tracker "$b"
    waitfor bt jobs status
    jobs add A "$PWD/metadata/A.torrent" "$PWD/pool/library/lab.mkv"
    jobs add-objects B "$PWD/metadata/B.torrent" "$(field object_id <completed)"
    jobs seed A --tracker "$a" --listen 127.0.0.1:0
    jobs seed B --tracker "$b" --listen 127.0.0.1:0 --resume-on-restart
    mon status
    wait_peers verified 2
    # A new profile has no receipt. Exercise lookup by content while both
    # private tracker connections hold their original descriptors.
    watch_start writes pool/library/lab.mkv:cw
    fresh_portal --tls-peer "$2"
    fresh_client receive --id "$3" --sha256 "$4"
    stop storage KILL
    if st status >/dev/null 2>&1; then exit 6; fi
    : >metadata/broker_down
    wait_peers broker_down 2
    jobs piece A 0
    jobs piece B 0
    broker --allow-writes
    : >metadata/broker_recovered
    wait_peers broker_recovered 2
    jobs piece A 0
    jobs piece B 0
    # Observe both tracker-side counters after the full 60-second interval.
    wait_peers periodic 2 90 1
    wait_announces 2 >/dev/null
    jobs unseed A
    wait_peers stopped 1
    stop bt KILL
    start bt "$bin/monarrbt" serve --storage "$store" --socket "$bt" --state "$PWD/bt" --mycelium "$myc" \
      --allow-loopback-fixtures --allow-tracker "$a" --allow-tracker "$b" --resume-seeding
    waitfor bt jobs status
    wait_peers verified 3
    wait_peers periodic 3 90 1
    wait_announces 1
    jobs unseed B
    jobs status
    wait_peers stopped 2
    watch_marker writes end
    stop writes
    watch_events writes >metadata/writes.events
    test ! -s metadata/writes.events
    cat tracker.log
    watch_marker watch end
    stop watch
    watch_events watch
    st status
    find pool -type f ! -name '.monarr-storage-pool' -exec stat -c '%d:%i:%s' {} \;
    ;;
  preview-grants)
    mon receive "$2" --sha256 "$4"
    fresh_client season --file "$3:$4"
    client status
    fresh_client status
    ;;
  revoke)
    client revoke --id "$2"
    fresh_client revoke --id "$3"
    ;;
  denied)
    # The CLI prints a structured denial even on a nonzero exit. The
    # controller must see peer_refused for BOTH live, pinned routes.
    if client season --file "$2:$4"; then exit 1; fi
    if fresh_client season --file "$3:$4"; then exit 1; fi
    if mon receive "$2" --sha256 "$4" >/dev/null 2>&1; then exit 1; fi
    client status
    fresh_client status
    mon status
    st status
    sha256sum pool/library/lab.mkv
    ;;
  lab-settler)
    mkdir award-lab
    MYCELIUM_SYNTHETIC_LAB=1 "$bin/suite" --ignored --exact rewards::tests::coordinator::lab::lab_settler >settler.log || {
      grep 'panicked at' settler.log >&2
      exit 1
    }
    grep -q '1 passed' settler.log
    cat award-lab/public
    ;;
  lab-review)
    mkdir award-lab
    start review env MYCELIUM_SYNTHETIC_LAB=1 LAB_SETTLER_PUBLIC="$2" \
      "$bin/suite" --ignored --exact rewards::tests::coordinator::lab::lab_recipient
    waitfor review test -s award-lab/ready
    encode_doc award-lab/reward-trust.json
    encode_doc award-lab/rewards-policy.json
    encode_doc award-lab/review.json
    ;;
  lab-allocate)
    auth="$PWD/award-lab"
    receive_doc "$auth/reward-trust.json" "$4"
    receive_doc "$auth/rewards-policy.json" "$5"
    receive_doc "$auth/review-$2.json" "$6"
    "$bin/myceliumd" init-reward-ledger --authority "$auth" --execute
    "$bin/myceliumd" allocate-reward --authority "$auth" --id "$2"
    "$bin/myceliumd" allocate-reward --authority "$auth" --id "$2" --execute
    "$bin/myceliumd" allocate-reward --authority "$auth" --id "$2" --execute
    "$bin/myceliumd" reward-statement --authority "$auth" --date "$3"
    encode_doc "$auth/reward-$2.json"
    ;;
  lab-post)
    test "$(cat award-lab/ready)" = "$2"
    receive_doc award-lab/claim.json "$3"
    : >award-lab/arrived
    award settle --id "$2"
    award settle --id "$2" --post
    award settle --id "$2" --post
    award acknowledge --id "$2"
    waitfor review test -s award-lab/complete
    waitfor review grep -q '1 passed' review.log
    encode_doc award-lab/ack.json
    ;;
  lab-reconcile)
    auth="$PWD/award-lab"
    receive_doc "$auth/ack-$2.json" "$4"
    "$bin/myceliumd" reconcile-reward --authority "$auth" --id "$2"
    "$bin/myceliumd" reconcile-reward --authority "$auth" --id "$2" --execute
    "$bin/myceliumd" reconcile-reward --authority "$auth" --id "$2" --execute
    "$bin/myceliumd" reward-statement --authority "$auth" --date "$3"
    ;;
  renewal-member-key)
    MYCELIUM_SYNTHETIC_LAB=1 "$bin/lib_suite" --ignored --exact live::tests::lab::member_key >renew-key.log
    cat lab-member.pub
    ;;
  renewal-authority)
    MYCELIUM_SYNTHETIC_LAB=1 LAB_ADDR="$2" LAB_PUBLIC="$3" "$bin/lib_suite" \
      --ignored --exact live::tests::lab::authority >renew-authority.log
    test -s bootstrap.json
    start renew "$bin/mycelium-renewald" --credentials "$PWD/issuer" --listen "[$2]:0"
    waitfor renew grep -q '^ready ' renew.log
    sed -n 's/^ready //p' renew.log
    ;;
  renewal-client)
    MYCELIUM_SYNTHETIC_LAB=1 LAB_RELAY="$2" "$bin/lib_suite" --ignored --exact \
      live::tests::lab::member_renew >renew-member.log || {
        grep -E 'panicked at|left: "(issuer_unavailable|source_invalid|activation_held|bundle_rejected|pending_changed|storage_unavailable)"' renew-member.log | cut -c1-130 >&2
        exit 1
      }
    cat membership-result.json
    ;;
  renewal-applied)
    # Receiver-side evidence. The relay can reserve before finishing its response.
    n=0
    until grep -qx '1' renewal-v0.ready 2>/dev/null; do
      n=$((n+1)); test "$n" -lt 240 || exit 6
      sleep .1
    done
    ;;
  renewal-rotate)
    test "$(grep -o '[-0-9a-f]\{36\}' issuer/nonces.json | wc -l)" -eq 1
    mv issuer/next.json issuer/bundle.json
    ;;
  renewal-close)
    stop renew
    test -s issuer/nonces.json
    grep -o '[-0-9a-f]\{36\}' issuer/nonces.json | wc -l
    ;;
  suite)
    "$bin/suite" --test-threads=1
    ;;
  legacy)
    if test "${PWD%/*}" = /config; then
      test "$(stat -c %d .)" != "$(stat -c %d /dev/shm)"
      test -w /dev/shm
    fi
    "$bin/lib_suite" --test-threads=1 'ingest::tests::' 'assembly::tests::' 'capmail_bridge::access::tests::' 'pos_proof::tests::' \
      'live::tests::' 'control::renewal::tests::' 'peer_transport::membership::tests::' 'capmail_bridge::tests::'
    ;;
  close)
    for service in renew monarr bt tracker fresh portal storage watch writes review; do stop "$service"; done
    ;;
  *) exit 2 ;;
esac
