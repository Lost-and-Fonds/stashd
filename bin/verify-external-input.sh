#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
root=$(mktemp -d)
trap 'rm -rf -- "$root"' EXIT
export ENVIRONMENT=testing STASHD_PLUGIN_ROOT="$root/store"
export STASHD_HOST_TEST_SECRET=host-only

# Build outside Core using a clean Composer home and public release references.
(
    unset COMPOSER COMPOSER_AUTH COMPOSER_VENDOR_DIR COMPOSER_CACHE_DIR COMPOSER_REPO_PACKAGIST GIT_CONFIG_COUNT GIT_CONFIG_PARAMETERS
    export COMPOSER_HOME="$root/composer" GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
    git -c advice.detachedHead=false clone --quiet --depth 1 --branch v0.4.0 https://github.com/Lost-and-Fonds/stashd-php-sdk.git "$root/sdk"
    test "$(git -C "$root/sdk" rev-parse HEAD)" = dc1807ed302b54683455ba442dad2f7a14f99862
    cp -pR "$root/sdk/examples/minimal-input" "$root/fixture"
    composer --working-dir="$root/fixture" install --no-dev --no-scripts --no-plugins --no-interaction --no-progress
    jq -e '.packages | length == 2
      and any(.[]; .name == "stashd/php-sdk" and .version == "v0.4.0" and .source.reference == "dc1807ed302b54683455ba442dad2f7a14f99862")
      and any(.[]; .name == "stashd/plugin-api" and .version == "v0.19.1" and .source.reference == "48e8a1f82def769d919283c744b241daa02bda86")' "$root/fixture/composer.lock"
    test "$(git -C "$root/fixture/vendor/stashd/php-sdk" rev-parse HEAD)" = dc1807ed302b54683455ba442dad2f7a14f99862
    test "$(git -C "$root/fixture/vendor/stashd/plugin-api" rev-parse HEAD)" = 48e8a1f82def769d919283c744b241daa02bda86
)

mkdir "$root/package"
tar -C "$root/fixture" --exclude=.git -cf - input.php stashd-plugin.json vendor | tar -C "$root/package" -xf -
install=$(php tempest plugin:install "$root/package")
revision=$(jq -er '.revision' <<< "$install")
jq -e '.id == "minimal-input" and .version == "1.0.0" and .components == ["input"]' <<< "$install"

probe=$(php tempest input:external minimal-input "$revision" input can-resolve fixture:binary)
resolved=$(php tempest input:external minimal-input "$revision" input resolve fixture:binary)
jq -e --arg rev "$revision" '.revision == $rev and .result == true' <<< "$probe"
jq -e --arg rev "$revision" --arg probe "$(jq -r .invocation <<< "$probe")" \
    '.revision == $rev and .invocation != $probe and .result.ok.id == "binary"' <<< "$resolved"
php tempest input:external minimal-input "$revision" input can-resolve fixture:unknown | jq -e '.result == false'
php tempest input:external minimal-input "$revision" input resolve fixture:unknown | jq -e '.result.error.tag == "unsupported"'

# The same logical package can register a new version without changing old selections.
sed -i 's/"1.0.0"/"1.0.1"/' "$root/package/stashd-plugin.json"
sed -i 's/fixture:binary/fixture:changed/' "$root/package/input.php"
upgrade=$(php tempest plugin:install "$root/package" | jq -er .revision)
test "$revision" != "$upgrade"
php tempest input:external minimal-input "$revision" input resolve fixture:binary | jq -e '.result.ok.id == "binary"'
php tempest input:external minimal-input "$upgrade" input can-resolve fixture:binary | jq -e '.result == false'
php tempest input:external minimal-input "$upgrade" input can-resolve fixture:changed | jq -e '.result == true'

reject() {
    local expected=$1
    shift
    if php tempest "$@" >"$root/failure" 2>&1 || ! grep -Fq -- "$expected" "$root/failure"; then
        cat "$root/failure" >&2
        return 1
    fi
}

