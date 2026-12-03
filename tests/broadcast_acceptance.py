"""Verify frozen historical Broadcast, lost report recovery, and no overwrite."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile

import acceptance
from acceptance import PROJECT, await_state, child, cli, database, reply, snapshot
from custody_acceptance import Vault
from discovery_acceptance import pages


def drain(env):
    cli(env, "operations:work", "--once")


def preserve(env, input_id):
    run = reply(env, "input:discover", input_id)["run_id"]
    drain(env)
    while True:
        reply(env, "input:acquire", run)
        drain(env)
        status = reply(env, "input:admission", run)
        assert status["failed"] == 0, status
        if status["status"] == "complete":
            return run


def contract(workspace, sql, authority, fault_binary):
    vault = authority.root
    source, output = workspace / "source", workspace / "output"
    source.mkdir()
    env = authority.env
    cli(env, "migrate", "--force")
    contested = workspace / "contested-root"
    contested.mkdir()
    with ThreadPoolExecutor(max_workers=2) as workers:
        results = list(workers.map(
            lambda command: cli(env, command, "filesystem", str(contested), check=False),
            ("input:create", "broadcast:create"),
        ))
    assert sorted(result.returncode for result in results) == [0, 1]
    assert "must be disjoint" in "".join(result.stdout + result.stderr for result in results)
    assert sql(f"""
        SELECT (SELECT count(*) FROM inputs WHERE root = '{contested}')
             + (SELECT count(*) FROM broadcasts WHERE root = '{contested}')
    """) == "1"
    (source / "nested").mkdir()
    files = {"zero": b"", "binary space": b"\x00\xff", "nested/λ": b"original"}
    for path, data in files.items():
        (source / path).write_bytes(data)
    input_id = reply(env, "input:create", "filesystem", str(source))["id"]
    broadcast = reply(env, "broadcast:create", "filesystem", str(output))["id"]
    assert not output.exists()
    assert cli(env, "broadcast:create", "filesystem", str(source / "nested"), check=False).returncode != 0
    stash = reply(env, "stash:create", "Broadcast fixture")["id"]
    cli(env, "stash:input:attach", stash, input_id)
    preserve(env, input_id)
    selection = reply(env, "stash:broadcast:select", stash, broadcast)["id"]
    (source / "nested/λ").write_bytes(b"later")
    preserve(env, input_id)
    shutil.rmtree(source)
    archive = snapshot(vault)
    build = reply(env, "broadcast:build", selection)["assignment_id"]
    sql("""
        CREATE FUNCTION hold_broadcast_report() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN PERFORM pg_sleep(60); RETURN NEW; END $$;
        CREATE TRIGGER hold_broadcast_report BEFORE UPDATE OF report ON broadcast_entries
        FOR EACH ROW WHEN (NEW.report IS NOT NULL) EXECUTE FUNCTION hold_broadcast_report();
    """)
    with child(env, "operations:work") as worker:
        def blocked():
            if worker.poll() is not None:
                raise AssertionError((worker.communicate(), reply(env, "operations:status", build)))
            return sql("""
                SELECT a.pid FROM pg_stat_activity a JOIN pg_locks l ON l.pid = a.pid
                WHERE a.wait_event = 'PgSleep' AND l.relation = 'broadcast_entries'::regclass
                  AND l.mode = 'RowExclusiveLock' AND l.granted
            """)
        backend = await_state(blocked)
        completed_paths = [path for path in output.rglob("*") if path.is_file()]
        assert len(completed_paths) == 1
        first = completed_paths[0]
        assert first.read_bytes() == files[str(first.relative_to(output))]
        first_inode = first.stat().st_ino
        assert reply(env, "broadcast:publication", selection)["items"] == []
        worker.kill()
        assert worker.wait(timeout=5) == -9
        assert sql(f"SELECT pg_cancel_backend({int(backend)})") == "t"
        await_state(lambda: sql(f"SELECT NOT EXISTS(SELECT 1 FROM pg_stat_activity WHERE pid={int(backend)})") == "t")
    sql("DROP TRIGGER hold_broadcast_report ON broadcast_entries")
    sql(f"""
        UPDATE attempts SET lease_until=clock_timestamp() - interval '1 second'
        WHERE demand_id IN (SELECT id FROM demands WHERE assignment_id='{build}')
    """)
    drain(env)
    reports = pages(env, "broadcast:publication", selection)
    status = reply(env, "broadcast:publication", selection)["status"]
    assert status == "complete" and {record["path"] for record in reports} == set(files)
    assert first.stat().st_ino == first_inode
    assert {str(p.relative_to(output)): p.read_bytes() for p in output.rglob("*") if p.is_file()} == files
    assert snapshot(vault) == archive
    assert reply(env, "broadcast:build", selection)["assignment_id"] == build
    assert cli(env, "operations:work").stdout.strip() == ""

    # A later selection names different canonical bytes. It cannot overwrite
    # the existing historical output, nor expose its provisional reports.
    current = reply(env, "stash:broadcast:select", stash, broadcast)["id"]
    denied = reply(env, "broadcast:build", current)["assignment_id"]
    drain(env)
    assert reply(env, "broadcast:publication", current)["items"] == []
    assert "cannot replace differing bytes" in reply(env, "operations:status", denied)["demands"][0]["error"]
    assert (output / "nested/λ").read_bytes() == b"original"
    outside = workspace / "outside"
    outside.write_bytes(b"unchanged")
    (output / "zero").unlink()
    (output / "zero").symlink_to(outside)
    denied = reply(env, "broadcast:build", current)["assignment_id"]
    drain(env)
    assert reply(env, "operations:status", denied)["state"] == "failed"
    assert (output / "zero").is_symlink() and outside.read_bytes() == b"unchanged"
    print("Vault-only frozen historical Broadcast, post-link worker kill, exact bytes, inode retention and confinement: passed", flush=True)

    if fault_binary:
        files["nested/λ"] = b"later"
        for mode in ("kill", "takeover"):
            stage_boundary(env, sql, stash, workspace / mode, files, fault_binary, mode)
            assert snapshot(vault) == archive
        print("Anonymous staging leaves no partial file; a live stale worker cannot publish or close its successor's Attempt", flush=True)


def stage_boundary(env, sql, stash, output, files, fault_binary, mode):
    broadcast = reply(env, "broadcast:create", "filesystem", str(output))["id"]
    selection = reply(env, "stash:broadcast:select", stash, broadcast)["id"]
    assignment = reply(env, "broadcast:build", selection)["assignment_id"]
    attempts = f"SELECT t.outcome FROM attempts t JOIN demands d ON d.id=t.demand_id WHERE d.assignment_id='{assignment}' ORDER BY t.id"
    with subprocess.Popen(
        [str(fault_binary), "operations:work"], cwd=PROJECT, text=True,
        env={**env, "STASHD_PUBLICATION_PAUSE": "broadcast-staged"},
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    ) as stale:
        try:
            def stopped():
                if stale.poll() is not None:
                    raise AssertionError(stale.communicate())
                return "\nState:\tT" in Path(f"/proc/{stale.pid}/status").read_text()
            await_state(stopped)
            assert not any(path.is_file() for path in output.rglob("*"))
            links = [str(fd.readlink()) for fd in Path(f"/proc/{stale.pid}/fd").iterdir()]
            assert any("(deleted)" in link and str(output) in link for link in links)
            assert reply(env, "broadcast:publication", selection)["items"] == []
            if mode == "kill":
                stale.kill()
                assert stale.wait(timeout=5) == -signal.SIGKILL
            sql(f"""
                UPDATE attempts SET lease_until=clock_timestamp() - interval '1 second'
                WHERE demand_id IN (SELECT id FROM demands WHERE assignment_id='{assignment}')
            """)
            with child(env, "operations:work") as successor:
                if mode == "takeover":
                    await_state(lambda: sql(attempts) == "interrupted")
                    assert stale.poll() is successor.poll() is None
                    assert not any(path.is_file() for path in output.rglob("*"))
                    stale.send_signal(signal.SIGCONT)
                    stdout, stderr = stale.communicate(timeout=8)
                    assert stale.returncode != 0 and "Attempt no longer has publication authority" in stdout + stderr
                assert successor.wait(timeout=15) == 0, successor.communicate()
        finally:
            if stale.poll() is None:
                stale.kill()
            stale.communicate(timeout=5)
    assert sql(attempts).splitlines() == ["interrupted", "succeeded"]
    assert reply(env, "operations:status", assignment)["state"] == "completed"
    assert {str(p.relative_to(output)): p.read_bytes() for p in output.rglob("*") if p.is_file()} == files


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fault-binary", type=Path, required=True)
    args = parser.parse_args()
    local = PROJECT / ".local"
    local.mkdir(exist_ok=True)
    acceptance.BIN = args.fault_binary.resolve()
    with tempfile.TemporaryDirectory(prefix="broadcast-", dir=local) as folder, database() as (url, sql):
        authority = Vault(Path(folder) / "vault", acceptance.BIN, url)
        with authority.authority():
            contract(Path(folder), sql, authority, acceptance.BIN)


if __name__ == "__main__":
    main()
