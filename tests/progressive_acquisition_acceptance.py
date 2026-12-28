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
from uuid import uuid4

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


def setup(workspace, url, binary, deployment, *, vector_files=None, adapters=(), contract="0.20.0",
          helpers="head,timeout,cat,printf"):
    vault = Vault(workspace / "vault", binary, url)
    store = workspace / "store"
    store.mkdir(mode=0o700)
    vault.env.update(STASHD_PLUGIN_ROOT=str(store),
                     STASHD_OPERATIONS_LOCK=str(workspace / "worker.lock"),
                     STASHD_PLUGIN_CGROUP=str(deployment),
                     STASHD_PLUGIN_HELPERS=helpers,
                     STASHD_CUSTODY_MAX_SCOPES="8192", STASHD_CUSTODY_MAX_ENTRIES="8192")
    (workspace / "worker.lock").write_text(f"{deployment}\n")
    cli(vault.env, "migrate", "--force")
    package = workspace / "package"
    package.mkdir()
    program = package / "input.py"
    shutil.copyfile(PROJECT / "tests/fixtures/progressive_input.py", program)
    program.chmod(0o700)
    for name, data in (vector_files or {}).items():
        (package / name).write_bytes(data)
    for adapter in adapters:
        shutil.copyfile(PROJECT / "tests/fixtures" / adapter, package / adapter)
    (package / "stashd-plugin.json").write_text(json.dumps({
        "id": "notebook-input", "version": "1.0.0", "contract": f"stashd:plugin@{contract}",
        "components": {"input": {"world": "input-world", "artifact": "input.py"}},
    }))
    revision = reply(vault.env, "plugin:install", str(package))["revision"]
    return vault, revision


def independently_verify(vault, result, reference):
    pin = result["item"]
    item_id = pin["object_id"]
    document = json.loads((object_path(vault.root, item_id) / pin["version"] / "content/item.json").read_bytes())
    physical(vault.root, item_id, json.loads((object_path(vault.root, item_id) / "inventory.json").read_bytes())["head"])
    marker = document["metadata"]["stashd.custody.capture"]
    assert marker["terminal"]["outcome"] == "complete"
    if reference:
        assert php(reference, vault.root, "item:inspect", item_id, pin["version"])["metadata"]["stashd.custody.capture"] == marker
    pins = {asset["object_id"]: asset for asset in document["pins"]}
    files = {}
    for asset_id, asset in pins.items():
        head = json.loads((object_path(vault.root, asset_id) / "inventory.json").read_bytes())["head"]
        inventory = physical(vault.root, asset_id, head)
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


def schedule(vault, revision, source):
    id = reply(vault.env, "input:create-external", "notebook-input", revision, "input",
               f"fixture:v020:{source}", "--producer-namespace", "notebook-demo-editions")["id"]
    return reply(vault.env, "input:discover", id)["run_id"]


def scope_for(sql, assignment):
    return sql(f"SELECT transaction_id FROM acquisitions WHERE assignment_id='{assignment}'")


