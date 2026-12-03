"""Run mixed preservation work and cancellation through one concurrent Core process."""

import argparse
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import tempfile
import time

import acceptance
from acceptance import await_state, child, cli, database, reply
from broadcast_acceptance import preserve
from custody_acceptance import Vault
from filesystem_custody_cutover import fixture


def mixed(workspace, url, sql):
    authority = Vault(workspace / "vault", acceptance.BIN, url)
    env = {**authority.env, "TOKIO_WORKER_THREADS": "2"}
    lock = workspace / "operations.lock"
    lock.touch()
    env["STASHD_OPERATIONS_LOCK"] = str(lock)
    env["DB_MAX_CONNECTIONS"] = "5"
    cli(env, "migrate", "--force")
    with authority.authority():
        source = workspace / "original"
        source.mkdir()
        (source / "file").write_bytes(b"known preserved content")
        input_id = reply(env, "input:create", "filesystem", str(source))["id"]
        stash = reply(env, "stash:create", "Supervisor mixed work")["id"]
        cli(env, "stash:input:attach", stash, input_id)
        preserve(env, input_id)
        output = workspace / "output"
        broadcast = reply(env, "broadcast:create", "filesystem", str(output))["id"]
        selection = reply(env, "stash:broadcast:select", stash, broadcast)["id"]
        (acquisition, _), _, data, _ = fixture(authority, sql, "additional")
        # Prepare a deliberately slow, independent scan and a separate interactive verification.
        discovery_dir = workspace / "discovery"
        discovery_dir.mkdir()
        (discovery_dir / "found").write_bytes(b"not yet scheduled for acquisition")
        scanning = reply(env, "input:create", "filesystem", str(discovery_dir))["id"]
        discovery = reply(env, "input:discover", scanning, "--interactive")["assignment_id"]
        broadcast_work = reply(env, "broadcast:build", selection)["assignment_id"]
        asset = reply(env, "asset:import", "urn:example:interactive", "original", "data.bin",
                      str(source / "file"))["object_id"]
        floor = cli({**env, "STASHD_OPERATIONS_MIN_FREE_MIB": "1048576"},
                    "operations:work", "--concurrency", "3", "--once", check=False)
        assert floor.returncode and "resource floor" in floor.stderr + floor.stdout
        assert reply(env, "operations:status", discovery)["state"] == "queued"
        sql("""
            CREATE FUNCTION slow_supervised_checkpoint() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN PERFORM pg_sleep(4); RETURN NEW; END $$;
            CREATE CONSTRAINT TRIGGER slow_supervised_checkpoint AFTER UPDATE ON discovery_runs
            DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION slow_supervised_checkpoint();
        """)
        with child(env, "operations:work", "--concurrency", "3", "--watch") as worker:
            def scanning_now():
                if worker.poll() is not None:
                    raise AssertionError(worker.communicate())
                return sql("SELECT pid FROM pg_stat_activity WHERE wait_event='PgSleep' AND query='COMMIT'")
            await_state(scanning_now)
            interactive = reply(env, "vault:request-inspection", asset, "--interactive")["assignment_id"]
            await_state(lambda: reply(env, "operations:status", interactive)["state"] == "completed")
            assert reply(env, "operations:status", discovery)["state"] == "running"
            denied = cli(env, "operations:work", check=False)
            assert denied.returncode and "already owned" in denied.stderr + denied.stdout
            denied = cli(env, "custody:prepare", "{}", str(source / "file"), check=False)
            assert denied.returncode and "already owned" in denied.stderr + denied.stdout
            assert reply(env, "custody:request", '{"op":"status"}')["ok"]["backend_probe"] == "passed"
            worker.send_signal(signal.SIGTERM)
            output_lines, error = worker.communicate(timeout=12)
            assert worker.returncode == 0, error
        actual = {json.loads(line)["assignment_id"] for line in output_lines.splitlines()}
        assert actual == {acquisition, discovery, broadcast_work, interactive}, (actual, error)
        assert sql(f"""
            SELECT count(DISTINCT a.worker_id) FROM attempts a
            JOIN demands d ON d.id=a.demand_id
            WHERE d.assignment_id IN ('{acquisition}','{discovery}','{broadcast_work}','{interactive}')
        """) == "1"
        assert (output / "file").read_bytes() == b"known preserved content"
        assert reply(env, "operations:status", acquisition)["demands"][0]["result"]["status"] == "preserved"
        assert any(path.read_bytes() == data for path in authority.root.glob("*/*/*/v1/content/data.bin"))
        assert reply(env, "operations:summary")["leased_attempts"] == 0
        serial_order = []
        for index in range(11):
            obj = reply(env, "asset:import", f"urn:example:fairness:{index}", "original",
                        "data.bin", str(source / "file"))["object_id"]
            serial_order.append(reply(env, "vault:request-inspection", obj,
                                      *(["--interactive"] if index else []))["assignment_id"])
        sql("ALTER SEQUENCE operation_claim_turn RESTART")
        cli(env, "operations:work", "--concurrency", "3", "--once", "--limit", "8")
        sequence = sql(f"""
            SELECT string_agg(d.assignment_id::text, ',' ORDER BY t.id)
            FROM attempts t JOIN demands d ON d.id=t.demand_id
            WHERE d.assignment_id IN ({','.join(repr(item) for item in serial_order)})
        """).split(",")
        assert sequence == serial_order[1:8] + serial_order[:1], sequence
    print("One supervisor overlapped Discovery, acquisition, Broadcast and interactive fixity; SIGTERM drained the held scan.")
    print("A concurrent worker retained seven interactive claims followed by the reserved routine turn.")


