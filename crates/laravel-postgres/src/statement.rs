use laravel::db::sqlx::AssertSqlSafe;
use laravel::db::{
    self, AnyQuery, AnyTransaction, Builder, Condition, Expr, IntoExpr, IntoSelections, Selection,
};
use laravel::model::{Column, ComparableTo, Model};
use laravel::{Error, Result};

use super::{Sql, check, ident};

/// A compiled statement and its Laravel bindings.
pub struct Statement {
    sql: Sql,
    writer: bool,
}

impl Statement {
    pub(super) fn read(sql: Sql) -> Self {
        Self { sql, writer: false }
    }

    pub(super) fn write(sql: Sql) -> Self {
        Self { sql, writer: true }
    }

    pub fn sql(&self) -> &str {
        &self.sql.text
    }

    pub fn bindings(&self) -> &[db::Value<'static>] {
        &self.sql.bindings
    }

    /// Execute on the specific transaction, not the ambient connection.
    pub fn on<'a>(self, tx: &'a mut AnyTransaction<'_>) -> Result<AnyQuery<'a>> {
        check(tx.driver())?;
        Ok(Self::bind(
            tx.query(AssertSqlSafe(self.sql.text)),
            self.sql.bindings,
        ))
    }

    /// Execute on the default connection, routing writes and locks to the writer.
    pub fn query(self) -> Result<AnyQuery<'static>> {
        let connection = db::default_connection()?;
        check(connection.driver())?;
        let query = connection.query(AssertSqlSafe(self.sql.text));
        let query = if self.writer {
            query.use_write_connection()
        } else {
            query
        };
        Ok(Self::bind(query, self.sql.bindings))
    }

    fn bind<'a>(mut query: AnyQuery<'a>, bindings: Vec<db::Value<'static>>) -> AnyQuery<'a> {
        for value in bindings {
            query = query.bind(value);
        }
        query
    }
}

/// An insert ordered by its destination columns. The table is supplied by
/// the Laravel model, and source expressions by Laravel's builder.
pub struct Insert<M> {
    columns: Vec<&'static str>,
    values: Vec<Selection>,
    additional_rows: Vec<Vec<Selection>>,
    model: std::marker::PhantomData<M>,
}

impl<M: Model> Insert<M> {
    pub fn new() -> Self {
        Self {
            columns: Vec::new(),
            values: Vec::new(),
            additional_rows: Vec::new(),
            model: std::marker::PhantomData,
        }
    }

    pub fn value<T>(self, column: Column<M, T>, value: impl ComparableTo<T>) -> Self {
        self.expression(column, value.into_expr())
    }

    pub fn expression<T>(mut self, column: Column<M, T>, value: Expr) -> Self {
        self.columns.push(column.name());
        self.values.push(value.into());
        self
    }

    fn target(columns: &[&str]) -> Result<Sql> {
        check(db::default_connection()?.driver())?;
        if columns.is_empty() {
            return Err(Error::msg("PostgreSQL extension insert requires columns"));
        }
        let mut sql = Sql::default();
        sql.push("insert into ");
        sql.push(&ident(M::META.table));
        sql.push(" (");
        names(&mut sql, columns);
        sql.push(") ");
        Ok(sql)
    }

    /// Combine uniform rows into one statement, so conflict handling covers the whole batch.
    pub fn batch(rows: impl IntoIterator<Item = Self>) -> Result<Option<Self>> {
        let mut rows = rows.into_iter();
        let Some(mut first) = rows.next() else {
            return Ok(None);
        };
        for row in rows {
            if row.columns != first.columns {
                return Err(Error::msg("Batch insert rows must have the same columns"));
            }
            first.additional_rows.push(row.values);
            first.additional_rows.extend(row.additional_rows);
        }
        Ok(Some(first))
    }

    fn write_values(self) -> Result<Sql> {
        let mut sql = Self::target(&self.columns)?;
        sql.push("values (");
        sql.projection(self.values)?;
        for row in self.additional_rows {
            if row.len() != self.columns.len() {
                return Err(Error::msg("Batch insert rows must have the same columns"));
            }
            sql.push("), (");
            sql.projection(row)?;
        }
        sql.push(")");
        Ok(sql)
    }

    pub fn statement(self) -> Result<Statement> {
        Ok(Statement::write(self.write_values()?))
    }

    pub fn ignore_conflicts(self) -> Result<Statement> {
        let mut sql = self.write_values()?;
        sql.push(" on conflict do nothing");
        Ok(Statement::write(sql))
    }

    pub fn returning(self, returning: impl IntoSelections) -> Result<Statement> {
        finish(self.write_values()?, returning)
    }

    /// Insert a Laravel SELECT's rows and return a projection.
    pub fn from_select<N>(
        columns: &[&str],
        source: &Builder<N>,
        returning: impl IntoSelections,
    ) -> Result<Statement> {
        Self::from_query(columns, super::compile(source)?, returning)
    }

    /// Insert a read statement compiled by a PostgreSQL select extension.
    pub fn from_query(
        columns: &[&str],
        source: Statement,
        returning: impl IntoSelections,
    ) -> Result<Statement> {
        if source.writer {
            return Err(Error::msg("INSERT source must be a read statement"));
        }
        let mut sql = Self::target(columns)?;
        sql.text.push_str(&source.sql.text);
        sql.bindings = source.sql.bindings;
        finish(sql, returning)
    }