def overlap(vault, revision, sql):
    env = vault.env
    run = schedule(vault, revision, "overlap/batch/1")
    with vault.process("operations:work", pause="external-discovery-before-batch-ack") as worker:
        stopped(worker)
        assert sql(f"SELECT batches FROM discovery_runs WHERE id='{run}'") == "1"
        reap(worker, signal.SIGKILL)
    sql(f"UPDATE attempts SET lease_until=clock_timestamp() - interval '1 second' "
        f"WHERE demand_id IN (SELECT demands.id FROM demands JOIN discovery_runs ON discovery_runs.assignment_id=demands.assignment_id WHERE discovery_runs.id='{run}')")
    with vault.authority(), child(env, "operations:work", "--watch", "--concurrency", "3", stdout=subprocess.DEVNULL) as worker:
        await_state(lambda: sql(f"SELECT batches FROM discovery_runs WHERE id='{run}'") == "1")
        assert sql(f"SELECT coverage IS NULL FROM discovery_runs WHERE id='{run}'") == "t"
        assignment = reply(env, "input:acquire", run)["assignment_id"]
        scope = scope_for(sql, assignment)
        await_state(lambda: (vault.journal / "scopes" / f"{scope}.head.json").exists())
        await_state(lambda: vault.submit("inspect", scope=scope)["accepted"] == 1)
        assert sql(f"SELECT coverage IS NULL FROM discovery_runs WHERE id='{run}'") == "t"
        await_state(lambda: reply(env, "operations:status", assignment)["state"] == "completed")
        assert sql(f"SELECT coverage IS NULL FROM discovery_runs WHERE id='{run}'") == "t"
        seen = decisions(vault, scope)
        assert [entry["observation"]["basis"] for entry in seen if entry["kind"] == "import-discovery" and entry["observation"]] == [
            "overlapping-edition", "overlapping-edition", "overlapping-edition",
        ]
        row, = pages(env, "input:acquisitions", run)
        assert independently_verify(vault, row["result"], None) == 2
        await_state(lambda: sql(f"SELECT batches FROM discovery_runs WHERE id='{run}'") == "4")
        worker.send_signal(signal.SIGTERM)
        worker.communicate(timeout=15)
        assert worker.returncode == 0
    print("Discovery and acquisition overlapped; late expectations imported; invalid batch rolled back and Item sealed before terminal Discovery")