def pressure(workspace, url, sql):
    vault = workspace / "vault"
    vault.mkdir()
    lock = workspace / "operations.lock"
    lock.touch()
    cpus = sorted(os.sched_getaffinity(0))[:4]
    assert len(cpus) == 4
    os.sched_setaffinity(0, cpus)
    env = {**acceptance.application(vault, url), "TOKIO_WORKER_THREADS": "2",
           "STASHD_OPERATIONS_LOCK": str(lock), "LOG_LEVEL": "info", "LOG_CHANNEL": "stderr"}
    cli(env, "migrate", "--force")
    identity = reply(env, "vault:init")["identifier"]
    payload = workspace / "fixed-content"
    payload.write_bytes(os.urandom(32 * 1024**2))
    asset = reply(env, "asset:import", "urn:example:pressure", "original", "data.bin", str(payload))["object_id"]
    sql(f"""
        WITH jobs AS (
            INSERT INTO assignments (job_type, work_key, priority)
            SELECT 'records.verify-object.v1', 'pressure-'||n, 0
            FROM generate_series(1,2500) n RETURNING id
        )
        INSERT INTO demands (assignment_id, observation, input)
        SELECT id, 'pressure', json_build_object('vault','{identity}','object','{asset}') FROM jobs
    """)
    log = workspace / "capacity.log"
    output = workspace / "attempts.jsonl"
    with log.open("wb") as errors, output.open("wb") as receipts, subprocess.Popen(
        [str(acceptance.BIN), "operations:work", "--adaptive", "--watch"],
        env=env, stdout=receipts, stderr=errors,
    ) as worker:
        def wait_for(predicate, after=0, duration=20):
            deadline = time.monotonic() + duration
            while time.monotonic() < deadline and worker.poll() is None:
                decisions = [(int(target), reason) for target, reason in re.findall(
                    r"Operations capacity adjusted target_concurrency=(\d+).*?reason=(\w+)", log.read_text())]
                for index, (target, reason) in enumerate(decisions[after:], after + 1):
                    if predicate(target, reason):
                        return index
                time.sleep(0.1)
            raise AssertionError(log.read_text())
        try:
            boosted = wait_for(lambda target, _: target >= 2, duration=35)
            interactive = reply(env, "vault:request-inspection", asset, "--interactive")["assignment_id"]
            await_state(lambda: reply(env, "operations:status", interactive)["state"] == "completed")
            contention = [subprocess.Popen(["yes"], stdout=subprocess.DEVNULL) for _ in range(8)]
            try:
                backed_off = wait_for(lambda target, reason: target == 1 and reason == "CpuPressure",
                                      after=boosted)
                before = int(sql("SELECT count(*) FROM attempts WHERE outcome='succeeded'"))
                deadline = time.monotonic() + 10
                while int(sql("SELECT count(*) FROM attempts WHERE outcome='succeeded'")) <= before:
                    assert time.monotonic() < deadline
                    time.sleep(0.1)
            finally:
                for competitor in contention:
                    competitor.terminate()
                for competitor in contention:
                    competitor.wait(timeout=5)
            recovered = wait_for(lambda target, _: target >= 2, after=backed_off, duration=55)
            # Pause only work with no live claim; let every admitted Attempt finish.
            sql("""
                UPDATE assignments SET pause='paused'
                WHERE ended_at IS NULL AND id NOT IN (
                    SELECT d.assignment_id FROM attempts t JOIN demands d ON d.id=t.demand_id
                    WHERE t.ended_at IS NULL
                )
            """)
            wait_for(lambda target, reason: target == 0 and reason == "NoEligibleWork", after=recovered)
            worker.send_signal(signal.SIGTERM)
            assert worker.wait(timeout=10) == 0, log.read_text()
        finally:
            if worker.poll() is None:
                worker.kill()
                worker.wait(timeout=5)
    assert sql("SELECT count(*) FROM attempts WHERE outcome <> 'succeeded' OR ended_at IS NULL") == "0"
    print("Real CPU competitors caused backoff, useful work continued, and capacity grew again after pressure cleared.")


