"""Run the independent builder and typed Operations tests on disposable PostgreSQL."""

from acceptance import application, cli, database, run
from persistence_architecture import model_tables


def main():
    with database() as (url, sql):
        env = application(None, url)
        cli(env, "migrate", "--force")
        tables = set(sql("""
            SELECT c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE c.relkind IN ('r', 'p', 'm', 'f') AND c.relpersistence <> 't'
              AND n.nspname NOT IN ('information_schema', 'pg_catalog')
              AND NOT (n.nspname = 'public' AND c.relname = 'migrations')
              AND NOT EXISTS (SELECT 1 FROM pg_inherits i WHERE i.inhrelid = c.oid AND c.relispartition)
        """).splitlines())
        assert tables == model_tables(), (tables - model_tables(), model_tables() - tables)
        for case in (
            "structured_clauses",
            "conditional_transitions_and_rollback",
        ):
            # Use the same test binaries as the preceding workspace check in CI.
            result = run("cargo", "test", "--workspace", "--locked", "--all-features", case, "--",
                         "--ignored", "--nocapture", env=env, timeout=120)
            print(result.stdout, end="")
            assert "1 passed" in result.stdout, result.stderr


if __name__ == "__main__":
    main()
