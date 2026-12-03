"""Measure the plans PostgreSQL actually uses for Core's ordinary and reserved claims."""

import argparse
from collections import defaultdict
import json
from pathlib import Path
from statistics import median, quantiles
import tempfile
import time

import acceptance
from acceptance import application, cli, database, reply, run


AUTO_EXPLAIN = (
    "-c", "logging_collector=on",
    "-c", "log_destination=jsonlog",
    "-c", "log_rotation_age=0",
    "-c", "log_rotation_size=0",
    "-c", "session_preload_libraries=auto_explain",
    "-c", "auto_explain.log_min_duration=0",
    "-c", "auto_explain.log_analyze=on",
    "-c", "auto_explain.log_buffers=on",
    "-c", "auto_explain.log_timing=off",
    "-c", "auto_explain.log_format=json",
)


def plans(container):
    log = run("podman", "exec", container, "sh", "-c", 'cat "$PGDATA"/log/*.json', timeout=30).stdout
    for line in log.splitlines():
        message = json.loads(line).get("message", "")
        duration, separator, body = message.partition("plan:\n")
        if separator and duration.startswith("duration: "):
            statement = json.loads(body)
            yield statement["Query Text"], statement["Plan"], float(duration.split()[1])


def plan_shape(plan):
    return [plan["Node Type"] + (f": {plan['Index Name']}" if "Index Name" in plan else "")] + [
        node for child in plan.get("Plans", []) for node in plan_shape(child)
    ]


def measure(folder, version):
    lifecycle = {}
    with database(lifecycle=lifecycle, version=version, settings=AUTO_EXPLAIN) as (url, sql):
        env = application(folder, url)
        cli(env, "migrate", "--force")
        vault = reply(env, "vault:init")["identifier"]
        source = folder.parent / "payload"
        source.write_bytes(b"representative retained fixity payload")
        object_id = reply(env, "asset:import", "urn:example:claim-plan", "main", "data",
                          str(source))["object_id"]
        sql(f"""
            WITH jobs AS (
                INSERT INTO assignments (job_type, work_key, priority)
                SELECT 'records.verify-object.v1', 'bench/' || n, (n % 2)::smallint
                FROM generate_series(1, 80000) n RETURNING id, work_key
            )
            INSERT INTO demands (assignment_id, observation, input, available_at)
            SELECT id, 'claim-plan', json_build_object('vault', '{vault}', 'object', '{object_id}'),
                   CASE WHEN split_part(work_key, '/', 2)::int % 31 = 0
                        THEN statement_timestamp() + interval '1 hour' ELSE statement_timestamp() END
            FROM jobs;
            ANALYZE assignments;
            ANALYZE demands;
            ALTER SEQUENCE operation_claim_turn RESTART;
        """)
        started = time.perf_counter()
        run(str(acceptance.BIN), "operations:work", "--limit", "96", env=env, timeout=180)
        elapsed = time.perf_counter() - started
        assert sql("""
            SELECT string_agg(priority::text, '' ORDER BY t.id)
            FROM attempts t JOIN demands d ON d.id = t.demand_id
            JOIN assignments a ON a.id = d.assignment_id
            WHERE t.outcome = 'succeeded'
        """) == "11111110" * 12
        selected = defaultdict(list)
        claim = 0
        for query, plan, milliseconds in plans(lifecycle["container"]):
            if "cross join lateral " in query and 'for no key update of "assignments" skip locked' in query:
                claim += 1
                selected["routine" if claim % 8 == 0 else "ordinary"].append((query, plan, milliseconds))
            elif query.startswith('insert into "attempts"') and "select " in query:
                selected["attempt_insert"].append((query, plan, milliseconds))
        counts = {name: len(samples) for name, samples in selected.items()}
        assert counts == {
            "routine": 12, "ordinary": 84, "attempt_insert": 96,
        }, counts
        result = {"postgres": version, "assignments": 80000, "wall_seconds": elapsed}
        for name, samples in selected.items():
            times = [ms for _, _, ms in samples]
            hits = [plan.get("Shared Hit Blocks", 0) for _, plan, _ in samples]
            query, first_plan, _ = samples[0]
            result[name] = {"median_ms": median(times), "p95_ms": quantiles(times, n=100, method="inclusive")[94],
                            "median_shared_hits": median(hits),
                            "shapes": sorted({tuple(plan_shape(plan)) for _, plan, _ in samples}),
                            "query": query, "first_plan": first_plan}
        return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version", choices=acceptance.SERVER_VERSIONS)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    acceptance.BIN = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="stashd-claim-plan-") as folder:
        root = Path(folder) / "vault"
        root.mkdir()
        print(json.dumps(measure(root, args.version), indent=2))
