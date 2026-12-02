"""Measure the durable backlog and actual local processes during real worker takeover."""

import argparse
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

    def summary():
        return reply(env, "operations:summary")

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


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fault_binary", type=Path)
    parser.add_argument("--jobs", default=80_000, type=int)
    args = parser.parse_args()
    assert args.jobs >= 4
    with tempfile.TemporaryDirectory(prefix="operations-observation-", dir=PROJECT / ".local") as folder:
        with database() as (url, sql):
            proof(Path(folder), url, sql, args.fault_binary.resolve(), args.jobs)
