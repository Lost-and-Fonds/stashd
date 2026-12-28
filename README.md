# Stashd

Stashd Core is the primary Stashd application, built with Rust and Laravel Rust.
It is in active development. The deprecated
[PHP application](https://github.com/Lost-and-Fonds/stashd-core-php) remains a
behavioural/interoperability reference and the application for existing PHP
installations. Rust Core now hosts the [Vue browser](docs/browser.md) for
private authenticated Catalogue and Vault browsing, discovery, selected
acquisition and live Operations status. See the [application
API](docs/openapi.yaml) and [ratified direction](docs/frontend-reconciliation.md).
Rust is not a drop-in upgrade for those installations.

Start with the [implementation brief](docs/implementation.md), then consult
the [decisions](docs/decisions.md), [coverage matrix](docs/coverage.md), and
[verification journal](docs/verification.md).

The [Plugin API v0.20.0 Input profile](docs/acquisition-v020.md) supports
progressive acquisition and helpers, with a separate legacy v0.19 Input path.
External Broadcast, Enrichment, and Collection Export are not hosted here.

## Licensing

First-party Core code, including the internal `laravel-postgres` crate, is
licensed under [AGPL-3.0-only](LICENSE). Third-party material retains its
applicable licences; see [notices](NOTICE.md).

Independent plugins that communicate with Core over the documented external
[Plugin API](https://github.com/Lost-and-Fonds/plugin-api) may use their own
licences, including proprietary licences. Check the licences of any code a
plugin copies or links. See [contributing](CONTRIBUTING.md) for the Core,
protocol and SDK licensing policy.

## Isolated development

Requires Linux with `openat2`, Rust (pinned by `rust-toolchain.toml`), Podman,
and PostgreSQL 19.0. The example below sets up an explicitly named private
development database container on a randomly allocated loopback port. It does
not connect to, stop, or reconfigure another PostgreSQL server.

```sh
podman pull docker.io/library/postgres:19.0-alpine
podman run --detach --pull=never --name stashd-core-rust-dev-19 \
  --publish 127.0.0.1::5432 --env POSTGRES_USER=stashd_rust \
  --env POSTGRES_PASSWORD=stashd_rust_local --env POSTGRES_DB=stashd_rust_dev \
  docker.io/library/postgres:19.0-alpine
port=$(podman port stashd-core-rust-dev-19 5432 | cut -d: -f2)
export DB_CONNECTION=postgres
export DATABASE_URL="postgresql://stashd_rust:stashd_rust_local@127.0.0.1:$port/stashd_rust_dev"
mkdir -p .local/vault-pg19
export VAULT_ROOT="$PWD/.local/vault-pg19"
cargo build --locked
target/debug/stashd-core migrate
target/debug/stashd-core vault:init
```

The container retains its database when stopped. The password above is for
local development. `vault:init` requires an empty existing directory and
refuses to replace an existing identity. `vault:identity` and direct archival
inspection do not need a database.

Commands implemented so far:

- `vault:inspect-object <object-urn>` verifies acknowledged inventory history and payload hashes.
- `vault:export-object-file <object-urn> <version> <logical-path> <new-destination>` copies a verified exact-version file.
- `asset:import <item-uri> <asset-key> <logical-path> <absolute-source>` appends a complete single-file Asset snapshot.
- `asset:inspect`, `asset:export`, `item:commit`, and `item:inspect` read or write exact archived versions and pins.
- `vault:rebuild-projection` replaces the configured Vault's disposable Item, pin and incident rows from verified history.
- `vault:prepare-transaction <id> <item-uri> <asset-to-source-json>` seals a local preservation delta.
- `vault:recover-transaction <id>` commits or resumes a sealed delta from the Vault journal.
- `vault:audit-transactions` emits one JSON line per retained journal entry in a quiescent Vault or consistent snapshot.
- `vault:release-custody <id>` verifies completion and releases redundant private copies.
- `vault:request-inspection <object-urn> [--interactive]` admits a durable fixity inspection.
- `operations:work [--once | --watch] [--limit <attempts>]` runs eligible work and drains active Attempts on SIGTERM or SIGINT. Use `--watch --adaptive` or `--concurrency N` with a [shared host lock and resource policy](docs/operations-resources.md#deployment-and-authority) for concurrent execution.
- `operations:status <assignment-uuid>` reads operational results.
- `operations:retry <assignment-uuid>` resumes the same Assignment after its
  automatic retry allowance is exhausted.
- `operations:pause <assignment-uuid>` pauses unclaimed work or requests a safe checkpoint pause for active Filesystem Discovery. `operations:resume <assignment-uuid>` clears the request or resumes the same Work.
- `operations:cancel <assignment-uuid>` requests cancellation of Discovery, fixity, or acquisition. For acquisition the Vault's ordered stop and worker teardown are separate facts.
- `operations:summary [--resources]` reports durable Work phases, leases and independently observed local worker processes. `--resources` adds [local resource observations and a workload breakdown](docs/operations-resources.md). `operations:status <assignment-uuid>` includes the open Attempt and its Worker ID.
- `vault:request-inspection <object-id>` joins active fixity work for the same Object. A newer acknowledged version retains one follow-up if the current inspection does not verify through it.
- `input:create filesystem <absolute-root>` configures a source. `input:discover <id>` admits a durable scan; `input:discovery` and `input:discoveries` show saved coverage and observations.
- `input:restore-filesystem <original-input-id> <confirmed-absolute-root>` restores a known Input and its verified source associations in a replacement database. Run it with the old application stopped and the original Vault configured, before starting discovery in the replacement database.
- `input:create-external <plugin> <revision> <component> <reference>` resolves a source against one installed package. The v0.20 profile also requires `--producer-namespace <domain>`; see [the identity binding](docs/acquisition-v020.md#runtime-and-archive). `input:discover <id> --intent refresh` uses the last exhaustive baseline for an external Input.
- `input:acquire <run-id>` refills at most 100 outstanding acquisitions from committed Discovery observations. Filesystem and legacy external Inputs require a completed Run; namespaced v0.20 acquisition can overlap an open, non-abandoned Discovery Run under the profile's expectation/seal gates. `input:admission <run-id>` reports settlement, partial results and cancellation; `input:acquisitions <run-id> [after]` pages through the saved outcomes.
- `input:resume-acquisition <assignment-uuid>` admits a successor for a stopped v0.20 scope. `input:retry-missing <assignment-uuid>` creates a distinct scope for declared gaps in a verified partial result. Both require the [producer confirmation and prior-evidence checks](docs/acquisition-v020.md#runtime-and-archive).
- `custody:serve` starts the required Vault-local authority for acquisition on [supported storage](docs/storage.md). It probes the backend and recovers the journal before serving. No manifest or host interruption is required. See the [experimental acquisition cutover and optional evidence guide](docs/acquisition-cutover.md). `input:reconcile-acquisition <assignment-uuid>` finishes publication or reconciles its SQL receipt without refetching accepted bytes.
- `stash:create`, `stash:input:attach` and `stash:items` manage and page through discovered membership and verified archival availability.
- `broadcast:create filesystem <absolute-root>` configures a destination. `stash:broadcast:select <stash> <broadcast>` freezes preserved Item versions. `broadcast:build` admits the selection and `broadcast:publication` shows completed reports.

The [acceptance run](docs/verification.md) provisions its own PostgreSQL 19.0 and
physical fixture directories. Do not point it at the development database or
an existing Vault.

See [storage requirements](docs/storage.md) for local volumes and containers,
and [migration readiness](docs/migration.md) for the disposable PostgreSQL
18-to-19 rehearsal and the separate PHP cutover gates.

For the external Input probe/resolve slice, create a private store and import
an operator-prepared package:

```sh
mkdir -m 700 .local/plugins
export STASHD_PLUGIN_ROOT="$PWD/.local/plugins"
target/debug/stashd-core plugin:install /absolute/path/to/unpacked-package
target/debug/stashd-core input:external minimal-input SHA256_REVISION input can-resolve fixture:binary
```

Use the exact `revision` in the install receipt. The host requires Bubblewrap;
see the [published SDK acceptance checks](docs/verification.md#reproduce-the-plugin-checks).
See [plugin deployment capacity](docs/storage.md#plugin-deployment-capacity)
for kernel-backed process, memory and CPU limits across processes.
See [plugin HTTP grants](docs/storage.md#plugin-http-grants) to authorize a
fixed endpoint and optional mediated bearer credential for an exact Input pin.
