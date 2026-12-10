#!/usr/bin/env bash
# Run the same process-crash suites on a hosted runner or a disposable local Vault.
set -euo pipefail

if [[ $# != 4 || ( $1 != pr && $1 != full && $1 != endurance ) ]]; then
    echo 'Usage: bash tests/acquisition_ci.sh pr|full|endurance PROOF_BINARY VAULT_PARENT PLUGIN_API_CHECKOUT' >&2
    exit 2
fi
suite=$1
binary=$(realpath -e "$2")
vault_parent=$(realpath -e "$3")
api=$(realpath -e "$4")
cd "$(dirname "$0")/.."

acquire() (
    systemd-run --user --unit="stashd-capacity-ci-$BASHPID" --wait --pipe --collect \
        --property=Delegate=yes --property=DelegateSubgroup=supervisor \
        --working-directory="$PWD" --setenv="STASHD_TEST_CUSTODY_LOOP=${STASHD_TEST_CUSTODY_LOOP:-}" \
        python3 -Bu tests/progressive_acquisition_acceptance.py "$binary" "$vault_parent" "$@"
)

if [[ $suite == endurance ]]; then
    printf '\nAcquisition endurance qualification (literal 1 GiB / 3,600 s slow consumer)\n'
    time acquire --plugin-api "$api" --require-supported --vector helper:slow_consumer
    exit
fi

printf '\nProgressive custody (real authority processes)\n'
time python3 -Bu tests/progressive_custody_acceptance.py "$binary" "$vault_parent"

if [[ $suite == pr ]]; then
    printf '\nPR cases (public RPC, Vault, and real helper)\n'
    time acquire --expectation-diagnostics
    time acquire --plugin-api "$api" --require-supported \
        --vector trace:0 --vector trace:6 \
        --vector helper:ownership-running-output --vector helper:exit-kind-with-writer \
        --vector helper:ownership-cancelled-output --vector helper:ownership-signalled-output \
        --vector helper:slow_consumer_regression
else
    printf '\nProgressive acquisition (notebook, worker faults, and extended cases)\n'
    time acquire --faults --extended
    printf '\nComprehensive acquisition regression vectors and accelerated slow consumer\n'
    time acquire --plugin-api "$api" --require-supported --skip-endurance
fi