def follow_up(vault, revision, sql):
    env = vault.env

    def start_retry(mode):
        run = schedule(vault, revision, f"retry/{mode}/1")
        reply(env, "operations:work")
        prior = reply(env, "input:acquire", run)["assignment_id"]
        reply(env, "operations:work")
        original, = pages(env, "input:acquisitions", run)
        assert original["status"] == "partial", original
        successor = reply(env, "input:retry-missing", prior)["assignment_id"]
        return run, prior, successor, original

    def retry_stopped_worker(assignment, scope, facts):
        group = Path(env["STASHD_PLUGIN_CGROUP"]) / hashlib.sha256(b"notebook-input").hexdigest()
        await_state(lambda: not (group / "cgroup.procs").read_text().strip())
        vault.submit("revoke", scope=scope, grant=facts["live_grant"])
        sql(f"UPDATE attempts SET lease_until=clock_timestamp() - interval '1 second' "
            f"WHERE demand_id IN (SELECT id FROM demands WHERE assignment_id='{assignment}')")
        reply(env, "operations:work")

    with vault.authority():
        run, prior, successor, original = start_retry("batch")
        original_scope = scope_for(sql, prior)
        assert successor != prior and reply(env, "input:retry-missing", prior)["assignment_id"] == successor
        scope = scope_for(sql, successor)
        assert scope != original_scope
        with vault.process("operations:work", pause="acquisition-before-checkpoint-reply") as worker:
            stopped(worker)
            facts = vault.submit("inspect", scope=scope)
            assert facts["accepted"] == 1
            reap(worker, signal.SIGKILL)
        retry_stopped_worker(successor, scope, facts)
        current, = pages(env, "input:acquisitions", run)
        assert current["status"] == "preserved", (current, reply(env, "operations:status", successor))
        assert current["result"]["item"]["version"] == "v2"
        assert independently_verify(vault, current["result"], None) == 2
        final_accepts = [entry["accepted"]["receipt"]["key"]["component"] for entry in decisions(vault, scope)
                         if entry["kind"] == "accept"]
        assert final_accepts == ["metadata"]
        assert reply(env, "operations:status", prior)["demands"][0]["result"] == original["result"]
        for mode, decision in (("incompatible", "changed"), ("unverifiable", "unverifiable"), ("unconfirmed", None)):
            _, _, successor, original = start_retry(mode)
            scope = scope_for(sql, successor)
            reply(env, "operations:work")
            status = reply(env, "operations:status", successor)
            assert status["state"] == "failed", status
            events = decisions(vault, scope)
            assert not any(event["kind"] in ("accept", "update-expectations", "settle-acquisition") for event in events)
            choices = [event["compatibility"] for event in events if event["kind"] == "confirm-resume"]
            if decision is None:
                assert not choices and "requires source compatibility confirmation" in status["demands"][0]["error"]
            else:
                assert len(choices) == 1 and decision in choices[0], choices
            item = original["result"]["item"]
            assert json.loads((object_path(vault.root, item["object_id"]) / "inventory.json").read_bytes())["head"] == "v1"

        for pause, durable in (("acquisition-before-confirmation", 0), ("acquisition-before-confirmation-reply", 1)):
            run, _, successor, _ = start_retry("confirmation")
            scope = scope_for(sql, successor)
            with vault.process("operations:work", pause=pause) as worker:
                stopped(worker)
                facts = vault.submit("inspect", scope=scope)
                assert facts["accepted"] == 0
                assert [event["kind"] for event in decisions(vault, scope)].count("confirm-resume") == durable
                if not durable:
                    assert facts["live_grant"]
                    vault.submit(
                        "checkpoint", scope=scope, grant=facts["live_grant"], prepared=str(uuid4()),
                        continuation={"set": "too-soon"},
                        descriptor={"reference": "never-staged", "media_type": None, "size_bytes": 0, "metadata": []},
                        error="requires source compatibility confirmation", kind="resume-required",
                    )
                reap(worker, signal.SIGKILL)
            retry_stopped_worker(successor, scope, facts)
            current, = pages(env, "input:acquisitions", run)
            assert current["status"] == "preserved", current
            assert independently_verify(vault, current["result"], None) == 2
            assert [event["kind"] for event in decisions(vault, scope)].count("confirm-resume") == durable + 1

        run = schedule(vault, revision, "plain/stopped/1")
        reply(env, "operations:work")
        prior = reply(env, "input:acquire", run)["assignment_id"]
        scope = scope_for(sql, prior)
        with vault.process("operations:work", pause="acquisition-before-checkpoint-reply") as worker:
            stopped(worker)
            cli(env, "operations:cancel", prior)
            assert vault.submit("inspect", scope=scope)["stopped"]
            reap(worker, signal.SIGKILL)
        group = Path(env["STASHD_PLUGIN_CGROUP"]) / hashlib.sha256(b"notebook-input").hexdigest()
        await_state(lambda: not (group / "cgroup.procs").read_text().strip())
        cli(env, "input:reconcile-acquisition", prior)
        successor = reply(env, "input:resume-acquisition", prior)["assignment_id"]
        assert successor != prior and scope_for(sql, successor) == scope
        assert reply(env, "input:resume-acquisition", prior)["assignment_id"] == successor
        with vault.process("operations:work", pause="acquisition-progressive-grant-active") as worker:
            stopped(worker)
            active = vault.submit("inspect", scope=scope)
            assert active["restart_id"] and active["live_grant"] and not active["stopped"]
            vault.submit("stop", scope=scope, binding=active["binding"],
                         error="Stale acquisition restart or cancellation", kind="stale-authority")
            assert vault.submit("inspect", scope=scope)["live_grant"] == active["live_grant"]
            worker.send_signal(signal.SIGCONT)
            stdout, stderr = worker.communicate(timeout=15)
            assert worker.returncode == 0, (stdout, stderr)
        current, = pages(env, "input:acquisitions", run)
        assert current["status"] == "preserved", current
        assert independently_verify(vault, current["result"], None) == 3
        assert [e["kind"] for e in decisions(vault, scope)].count("confirm-resume") == 1
        assert sql(f"SELECT count(*) FROM attempts JOIN demands ON demand_id=demands.id "
                   f"WHERE assignment_id='{prior}' AND outcome='cancelled'") == "1"
    print("Retry Missing: gated mutations, idempotence, rejection, and renewed confirmation after lost reply or death")
    print("Explicit Resume crossed the permanent stop and fenced a stale Stop")


