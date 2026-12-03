"""Measure submission-to-clearance of a complete local catalogue against PostgreSQL."""

import argparse
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor

import acceptance
from acceptance import await_state, cli, database, reply
from custody_acceptance import Vault


def usage(pid):
    stat = Path(f"/proc/{pid}/stat").read_text().rsplit(") ", 1)[1].split()
    rss = next(line for line in Path(f"/proc/{pid}/status").read_text().splitlines()
               if line.startswith("VmRSS:"))
    return (int(stat[11]) + int(stat[12])) / os.sysconf("SC_CLK_TCK"), int(rss.split()[1])


def burst(workspace, source, count, mode, args, url, sql):
    workspace.mkdir()
    authority = Vault(workspace / "vault", acceptance.BIN, url)
    authority.env.update(STASHD_CUSTODY_MAX_ENTRIES=str(count + 64),
                         STASHD_CUSTODY_MAX_SCOPES=str(count + 64))
    lock = workspace / "host.lock"
    lock.touch()
    env = {**authority.env, "STASHD_OPERATIONS_LOCK": str(lock),
           "TOKIO_WORKER_THREADS": "2", "LOG_LEVEL": "info", "LOG_CHANNEL": "stderr"}
    cli(env, "migrate", "--force")
    stash = reply(env, "stash:create", "Catalogue burst")["id"]
    output = workspace / "broadcast"
    broadcast = reply(env, "broadcast:create", "filesystem", str(output))["id"]
    command = ["operations:work", "--watch", "--adaptive"]
    if mode == "dedicated":
        env["STASHD_OPERATIONS_DEDICATED"] = "true"
        if args.restart_hint:
            env["STASHD_OPERATIONS_HINT_DIRECTORY"] = str(workspace)
    if mode == "fixed":
        command = ["operations:work", "--watch", "--concurrency", "6"]
    log = workspace / "worker.log"
    with authority.authority() as custody, log.open("wb") as errors, subprocess.Popen(
        [str(acceptance.BIN), *command], env=env, stdout=subprocess.DEVNULL, stderr=errors,
    ) as worker:
        try:
            await_state(lambda: sql("SELECT pid FROM workers WHERE stopped_at IS NULL") == str(worker.pid))
            before = (usage(worker.pid), usage(custody.pid))
            idle_from = time.monotonic()
            time.sleep(args.idle_seconds)
            idle_elapsed = time.monotonic() - idle_from
            after = (usage(worker.pid), usage(custody.pid))
            start = time.monotonic()
            input_id = reply(env, "input:create", "filesystem", str(source))["id"]
            cli(env, "stash:input:attach", stash, input_id)
            run = reply(env, "input:discover", input_id)["run_id"]
            discovery_elapsed = None
            checks = []
            deadline = start + args.timeout
            while True:
                status = reply(env, "input:admission", run)
                assert worker.poll() is None and time.monotonic() < deadline, log.read_text()[-5000:]
                assert status["failed"] == status["partial"] == status["cancelled"] == 0, status
                if status["status"] != "discovering":
                    if discovery_elapsed is None:
                        discovery_elapsed = time.monotonic() - start
                    if status["admitted"] < count and status["outstanding"] < 60:
                        reply(env, "input:acquire", run)
                    if not checks and status["settled"] >= min(count, 48):
                        pins = sql("""
                            SELECT DISTINCT result #>> '{item,object_id}'
                            FROM demands WHERE result->>'status'='preserved'
                            ORDER BY 1 LIMIT 32
                        """).splitlines()
                        assert pins
                        with ThreadPoolExecutor(max_workers=4) as callers:
                            checks = list(callers.map(
                                lambda pin: reply(env, "vault:request-inspection", pin, "--interactive")["assignment_id"],
                                pins,
                            ))
                    if status["status"] == "complete":
                        assert status["settled"] == count, status
                        break
                time.sleep(0.2)
            acquired = time.monotonic() - start
            selection = reply(env, "stash:broadcast:select", stash, broadcast)["id"]
            build = reply(env, "broadcast:build", selection)["assignment_id"]
            while True:
                assert worker.poll() is None and time.monotonic() < deadline, log.read_text()[-5000:]
                state = reply(env, "operations:status", build)["state"]
                assert state not in ("failed", "cancelled"), state
                if state == "completed" and sql("SELECT count(*) FROM assignments WHERE ended_at IS NULL") == "0":
                    break
                time.sleep(0.2)
            clearance = time.monotonic() - start
            return_to_idle = None
            if mode != "fixed":
                await_state(lambda: re.findall(r"Operations capacity adjusted target_concurrency=(\d+)", log.read_text())[-1:] == ["0"])
                return_to_idle = time.monotonic() - start - clearance
            worker.send_signal(signal.SIGTERM)
            assert worker.wait(timeout=15) == 0, log.read_text()[-5000:]
        finally:
            if worker.poll() is None:
                worker.kill()
                worker.wait(timeout=5)
    assert len([path for path in output.rglob("*") if path.is_file()]) == count
    for original in sorted(source.rglob("*.bin"))[::max(1, count // 8)]:
        assert (output / original.relative_to(source)).read_bytes() == original.read_bytes()
    grouped = sql("""
        SELECT job_type || ':' || count(*) FROM assignments
        JOIN demands ON assignments.id=demands.assignment_id
        WHERE demands.result IS NOT NULL GROUP BY job_type ORDER BY job_type
    """).splitlines()
    overlap = sql("""
        WITH events AS (
            SELECT started_at AS stamp, 1 AS change FROM attempts
            UNION ALL SELECT ended_at, -1 FROM attempts
        ), samples AS (
            SELECT stamp, sum(change) OVER (ORDER BY stamp, change) AS active FROM events
        ), source AS (SELECT min(admitted_at) AS submitted FROM assignments)
        SELECT max(active), extract(epoch FROM min(stamp) FILTER (WHERE active>=4)-min(submitted))
        FROM samples CROSS JOIN source
    """).split("|")
    decisions = re.findall(r"Operations capacity adjusted target_concurrency=(\d+).*?reason=(\w+)", log.read_text())
    interactive_ms = sql("""
        SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY latency), max(latency)
        FROM (
            SELECT 1000 * extract(epoch FROM d.finished_at-a.admitted_at) AS latency
            FROM demands d JOIN assignments a ON a.id=d.assignment_id
            WHERE a.job_type='records.verify-object.v1'
        ) AS inspections
    """).split("|")
    lookups = sql("SELECT count(*) FROM attempts WHERE outcome='failed'")
    assert lookups == "0", lookups
    restart_target = None
    if mode == "dedicated" and args.restart_hint:
        hint = json.loads((workspace / "operations-capacity-v1.json").read_text())
        assert hint["targets"]["filesystem_acquisition"] > 1, hint
        followup = workspace / "followup"
        followup.mkdir()
        (followup / "new.bin").write_bytes(b"new preserved bytes")
        input_id = reply(env, "input:create", "filesystem", str(followup))["id"]
        next_run = reply(env, "input:discover", input_id)["run_id"]
        cli(env, "operations:work", "--once")
        reply(env, "input:acquire", next_run)
        with authority.authority():
            second = cli(env, "operations:work", "--adaptive")
        matches = re.findall(r"Operations capacity adjusted target_concurrency=(\d+).*?reason=RetainedOperatingPoint",
                             second.stderr)
        assert matches and int(matches[0]) > 1, second.stderr
        restart_target = int(matches[0])
        assert reply(env, "input:admission", next_run)["status"] == "complete"
    return {
        "mode": mode, "items": count, "backlog_clearance_seconds": clearance,
        "discovery_seconds": discovery_elapsed,
        "acquisitions_complete_seconds": acquired,
        "first_four_live_seconds": float(overlap[1]) if overlap[1] else None,
        "peak_live_attempts": int(overlap[0]), "observed_return_to_idle_seconds": return_to_idle,
        "interactive_fixity_median_ms": float(interactive_ms[0]),
        "interactive_fixity_max_ms": float(interactive_ms[1]),
        "idle_supervisor_cpu_percent_of_one_core": 100 * (after[0][0] - before[0][0]) / idle_elapsed,
        "idle_custody_cpu_percent_of_one_core": 100 * (after[1][0] - before[1][0]) / idle_elapsed,
        "idle_supervisor_rss_mib": after[0][1] / 1024, "idle_custody_rss_mib": after[1][1] / 1024,
        "successful_work": grouped, "adjustments": decisions,
        "retained_target_after_restart": restart_target,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="release build with custody-fault-injection")
    parser.add_argument("--items", type=int, default=1608)
    parser.add_argument("--idle-seconds", type=float, default=12)
    parser.add_argument("--timeout", type=float, default=420)
    parser.add_argument("--modes", nargs="+", choices=("fixed", "opportunistic", "dedicated"),
                        default=["opportunistic", "dedicated", "fixed"])
    parser.add_argument("--restart-hint", action="store_true",
                        help="reopen the dedicated supervisor with its saved acquisition target")
    args = parser.parse_args()
    assert 8 <= args.items <= 8000 and args.idle_seconds > 0
    acceptance.BIN = args.binary.resolve(strict=True)
    local = acceptance.PROJECT / ".local"
    local.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="catalogue-", dir=local.resolve()) as folder:
        workspace = Path(folder)
        source = workspace / "source"
        source.mkdir()
        for i in range(args.items):
            collection = source / f"collection-{i // 48:04d}"
            collection.mkdir(exist_ok=True)
            size = (4, 16, 64, 256)[i % 4] * 1024
            (collection / f"item-{i:06d}.bin").write_bytes(i.to_bytes(4, "big") * (size // 4))
        for mode in args.modes:
            with database() as (url, sql):
                print(json.dumps(burst(workspace / mode, source, args.items, mode, args, url, sql)), flush=True)


if __name__ == "__main__":
    main()
