"""Reconcile changed, same-key fixity obligations through PostgreSQL and real OCFL publication."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import shutil
import signal
import tempfile

from acceptance import PROJECT, application, cli, database, reply, run, snapshot
from publication_acceptance import physical, stopped_at


def proof(workspace, url, sql, fault_binary, previous_binary):
    vault = workspace / "vault"
    vault.mkdir()
    env = application(vault, url)
    reply(env, "vault:init")
    uri = "urn:example:fixity-follow-up"
    source = workspace / "payload"

    def publish(number):
        source.write_bytes(f"physical bytes for version {number}\n".encode())
        asset = reply(env, "asset:import", uri, "master", "data.bin", str(source))
        assert asset["version"] == f"v{number}"
        object_id = asset["object_id"]
        physical(vault, object_id, asset["version"])
        return object_id

    object_id = publish(1)
    args = ("vault:request-inspection", object_id)
    point = "fixity-read-acknowledged-snapshot"
    if previous_binary:
        run(str(previous_binary), "migrate", "--force", env=env)
        old = json.loads(run(str(previous_binary), *args, env=env).stdout)["assignment_id"]
        assert sql(f"SELECT input->>'minimum_head' IS NULL FROM demands WHERE assignment_id='{old}'") == "t"
        cli(env, "migrate", "--force")
        assert reply(env, "operations:work")["assignment_id"] == old
        assert reply(env, "operations:status", old)["demands"][0]["result"]["head"] == "v1"
        print("Real previous-binary Demand survives migration and executes with the new worker", flush=True)
    else:
        cli(env, "migrate", "--force")

    first = reply(env, *args)["assignment_id"]
    with stopped_at(fault_binary, env, ["operations:work"], point) as older:
        assert reply(env, "operations:status", first)["state"] == "running"
        publish(2)
        assert reply(env, *args)["assignment_id"] == first
        assert reply(env, "operations:status", first)["follow_up_watermark"] == 2
        publish(3)
        with ThreadPoolExecutor(max_workers=6) as pool:
            assert set(pool.map(lambda _: reply(env, *args, "--interactive")["assignment_id"], range(6))) == {first}
        assert sql(f"""
            SELECT a.follow_up->>'minimum_head' || '/' || count(d.*)::text
            FROM assignments a JOIN demands d ON d.assignment_id=a.id WHERE a.id='{first}' GROUP BY a.id
        """) == "v3/1"
        assert cli(env, "operations:work").stdout == ""
        before = snapshot(vault)
        older.send_signal(signal.SIGCONT)
        output, error = older.communicate(timeout=5)
        assert older.returncode == 0, error
        assert json.loads(output)["assignment_id"] == first
    assert sql(f"""
        SELECT string_agg((input->>'minimum_head') || '/' || coalesce(result->>'head','pending'),',' ORDER BY id)
        FROM demands WHERE assignment_id='{first}'
    """) == "v1/v1,v3/pending"
    assert reply(env, "operations:work")["assignment_id"] == first
    status = reply(env, "operations:status", first)
    assert status["state"] == "completed" and status["follow_up_watermark"] is None
    assert [demand["result"]["head"] for demand in status["demands"]] == ["v1", "v3"]
    assert snapshot(vault) == before and cli(env, "operations:work").stdout == ""

    interrupted = reply(env, *args)["assignment_id"]
    with stopped_at(fault_binary, env, ["operations:work"], point) as older:
        publish(4)
        assert reply(env, *args)["assignment_id"] == interrupted
        sql("""
            CREATE FUNCTION deny_follow_up() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN RAISE EXCEPTION 'follow-up insert rejected'; END $$;
            CREATE TRIGGER deny_follow_up BEFORE INSERT ON demands FOR EACH ROW
            WHEN (NEW.input->>'minimum_head' = 'v4') EXECUTE FUNCTION deny_follow_up();
        """)
        older.send_signal(signal.SIGCONT)
        _, error = older.communicate(timeout=5)
        assert older.returncode != 0 and "follow-up insert rejected" in error
    assert sql(f"""
        SELECT a.follow_up->>'minimum_head' || '/' || (d.finished_at IS NULL)::text
        FROM assignments a JOIN demands d ON d.assignment_id=a.id WHERE a.id='{interrupted}'
    """) == "v4/true"
    assert reply(env, "operations:status", interrupted)["state"] == "running"
    sql(f"""
        DROP TRIGGER deny_follow_up ON demands;
        UPDATE attempts SET lease_until=clock_timestamp()-interval '1 second'
        WHERE demand_id IN (SELECT id FROM demands WHERE assignment_id='{interrupted}');
    """)
    before = snapshot(vault)
    assert reply(env, "operations:work")["assignment_id"] == interrupted
    status = reply(env, "operations:status", interrupted)
    demand, = status["demands"]
    assert demand["result"]["head"] == "v4" and demand["attempts"] == 2
    assert status["state"] == "completed" and status["follow_up_watermark"] is None
    assert sql(f"""
        SELECT string_agg(t.outcome,',' ORDER BY t.id) FROM attempts t JOIN demands d ON d.id=t.demand_id
        WHERE d.assignment_id='{interrupted}'
    """) == "interrupted,succeeded"
    assert snapshot(vault) == before and cli(env, "operations:work").stdout == ""

    historical = workspace / "historical-vault"
    shutil.copytree(vault, historical)
    cancel = reply(env, *args)["assignment_id"]
    with stopped_at(fault_binary, env, ["operations:work"], point) as older:
        publish(5)
        assert reply(env, *args)["assignment_id"] == cancel
        assert reply(env, "operations:status", cancel)["follow_up_watermark"] == 5
        cli(env, "operations:cancel", cancel)
        assert reply(env, "operations:status", cancel)["state"] == "cancelling"
        older.send_signal(signal.SIGCONT)
        _, error = older.communicate(timeout=5)
        assert older.returncode == 0, error
    state = reply(env, "operations:status", cancel)
    assert state["state"] == "cancelled" and state["follow_up_watermark"] is None
    demand, = state["demands"]
    assert demand["cancelled_at"] and demand["result"] is None
    assert cli(env, "operations:work").stdout == ""

    latest = reply(env, *args)["assignment_id"]
    assert reply({**env, "VAULT_ROOT": str(historical)}, "operations:work")["assignment_id"] == latest
    state = reply(env, "operations:status", latest)
    assert state["state"] == "failed"
    assert "could not cover the acknowledged head" in state["demands"][0]["error"]
    print("Changed fixity observations coalesce, hand off atomically, and absorb already-covered work", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fault_binary", type=Path)
    parser.add_argument("--previous-binary", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="fixity-follow-up-", dir=PROJECT / ".local") as folder:
        with database() as (url, sql):
            proof(Path(folder), url, sql, args.fault_binary.resolve(),
                  args.previous_binary.resolve() if args.previous_binary else None)
