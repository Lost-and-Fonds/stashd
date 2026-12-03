"""Measure the durable backlog and actual local processes during real worker takeover."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import signal
import tempfile

from acceptance import PROJECT, application, await_state, child, cli, database, reply
from publication_acceptance import stopped_at


def proof(workspace, url, sql, fault, size):
    vault = workspace / "vault"
    vault.mkdir()
    env = application(vault, url)
    cli(env, "migrate", "--force")
    vault_id = reply(env, "vault:init")["identifier"]

    def summary(*args):
        return reply(env, "operations:summary", *args)

    assert summary()["assignments"] == {}
    with child(env, "operations:work", "--watch") as idle:
        observed = await_state(lambda: summary()["processes"]["workers"])
        assert [row["pid"] for row in observed] == [idle.pid]
        assert summary()["leased_attempts"] == 0
        idle.send_signal(signal.SIGTERM)
        _, error = idle.communicate(timeout=5)
        assert idle.returncode == 0, error
    assert summary()["processes"] == {"observed": 0, "workers": [], "gone": 0, "unknown": 0}

    # Seed the large backlog in one transaction, without an admission-throughput claim.
    sql(f"""
        WITH jobs AS (
            INSERT INTO assignments (job_type, work_key, priority)
            SELECT 'records.verify-object.v1', '{vault_id}/urn:stashd:asset:'||uuidv7()::text, 0
            FROM generate_series(1,{size - 2}) RETURNING id, work_key
        )
        INSERT INTO demands (assignment_id, observation, input)
        SELECT id, 'backlog-proof', json_build_object('vault','{vault_id}','object',split_part(work_key,'/',2))
        FROM jobs;
        ANALYZE assignments;
        ANALYZE demands;
        ALTER SEQUENCE operation_claim_turn RESTART;
    """)
    paused = sql("SELECT id FROM assignments ORDER BY id LIMIT 1")
    cli(env, "operations:pause", paused)

    def job(label):
        source = workspace / label
        source.write_text(f"Real payload for {label}")
        asset = reply(env, "asset:import", f"urn:example:work-observation:{label}", "main", "data", str(source))
        return reply(env, "vault:request-inspection", asset["object_id"], "--interactive")["assignment_id"]

    first, second = job("first"), job("second")
    assert summary()["assignments"] == {"queued": size - 1, "paused": 1}
    observed = summary("--resources")["capacity_observations"]
    assert observed["work_by_department"] == {"fixity": {"queued": size - 1, "paused": 1}}
    assert observed["database_configured_connections"] > 0
    assert observed["local"]["operations"]["activities"]["database_checkout"]["disposition"] == "accepted"
    resources = observed["local"]["resources"]
    assert resources["sample_interval_ms"] >= 200
    assert resources["affinity_millicores"] > 0
    assert resources["vault_storage"]["available_bytes"] > 0
    point = "fixity-read-acknowledged-snapshot"
    with stopped_at(fault, env, ["operations:work"], point) as old:
        with stopped_at(fault, env, ["operations:work"], point) as other:
            state = summary()
            assert state["assignments"] == {"queued": size - 3, "paused": 1, "running": 2}
            assert state["leased_attempts"] == 2 and state["expired_attempts"] == 0
            pids = {row["id"]: row["pid"] for row in state["processes"]["workers"]}
            assert set(pids.values()) == {old.pid, other.pid}
            for process, assignment in ((old, first), (other, second)):
                attempt = reply(env, "operations:status", assignment)["demands"][0]["open_attempt"]
                assert pids[attempt["worker_id"]] == process.pid
                assert "\nState:\tT" in Path(f"/proc/{process.pid}/status").read_text()
            rss_kib = sum(int(next(line for line in Path(f"/proc/{pid}/status").read_text().splitlines()
                                   if line.startswith("VmRSS:")).split()[1]) for pid in pids.values())
            assert rss_kib > 0
            # PID reuse is simulated by supplying a different kernel start tick for a real PID.
            wrong_pid = sql(f"""
                INSERT INTO workers (pid_namespace,pid,start_ticks)
                SELECT pid_namespace,pid,start_ticks+1 FROM workers WHERE pid={other.pid} AND stopped_at IS NULL
                RETURNING id
            """)
            remote = sql(f"""
                INSERT INTO workers (pid_namespace,pid,start_ticks)
                SELECT pid_namespace||'/different',pid,start_ticks FROM workers WHERE id='{wrong_pid}'
                RETURNING id
            """)
            processes = summary()["processes"]
            assert [processes[k] for k in ("observed", "gone", "unknown")] == [2, 1, 1]
            sql(f"DELETE FROM workers WHERE id IN ('{wrong_pid}','{remote}')")

            old.kill()
            assert old.wait(timeout=5) == -signal.SIGKILL
            state = summary()
            assert state["leased_attempts"] == 2
            assert state["processes"]["observed"] == 1 and state["processes"]["gone"] == 1
            assert not Path(f"/proc/{old.pid}").exists()

            sql(f"""
                UPDATE attempts SET lease_until=clock_timestamp()-interval '1 second'
                WHERE demand_id IN (SELECT id FROM demands WHERE assignment_id='{first}')
            """)
            state = summary()
            assert state["leased_attempts"] == 1 and state["expired_attempts"] == 1
            assert state["assignments"]["queued"] == size - 2
            assert reply(env, "operations:work")["assignment_id"] == first
            replacement = sql(f"""
                SELECT string_agg(t.outcome,',' ORDER BY t.id) || '/' || count(DISTINCT t.worker_id)
                FROM attempts t JOIN demands d ON d.id=t.demand_id WHERE d.assignment_id='{first}'
            """)
            assert replacement == "interrupted,succeeded/2"
            other.send_signal(signal.SIGCONT)
            output, error = other.communicate(timeout=5)
            assert other.returncode == 0, error
            assert json.loads(output)["assignment_id"] == second
    state = summary()
    assert state["assignments"] == {"completed": 2, "paused": 1, "queued": size - 3}
    assert state["leased_attempts"] == state["expired_attempts"] == 0
    assert state["processes"] == {"observed": 0, "workers": [], "gone": 1, "unknown": 0}
    print(f"{size:,} durable jobs; two real overlapping workers ({rss_kib:,} KiB summed RSS), "
          "death observed separately from lease expiry and same-job restart", flush=True)

    current, following = job("draining"), job("after-stop")
    with stopped_at(fault, env, ["operations:work", "--watch"], point) as draining:
        assert reply(env, "operations:status", current)["state"] == "running"
        draining.send_signal(signal.SIGTERM)
        draining.send_signal(signal.SIGCONT)
        output, error = draining.communicate(timeout=5)
        assert draining.returncode == 0, error
        assert json.loads(output)["assignment_id"] == current
    assert reply(env, "operations:status", current)["state"] == "completed"
    assert reply(env, "operations:status", following)["state"] == "queued"
    print("SIGTERM drained an active Attempt while an interactive Assignment remained queued", flush=True)


def fairness(workspace, url, sql):
    vault = workspace / "fairness-vault"
    vault.mkdir()
    env = application(vault, url)
    cli(env, "migrate", "--force")
    reply(env, "vault:init")
    source = workspace / "fairness-payload"
    source.write_text("Actual archived payload")

    def request(label, *args):
        asset = reply(env, "asset:import", f"urn:example:fairness:{label}", "main", "data", str(source))
        assignment = reply(env, "vault:request-inspection", asset["object_id"], *args)["assignment_id"]
        return assignment, asset["object_id"]

    routine, object_id = request("routine")
    interactive = {request(f"foreground-{index}", "--interactive")[0] for index in range(14)}
    first = {reply(env, "operations:work")["assignment_id"] for _ in range(5)}
    assert len(first) == 5 and first <= interactive
    with ThreadPoolExecutor(max_workers=4) as pool:
        following = set(pool.map(lambda _: reply(env, "operations:work")["assignment_id"], range(4)))
    assert len(following) == 4 and routine in following and following - {routine} <= interactive - first
    assert sql(f"SELECT result->>'object_id' FROM demands WHERE assignment_id='{routine}'") == object_id
    assert reply(env, "operations:summary")["assignments"] == {"completed": 9, "queued": 6}
    # Force the next preference to routine when none is queued; use the slot.
    sql("SELECT setval('operation_claim_turn',15)")
    assert reply(env, "operations:work")["assignment_id"] in interactive - first - following
    print("Routine fixity completed while interactive demand remained queued; an unused routine turn fell back", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fault_binary", type=Path)
    parser.add_argument("--jobs", default=80_000, type=int)
    args = parser.parse_args()
    assert args.jobs >= 4
    with tempfile.TemporaryDirectory(prefix="operations-observation-", dir=PROJECT / ".local") as folder:
        with database() as (url, sql):
            proof(Path(folder), url, sql, args.fault_binary.resolve(), args.jobs)
        with database() as (url, sql):
            fairness(Path(folder), url, sql)
