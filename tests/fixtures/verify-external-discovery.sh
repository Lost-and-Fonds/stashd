#!/usr/bin/env bash
set -euo pipefail

root=$1
published_revision=$2
: "${PGHOST:?Choose an explicit disposable PostgreSQL 18 server.}"
: "${PGPORT:?Choose an explicit disposable PostgreSQL 18 port.}"
[[ $PGHOST =~ ^[[:alnum:]_.-]+$ && $PGPORT =~ ^[0-9]+$ ]]
admin_user=${PGUSER:-postgres}
admin_password=${PGPASSWORD:-}
unset PGPASSWORD
name="stashd_discovery_test_$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')"
password=$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
schema=discovery_proof
worker_pid=
barrier_client=

admin() { PGUSER=$admin_user PGPASSWORD=$admin_password psql -XqAt -v ON_ERROR_STOP=1 --dbname=postgres "$@"; }
sql() { PGUSER=$name PGPASSWORD=$password psql -XqAt -v ON_ERROR_STOP=1 --dbname="$name" "$@"; }
cli() { timeout 30 php tempest "$@" --no-interaction; }

cleanup() {
    local status=$?
    if [[ -n $worker_pid ]]; then kill -KILL "$worker_pid" 2>/dev/null || true; fi
    if [[ -n $barrier_client ]]; then kill "$barrier_client" 2>/dev/null || true; fi
    if (( status != 0 )); then
        printf 'Discovery proof failed for %s (run %s).\n' "${mode:-published SDK}" "${run:-not yet admitted}" >&2
        cat "$root/discovery-worker.log" 2>/dev/null || true
        sql -c "SELECT id, status, batches, error FROM $schema.discovery_runs" || true
    fi
    admin -c "DROP DATABASE IF EXISTS $name WITH (FORCE)" || true
    admin -c "DROP ROLE IF EXISTS $name" || true
}

version=$(admin -c 'SHOW server_version_num')
(( version >= 180000 && version < 190000 ))
trap cleanup EXIT
admin -c "CREATE ROLE $name LOGIN PASSWORD '$password'"
admin -c "CREATE DATABASE $name OWNER $name"
export STASHD_OPERATIONS_DSN="pgsql:host=$PGHOST;port=$PGPORT;dbname=$name"
export STASHD_OPERATIONS_USERNAME="$name" STASHD_OPERATIONS_PASSWORD="$password" STASHD_OPERATIONS_SCHEMA="$schema"
export VAULT_ROOT="$root/vault"

cli operations:install
stash=$(cli stash:create 'Independent external discovery' | jq -er .id)

admit() {
    local receipt
    receipt=$(cli input:discover "$1" "${@:2}")
    run=$(jq -er .run_id <<< "$receipt")
    assignment=$(jq -er .assignment_id <<< "$receipt")
}

queue_activity() {
    cli operations:work --receiver=outbox --once
    cli operations:work --receiver=activities --limit=1
    cli operations:work --receiver=resumes --once
}

attempt() { cli operations:work --receiver=activities --limit=1; }

start_activity() {
    php tempest operations:work --receiver=activities --limit=1 --no-interaction >"$root/discovery-worker.log" 2>&1 &
    worker_pid=$!
}

join_activity() {
    wait "$worker_pid"
    worker_pid=
}

settle() {
    local expected=${1:-completed} receipt
    for ((i=0; i<24; i++)); do
        cli operations:work --once
        receipt=$(cli operations:inspect "$assignment")
        if jq -e --arg state "$expected" '.state == $state' >/dev/null <<< "$receipt"; then
            return
        fi
        sleep 0.2
    done
    printf '%s\n' "$receipt" >&2
    return 1
}

witness() {
    local state=$1 batches=$2 count=$3
    test "$(sql -c "SELECT r.status || ':' || r.batches || ':' || (SELECT count(*) FROM $schema.discovery_items WHERE run_id = r.id) FROM $schema.discovery_runs r WHERE r.id = '$run'")" = "$state:$batches:$count"
}

wait_for() {
    local deadline=$((SECONDS + 12))
    until "$@"; do
        if (( SECONDS >= deadline )); then
            printf 'Timed out waiting for %s\n' "$*" >&2
            return 1
        fi
        sleep 0.05
    done
}

