# Laravel PostgreSQL builder extensions

This crate consumes the unchanged published `laravel-rust = 0.1.4`. It
extends the public builder and model APIs for PostgreSQL clauses that the
release cannot express. It has no Stashd models, table names, or policy.

- `ProjectExt` uses `select_column` to preserve a model's query scope while
  projecting named rows rather than partially hydrated models.
- `SelectExt` adds a targeted `NO KEY UPDATE` lock; `lateral` takes a
  correlated Laravel query with no bindings. `distinct_on` keeps the first
  row in each ordered group and can feed `INSERT … SELECT`.
- `share_row_exclusive` takes an ordered set of PostgreSQL table locks.
- `Insert` and `Update` take Laravel models, columns, expressions and
  conditions. They add partial conflict targets, conditional upserts,
  uniform value batches and `ON CONFLICT DO NOTHING`, `INSERT … SELECT`,
  `RETURNING` including PostgreSQL 18 `old`/`new`, and updates from a CTE.
  Ordinary model reads and updates remain native.
- Expressions cover database clocks, exact intervals, sequences, casts,
  conditional values, ceiling-rounded epoch milliseconds, JSON field
  extraction and ordered JSON aggregation. Existing Laravel
  arithmetic, `EXISTS`, `excluded`, NULL predicates and bound values are
  used directly.

The library renders with the default PostgreSQL connection. It executes on
that connection or a caller-supplied PostgreSQL transaction; it never opens
an independent connection to finish an atomic operation. Identifiers are
quoted and values are bound through Laravel. Native fragment extraction
checks the projection wrapper. Placeholder composition rejects SQL comments,
dollar quotes, backslash escapes and unaccounted parameters. The current
`lateral` and scalar-call insertion points require binding-free nodes because
Laravel's public `Raw` constructor cannot embed a dynamic fragment together
with its ordered bindings. Whole statements can combine bound fragments.

These restrictions cover the reference conversion. They are an explicit
limit of the bridge, not a reason to fall back to application SQL. Replace
it with native clauses or an upstream structured fragment hook before
expanding it to less restricted SQL. See
[Core's persistence audit](../../docs/persistence-foundations.md).
