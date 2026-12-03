"""Run the public v0.20 RPC peer through real discovery, Operations and custody."""

import argparse
import hashlib
import json
from pathlib import Path
import re
import shutil
import signal
import subprocess
import tempfile
import time

import acceptance
from acceptance import PROJECT, await_state, child, cli, database, reply, run as command
from custody_acceptance import Vault, reap, sha512, stopped
from discovery_acceptance import pages
from filesystem_custody_cutover import decisions
from plugin_capacity_acceptance import configure_cgroup, group_limits
from publication_acceptance import object_path, php, physical


EXPECTED = {
    "primary": b"Field notebook: river survey\n",
    "metadata": b'{"location":"river","survey":12}\n',
    "index": b"page,topic\n1,river\n",
}


def setup(workspace, url, binary, deployment):
    vault = Vault(workspace / "vault", binary, url)
    store = workspace / "store"
    store.mkdir(mode=0o700)
    vault.env.update(STASHD_PLUGIN_ROOT=str(store),
                     STASHD_OPERATIONS_LOCK=str(workspace / "worker.lock"),
                     STASHD_PLUGIN_CGROUP=str(deployment),
                     STASHD_CUSTODY_MAX_SCOPES="8192", STASHD_CUSTODY_MAX_ENTRIES="8192")
    (workspace / "worker.lock").write_text(f"{deployment}\n")
    cli(vault.env, "migrate", "--force")
    package = workspace / "package"
    package.mkdir()
    program = package / "input.py"
    shutil.copyfile(PROJECT / "tests/fixtures/progressive_input.py", program)
    program.chmod(0o700)
    (package / "stashd-plugin.json").write_text(json.dumps({
        "id": "notebook-input", "version": "1.0.0", "contract": "stashd:plugin@0.20.0",
        "components": {"input": {"world": "input-world", "artifact": "input.py"}},
    }))
    revision = reply(vault.env, "plugin:install", str(package))["revision"]
    return vault, revision


def independently_verify(vault, result, reference):
    pin = result["item"]
    item_id = pin["object_id"]
    document = json.loads((object_path(vault.root, item_id) / pin["version"] / "content/item.json").read_bytes())
    physical(vault.root, item_id, pin["version"])
    marker = document["metadata"]["stashd.custody.capture"]
    assert marker["terminal"]["outcome"] == "complete"
    if reference:
        assert php(reference, vault.root, "item:inspect", item_id, pin["version"])["metadata"]["stashd.custody.capture"] == marker
    pins = {asset["object_id"]: asset for asset in document["pins"]}
    files = {}
    for asset_id, asset in pins.items():
        inventory = physical(vault.root, asset_id, asset["version"])
        files[asset_id] = {
            name: object_path(vault.root, asset_id) / inventory["manifest"][digest][0]
            for digest, names in inventory["versions"][asset["version"]]["state"].items()
            for name in names
        }
        if reference:
            php(reference, vault.root, "asset:inspect", asset_id, asset["version"])
    for component in marker["components"]:
        name = component["key"]["component"]
        assert files[component["asset_id"]][component["file"]].read_bytes() == EXPECTED[name]
        assert component["sha512"] == sha512(EXPECTED[name])
    return len(marker["components"])


def profile(pid):
    return next(int(line.split()[1]) for line in Path(f"/proc/{pid}/status").read_text().splitlines()
                if line.startswith("VmHWM:"))


