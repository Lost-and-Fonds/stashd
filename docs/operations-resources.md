# Operations resource observations

`operations:work --watch --adaptive` starts the single-host supervisor.
`--concurrency N` uses the same supervisor, claims, and resource checks with a
fixed target. Without either flag, `operations:work` remains serial. Both
supervised modes require a configured Vault and a host lock.

`operations:summary --resources` adds a local Linux sample and a breakdown of
Assignments by workload and existing Operations phase. The original summary
avoids the extra grouped query and sampling interval. The `queued` count describes
durable readiness as seen by that query; it does not predict which row is
currently lockable or whether the provider, plugin runtime, or custody authority
will accept it.

| Observation | Scope and interpretation |
| --- | --- |
| CPU | Current affinity in millicores, host `/proc/stat` busy fraction, host and cgroup PSI, visible cgroup `cpu.max` across ancestors, and `cpu.stat` usage rate in the observer's cgroup. The host figures are context for competition, not the execution envelope. |
| Memory | Host `MemAvailable`, cgroup current usage, visible ancestor `memory.max` and the smallest `memory.max − memory.current` across constrained ancestors, and memory PSI. Cgroup headroom includes sibling usage at shared ancestors and does not estimate reclaimable cache. |
| Storage | Vault filesystem bytes and inodes available to the caller, cgroup `io.stat` byte deltas, and I/O PSI. Stacked block devices can count traffic more than once. The I/O rate is neither device saturation nor a limit, and Vault free space is not a quota check for Inputs, plugin spools or Broadcast destinations. |
| Network | Interface counter deltas for the observer's network namespace, including loopback. Shared traffic and virtual interfaces can contribute several times. No link ceiling or per-provider attribution is implied. |
| PostgreSQL | The configured connection maximum and a bounded probe through Laravel's actual writer checkout, plus end-to-end latency of the typed work summary. The probe includes connection establishment/validation where relevant, and does not report occupancy, remote server pressure, or the pool in another process. Claims and renewals are timed on the execution path. |
| Custody | Client round-trip decisions and preparation work are timed separately from publication inside the authority. Busy, capacity, cancellation, and uncertain outcomes are recorded without scope IDs or error strings. An idle worker has no recent authority observation. |

Unavailable observations are `null` or absent. A `VisibleLimit` distinguishes
a finite observed minimum from whether the whole cgroup v2 hierarchy could be
read. For example, a visible quota can be real even when the container hides
its parent. A first sample, a counter reset, or a change of I/O devices or
network interfaces cannot yield a comparable rate. Resource samples describe
the process that measured them. Use the worker's observations when diagnosing a
worker cgroup; an administrative shell in a different cgroup measures its own.

## Local instrumentation and the native dashboard

`app::operations::telemetry` exposes typed `snapshot()` and `history()`
readers. The former exposes current active Attempts, process-lifetime
completion counts, the latest typed admission/control timings, and the
supervisor's target, active count, reservation totals, budget, constraint and
latest target adjustment. An active supervisor samples every two seconds
(one second in a confirmed dedicated envelope; a legacy watcher every five)
and retains up to 60 process-local samples,
including successful Attempts per workload per elapsed second.
Unconfirmed completion and already-projected receipts do not increment
throughput. The lifetime of this history is the process. PostgreSQL still owns
Assignments, Demands, Attempts and worker registrations; the custody journal
owns physical preservation outcomes. Reading or retaining telemetry grants no
authority. No historical metrics are stored in the database.

The CLI resource report takes its own short sample and reads the durable
ledger. It cannot read another process's in-memory counters or history.
For an authenticated dashboard in a separate process, the supervisor should
publish a versioned, bounded snapshot over a host-local Unix socket in its
runtime directory. The endpoint should take no filters or commands and expose
only the same allowlisted observations and recent samples as the typed API.
Use directory permissions and peer credentials to restrict the reader. Include
the worker incarnation and a monotonically increasing snapshot sequence; on
restart, socket loss, or timeout, mark the view unavailable or stale instead
of showing zero capacity. The web process should authenticate and authorize
each SSE subscription, share one background reader per host, and coalesce
latest values for slow clients. A reconnect gets a fresh snapshot and bounded
history; delivery gaps need no durable replay. The snapshot path must run
outside claim, custody, and the governor loop. The pinned Laravel Rust 0.2.0 has native
`laravel::http::sse::EventStream` for that final delivery hop. Native broadcast channels also
support private subscription authorization and Echo/Inertia clients, but
delivery requires Reverb. The framework's bundled `reverb:start` is a separate
process; normal broadcasts enqueue/retry jobs, and `send_now`/`immediately`
returns delivery errors inline (including after a transaction commits).
For optional push delivery, use a separate bounded publisher of coalesced
snapshots. Keep transport out of Attempts, custody decisions and database
transactions.

