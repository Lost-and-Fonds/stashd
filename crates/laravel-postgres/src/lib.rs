//! PostgreSQL clauses missing from Laravel Rust 0.1.4. Read queries and
//! expressions are compiled by Laravel; execution uses its connection,
//! parameter binding and row decoding.

mod statement;

pub use statement::{Insert, Statement, Update};

use laravel::db::sqlx::AssertSqlSafe;
use laravel::db::{
    self, Builder, Condition, Driver, Expr, IntoExpr, IntoSelections, Selection, Source,
};
use laravel::{Error, Result};

const PROJECTION: &str = "__laravel_pg_projection";

fn check(driver: Driver) -> Result<()> {
    if driver != Driver::Postgres {
        return Err(Error::msg("This builder extension requires PostgreSQL"));
    }
    Ok(())
}

fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

#[derive(Default)]
struct Sql {
    text: String,
    bindings: Vec<db::Value<'static>>,
}

impl Sql {
    fn push(&mut self, text: &str) {
        self.text.push_str(text);
    }

    fn select<M>(&mut self, builder: &Builder<M>) -> Result<()> {
        self.append(builder.to_sql()?, |text| Some(text))
    }

    fn projection(&mut self, columns: impl IntoSelections) -> Result<()> {
        let projection = db::table(PROJECTION).select(columns);
        self.append(projection.to_sql()?, |text| {
            text.strip_prefix("select ")?.strip_suffix(concat!(
                " from \"",
                "__laravel_pg_projection",
                "\""
            ))
        })
    }

    fn expression(&mut self, expr: impl IntoExpr) -> Result<()> {
        self.projection([Selection::from(expr.into_expr())])
    }

    fn append(&mut self, sql: db::Sql, fragment: impl FnOnce(&str) -> Option<&str>) -> Result<()> {
        let text = fragment(sql.text())
            .ok_or_else(|| Error::msg("Unrecognized Laravel SQL projection"))?;
        let offset = self.bindings.len();
        rebase(&mut self.text, text, offset, sql.bindings().len())?;
        self.bindings.extend_from_slice(sql.bindings());
        Ok(())
    }
}

