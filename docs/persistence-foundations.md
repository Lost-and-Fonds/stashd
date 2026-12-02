# Model-first persistence and Operations

Reference baseline: custody PR #2 at `a761631`. The repository rules are
the `AGENTS.md` from main `4fab737`. This migration changes neither schema
nor the custody authority, and keeps the existing SQL scheduling policy.

The baseline figures and focused custody findings below describe the
Operations conversion at that point. The acquisition conversion subsequently
removed 11 SQL calls and one import and modeled five more tables. The current
ledger is 56 calls, six imports, and 11 unmodeled tables; see the
[cutover guide](acquisition-cutover.md) for the implemented custody controls.

## Framework audit and extension choice

The published Laravel Rust, database and model-macro crates are pinned to
`0.1.4`. The database crate's `.cargo_vcs_info.json` identifies
`1bd3cdf1129c093b0c19042d5a5ebd4f16b4a610`. This audit used the actual
published sources: `model/{mod,column,query,update}.rs` and
`db/builder{.rs,/expr.rs,/compile.rs,/execute.rs}`, as well as
`db/neutral/{row,transaction,value}.rs`.

| Requirement | What 0.1.4 supplies | Reference implementation |
|---|---|---|
| Models and projections | `#[model]`, `Newtype`, `Enum`, `BelongsTo` / `HasMany`, UUIDs, `laravel::time::Timestamp`, JSON and `FromRow`. Model `select_column` returns a plain builder. Models do not support partial `select`, by design. | Use native models and named `FromRow` or typed JSON projections. `ProjectExt` composes existing calls. Use the framework's timestamp type: Core's separate Jiff package version is not the same Rust type. |
| Conditions and values | `EXISTS` and its negation, correlated subqueries, joins, NULL predicates, `excluded`, arithmetic and model-backed conditional `update_values`; normal model setters take Rust values and do not express database expressions. | Use these directly; retain one-statement conditional updates. |
| Locks and lateral | `FOR UPDATE`, shared locks, `SKIP LOCKED` and `NOWAIT`. Lock strengths and the `Select` AST are private. No `FOR NO KEY UPDATE OF` or `LATERAL` source. | Targeted lock suffix on a native select and a binding-free correlated native lateral source. |
| Writes and `RETURNING` | `upsert` takes conflict columns and updates but neither index nor update predicate. Public `insert_using` returns row count; `insert_get_id` returns `i64`. Native `insert_returning` is private and hydrates a whole row. No `UPDATE RETURNING` or `UPDATE FROM` CTE. | Model-targeted extension writes, using native expression and predicate compilation with the original atomic statement shape. PostgreSQL still supplies UUIDv7 IDs. |
| Database expressions | Native arithmetic/functions for a limited set; no public general function/cast/CASE composition or specific wall/statement-clock and exact interval operations. | Small PostgreSQL expression primitives. Use the DB clock, not `laravel::now()`. Continue writing lexical PostgreSQL `json` through a text cast: generic JSON conversion would normalize bytes before comparison or hashing. |
| Transaction routing | Model queries follow the current transaction scope. `AnyTransaction::query` can execute on an explicitly supplied transaction. `Builder::to_sql` publishes compiled SQL and ordered bindings, but the compiler/AST and write compilation are private. | Normal Operations transactions use scoped native queries. The extension can bind and execute on the exact transaction, including caller-owned admission transactions. |

The [extension crate](../crates/laravel-postgres/) reuses the published
compiler and executor for the pieces it can express. The alternative of
splitting upserts, `INSERT … SELECT`, or follow-up consumption into reads
and writes changes race windows or snapshot guarantees. A framework fork
would simplify clause insertion but requires carrying source and upgrading
it alongside Core. Neither is required here. The trade-off of the external
crate is a checked, limited bridge over the SQL text and binding list;
there is no public interface for placing arbitrary extension nodes into a
native statement. Nothing modifies or patches the framework dependency.

**Upstream proposals for review:** start with native
`lock_for_no_key_update_of` and lateral subquery sources, reusing the
existing lock wait policy. Add optional conflict-target and update
predicates and selection-based `returning` for insert, insert-select and
update, with explicit PostgreSQL 18 old/new projections. These can be
separate upstream changes. If an extension hook is preferred, return
compiler-produced literal/binding segments and accept them as a composable
source or expression; exposing only SQL text cannot preserve arbitrary
bound fragments without reparsing. This milestone contains no framework
patch and submits none upstream.

## Operations reference conversion

`src/operations/models.rs` models Assignment, Demand, Attempt and Worker.
It uses distinct native UUID keys, typed priority/pause/outcome/failure
attributes, nullable timestamps and explicit predecessor, assignment,
demand and worker relationships. Work and dispatch identity are distinct
from relational keys. A saved job type remains extensible text so older
or unknown jobs retain the same dispatch behavior. The ledger owns
administrative state; each department owns its versioned input and result
payload. Operations stores and reads this boundary as lexical JSON; it
does not convert opaque payloads to an internal object map.

`admission.rs` handles coalescence and demand identity; `execution.rs`
handles claims, authority and completion; `workers.rs` observes OS
processes separately from leases; `status.rs` holds typed read projections;
`operations.rs` coordinates cancellation, pause and retry. The CLI
serializes named status results. Assignment offer, claim candidate,
locked/active Assignment, Worker and ledger results are named. Transition
refusals are typed causes with the previous CLI messages.

