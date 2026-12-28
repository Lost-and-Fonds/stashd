#!/usr/bin/env bash
# Use the same private delegation and proof filesystem as acquisition_ci.sh.
set -euo pipefail
parent=$(realpath -e "$1")
cd "$(dirname "$0")/.."
args=()
if [[ $# == 2 ]]; then args+=(--setenv="STASHD_BROWSER_TEST_BINARY=$(realpath -e "$2")"); fi
if [[ -n ${PLAYWRIGHT_BROWSERS_PATH:-} ]]; then args+=(--setenv="PLAYWRIGHT_BROWSERS_PATH=$PLAYWRIGHT_BROWSERS_PATH"); fi
exec systemd-run --user --unit="stashd-capacity-browser-$BASHPID" --wait --pipe --collect \
    --property=Delegate=yes --property=DelegateSubgroup=supervisor \
    --working-directory="$PWD" --setenv="STASHD_TEST_CUSTODY_LOOP=${STASHD_TEST_CUSTODY_LOOP:-}" \
    "${args[@]}" python3 -Bu tests/browser_operations.py "$parent"
