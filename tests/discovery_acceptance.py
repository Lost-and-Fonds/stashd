"""Exercise bounded Filesystem discovery through real Cataloguing and Operations processes."""

import argparse
import hashlib
import os
from pathlib import Path
import signal
import tempfile

from acceptance import PROJECT, application, await_state, child, cli, database, reply, snapshot
from publication_acceptance import stopped_at


def pages(env, command, key):
    after = ""
    accumulated = []
    while True:
        page = reply(env, command, key, after)
        assert len(page["items"]) <= 100
        accumulated.extend(page["items"])
        if not page["next"]:
            return accumulated
        assert page["next"] > after
        after = page["next"]


def contract(workspace, url, sql, fault_binary):
    vault = workspace / "vault"
    vault.mkdir()
    env = application(vault, url)
    cli(env, "migrate", "--force")
    reply(env, "vault:init")
    before = snapshot(vault)
    source = workspace / "source"
    source.mkdir()
    expected = {}
    for i in range(119):
        path = f"note-{i:03d}.txt"
        data = bytes(i % 15)
        (source / path).write_bytes(data)
        expected[path] = len(data)
    nested = source / "nested"
    nested.mkdir()
    (nested / "λ original").write_bytes(b"\x01\xff ")
    expected["nested/λ original"] = 3
    (source / "unsafe").symlink_to(workspace)
    os.mkfifo(source / "pipe")
    (source / "C:drive").write_bytes(b"unsupported")

    configured = reply(env, "input:create", "filesystem", str(source))
    assert reply(env, "input:create", "filesystem", str(source)) == configured
    assert cli(env, "input:create", "filesystem", str(nested), check=False).returncode != 0
    assert cli(env, "input:create", "filesystem", str(vault), check=False).returncode != 0
    source_id = configured["id"]
    stash = reply(env, "stash:create", "Discovery acceptance")["id"]
    cli(env, "stash:input:attach", stash, source_id)
    cli(env, "stash:input:attach", stash, source_id)
    request = reply(env, "input:discover", source_id)
    assert reply(env, "input:discover", source_id, "--interactive") == request
    run = request["run_id"]
    assignment = request["assignment_id"]

    # First page commit is durable; the second is in the real PostgreSQL
    # COMMIT statement but must be invisible when the worker is killed.
    sql("""
        CREATE FUNCTION hold_second_checkpoint() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN PERFORM pg_sleep(60); RETURN NEW; END $$;
        CREATE CONSTRAINT TRIGGER hold_second_checkpoint AFTER UPDATE ON discovery_runs
        DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (NEW.batches = 2)
        EXECUTE FUNCTION hold_second_checkpoint();
    """)
    with child(env, "operations:work") as worker:
        def committing():
            if worker.poll() is not None:
                raise AssertionError((worker.communicate(), reply(env, "operations:status", assignment)))
            return sql("SELECT pid FROM pg_stat_activity WHERE wait_event='PgSleep' AND query='COMMIT'")
        backend = await_state(committing)
        status = reply(env, "input:discovery", run)
        assert status["batches"] == 1 and status["continuation"] and status["coverage"] is None
        previous = pages(env, "input:discoveries", run)
        assert 95 <= len(previous) <= 100
        assert len(pages(env, "stash:items", stash)) == len(previous)
        worker.kill()
        assert worker.wait(timeout=5) == -9
        assert sql(f"SELECT pg_cancel_backend({int(backend)})") == "t"
        await_state(lambda: sql(f"SELECT NOT EXISTS(SELECT 1 FROM pg_stat_activity WHERE pid={int(backend)})") == "t")
    sql("DROP TRIGGER hold_second_checkpoint ON discovery_runs")
    assert pages(env, "input:discoveries", run) == previous
    sql(f"""
        UPDATE attempts SET lease_until=clock_timestamp() - interval '1 second'
        WHERE demand_id IN (SELECT id FROM demands WHERE assignment_id='{assignment}')
    """)
    assert reply(env, "operations:work")["assignment_id"] == assignment
    status = reply(env, "input:discovery", run)
    assert status["status"] == "finished" and status["continuation"] is None
    assert status["coverage"]["kind"] == "partial" and status["coverage"]["excluded"] == 3
    assert status["items"] == len(expected)
    records = pages(env, "input:discoveries", run)
    observed = {row["observation"]["relative_path"]: row for row in records}
    assert len(records) == len(observed) == len(expected)
    assert {path: row["observation"]["size"] for path, row in observed.items()} == expected
    for path, row in observed.items():
        assert row["source_id"] == hashlib.sha256(path.encode()).hexdigest()
    assert set(row["uri"] for row in pages(env, "stash:items", stash)) == {row["item_uri"] for row in records}
    assert reply(env, "operations:status", assignment)["demands"][0]["attempts"] == 2
    assert snapshot(vault) == before

    removed = source / "note-000.txt"
    removed.unlink()
    (source / "unsafe").unlink()
    (source / "pipe").unlink()
    (source / "C:drive").unlink()
    (source / "added").write_bytes(b"new")
    successor = reply(env, "input:discover", source_id)
    assert successor["run_id"] != run
    reply(env, "operations:work")
    assert reply(env, "input:discovery", successor["run_id"])["coverage"] == {"kind":"exhaustive"}
    updated = {row["observation"]["relative_path"]: row for row in pages(env, "input:discoveries", successor["run_id"])}
    assert "added" in updated and removed.name not in updated
    for path in set(expected) - {removed.name}:
        assert updated[path]["item_uri"] == observed[path]["item_uri"]
    assert observed[removed.name]["item_uri"] in {row["uri"] for row in pages(env, "stash:items", stash)}
    print("Filesystem discovery, atomic checkpoint restart, coverage, pagination and stable Catalogue identities: passed", flush=True)

    if fault_binary:
        receipt = reply(env, "input:discover", source_id)
        assignment, run = receipt["assignment_id"], receipt["run_id"]
        cli(env, "operations:pause", assignment)
        assert sql(f"SELECT pause FROM assignments WHERE id='{assignment}'") == "paused"
        assert cli(env, "operations:work").stdout == ""
        cli(env, "operations:resume", assignment)
        with stopped_at(fault_binary, env, ["operations:work"], "discovery-checkpoint-accepted") as active:
            assert sql(f"SELECT count(*) FROM discovery_items WHERE run_id='{run}'") == "100"
            cli(env, "operations:pause", assignment)
            assert reply(env, "operations:status", assignment)["state"] == "pausing"
            assert active.poll() is None and cli(env, "operations:work").stdout == ""
            active.send_signal(signal.SIGCONT)
            _, error = active.communicate(timeout=5)
            assert active.returncode == 0, error
        assert reply(env, "operations:status", assignment)["state"] == "paused"
        assert sql(f"SELECT count(*) FROM discovery_items WHERE run_id='{run}'") == "100"
        assert cli(env, "operations:work").stdout == ""
        assert reply(env, "input:discover", source_id) == receipt
        cli(env, "operations:resume", assignment)
        assert reply(env, "operations:work")["assignment_id"] == assignment
        assert sql(f"""
            SELECT string_agg(t.outcome,',' ORDER BY t.id)
            FROM attempts t JOIN demands d ON t.demand_id=d.id
            WHERE d.assignment_id='{assignment}' AND d.retry_failures=0
        """) == "paused,succeeded"
        assert pages(env, "input:discoveries", run) == pages(env, "input:discoveries", successor["run_id"])
        print("Safe-pause request persists separately from achieved pause; new worker resumes the committed position: passed", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fault-binary", type=Path)
    args = parser.parse_args()
    local = PROJECT / ".local"
    local.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="discovery-", dir=local) as workspace:
        with database() as (url, sql):
            contract(Path(workspace), url, sql, args.fault_binary.resolve() if args.fault_binary else None)


if __name__ == "__main__":
    main()
