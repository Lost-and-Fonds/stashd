# Acquisition and custody gates

The [Persistence architecture workflow](../.github/workflows/persistence.yml)
continues to check modeled persistence, formatting, Clippy, all-feature Rust
tests, PostgreSQL persistence acceptance, the Operations scheduler, and
Operations traces. Those checks do not run the public acquisition peer or the
progressive custody authority harness.

The required [Acquisition regression workflow](../.github/workflows/acquisition.yml)
and the separate [Acquisition endurance qualification workflow](../.github/workflows/acquisition-endurance.yml)
use the release `custody-fault-injection` binary and the v0.20.0 Plugin API
Git tree. The vector harness reads fixtures at the released commit
`b33c7d9cc9ec0c7cd609aff2900c3652f379d323` and both gates fail on unsupported
selections as well as failed assertions and unmatched selectors.

Non-endurance runs also exercise [browser Operations](browser.md) with the
same fault-enabled executable and a disposable delegated unit. The controlled
Input, private socket, PostgreSQL, authority, supervised worker and Chromium
are real processes. This includes killing a fixture worker after publication
but before ledger projection. It is not a live provider test.

| Gate | Trigger | Suites and evidence |
| --- | --- | --- |
| PR regression (`pr`) | Open, reopen, update, or label a PR (unless comprehensive regression is requested) | Progressive custody recovery; live diagnostics and replay; Retry Missing confirmation (`trace:0`); lost checkpoint reply and stale grant fencing (`trace:6`); writer access refused while transferred and after cancellation or signal death; same-ID return on normal `exit(137)`; and the accelerated slow-consumer case. |
| Comprehensive regression (`full`) | Mondays at 04:23 UTC, **Run workflow** on Acquisition regression, or add `acquisition-acceptance` to a PR | The same authority suite; `progressive_acquisition_acceptance.py --faults --extended` (notebook modes, worker faults and PostgreSQL outage, Discovery overlap, Retry Missing, explicit Resume after Stop, indeterminate settlement, and helper-held writer recovery); all pinned regression vectors, including staged 1 GiB stdout, plus the accelerated slow-consumer case. |
| Endurance qualification (`endurance`) | Nightly at 05:23 UTC, `v*` candidate tags, **Run workflow** on Acquisition endurance qualification, or the `acquisition-endurance` PR label | The unchanged canonical **1 GiB / 3,600-second** slow-consumer case, by itself. Its result is separate from the required `acquisition` check. |

The accelerated case stages 4 MiB while the guest does not poll for 35
seconds. It requires the final stdout count in the first poll, retained
stderr, return of the original writer, at least three renewals of the same
production grant before the only receipt, one settlement, and published bytes
verified by SHA-512. The literal case retains its original timing, payload,
assertions and extended invocation deadline.

Apply `acquisition-endurance` to changes in helper output draining/backpressure,
resource or writer lifetime, grant renewal, or progressive custody; check that
the PR's endurance run passes before merging such a change. Before publishing
a release, wait for a successful endurance run for the exact candidate commit.
Push the `v*` tag without publishing the release, or dispatch explicitly with
`gh workflow run acquisition-endurance.yml -f candidate=<full-sha-or-tag>`.
The scheduled run tests the default branch; it does not qualify a different
release candidate. A failed endurance run is a failed **Acquisition endurance
qualification** check: open its job log for the `helper:slow_consumer` failure
and rerun that workflow on the same candidate after diagnosing it.

Routine PR tests have a five-minute budget. Comprehensive regression and
endurance each have a 120-minute test budget, with setup and the release build
in separate steps. The original local endurance proof took **1 h 1 min 5 s**.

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
bash tests/acquisition_ci.sh endurance target/release/stashd-core "$vault_parent" "$api"
```

Hosted CI uses an ephemeral Ubuntu 26.04 VM and a disposable 8 GiB ext4 loop
volume, since a supported native NVMe device is not guaranteed. It opts in
with `STASHD_TEST_CUSTODY_LOOP=1`; only the fault build can open this loop
profile and only `custody:serve --proof` can serve it. The authority suite
checks that the same mount is refused without the opt-in and that the opt-in
alone cannot enable normal custody. It still runs the real filesystem operations,
Vault journal, RPC peer, and helper. It does not qualify the VM's storage.

## Not covered by these gates

The optional older-binary journal upgrade, independent PHP reference and
published SDK package checks, provider acceptance suites, and clearance and
payload-size benchmarking sweeps remain separately reproducible from the
[acquisition acceptance report](acquisition-v020.md). The four pinned legacy
vectors do check contract isolation; they do not replace the published SDK
package suite. Process kills, database outages and injected failures do not
demonstrate abrupt host restart, physical I/O failure, or power-loss durability.
