"""Observe actual kernel plugin limits and shared admission from separate Core processes."""

import argparse
from contextlib import ExitStack
import hashlib
import json
from pathlib import Path
import re
import shutil
import signal
import tempfile
import time

import acceptance
from acceptance import PROJECT, application, await_state, child, cli, database, reply
from custody_acceptance import Vault


def configure_cgroup():
    relative = Path("/proc/self/cgroup").read_text().split("0::", 1)[1].strip()
    controller = Path("/sys/fs/cgroup") / relative.lstrip("/")
    parent = controller.parent
    assert controller.name == "supervisor" and parent.name.startswith("stashd-capacity-"), (
        "Run this in a new delegated stashd-capacity-* systemd service"
    )
    assert not (parent / "cgroup.procs").read_text().strip()
    (parent / "cgroup.subtree_control").write_text("+cpu +memory +pids\n")
    deployment = parent / "plugins"
    deployment.mkdir()
    (deployment / "cgroup.subtree_control").write_text("+cpu +memory +pids\n")
    return deployment


def group_limits(group, tasks, memory, cpu):
    (group / "pids.max").write_text(f"{tasks}\n")
    (group / "memory.max").write_text(f"{memory}\n")
    (group / "cpu.max").write_text(f"{cpu} 100000\n")


def package(workspace, plugin, env):
    folder = workspace / plugin
    folder.mkdir()
    executable = folder / "entry.php"
    shutil.copyfile(PROJECT / "tests/fixtures/discovery_peer.php", executable)
    executable.chmod(0o700)
    (folder / "stashd-plugin.json").write_text(json.dumps({
        "id": plugin, "version": "1", "contract": "stashd:plugin@0.19.0",
        "components": {"input": {"artifact": executable.name, "world": "input-world"}},
    }))
    return reply(env, "plugin:install", str(folder))["revision"]