## Optional traces

The `opentelemetry` Cargo feature enables the **native Laravel Rust 0.2.0**
trace layer. Set `OTEL_EXPORTER_OTLP_ENDPOINT` or
`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` to enable OTLP/HTTP export. With no endpoint
or with `OTEL_SDK_DISABLED=true`, Operations still records its observations.
The native runtime batches spans on a separate thread with a bounded queue
(SDK 0.33 default: 2,048 spans, batches of at most 512); enqueue drops spans on
overflow. Use `OTEL_TRACES_SAMPLER`/`OTEL_TRACES_SAMPLER_ARG` to sample and
`OTEL_EXPORTER_OTLP_TIMEOUT` to bound HTTP requests, particularly for
short-lived CLI processes. Laravel flushes on process exit; the SDK waits at
most five seconds for shutdown. Invalid exporter settings can fail application
startup, as other invalid Laravel settings can.

Operations adds only workload, activity, elapsed time and disposition to its
spans. It uses the same measured durations and classifications for local status.
Laravel supplies the query/transaction spans where queries use its execution
pipeline. Wrapping a claim measures the complete transaction (including
checkout, locks and commit). It does not re-instrument individual queries.
Laravel can also export eligible application events and errors from other
commands. Review those separately before exporting to a different trust
boundary.

The pinned crate enables the OpenTelemetry **trace** signal only. It does not
install a meter provider, metric reader, metric exporter, or dashboard. An
optional future metrics integration can use compatible OpenTelemetry 0.33
meters fed by these same typed observations; metric dimensions should be
limited to workload, activity and disposition. Neither a governor nor the
dashboard should read from sampled traces or an external metrics backend.

## Deployment and authority

