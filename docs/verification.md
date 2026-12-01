# Verification and implementation journal

## Reproduce the foundation checks

```sh
cargo build --locked
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
python3 -B tests/acceptance.py \
  ../core/docs/preservation/verification/integration-59ccd8d/fresh-physical-evidence.tar.gz
```

Uses the pinned PHP producer's bytes (SHA-256
`7d50a9f4865b35d0cd095da5b273b0c273770631237ccd982e1b6ee2a00a76b7`)
from the reference repository. The test copies the `stages/lost-ack` snapshot
into a private disposable `.local` directory, then creates separate copies for
physical failure inputs. The development Vault is not used. Python 3.12+,
Podman with local `docker.io/library/postgres:18.7-alpine`, and `psql` are needed.
The harness starts a uniquely named temporary server on a dynamic loopback port
and uses a separately generated, non-superuser database login for actual app
children. It tears down the server and the Vault copies on exit. Runtime has
no sibling checkout dependency.

The production CLI is called from fresh processes; independent Python hashes,
native file operations and `psql` queries observe the real results. The
PostgreSQL test uses actual blocked statements, SIGKILL and reaping, and SQL
fault triggers. `pg_cancel_backend` cleans up the artificial sleeping SQL after
confirmed process death only. The retained Attempt deadline is advanced in the
fixture; this is not a wall-clock recovery timing measurement. The fixture
sidecar is explicitly replaced to reproduce a PHP-shaped pre-ack state, not a
Rust writer crash. The Rust toolchain and dependency graph are locked.

## Journal

- 2026-12-02: confirmed upstream Core, API and SDK pins without fetching into
  reference checkouts. Read Core charter/Project, Operations C01–03 evidence,
  preservation Phase 2 physical evidence, projection isolation, external
  runner and measured PR5 results. Inspected Laravel Rust crates and `rocfl`
  writer. Established the independent repository and development PostgreSQL
  18 container. Added Vault identity, exact acknowledged OCFL read/fixity and
  native PostgreSQL-based Operations through Laravel CLI. Initial live run:
  archived PHP fixture, prior-head acknowledgement and payload corruption;
  admission rejection/commit crash, concurrent coalescence, queued priority
  and crash recovery passed. Expanded run also passed concurrent progress of
  unrelated Assignments, a killed worker after durable result but before its
  blocked CLI receipt, and rollback of a result when its Attempt expired
  during publication. `cargo build --locked` and
  `cargo clippy --locked --all-targets -- -D warnings` passed.
  See the coverage matrix for unimplemented paths.
