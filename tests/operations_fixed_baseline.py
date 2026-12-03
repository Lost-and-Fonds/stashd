"""Compare process and Tokio concurrency on real OCFL fixity and PostgreSQL."""

import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import signal
import tempfile
import time

import acceptance
from acceptance import application, await_state, child, database, reply


def measure(root, objects, mode, count, lock, copies, warmup, steady, maximum):
    with database() as (url, sql):
        env = {**application(root, url), "TOKIO_WORKER_THREADS": "2"}
        command = ["operations:work", "--watch"]
        if mode != "process":
            env.update(STASHD_OPERATIONS_LOCK=str(lock), LOG_LEVEL="info", LOG_CHANNEL="stderr")
            env["STASHD_OPERATIONS_MAX_ATTEMPTS"] = str(maximum)
            command.extend(["--adaptive"] if mode == "adaptive" else ["--concurrency", str(count)])
        acceptance.cli(env, "migrate", "--force")
        if copies == 1:
            for obj in objects[:-1]:
                reply(env, "vault:request-inspection", obj)
        else:
            identity = reply(env, "vault:identity")["identifier"]
            # Prepare independent fixity observations over a bounded fixture;
            # setup time and the synthetic labels are not part of the benchmark.
            values = ",".join(repr(obj) for obj in objects[:-1])
            sql(f"""
                WITH jobs AS (
                    INSERT INTO assignments (job_type, work_key, priority)
                    SELECT 'records.verify-object.v1', obj || '/' || n, 0
                    FROM unnest(ARRAY[{values}]) obj CROSS JOIN generate_series(1,{copies}) n
                    RETURNING id, work_key
                )
                INSERT INTO demands (assignment_id, observation, input)
                SELECT id, 'benchmark', json_build_object('vault','{identity}','object',split_part(work_key,'/',1))
                FROM jobs;
            """)
        total = (len(objects) - 1) * copies + 1
        with ExitStack() as stack:
            output_files = [stack.enter_context(tempfile.TemporaryFile(mode="w+"))
                            for _ in range(count if mode == "process" else 1)]
            workers = [stack.enter_context(child(env, *command, stdout=output)) for output in output_files]
            await_state(lambda: sql("SELECT count(*) FROM attempts") != "0")
            interactive = reply(env, "vault:request-inspection", objects[-1],
                                "--interactive")["assignment_id"]
            observation = reply(env, "operations:summary", "--resources")["capacity_observations"]
            if steady:
                deadline = time.monotonic() + warmup + steady + 5
                while float(sql("SELECT extract(epoch FROM clock_timestamp()-min(started_at)) FROM attempts")) < warmup + steady:
                    assert time.monotonic() < deadline and all(worker.poll() is None for worker in workers)
                    time.sleep(0.15)
                assert int(sql("SELECT count(*) FROM assignments WHERE ended_at IS NULL")) > 0, "steady window exhausted backlog"
            else:
                deadline = time.monotonic() + 180
                while int(sql("SELECT count(*) FROM attempts WHERE outcome='succeeded'")) < total:
                    assert time.monotonic() < deadline and all(worker.poll() is None for worker in workers)
                    time.sleep(0.05)
            interactive_ms = float(sql(f"""
                SELECT 1000*extract(epoch FROM d.finished_at-a.admitted_at)
                FROM assignments a JOIN demands d ON d.assignment_id=a.id WHERE a.id='{interactive}'
            """))
            queued_at_arrival = int(sql(f"""
                SELECT count(*) FROM assignments routine
                JOIN demands d ON d.assignment_id=routine.id
                CROSS JOIN assignments arrival
                WHERE arrival.id='{interactive}' AND routine.id<>arrival.id
                  AND (d.finished_at IS NULL OR d.finished_at > arrival.admitted_at)
            """))
            rss_kib = sum(int(next(line for line in Path(f"/proc/{worker.pid}/status")
                                  .read_text().splitlines() if line.startswith("VmHWM:")).split()[1])
                          for worker in workers)
            for worker in workers:
                worker.send_signal(signal.SIGTERM)
            executed = []
            decisions = []
            for worker, output in zip(workers, output_files):
                _, error = worker.communicate(timeout=5)
                assert worker.returncode == 0, error
                decisions.extend((int(target), reason) for target, reason in re.findall(
                    r"Operations capacity adjusted target_concurrency=(\d+).*?reason=(\w+)", error))
                output.seek(0)
                executed.extend(json.loads(line)["assignment_id"] for line in output)
            assert len(executed) == len(set(executed)) and (steady or len(executed) == total)
            assert int(sql("SELECT count(*) FROM attempts WHERE outcome='succeeded'")) == len(executed)
            assert sql("SELECT count(*) FROM workers WHERE stopped_at IS NULL") == "0"
            work_seconds = float(sql("SELECT extract(epoch FROM max(ended_at)-min(started_at)) FROM attempts"))
            windows = None
            if steady:
                early, late = map(int, sql(f"""
                    WITH clock AS (SELECT min(started_at) AS started FROM attempts)
                    SELECT count(*) FILTER (WHERE ended_at < started + make_interval(secs => {warmup})),
                           count(*) FILTER (WHERE ended_at BETWEEN started + make_interval(secs => {warmup})
                               AND started + make_interval(secs => {warmup + steady}))
                    FROM attempts CROSS JOIN clock WHERE outcome='succeeded'
                """).split("|"))
                windows = {"warmup_seconds": warmup, "steady_seconds": steady,
                           "warmup_per_second": early / warmup, "steady_per_second": late / steady}
            peak_overlap = int(sql("""
                WITH events AS (
                    SELECT started_at AS stamp, 1 AS change FROM attempts
                    UNION ALL
                    SELECT ended_at AS stamp, -1 AS change FROM attempts
                )
                SELECT max(overlap) FROM (
                    SELECT sum(change) OVER (ORDER BY stamp, change) AS overlap FROM events
                ) samples
            """))
        print(json.dumps({
            "mode": mode,
            "target_argument": count if mode != "adaptive" else None,
            "processes": len(workers),
            "windows": windows,
            "capacity_adjustments": decisions,
            "peak_attempt_overlap": peak_overlap,
            "completed": len(executed),
            "work_seconds": work_seconds,
            "fixity_per_second": len(executed) / work_seconds,
            "interactive_ms": interactive_ms,
            "routine_unfinished_at_interactive_arrival": queued_at_arrival,
            "sum_of_process_high_water_rss_kib": rss_kib,
            "capacity_observations": observation,
        }), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--jobs", type=int, default=48)
    parser.add_argument("--mib", type=int, default=24)
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("--compare-adaptive", action="store_true")
    parser.add_argument("--compare-tokio", action="store_true")
    parser.add_argument("--copies", type=int, default=1)
    parser.add_argument("--warmup", type=int, default=24)
    parser.add_argument("--steady", type=int, default=0)
    parser.add_argument("--max-attempts", type=int, default=8)
    parser.add_argument("--use-vault", type=Path, help="reuse a Vault created for this fixity benchmark")
    args = parser.parse_args()
    assert args.jobs > 4 and args.mib > 0 and args.repeat > 0 and args.copies > 0
    assert args.warmup > 0 and args.steady >= 0 and 4 <= args.max_attempts <= 32
    acceptance.BIN = args.binary.resolve(strict=True)
    local = acceptance.PROJECT / ".local"
    local.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="fixed-", dir=local.resolve()) as folder:
        workspace = Path(folder)
        root = args.use_vault.resolve(strict=True) if args.use_vault else workspace / "vault"
        if args.use_vault:
            objects = [json.loads(path.read_bytes())["id"] for path in sorted(root.glob("*/*/*/inventory.json"))]
            assert len(objects) == args.jobs
        else:
            root.mkdir()
            source = workspace / "payload.bin"
            source.write_bytes(os.urandom(args.mib * 1024**2))
            env = {**application(root), "TOKIO_WORKER_THREADS": "2"}
            reply(env, "vault:init")
            objects = [
                reply(env, "asset:import", f"urn:example:fixed-fixity:{index}", "original",
                      "data.bin", str(source))["object_id"]
                for index in range(args.jobs)
            ]
        modes = [("process", n) for n in (1, 2, 4)]
        if args.compare_tokio:
            modes.extend(("tokio", n) for n in (1, 2, 4))
        if args.compare_adaptive:
            modes.append(("adaptive", 1))
        lock = workspace / "host.lock"
        lock.touch()
        for repeat in range(args.repeat):
            order = modes[repeat % len(modes):] + modes[:repeat % len(modes)]
            for mode, count in order:
                measure(root, objects, mode, count, lock, args.copies, args.warmup, args.steady, args.max_attempts)


if __name__ == "__main__":
    main()
