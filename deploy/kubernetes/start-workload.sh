#!/bin/sh
set -eu
umask 077

fail() {
    echo "XONE_WORKLOAD_CONFIG_INVALID" >&2
    exit 1
}

[ "$#" -eq 1 ] || fail
[ -n "${XONE_EXPECTED_CHAIN_KEY:-}" ] && [ -n "${XONE_EXPECTED_CHAIN_OWNER:-}" ] &&
    [ -n "${XONE_EXPECTED_CHAIN_GENESIS:-}" ] || fail
case "$1" in
    chain-parser-go|chain-parser-rust|dex-router) program="/usr/local/bin/$1" ;;
    *) fail ;;
esac
pod_name=${XONE_POD_NAME:-}
pod_uid=${XONE_POD_UID:-}
pod_ip=${XONE_POD_IP:-}
case "$pod_name" in
    ''|*[!a-z0-9-]*) fail ;;
esac
case "$pod_uid" in
    ''|*[!a-zA-Z0-9-]*) fail ;;
esac
case "$pod_ip" in
    ''|*[!0-9a-fA-F.:]*) fail ;;
    *:*) pod_ip="[$pod_ip]" ;;
esac

runtime=/run/xone-config/runtime
source=/run/secrets/config.yaml
mkdir -p "$runtime"
chmod 0700 "$runtime"

# The Secret is group-readable to the workload. The parser accepts a DSN
# owned by the process with no group or other permission bits.
case "$1" in
    chain-parser-go|chain-parser-rust)
        install -m 0400 /run/secrets/control-db-dsn "$runtime/control-db-dsn"
        ;;
esac

temporary=$(mktemp "$runtime/config.XXXXXX")
trap 'test ! -e "$temporary" || unlink "$temporary"' EXIT
sed -e "s/@XONE_POD_NAME@/$pod_name/g" \
    -e "s/@XONE_INSTANCE_ID@/$pod_name.$pod_uid/g" \
    -e "s/@XONE_POD_IP@/$pod_ip/g" "$source" >"$temporary"
mv -f "$temporary" "$runtime/config.yaml"
trap - EXIT
"$program" --config "$runtime/config.yaml" --check-config >/dev/null
exec "$program" --config "$runtime/config.yaml"
