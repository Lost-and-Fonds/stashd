# Verification and implementation journal

## Reproduce the foundation checks

The Rust build and hosted CI require no PHP checkout. For the optional
cross-implementation commands below, set `PHP_REFERENCE` to an independently
cloned and appropriately pinned
[PHP reference](https://github.com/Lost-and-Fonds/stashd-core-php).

```sh
cargo build --locked
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
python3 -B tests/acceptance.py \
  "$PHP_REFERENCE/docs/preservation/verification/integration-59ccd8d/fresh-physical-evidence.tar.gz"
```

Uses the pinned PHP producer's bytes (SHA-256
`7d50a9f4865b35d0cd095da5b273b0c273770631237ccd982e1b6ee2a00a76b7`)
from the reference repository. The test copies the `stages/lost-ack` snapshot
into a private disposable `.local` directory, then creates separate copies for
physical failure inputs. The development Vault is not used. Python 3.12+,
Podman with local `docker.io/library/postgres:19.0-alpine`, and `psql` are needed.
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

## Operation Zero — PostgreSQL 19

The [18.7 → 19.0 rehearsal](migration.md#rust-core-postgresql-18-to-19)
compared the schema, all 22 tables (including Laravel's migration history),
and two sequence positions. After applying the six model-key backfills, all
original application fields matched. Queued fixity and external Discovery
completed after restore, a paused Assignment stayed paused, and a finished
Broadcast retained its Assignment. Projection rebuild reproduced the original
rows, and a separate empty 19.0 database recovered the original Filesystem
Input and Item URIs from the same Vault. The exact archived bytes and custody
journals matched; authority restart changed only its fencing incarnation.

On PostgreSQL 19.0 the acceptance runs exercised the foundation and projection
checks, Filesystem and external acquisition cutovers, restoration, Broadcast
recovery, cancellation, retry, fixity handoff, shared HTTP cooldowns, and
published SDK and independent wire peers. Real delegated cgroups exercised
plugin capacity. The optimized build rejected a full staging-quota overrun
and replayed about 1.04 GB of separately retained custody payloads across
24 scopes. The 80,000-job Operations proof observed concurrent leases,
worker death and takeover; a separate run verified reserved routine work
and fallback under contention. The PostgreSQL builder and typed Operations
tests also passed on 18.7 with the same pinned Laravel Rust and SQLx.

### Claim plans and performance

`tests/claim_performance.py` captures the live SQL and actual execution plans
with `auto_explain` on an isolated 80,000-Assignment mixed-priority fixture.
Each sample completed 96 Attempts: 84 ordinary and 12 reserved routine
claims in the exact seven-to-one sequence. Times are PostgreSQL medians in
milliseconds; the wall interval includes the CLI and fixity work. These are
local debug samples with plan instrumentation, so timing differences do not
establish a general speedup.

| Build and server | Ordinary claim | Reserved routine claim | Attempt insert | Wall, s |
|---|---:|---:|---:|---:|
| `e6a610b` on 18.7 | 284.591 | 137.301 | 0.277 | 29.387 |
| Operation Zero on 18.7 | 204.245 | 97.530 | 0.179 | 19.902 |
| Operation Zero on 19.0 | 187.577 | 88.881 | 0.169 | 19.003 |

The claim and conditional Attempt insert SQL were identical across all three
samples. Both versions retained `Limit → LockRows`, lateral index lookups
on `pending_demands`, and `live_attempt` checks; Attempt inserts used primary
key lookups. The mixed backlog still produced sequential Assignment scans
and a sort before locking. On 19.0 the median shared hits were about 321,000
per ordinary claim and 162,000 per reserved claim, versus 398,000 and
200,000 on 18.7. Claim scan cost remains relevant at scale.

The 100-Item Microtext round trip also passed on both servers. With live plan
capture, Broadcast's freeze retained the same join and `Sort → Unique` shape
(median 7.21 ms on baseline 18.7 and 3.33 ms on 19.0, over two selections
each). Catalogue source, Discovery observation, and Broadcast name batches
used `Values Scan` on 19.0 in place of JSON recordset `Function Scan`.
First/unchanged ingestion took 11.62/6.92 s on baseline 18.7 and 9.42/6.63 s
on 19.0. First/repeat Broadcast took 2.30/2.12 s and 1.23/1.18 s respectively.
These are single fixture runs and include filesystem work.

```sh
python3 -B tests/claim_performance.py 18.7 BASELINE_BINARY
python3 -B tests/claim_performance.py 18.7 CURRENT_BINARY
python3 -B tests/claim_performance.py 19.0 CURRENT_BINARY
```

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
- 2026-12-02: added unpacked native package import and sandboxed Input
  probe/resolve. Installed the public SDK example in an isolated Composer root
  and checked Git pins. Its probe/resolve and exact revision checks passed.
  The independent PHP peer passed runtime isolation, descriptor closure,
  loopback denial, typed and malformed frames, timeout and SIGTERM descendant
  cleanup. Re-ran PostgreSQL and Vault foundation checks successfully.
- 2026-12-02: added Item/Asset snapshot publication and projection recovery.
  PHP `4f8c835` and Rust independently produced and read disposable copies in
  both directions. Ran 14 SIGKILL update cases at seven actual publication
  boundaries; physical SHA-512, immutable versions and acknowledgement agreed.
  A new PostgreSQL server rebuilt Item/Asset pins without the old DB, isolated
  a corrupt Asset dependency and unidentified root, and retained state when a
  real trigger rejected SQL publication.
- 2026-12-02: added recoverable custody and transaction journals in the existing
  format. A copied PHP crash-after-Asset journal was resumed in Rust, killed
  again at three real milestones, and recovered with both Rust and the pinned
  PHP runtime. Rust wrote a new plan containing numeric and Unicode metadata;
  PHP independently verified its binding and exact history. Custody release
  resumed after SIGKILL between unlinking two copies, with journal/history
  unchanged on repeat. Corrupt custody, lost immutable plans and a stale
  Item predecessor could not authorize publication or cleanup.
- 2026-12-02: Filesystem discovery now uses production Operations admission,
  bounded descriptor-relative scanning, fenced transactional checkpoints and
  Catalogue/Stash membership. A real PostgreSQL COMMIT trigger held the second
  batch, the worker was killed, and a successor resumed the first committed
  position. Coverage and all 120 paths/identities were observed independently;
  changed rescan preserved existing memberships without altering the Vault.
  Reproduce with `cargo build --locked && python3 -B tests/discovery_acceptance.py`.
- 2026-12-02: verified 101 Filesystem acquisitions through real worker and
  local custody. Two concurrent refill requests admitted a total of 100;
  independent PostgreSQL confirmed the bound. After SIGKILL at candidate seal,
  the successor ran with that file removed, published from private custody,
  and released its redundant copy. All 101 Items and Assets were independently
  hashed and an unchanged rescan added no version or custody bytes. Reproduce
  after building the fault binary below:
  `python3 -B tests/acquisition_acceptance.py .local/stashd-core-fault`.
- 2026-12-02: also stopped a real worker in the SQL result write after
  independently observing the exact Item and Asset bytes and custody release.
  SIGKILL and source removal left the result unaccepted. A successor accepted
  the same sealed transaction with identical Vault bytes and versions. The same
  suite checks that a different configured Vault is refused on refill and an
  unrelated sealed journal cannot be adopted as this source.
- 2026-12-02: external discovery passed with the unchanged published PHP SDK
  minimal Input and a separate PHP wire peer. PostgreSQL rejected the final
  batch at COMMIT; the first acknowledged observation and continuation survived,
  and only the same package revision could finish the same Run. A peer exited
  without reading terminal acknowledgement; independently read final Items and
  coverage remained authoritative. Oversized/malformed batches, success
  without terminal coverage, and post-terminal commits were rejected.
  The bounded peer also exercised a greater-than-3-KiB opaque Item ID, embedded
  NULs, `u64::MAX` and partial refresh retaining the complete baseline.
  Reproduce with `python3 -B tests/external_discovery_acceptance.py .local/sdk-proof/fixture`.
- The typed v0.20 expectation decoder intentionally corrects validation:
  live Discovery expectations and `update-expectations` require an
  `indeterminate` diagnostic to be a named record. The old decoder also
  accepted positional arrays. An actual pre-change run persisted the
  resulting diagnostic in the existing domain object format, so replay
  needs no array decoder. The regression test replays those exact
  PostgreSQL bytes, checks the SHA-256 observation binding and the Vault
  journal before and after authority restart, and verifies that both live
  callbacks reject arrays without committing state.
- 2026-12-02: Filesystem restoration was verified in a replacement PostgreSQL
  server with no copied operational records. A sealed candidate completed after
  SIGKILL and source-file removal. The unrelated sealed transaction remained
  untouched. A damaged relevant seal and conflicting verified claims were
  rejected. A deferred SQL trigger rolled back configuration and source claims
  together; retry recovered both exact original URIs without changing the Vault.
  Reproduce with `python3 -B tests/filesystem_restore_acceptance.py .local/stashd-core-fault`.
- 2026-12-02: observed an anonymous destination inode in the real stopped
  Broadcast worker while no final file existed. Tested SIGKILL after staging
  and, separately, a successor claiming while the stale process remained alive.
  After resumption the stale Attempt failed its fence; the successor alone
  accepted the complete output. The test also repeats the earlier post-link,
  pre-report fault and confirms unchanged output inode identity.
  Reproduce with `python3 -B tests/broadcast_acceptance.py --fault-binary .local/stashd-core-fault`.
- 2026-12-02: the external discovery suite also observes Laravel Event
  Management listeners through the configured stderr channel. A rejected
  terminal transaction emitted only the prior accepted continuation event;
  successful resumption emitted one completion event. The listener payloads
  contain only the Run ID, checkpoint number or coverage kind.
- Consolidation: the old reader rejected Refresh while Complete was unsafe
  to run concurrently. The new mode test independently holds Complete at its
  PostgreSQL COMMIT and confirms four Refresh admissions wait at the same
  Input lock before coalescing. Another worker finishes an unrelated Input
  while Refresh still has zero Attempts. A temporary build without the
  predecessor eligibility check admitted that forbidden Refresh Attempt and
  failed the test; restoring the check passed. The test kills Complete and
  checks both retained Work keys, observations, and the final baseline in SQL.
- The external wire fixture also commits four successive `more` batches,
  returning typed retryable failures. SQL verifies delays, durable
  continuation, four failed Attempts, and no runnable work after exhaustion
  even when made time-eligible. A manual retry uses the same Assignment,
  Demand, Run and pin, keeps all four failures and accepts the fifth page.
The test advances later retry deadlines after checking the stored backoff;
  it does not measure a provider cooldown or wall-clock retry scheduler.
- `acceptance.py` starts a worker with an empty backlog, then observes its
  fixity result blocked on a real advisory lock at SQL publication. SIGTERM
  leaves that attempt live until the barrier is released; the result commits,
  the worker exits cleanly and the next Assignment still has zero Attempts.
- `discovery_acceptance.py --fault-binary .local/stashd-core-fault` stops the
  production scanner after its real 100-Item PostgreSQL checkpoint. Pause
  is still only requested while the old process is live. On continuation
  the worker closes as paused without advancing the Run. An independent worker
  observes no eligible Attempt until resume, then settles the same Assignment
  from the retained continuation, with history `paused,succeeded`.
- External Discovery cancellation is observed with a real long-running
  descendant. The test stops the worker, commits cancellation in a separate
  CLI, observes the child still alive and zero executable successors, and
  forces the old lease to expire. When resumed, the old supervisor proves
  namespace exit, and only then completes cancellation. The earlier batch,
  its continuation and SQL history remain visible. Queued cancellation
  produces zero Attempts.
- `plugin_capacity_acceptance.py` runs in a delegated cgroup on this host.
  It observes Bubblewrap, PHP and their descendants in the configured leaf,
  the kernel task ceiling and a real rejected fork (`pids.events`). Two new
  host processes independently hit per-plugin and deployment reservation
  limits; another durable Assignment defers with no error or retry debit.
  Once the cancelled namespace is reaped, the separate Assignment completes.
  This is a single-host process/placement proof, not an adaptive host or
  storage-governor demonstration.
- `cargo build --locked && python3 -B tests/plugin_http_acceptance.py` uses a
  disposable TLS server and generated private CA, a separate local redirect
  and proxy trap, PostgreSQL and a new Vault. The server independently sees
  the exact authority, conditional/range headers, a WebDAV method, binary
  upload and the authorized bearer values before and after rotation. It
  sees no refused requests. Existing invocations observe token removal and
  policy revocation. A no-policy-check mutation failed the revocation test;
  the check was restored and the test passed. Oversized and truncated
  bodies fail; reusing a rejected request's consumed stream leaves the Vault
  unchanged. A separate successful acquisition is verified by hashes and
  exact Item/Asset contents after publication. The fixture uses a PHP wire
  peer, separate from the unchanged published SDK acceptance tests.
- `fixity_follow_up_acceptance.py .local/stashd-core-consolidation-fault
  --previous-binary .local/comparison-1/rust-debug` uses real OCFL versions.
  A stopped v1 inspection overlaps v2 and six contending v3 requests. Only
  v3 remains requested, and the same Assignment subsequently verifies it.
  A rejected follow-up insert rolls back the outcome and handoff; a fresh
  Attempt inspects the newer head directly and needs no second Demand.
  Making equal coverage schedule a follow-up failed the negative control;
  restoring strict comparison passed. Cancellation drops unclaimed
  follow-up work, while an older same-identity Vault snapshot cannot satisfy a
  newer admission. The optional old executable enqueues a pending Demand
  before migration; the new worker settles it with the original identity.
- The HTTP suite also sends one real 429 with `Retry-After: 60`, observes
  its PostgreSQL deadline, and runs five overlapping workers. Four same-origin
  jobs on another revision make no requests, defer without a debit, and leave
  no custody; the other origin publishes independently. Reversing the SQL
  expiry comparison caused extra requests and failed the test. Restored the
  comparison, advanced the disposable deadlines, and verified resumption and
  exact OCFL bytes for the original deferred Demand. This test is not an
  elapsed-minute or scaled backlog measurement.
- `operations_observability_acceptance.py .local/stashd-core-consolidation-fault`
  uses an 80,000-Assignment fixture (79,998 bulk SQL inserts and two production
  requests). It observes an idle watcher, two stopped workers with live
  leases, one real SIGKILL, and a fresh worker taking over the same Assignment
  while the second process remains alive. PostgreSQL, `/proc`, and summary
  agree on the counts; the final run's two stopped debug workers sampled 99,076 KiB
  summed RSS. Omitting the process-start comparison caused a deliberately
  wrong registration for a live PID to count as observed and failed the
  small negative control. This is a backlog and process-observation proof,
  not an enqueue-throughput or peak-memory benchmark.
- The same suite checks fairness on a second disposable database and Vault:
  five claims prefer interactive fixity, then four competing worker
  processes complete routine fixity while six interactive Assignments remain
  queued. An unused routine turn falls back. Disabling the routine turn
  failed the small test; restoring it passed.

## Reproduce the preservation checks

The same PHP evidence archive from the foundation check is used. Prepare a
disposable **copy** of the PHP source with the exact Composer lock; PHP uses
it only as an independent application reader/writer. It never runs in the
reference checkout or connects to a configured working database.

```sh
mkdir -p .local/php-reference
git -C "$PHP_REFERENCE" archive 4f8c835 app config composer.json composer.lock tempest \
  | tar -x -C .local/php-reference
COMPOSER_HOME="$PWD/.local/php-composer" /usr/bin/php -d extension=iconv /usr/bin/composer \
  --working-dir="$PWD/.local/php-reference" install --no-dev --no-scripts --no-plugins --no-interaction
cargo build --locked --features publication-fault-injection
cp target/debug/stashd-core .local/stashd-core-fault
cargo build --locked
fixture="$PHP_REFERENCE/docs/preservation/verification/integration-59ccd8d/fresh-physical-evidence.tar.gz"
python3 -B tests/publication_acceptance.py "$fixture" .local/php-reference .local/stashd-core-fault
python3 -B tests/projection_acceptance.py "$fixture"
git -C "$PHP_REFERENCE" show 4f8c835:tests/Support/RecordsAndArchives/transaction-adapter.php \
  > .local/php-reference/transaction-adapter.php
python3 -B tests/transaction_acceptance.py "$fixture" .local/php-reference \
  .local/php-reference/transaction-adapter.php .local/stashd-core-fault
```

The fault-feature binary stops itself at named physical boundaries; the
observer sees it stopped and sends SIGKILL. The normal binary inspects the
result in a fresh process. The hook is absent in default builds.

Consolidation sensitivity check: the first-publication fixture failed against
`43315cf` because the canonical Object directory already existed at
`staged-content`. The corrected build passed eight first-publication SIGKILL
cases and the fourteen existing update cases. The harness also sets
`RLIMIT_FSIZE` on a stopped Item writer after its payload write, observes the
256-byte inventory left by the kernel before `SIGXFSZ`, confirms the canonical
Object is absent, and retries to an independently verified v1. Pinned PHP
reads the resulting v1 of each Object type. The transaction replay suite and
the 101-file acquisition/custody suite also passed with the corrected writer.
This checks process interruption and one short-write boundary; it does not
establish crash consistency across a power cut.

The journal audit test observes sealed, planned and complete entries while
independently comparing the Vault tree before and after every audit. It
also identifies a stale predecessor, altered custody and unreadable
candidate without rewriting them. `filesystem_restore_acceptance.py`
with `--php-reference .local/php-reference` (and host PHP extensions as
below) proves the original pinned PHP writer's Vault, configured Input UUID,
source key and Item URI reopen on clean Rust PostgreSQL. Rediscovery and
unchanged reacquisition preserve the same exact bytes and v1 publications.

Interrupted append investigation: against `891fa59`, the extended transaction
test failed at the first killed staging boundary with “Object publication
requires reconciliation.” It now kills six times across Asset staging and
root acknowledgement (one isolated copy per boundary), and twice during one
Item append/replay. Python checks original inventories, exact new payload,
retained detached inode, absence of a premature completion record and no
extra versions. Pinned PHP independently verifies the completed transaction.
A physically sound v2 produced by a different transaction using the same
payload and predecessor is refused, as is a detached payload with bad fixity.
Temporarily omitting the binding check let the foreign v2 through and failed
the acceptance test. The restored build passes.

## Reproduce the plugin checks

Keep tooling and files in an unused private `.local` directory. The reference
checkout is read only. The host needs `/usr/bin/php` with supported SDK
extensions, Composer, and working unprivileged Bubblewrap namespaces.

```sh
mkdir -p .local/sdk-proof
git clone --depth 1 --branch v0.4.0 \
  https://github.com/Lost-and-Fonds/stashd-php-sdk.git .local/sdk-proof/sdk
test "$(git -C .local/sdk-proof/sdk rev-parse HEAD)" = dc1807ed302b54683455ba442dad2f7a14f99862
cp -pR .local/sdk-proof/sdk/examples/minimal-input .local/sdk-proof/fixture
env -u COMPOSER_AUTH -u COMPOSER_VENDOR_DIR \
  COMPOSER_HOME="$PWD/.local/sdk-proof/composer" GIT_CONFIG_NOSYSTEM=1 \
  GIT_CONFIG_GLOBAL=/dev/null /usr/bin/php /usr/bin/composer \
  --working-dir="$PWD/.local/sdk-proof/fixture" install \
  --no-dev --no-scripts --no-plugins --no-interaction --no-progress
git -C "$PHP_REFERENCE" show 4f8c835:tests/fixtures/external-input-peer.php \
  > .local/sdk-proof/external-input-peer.php
cargo build --locked
python3 -B tests/plugin_acceptance.py \
  .local/sdk-proof/fixture .local/sdk-proof/external-input-peer.php
```

The test checks both Composer lock pins and the actual two vendor checkout
commits/cleanliness. The full test uses production commands; `ps`, `/proc` and
a live loopback listener independently observe behavior. The PID observations
are scoped to a uniquely named temporary fixture. No use of installed production
plugins, global Composer configuration, or existing Vaults is necessary.

After building the fault binary as above, run:

```sh
python3 -B tests/external_acquisition_acceptance.py \
  .local/sdk-proof/fixture .local/php-reference .local/stashd-core-fault
```

The unchanged published PHP SDK writes the exact four bytes
`00 ff 80 41`. The fixture takes the pinned revision offline while a different
one is installed, then kills the real worker during a later seal. Independent
checks read the candidate checksum and custody bytes before removing plugin
access. A fresh worker finishes the same journal; PHP reads the resulting
Item and Asset, and Python hashes the inventories and payload.

An independent wire peer exercises a valid large write, bounded 4096-byte
read responses, sticky EOF, descriptor mismatch and fabricated, duplicated
or dropped resources. Invalid successes and plugin errors leave Vault bytes
unchanged. Complete and partial outcomes with no artifacts publish
distinguishable Item histories, and partial evidence with a raw NUL survives
PHP and Rust readers. Two live workers also reach private preparation for
one transaction. Only the successor can seal it. A temporary build that
bypassed the custody fence failed the physical absence assertion, even
though the stale worker still failed the SQL result fence. The source was
restored and the normal build passed.
Run the full 16 MiB quota check with `--binary target/release/stashd-core
--exercise-quota` after `cargo build --release --locked`. Frame-valid
writes exhaust the real invocation allowance; subsequent small writes and
finish cannot make that writer usable. No artifact is adopted. The debug
build reached the RPC deadline first in this high-volume case.
The wire peer also uses a 1,400-byte correlation ID within both frame
budgets and checks the exact response echo. The earlier 256-byte check
rejected that valid request. The host now records fixed-size ID digests to
bound duplicate detection and decodes staging bytes without cloning the JSON
array; a later invalid u8 prevents any adoption.

## Measured Filesystem round trip

### Common PHP/Rust harness

`tests/round_trip.py` can run the pinned PHP application copy and an immutable
Rust executable through the same phase boundaries, input oracle and physical
verifier. This uses local host PHP and Rust on Btrfs and the same PostgreSQL
18.7 container image and disposable unprivileged configuration. There is no
Pest or Lerd process between the harness and application. Both drain at most
100 per invocation; PHP counts transport messages, Rust counts Attempts,
so the number of worker boots is measured rather than normalized away.

For `1d73b4d` against PHP `4f8c835` (100 Items, one sample each):

| Measurement | PHP 8.5.12 | Rust debug | Rust release |
|---|---:|---:|---:|
| First / unchanged ingestion, s | 36.202 / 36.928 | 4.661 / 2.665 | 1.606 / 0.861 |
| First / repeat Broadcast, s | 2.358 / 2.310 | 1.264 / 1.610 | 0.488 / 0.615 |
| First ingestion Items/s | 2.762 | 21.455 | 62.267 |
| Application CLI / worker invocations | 76 / 16 | 31 / 6 | 31 / 6 |
| Application CPU, s | 52.977 | 8.683 | 1.387 |
| Application process-tree peak sampled RSS, KiB | 73,408 | 50,360 | 29,208 |
| PostgreSQL container CPU, s | 23.246 | 1.878 | 1.517 |
| PostgreSQL container lifetime peak memory, MiB | 118.9 | 91.4 | 91.5 |

Process RSS is sampled every 50 ms and can miss transient peaks; RSS can
double-count shared pages. Application CPU includes measured CLI inspection
and child work, not the Python verifier or PostgreSQL. PostgreSQL CPU is
the container cgroup delta over the fixture; its memory peak includes
container startup and charged file cache. The shared development host and
filesystem caches are not controlled; the small sample does not isolate
query, hashing, process boot or queue costs. Each implementation produced
204 Attempts, verified both unchanged histories and repeat inodes, and
rejected the corruption control.

The same immutable Rust executables and PHP copy were then run at larger
scales. All completed rows passed the same physical and external checks:

| Profile and size | First / unchanged ingest, s | First / repeat Broadcast, s | App CPU, s | App peak sampled RSS, KiB | DB CPU, s / peak MiB |
|---|---:|---:|---:|---:|---:|
| PHP 1,000 | 368.829 / 373.159 | 10.452 / 10.797 | 478.812 | 75,736 | 227.570 / 168.4 |
| Rust debug 1,000 | 45.955 / 24.401 | 9.574 / 11.477 | 71.077 | 50,380 | 15.803 / 122.7 |
| Rust release 1,000 | 15.018 / 9.325 | 4.929 / 4.463 | 11.305 | 29,560 | 12.517 / 121.1 |
| Rust debug 10,000 | 429.772 / 253.526 | 98.390 / 99.640 | 664.837 | 50,564 | 179.602 / 341.2 |
| Rust release 10,000 | 152.345 / 130.453 | 44.829 / 46.431 | 106.874 | 29,720 | 168.776 / 369.0 |

Rust release maintained about 66 first-ingest Items/s at 1,000 and 10,000
while unchanged ingestion grew from 9.325 to 130.453 seconds (14× for 10×
input). Bounded application RSS remained roughly flat; database CPU grew
faster than item count. `admit_acquisition` recounts Run-wide rows and searches
for fresh work on every refill, so this is a concrete SQL profiling candidate;
the measurements do not attribute the growth to that query. No production
optimisation is inferred from these samples. The first PHP 10,000 invocation
lost its shell supervisor. The isolated user-service retry completed first
ingest and independent archive verification, then reached the harness's
300-second timeout during the unchanged Discovery worker. Neither run
produced a report. The harness now gives the Discovery worker 30 minutes,
matching Broadcast, and logs completed phases separately from the final
report. No PHP 10,000 row is included until that report passes the full oracle.

The common harness expects PDO PostgreSQL and iconv on the **host** PHP.
If not enabled in the system CLI they can be supplied as isolated, ABI-matched
modules, for example the signature-verified Arch `php-pgsql 8.5.12-1`
package's extracted `pdo_pgsql.so`. Do not run the copied PHP application in
the reference checkout. Prepare PHP and the pinned corpus as above/below,
then save dedicated Rust binaries before running:

```sh
mkdir -p .local/comparison
cargo build --locked
cp target/debug/stashd-core .local/comparison/rust-debug
cargo build --release --locked
cp target/release/stashd-core .local/comparison/rust-release
for count in 100 1000 10000; do
  for profile in debug release; do
    python3 -B tests/round_trip.py "$count" .local/microtext/microtext.py \
      .local/microtext/reference-v1.json ".local/comparison/$profile-$count.json" \
      --binary ".local/comparison/rust-$profile" || exit
  done
  python3 -B tests/round_trip.py "$count" .local/microtext/microtext.py \
    .local/microtext/reference-v1.json ".local/comparison/php-$count.json" \
    --php-reference .local/php-reference || exit
done
```

Add `--php-extension /absolute/path/to/pdo_pgsql.so` or the equivalent
iconv option when the host CLI needs it. Retained reports for this run are
in `.local/comparison-1`.

### Earlier, separate harnesses

2026-12-02, local debug builds on isolated PostgreSQL 18.7. Every size passed:
bounded acquisition, exact canonical Item/Asset histories and SHA-256 payload
checks, unchanged rescan with no new versions, two Vault-only publications after
removing the source, identical repeat inodes, and independent rejection of a
corrupted output. The 10,000-Item manifest matched the pinned PHP reference.

| Local observation | 100 | 1,000 | 10,000 |
|---|---:|---:|---:|
| First / unchanged ingestion, s | 4.613 / 2.590 | 40.627 / 22.772 | 403.864 / 229.268 |
| First / repeat Broadcast, s | 1.474 / 1.557 | 10.703 / 10.575 | 98.447 / 98.786 |
| Sum of measured intervals, s | 10.885 | 88.028 | 862.113 |
| Maximum RSS of a waited child, KiB | 57,928 | 56,052 | 185,592 |
| PostgreSQL database size, bytes | 9,852,607 | 16,094,911 | 70,399,679 |
| Vault logical / allocated file bytes | 770,271 / 7,385,088 | 7,701,511 / 73,740,288 | 77,011,454 / 737,292,288 |
| Verified canonical Item and Asset versions | 200 | 2,000 | 20,000 |
| Saved Attempts | 204 | 2,004 | 20,004 |

The PHP `4f8c835` evidence reports 118.091 / 755.158 / 4,899.837 seconds of
timed phases for the same corpus sizes. The harnesses, machines, worker
boundaries, and RSS methods differ. The Rust measurements exclude some
fixture and database administration time; the RSS measure can include helper
process maxima, excludes PostgreSQL, and is not the PHP report's summed
process-tree peak. The shared Rust debug binary was rebuilt during the
10,000-Item run, so that result is a behavioural proof across builds rather
than a per-commit benchmark or a speedup claim.

A later 100-Item recheck passed using a single saved executable through the
new `--binary` option, after the reconciliation and Event Management changes.

Raw JSON reports are under `.local/microtext/`:

| Report | SHA-256 |
|---|---|
| `100.json` | `b96be899bde307c7f9eecbcbfe4511c6f80159798fc50d61442a69c1ac1d42da` |
| `1000.json` | `7cb63f6a8142d857134e7d6c516fbe44d3150a930ec76d28d730f0c73f8d9417` |
| `10000.json` | `70015405a8cbcc3a87782f0f401c8bf2c3c69696bc2fc8352c59894607f15375` |

```sh
mkdir -p .local/microtext
git -C "$PHP_REFERENCE" show 4f8c835:tools/fixtures/microtext.py > .local/microtext/microtext.py
git -C "$PHP_REFERENCE" show 4f8c835:tests/fixtures/microtext/reference-v1.json > .local/microtext/reference-v1.json
cargo build --locked
cp target/debug/stashd-core .local/microtext/stashd-core
for count in 100 1000 10000; do
  python3 -B tests/round_trip.py "$count" .local/microtext/microtext.py \
    .local/microtext/reference-v1.json ".local/microtext/recheck-$count.json" \
    --binary .local/microtext/stashd-core
done
```
