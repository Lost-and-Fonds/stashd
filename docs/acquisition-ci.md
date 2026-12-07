# Acquisition and custody gates

The [Persistence architecture workflow](../.github/workflows/persistence.yml)
continues to check modeled persistence, formatting, Clippy, all-feature Rust
tests, PostgreSQL persistence acceptance, the Operations scheduler, and
Operations traces. Those checks do not run the public acquisition peer or the
progressive custody authority harness.

The [Acquisition regression workflow](../.github/workflows/acquisition.yml)
uses the release `custody-fault-injection` binary and the v0.20.0 Plugin API
Git tree. The vector harness reads fixtures at the released commit
`b33c7d9cc9ec0c7cd609aff2900c3652f379d323` and both gates fail on unsupported
selections as well as failed assertions and unmatched selectors.

| Gate | Trigger | Suites and evidence |
| --- | --- | --- |
| PR (`pr`) | Open, reopen, update, or label a PR (unless the full gate is requested) | `progressive_custody_acceptance.py`: authority death, durable checkpoint replay, partial settlement, and restart across compound publication and release decisions. `trace:0`: no Retry Missing mutation before compatible confirmation. `trace:6`: kill the worker after the durable checkpoint and before the reply, refuse the stale grant, and return the original receipt through a replacement RPC invocation. `helper:ownership-running-output`: reject access while the helper owns the writer. `helper:exit-kind-with-writer`: distinguish normal exit from signal death and hand back or discard the writer accordingly. |
| Comprehensive (`full`) | Mondays at 04:23 UTC, **Run workflow**, or add the `acquisition-acceptance` label to a PR | The same authority suite; `progressive_acquisition_acceptance.py --faults --extended` (notebook modes, worker faults and PostgreSQL outage, Discovery overlap, Retry Missing, explicit Resume after Stop, indeterminate settlement, and helper-held writer recovery); all pinned vector groups (20 acquisition traces, 21 wire examples in 12 groups, four legacy cases, and 23 helper groups). This includes staged 1 GiB stdout and the separate **1 GiB / 3,600-second** slow-consumer case. |

Create the `acquisition-acceptance` repository label if it does not exist. It
requests the full suite on the current PR and subsequent updates while it
remains applied. Routine PR test execution has a five-minute budget; the
full suite has a 120-minute test budget. Setup and the release build are
separate steps. The canonical slow-consumer case alone took **1 h 1 min 5 s**
in the original local proof; it is not shortened in CI. Only its proof build
receives the extended acquisition deadline. See the workflow's timed suite
logs for hosted durations; budgets are not measurements.

## Prerequisites and reproduction

Use Linux with cgroup v2, a systemd user manager that delegates `cpu`, `memory`
and `pids` with `DelegateSubgroup=supervisor`, Bubblewrap ≥ 0.10 at
`/usr/bin/bwrap` with user namespaces and `--ro-bind-fd` available, rootless
Podman, `psql`, Python 3 and Git. Pull PostgreSQL 19.0 before running; the tests
will not pull the image implicitly. Use a disposable Vault parent on supported
local storage, with space for several copies of the largest payload in the
suite. No provider credentials or secrets are needed.

```sh
podman pull docker.io/library/postgres:19.0-alpine
cargo build --release --locked --features custody-fault-injection
# Point at your existing writable test storage and Plugin API Git checkout.
vault_parent=/absolute/path/on/supported/local/storage
api=/absolute/path/to/plugin-api
bash tests/acquisition_ci.sh pr target/release/stashd-core "$vault_parent" "$api"
bash tests/acquisition_ci.sh full target/release/stashd-core "$vault_parent" "$api"
```

Hosted CI uses an ephemeral Ubuntu 26.04 VM and a disposable 8 GiB ext4 loop
volume, since a supported native NVMe device is not guaranteed. It opts in
with `STASHD_TEST_CUSTODY_LOOP=1`; only the fault build can open this loop
profile and only `custody:serve --proof` can serve it. The authority suite
checks that the same mount is refused without the opt-in and that the opt-in
alone cannot waive qualification. It still runs the real filesystem operations,
Vault journal, RPC peer, and helper. It does not qualify the VM's storage.

## Not covered by these gates

The optional older-binary journal upgrade, independent PHP reference and
published SDK package checks, provider acceptance suites, and clearance and
payload-size benchmarking sweeps remain separately reproducible from the
[acquisition acceptance report](acquisition-v020.md). The four pinned legacy
vectors do check contract isolation; they do not replace the published SDK
package suite. Process kills, database outages and injected failures do not
demonstrate abrupt host restart, physical I/O failure, or power-loss durability.