// A Laravel-generated fragment contains quoted identifiers and numbered
// parameters. Only the subset we can rebase safely is accepted. In
// particular, opaque SQL with comments, dollar quotes or backslash escapes
// cannot be spliced, and the native bindings must account for every placeholder.
fn rebase(output: &mut String, sql: &str, offset: usize, count: usize) -> Result<()> {
    use std::fmt::Write as _;
    let mut tokens = sql.char_indices().peekable();
    let mut last = 0;
    let mut quote = None;
    let mut seen = vec![false; count];
    let unsupported = || Error::msg("Cannot safely compose this PostgreSQL fragment");
    while let Some((index, ch)) = tokens.next() {
        if let Some(delimiter) = quote {
            if ch == delimiter {
                if tokens.next_if(|(_, ch)| *ch == delimiter).is_none() {
                    quote = None;
                }
            } else if ch == '\\' && delimiter == '\'' {
                return Err(unsupported());
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '-' if tokens.peek().is_some_and(|(_, ch)| *ch == '-') => return Err(unsupported()),
            '/' if tokens.peek().is_some_and(|(_, ch)| *ch == '*') => return Err(unsupported()),
            '$' => {
                let mut end = index + 1;
                while let Some((position, _)) = tokens.next_if(|(_, digit)| digit.is_ascii_digit())
                {
                    end = position + 1;
                }
                let parameter: usize = sql[index + 1..end].parse().map_err(|_| unsupported())?;
                if !(1..=count).contains(&parameter) {
                    return Err(unsupported());
                }
                seen[parameter - 1] = true;
                output.push_str(&sql[last..index]);
                write!(output, "${}", offset + parameter).expect("writing into a String");
                last = end;
            }
            _ => {}
        }
    }
    if quote.is_some() || seen.contains(&false) {
        return Err(unsupported());
    }
    output.push_str(&sql[last..]);
    Ok(())
}

fn raw_unbound(sql: Sql) -> Result<db::Raw> {
    if !sql.bindings.is_empty() {
        return Err(Error::msg(
            "This Laravel fragment extension requires a binding-free expression",
        ));
    }
    Ok(db::raw!(AssertSqlSafe(sql.text)))
}

/// Use a binding-free correlated Laravel query as a `LATERAL` source.
pub fn lateral<M>(query: &Builder<M>, alias: &str) -> Result<Source> {
    check(db::default_connection()?.driver())?;
    let mut sql = Sql::default();
    sql.push("lateral (");
    sql.select(query)?;
    sql.push(") as ");
    sql.push(&ident(alias));
    Ok(raw_unbound(sql)?.into())
}

/// Structured `SELECT` without a `FROM` clause.
pub fn select(columns: impl IntoSelections) -> Result<Statement> {
    check(db::default_connection()?.driver())?;
    let mut sql = Sql::default();
    sql.push("select ");
    sql.projection(columns)?;
    Ok(Statement::read(sql))
}

/// Compile a native read for explicit transaction execution.
pub fn compile<M>(builder: &Builder<M>) -> Result<Statement> {
    check(db::default_connection()?.driver())?;
    let mut sql = Sql::default();
    sql.select(builder)?;
    Ok(Statement::read(sql))
}

/// Serialize writes to these tables, preserving the caller's lock order.
pub fn share_row_exclusive(tables: &[&str]) -> Result<Statement> {
    check(db::default_connection()?.driver())?;
    if tables.is_empty() {
        return Err(Error::msg("Table lock requires at least one relation"));
    }
    let mut sql = Sql::default();
    sql.push("lock table ");
    statement::names(&mut sql, tables);
    sql.push(" in share row exclusive mode");
    Ok(Statement::write(sql))
}

/// Keep the first row of each group in the native query's order.
pub fn distinct_on<M>(
    query: &Builder<M>,
    keys: impl IntoIterator<Item = impl IntoExpr>,
) -> Result<Statement> {
    check(db::default_connection()?.driver())?;
    let keys: Vec<Selection> = keys.into_iter().map(|key| key.into_expr().into()).collect();
    if keys.is_empty() {
        return Err(Error::msg("DISTINCT ON requires at least one expression"));
    }
    let mut sql = Sql::default();
    sql.push("select distinct on (");
    sql.projection(keys)?;
    sql.push(") ");
    sql.append(query.to_sql()?, |text| {
        text.strip_prefix("select ")
            .filter(|body| !body.starts_with("distinct "))
    })?;
    Ok(Statement::read(sql))
}

/// Waiting policy for a relation-specific `NO KEY UPDATE` lock.
#[derive(Clone, Copy)]
pub enum Wait {
    Block,
    SkipLocked,
}

/// Finalize a Laravel select with `FOR NO KEY UPDATE OF relation`.
pub trait SelectExt {
    fn no_key_update_of(&self, relation: &str, wait: Wait) -> Result<Statement>;
}

/// Project a model-scoped query into named rows rather than partial models.
pub trait ProjectExt {
    fn project(self, columns: impl IntoSelections) -> Builder;
}

impl<M: laravel::model::Model> ProjectExt for Builder<M> {
    fn project(self, columns: impl IntoSelections) -> Builder {
        self.select_column(M::META.key).select(columns)
    }
}

impl<M> SelectExt for Builder<M> {
    fn no_key_update_of(&self, relation: &str, wait: Wait) -> Result<Statement> {
        check(db::default_connection()?.driver())?;
        let mut sql = Sql::default();
        sql.select(self)?;
        sql.push(" for no key update of ");
        sql.push(&ident(relation));
        if matches!(wait, Wait::SkipLocked) {
            sql.push(" skip locked");
        }
        Ok(Statement::write(sql))
    }
}

/// Built-in expressions with special SQL syntax, or an ordinary function
/// identified by name. Names are identifiers, never SQL fragments.
#[derive(Clone, Copy)]
pub enum Function<'a> {
    Greatest,
    Coalesce,
    Named(&'a str),
}

fn arguments(sql: &mut Sql, columns: impl IntoSelections) -> Result<()> {
    sql.push("(");
    let columns = columns.into_selections();
    if !columns.is_empty() {
        sql.projection(columns)?;
    }
    sql.push(")");
    Ok(())
}

fn function_name(function: Function<'_>) -> String {
    match function {
        Function::Greatest => "greatest".into(),
        Function::Coalesce => "coalesce".into(),
        Function::Named(name) => ident(name),
    }
}

/// Build a native builder expression from a binding-free function call.
pub fn call(function: Function<'_>, args: impl IntoSelections) -> Result<Expr> {
    let mut sql = Sql::default();
    sql.push(&function_name(function));
    arguments(&mut sql, args)?;
    Ok(raw_unbound(sql)?.into())
}

/// Build a regular zero-argument function.
pub fn function(name: &str) -> Expr {
    db::raw!(AssertSqlSafe(format!("{}()", ident(name)))).into()
}

/// `clock_timestamp()`, which can advance within a statement or transaction.
pub fn clock() -> Expr {
    function("clock_timestamp")
}

/// `statement_timestamp()`, fixed at the current statement's start.
pub fn statement_clock() -> Expr {
    function("statement_timestamp")
}

/// Add a bound number of milliseconds to the current database wall clock.
pub fn clock_after_milliseconds(milliseconds: i64) -> Expr {
    db::raw!("clock_timestamp() + {milliseconds} * interval '1 millisecond'").into()
}

/// A single unit interval. Multiplication uses Laravel's arithmetic expressions.
pub fn second() -> Expr {
    db::raw!("interval '1 second'").into()
}

/// Convert a binding-free timestamp expression to Unix milliseconds, rounded up.
pub fn epoch_milliseconds_ceil(timestamp: impl IntoExpr) -> Result<Expr> {
    let mut sql = Sql::default();
    sql.push("ceil(extract(epoch from ");
    sql.expression(timestamp)?;
    sql.push(") * 1000)::bigint");
    Ok(raw_unbound(sql)?.into())
}

/// A database sequence value. The sequence name is a bound value, not SQL.
pub fn next_value(sequence: &str) -> Expr {
    db::raw!("nextval({sequence}::text::regclass)").into()
}

/// The later of a database-clock offset and an optional Unix epoch timestamp.
pub fn latest_clock_or_unix_milliseconds(seconds: i64, milliseconds: Option<i64>) -> Expr {
    db::raw!("greatest(clock_timestamp() + {seconds} * interval '1 second', to_timestamp({milliseconds}::bigint / 1000.0))").into()
}

/// The lexical PostgreSQL `json` type, not normalizing `jsonb`.
pub fn json_text(text: Option<&str>) -> Expr {
    db::raw!("{text}::text::json").into()
}

/// Fixed PostgreSQL cast targets for expressions.
#[derive(Clone, Copy)]
pub enum Cast {
    Text,
    Double,
}

/// Cast a native binding-free expression.
pub fn cast(value: impl IntoExpr, target: Cast) -> Result<Expr> {
    let mut sql = Sql::default();
    sql.push("cast(");
    sql.expression(value)?;
    sql.push(match target {
        Cast::Text => " as text)",
        Cast::Double => " as double precision)",
    });
    Ok(raw_unbound(sql)?.into())
}

/// Build a conditional value from binding-free native nodes.
pub fn case(condition: Condition, yes: impl IntoExpr, no: impl IntoExpr) -> Result<Expr> {
    let mut sql = Sql::default();
    sql.push("case when ");
    sql.expression(condition)?;
    sql.push(" then ");
    sql.expression(yes)?;
    sql.push(" else ");
    sql.expression(no)?;
    sql.push(" end");
    Ok(raw_unbound(sql)?.into())
}

/// SQL NULL; PostgreSQL infers its type from the enclosing expression.
pub fn null() -> Expr {
    db::raw!("null").into()
}

/// A fixed integer literal for expressions that must be binding-free.
pub fn integer(value: i64) -> Expr {
    db::raw!(AssertSqlSafe(format!("({value})"))).into()
}

/// A PostgreSQL text literal, escaped by Laravel using the active dialect.
pub fn text_literal(value: &str) -> Result<Expr> {
    let connection = db::default_connection()?;
    check(connection.driver())?;
    Ok(db::raw!(connection.escape(value)?).into())
}

/// Extract a JSON object field as text from a binding-free expression.
pub fn json_field(value: impl IntoExpr, field: &str) -> Result<Expr> {
    json_extract(value, field, " ->> ")
}

/// Extract a JSON object field without converting the result to text.
pub fn json_value(value: impl IntoExpr, field: &str) -> Result<Expr> {
    json_extract(value, field, " -> ")
}

fn json_extract(value: impl IntoExpr, field: &str, operator: &str) -> Result<Expr> {
    let mut sql = Sql::default();
    sql.push("(");
    sql.expression(value)?;
    sql.push(operator);
    sql.expression(text_literal(field)?)?;
    sql.push(")");
    Ok(raw_unbound(sql)?.into())
}

/// A `json_build_object` with literal keys and binding-free Laravel expressions.
pub fn json_object<const N: usize>(fields: [(&str, Expr); N]) -> Result<Expr> {
    let connection = db::default_connection()?;
    check(connection.driver())?;
    let mut sql = Sql::default();
    sql.push("json_build_object(");
    for (index, (key, value)) in fields.into_iter().enumerate() {
        if index > 0 {
            sql.push(", ");
        }
        sql.push(connection.escape(key)?.as_str());
        sql.push(", ");
        sql.expression(value)?;
    }
    sql.push(")");
    Ok(raw_unbound(sql)?.into())
}

/// Ordered aggregate over a binding-free expression and ordering column.
pub fn json_agg(value: impl IntoExpr, order_column: &str) -> Result<Expr> {
    let mut sql = Sql::default();
    sql.push("json_agg(");
    sql.expression(value)?;
    sql.push(" order by ");
    sql.expression(db::col(order_column))?;
    sql.push(")");
    Ok(raw_unbound(sql)?.into())
}

#[cfg(test)]
mod tests {
    use super::rebase;

    #[test]
    fn placeholders_rebase_only_outside_quoted_tokens() {
        let mut rendered = String::new();
        rebase(&mut rendered, r#""a$1""b", 'x''$2', $2, $1, $1"#, 3, 2).unwrap();
        assert_eq!(rendered, r#""a$1""b", 'x''$2', $5, $4, $4"#);
        for input in [
            "$0",
            "$2",
            "-- $1",
            "/* $1 */",
            "$$ $1 $$",
            "'unterminated",
            "'$1'",
        ] {
            assert!(rebase(&mut String::new(), input, 1, 1).is_err(), "{input}");
        }
    }
}
