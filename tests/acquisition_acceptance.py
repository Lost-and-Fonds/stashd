"""Exercise admission caps and interrupted custody through the live Filesystem worker."""

from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile

from acceptance import PROJECT, application, await_state, cli, database, reply, snapshot
from publication_acceptance import object_path, physical
from transaction_acceptance import journal


def contract(workspace, fault_binary, url, sql):
    vault = workspace / "vault"
    source = workspace / "source"
    vault.mkdir()
    source.mkdir()
    env = application(vault, url)
    cli(env, "migrate", "--force")
    reply(env, "vault:init")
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
        env={**env, "STASHD_PUBLICATION_PAUSE": "transaction-candidate-sealed"},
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
            assert (journal(vault, transaction) / "custody-0").read_bytes() == files[path]
            assert not (journal(vault, transaction) / "plan.json").exists()
            process.kill()
            assert process.wait(timeout=5) == -signal.SIGKILL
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

    cli(env, "operations:work", "--limit", "100")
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

    before = snapshot(vault)
    rescan = discover()
    reply(env, "input:acquire", rescan)
    cli(env, "operations:work", "--limit", "100")
    reply(env, "input:acquire", rescan)
    cli(env, "operations:work", "--once")
    assert reply(env, "input:admission", rescan)["status"] == "complete"
    assert sql(f"""
        SELECT count(*) FROM acquisitions c JOIN demands d ON d.assignment_id=c.assignment_id
        WHERE c.run_id='{rescan}' AND d.result->>'status'='unchanged'
    """) == "101"
    assert snapshot(vault) == before
    print("101 per-file acquisitions, cap under contention, custody restart without source, exact bytes and unchanged rescan: passed", flush=True)


def main():
    import argparse
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fault_binary", type=Path)
    args = parser.parse_args()
    local = PROJECT / ".local"
    local.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="acquisition-", dir=local) as folder:
        with database() as (url, sql):
            contract(Path(folder), args.fault_binary.resolve(), url, sql)


if __name__ == "__main__":
    main()