def trial(vault, sql, revision, mode, count, reference):
    env = vault.env
    started = time.monotonic()
    source = f"fixture:v020:{mode}/batch-{mode}/{count}"
    configured = reply(env, "input:create-external", "notebook-input", revision, "input", source,
                       "--producer-namespace", "notebook-demo-editions")
    run = reply(env, "input:discover", configured["id"])["run_id"]
    worker_log = vault.root.parent / "worker.log"
    with (vault.authority() as authority, worker_log.open("w") as errors,
          child({**env, "LOG_LEVEL": "debug", "LOG_CHANNEL": "stderr"},
                "operations:work", "--watch", "--adaptive",
                stdout=subprocess.DEVNULL, stderr=errors) as supervisor):
        await_state(lambda: sql("SELECT pid FROM workers WHERE stopped_at IS NULL") == str(supervisor.pid))
        await_state(lambda: len(pages(env, "input:discoveries", run)) == count)
        await_state(lambda: reply(env, "input:admission", run)["status"] != "discovering")
        reply(env, "input:acquire", run)
        terminal = "failed" if mode == "incompatible" else "complete"
        control = []
        interactive = None
        interactive_seconds = None

        def cleared():
            nonlocal interactive, interactive_seconds
            sampled = time.monotonic()
            status = reply(env, "input:admission", run)
            control.append(time.monotonic() - sampled)
            if status["settled"] and interactive is None:
                first = next(row["result"]["item"]["object_id"] for row in pages(env, "input:acquisitions", run)
                             if row["result"] is not None)
                submitted = time.monotonic()
                inspection = reply(env, "vault:request-inspection", first, "--interactive")["assignment_id"]
                interactive = (inspection, submitted)
            if interactive and interactive_seconds is None:
                if reply(env, "operations:status", interactive[0])["state"] == "completed":
                    interactive_seconds = time.monotonic() - interactive[1]
            assert supervisor.poll() is None, worker_log.read_text()[-6000:]
            if terminal == "complete":
                assert status["failed"] == 0, pages(env, "input:acquisitions", run)
                if status["admitted"] < count and status["outstanding"] < 60:
                    reply(env, "input:acquire", run)
            return status["status"] == terminal

        try:
            await_state(cleared, 35 if count <= 2 else 120)
        except AssertionError as error:
            status = reply(env, "input:admission", run)
            history = sql("SELECT job_type, outcome, count(*) FROM attempts JOIN demands ON demand_id=demands.id "
                          "JOIN assignments ON assignment_id=assignments.id GROUP BY job_type, outcome")
            raise AssertionError((status, history, worker_log.read_text()[-6000:])) from error
        clearance = time.monotonic() - started
        scopes = sql(f"SELECT transaction_id FROM acquisitions WHERE run_id='{run}'").splitlines()
        assert len(scopes) == count
        accepted = settled = resumed = 0
        accepted_bytes = 0
        for scope in scopes:
            events = decisions(vault, scope)
            accepts = [event["accepted"] for event in events if event["kind"] == "accept"]
            keys = [json.dumps(entry["receipt"]["key"], sort_keys=True) for entry in accepts]
            assert len(set(keys)) == len(keys)
            accepted += len(keys)
            accepted_bytes += sum(entry["receipt"]["evidence"]["size"] for entry in accepts)
            settled += sum(event["kind"] == "settle-acquisition" for event in events)
            resumed += sum(event["kind"] == "confirm-resume" for event in events)
            if mode in ("interrupt", "incompatible"):
                # The fixture rejects any Resume that does not expose the
                # existing receipt; no second primary writer is opened.
                assert [entry["receipt"]["key"]["component"] for entry in accepts].count("primary") == 1
        results = [row["result"] for row in pages(env, "input:acquisitions", run) if row["result"] is not None]
        if interactive and interactive_seconds is None:
            inspection, submitted = interactive
            await_state(lambda: reply(env, "operations:status", inspection)["state"] == "completed")
            interactive_seconds = time.monotonic() - submitted
        def idled():
            adjustments = re.findall(r"Operations capacity adjusted target_concurrency=(\d+)", worker_log.read_text())
            return adjustments and adjustments[-1] == "0" and sql("SELECT count(*) FROM attempts WHERE ended_at IS NULL") == "0"

        await_state(idled)
        idle = time.monotonic() - started
        peak = {"worker": profile(supervisor.pid), "custody": profile(authority.pid)}
        supervisor.send_signal(signal.SIGTERM)
        supervisor.communicate(timeout=15)
        assert supervisor.returncode == 0, worker_log.read_text()[-6000:]
    log = worker_log.read_text()
    received = sum(map(int, re.findall(r"Progressive acquisition progress progress=BytesReceived increase=(\d+)", log)))
    assert received == accepted_bytes, (received, accepted_bytes)
    published = sum(independently_verify(vault, result, reference) for result in results)
    if mode == "incompatible":
        assert (accepted, settled, resumed, published) == (count, 0, count, 0)
    else:
        assert settled == len(results) == count
        assert published == accepted == count * 2 + (count + 1) // 2
        assert resumed == (count if mode == "interrupt" else 0)
    return {
        "mode": mode, "requested_items": count, "preserved_items": len(results),
        "accepted_components": accepted, "published_components": published,
        "confirmed_resumes": resumed, "received_bytes": received, "accepted_bytes": accepted_bytes,
        "reacquired_bytes": received - accepted_bytes,
        "clearance_seconds": round(clearance, 3), "idle_seconds_from_registration": round(idle, 3),
        "clearance_to_idle_seconds": round(idle - clearance, 3),
        "max_admission_probe_seconds": round(max(control), 3),
        "interactive_observed_upper_bound_seconds": None if interactive_seconds is None else round(interactive_seconds, 3),
        "plugin_cgroup_drain_waits": log.count("Waiting for plugin cgroup to drain after namespace exit"),
        "process_peak_rss_kib": peak,
    }