input=$(cli input:create-external minimal-input "$published_revision" input fixture:binary | jq -er .id)
cli input:inspect "$input" | jq -e --arg revision "$published_revision" '.settings == {plugin:"minimal-input", revision:$revision, component:"input", resolved_input_id:"binary"}'
test "$(cli input:create-external minimal-input "$published_revision" input fixture:binary | jq -er .id)" = "$input"
if cli input:create-external minimal-input "$published_revision" input fixture:unknown >"$root/unresolved" 2>&1; then exit 1; fi
test "$(sql -c "SELECT count(*) FROM $schema.configurations")" = 1
if cli input:scan "$input" >"$root/unadmitted" 2>&1; then exit 1; fi
grep -Fq 'External discovery must be admitted through Operations' "$root/unadmitted"
cli stash:input:attach "$stash" "$input"
admit "$input"
witness running 0 0
settle
witness finished 2 1
cli input:discovery "$run" | jq -e '.continuation == null and .coverage == {kind:"exhaustive",refresh_state:null}'
cli input:discoveries "$run" | jq -e '.items | length == 1 and .[0].id == "binary" and .[0].size_bytes == 4'
member=$(cli stash:items "$stash" | jq -er '.items | select(length == 1) | .[0].uri')
cli input:acquire "$run" | jq -e --arg member "$member" '
    .status == "blocked" and .total == 1 and .admitted == 0 and .settled == 0
    and .assignment_id == null and .items[0].item_uri == $member
    and .items[0].status == "awaiting_adapter" and .items[0].result == null'
test "$(sql -c "SELECT count(*) FROM $schema.operation_assignments WHERE job_type LIKE 'integration.acquire%'")" = 0
printf 'Published PHP SDK Input reached Catalogue through a real Assignment; acquisition is blocked.\n'

peer="$root/recovery-peer"
artifact="discovery-entry-${name##*_}"
mkdir "$peer"
cat > "$peer/stashd-plugin.json" <<JSON
{"id":"discovery-peer","version":"1","contract":"stashd:plugin@0.19.0","components":{"input":{"world":"input-world","artifact":"$artifact"}}}
JSON
cp tests/fixtures/external-discovery-peer.php "$peer/$artifact"
chmod +x "$peer/$artifact"

install_peer() {
    printf '%s:%s\n' "$1" "$2" >"$peer/mode"
    cli plugin:install "$peer" | jq -er .revision
}

configure_peer() { cli input:create-external discovery-peer "$1" input "fixture:$2" | jq -er .id; }

setup_peer() {
    mode=$1
    revision=$(install_peer "$mode" old)
    input=$(configure_peer "$revision" "$mode")
    admit "$input"
    queue_activity
}

reoffer() {
    # Simulate the passage of the native Doctrine visibility timeout, only in this test database.
    sql -c "UPDATE $schema.messenger_messages SET delivered_at = CURRENT_TIMESTAMP - INTERVAL '61 seconds' WHERE delivered_at IS NOT NULL"
}

cursor_is_old() {
    cli input:discovery "$run" | jq -e '.continuation == "after\u0000old \n" and .coverage == null' >/dev/null
}

peer_running() { pgrep -f "^php /plugin/$artifact\$" >/dev/null; }
peer_stopped() { ! peer_running; }
helper_running() { pgrep -f "^php -r sleep\\(55\\); $artifact-helper\$" >/dev/null; }
helper_stopped() { ! helper_running; }

kill_peer() {
    local peer_process
    peer_process=$(pgrep -f "^php /plugin/$artifact\$")
    [[ $peer_process =~ ^[0-9]+$ ]]
    kill -KILL "$peer_process"
}

setup_peer ack-loss
cli stash:input:attach "$stash" "$input"
start_activity
wait_for witness running 1 1
kill_peer
join_activity
cursor_is_old
cli input:discovery "$run" | jq -e '.error | contains("Plugin process exited")'
test "$(sql -c "SELECT configuration->'settings'->>'revision' FROM $schema.discovery_runs WHERE id='$run'")" = "$revision"
sed -i 's/"version":"1"/"version":"2"/' "$peer/stashd-plugin.json"
new_revision=$(install_peer ack-loss upgraded)
test "$new_revision" != "$revision"
mv "$STASHD_PLUGIN_ROOT/$revision" "$root/missing-revision"
attempt
witness running 1 1
cursor_is_old
cli input:discovery "$run" | jq -e '.error | contains("Installed plugin revision is missing")'
mv "$root/missing-revision" "$STASHD_PLUGIN_ROOT/$revision"
settle
witness finished 2 2
cli input:discoveries "$run" | jq -e '
    [.items[].id] == ["first-old","last-old"]
    and .items[0].reference == "fixture:\u0000first-old"
    and .items[0].size_bytes == "18446744073709551615"
    and .items[0].source.values[0].value.value == "-9223372036854775808"
    and .items[0].source.values[1].value.value == "a\u0000b"
    and .items[0].metadata[0] == {schema:" ",json:" { \"z\":1,\"a\": 2 } "}'