def indeterminate(vault, revision, sql):
    env = vault.env
    with vault.authority():
        run = schedule(vault, revision, "uncertain/batch/1")
        reply(env, "operations:work")
        assignment = reply(env, "input:acquire", run)["assignment_id"]
        scope = scope_for(sql, assignment)
        reply(env, "operations:work")
        row, = pages(env, "input:acquisitions", run)
        assert row["status"] == "partial", row
        events = decisions(vault, scope)
        assert not any(event["kind"] == "accept" for event in events)
        settled, = [event["terminal"] for event in events if event["kind"] == "settle-acquisition"]
        assert settled["outcome"]["indeterminate"] == {
            "message": "Notebook catalogue boundary is unknown",
            "evidence": [{"schema": "fixture:coverage", "json": '{ "catalogue": "unbounded" }'}],
        }
        item = row["result"]["item"]
        record = json.loads((object_path(vault.root, item["object_id"]) / item["version"] / "content/item.json").read_bytes())
        assert record["metadata"]["stashd.custody.capture"]["terminal"] == settled
    print("Resolve and Discovery used temporary staging; indeterminate settlement retained opaque evidence without custody")


def stored_diagnostic(vault, revision, sql):
    """Replay the exact rows recorded by the old live array-form decoder."""
    fixture = json.loads((PROJECT / "tests/fixtures/pre_typed_discovery_diagnostic.json").read_bytes())
    env = vault.env
    run = schedule(vault, revision, "diagnostic-discovery/object/1")
    reply(env, "operations:work")
    assert reply(env, "input:admission", run)["status"] != "discovering"

    def stored(column):
        return bytes.fromhex(sql(f"SELECT encode(convert_to({column}::text, 'UTF8'), 'hex') "
                                 f"FROM discovery_items WHERE run_id='{run}'"))

    observation = fixture["observation"].encode()
    expectations = fixture["expectation_observations"].encode()
    assert stored("expectation_observations") == expectations
    # The old guest used a different Item reference to exercise the malformed
    # diagnostic. Install the captured rows without parsing or re-encoding them.
    sql(f"UPDATE discovery_items SET "
        f"observation=convert_from(decode('{observation.hex()}', 'hex'), 'UTF8')::json, "
        f"first_observation=convert_from(decode('{observation.hex()}', 'hex'), 'UTF8')::json "
        f"WHERE run_id='{run}'")
    public, = pages(env, "input:discoveries", run)
    assert public["observation"] == json.loads(observation)
    with vault.authority():
        assignment = reply(env, "input:acquire", run)["assignment_id"]
        scope = scope_for(sql, assignment)
        reply(env, "operations:work")
        row, = pages(env, "input:acquisitions", run)
        assert row["status"] == "partial", row
        events = decisions(vault, scope)
        imported, = [event["observation"] for event in events
                     if event["kind"] == "import-discovery" and event["observation"]]
        assert imported == json.loads(expectations)[0]
        settled, = [event["terminal"] for event in events if event["kind"] == "settle-acquisition"]
        assert settled["outcome"] == imported["changes"][-1]["seal-scope"]
        digest = fixture["observation_sha256"]
        input_id = sql(f"SELECT input_id FROM discovery_runs WHERE id='{run}'")
        binding = json.dumps([input_id, "diagnostic-discovery/object/1", "0", digest],
                             separators=(",", ":")).encode()
        assert vault.submit("inspect", scope=scope)["binding"]["source"] == hashlib.sha256(binding).hexdigest()
        paths = sorted((vault.journal / "scopes" / scope).glob("[0-9]*.json"))
        encoded = [path.read_bytes() for path in paths]
    with vault.authority():
        assert decisions(vault, scope) == events
        assert [path.read_bytes() for path in paths] == encoded
        assert pages(env, "input:acquisitions", run) == [row]
    assert stored("first_observation") == stored("observation") == observation
    assert stored("expectation_observations") == expectations
    assert hashlib.sha256(observation).hexdigest() == fixture["observation_sha256"]
    assert hashlib.sha256(expectations).hexdigest() == fixture["expectation_observations_sha256"]


