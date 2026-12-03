"""Measure fixed serial-worker processes on real OCFL fixity and PostgreSQL."""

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


def measure(root, objects, count, adaptive_lock=None):
    with database() as (url, sql):
        env = {**application(root, url), "TOKIO_WORKER_THREADS": "2"}
        command = ["operations:work", "--watch"]
        if adaptive_lock:
            env.update(STASHD_OPERATIONS_LOCK=str(adaptive_lock), LOG_LEVEL="info", LOG_CHANNEL="stderr")
            command.append("--adaptive")
        acceptance.cli(env, "migrate", "--force")
        for obj in objects[:-1]:
            reply(env, "vault:request-inspection", obj)
        with ExitStack() as stack:
            workers = [stack.enter_context(child(env, *command))
                       for _ in range(count)]
            await_state(lambda: sql("SELECT count(*) FROM attempts") != "0")
            interactive = reply(env, "vault:request-inspection", objects[-1],
                                "--interactive")["assignment_id"]
            observation = reply(env, "operations:summary", "--resources")["capacity_observations"]
            deadline = time.monotonic() + 180
            while int(sql("SELECT count(*) FROM attempts WHERE outcome='succeeded'")) < len(objects):
                assert time.monotonic() < deadline and all(worker.poll() is None for worker in workers)
                time.sleep(0.05)
            work_seconds = float(sql("SELECT extract(epoch FROM max(ended_at)-min(started_at)) FROM attempts"))
            interactive_ms = float(sql(f"""
                SELECT 1000*extract(epoch FROM d.finished_at-a.admitted_at)
                FROM assignments a JOIN demands d ON d.assignment_id=a.id WHERE a.id='{interactive}'
            """))
            queued_at_arrival = int(sql(f"""
                SELECT count(*) FROM assignments routine
                JOIN demands d ON d.assignment_id=routine.id
                CROSS JOIN assignments arrival
                WHERE arrival.id='{interactive}' AND routine.id<>arrival.id
                  AND d.finished_at > arrival.admitted_at
            """))
            rss_kib = sum(int(next(line for line in Path(f"/proc/{worker.pid}/status")
                                  .read_text().splitlines() if line.startswith("VmHWM:")).split()[1])
                          for worker in workers)
            for worker in workers:
                worker.send_signal(signal.SIGTERM)
            executed = []
            decisions = []
            for worker in workers:
                output, error = worker.communicate(timeout=5)
                assert worker.returncode == 0, error
                decisions.extend((int(target), reason) for target, reason in re.findall(
                    r"Operations capacity adjusted target_concurrency=(\d+).*?reason=(\w+)", error))
                executed.extend(json.loads(line)["assignment_id"] for line in output.splitlines())
            assert len(executed) == len(set(executed)) == len(objects)
            assert sql("SELECT count(*) FROM workers WHERE stopped_at IS NULL") == "0"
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
            "mode": "adaptive" if adaptive_lock else "fixed",
            "processes": count,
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
    parser.add_argument("--use-vault", type=Path, help="reuse a Vault created for this fixity benchmark")
    args = parser.parse_args()
    assert args.jobs > 4 and args.mib > 0 and args.repeat > 0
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
        modes = [1, 2, 4] + ([None] if args.compare_adaptive else [])
        lock = workspace / "host.lock"
        lock.touch()
        for repeat in range(args.repeat):
            order = modes[repeat % len(modes):] + modes[:repeat % len(modes)]
            for count in order:
                measure(root, objects, count or 1, adaptive_lock=lock if count is None else None)


if __name__ == "__main__":
    main()