    /// Infer an optional partial-index predicate and optionally qualify the
    /// conflicting-row update, independently of the index predicate.
    pub fn conflict_update(
        self,
        unique: &[&str],
        index: Option<Condition>,
        changes: Update<M>,
        returning: impl IntoSelections,
    ) -> Result<Statement> {
        if unique.is_empty() {
            return Err(Error::msg("Conflict target requires key columns"));
        }
        let mut sql = self.write_values()?;
        sql.push(" on conflict (");
        names(&mut sql, unique);
        sql.push(")");
        if let Some(index) = index {
            let initial = sql.bindings.len();
            filter(&mut sql, Some(index))?;
            if sql.bindings.len() != initial {
                return Err(Error::msg("Partial-index predicates cannot bind values"));
            }
        }
        sql.push(" do update set ");
        changes.write_assignments(&mut sql)?;
        filter(&mut sql, changes.filter)?;
        finish(sql, returning)
    }
}

impl<M: Model> Default for Insert<M> {
    fn default() -> Self {
        Self::new()
    }
}

/// Column assignments and a Laravel predicate for a PostgreSQL UPDATE.
pub struct Update<M> {
    assignments: Vec<(&'static str, laravel::db::Expr)>,
    filter: Option<Condition>,
    model: std::marker::PhantomData<M>,
}

impl<M: Model> Update<M> {
    pub fn new() -> Self {
        Self {
            assignments: Vec::new(),
            filter: None,
            model: std::marker::PhantomData,
        }
    }

    pub fn set<T>(self, column: Column<M, T>, value: impl ComparableTo<T>) -> Self {
        self.expression(column, value.into_expr())
    }

    pub fn expression<T>(mut self, column: Column<M, T>, value: Expr) -> Self {
        self.assignments.push((column.name(), value));
        self
    }

    pub fn filter(mut self, condition: Condition) -> Self {
        self.filter = Some(match self.filter {
            Some(prior) => prior & condition,
            None => condition,
        });
        self
    }

    fn write_assignments(&self, sql: &mut Sql) -> Result<()> {
        if self.assignments.is_empty() {
            return Err(Error::msg(
                "PostgreSQL extension update requires assignments",
            ));
        }
        for (index, (column, value)) in self.assignments.iter().enumerate() {
            if index > 0 {
                sql.push(", ");
            }
            sql.push(&ident(column));
            sql.push(" = ");
            sql.expression(value.clone())?;
        }
        Ok(())
    }

    fn write_update(self, sql: &mut Sql, from: Option<&str>) -> Result<()> {
        sql.push("update ");
        sql.push(&ident(M::META.table));
        sql.push(" set ");
        self.write_assignments(sql)?;
        if let Some(from) = from {
            sql.push(" from ");
            sql.push(&ident(from));
        }
        filter(sql, self.filter)
    }

    pub fn statement(self) -> Result<Statement> {
        check(db::default_connection()?.driver())?;
        let mut sql = Sql::default();
        self.write_update(&mut sql, None)?;
        Ok(Statement::write(sql))
    }

    /// Return a native projection of updated rows, including OLD and NEW on PostgreSQL 18.
    pub fn returning(self, columns: impl IntoSelections) -> Result<Statement> {
        finish(self.statement()?.sql, columns)
    }

    /// Update using a CTE consisting of a single projected row.
    pub fn from_cte_projection(
        self,
        name: &str,
        columns: impl IntoSelections,
    ) -> Result<Statement> {
        let source = super::select(columns)?;
        let mut sql = Sql {
            text: String::new(),
            bindings: source.sql.bindings,
        };
        sql.push("with ");
        sql.push(&ident(name));
        sql.push(" as (");
        sql.push(&source.sql.text);
        sql.push(") ");
        self.write_update(&mut sql, Some(name))?;
        Ok(Statement::write(sql))
    }

    /// Return a conditional projection, including OLD or NEW on PostgreSQL 18.
    pub fn returning_case(
        self,
        condition: Condition,
        yes: impl IntoExpr,
        no: impl IntoExpr,
    ) -> Result<Statement> {
        check(db::default_connection()?.driver())?;
        let mut sql = Sql::default();
        self.write_update(&mut sql, None)?;
        sql.push(" returning case when ");
        sql.expression(condition)?;
        sql.push(" then ");
        sql.expression(yes)?;
        sql.push(" else ");
        sql.expression(no)?;
        sql.push(" end");
        Ok(Statement::write(sql))
    }
}

impl<M: Model> Default for Update<M> {
    fn default() -> Self {
        Self::new()
    }
}

fn filter(sql: &mut Sql, condition: Option<Condition>) -> Result<()> {
    if let Some(condition) = condition {
        sql.push(" where ");
        sql.expression(condition)?;
    }
    Ok(())
}

pub(super) fn names(sql: &mut Sql, columns: &[&str]) {
    for (index, column) in columns.iter().enumerate() {
        if index > 0 {
            sql.push(", ");
        }
        sql.push(&ident(column));
    }
}

fn finish(mut sql: Sql, returning: impl IntoSelections) -> Result<Statement> {
    let returning = returning.into_selections();
    if !returning.is_empty() {
        sql.push(" returning ");
        sql.projection(returning)?;
    }
    Ok(Statement::write(sql))
}