def expectation_diagnostics(vault, revision, sql):
    env = vault.env
    stored_diagnostic(vault, revision, sql)

    run = schedule(vault, revision, "diagnostic-discovery/array/1")
    reply(env, "operations:work")
    assert sql(f"SELECT batches=0 AND continuation IS NULL AND coverage IS NULL "
               f"FROM discovery_runs WHERE id='{run}'") == "t"
    assert not pages(env, "input:discoveries", run)
    assert sql(f"SELECT count(*) FROM acquisitions WHERE run_id='{run}'") == "0"
    assert sql(f"SELECT count(*) FROM catalogue_sources "
               f"WHERE input_id=(SELECT input_id FROM discovery_runs WHERE id='{run}')") == "0"

    with vault.authority():
        for shape in ("object", "array"):
            run = schedule(vault, revision, f"diagnostic-update/{shape}/1")
            reply(env, "operations:work")
            assignment = reply(env, "input:acquire", run)["assignment_id"]
            scope = scope_for(sql, assignment)
            # Reservations are invocation-local and do not produce a journal
            # record. The existing failpoint detects entry even without a receipt.
            with vault.process("operations:work", pause="acquisition-before-reserve") as worker:
                stdout, stderr = worker.communicate(timeout=15)
                assert worker.returncode == 0, (stdout, stderr)
            row, = pages(env, "input:acquisitions", run)
            facts = vault.submit("inspect", scope=scope)
            events = decisions(vault, scope)
            kinds = [event["kind"] for event in events]
            assert facts["accepted"] == 0 and "accept" not in kinds
            if shape == "object":
                assert row["status"] == "partial", row
                assert kinds.count("update-expectations") == kinds.count("settle-acquisition") == 1
            else:
                assert row["result"] is None and facts["live_grant"] is None
                assert facts["progressive_position"]["revision"] == 0
                assert facts["progressive_position"]["continuation"] is None
                assert facts["settlement"] is None and not facts["captured"]
                assert "update-expectations" not in kinds and "settle-acquisition" not in kinds
    print("Live diagnostic objects accepted; arrays rejected without commits or custody; pre-change bytes and replay preserved")


def stream_trial(vault, revision, sql, mode, size):
    env = {**vault.env, "LOG_LEVEL": "debug", "LOG_CHANNEL": "stderr"}
    with vault.authority() as authority:
        start = time.monotonic()
        run = schedule(vault, revision, f"{mode}/{size}/1")
        reply(env, "operations:work")
        assignment = reply(env, "input:acquire", run)["assignment_id"]
        scope = scope_for(sql, assignment)
        log = vault.root.parent / "stream-worker.log"
        pause = {**env, "STASHD_PUBLICATION_PAUSE": "acquisition-writer-finished"}
        with log.open("w") as errors, child(pause, "operations:work", stderr=errors) as worker:
            await_state(lambda: worker.poll() is not None
                        or "\nState:\tT" in Path(f"/proc/{worker.pid}/status").read_text(), 150)
            assert worker.poll() is None, (reply(env, "operations:status", assignment), log.read_text()[-6000:])
            charges = sorted(json.loads(path.read_bytes()) for path in
                             (vault.journal / "prepared").glob(".partial-*/allocation.json"))
            assert max(size, 65536) in charges, charges
            staged_at = time.monotonic()
            worker.send_signal(signal.SIGCONT)
            peak_worker = profile(worker.pid)
            worker.communicate(timeout=180)
            assert worker.returncode == 0, log.read_text()[-6000:]
        if mode == "helper-resume":
            sql(f"UPDATE demands SET available_at=clock_timestamp() WHERE assignment_id='{assignment}'")
            with log.open("a") as errors, child(env, "operations:work", stderr=errors) as worker:
                worker.communicate(timeout=180)
                assert worker.returncode == 0, log.read_text()[-6000:]
        row, = pages(env, "input:acquisitions", run)
        assert row["status"] == "preserved", row
        elapsed = time.monotonic() - start
        item = row["result"]["item"]
        record = json.loads((object_path(vault.root, item["object_id"]) / item["version"] / "content/item.json").read_bytes())
        component, = record["metadata"]["stashd.custody.capture"]["components"]
        pin, = record["pins"]
        directory = object_path(vault.root, pin["object_id"])
        inventory = json.loads((directory / "inventory.json").read_bytes())
        digest = next(digest for digest, names in inventory["versions"][pin["version"]]["state"].items()
                      if component["file"] in names)
        path = directory / inventory["manifest"][digest][0]
        assert path.stat().st_size == size
        with path.open("rb") as file:
            assert hashlib.file_digest(file, "sha512").hexdigest() == digest == component["sha512"]
        assert vault.submit("inspect", scope=scope)["accepted"] == 1
        assert not list((vault.journal / "prepared").iterdir())
        received_progress = re.compile(r"Progressive acquisition progress progress=BytesReceived increase=(\d+)")
        with log.open() as events:
            received = sum(int(match[1]) for line in events if (match := received_progress.search(line)))
        assert received == size, (received, size)
        print(json.dumps({
            "mode": mode, "bytes": size, "clearance_seconds": round(elapsed, 3),
            "seconds_to_finished_writer": round(staged_at - start, 3), "disk_charges_at_finish": charges,
            "worker_peak_rss_at_finish_kib": peak_worker, "custody_peak_rss_kib": profile(authority.pid),
            "reacquired_bytes": received - size,
        }), flush=True)


