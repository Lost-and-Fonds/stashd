"""Exercise admission caps and interrupted custody through the live Filesystem worker."""

from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile

import acceptance
from acceptance import PROJECT, await_state, child, cli, database, reply, run as invoke, snapshot
from broadcast_acceptance import drain
from custody_acceptance import Vault, envelope
from discovery_acceptance import pages
from publication_acceptance import object_path, physical
from transaction_acceptance import journal


def abort_uncommitted_seal(sql, worker):
    # This is the first SQL fence inside checkpoint(), still in its transaction.
    backend = sql("""
        SELECT pid FROM pg_stat_activity
        WHERE state='idle in transaction' AND xact_start IS NOT NULL
          AND query ~* '^select [(]?exists[ (]'
          AND query ~* 'from "?attempts"? where '
          AND datname=current_database()
    """)
    assert backend.isdigit(), backend
    assert sql(f"SELECT pg_terminate_backend({backend}, 5000)") == "t"
    worker.kill()
    assert worker.wait(timeout=5) == -signal.SIGKILL


def contract(workspace, authority, sql):
    vault, fault_binary = authority.root, authority.binary
    source = workspace / "source"
    source.mkdir()
    env = authority.env
    cli(env, "migrate", "--force")
    files = {f"note-{i:03d}": str(i).encode() for i in range(101)}
    for path, data in files.items():
        (source / path).write_bytes(data)
    input_id = reply(env, "input:create", "filesystem", str(source))["id"]

    def discover():
        run = reply(env, "input:discover", input_id)["run_id"]
        assert reply(env, "operations:work")["assignment_id"]
        assert reply(env, "input:discovery", run)["items"] == len(files)
        return run

    run = discover()
    with ThreadPoolExecutor(max_workers=2) as pool:
        receipts = [pool.submit(reply, env, "input:acquire", run) for _ in range(2)]
        assert sorted(receipt.result()["new_sources"] for receipt in receipts) == [0, 100]
    assert reply(env, "input:admission", run)["outstanding"] == 100
    assert sql("SELECT count(*) FROM acquisitions") == "100"

    with subprocess.Popen(
        [str(fault_binary), "operations:work"], cwd=PROJECT, text=True,
        env={**env, "STASHD_PUBLICATION_PAUSE": "acquisition-custody-accepted"},
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    ) as process:
        try:
            def stopped():
                if process.poll() is not None:
                    raise AssertionError(process.communicate())
                return "\nState:\tT" in Path(f"/proc/{process.pid}/status").read_text()
            await_state(stopped)
            transaction, assignment, path = sql("""
                SELECT c.transaction_id, c.assignment_id, i.observation->>'relative_path'
                FROM acquisitions c JOIN discovery_items i USING(run_id,source_id)
                  JOIN demands d ON d.assignment_id=c.assignment_id
                  JOIN attempts t ON t.demand_id=d.id WHERE t.ended_at IS NULL
            """).split("|")
            records = sorted((authority.journal / "scopes" / transaction).glob("[0-9]*.json"))
            accepted = envelope(records[-1])[0]["event"]["accepted"]
            prepared = authority.journal / "prepared" / accepted["prepared"]["id"] / "payload"
            assert prepared.read_bytes() == files[path]
            assert accepted["receipt"]["evidence"]["digest"] == hashlib.sha512(files[path]).hexdigest()
            assert not journal(vault, transaction).exists()
            assert sql("SELECT count(*) FROM pg_stat_activity WHERE state='idle in transaction'") == "0"
            process.kill()
            assert process.wait(timeout=5) == -signal.SIGKILL
            assert reply(env, "input:admission", run)["settled"] == 0
        finally:
            if process.poll() is None:
                process.kill()
            process.communicate(timeout=5)
    missing = workspace / "offline-file"
    (source / path).rename(missing)
    sql(f"""
        UPDATE attempts SET lease_until=clock_timestamp() - interval '1 second'
        WHERE demand_id IN (SELECT id FROM demands WHERE assignment_id='{assignment}')
    """)
    assert reply(env, "operations:work")["assignment_id"] == assignment
    assert reply(env, "operations:status", assignment)["state"] == "completed"
    assert not (journal(vault, transaction) / "custody-0").exists()
    missing.rename(source / path)

    invoke(str(fault_binary), "operations:work", "--limit", "100", env=env, timeout=180)
    status = reply(env, "input:admission", run)
    assert status["settled"] == 100 and status["outstanding"] == 0, status
    assert reply(env, "input:acquire", run)["new_sources"] == 1
    cli(env, "operations:work", "--once")
    assert reply(env, "input:admission", run)["status"] == "complete"
    result = sql(f"""
        SELECT json_agg(d.result)::text FROM acquisitions c
        JOIN demands d ON d.assignment_id=c.assignment_id WHERE c.run_id='{run}'
    """)
    items = json.loads(result)
    assert len({row["item"]["object_id"] for row in items}) == 101
    verified = {}
    for receipt in items:
        item = receipt["item"]
        physical(vault, item["object_id"], "v1")
        record = reply(env, "item:inspect", item["object_id"], "v1")
        path = record["metadata"]["stashd.filesystem.source"]["path"]
        pin = record["pins"][0]
        physical(vault, pin["object_id"], "v1")
        data = (object_path(vault, pin["object_id"]) / "v1/content/data.bin").read_bytes()
        verified[path] = data
    assert verified == files

    before = {key: value for key, value in snapshot(vault).items() if "stashd-custody" not in str(key)}
    rescan = discover()
    reply(env, "input:acquire", rescan)
    invoke(str(fault_binary), "operations:work", "--limit", "100", env=env, timeout=180)
    reply(env, "input:acquire", rescan)
    cli(env, "operations:work", "--once")
    assert reply(env, "input:admission", rescan)["status"] == "complete"
    assert sql(f"""
        SELECT count(*) FROM acquisitions c JOIN demands d ON d.assignment_id=c.assignment_id
        WHERE c.run_id='{rescan}' AND d.result->>'status'='unchanged'
    """) == "101"
    assert {key: value for key, value in snapshot(vault).items() if "stashd-custody" not in str(key)} == before
    print("101 Filesystem acquisitions, source-offline recovery after worker death and unchanged rescan: passed", flush=True)

    one = workspace / "single"
    one.mkdir()
    data = b"\xffpreserved before SQL acknowledgement"
    (one / "file").write_bytes(data)
    config = reply(env, "input:create", "filesystem", str(one))["id"]
    stash = reply(env, "stash:create", "Lost receipt")["id"]
    cli(env, "stash:input:attach", stash, config)
    run = reply(env, "input:discover", config)["run_id"]
    drain(env)
    work = reply(env, "input:acquire", run)
    assignment = work["assignment_id"]
    [receipt] = pages(env, "input:acquisitions", run)
    transaction = receipt["id"]
    assert receipt["status"] == "pending"
    [member] = pages(env, "stash:items", stash)
    assert member["availability"] == {"state": "unpublished"}
    sql("""
        CREATE FUNCTION hold_acquisition_result() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN PERFORM pg_sleep(60); RETURN NEW; END $$;
        CREATE TRIGGER hold_acquisition_result BEFORE UPDATE OF result ON demands
        FOR EACH ROW WHEN (NEW.result::text LIKE '%"transaction_id"%') EXECUTE FUNCTION hold_acquisition_result();
    """)
    with child(env, "operations:work") as worker:
        def blocked():
            if worker.poll() is not None:
                raise AssertionError((worker.communicate(), reply(env, "operations:status", assignment)))
            return sql("""SELECT pid FROM pg_stat_activity WHERE wait_event='PgSleep'
                          AND query ~* '^update "?demands"? '""")
        backend = await_state(blocked)
        [item] = pages(env, "stash:items", stash)
        assert item["availability"] == {"state": "available", "version": "v1"}
        physical(vault, item["object_id"], "v1")
        [pin] = reply(env, "item:inspect", item["object_id"], "v1")["pins"]
        physical(vault, pin["object_id"], "v1")
        assert (object_path(vault, pin["object_id"]) / "v1/content/data.bin").read_bytes() == data
        assert (journal(vault, transaction) / "custody-release.json").exists()
        assert pages(env, "input:acquisitions", run) == [receipt]
        before = snapshot(vault)
        shutil.rmtree(one)
        worker.kill()
        assert worker.wait(timeout=5) == -signal.SIGKILL
        assert sql(f"SELECT pg_cancel_backend({int(backend)})") == "t"
        await_state(lambda: sql(f"SELECT NOT EXISTS(SELECT 1 FROM pg_stat_activity WHERE pid={int(backend)})") == "t")
    sql("DROP TRIGGER hold_acquisition_result ON demands")
    second = workspace / "wrong-vault"
    second.mkdir()
    other_env = {**env, "VAULT_ROOT": str(second)}
    reply(other_env, "vault:init")
    rejected = cli(other_env, "input:acquire", run, check=False)
    assert rejected.returncode != 0 and "differs from the Run's admitted acquisitions" in rejected.stderr + rejected.stdout
    sql(f"""
        UPDATE attempts SET lease_until=clock_timestamp() - interval '1 second'
        WHERE demand_id IN (SELECT id FROM demands WHERE assignment_id='{assignment}')
    """)
    assert reply(env, "operations:work")["assignment_id"] == assignment
    [replayed] = pages(env, "input:acquisitions", run)
    assert replayed["status"] == "preserved" and replayed["id"] == transaction
    assert reply(env, "input:admission", run)["status"] == "complete"
    assert snapshot(vault) == before
    print("Independent Item/Asset evidence before result acceptance; source-offline replay preserves exact journal and revisions: passed", flush=True)

    bad_source = workspace / "mismatch"
    bad_source.mkdir()
    (bad_source / "file").write_bytes(b"would conflict with the journal")
    config = reply(env, "input:create", "filesystem", str(bad_source))["id"]
    run = reply(env, "input:discover", config)["run_id"]
    drain(env)
    bad_assignment = reply(env, "input:acquire", run)["assignment_id"]
    [receipt] = pages(env, "input:acquisitions", run)
    reply(env, "vault:prepare-transaction", receipt["id"], "urn:uuid:970d0c23-8846-4148-bad5-3557f614505d",
          json.dumps({"original": str(bad_source / "file")}))
    sealed = snapshot(vault)
    drain(env)
    state = reply(env, "operations:status", bad_assignment)
    assert state["state"] == "failed" and "does not belong" in state["demands"][0]["error"]
    assert snapshot(vault) == sealed

    selected = discover()
    observations = pages(env, "input:discoveries", selected)
    last = observations[-1]["source_id"]
    unknown = cli(env, "input:acquire", selected, "--source-id", "0" * 64, check=False)
    assert unknown.returncode != 0 and not pages(env, "input:acquisitions", selected)
    command = ("input:acquire", selected, "--source-id", last)
    first = reply(env, *command)
    assert first["new_sources"] == 1
    [only] = pages(env, "input:acquisitions", selected)
    assert only["source_id"] == last and only["assignment_id"] == first["assignment_id"]
    other = reply(env, "input:acquire", selected, "--source-id", observations[0]["source_id"])
    assert other["assignment_id"] != first["assignment_id"] and other["new_sources"] == 1
    again = reply(env, *command)
    assert again["assignment_id"] == first["assignment_id"] and again["new_sources"] == 0
    assert reply(env, "input:admission", selected)["admitted"] == 2
    print("Exact source selection precedes refill limits and returns only the selected Assignment")


def main():
    import argparse
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fault_binary", type=Path)
    args = parser.parse_args()
    acceptance.BIN = args.fault_binary.resolve()
    local = PROJECT / ".local"
    local.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="acquisition-", dir=local) as folder:
        with database() as (url, sql):
            authority = Vault(Path(folder) / "vault", acceptance.BIN, url)
            with authority.authority():
                contract(Path(folder), authority, sql)


if __name__ == "__main__":
    main()
