#!/bin/sh
# Run on the Docker host under an administrator's account. Capture the public
# IMAPS certificate only from inside the trusted mail container. This script
# performs no mailbox authentication and never looks at account credentials.
#
#   sh scripts/provision_mail_route.sh <container> <mail-dns-name> --check
#   sh scripts/provision_mail_route.sh <container> <mail-dns-name> /private/routes/mail.json
#
# Mount the dedicated routes directory read-only into Monarr and set
# MONARR_MAIL_ROUTE_FILE to the mounted JSON file. Repeat provisioning when
# the mail server rotates its self-signed certificate or changes address.
set -eu
umask 077

fail() { echo "Private mail route: $*" >&2; exit 1; }
[ "$#" -eq 3 ] || fail "expected container, DNS name, then --check or an absolute file path"
container=$1
host=$2
destination=$3
case "$container" in ''|-*|*[!a-zA-Z0-9_.-]*) fail "invalid container" ;; esac
case "$host" in ''|.*|*..*|*.|*[!a-zA-Z0-9.-]*) fail "invalid DNS name" ;; esac
case "$destination" in --check|/*) ;; *) fail "use --check or an absolute file path" ;; esac

id=$(docker inspect --type container --format '{{.Id}}' "$container")
state() {
    docker inspect --type container --format '{{.State.StartedAt}} {{.State.Running}} {{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}' "$id"
}
before=$(state)
ip=$(printf '%s\n' "$before" | awk '
    NF == 3 && $2 == "true" && $3 ~ /^(10\.|192\.168\.|172\.(1[6-9]|2[0-9]|3[01])\.)[0-9.]+$/ {print $3}
')
[ -n "$ip" ] || fail "expected one running private IPv4 network"

# The reference leaf comes from container loopback over Docker's management
# channel. Never bootstrap trust from the network address being checked.
reference=$(docker exec "$id" openssl s_client -connect 127.0.0.1:993 -servername "$host" </dev/null 2>/dev/null |
    openssl x509 -outform PEM) || fail "cannot read the mail container's IMAPS certificate"
printf '%s\n' "$reference" | openssl x509 -noout -checkhost "$host" | grep -Fqx "Hostname $host does match certificate" ||
    fail "mail certificate hostname mismatch"
printf '%s\n' "$reference" | openssl x509 -noout -checkend 86400 >/dev/null ||
    fail "mail certificate expires within 24 hours"

check_listener() {
    port=$1
    shift
    presented=$(openssl s_client -connect "$ip:$port" -servername "$host" "$@" </dev/null 2>/dev/null |
        openssl x509 -outform PEM) || fail "cannot read listener certificate on $port"
    [ "$presented" = "$reference" ] || fail "unexpected certificate presented on $port"
}
check_listener 993
check_listener 587 -starttls smtp
[ "$(state)" = "$before" ] || fail "mail container changed during provisioning"
echo "Verified private IMAPS and SMTP STARTTLS against the container certificate."
[ "$destination" != --check ] || exit 0

der=$(printf '%s\n' "$reference" | openssl x509 -outform DER | openssl base64 -A)
[ -n "$der" ] || fail "certificate conversion failed"
[ ! -d "$destination" ] && [ ! -L "$destination" ] || fail "expected a regular file path"
temp=$(mktemp "$destination.XXXXXX")
trap 'rm -f "$temp"' EXIT
printf '{"host":"%s","address":"%s","certificate_der":"%s"}\n' "$host" "$ip" "$der" > "$temp"
mv -f "$temp" "$destination"
trap - EXIT
echo "Private mail route installed."