def lost_helper(vault, revision, sql):
    env = vault.env
    with vault.authority():
        run = schedule(vault, revision, "helper/33554432/1")
        reply(env, "operations:work")
        prior = reply(env, "input:acquire", run)["assignment_id"]
        scope = scope_for(sql, prior)
        group = Path(env["STASHD_PLUGIN_CGROUP"]) / hashlib.sha256(b"notebook-input").hexdigest()
        with vault.process("operations:work", pause="acquisition-helper-started") as worker:
            stopped(worker)
            await_state(lambda: len((group / "cgroup.procs").read_text().splitlines()) >= 5)
            cli(env, "operations:cancel", prior)
            assert vault.submit("inspect", scope=scope)["accepted"] == 0
            reap(worker, signal.SIGKILL)
        await_state(lambda: not (group / "cgroup.procs").read_text().strip())
        assert vault.submit("collect")["removed"] >= 2
        cli(env, "input:reconcile-acquisition", prior)
        successor = reply(env, "input:resume-acquisition", prior)["assignment_id"]
        assert successor != prior and scope_for(sql, successor) == scope
        with child(env, "operations:work") as worker:
            _, errors = worker.communicate(timeout=150)
            assert worker.returncode == 0, errors
        status = reply(env, "operations:status", successor)
        assert status["state"] == "completed", (status, errors, decisions(vault, scope))
        assert vault.submit("inspect", scope=scope)["accepted"] == 1
        assert not list((vault.journal / "prepared").iterdir())
    print("Worker death with a helper holding a transferred writer drained the cgroup, retained no false custody and permitted explicit Resume")


