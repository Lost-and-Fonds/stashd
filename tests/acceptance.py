"""Exercise production CLI processes and independently observe PostgreSQL and Vaults."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import fcntl
import hashlib
import json
import os
from pathlib import Path
import secrets
import shutil
import signal
import subprocess
import tarfile
import tempfile
import time


PROJECT = Path(__file__).resolve().parents[1]
BIN = PROJECT / "target/debug/stashd-core"
POSTGRES = os.environ.get("STASHD_TEST_POSTGRES", "19.0")
SERVER_VERSIONS = {"18.7": "180007", "19.0": "190000"}
PHP_EVIDENCE = "7d50a9f4865b35d0cd095da5b273b0c273770631237ccd982e1b6ee2a00a76b7"


def postgres_image(version):
    assert version in SERVER_VERSIONS, version
    return f"docker.io/library/postgres:{version}-alpine"


def run(*args, env=None, check=True, timeout=15):
    result = subprocess.run(
        args, cwd=PROJECT, env=env, text=True, capture_output=True, timeout=timeout
    )
    if check and result.returncode:
        raise RuntimeError(f"{args[0]} {args[1]} exited {result.returncode}: {result.stderr}\n{result.stdout}")
    return result


def await_state(condition, timeout=12):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if result := condition():
            return result
        time.sleep(0.05)
    raise AssertionError("Timed out waiting for independently observed PostgreSQL state")


@contextmanager
def database(resources=None, *, lifecycle=None, version=POSTGRES, settings=()):
    name = f"stashd-rust-acceptance-{secrets.token_hex(6)}"
    admin_password = secrets.token_hex(24)
    password = secrets.token_hex(24)
    run(
        "podman", "run", "--detach", "--pull=never", "--rm", "--name", name,
        "--publish", "127.0.0.1::5432", "--env", f"POSTGRES_PASSWORD={admin_password}",
        postgres_image(version), *settings, timeout=30,
    )
    try:
        port = run("podman", "port", name, "5432").stdout.strip().rsplit(":", 1)[1]
        admin = f"postgresql://postgres:{admin_password}@127.0.0.1:{port}/postgres"
        url = f"postgresql://stashd_acceptance:{password}@127.0.0.1:{port}/stashd_acceptance"

        def admin_sql(statement):
            return run("psql", "-XqAt", admin, "-c", statement, check=False)

        await_state(lambda: admin_sql("select 1").returncode == 0)
        start = admin_sql(f"CREATE ROLE stashd_acceptance LOGIN PASSWORD '{password}'")
        assert start.returncode == 0, start.stderr
        create = admin_sql("CREATE DATABASE stashd_acceptance OWNER stashd_acceptance")
        assert create.returncode == 0, create.stderr

        def sql(statement):
            return run("psql", "-XqAt", "-v", "ON_ERROR_STOP=1", url, "-c", statement).stdout.strip()

        assert sql("SHOW server_version_num") == SERVER_VERSIONS[version]
        assert sql("SELECT rolsuper FROM pg_roles WHERE rolname=current_user") == "f"
        if lifecycle is not None:
            lifecycle["container"] = name
        if resources is not None:
            pid = run("podman", "inspect", "--format", "{{.State.Pid}}", name).stdout.strip()
            group = Path(f"/proc/{pid}/cgroup").read_text().strip().removeprefix("0::/")
            cgroup = Path("/sys/fs/cgroup") / group
            # The Podman container has its own cgroup, separate from CLI workers.
            assert group and (cgroup / "cpu.stat").is_file(), group
            cpu_start = cgroup_cpu(cgroup)
        yield url, sql
        if resources is not None:
            resources.update(cpu_seconds=(cgroup_cpu(cgroup) - cpu_start) / 1_000_000,
                             container_peak_memory_bytes=int((cgroup / "memory.peak").read_text()))
    finally:
        run("podman", "stop", "--time", "2", name, timeout=12)


def cgroup_cpu(cgroup):
    return int(dict(line.split() for line in (cgroup / "cpu.stat").read_text().splitlines())["usage_usec"])


def application(root, url=None):
    env = {
        "PATH": os.environ["PATH"],
        "HOME": os.environ["HOME"],
        "APP_ENV": "testing",
        "APP_KEY": secrets.token_hex(32),
        "VAULT_ROOT": str(root),
    }
    if url:
        env.update(DB_CONNECTION="postgres", DATABASE_URL=url)
    return env


def cli(env, *args, check=True):
    return run(str(BIN), *args, env=env, check=check)


def reply(env, *args):
    return json.loads(cli(env, *args).stdout)


def extract_reference(archive, root, stage="lost-ack"):
    assert hashlib.sha256(archive.read_bytes()).hexdigest() == PHP_EVIDENCE
    prefix = f"fresh-physical-evidence/stages/{stage}/"
    with tarfile.open(archive) as tar:
        tar.extractall(
            root,
            members=(entry for entry in tar if entry.name.startswith(prefix)),
            filter="data",
        )
    return root / prefix


def snapshot(root):
    return {
        str(path.relative_to(root)): hashlib.sha512(path.read_bytes()).hexdigest()
        for path in root.rglob("*") if path.is_file()
    }


def vault_contract(workspace, root):
    empty = workspace / "empty"
    empty.mkdir()
    env = application(empty)
    assert cli(env, "vault:identity", check=False).returncode != 0
    assert not tuple(empty.iterdir())
    identity = reply(env, "vault:init")
    assert identity == reply(env, "vault:identity")
    assert set(p.name for p in empty.iterdir()) == {"0=ocfl_1.1", "identity.json", "ocfl_layout.json"}
    before = snapshot(empty)
    assert cli(env, "vault:init", check=False).returncode != 0
    assert snapshot(empty) == before
    other = workspace / "other"
    other.mkdir()
    (other / "source.txt").write_text("unrelated")
    assert cli(application(other), "vault:init", check=False).returncode != 0
    assert list(other.iterdir()) == [other / "source.txt"]
    (other / "source.txt").unlink()
    assert identity["identifier"] != reply(application(other), "vault:init")["identifier"]
    (empty / "identity.json").write_text(json.dumps({**identity, "version": "1"}))
    assert cli(env, "vault:identity", check=False).returncode != 0

    env = application(root)
    before = snapshot(root)
    assert reply(env, "vault:identity") == json.loads((root / "identity.json").read_bytes())
    objects = {}
    for inventory_path in root.glob("*/*/*/inventory.json"):
        inventory = json.loads(inventory_path.read_bytes())
        objects[inventory["id"]] = inventory_path.parent
        inspection = reply(env, "vault:inspect-object", inventory["id"])
        assert inspection == {
            "object_id": inventory["id"],
            "head": inventory["head"],
            "versions": list(inventory["versions"]),
            "issues": [],
        }, inspection
    asset, asset_root = next(
        (object_id, path) for object_id, path in objects.items()
        if object_id.startswith("urn:stashd:asset:") and (path / "v2").is_dir()
    )
    old = (asset_root / "v1" / "content" / "data.bin").read_bytes()
    new = (asset_root / "v2" / "content" / "data.bin").read_bytes()
    assert old != new
    export = workspace / "export.bin"
    cli(env, "vault:export-object-file", asset, "v1", "data.bin", str(export))
    assert export.read_bytes() == old
    assert cli(env, "vault:export-object-file", asset, "v2", "data.bin", str(export), check=False).returncode != 0
    assert export.read_bytes() == old
    assert snapshot(root) == before

    # Copy only within the disposable fixture. Reproduce a physical root
    # inventory publication whose sidecar rename never took place.
    interrupted_root = workspace / "interrupted"
    shutil.copytree(root, interrupted_root)
    interrupted_asset = interrupted_root / asset_root.relative_to(root)
    shutil.copyfile(interrupted_asset / "v1/inventory.json.sha512", interrupted_asset / "inventory.json.sha512")
    before = snapshot(interrupted_root)
    env = application(interrupted_root)
    result = reply(env, "vault:inspect-object", asset)
    assert result["head"] == "v1" and result["versions"] == ["v1"]
    assert len(result["issues"]) == 2
    refused = workspace / "unacknowledged"
    assert cli(env, "vault:export-object-file", asset, "v2", "data.bin", str(refused), check=False).returncode != 0
    assert not refused.exists() and snapshot(interrupted_root) == before

    damaged = workspace / "damaged"
    shutil.copytree(root, damaged)
    damaged_asset = damaged / asset_root.relative_to(root)
    (damaged_asset / "v2/content/data.bin").write_bytes(b"corrupt")
    before = snapshot(damaged)
    env = application(damaged)
    result = cli(env, "vault:inspect-object", asset, check=False)
    assert result.returncode != 0 and "checksum mismatch" in result.stderr + result.stdout
    earlier = workspace / "earlier"
    cli(env, "vault:export-object-file", asset, "v1", "data.bin", str(earlier))
    assert earlier.read_bytes() == old and snapshot(damaged) == before
    print("Vault identity, physical PHP fixture, acknowledgement boundary and fixity control: passed", flush=True)
    return list(objects)


@contextmanager
def child(env, *args, stdout=subprocess.PIPE, stderr=subprocess.PIPE):
    with subprocess.Popen(
        [str(BIN), *args], env=env, cwd=PROJECT, text=True,
        stdout=stdout, stderr=stderr,
    ) as process:
        try:
            yield process
        finally:
            if process.poll() is None:
                process.kill()
            process.communicate(timeout=5)


def operations_contract(root, objects, url, sql):
    env = application(root, url)
    cli(env, "migrate", "--force")
    cli(env, "migrate", "--force")
    first, second, third = objects
    admit = "vault:request-inspection"

    def request(object_id, *args):
        return reply(env, admit, object_id, *args)["assignment_id"]

    # Reject the row which makes an Assignment executable after its insert.
    sql("""
        CREATE FUNCTION reject_demand() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN RAISE EXCEPTION 'admission delivery rejected'; END $$;
        CREATE TRIGGER reject_demand BEFORE INSERT ON demands FOR EACH ROW
        EXECUTE FUNCTION reject_demand();
    """)
    failed = cli(env, admit, first, check=False)
    assert failed.returncode != 0 and "admission delivery rejected" in failed.stdout + failed.stderr
    assert sql("SELECT (SELECT count(*) FROM assignments) || '/' || (SELECT count(*) FROM demands)") == "0/0"
    sql("DROP TRIGGER reject_demand ON demands")

    sql("""
        CREATE FUNCTION pause_for_kill() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN PERFORM pg_sleep(60); RETURN NEW; END $$;
        CREATE CONSTRAINT TRIGGER pause_admission AFTER INSERT ON demands DEFERRABLE INITIALLY DEFERRED
        FOR EACH ROW EXECUTE FUNCTION pause_for_kill();
    """)
    with child(env, admit, first) as process:
        backend = await_state(lambda: sql(
            "SELECT pid FROM pg_stat_activity WHERE wait_event = 'PgSleep' AND query = 'COMMIT'"
        ))
        assert process.poll() is None
        assert sql("SELECT count(*) FROM assignments") == "0"
        process.kill()
        assert process.wait(timeout=5) == -9
        assert sql(f"SELECT pg_cancel_backend({int(backend)})") == "t"
        await_state(lambda: sql(f"SELECT NOT EXISTS(SELECT 1 FROM pg_stat_activity WHERE pid={int(backend)})") == "t")
    sql("DROP TRIGGER pause_admission ON demands")
    assert sql("SELECT count(*) FROM assignments") == sql("SELECT count(*) FROM demands") == "0"

    older = request(first)
    routine = request(second)
    with subprocess.Popen(
        ["psql", "-XqAt", "-v", "ON_ERROR_STOP=1", url], text=True,
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, cwd=PROJECT,
    ) as blocker:
        try:
            blocker.stdin.write("BEGIN; LOCK TABLE assignments IN SHARE MODE; SELECT 'locked';\n")
            blocker.stdin.flush()
            assert blocker.stdout.readline().strip() == "locked"
            with ThreadPoolExecutor(max_workers=8) as pool:
                requests = [pool.submit(request, second, "--interactive") for _ in range(8)]
                try:
                    await_state(lambda: sql(
                        """SELECT count(*) FROM pg_stat_activity
                           WHERE wait_event_type='Lock' AND query ~* '^insert into "?assignments"?[ (]'"""
                    ) == "8")
                finally:
                    blocker.stdin.write("COMMIT;\n")
                    blocker.stdin.flush()
                ids = {invocation.result() for invocation in requests}
        finally:
            blocker.stdin.close()
            blocker.wait(timeout=5)
    assert len(ids) == 1
    promoted = ids.pop()
    assert request(second) == promoted == routine
    assert sql("SELECT count(*) FROM demands") == "2"
    assert reply(env, "operations:work")["assignment_id"] == promoted
    state = reply(env, "operations:status", promoted)
    assert state["state"] == "completed" and state["demands"][0]["attempts"] == 1
    assert state["demands"][0]["result"]["object_id"] == second
    assert reply(env, "operations:work")["assignment_id"] == older
    assert cli(env, "operations:work").stdout.strip() == ""
    assert sql("SELECT count(*) FROM attempts") == "2"
    assert request(second) != promoted
    assert reply(env, "operations:work")["assignment_id"] != promoted

    # Process loss before publication leaves the real Attempt to be recovered.
    recover = request(third)
    independent = request(first)
    sql(f"""
        CREATE TRIGGER pause_publication BEFORE UPDATE OF result ON demands FOR EACH ROW
        WHEN (NEW.input->>'object' = '{third}') EXECUTE FUNCTION pause_for_kill();
    """)
    with child(env, "operations:work") as worker:
        backend = await_state(lambda: sql(
            """SELECT pid FROM pg_stat_activity WHERE wait_event = 'PgSleep'
               AND query ~* '^update "?demands"? set "?finished_at"?'"""
        ))
        assert reply(env, "operations:status", recover)["state"] == "running"
        assert reply(env, "operations:work")["assignment_id"] == independent
        assert cli(env, "operations:work").stdout.strip() == ""
        assert worker.poll() is None
        worker.kill()
        assert worker.wait(timeout=5) == -9
        assert sql(f"SELECT pg_cancel_backend({int(backend)})") == "t"
    sql("DROP TRIGGER pause_publication ON demands")
    assert sql(f"""
        SELECT count(*) FROM demands WHERE assignment_id='{recover}' AND result IS NULL
    """) == "1"
    # Advance only the retained claim to make the deterministic test immediate.
    sql(f"""
        UPDATE attempts SET lease_until=clock_timestamp() - interval '1 second'
        WHERE demand_id IN (SELECT id FROM demands WHERE assignment_id='{recover}')
    """)
    assert reply(env, "operations:work")["assignment_id"] == recover
    assert sql(f"""
        SELECT string_agg(outcome, ',' ORDER BY t.started_at)
        FROM attempts t JOIN demands d ON d.id=t.demand_id WHERE d.assignment_id='{recover}'
    """) == "interrupted,succeeded"
    assert cli(env, "operations:work").stdout.strip() == ""

    no_ack = request(third)
    # Fill stdout so the worker can commit but cannot return its CLI receipt.
    # Observe the effect through PostgreSQL before killing the reporting process.
    read, write = os.pipe()
    try:
        capacity = fcntl.fcntl(write, fcntl.F_GETPIPE_SZ)
        assert os.write(write, bytes(capacity)) == capacity
        with child(env, "operations:work", stdout=write) as worker:
            await_state(lambda: sql(f"""
                SELECT count(*) FROM demands WHERE assignment_id='{no_ack}' AND result IS NOT NULL
            """) == "1")
            assert worker.poll() is None
            worker.kill()
            assert worker.wait(timeout=5) == -9
    finally:
        os.close(read)
        os.close(write)
    assert cli(env, "operations:work").stdout.strip() == ""
    assert reply(env, "operations:status", no_ack)["demands"][0]["attempts"] == 1

    stale = request(third)
    sql("""
        CREATE FUNCTION short_lease() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN NEW.lease_until = clock_timestamp() + interval '1 second'; RETURN NEW; END $$;
        CREATE TRIGGER short_lease BEFORE INSERT ON attempts FOR EACH ROW
        EXECUTE FUNCTION short_lease();
        CREATE FUNCTION expire_during_publication() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN PERFORM pg_sleep(1.1); RETURN NEW; END $$;
        CREATE TRIGGER expire_publication BEFORE UPDATE OF result ON demands FOR EACH ROW
        EXECUTE FUNCTION expire_during_publication();
    """)
    denied = cli(env, "operations:work", check=False)
    assert denied.returncode != 0 and "lost publication authority before closing" in denied.stderr + denied.stdout
    assert sql(f"""
        SELECT count(*) FROM demands WHERE assignment_id='{stale}' AND result IS NULL
    """) == "1"
    sql("DROP TRIGGER short_lease ON attempts; DROP TRIGGER expire_publication ON demands")
    assert reply(env, "operations:work")["assignment_id"] == stale
    assert reply(env, "operations:status", stale)["demands"][0]["attempts"] == 2
    print("PostgreSQL admission, priority, concurrent workers, crash recovery, lost receipt and stale publication: passed", flush=True)

    # Start a genuinely idle watcher; signal it during a real publication.
    # Allow that publication to finish but leave a second Assignment queued.
    sql(f"""
        CREATE FUNCTION hold_for_drain() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN PERFORM pg_advisory_xact_lock(48807); RETURN NEW; END $$;
        CREATE TRIGGER hold_for_drain BEFORE UPDATE OF result ON demands FOR EACH ROW
        WHEN (NEW.input->>'object' = '{third}') EXECUTE FUNCTION hold_for_drain();
    """)
    with subprocess.Popen(
        ["psql", "-XqAt", "-v", "ON_ERROR_STOP=1", url], text=True,
        stdin=subprocess.PIPE, stdout=subprocess.PIPE,
    ) as barrier:
        barrier.stdin.write("BEGIN; SELECT pg_advisory_xact_lock(48807); SELECT 'locked';\n")
        barrier.stdin.flush()
        assert barrier.stdout.readline().strip() == ""
        assert barrier.stdout.readline().strip() == "locked"
        with child(env, "operations:work", "--watch") as watcher:
            await_state(lambda: sql(
                "SELECT count(*) FROM pg_stat_activity WHERE pid<>pg_backend_pid() AND state='idle' AND query='COMMIT'"
            ) != "0")
            draining = request(third)
            await_state(lambda: sql("""
                SELECT count(*) FROM pg_stat_activity WHERE wait_event='advisory'
                 AND query ~* '^update "?demands"? set "?finished_at"?'
            """) == "1")
            waiting = request(first)
            watcher.send_signal(signal.SIGTERM)
            try:
                # The live process cannot have exited on SIGTERM while its
                # already-claimed publication remains blocked.
                assert watcher.poll() is None
                assert sql(f"SELECT count(*) FROM demands WHERE assignment_id='{draining}' AND result IS NULL") == "1"
            finally:
                barrier.stdin.write("COMMIT;\n")
                barrier.stdin.flush()
            output, error = watcher.communicate(timeout=5)
            assert watcher.returncode == 0, error
            assert json.loads(output)["assignment_id"] == draining
        barrier.stdin.close()
        assert barrier.wait(timeout=5) == 0
    assert sql(f"SELECT result->>'object_id' FROM demands WHERE assignment_id='{draining}'") == third
    assert sql(f"""
        SELECT count(*) FROM attempts t JOIN demands d ON t.demand_id=d.id
        WHERE d.assignment_id='{waiting}'
    """) == "0"
    assert reply(env, "operations:work")["assignment_id"] == waiting
    print("Idle watch admission and graceful SIGTERM drain leave later Work unclaimed: passed", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("php_evidence", type=Path, help="Pinned PHP fresh-physical-evidence.tar.gz")
    args = parser.parse_args()
    local = PROJECT / ".local"
    local.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="acceptance-", dir=local) as folder:
        workspace = Path(folder)
        vault = extract_reference(args.php_evidence, workspace)
        objects = vault_contract(workspace, vault)
        with database() as (url, sql):
            operations_contract(vault, objects, url, sql)


if __name__ == "__main__":
    main()