test "$(sql -c "SELECT count(*) FROM $schema.source_associations WHERE input_id='$input'")" = 2
test "$(sql -c "SELECT count(*) FROM $schema.operation_attempts WHERE assignment_id='${assignment##*:}'")" = 3
cli stash:items "$stash" | jq -e '.items | length == 3'
new_input=$(configure_peer "$new_revision" ack-loss)
test "$new_input" != "$input"
admit "$new_input" --intent=refresh
settle
witness finished 2 2
cli input:discoveries "$run" | jq -e '[.items[].id] == ["first-upgraded","last-upgraded"]'
test "$(sql -c "SELECT configuration->'refresh_state' FROM $schema.discovery_runs WHERE id='$run'")" = null
printf 'Lost acknowledgement, missing pin, exact resume and explicit upgrade checked.\n'

lock_process() {
    sql -c "SELECT pid FROM pg_locks WHERE locktype='advisory' AND classid=18683 AND objid=737 AND database=(SELECT oid FROM pg_database WHERE datname=current_database()) AND granted=$1"
}

barrier_owned() { [[ $(lock_process true) =~ ^[0-9]+$ ]]; }

transaction_barrier() {
    # Deferred triggers stop at COMMIT; immediate ones stop before the final authority check.
    sql <<SQL
    CREATE FUNCTION $schema.pause_discovery() RETURNS trigger LANGUAGE plpgsql AS \$\$
    BEGIN
        PERFORM pg_advisory_xact_lock(18683, 737);
        RETURN NEW;
    END
    \$\$;
    $1 ON $schema.discovery_runs $2
    FOR EACH ROW WHEN (NEW.batches = 1) EXECUTE FUNCTION $schema.pause_discovery();
SQL
    sql -c 'SELECT pg_advisory_lock(18683,737), pg_sleep(40)' >"$root/barrier.log" 2>&1 &
    barrier_client=$!
    wait_for barrier_owned
}

release_barrier() {
    local owner
    owner=$(lock_process true)
    [[ $owner =~ ^[0-9]+$ ]]
    test "$(sql -c "SELECT pg_terminate_backend($owner,5000)")" = t
    wait "$barrier_client" || true
    barrier_client=
}

waiting_commit() { [[ $(lock_process false) =~ ^[0-9]+$ ]]; }

setup_peer rollback
transaction_barrier 'CREATE CONSTRAINT TRIGGER pause_discovery AFTER UPDATE' 'DEFERRABLE INITIALLY DEFERRED'
start_activity
wait_for waiting_commit
witness running 0 0
test "$(sql -c "SELECT pg_cancel_backend($(lock_process false))")" = t
join_activity
release_barrier
sql -c "DROP TRIGGER pause_discovery ON $schema.discovery_runs; DROP FUNCTION $schema.pause_discovery()"
witness running 0 0
test "$(sql -c "SELECT continuation IS NULL FROM $schema.discovery_runs WHERE id='$run'")" = t
test "$(sql -c "SELECT count(*) FROM $schema.source_associations WHERE input_id='$input'")" = 0
settle
witness finished 2 2
printf 'Cancelled PostgreSQL COMMIT rolled back both Items and continuation.\n'

setup_peer revoked
transaction_barrier 'CREATE TRIGGER pause_discovery AFTER UPDATE' ''
start_activity
wait_for waiting_commit
claim=$(sql -c "SELECT backend_pid FROM $schema.operation_attempts WHERE assignment_id='${assignment##*:}' AND outcome='running'")
[[ $claim =~ ^[0-9]+$ ]]
test "$(sql -c "SELECT pg_terminate_backend($claim,5000)")" = t
release_barrier
join_activity
witness running 0 0
sql -c "DROP TRIGGER pause_discovery ON $schema.discovery_runs; DROP FUNCTION $schema.pause_discovery()"
reoffer
settle
witness finished 2 2
test "$(sql -c "SELECT string_agg(outcome, ',' ORDER BY started_at, uuid) FROM $schema.operation_attempts WHERE assignment_id='${assignment##*:}'")" = interrupted,completed
printf 'Revoking the claim during an actual callback transaction rejected the stale Attempt.\n'