The claim takes the same sequence turn and Assignment lock, checks
readiness **after** finding the oldest pending Demand, and uses the same
subsequent READ COMMITTED statements to reap expired Attempts and
conditionally insert the winner. Admission retains partial-index
inference and byte-exact conflict checking. Completion still consumes
`old.follow_up`, settles from one PostgreSQL statement snapshot and
rolls back if the final Attempt fence loses. No trigger, migration,
priority, retry limit, or scheduling policy changed.

## Migration debt and enforcement

The baseline had 34 Operations/CLI SQL calls and 67 other application
calls. The converted Operations and its CLI have no raw-call exceptions.
The [debt ledger](../tests/persistence_sql_debt.json) tracks the remaining
67 exact macro invocations and their seven imports by file and fingerprint,
plus 16 unmodeled tables. Raw DDL stays in `database/migrations/`. The
derived Assignment phase view and sequence are database objects, not
additional persistent entities.

| Owner | SQL calls | Relational and typing debt |
|---|---:|---|
| Integration / Discovery (`integration.rs`, `integration/external.rs`) | 23 | Inputs, runs, discovery items and external pin. String UUIDs and anonymous join rows; typed job structs already exist where workers decode a Demand. Standardize typed binding, phase/outcome causes and externally opaque continuation. |
| Acquisition | 11 | Acquisition rows link run/source, Assignment, Vault and transaction. String identifiers and tuples in joined reads; plugin and preservation results still use generic JSON maps. Keep the authority cutover separate. |
| Broadcast | 20 | Broadcasts, selections, entries, reserved names. Several anonymous multi-column rows and JSON selection/report state; model frozen graph and per-entry outcome first. |
| Catalogue / Stashes | 6 | Sources, Stashes and Stash–Input membership. The last is a relation, not an arbitrary JSON attribute. Untyped pages are presentation debt; writes include relational set operations. |
| Preservation projection | 5 | Inventory-backed Item rows, version pins and incidents; PostgreSQL is a rebuildable projection. Replace projection payloads/tuples with named rows independently of physical Vault evidence. |
| Plugin HTTP | 2 | Per-origin cooldown. Native time/newtype origin and typed throttle outcome; keep grant config and secrets outside the relational model. |

`python3 -B tests/persistence_architecture.py [BASE_REVISION]` checks direct
raw entry points, SQL-like literals/fragments and model declarations for
recognized table DDL. CI compares against the PR base, so adding a debt
fingerprint or a new unmodeled table fails even if the ledger is edited.
Removing a violation requires removing its entry. The source check is
lexical, rather than a Rust type checker or whole-program taint analyzer.
PostgreSQL fixtures are outside application code.

## Verification

```sh
cargo build --locked
cargo test --workspace --locked --all-features
cargo clippy --workspace --locked --all-targets --all-features -- -D warnings
python3 -B tests/persistence_architecture.py a761631
python3 -B tests/persistence_acceptance.py
```

The last command starts disposable PostgreSQL 18. It independently checks
extension SQL and binding order, real partial-index and conditional conflict
behavior, insert-select, locked-row skipping, old/new values and rollback
of a CTE update. Core's test checks exact saved JSON, live renewal, expiry
and takeover, the typed authority refusal, effect rollback, rejected
duplicate completion and the Assignment–Demand model relation. Existing
process suites independently observe concurrency, priority, routine-turn
fairness, cancellation, retry, follow-up and ledger state at 80,000 jobs.

## Focused custody review (no implementation change)

1. **Preparation limits and collection need to agree before production.**
   `storage.rs` prepares a new UUID directory under a shared lock for every
   invocation. The grant bounds one copy; nothing caps total preparations
   or enforces an aggregate allowance. `journal.rs` stops collecting when
   directory enumeration exceeds 8,192 entries, before deleting any of
   them. A collection bound can thus block reclamation. Add enforced
   admission and a bounded, resumable sweep of proven-unreferenced entries
   together, and test the boundary before enabling production writers.
2. **Control can be starved by preparation verification or clients.**
   `custody.rs` has eight shared connection slots; accepted connections
   can each hash a large payload in `spawn_blocking`. Its five-second read
   timeout is per blocking read, not an absolute frame deadline. Renewal,
   revocation and cancellation share those slots, and shutdown drains
   them. Preserve the proof's final grant check, and verify control
   progress under saturated data-plane calls before integration.
3. **Type the authority and outcome boundary before adding callers.**
   The private lifetime lock and final active-grant recheck are sound
   controls for cooperating processes. But scope, Attempt, incarnation,
   preparation and receipt identities are interchangeable `Uuid`s.
   `Journal::commit` also takes an uncorrelated optional deadline and
   assumes its scope was checked. Responses flatten stale authority,
   conflicts, quarantine and uncertain installation into strings. Give
   callers distinct IDs and typed refusals/unknown outcomes; carry renewal
   timing with the authorized transition. Retain exactly the current
   fsync, replay and uncertainty behavior in that refactor.
4. **Recovery is bounded by counts, with no bounded startup I/O budget.**
   Replay opens up to 512 scope directories and scans up to 4,096 records
   each. It rehashes referenced accepted payloads before listening and
   keeps accepted metadata and scope handles resident. It safely
   quarantines damage, and cleanup fails closed while a prefix is
   unknown. Measure readiness, memory and descriptor pressure using
   realistic retained histories before deciding on compaction or indexed
   replay. This review does not relax eager verification or alter the
   durability claims in the [custody proof](acquisition-custody-authority.md).