def revision_transition(vault, revision, sql):
    env = vault.env
    package = vault.root.parent / 'package'
    (package / 'revision.txt').write_text('next\n')
    candidate = reply(env, 'plugin:install', str(package))['revision']
    assert candidate != revision
    source = 'fixture:v020:plain/catalogue/1'
    domain = 'notebook-demo-editions'

    def configure(pin, reference=source, namespace=domain, replace=None, error=None):
        args = ['input:create-external', 'notebook-input', pin, 'input', reference, '--producer-namespace', namespace]
        if replace:
            args.extend(['--replace-input', replace])
        if error:
            failure = cli(env, *args, check=False)
            assert failure.returncode and error in failure.stderr, failure
        else:
            return reply(env, *args)['id']

    original = configure(revision)
    initial = reply(env, 'input:discover', original)
    configure(candidate, replace=original, error='Finish or abandon')
    reply(env, 'operations:work')
    rows = pages(env, 'input:discoveries', initial['run_id'])
    assert len(rows) == 1
    configure(candidate, namespace='wrong', replace=original, error='requires identical')
    different = 'fixture:v020:plain/other/1'
    configure(candidate, reference=different, replace=original, error='requires identical')
    other = configure(candidate, reference=different)
    assert configure(candidate, replace=original) == original != other
    assert configure(candidate) == original
    second = reply(env, 'input:discover', original)
    reply(env, 'operations:work')
    assert rows == pages(env, 'input:discoveries', second['run_id'])
    for run, pin in [(initial, revision), (second, candidate)]:
        saved = json.loads(sql(f"SELECT input::text FROM demands WHERE assignment_id='{run['assignment_id']}'"))
        assert saved['revision'] == pin and saved['input'] == original
    duplicate = configure(revision)
    assert duplicate != original
    configure(candidate, replace=duplicate, error='Another Input')
    print('Revision transition: pending Run and incompatible changes refused, catalogue and prior Demand retained')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("vault_parent", type=Path)
    parser.add_argument("--items", type=int, default=2)
    parser.add_argument("--php-reference", type=Path)
    parser.add_argument("--modes", nargs="+", choices=("plain", "interrupt", "incompatible"),
                        default=["plain", "interrupt", "incompatible"])
    parser.add_argument("--faults", action="store_true")
    parser.add_argument("--extended", action="store_true", help="Run Discovery overlap and follow-up scenarios")
    parser.add_argument("--sweep", nargs="+", metavar="MODE:BYTES")
    parser.add_argument("--extended-only", action="store_true")
    parser.add_argument("--expectation-diagnostics", action="store_true")
    parser.add_argument("--plugin-api", type=Path, help="Run vectors from the pinned Plugin API Git tree")
    parser.add_argument("--vector", action="append", metavar="PATTERN", help="Select vector cases (shell glob, repeatable)")
    parser.add_argument("--require-supported", action="store_true", help="Fail if any selected vector is unsupported")
    parser.add_argument("--skip-endurance", action="store_true", help="Omit the literal slow-consumer vector")
    args = parser.parse_args()
    if (args.vector or args.require_supported or args.skip_endurance) and not args.plugin_api:
        parser.error("--vector, --require-supported and --skip-endurance require --plugin-api")
    acceptance.BIN = args.binary.resolve(strict=True)
    deployment = configure_cgroup()
    group_limits(deployment, 24, 384 * 1024**2, 200000)
    group = deployment / hashlib.sha256(b"notebook-input").hexdigest()
    group.mkdir()
    group_limits(group, 12, 192 * 1024**2, 100000)
    discovery = group.with_name(group.name + ".discovery")
    discovery.mkdir()
    group_limits(discovery, 12, 192 * 1024**2, 100000)
    if args.expectation_diagnostics:
        with tempfile.TemporaryDirectory(prefix="expectation-diagnostics-", dir=args.vault_parent) as folder:
            with database() as (url, sql):
                vault, revision = setup(Path(folder), url, acceptance.BIN, deployment)
                expectation_diagnostics(vault, revision, sql)
                revision_transition(vault, revision, sql)
        return
    if args.plugin_api:
        from progressive_vector_acceptance import run
        run(args.plugin_api, args.vector or ["*"], acceptance.BIN, args.vault_parent, deployment,
            require_supported=args.require_supported, skip_endurance=args.skip_endurance)
        return
    for mode in ([] if args.extended_only else args.modes):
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
    if args.extended:
        for witness in (overlap, follow_up, indeterminate, expectation_diagnostics, lost_helper):
            with tempfile.TemporaryDirectory(prefix=f"progressive-{witness.__name__}-", dir=args.vault_parent) as folder:
                with database() as (url, sql):
                    vault, revision = setup(Path(folder), url, acceptance.BIN, deployment)
                    witness(vault, revision, sql)
    for case in args.sweep or []:
        mode, size = case.split(":")
        with tempfile.TemporaryDirectory(prefix="progressive-stream-", dir=args.vault_parent) as folder:
            with database() as (url, sql):
                vault, revision = setup(Path(folder), url, acceptance.BIN, deployment)
                stream_trial(vault, revision, sql, mode, int(size))


if __name__ == "__main__":
    main()
