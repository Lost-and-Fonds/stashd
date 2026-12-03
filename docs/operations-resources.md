# Operations resource observations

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
completion counts, and the latest typed admission/control timings. A watching
worker samples on a five-second interval and retains up to 60 process-local
samples, including successful Attempts per workload per elapsed second.
Unconfirmed completion and already-projected receipts do not increment
throughput. The lifetime of this history is the process. PostgreSQL still owns
Assignments, Demands, Attempts and worker registrations; the custody journal
owns physical preservation outcomes. Reading or retaining telemetry grants no
authority. No historical metrics are stored in the database.

The CLI resource report takes its own short sample and reads the durable
ledger. It cannot read another process's in-memory counters or history. A
future authenticated dashboard can call the reader when co-located with the
supervisor, or use the same snapshot model over a local read boundary when
served by another process. Laravel Rust 0.1.4 has native
`laravel::http::sse::EventStream` and stream helpers for snapshot delivery
without additional servers. A replaceable latest-value notification and a
fresh snapshot on reconnect are sufficient. Native broadcast channels also
support private subscription authorization and Echo/Inertia clients, but
delivery requires Reverb. The framework's bundled `reverb:start` is a separate
process; normal broadcasts enqueue/retry jobs, and `send_now`/`immediately`
returns delivery errors inline (including after a transaction commits).
For optional push delivery, use a separate bounded publisher of coalesced
snapshots. Keep transport out of Attempts, custody decisions and database
transactions.

## Optional traces

The `opentelemetry` Cargo feature enables the **native Laravel Rust 0.1.4**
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

## Admission and supervision boundaries

The serial worker and its shutdown behavior remain the active execution
policy. The consolidated baseline (PR #9) uses PostgreSQL's existing claim
order: oldest unfinished Demand, open predecessor check, priority and
assignment order, every eighth ordinary claim giving routine first refusal, and
`SKIP LOCKED`. [PR #10](https://github.com/Lost-and-Fonds/stashd-core-rust/pull/10)
passed CI, but its review is not recorded on GitHub. The foundations were
verified before incorporating that PR.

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

The next execution change needs a host-shared exclusion point and a positive
teardown result before reusing external capacity. Today, plugin teardown
errors stop a serial worker; in a concurrent supervisor an ordinary task
return or drop would otherwise release its in-memory capacity. For plugin
work, share the host owner lock across entry points and make delegated cgroup
population plus the existing PID namespace teardown the reuse check, including
after supervisor death. Custody already has separate control/data listeners,
preparation-byte and entry limits, verification limits, a decision mutex, and
Vault publication authority. These stay independent. Per-origin provider
cooldowns and HTTP/staging limits remain binding.

An execution permit should own an atomic bundle, with short nonblocking
reservation changes at safe phase boundaries. Reserve execution space before
claiming, then try the workload-specific bundle against the selected row
before inserting an Attempt. Keep the same ordering and routine-turn
semantics; prove fairness when a preferred candidate cannot fit before
admitting complementary work around it. The estimates to calibrate are metadata
I/O and short transactions for Filesystem Discovery; network, plugin resources,
and spool limits for external acquisition; CPU and read I/O for fixity;
preparation/verification and serialized publication for preservation; and
database and destination I/O for Broadcast. Reserve renewal/cancellation and
reconciliation resources separately from bulk execution. A bundle is a local
admission estimate, not a replacement for custody or kernel enforcement.

Start the later controller at one bulk admission, grow by one only after
multiple healthy observation windows with eligible work, and compare the
resulting successful throughput at a comparable workload mix. Back off on
sustained pressure, slow control calls, or a failed throughput trial; let
healthy Attempts drain. Treat missing critical data as a reason to stop
growing. Operator CPU and memory headroom, storage floor and explicit safety
ceilings belong in one validated policy, with fixed mode for baselining. A
network target is soft unless an actual traffic shaper enforces it. Until
those boundaries and workload sweeps are verified, the recommended policy is
one watching worker with native trace export disabled by default.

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
- `tests/operations_fixed_baseline.py target/release/stashd-core` measures 1,
  2 and 4 single-Attempt workers on real Vault reads without manually clearing
  the page cache. It records the typed resource summary, useful fixity
  completions, an interactive enqueue, and per-process high-water RSS.
  This exercises the existing serial worker entry point and cannot establish
  controller quality.

### Fixed-worker baseline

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