setup_peer terminal-wait
start_activity
wait_for witness finished 2 2
peer_running
test "$(sql -c "SELECT count(*) FROM $schema.operation_results WHERE assignment_id='${assignment##*:}'")" = 0
kill -KILL "$worker_pid"
wait "$worker_pid" || test "$?" = 137
worker_pid=
wait_for peer_stopped
mv "$STASHD_PLUGIN_ROOT/$revision" "$root/terminal-pin-unavailable"
reoffer
settle
witness finished 2 2
test "$(sql -c "SELECT count(*) FROM $schema.operation_results WHERE assignment_id='${assignment##*:}'")" = 1
printf 'Worker death after terminal commit recovered the saved outcome without reopening the plugin.\n'

setup_peer after-terminal
settle
witness finished 2 2
cli input:discoveries "$run" | jq -e '[.items[].id] == ["first-old","last-old"]'

setup_peer cancel
start_activity
wait_for helper_running
witness running 1 1
cursor_is_old
test "$(sql -c 'SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND pid<>pg_backend_pid() AND xact_start IS NOT NULL')" = 0
kill -TERM "$worker_pid"
join_activity
wait_for peer_stopped
wait_for helper_stopped
witness running 1 1
cursor_is_old
cli input:discovery "$run" | jq -e '.error | contains("was cancelled")'
settle
witness finished 2 2
printf 'SIGTERM stopped the sandbox and helper; the next Attempt resumed accepted work.\n'

for coverage in partial indeterminate clear; do
    setup_peer "$coverage"
    settle
    witness finished 1 0
    cli input:discovery "$run" | jq -e '.coverage.refresh_state == "refresh\u0000old"'
    admit "$input" --intent=refresh
    settle
    case "$coverage" in
        partial)
            witness finished 1 1
            cli input:discovery "$run" | jq -e '.coverage.kind == "partial" and .coverage.deficiencies[0].diagnostic.message == "coverage\u0000witness"'
            ;;
        indeterminate)
            witness finished 1 0
            cli input:discovery "$run" | jq -e '.coverage.kind == "indeterminate" and .coverage.diagnostic.evidence[0].json == " {\"detail\": true} "'
            ;;
        clear)
            witness finished 1 0
            cli input:discovery "$run" | jq -e '.coverage.kind == "exhaustive" and .coverage.refresh_state == null'
            ;;
    esac
    if [[ $coverage == clear ]]; then
        test "$(sql -c "SELECT discovery_refresh_state IS NULL FROM $schema.configurations WHERE id='$input'")" = t
    else
        test "$(sql -c "SELECT discovery_refresh_state FROM $schema.configurations WHERE id='$input'")" = '"refresh\u0000old"'
    fi
done
printf 'Partial and indeterminate outcomes preserved the baseline; exhaustive none cleared it.\n'

for probe in malformed bad-metadata bad-coverage bad-progress oversized too-many unauthorized stale-invocation premature-success; do
    setup_peer "$probe"
    settle failed
    witness running 0 0
    case "$probe" in
        malformed) expected='Invalid RPC source option' ;;
        bad-metadata) expected='duplicate member' ;;
        bad-coverage) expected='requires at least one deficiency' ;;
        bad-progress) expected='Invalid RPC progress fraction' ;;
        oversized) expected='RPC frame exceeds' ;;
        too-many) expected='exceeds the host limit' ;;
        unauthorized) expected='Unexpected or excessive RPC capability' ;;
        stale-invocation) expected='Unexpected RPC invocation' ;;
        premature-success) expected='without an acknowledged terminal batch' ;;
    esac
    cli input:discovery "$run" | jq -e --arg expected "$expected" '.error | contains($expected)'
done
printf 'Malformed, oversized, stale and prohibited callbacks could not publish discovery.\n'

setup_peer precommit
start_activity
wait_for peer_running
kill_peer
join_activity
witness running 0 0
cli input:discovery "$run" | jq -e '.continuation == null and .coverage == null and .error != null'
printf 'Killed the peer before its first batch; no Items or continuation were accepted.\n'