def proof(workspace, deployment, url, sql):
    group_limits(deployment, 8, 320 * 1024**2, 100000)
    store = workspace / "store"
    store.mkdir(mode=0o700)
    env = {**application(workspace / "unused-vault", url), "STASHD_PLUGIN_ROOT": str(store),
           "STASHD_PLUGIN_CGROUP": str(deployment)}
    cli(env, "migrate", "--force")
    sources = {}
    keys = ("capacity-first", "capacity-second")
    for plugin, scenario in zip(keys, ("capacity-live", "distinct-work")):
        pin = package(workspace, plugin, env)
        path = deployment / hashlib.sha256(plugin.encode()).hexdigest()
        command = ["input:external", plugin, pin, "input", "can-resolve", scenario]
        absent = cli(env, *command, check=False)
        assert absent.returncode != 0 and "No cgroup was provisioned" in absent.stdout + absent.stderr
        path.mkdir()
        group_limits(path, 6, 192 * 1024**2, 100000)
        configured = reply(env, "input:create-external", plugin, pin, "input", scenario)
        sources[plugin] = (configured["id"], path, command)

    left, limited, same_probe = sources[keys[0]]
    right, other, other_probe = sources[keys[1]]
    active = reply(env, "input:discover", left)
    with child(env, "operations:work") as worker:
        await_state(lambda: int((limited / "pids.current").read_text()) == 6)
        await_state(lambda: int((limited / "pids.events").read_text().split()[1]) > 0)
        pids = (limited / "cgroup.procs").read_text().split()
        assert len(pids) == 6 and int((deployment / "pids.current").read_text()) == 6
        assert all(str(limited).removeprefix("/sys/fs/cgroup") in Path(f"/proc/{pid}/cgroup").read_text() for pid in pids)
        for command in (same_probe, other_probe):
            refused = cli(env, *command, check=False)
            assert refused.returncode != 0 and "Waiting for plugin capacity" in refused.stderr + refused.stdout

        waiting = reply(env, "input:discover", right)
        waiting_id = waiting["assignment_id"]
        assert reply(env, "operations:work")["assignment_id"] == waiting_id
        assert (other / "pids.current").read_text().strip() == "0"
        assert sql(f"""
            SELECT t.outcome || '/' || d.retry_failures FROM attempts t JOIN demands d ON d.id=t.demand_id
            WHERE d.assignment_id='{waiting_id}'
        """) == "deferred/0"
        cli(env, "operations:cancel", active["assignment_id"])
        _, error = worker.communicate(timeout=5)
        assert worker.returncode == 0, error
        assert all(not Path(f"/proc/{pid}").exists() for pid in pids)
        assert (deployment / "pids.current").read_text().strip() == "0"
        sql(f"UPDATE demands SET available_at=clock_timestamp() WHERE assignment_id='{waiting_id}'")
        assert reply(env, "operations:work")["assignment_id"] == waiting_id
        assert sql(f"""
            SELECT coverage->>'kind' FROM discovery_runs WHERE id='{waiting["run_id"]}'
        """) == "exhaustive"
        assert sql(f"""
            SELECT string_agg(t.outcome,',' ORDER BY t.id) FROM attempts t JOIN demands d ON d.id=t.demand_id
            WHERE d.assignment_id='{waiting_id}'
        """) == "deferred,succeeded"
    print("Real cgroup membership, kernel fork rejection and deployment-wide admission/release: passed", flush=True)

    # A separately supervised plugin's descendants survive this worker's death.
    group_limits(deployment, 12, 512 * 1024**2, 100000)
    lock = workspace / "host.lock"
    lock.write_text(f"{deployment}\n")
    env["STASHD_OPERATIONS_LOCK"] = str(lock)
    Path(env["VAULT_ROOT"]).mkdir()
    cli(env, "vault:init")
    left_again = reply(env, "input:discover", left)["assignment_id"]
    with child(env, "operations:work", "--adaptive", "--watch") as owner:
        def plugin_started():
            if owner.poll() is not None:
                raise AssertionError(owner.communicate())
            return int((limited / "pids.current").read_text()) == 6
        await_state(plugin_started)
        denied = cli(env, "operations:work", "--concurrency", "2", check=False)
        assert denied.returncode and "already owned" in denied.stderr
        blocked_probe = cli(env, *other_probe, check=False)
        assert blocked_probe.returncode and "already owned" in blocked_probe.stderr
        # Model a legacy launcher outside the shared-lock deployment, with a
        # process already visible in the same delegated plugin cgroup.
        unmanaged = {key: value for key, value in env.items() if key != "STASHD_OPERATIONS_LOCK"}
        with child(unmanaged, *other_probe[:-1], "capacity-survivor") as survivor:
            try:
                def descendants():
                    pids = (other / "cgroup.procs").read_text().split()
                    if len(pids) >= 4:
                        return pids
                survivors = await_state(descendants)
                owner.kill()
                assert owner.wait(timeout=5) == -signal.SIGKILL
                await_state(lambda: (limited / "cgroup.procs").read_text().strip() == "")
                sql(f"""
                    UPDATE attempts SET lease_until=clock_timestamp()-interval '1 second'
                    WHERE ended_at IS NULL AND demand_id IN (
                        SELECT id FROM demands WHERE assignment_id='{left_again}'
                    )
                """)
                refused = cli(env, "operations:work", "--adaptive", check=False)
                assert refused.returncode and "physical plugin capacity" in refused.stderr
                without_deployment = {key: value for key, value in env.items() if key != "STASHD_PLUGIN_CGROUP"}
                wrong = cli(without_deployment, "operations:work", "--adaptive", check=False)
                assert wrong.returncode and "must name the configured plugin cgroup" in wrong.stderr
                assert survivor.poll() is None
                assert set(survivors) <= set((other / "cgroup.procs").read_text().split())
                assert sql(f"""
                    SELECT count(*) FROM attempts t JOIN demands d ON d.id=t.demand_id
                    WHERE d.assignment_id='{left_again}'
                """) == "1"
            finally:
                survivor.send_signal(signal.SIGTERM)
                survivor.communicate(timeout=5)
    await_state(lambda: (deployment / "cgroup.events").read_text().startswith("populated 0"))
    with child(env, "operations:work", "--adaptive", "--watch") as replacement:
        def resumed():
            if replacement.poll() is not None:
                raise AssertionError(replacement.communicate())
            return int((limited / "pids.current").read_text()) == 6
        await_state(resumed)
        cli(env, "operations:cancel", left_again)
        await_state(lambda: reply(env, "operations:status", left_again)["state"] == "cancelled")
        replacement.send_signal(signal.SIGTERM)
        _, error = replacement.communicate(timeout=5)
        assert replacement.returncode == 0, error
    assert sql(f"""
        SELECT string_agg(t.outcome,',' ORDER BY t.id) FROM attempts t JOIN demands d ON d.id=t.demand_id
        WHERE d.assignment_id='{left_again}'
    """) == "interrupted,cancelled"
    assert (deployment / "cgroup.events").read_text().startswith("populated 0")
    print("Supervisor death: live plugin descendants blocked restart after lease expiry; replacement ran and cancelled after cgroup drain", flush=True)


