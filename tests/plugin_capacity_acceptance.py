"""Observe actual kernel plugin limits and shared admission from separate Core processes."""

import hashlib
import json
from pathlib import Path
import shutil
import tempfile

from acceptance import PROJECT, application, await_state, child, cli, database, reply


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


if __name__ == "__main__":
    deployment = configure_cgroup()
    with tempfile.TemporaryDirectory(prefix="plugin-capacity-", dir=PROJECT / ".local") as folder:
        with database() as (url, sql):
            proof(Path(folder), deployment, url, sql)