The supervisor uses PostgreSQL's existing claim order: oldest unfinished
Demand, open predecessor check, priority and Assignment order, every eighth
ordinary claim giving routine first refusal, and `SKIP LOCKED`. The code
retains the [Operation Zero](https://github.com/Lost-and-Fonds/stashd-core-rust/pull/10)
model-first boundary and PostgreSQL 19 baseline. One producer selects the
preferred row, reserves its whole bundle under one mutex, then inserts the
Attempt in the same existing claim transaction. If the bundle cannot fit
alongside current reservations, a second ordered query may select the oldest
eligible job among the finitely many fitting workload profiles. On a routine
turn it may backfill only routine work. Each successful bypass retains the
original turn; after three bypasses the supervisor drains enough active work
to admit the preferred work. It never skips an older Demand within an
Assignment or bypasses a predecessor. At most two Assignment rows are locked
in a claim. This bounds bypasses, not the number of rows PostgreSQL may scan.

A profile that cannot fit the static envelope even when alone is excluded
until the next measurement/configuration change. It stays queued, with no
Attempt or retry debit. `excluded_workloads` exposes the reason, including
missing plugin containment. A temporary free-memory shortfall retains the
preferred turn; it is not classified as a permanently impossible profile.

The older PHP checkpoint (`cf5f552`) used a fixed Tempest child pool with
readiness, owner-only supervision, signal-all-before-reaping and unexpected exit
detection. `18afbff` used fixed lanes and PID/start-tick recovery. The concepts
worth retaining are physical teardown, independent process liveness, and bounded
foreground wait. Rust already has a worker PID-namespace/start-tick registry,
SQL lease takeover, custody fencing, and plugin PID namespace teardown.
Laravel uses Tokio's multithreaded runtime and `laravel::task::spawn_blocking`
propagates application and trace context. Started blocking work cannot be
aborted, so a supervisor must await it rather than using task cancellation as
proof of cleanup.

Provision `/run/lock/stashd-operations` as a stable regular file on the host,
or set `STASHD_OPERATIONS_LOCK` to an absolute path in an operator-owned local
directory for every participating process. Bind-mount the same inode into any
worker containers. Leave it
empty for local-only work, or write the absolute path from
`STASHD_PLUGIN_CGROUP` followed by a newline. Keep the inode and deployment
cgroup stable; do not change either while a worker or old plugin may still be
running. An exclusive `flock` excludes other supervisors, even for another
database or Vault. Serial workers, the custody proof worker, external Input
probes/resolves (including Input setup), and direct `custody:prepare` use a
shared lock when the file is present. The default path lets a command with
no environment override participate automatically. With a custom path, old
binaries, a hidden mount, or no provisioned default, compatibility entry
points can run outside the contract. Kernel locks are inode-scoped.

On startup the supervisor waits for the **deployment cgroup** to report
`populated 0` while holding the existing plugin deployment admission lock.
Expired leases are irrelevant to that check. Supervised external work requires
the delegated plugin cgroup; without it, external Discovery and acquisition
are left queued. Each invocation continues to use the per-plugin lock and
deployment budget. The external/network reservation is held from claim until
PID namespace teardown and cgroup emptiness are confirmed. If teardown
cannot be proved, the supervisor stops admitting, drains its other Attempts,
and exits with the uncertain Attempt still recoverable. It does not kill
unidentified survivors on restart. Direct plugin commands using the same
inode are excluded while the supervisor owns it; other launchers remain
subject to the existing cgroup ledger if configured for the same deployment.

The resource permit moves with the Tokio task. A decrease changes new
admission; the `JoinSet` is drained on signals or execution errors. Blocking
filesystem and hash work uses the existing blocking paths. SQL lease renewal
and authority checks remain in the executors. The database bundle leaves two
writer connections outside bulk budgeting; the headroom is a local scheduling
reserve, not a PostgreSQL service-wide guarantee. Custody keeps separate
control/data listeners, preparation and verification quotas, and exclusive
Vault publication authority. The authority itself does not take the host
lock; doing so would prevent the supervisor from using custody. Direct
control, reconciliation and settlement remain available; their hard limits
are custody's own, and their resource footprint is observed as competing work
when it shares the measured cgroup. Per-origin provider cooldowns and staging
limits remain in those components.

## Operator policy and feedback

| Variable | Default | Meaning |
| --- | ---: | --- |
| `STASHD_OPERATIONS_DEDICATED` | false | Opt into burst admission with visible, finite cgroup CPU and memory limits and complete required observations |
| `STASHD_OPERATIONS_HINT_DIRECTORY` | unset | Optional absolute, private supervisor-local directory for a short-lived operating-point hint; dedicated operation only |
| `STASHD_OPERATIONS_MAX_ATTEMPTS` | 8 | Admission ceiling, 1–32 |
| `STASHD_OPERATIONS_CPU_MILLICORES` | detected | Optional maximum for estimated CPU reservations, bounded by affinity and visible quota |
| `STASHD_OPERATIONS_CPU_HEADROOM_PERCENT` | 15 | Percentage of that allowance excluded from bulk reservations; a sub-core budget allows one throttled CPU-heavy job |
| `STASHD_OPERATIONS_MEMORY_MIB` | 2048 shared, detected dedicated | Estimated reservation budget, capped by visible `memory.max` |
| `STASHD_OPERATIONS_MEMORY_HEADROOM_MIB` | 64 | Excluded from reservations, and a measured free-memory admission floor |
| `STASHD_OPERATIONS_MIN_FREE_MIB` | 64 | Admission floor on Vault free bytes; zero available inodes also blocks |
| `STASHD_OPERATIONS_NETWORK_TARGET_MIB_PER_SECOND` | unset | Optional combined receive/send pressure target, with no traffic shaping |
| `STASHD_OPERATIONS_RESPONSIVENESS_MS` | 100 | End-to-end claim/renewal and scheduling probe pressure threshold, 20–2000 ms |

Profiles reserve CPU, memory, I/O, network, database and external slots.
Filesystem Discovery emphasizes metadata I/O and short transactions, fixity
CPU and read I/O, Broadcast destination writes, and acquisitions staging and
custody publication. The network and external slots for plugin acquisition
are released before custody preparation. These are estimates: Linux and
custody enforce their own limits. The cgroup floor discounts `inactive_file`
as a reclaimability estimate and falls back to raw headroom if the estimate
is missing. New reservations also have to fit measured free memory beyond
that floor. Memory PSI separately detects real stalls.

Opportunistic adaptive starts at one. Every two seconds it looks for eligible
backlog, resource pressure, slow control calls, and successful completions.
After two healthy busy windows it tries one more slot if the observed
workload mix can fit. Dedicated adaptive is an explicit operator choice,
verified against visible kernel quotas; an operator allowance by itself
is not isolation. A CPU quota is an upper bound, not reserved CPU time;
dedicated mode ignores host-wide CPU busy percentage and still responds
to stalls inside its cgroup. Storage, network and PostgreSQL can remain
shared. Where pressure or visibility are degraded, the first
admission remains conservative. A healthy cold burst starts at half the
number of complete bundles that fit for the first eligible workload,
rounded up and capped at four. It can try another slot after one healthy
one-second window. Each trial must still prove useful throughput in two
comparable windows. The seed is a target: every claim and complementary
admission still reserves its own profile. Six cores therefore give
different cold targets for fixity and for I/O- or database-heavy work.
Before a growth trial the supervisor checks whether the next bundle could
fit alongside the live reservations, or the dominant work profile when
that instant is between completions. It can look for an eligible complementary
profile. A target that physically cannot accommodate another Attempt is
not probed. Rejected-trial cooldowns retain their wall-clock length even
with the faster dedicated observation window.
For a long acquisition, successful, flushed staging bytes and
verified preparation bytes can establish progress without waiting for final
publication. A trial compares the same phase in bytes/s, or the same workload
in successful Attempts/s. Bytes in one phase are not added to another phase's
bytes or counted as preserved objects; dropped staging, a failed invocation,
or a failed publication can still consume real staging capacity. An idle or
unobserved phase does not justify growth. The controller keeps an increase
only if two comparable saturated windows show at least a 5% gain. A failed trial backs off and
waits before retrying. Two constrained windows halve the target, rounded up;
keep at least one unless a storage or memory floor stops new admission.
Missing critical readings prevent growth. When drained, adaptive drops to
zero active slots, performs one read-only readiness poll per second and one
resource sample every ten seconds. A wake refreshes the resource readings.
No pressure decision cancels an active Attempt. Different workloads within
one department may still make successive rate windows incomparable.

A proven dedicated target is retained per workload within the same
resource budget across idle periods. Reuse requires current healthy
observations and clamps the hint to the newly available bundles.
For clean restarts, a provisioned hint directory enables one atomic,
versioned JSON snapshot on graceful shutdown when a point changed. It is
bounded to 4 KiB on read, expires after 30 minutes, and is ignored when the
static budget differs. Sustained pressure clears saved targets in memory.
The file is neither a reservation nor authority and is not fsynced: crashes
or power loss can lose fresh learning, and a previously saved point can
still be present until expiry after a crash. Startup always checks current
resource conditions and plugin teardown before admitting anything. No
telemetry samples or persistence models are added for this hint.

Recommended for an operator with an exclusive host lock and delegated plugin
budget: opt into `--watch --adaptive` with the defaults, without trace export
unless needed. Keep the serial default for deployments that cannot share the
host lock or provide containment for external jobs. Use `--concurrency N` to
compare a fixed target under the same local checks; it can execute fewer than
`N` simultaneously when a reservation would exceed a budget.

## Verification

- `tests/operations_observability_acceptance.py` checks the resource summary on
  80,000 durable jobs, real overlap and SIGKILL takeover, routine preference,
  and SIGTERM drain with another interactive Assignment still queued.
  `tests/persistence_acceptance.py` exercises typed PostgreSQL transactions.
  Broadcast recovery after process death, the delegated plugin capacity limit
  and physical cancellation, and sharing of HTTP `Retry-After` across workers
  passed. The custody acceptance suite saturated both verification slots:
  status, renewal and cancellation still returned in 20–35 ms including CLI
  startup. Custody settlement survived both worker death and PostgreSQL
  disconnection and projected correctly on recovery.
- `tests/operations_trace_acceptance.py target/debug/stashd-core` (build with
  `--features opentelemetry`) uses a disposable HTTP sink for field checks
  and exporter timeout. It requires no running collector.
- `tests/operations_supervisor_acceptance.py` runs real Discovery,
  acquisition, Broadcast and fixity in one supervisor, checks an interactive
  arrival during a held checkpoint, rejects a second worker, verifies seven
  interactive claims followed by a routine claim, and drains on SIGTERM.
  `--pressure` runs a longer fixity queue and saturates the same CPU affinity
  with eight competing processes. The target backed off, successful
  completions continued, the target rose again after stopping the competitors,
  and it returned to one when eligible work ran out.
- The delegated `tests/plugin_capacity_acceptance.py` kills a supervisor
  during one real plugin call while descendants of a second, separately
  supervised invocation are still running. After lease expiry PostgreSQL
  was ready to offer the old work, but the replacement supervisor refused
  admission until both plugin groups actually emptied. It then took over the
  same Demand, and cancellation reaped the replacement and its descendants.
- `tests/operations_fixed_baseline.py target/release/stashd-core
  --compare-adaptive --jobs 320 --mib 32 --repeat 2` compares the existing
  fixed-process baseline against a single adaptive supervisor. The typed
  resource report and adjustment logs are collected with OTLP export off.

### Whole-catalogue clearance

`tests/operations_catalogue_burst.py` starts a watching Core worker and a
real custody authority on supported local storage, measures the idle period,
then submits a Filesystem Input. The clock stops only when all acquisitions
have published through custody, their overlapping interactive fixity jobs
have finished, and a final Broadcast has completed. It verifies the number
of Broadcast files and samples their exact bytes. The harness replenishes
the existing 100-outstanding acquisition window through `input:acquire`;
there is no automatic admission feeder in the supervisor. Timed setup includes
Input creation and discovery; generated source files, Vault initialization,
database migrations, initial Stash and Broadcast configuration, and the
pre-burst idle observation are outside the clock.

```sh
cargo build --locked --release --features custody-fault-injection
systemd-run --user --scope --quiet -p CPUQuota=600% -p MemoryMax=4G \
  python3 -B tests/operations_catalogue_burst.py target/release/stashd-core
```

The fixture is a local Library of 1,608 generated Items (4–256 KiB each),
one Discovery, 1,608 custody-backed acquisitions, 32 overlapping interactive
fixity inspections, and one final filesystem Broadcast. It uses disposable
PostgreSQL 19.0 outside the worker scope and the same two custody verification
slots in all modes. The retained-scope limit is raised for the fixture;
its normal default is 512. Benchmark throughput therefore says nothing about
an external provider, large media streaming, or cold-storage scaling.

| Cold start under 6 CPU / 4 GiB | Total backlog clearance | First four overlapping Attempts | Acquisition stage complete | Peak overlap | Idle supervisor CPU (% of one core over 15 s) |
| --- | ---: | ---: | ---: | ---: | ---: |
| Opportunistic adaptive | 160.2 s | 22.4 s | 150.4 s | 4 | 0.07% |
| Dedicated adaptive | 177.3 s | 6.3 s | 167.4 s | 4 | 0 measured ticks |
| Fixed Tokio target 6 | 152.4 s | 1.0 s | 144.0 s | 4 | 0.40% |
| Dedicated adaptive, fit-checked follow-up | 147.1 s | 6.4 s | 137.8 s | 4 | 0.07% |

One sweep in that order, followed by one separate dedicated run after the
fit check and cooldown change. Total clearance is the primary result. Dedicated
reached the observed overlap 16 seconds sooner but cleared 17 seconds later
than opportunistic mode. Four overlaps are a scheduling proxy, not CPU or
storage saturation. An acquisition reserves two of eight I/O weights; the
fixed target of six could not admit six simultaneous acquisitions either.
Both adaptive workers were back at target zero by the final status poll
(200 ms interval plus CLI time). Idle supervisor RSS was about 32 MiB,
and the custody authority about 29 MiB with no measured CPU ticks in any
idle observation. This is evidence of low idle cost, not of a dedicated
clearance win by itself. The initial sweep tried slots the active bundles
could not fill. The follow-up reached four at about the same time, tried
no fifth slot, and completed 30 seconds sooner. It is a single follow-up
on a shared host; the comparison does not separate controller changes
from cache and background I/O variation or establish a ranking.

The authority still serializes durable Vault publication, and preparation's
locked budget check walks the retained preparations. Those paths and the
broadcast tail can dominate when adding admission slots no longer raises
completed work. This experiment does not isolate their individual costs.

A separate 120-Item run with `--modes dedicated --restart-hint` completed and
confirmed that the next Core process logged `RetainedOperatingPoint`, started
with the saved acquisition target of two, and durably published its new Item.
That proves clean restart reuse; in this case the saved and cold acquisition
targets were both two. The 1,608-Item follow-up then reused a saved target
of **four** instead of the cold acquisition target of two and durably
published the next Item. That measures the initial operating point, not a
second full warm-catalogue time.

### PostgreSQL 19 comparison

The original short-queue comparison below measures total throughput including
ramp-up. To distinguish it from runtime architecture effects, use
`--compare-tokio` for fixed targets in one Tokio process and `--copies`,
`--warmup`, and `--steady` for two fixed elapsed windows with backlog still
present. Reproducible runs use `--jobs 48 --mib 24 --copies 120 --warmup 32
--steady 12 --max-attempts 4 --compare-tokio --compare-adaptive`. These are
repeated independent inspections of the bounded fixture, not uncached
storage benchmarks.

| Shared host, sustained fixity | First 32 s (completions/s) | Next 12 s (completions/s) | Worker high-water RSS, summed (MiB) |
| --- | ---: | ---: | ---: |
| 1 independent process | 17.7 | 23.1 | 32.9 |
| 2 independent processes | 23.0 | 33.3 | 64.6 |
| 4 independent processes | 29.8 | 66.6 | 127.8 |
| Fixed Tokio, target 1 | 17.4 | 22.8 | 33.3 |
| Fixed Tokio, target 2 | 36.7 | 49.0 | 34.2 |
| Fixed Tokio, target 4 | 56.7 | 70.7 | 34.5 |
| Adaptive Tokio, ceiling 4 | 43.3 | 73.3 | 34.3 |

One release-build sweep, PostgreSQL 19.0, 5,641 queued inspections across
48 distinct 24 MiB OCFL assets. The same local safety ceiling of four was
used in both supervised modes for this comparison. Adaptive reached four
before the late window and stayed there while backlog remained. Its startup
window trailed fixed Tokio at four; the late rates were comparable. The one
interactive inspection took 211 ms in adaptive mode versus 150 ms at fixed
Tokio four, so this run does not establish a latency win. Rates can vary
with cache and other host load, and a single sweep cannot establish a
performance ranking.

Long acquisition comparison uses `tests/plugin_capacity_acceptance.py
--binary target/debug/stashd-core --paced MODE` in the delegated service
described in [storage requirements](storage.md), one service per mode
(`process`, `tokio`, `adaptive`). Eight separately contained plugins emit
small real staged writes at fixed intervals for about eleven seconds,
then finish through the normal custody and Vault path. The test counts
both durable acquisitions and how many successful Attempts started before
the first completion. This isolates intake cadence from a provider's live
network and demonstrates why completions alone are too late to inform ramp-up.

| Eight paced acquisitions | Started before first completion | First claim to last success |
| --- | ---: | ---: |
| Two independent fixed processes | 2 | 51.7 s |
| One fixed Tokio supervisor, target 2 | 2 | 52.5 s |
| One adaptive Tokio supervisor | 2 | 46.6 s |

One debug-build run per mode against PostgreSQL 19.0, with identical plugin
cgroup ceilings. Adaptive tried two and then three from `AcquisitionProgressTrial`
signals. These small samples compare ramp-up and drain, not steady-state
acquisition throughput.

Two runs per row, rotated order, 320 distinct 32 MiB fixity inspections,
including one interactive arrival with all 319 routine inspections still
unfinished. Release build with two Tokio runtime threads per process, real
Vault reads, normal page cache, and PostgreSQL 19.0 in a disposable container
outside the worker scope. The constrained sweep used `CPUQuota=100%` and
`MemoryMax=640M`; it reused the same Vault and policy.

| Core envelope | Mode | Peak concurrent Attempts (both runs) | Median fixity/s | Median interactive admit-to-complete (ms) | Median summed worker high-water RSS (MiB) |
| --- | --- | ---: | ---: | ---: | ---: |
| Shared host | Fixed 1 | 1 | 12.3 | 182 | 32.8 |
| Shared host | Fixed 2 | 2 | 22.4 | 168 | 65.4 |
| Shared host | Fixed 4 | 4 | 33.5 | 132 | 130.1 |
| Shared host | Adaptive | 3 | 24.2 | 137 | 33.8 |
| 1 CPU, 640 MiB | Fixed 1 | 1 | 14.5 | 165 | 32.9 |
| 1 CPU, 640 MiB | Fixed 2 | 2 | 14.2 | 341 | 65.4 |
| 1 CPU, 640 MiB | Fixed 4 | 4 | 12.2 | 271 | 131.0 |
| 1 CPU, 640 MiB | Adaptive | 1 | 13.9 | 193 | 33.4 |

The shared-host controller passed its trial at two and reached three before
each queue drained. It delivered 72% of the best fixed throughput on this
short queue with close to one worker's RSS. On the small cgroup it stayed at
one, reaching 96% of the best fixed throughput. Claim-to-complete throughput
includes ramp-up. These are two runs, not an estimate of tail latency or proof
that steady-state adaptive execution matches the best fixed profile. Sampled
grouped queries took 1.5–4.2 ms and writer checkout at the reporting process
12–27 µs at this queue size. The constrained cgroup reached roughly its
memory limit, largely from charged file pages; the adaptive worker's own
high-water RSS was roughly 33 MiB. The small mixed-work test and provider and
custody acceptance suites establish behavior under contention; they are not
storage- or network-throughput benchmarks.

A separate sweep after adding the measured-memory reservation check confirmed
peak overlap of three and one. Shared-host adaptive throughput was 26.4/s
versus 34.3/s best fixed (77%); constrained adaptive throughput was 14.1/s
versus 16.1/s best fixed (88%). Interactive completion was 117 ms and 113 ms
respectively. These single runs illustrate run-to-run variation.

### Previous fixed-worker baseline

Release build, PostgreSQL 18.7, 48 distinct 24 MiB OCFL Assets, three runs per
row. Each run assigned 47 routine inspections and a separate interactive
inspection after processing started. All 48 completed once and all worker
processes recorded a graceful stop. PostgreSQL used a separate disposable
container. The second sweep ran Core and the harness in a systemd scope with
`CPUQuota=100%` and `MemoryMax=640M`. Trace export was off; the resource report
used the same typed sampler as the worker.
A repeat on the final instrumentation build in the constrained scope confirmed
that 46–47 routine Assignments were still unfinished at interactive arrival.

| Core envelope | Processes | Median fixity completions/s | Median interactive admit-to-complete (ms) | Median summed worker high-water RSS (MiB) |
| --- | ---: | ---: | ---: | ---: |
| Shared host | 1 | 21.4 | 96 | 31.8 |
| Shared host | 2 | 39.9 | 96 | 63.6 |
| Shared host | 4 | 52.2 | 99 | 126.0 |
| 1 CPU, 640 MiB | 1 | 19.6 | 142 | 31.8 |
| 1 CPU, 640 MiB | 2 | 17.1 | 196 | 62.6 |
| 1 CPU, 640 MiB | 4 | 15.7 | 389 | 126.5 |

The sampler saw the 1,000 millicore/640 MiB limits, charge near `memory.max`,
and nonzero CPU PSI in the constrained envelope. Memory PSI may still read
zero at `memory.max`; available headroom and stall pressure are distinct
signals. In a separate real cgroup namespace the report retained the visible
750 millicore and 400 MiB limits and marked the ancestor view incomplete.
The summed `VmHWM` is a sum of individual process peaks, while
`memory.current` includes the harness and charged page cache. Median writer
checkout times were 0.018–0.023 ms and grouped query times 1.6–2.7 ms for this
small queue. These brief runs cannot isolate the effect of the CPU quota
from cache reclaim, show cold-disk or network scaling, or establish latency
at a large backlog. For the large backlog, the existing SQL claim scans and
sorts eligible Assignments; validate its cost separately before adding
frequent controller probes.
