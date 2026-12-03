"""Require structured application queries and a Laravel model for each persistent table."""

from pathlib import Path
import re
import sys


ROOT = Path(__file__).resolve().parents[1]
TOKEN = re.compile(
    r'(?P<raw>(?:br|cr|r)(?P<hash>#{0,255})".*?"(?P=hash))'
    r'|(?P<string>(?:b|c)?"(?:\\.|[^"\\])*")'
    r"|(?P<char>(?:b)?'(?:\\.|[^'\\\n])')"
    r'|(?P<word>[A-Za-z_][A-Za-z_0-9]*)|(?P<other>\S)',
    re.DOTALL,
)
COMMENT = re.compile(r"/\*|\*/")
SQL = re.compile(
    r"^\s*(?:(?:select|values|returning)\s|values\s*\(|"
    r"with\s+(?:recursive\s+)?[\"\w]+\s*(?:\([^)]*\)\s*)?as\b|"
    r"(?:insert\s+into|delete\s+from|update\s+[\".\w]+\s+set|merge\s+into|"
    r"(?:create|alter|drop)\s+(?:(?:or\s+replace|unique|unlogged|temp(?:orary)?|materialized)\s+)*"
    r"(?:table|view|index|function|sequence|schema|type|trigger)|"
    r"(?:truncate|lock)\s+table|copy\s+[\"\w]+|"
    r"for\s+(?:no\s+key\s+)?update|on\s+conflict|order\s+by|group\s+by|"
    r"(?:cross|left|right|inner|full)\s+join)\b)|::(?:uuid|text|jsonb?|bigint|regclass|timestamptz)\b",
    re.IGNORECASE,
)
RAW_MACROS = {"query", "query_as", "query_scalar", "raw", "__db_raw", "__db_query", "sql"}
QUERY_APIS = {"query", "query_as", "query_scalar"}
RAW_APIS = {"raw_sql", "select_raw", "where_raw", "order_by_raw", "group_by_raw",
            "having_raw", "unprepared", "execute_unprepared", "AssertSqlSafe", "Raw", "SqlSafeStr", "SqlStr",
            "__verbatim", "__finish_template", "__sql", "__db_raw", "__db_query", "sqlx"}
TABLE_DDL = re.compile(
    r'\bcreate\s+(?:unlogged\s+)?table\s+(?:if\s+not\s+exists\s+)?'
    r'(?:"?[a-z]\w*"?\s*\.\s*)?"?([a-z]\w*)', re.I
)
SCHEMA_CREATE = re.compile(r'\. create \( "([a-z]\w*)"')
BUILDER = {"crates/laravel-postgres/src/lib.rs", "crates/laravel-postgres/src/statement.rs"}


def tokens(source):
    result = []
    offset = 0
    while match := TOKEN.search(source, offset):
        start = match.start()
        if source.startswith("//", start):
            offset = source.find("\n", start)
            if offset == -1:
                break
        elif source.startswith("/*", start):
            depth = 1
            for comment in COMMENT.finditer(source, start + 2):
                depth += 1 if comment[0] == "/*" else -1
                if depth == 0:
                    offset = comment.end()
                    break
            else:
                raise ValueError("unclosed Rust comment")
        else:
            result.append((match[0], start, match.lastgroup in {"string", "raw"}))
            offset = match.end()
    return result


def findings(source):
    lexed = tokens(source)
    text = [token[0] for token in lexed] + ["", "", ""]
    for i, (word, offset, string) in enumerate(lexed):
        kind = None
        if word in RAW_MACROS and text[i + 1] == "!":
            kind = "raw SQL macro"
        elif word in RAW_APIS or (
            word in QUERY_APIS and (
                text[i + 1] == "(" and text[i + 2] != ")"
                or text[i + 1:i + 4] == [":", ":", "<"]
            )
        ):
            kind = "raw SQL entry point"
        elif word == "use" and text[i + 1] not in {"<", "("}:
            end = text.index(";", i + 1)
            importing = set(text[i + 1:end])
            if "db" in importing and importing & (QUERY_APIS | RAW_MACROS | {"*"}):
                kind = "raw SQL or wildcard database import"
        elif string and SQL.search(word[word.index('"') + 1:]):
            kind = "SQL literal/fragment"
        elif word in {"include", "include_str", "include_bytes"} and text[i + 1] == "!":
            literal = text[i + 3]
            if re.search(r'\.sql"', literal, re.I):
                kind = "external SQL include"
        if kind:
            yield source.count("\n", 0, offset) + 1, kind


def inventory():
    paths = list((ROOT / "src").rglob("*")) + list((ROOT / "crates").glob("*/src/**/*"))
    for path in sorted(paths):
        if path.suffix not in {".rs", ".sql"}:
            continue
        relative = path.relative_to(ROOT).as_posix()
        if relative in BUILDER:
            continue
        if path.suffix == ".sql":
            yield f"{relative}: SQL files belong to database schema or query-builder code"
            continue
        for line, kind in findings(path.read_text()):
            yield f"{relative}:{line}: {kind} is forbidden in application code"


def schema_tables(sources):
    tables = set()
    for source in sources:
        lexed = tokens(source)
        tables.update(SCHEMA_CREATE.findall(" ".join(text for text, _, _ in lexed)))
        for text, _, is_string in lexed:
            if is_string:
                tables.update(table.lower() for table in TABLE_DDL.findall(text))
    return tables


def model_tables():
    tables = set()
    for path in (ROOT / "src").rglob("*.rs"):
        text = " ".join(word for word, _, _ in tokens(path.read_text()))
        tables.update(re.findall(r'# \[ model \( [^]]*\btable = "([a-z]\w*)"', text))
    return tables


def main():
    modelled = model_tables()
    tables = schema_tables(path.read_text() for path in (ROOT / "database/migrations").rglob("*.rs"))
    errors = list(inventory()) + [f"{table}: persistent table lacks a Laravel model"
                                  for table in sorted(tables - modelled)]
    if errors:
        print("\n".join(errors), file=sys.stderr)
        return 1
    print(f"Persistence boundary: no raw SQL or imports; {len(tables)} modeled tables")
    return 0


if __name__ == "__main__":
    assert list(findings('/* outer /* inner */ SELECT 1 */ Model::query().filter(col("id").eq(1));')) == []
    assert len(list(findings('use laravel::db::query as run; run!("SELECT 1");'))) >= 2
    assert {line for line, _ in findings(
        'let s = r#"select 1"#;\ndb::raw!("val::text");\ntx.query(sql);\nRaw::__verbatim(s);\n'
        'use laravel::db::raw as build;\ninclude_str!("../../outside.sql");\n"LOCK TABLE x";\n'
        'command.unprepared();'
    )} == set(range(1, 9))
    assert schema_tables(['r#"CREATE UNLOGGED TABLE public."saved" (id uuid)"#',
                          'schema.create("other", define);']) == {"saved", "other"}
    sys.exit(main())
