"""Freeze existing application SQL by occurrence; reject additions and stale exceptions."""

from collections import Counter, defaultdict
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys


ROOT = Path(__file__).resolve().parents[1]
DEBT = ROOT / "tests/persistence_sql_debt.json"
TOKEN = re.compile(
    r'(?P<raw>(?:br|cr|r)(?P<hash>#{0,255})".*?"(?P=hash))'
    r'|(?P<string>(?:b|c)?"(?:\\.|[^"\\])*")'
    r"|(?P<char>(?:b)?'(?:\\.|[^'\\\n])')"
    r'|(?P<word>[A-Za-z_][A-Za-z_0-9]*)|(?P<other>\S)',
    re.DOTALL,
)
COMMENT = re.compile(r"/\*|\*/")
SQL = re.compile(
    r"^\s*(?:select\s|values\s*\(|with\s+[\"\w]+\s+as\b|(?:insert\s+into|delete\s+from|"
    r"update\s+[\".\w]+\s+set|create\s+(?:table|view|index|function)|"
    r"alter\s+table|drop\s+(?:table|view|index)|truncate\s+table|"
    r"for\s+(?:no\s+key\s+)?update|on\s+conflict|order\s+by|group\s+by|"
    r"(?:cross|left|inner)\s+join|returning)\b)|::(?:uuid|text|jsonb?|bigint)\b",
    re.IGNORECASE,
)
RAW_MACROS = {"query", "query_as", "query_scalar", "raw", "__db_raw", "__db_query", "sql"}
RAW_APIS = {"query", "query_as", "query_scalar", "raw_sql", "execute_unprepared",
            "AssertSqlSafe", "__verbatim", "__finish_template", "__sql"}
BRACKETS = {"(": ")", "[": "]", "{": "}"}
TABLE_DDL = re.compile(r'\bcreate\s+table\s+(?:if\s+not\s+exists\s+)?"?([a-z]\w*)', re.I)
SCHEMA_CREATE = re.compile(r'\bcreate\s*\(\s*"([a-z]\w*)"')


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


def group_end(lexed, start):
    end = BRACKETS[lexed[start][0]]
    i = start + 1
    while i < len(lexed):
        token = lexed[i][0]
        if token == end:
            return i + 1
        i = group_end(lexed, i) if token in BRACKETS else i + 1
    raise ValueError("unclosed Rust group")


def findings(source):
    lexed = tokens(source)
    text = [token[0] for token in lexed] + ["", "", ""]
    i = 0
    while i < len(lexed):
        word, offset, string = lexed[i]
        end = i + 1
        kind = None
        if word in RAW_MACROS and text[i + 1] == "!" and text[i + 2] in BRACKETS:
            end = group_end(lexed, i + 2)
            kind = "raw SQL macro"
        elif word in RAW_APIS and text[i + 1] == "(" and text[i + 2] != ")":
            end = group_end(lexed, i + 1)
            kind = "raw SQL entry point"
        elif word == "use" and text[i + 1] != "<":
            end = text.index(";", i + 1) + 1
            importing = set(text[i + 1:end])
            if ("db" in importing or "sqlx" in importing) and importing & RAW_APIS:
                kind = "raw SQL import"
        elif string and SQL.search(word[word.index('"') + 1:]):
            kind = "SQL literal/fragment"
        if kind:
            fingerprint = hashlib.sha256("\0".join(text[i:end]).encode()).hexdigest()
            yield source.count("\n", 0, offset) + 1, kind, fingerprint
        i = end


def inventory():
    occurrences = defaultdict(list)
    paths = list((ROOT / "src").rglob("*")) + list((ROOT / "crates").glob("*/src/**/*"))
    for path in sorted(paths):
        if path.suffix not in {".rs", ".sql"}:
            continue
        relative = path.relative_to(ROOT).as_posix()
        if relative in {"crates/laravel-postgres/src/lib.rs", "crates/laravel-postgres/src/statement.rs"}:
            continue
        if path.suffix == ".sql":
            raise ValueError(f"{relative}: SQL files belong to database schema or query-builder code")
        for line, kind, digest in findings(path.read_text()):
            occurrences[relative].append((line, kind, digest))
    return occurrences