mkdir "$root/peer"
peer="$root/peer"
manifest="$peer/stashd-plugin.json"
printf '#!/bin/sh\ntouch "%s"/entrypoint-ran\n' "$root" >"$peer/input"
chmod +x "$peer/input"
printf '%s\n' '{"id":"peer","version":"1","contract":"stashd:plugin@0.18.0","components":{"input":{"world":"input-world","artifact":"input"}}}' >"$manifest"
reject 'Unsupported plugin wire contract' plugin:install "$peer"
sed -i 's/0.18.0/0.19.0/;s/input-world/invalid-world/' "$manifest"
reject 'Invalid plugin component manifest' plugin:install "$peer"
sed -i 's/invalid-world/input-world/;s/"artifact":"input"/"artifact":"missing"/' "$manifest"
reject 'Component artifact is missing' plugin:install "$peer"
sed -i 's/"artifact":"missing"/"artifact":"input"/' "$manifest"
chmod -x "$peer/input"
reject 'not executable' plugin:install "$peer"
test ! -e "$root/entrypoint-ran"
test "$(find "$STASHD_PLUGIN_ROOT" -mindepth 1 -maxdepth 1 -type d | wc -l)" -eq 2

cp tests/fixtures/external-input-peer.php "$peer/input"
chmod +x "$peer/input"
for mode in malformed oversized exit wrong-invocation; do
    printf '%s\n' "$mode" >"$peer/mode"
    peer_revision=$(php tempest plugin:install "$peer" | jq -er .revision)
    case "$mode" in
        malformed) expected='duplicate member' ;;
        oversized) expected='RPC frame exceeds its limit' ;;
        exit) expected='Plugin process exited' ;;
        wrong-invocation) expected='Unexpected RPC invocation' ;;
    esac
    reject "$expected" input:external peer "$peer_revision" input can-resolve synthetic --timeout=1
done

printf 'log\n' >"$peer/mode"
peer_revision=$(php tempest plugin:install "$peer" | jq -er .revision)
php tempest input:external peer "$peer_revision" input resolve synthetic | jq -e '.result.error.tag == "unsupported"'
reject 'Unexpected or excessive RPC capability call' input:external peer "$peer_revision" input can-resolve synthetic

timeout_entry="timeout-${root##*.}"
mv "$peer/input" "$peer/$timeout_entry"
sed -i "s/\"artifact\":\"input\"/\"artifact\":\"$timeout_entry\"/" "$manifest"
printf 'timeout\n' >"$peer/mode"
peer_revision=$(php tempest plugin:install "$peer" | jq -er .revision)
reject 'Plugin invocation timed out' input:external peer "$peer_revision" input can-resolve synthetic --timeout=3 &
invoking=$!
pid=
for attempt in {1..100}; do
    pid=$(pgrep -f "^php /plugin/$timeout_entry$" || true)
    if [[ -n "$pid" ]]; then break; fi
    sleep 0.02
done
wait "$invoking"
test -n "$pid"
for attempt in {1..100}; do
    if ! kill -0 "$pid" 2>/dev/null; then break; fi
    sleep 0.02
done
! kill -0 "$pid" 2>/dev/null

# Verify loopback against a live host listener and filesystem isolation against
# a real host file. The same peer also floods stderr before its valid reply.
php -r '$socket = stream_socket_server("tcp://127.0.0.1:0"); echo explode(":", stream_socket_get_name($socket, false))[1], PHP_EOL; sleep(30);' >"$peer/port" &
listener=$!
trap 'kill "$listener" 2>/dev/null || true; rm -rf -- "$root"' EXIT
for attempt in {1..100}; do
    if [[ -s "$peer/port" ]]; then break; fi
    sleep 0.02
done
test -s "$peer/port"
printf 'sandbox\n' >"$peer/mode"
peer_revision=$(php tempest plugin:install "$peer" | jq -er .revision)
php tempest input:external peer "$peer_revision" input can-resolve "$root/package/input.php" \
    9<"$root/package/input.php" | jq -e '.result == true'
test ! -e "$STASHD_PLUGIN_ROOT/$peer_revision/write-check"

printf 'Published Input, revision selection, rejection, transport and sandbox checks passed.\n'

if [[ ${1:-} == --with-discovery ]]; then
    bash tests/fixtures/verify-external-discovery.sh "$root" "$revision"
fi
