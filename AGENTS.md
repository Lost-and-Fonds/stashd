# Stashd Rust Core agent instructions

## Architecture and evidence

Start with the [implementation brief](docs/implementation.md) and its current
source map. Read the applicable runtime profile and acceptance evidence before
changing a boundary. For frontend or application HTTP API work, read the
[frontend reconciliation](docs/frontend-reconciliation.md) before introducing
UI or API functionality. Reuse the existing frontend and implement the
Rust-native application contract; PHP is a deprecated reference, not a second
actively developed frontend. The early milestones, custody plans and superseded parts
of [the decisions record](docs/decisions.md) retain historical evidence; they
do not override the ratified architecture, the published Plugin API or these
model-first persistence rules.

Use [coverage](docs/coverage.md) to distinguish implemented behavior, recorded
verification and remaining obligations. A code/contract discrepancy is a gap
to report and resolve, not permission to weaken the contract. Do not describe
a historical test result as a check performed for the current change.

## Database access and modelling

### Models first

Persistent relational entities must have properly typed models using Laravel Rust's modelling facilities.

Use model relationships, typed attributes, domain-specific identifiers and model-backed queries rather than manually hydrating anonymous tuples or generic JSON values.

### No SQL strings in application code

SQL strings are prohibited outside dedicated query-builder implementations and database schema definitions.

This includes parameterised SQL, compile-time-checked SQL macros and SQL fragments embedded in otherwise structured queries.

Application code must express database operations through models and structured, composable query builders.

### Extend the abstraction

If the existing query builder cannot express a required operation:

1. Investigate the framework's existing extension mechanisms.
2. Extend the query builder with a typed, composable operation.
3. Test the generated SQL, parameter bindings and actual PostgreSQL semantics.
4. Use the extended interface from application code.
5. Consider contributing generally useful extensions upstream to Laravel Rust.

Examples include PostgreSQL-specific locking, lateral joins, conditional conflict handling, CTEs, database expressions and atomic state transitions.

Do not bypass the query builder because a raw SQL query would be quicker to implement.

SQL generation belongs inside dedicated query-builder implementations. Domain-specific SQL strings must not be disguised as reusable abstractions by moving them into repository methods, model methods, constants or external SQL files.

### Preserve database semantics

The abstraction must preserve the exact transactional, concurrency, locking and performance characteristics required by Stashd.

Do not replace an atomic database operation with multiple application-side operations merely to satisfy the abstraction.

### Framework first

Prefer extending Laravel Rust over maintaining a parallel ORM or database abstraction within Stashd.

Any decision not to use an applicable framework facility requires explicit justification.

### Verification

Enforce these constraints through automated architectural checks wherever practical. Existing violations are technical debt to be eliminated, not precedent for introducing new violations.
