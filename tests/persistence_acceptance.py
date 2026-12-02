"""Run the independent builder and typed Operations tests on PostgreSQL 18."""

from acceptance import application, cli, database, run


def main():
    with database() as (url, _):
        env = application(None, url)
        cli(env, "migrate", "--force")
        for package, case in (
            ("laravel-postgres", "structured_clauses"),
            ("stashd-core", "conditional_transitions_and_rollback"),
        ):
            result = run("cargo", "test", "--locked", "-p", package, case, "--",
                         "--ignored", "--nocapture", env=env, timeout=120)
            print(result.stdout, end="")
            assert "1 passed" in result.stdout, result.stderr


if __name__ == "__main__":
    main()