def schema_tables(sources):
    tables = set()
    for source in sources:
        tables.update(SCHEMA_CREATE.findall(source))
        for text, _, is_string in tokens(source):
            if is_string:
                tables.update(TABLE_DDL.findall(text))
    return tables


def model_tables():
    tables = set()
    for path in (ROOT / "src").rglob("*.rs"):
        text = " ".join(word for word, _, _ in tokens(path.read_text()))
        tables.update(re.findall(r'# \[ model \( [^]]*\btable = "([a-z]\w*)"', text))
    return tables


def baseline(ref):
    def git(*args, check=True):
        return subprocess.run(["git", *args], cwd=ROOT, check=check, text=True, capture_output=True)

    stored = git("show", f"{ref}:tests/persistence_sql_debt.json", check=False)
    if stored.returncode == 0:
        return json.loads(stored.stdout)
    # Bootstrap only from SQL actually present on the PR base before this check existed.
    paths = git("ls-tree", "-r", "--name-only", ref, "--", "src").stdout.splitlines()
    migrations = git("ls-tree", "-r", "--name-only", ref, "--", "database/migrations").stdout.splitlines()
    return {
        "sql": {path: Counter(entry[2] for entry in findings(git("show", f"{ref}:{path}").stdout))
                for path in paths if path.endswith(".rs")},
        "unmodeled_tables": sorted(schema_tables(git("show", f"{ref}:{path}").stdout for path in migrations)),
    }


def main():
    occurrences = inventory()
    actual = {file: dict(sorted(Counter(item[2] for item in entries).items()))
              for file, entries in sorted(occurrences.items())}
    debt = json.loads(DEBT.read_text())
    expected = debt["sql"]
    unmodeled = schema_tables(path.read_text() for path in (ROOT / "database/migrations").glob("*.rs")) - model_tables()
    clean = True
    if unmodeled != set(debt["unmodeled_tables"]):
        print(f"Unapproved unmodeled tables or stale model debt: {sorted(unmodeled ^ set(debt['unmodeled_tables']))}", file=sys.stderr)
        clean = False
    if len(sys.argv) > 1:
        prior = baseline(sys.argv[1])
        for file, entries in expected.items():
            if Counter(entries) - Counter(prior["sql"].get(file, {})):
                print(f"{file}: a pull request may only remove SQL debt", file=sys.stderr)
                clean = False
        if set(debt["unmodeled_tables"]) - set(prior["unmodeled_tables"]):
            print("A pull request may only remove unmodeled table debt", file=sys.stderr)
            clean = False
    for file in sorted(actual.keys() | expected.keys()):
        remaining = Counter(expected.get(file, {}))
        converted = file in {"src/operations.rs", "src/console.rs"} or file.startswith("src/operations/")
        for line, kind, digest in occurrences.get(file, []):
            if converted or remaining[digest] == 0:
                print(f"{file}:{line}: {kind} is forbidden in application code", file=sys.stderr)
                clean = False
            else:
                remaining[digest] -= 1
        if +remaining:
            print(f"{file}: stale SQL debt entries; remove the resolved fingerprints", file=sys.stderr)
            clean = False
    if clean:
        print(f"Persistence boundary: {sum(map(sum_counts, actual.values()))} exact legacy occurrences, "
              f"{len(unmodeled)} unmodeled tables; Operations clean")
    return 0 if clean else 1


def sum_counts(counts):
    return sum(counts.values())


if __name__ == "__main__":
    assert list(findings('/* outer /* inner */ SELECT 1 */ Model::query().filter(col("id").eq(1));')) == []
    assert len(list(findings('use laravel::db::query as run; run!("SELECT 1");'))) >= 2
    assert len(list(findings('let s = r#"select 1"#; db::raw!("val::text"); tx.query(sql);'))) == 3
    sys.exit(main())