def lost_worker(vault, sql, revision, postgres):
    env = vault.env
    input_id = reply(env, "input:create-external", "notebook-input", revision, "input",
                     "fixture:v020:plain/fault/1", "--producer-namespace", "notebook-demo-editions")["id"]
    run = reply(env, "input:discover", input_id)["run_id"]
    reply(env, "operations:work")
    assignment = reply(env, "input:acquire", run)["assignment_id"]
    scope = sql(f"SELECT transaction_id FROM acquisitions WHERE assignment_id='{assignment}'")
    def expire():
        sql(f"UPDATE attempts SET lease_until=clock_timestamp() - interval '1 second' "
            f"WHERE demand_id IN (SELECT id FROM demands WHERE assignment_id='{assignment}')")
    group = Path(env["STASHD_PLUGIN_CGROUP"]) / hashlib.sha256(b"notebook-input").hexdigest()
    with vault.authority():
        for boundary in ("acquisition-progressive-grant-active", "acquisition-writer-finished"):
            with vault.process("operations:work", pause=boundary) as worker:
                stopped(worker)
                facts = vault.submit("inspect", scope=scope)
                assert facts["accepted"] == 0
                reap(worker, signal.SIGKILL)
                await_state(lambda: not (group / "cgroup.procs").read_text().strip())
                vault.submit("revoke", scope=scope, grant=facts["live_grant"])
                assert vault.submit("receipt", scope=scope, key={"asset": "notebook", "component": "primary"}) is None
            expire()
        with vault.process("operations:work", pause="acquisition-before-checkpoint-reply") as worker:
            stopped(worker)
            assert (group / "cgroup.procs").read_text().strip()
            facts = vault.submit("inspect", scope=scope)
            assert facts["accepted"] == 1
            receipt = vault.submit("receipt", scope=scope, key={"asset": "notebook", "component": "primary"})
            assert receipt["evidence"]["digest"] == sha512(EXPECTED["primary"])
            command("podman", "pause", postgres)
            try:
                reap(worker, signal.SIGKILL)
                await_state(lambda: not (group / "cgroup.procs").read_text().strip())
                vault.submit("revoke", scope=scope, grant=facts["live_grant"])
                interrupted = vault.submit("publish", scope=scope)
                assert interrupted["status"] == "partial"
                assert vault.submit("publish", scope=scope) == interrupted
            finally:
                command("podman", "unpause", postgres)
        expire()
        with vault.process("operations:work", pause="acquisition-before-projection") as worker:
            stopped(worker)
            assert vault.submit("inspect", scope=scope)["progressive_terminal"]["outcome"] == "complete"
            assert reply(env, "input:admission", run)["settled"] == 0
            reap(worker, signal.SIGKILL)
        cli(env, "input:reconcile-acquisition", assignment)
        row, = pages(env, "input:acquisitions", run)
        assert row["status"] == "preserved"
        published = row["result"]
        assert published["item"]["version"] == "v2"
        assert independently_verify(vault, published, None) == 3
        cli(env, "input:reconcile-acquisition", assignment)
        assert pages(env, "input:acquisitions", run) == [row]
        assert len([event for event in decisions(vault, scope) if event["kind"] == "accept"]) == 3
        assert sql(f"SELECT count(*) FROM attempts JOIN demands ON demand_id=demands.id "
                   f"WHERE assignment_id='{assignment}' AND outcome='succeeded'") == "0"
    print("Lost checkpoint notification, PostgreSQL pause, worker death, archive and projection recovery: passed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("vault_parent", type=Path)
    parser.add_argument("--items", type=int, default=2)
    parser.add_argument("--php-reference", type=Path)
    parser.add_argument("--modes", nargs="+", choices=("plain", "interrupt", "incompatible"),
                        default=["plain", "interrupt", "incompatible"])
    parser.add_argument("--faults", action="store_true")
    args = parser.parse_args()
    acceptance.BIN = args.binary.resolve(strict=True)
    deployment = configure_cgroup()
    group_limits(deployment, 16, 384 * 1024**2, 200000)
    group = deployment / hashlib.sha256(b"notebook-input").hexdigest()
    group.mkdir()
    group_limits(group, 12, 192 * 1024**2, 100000)
    for mode in args.modes:
        count = 1 if mode == "incompatible" else args.items
        with tempfile.TemporaryDirectory(prefix=f"progressive-{mode}-", dir=args.vault_parent) as folder:
            with database() as (url, sql):
                vault, revision = setup(Path(folder), url, acceptance.BIN, deployment)
                print(json.dumps(trial(vault, sql, revision, mode, count, args.php_reference)), flush=True)
    if args.faults:
        with tempfile.TemporaryDirectory(prefix="progressive-faults-", dir=args.vault_parent) as folder:
            lifecycle = {}
            with database(lifecycle=lifecycle) as (url, sql):
                vault, revision = setup(Path(folder), url, acceptance.BIN, deployment)
                lost_worker(vault, sql, revision, lifecycle["container"])


if __name__ == "__main__":
    main()
