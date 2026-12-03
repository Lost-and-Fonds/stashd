"""Test external discovery over real sandboxed RPC and PostgreSQL commit failures."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile

from acceptance import PROJECT, application, await_state, child, cli, database, reply
from discovery_acceptance import pages
from plugin_acceptance import copy_sdk


def contract(workspace, fixture, url, sql):
    store = workspace / "installed"
    store.mkdir(mode=0o700)
    env = application(workspace / "no-vault", url)
    del env["VAULT_ROOT"]
    env["STASHD_PLUGIN_ROOT"] = str(store)
    observed = {**env, "RUST_LOG": "debug", "LOG_CHANNEL": "stderr"}
    cli(env, "migrate", "--force")
    package = workspace / "sdk"
    copy_sdk(fixture, package)
    pin = reply(env, "plugin:install", str(package))["revision"]
    configured = reply(env, "input:create-external", "minimal-input", pin, "input", "fixture:binary")
    assert configured["resolved"] == "binary"
    assert reply(env, "input:create-external", "minimal-input", pin, "input", "fixture:binary") == configured

    def acquire_run(input_id, intent="complete"):
        return reply(env, "input:discover", input_id, "--intent", intent)

    input_id = configured["id"]
    stash = reply(env, "stash:create", "Published SDK sources")["id"]
    cli(env, "stash:input:attach", stash, input_id)
    first = acquire_run(input_id)
    run = first["run_id"]
    assert reply(env, "input:discover", input_id, "--interactive") == first
    assert sql("SELECT count(*) FROM demands") == "1"
    sql("""
        CREATE FUNCTION reject_terminal() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN IF NEW.coverage IS NOT NULL THEN RAISE EXCEPTION 'fault at commit'; END IF; RETURN NEW; END $$;
        CREATE CONSTRAINT TRIGGER reject_terminal AFTER UPDATE ON discovery_runs
        DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_terminal();
    """)
    after_rejection = cli(observed, "operations:work").stderr
    assert after_rejection.count("DiscoveryCheckpointCommitted") == 1 and run in after_rejection
    assert "DiscoveryRunCompleted" not in after_rejection
    assert reply(env, "operations:status", first["assignment_id"])["state"] == "failed"
    status = reply(env, "input:discovery", run)
    assert status["batches"] == 1 and status["items"] == 1 and status["coverage"] is None
    assert json.loads(status["continuation"]) == "after-binary"
    before = pages(env, "input:discoveries", run)
    assert len(before) == 1 and before[0]["observation"]["reference"] == "fixture:bytes"
    assert len(pages(env, "stash:items", stash)) == 1
    sql("DROP TRIGGER reject_terminal ON discovery_runs")

    # Install a changed revision and take the configured one offline during resume.
    # It must fail closed, and only the old package can finish the same Run.
    entry = package / "input.php"
    entry.write_text(entry.read_text().replace("after-binary", "new-checkpoint"))
    assert reply(env, "plugin:install", str(package))["revision"] != pin
    installed, unavailable = store / pin, workspace / "offline-revision"
    installed.rename(unavailable)
    missing = acquire_run(input_id)
    assert missing["run_id"] == run and missing["assignment_id"] != first["assignment_id"]
    reply(env, "operations:work")
    assert reply(env, "operations:status", missing["assignment_id"])["state"] == "failed"
    assert reply(env, "input:discovery", run)["batches"] == 1
    unavailable.rename(installed)
    resumed = acquire_run(input_id)
    assert resumed["run_id"] == run and resumed["assignment_id"] != missing["assignment_id"]
    after_resume = cli(observed, "operations:work").stderr
    assert after_resume.count("DiscoveryRunCompleted") == 1 and run in after_resume
    assert "DiscoveryCheckpointCommitted" not in after_resume
    status = reply(env, "input:discovery", run)
    assert status["coverage"] == {"kind": "exhaustive", "refresh_state": None}
    assert status["batches"] == 2 and status["continuation"] is None
    assert pages(env, "input:discoveries", run) == before

    package = workspace / "peer"
    package.mkdir()
    peer = package / "wire.php"
    shutil.copyfile(PROJECT / "tests/fixtures/discovery_peer.php", peer)
    peer.chmod(0o700)
    (package / "stashd-plugin.json").write_text(json.dumps({
        "id": "discovery-peer", "version": "1", "contract": "stashd:plugin@0.19.0",
        "components": {"input": {"world": "input-world", "artifact": peer.name}},
    }))
    pin = reply(env, "plugin:install", str(package))["revision"]

    def configure(source):
        return reply(env, "input:create-external", "discovery-peer", pin, "input", source)["id"]

    for mode in ("over-limit", "invalid-partial", "no-terminal"):
        admitted = acquire_run(configure(mode))
        reply(env, "operations:work")
        assert reply(env, "operations:status", admitted["assignment_id"])["state"] == "failed"
        status = reply(env, "input:discovery", admitted["run_id"])
        assert status["batches"] == status["items"] == 0 and status["coverage"] is None

    lost = acquire_run(configure("lost-terminal"))
    reply(env, "operations:work")
    status = reply(env, "operations:status", lost["assignment_id"])
    assert status["state"] == "completed", status
    assert reply(env, "input:discovery", lost["run_id"])["coverage"]["kind"] == "exhaustive"
    item = pages(env, "input:discoveries", lost["run_id"])[0]["observation"]
    assert item["id"] == "α" * 1800 + "\0item" and item["reference"] == "reference\0"
    assert item["size-bytes"] == str(2**64 - 1)

    refresh = configure("refresh")
    base = acquire_run(refresh)
    reply(env, "operations:work")
    assert reply(env, "input:discovery", base["run_id"])["coverage"]["refresh_state"] == "\0baselineλ"
    assert reply(env, "input:discovery", base["run_id"])["items"] == 1
    for _ in range(2):
        partial = acquire_run(refresh, "refresh")
        reply(env, "operations:work")
        coverage = reply(env, "input:discovery", partial["run_id"])["coverage"]
        assert coverage["kind"] == "partial" and coverage["deficiencies"][0]["disposition"] == "unknown"
        assert pages(env, "input:discoveries", base["run_id"]) == pages(env, "input:discoveries", partial["run_id"])
    assert json.loads(sql(f"SELECT refresh_state FROM external_input_pins WHERE input_id='{refresh}'")) == "\0baselineλ"
    discovery_modes(env, configure("distinct-work"), configure("independent-work"), url, sql)
    retry_budget(env, configure("retry-budget"), sql)
    cancelled_discovery(env, configure("cancel-live"), sql)
    print("External discovery: unmodified SDK restart, exact pin, rejected batches, lost terminal acknowledgment and refresh baselines passed", flush=True)


def discovery_modes(env, input_id, independent_input, url, sql):
    complete = reply(env, "input:discover", input_id)
    sql(f"""
        CREATE FUNCTION hold_complete() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN PERFORM pg_sleep(60); RETURN NEW; END $$;
        CREATE CONSTRAINT TRIGGER hold_complete AFTER UPDATE ON discovery_runs
        DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
        WHEN (NEW.id='{complete["run_id"]}'::uuid) EXECUTE FUNCTION hold_complete();
    """)
    with child(env, "operations:work") as worker:
        backend = await_state(lambda: sql(
            "SELECT pid FROM pg_stat_activity WHERE wait_event='PgSleep' AND query='COMMIT'"
        ))
        with subprocess.Popen(
            ["psql", "-XqAt", "-v", "ON_ERROR_STOP=1", url], text=True,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        ) as barrier:
            barrier.stdin.write(f"BEGIN; SELECT id FROM inputs WHERE id='{input_id}' FOR NO KEY UPDATE;\n")
            barrier.stdin.flush()
            assert barrier.stdout.readline().strip() == input_id
            with ThreadPoolExecutor(max_workers=4) as pool:
                requests = [
                    pool.submit(reply, env, "input:discover", input_id, "--intent", "refresh", "--interactive")
                    for _ in range(4)
                ]
                try:
                    await_state(lambda: sql("""
                        SELECT count(*) FROM pg_stat_activity a JOIN pg_locks l ON l.pid = a.pid
                        WHERE a.wait_event_type = 'Lock' AND l.relation = 'inputs'::regclass
                          AND l.mode = 'RowShareLock' AND l.granted
                    """) == "4")
                finally:
                    barrier.stdin.write("COMMIT;\n")
                    barrier.stdin.flush()
                refreshes = [request.result() for request in requests]
            barrier.stdin.close()
            assert barrier.wait(timeout=5) == 0
        refresh = refreshes[0]
        assert all(r == refresh for r in refreshes)
        assert complete["run_id"] != refresh["run_id"]
        assert complete["assignment_id"] != refresh["assignment_id"]
        waiting = reply(env, "operations:status", refresh["assignment_id"])
        assert waiting["state"] == "blocked" and waiting["predecessor"] == complete["assignment_id"]
        assert sql(f"""
            SELECT string_agg(work_key || ':' || priority, ',' ORDER BY work_key)
            FROM assignments WHERE id IN ('{complete["assignment_id"]}', '{refresh["assignment_id"]}')
        """) == f"{input_id}/complete:0,{input_id}/refresh:1"
        independent = reply(env, "input:discover", independent_input)
        with child(env, "operations:work") as other_worker:
            def refresh_attempts():
                return int(sql(f"""
                    SELECT count(*) FROM attempts t JOIN demands d ON t.demand_id=d.id
                    WHERE d.assignment_id='{refresh["assignment_id"]}'
                """))

            await_state(lambda: refresh_attempts() or other_worker.poll() is not None)
            assert refresh_attempts() == 0, "Refresh claimed before Complete finished"
            output, error = other_worker.communicate(timeout=5)
            assert other_worker.returncode == 0, error
            assert json.loads(output)["assignment_id"] == independent["assignment_id"]
        assert cli(env, "operations:work").stdout == ""
        assert refresh_attempts() == 0
        assert worker.poll() is None
        worker.kill()
        assert worker.wait(timeout=5) == -9
        assert sql(f"SELECT pg_cancel_backend({int(backend)})") == "t"
        await_state(lambda: sql(f"SELECT NOT EXISTS(SELECT 1 FROM pg_stat_activity WHERE pid={int(backend)})") == "t")
    sql("DROP TRIGGER hold_complete ON discovery_runs")
    sql(f"""
        UPDATE attempts SET lease_until=clock_timestamp() - interval '1 second'
        WHERE demand_id IN (SELECT id FROM demands WHERE assignment_id='{complete["assignment_id"]}')
    """)
    assert reply(env, "operations:work")["assignment_id"] == complete["assignment_id"]
    assert reply(env, "operations:work")["assignment_id"] == refresh["assignment_id"]
    for intent, receipt in (("complete", complete), ("refresh", refresh)):
        run = receipt["run_id"]
        observation = json.loads(sql(f"SELECT observation::text FROM discovery_items WHERE run_id='{run}'"))
        assert observation["id"] == intent
        assert sql(f"SELECT coverage->>'refresh_state' FROM discovery_runs WHERE id='{run}'") == intent
    assert sql(f"SELECT refresh_state FROM external_input_pins WHERE input_id='{input_id}'") == '"refresh"'
    print("Complete and Refresh retain distinct Work through an overlapping admission and interrupted execution", flush=True)


def retry_budget(env, input_id, sql):
    receipt = reply(env, "input:discover", input_id)
    run = receipt["run_id"]
    assignment = receipt["assignment_id"]
    key = f"assignment_id='{assignment}'"
    for failure in range(1, 5):
        assert reply(env, "operations:work")["assignment_id"] == assignment
        pending = reply(env, "operations:status", assignment)
        assert pending["state"] == ("retry_delayed" if failure < 4 else "needs_attention")
        assert pending["demands"][0]["retry_failures"] == failure
        assert pending["demands"][0]["last_failure"]["kind"] == "retryable"
        assert sql(f"""
            SELECT (retry_failures={failure} AND finished_at IS NULL AND result IS NULL AND error IS NULL)::int
            FROM demands WHERE {key}
        """) == "1"
        backoff = float(sql(f"""
            SELECT extract(epoch FROM d.available_at-t.ended_at)
            FROM demands d JOIN attempts t ON t.demand_id=d.id WHERE d.{key}
            ORDER BY t.id DESC LIMIT 1
        """))
        assert (2**failure - 0.1) < backoff < (2**failure * 1.25)
        assert cli(env, "operations:work").stdout == ""
        assert sql(f"SELECT continuation FROM discovery_runs WHERE id='{run}'") == json.dumps(str(failure))
        sql(f"UPDATE demands SET available_at=clock_timestamp() WHERE {key}")

    assert cli(env, "operations:work").stdout == ""
    assert reply(env, "input:discover", input_id) == receipt
    cli(env, "operations:retry", assignment)
    assert cli(env, "operations:retry", assignment, check=False).returncode != 0
    assert reply(env, "operations:work")["assignment_id"] == assignment
    history = sql(f"""
        SELECT string_agg(coalesce(t.failure_kind,t.outcome),',' ORDER BY t.id)
        FROM attempts t JOIN demands d ON d.id=t.demand_id WHERE d.{key}
    """)
    assert history == "retryable,retryable,retryable,retryable,succeeded"
    assert sql("SELECT count(*) FROM attempts WHERE failure LIKE '%fixture raw diagnostic%'") == "0"
    assert sql(f"SELECT coverage->>'kind' FROM discovery_runs WHERE id='{run}'") == "exhaustive"
    assert sql(f"SELECT count(*) FROM discovery_items WHERE run_id='{run}'") == "5"
    assert reply(env, "operations:status", assignment)["state"] == "completed"
    print("Typed retry, finite automatic budget, and same-Assignment continuation after manual retry: passed", flush=True)


def cancelled_discovery(env, input_id, sql):
    receipt = reply(env, "input:discover", input_id)
    assignment, run = receipt["assignment_id"], receipt["run_id"]
    with child(env, "operations:work") as worker:
        def process_tree(pid):
            children = []
            for task in Path(f"/proc/{pid}/task").iterdir():
                children.extend(map(int, (task / "children").read_text().split()))
            return children + [descendant for c in children for descendant in process_tree(c)]

        def descendant():
            try:
                for pid in process_tree(worker.pid):
                    if Path(f"/proc/{pid}/cmdline").read_bytes() == b"/usr/bin/sleep\0" + b"67\0":
                        return pid
            except FileNotFoundError:
                return None

        running = await_state(descendant)
        assert sql(f"SELECT continuation FROM discovery_runs WHERE id='{run}'") == '"last-acknowledged"'
        worker.send_signal(signal.SIGSTOP)
        await_state(lambda: "\nState:\tT" in Path(f"/proc/{worker.pid}/status").read_text())
        cli(env, "operations:cancel", assignment)
        assert reply(env, "operations:status", assignment)["state"] == "cancelling"
        assert Path(f"/proc/{running}").exists()
        assert sql(f"SELECT coverage IS NULL AND abandoned_at IS NOT NULL FROM discovery_runs WHERE id='{run}'") == "t"
        assert cli(env, "operations:work").stdout == ""
        sql(f"""
            UPDATE attempts SET lease_until=clock_timestamp()-interval '1 second'
            WHERE demand_id IN (SELECT id FROM demands WHERE assignment_id='{assignment}')
        """)
        assert cli(env, "operations:work").stdout == ""
        worker.send_signal(signal.SIGCONT)

        def cancelled():
            if sql(f"SELECT cancelled_at IS NOT NULL FROM assignments WHERE id='{assignment}'") == "t":
                assert not Path(f"/proc/{running}").exists(), "Durable cancellation preceded namespace reap"
                return True
        await_state(cancelled)
        _, error = worker.communicate(timeout=5)
        assert worker.returncode == 0, error
    assert reply(env, "input:discovery", run)["status"] == "cancelled"
    assert sql(f"""
        SELECT t.outcome || '/' || (d.result IS NULL)::text || '/' || d.retry_failures
        FROM attempts t JOIN demands d ON d.id=t.demand_id WHERE d.assignment_id='{assignment}'
    """) == "cancelled/true/0"
    assert len(pages(env, "input:discoveries", run)) == 1
    subsequent = reply(env, "input:discover", input_id)
    assert subsequent["assignment_id"] != assignment and subsequent["run_id"] != run
    cli(env, "operations:cancel", subsequent["assignment_id"])
    assert reply(env, "operations:status", subsequent["assignment_id"])["state"] == "cancelled"
    assert sql(f"""
        SELECT count(*) FROM attempts t JOIN demands d ON d.id=t.demand_id
        WHERE d.assignment_id='{subsequent["assignment_id"]}'
    """) == "0"
    print("Durable cancellation distinguishes live request, namespace reap and queued settlement: passed", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fixture", type=Path)
    args = parser.parse_args()
    local = PROJECT / ".local"
    local.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="external-discovery-", dir=local) as folder:
        with database() as (url, sql):
            contract(Path(folder), args.fixture.resolve(), url, sql)


if __name__ == "__main__":
    main()