def backfill(workspace, url, sql):
    vault = workspace / "vault"
    vault.mkdir()
    lock = workspace / "host.lock"
    lock.touch()
    env = {**acceptance.application(vault, url), "STASHD_OPERATIONS_LOCK": str(lock),
           "STASHD_OPERATIONS_CPU_MILLICORES": "1750", "TOKIO_WORKER_THREADS": "2"}
    cli(env, "migrate", "--force")
    reply(env, "vault:init")
    assert cli(env, "operations:work", "--adaptive").stdout == ""
    source = workspace / "payload"
    source.write_bytes(b"checkpoint")
    first, preferred = [
        reply(env, "vault:request-inspection", reply(env, "asset:import", f"urn:example:backfill:{n}",
              "original", "data.bin", str(source))["object_id"], "--interactive")["assignment_id"]
        for n in range(2)
    ]
    scans = []
    for n in range(5):
        folder = workspace / f"scan-{n}"
        folder.mkdir()
        (folder / "file").write_bytes(b"eligible complementary work")
        ident = reply(env, "input:create", "filesystem", str(folder))["id"]
        scans.append(reply(env, "input:discover", ident)["assignment_id"])
    sql(f"""
        CREATE FUNCTION hold_first_fixity() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            IF EXISTS(SELECT 1 FROM demands WHERE id=NEW.demand_id AND assignment_id='{first}') THEN
                PERFORM pg_sleep(3);
            END IF;
            RETURN NEW;
        END $$;
        CREATE TRIGGER hold_fixity BEFORE UPDATE OF outcome ON attempts
        FOR EACH ROW WHEN (NEW.outcome='succeeded') EXECUTE FUNCTION hold_first_fixity();
        ALTER SEQUENCE operation_claim_turn RESTART;
    """)
    cli(env, "operations:work", "--concurrency", "3", "--once", "--limit", "6")
    sequence = sql("""
        SELECT string_agg(d.assignment_id::text, ',' ORDER BY t.id)
        FROM attempts t JOIN demands d ON d.id=t.demand_id
    """).split(",")
    assert sequence == [first, *scans[:3], preferred, scans[3]], sequence
    fresh_asset = reply(env, "asset:import", "urn:example:too-large-profile", "original",
                        "data.bin", str(source))["object_id"]
    impossible = reply(env, "vault:request-inspection", fresh_asset, "--interactive")["assignment_id"]
    result = reply({**env, "STASHD_OPERATIONS_MEMORY_MIB": "128"},
                   "operations:work", "--concurrency", "2")
    assert result["assignment_id"] == scans[4]
    status = reply(env, "operations:status", impossible)
    assert status["state"] == "queued" and status["demands"][0]["attempts"] == 0
    print("Three complementary admissions then priority drain; impossible profile remained queued without an Attempt.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="build with --features custody-fault-injection")
    parser.add_argument("--pressure", action="store_true")
    parser.add_argument("--scheduler-only", action="store_true",
                        help="run PostgreSQL scheduling checks without requiring qualified custody storage")
    args = parser.parse_args()
    if args.pressure and args.scheduler_only:
        parser.error("choose --pressure or --scheduler-only")
    acceptance.BIN = args.binary.resolve(strict=True)
    local = acceptance.PROJECT / ".local"
    local.mkdir(exist_ok=True)
    if not args.scheduler_only:
        with tempfile.TemporaryDirectory(prefix="supervisor-", dir=local.resolve()) as folder, database() as (url, sql):
            (pressure if args.pressure else mixed)(Path(folder), url, sql)
    if not args.pressure:
        with tempfile.TemporaryDirectory(prefix="backfill-", dir=local.resolve()) as folder, database() as (url, sql):
            backfill(Path(folder), url, sql)