def paced(workspace, deployment, url, sql, mode):
    group_limits(deployment, 32, 512 * 1024**2, 200000)
    vault = Vault(workspace / "vault", acceptance.BIN, url)
    store = workspace / "store"
    store.mkdir(mode=0o700)
    lock = workspace / "host.lock"
    lock.write_text(f"{deployment}\n")
    env = {**vault.env, "STASHD_PLUGIN_CGROUP": str(deployment), "STASHD_PLUGIN_ROOT": str(store),
           "STASHD_OPERATIONS_LOCK": str(lock), "TOKIO_WORKER_THREADS": "2", "LOG_LEVEL": "info"}
    cli(env, "migrate", "--force")
    runs = []
    for index in range(8):
        plugin = f"paced-{index}"
        pin = package(workspace, plugin, env)
        group = deployment / hashlib.sha256(plugin.encode()).hexdigest()
        group.mkdir()
        group_limits(group, 6, 64 * 1024**2, 100000)
        input_id = reply(env, "input:create-external", plugin, pin, "input", "acq-paced")["id"]
        runs.append(reply(env, "input:discover", input_id)["run_id"])
    cli(env, "operations:work", "--once")
    command = ["operations:work", "--watch"] + {
        "process": [], "tokio": ["--concurrency", "2"], "adaptive": ["--adaptive"],
    }[mode]
    with vault.authority(), ExitStack() as stack:
        for run in runs:
            reply(env, "input:acquire", run)
        workers = [stack.enter_context(child(env, *command)) for _ in range(2 if mode == "process" else 1)]
        deadline = time.monotonic() + 115
        while sql("""
            SELECT count(*) FROM assignments
            WHERE job_type='acquisition.external.v1' AND ended_at IS NOT NULL
        """) != "8":
            assert time.monotonic() < deadline and all(worker.poll() is None for worker in workers)
            time.sleep(0.2)
        for worker in workers:
            worker.send_signal(signal.SIGTERM)
        logs = []
        for worker in workers:
            _, error = worker.communicate(timeout=8)
            assert worker.returncode == 0, error
            logs.append(error)
    overlap, seconds = sql("""
        WITH work AS (
            SELECT t.started_at, t.ended_at FROM attempts t JOIN demands d ON d.id=t.demand_id
            JOIN assignments a ON a.id=d.assignment_id
            WHERE t.outcome='succeeded' AND a.job_type='acquisition.external.v1'
        )
        SELECT count(*) FILTER (WHERE started_at < (SELECT min(ended_at) FROM work)),
               extract(epoch FROM max(ended_at)-min(started_at))
        FROM work HAVING count(*)=8
    """).split("|")
    adjustments = re.findall(r"Operations capacity adjusted target_concurrency=(\d+).*?reason=(\w+)", "\n".join(logs))
    assert int(overlap) >= 2, (overlap, seconds, logs)
    if mode == "adaptive":
        assert ("2", "AcquisitionProgressTrial") in adjustments, logs
    print(json.dumps({"mode": mode, "completed": 8, "started_before_first_completion": int(overlap),
                      "seconds": float(seconds), "adjustments": adjustments}), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--paced", choices=("process", "tokio", "adaptive"))
    parser.add_argument("--binary", type=Path)
    args = parser.parse_args()
    if args.binary:
        acceptance.BIN = args.binary.resolve(strict=True)
    deployment = configure_cgroup()
    local = PROJECT / ".local"
    local.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="plugin-capacity-", dir=local.resolve()) as folder:
        with database() as (url, sql):
            if args.paced:
                paced(Path(folder), deployment, url, sql, args.paced)
            else:
                proof(Path(folder), deployment, url, sql)
