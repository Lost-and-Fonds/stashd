"""Run pinned Plugin API fixtures through the public plugin, Operations and Vault."""

from fnmatch import fnmatchcase
import hashlib
import json
from pathlib import Path
import signal
import tempfile
import time
import traceback
from uuid import uuid4

from acceptance import await_state, cli, database, reply, run as command
from custody_acceptance import reap, stopped
from discovery_acceptance import pages
from filesystem_custody_cutover import decisions
from fixtures import acquisition_trace_vectors as trace
from fixtures.acquisition_wire_lifecycle import CASES as LIFECYCLE_CASES
from fixtures.acquisition_wire_vectors import CASES as WIRE_CASES
from fixtures.helper_ownership_vectors import CASES as OWNERSHIP_CASES
from fixtures.helper_vectors import REGRESSION_BYTES, REGRESSION_DELAY_SECONDS
from progressive_acquisition_acceptance import setup, schedule, scope_for
from publication_acceptance import object_path, physical


API_REVISION = "b33c7d9cc9ec0c7cd609aff2900c3652f379d323"  # Plugin API v0.20.0
CONTRACT = "stashd:plugin@0.20.0"
FILES = ("input-acquisition-vectors.json", "helper-process-vectors.json")
LEGACY_HOST = ("legacy-success", "legacy-rejects-modern")


def fixtures(api):
    raw = {
        name: command("git", "-C", str(api.resolve()), "show", f"{API_REVISION}:protocol/{name}").stdout.encode()
        for name in FILES
    }
    acquisition, helper = (json.loads(raw[name]) for name in FILES)
    assert acquisition["contract"] == helper["contract"] == CONTRACT and acquisition["rpc"] == 1
    return raw, acquisition, helper


def digest_zeroes(length):
    digest = hashlib.sha512()
    chunk = bytes(1024 * 1024)
    while length:
        size = min(length, len(chunk))
        digest.update(chunk[:size])
        length -= size
    return digest.hexdigest()


def check_publication(vault, result, expected, *, legacy=False):
    item = result["item"]
    directory = object_path(vault.root, item["object_id"])
    inventory = physical(vault.root, item["object_id"], item["version"])
    item_digest, = [digest for digest, paths in inventory["versions"][item["version"]]["state"].items()
                    if "item.json" in paths]
    record = json.loads((directory / inventory["manifest"][item_digest][0]).read_bytes())
    pins = {pin["object_id"]: pin["version"] for pin in record["pins"]}
    files = {}
    for asset, version in pins.items():
        root = object_path(vault.root, asset)
        asset_inventory = physical(vault.root, asset, version)
        files[asset] = {
            path: (digest, (root / asset_inventory["manifest"][digest][0]).stat().st_size)
            for digest, paths in asset_inventory["versions"][version]["state"].items() for path in paths
        }
    if legacy:
        digest, size = expected
        assert len(pins) == 1 and (digest, size) in next(iter(files.values())).values(), record
        return
    components = record["metadata"]["stashd.custody.capture"]["components"]
    observed = {}
    for component in components:
        key = component["key"]["component"]
        assert key not in observed and component["asset_id"] in pins
        digest, size = files[component["asset_id"]][component["file"]]
        assert component["sha512"] == digest
        observed[key] = (digest, size)
    if expected is not None:
        assert observed == expected, (observed, expected)


def payloads(case):
    return {
        args[1]: (hashlib.sha512(args[2].encode()).hexdigest(), len(args[2].encode()))
        for op, args, value in case["steps"] if op in ("checkpoint", "checkpoint-lost")
        and (value.startswith("receipt-") or value == "reply-lost")
    }


def trace_result(vault, scope, status, case, expected, prior):
    final = case["final"]
    facts = vault.submit("inspect", scope=scope)
    assert facts["accepted"] == final["accepted"], facts
    position = facts["progressive_position"]
    assert position["revision"] == final["revision"] and position["continuation"] == final["continuation"], facts
    accepts = [entry["accepted"] for entry in decisions(vault, scope) if entry["kind"] == "accept"]
    for entry in accepts:
        receipt = entry["receipt"]
        digest, size = expected[receipt["key"]["component"]]
        assert receipt["evidence"]["digest"] == digest and receipt["evidence"]["size"] == size
        if final["settled"] is None:
            path = vault.journal / "prepared" / entry["prepared"]["id"] / "payload"
            assert path.stat().st_size == size and hashlib.sha512(path.read_bytes()).hexdigest() == digest
    if final["settled"] is None:
        assert "progressive_terminal" not in facts, facts
        last_op, _, last_response = case["steps"][-1]
        if last_op == "interrupt":
            assert status["state"] in ("queued", "retry_delayed"), status
            assert status["demands"][0]["last_failure"]["kind"] == "retryable", status
        elif any(op == "cancel" for op, _, _ in case["steps"]):
            assert status["state"] == "cancelled" and facts["cancelled"], (status, facts)
        else:
            assert status["state"] == "failed", status
            error = status["demands"][0]["error"]
            if last_op == "settle" and last_response == "protocol-failure":
                assert "Scope is open" in error or "Terminal expectation revision differs" in error, status
            elif last_op == "settle" and last_response == "source-incompatible":
                assert "Source compatibility was refused" in error, status
            elif last_op == "declare" and last_response == "protocol-failure":
                assert "Invalid custody semantic key" in error, status
            else:
                assert error == "External acquisition returned failed", status
        if prior:
            assert physical(vault.root, prior["item"]["object_id"], "v1")
        return
    terminal = facts["progressive_terminal"]["outcome"]
    assert (terminal if isinstance(terminal, str) else next(iter(terminal))) == final["settled"]
    if any(step[0] == "settle-lost" for step in case["steps"]):
        assert facts["epoch"] == 1, facts
    if prior:
        expected = {**expected, "prior": (hashlib.sha512(b"prior").hexdigest(), len(b"prior"))}
    check_publication(vault, status["demands"][0]["result"], expected)


def namespace_lookup(vault, scope, facts, name, namespace, expected):
    assert expected == "denied"
    accepted, = [event["accepted"]["receipt"] for event in decisions(vault, scope) if event["kind"] == "accept"]
    key = accepted["key"]
    assert key["component"] == name
    binding = {**facts["binding"], "producer": namespace}

    # The RPC peer cannot name a scope. Prove the boundary with a real grant
    # for the very same Item and source under another producer namespace.
    other = str(uuid4())
    grant = vault.submit("activate", **{**vault.activation(other), "binding": binding}, progressive="new")
    vault.submit("acquisition-state", scope=scope, grant=grant, stamp=None, offset=0,
                 error="Stale", kind="stale-authority")
    vault.submit("check-component", scope=scope, grant=grant, key=key,
                 error="Stale", kind="stale-authority")
    assert vault.submit("acquisition-state", scope=other, grant=grant, stamp=None, offset=0)["entry"] is None
    vault.submit("revoke", scope=other, grant=grant)
    assert vault.submit("check-component", scope=scope, grant=facts["live_grant"], key=key)["receipt"] == accepted


def run_attempt(vault, sql, assignment, case, deployment):
    foreign = [(args, expected) for op, args, expected in case["steps"] if op == "lookup" and len(args) == 2]
    if foreign:
        (args, expected), = foreign
        scope = scope_for(sql, assignment)
        with vault.process("operations:work", pause="acquisition-before-checkpoint-reply") as worker:
            stopped(worker)
            namespace_lookup(vault, scope, vault.submit("inspect", scope=scope), *args, expected)
            worker.send_signal(signal.SIGCONT)
            stdout, stderr = worker.communicate(timeout=15)
            assert worker.returncode == 0, (stdout, stderr)
        return
    pause = trace.fault(case)
    if not pause:
        reply(vault.env, "operations:work")
        return
    scope = scope_for(sql, assignment)
    cancelled = any(operation == "cancel" for operation, _, _ in case["steps"])
    group = deployment / hashlib.sha256(b"notebook-input").hexdigest()
    with vault.process("operations:work", pause=pause) as worker:
        stopped(worker)
        facts = vault.submit("inspect", scope=scope)
        if cancelled:
            cli(vault.env, "operations:cancel", assignment)
        reap(worker, signal.SIGKILL)
    await_state(lambda: not (group / "cgroup.procs").read_text().strip(), timeout=25)
    if cancelled or pause in ("acquisition-before-checkpoint-reply", "acquisition-before-confirmation-reply"):
        grant = facts["live_grant"]
        if not cancelled:
            if pause == "acquisition-before-confirmation-reply":
                assert facts["accepted"] == 0
                assert [event["kind"] for event in decisions(vault, scope)].count("confirm-resume") == 1
            else:
                assert facts["accepted"] == 1
            vault.submit("revoke", scope=scope, grant=grant)
        # This is only the authority check; the peer went through the actual
        # callback and the cut prevented any stale channel from answering.
        kind = "cancelled" if cancelled else "stale-authority"
        vault.submit("check-grant", scope=scope, grant=grant, mutation=True, error="Custody" if cancelled else "Stale", kind=kind)
    else:
        assert pause == "acquisition-progressive-settled" and facts["progressive_terminal"]
    if not cancelled:
        sql(f"UPDATE attempts SET lease_until=clock_timestamp() - interval '1 second' "
            f"WHERE demand_id IN (SELECT id FROM demands WHERE assignment_id='{assignment}')")


def execute(vault, revision, sql, family, argument, vector, acquisition, helper, deployment):
    env = vault.env
    source = f"vector-{family}/{argument}/1"
    legacy = family == "legacy" and argument in LEGACY_HOST
    if legacy:
        input_id = reply(env, "input:create-external", "notebook-input", revision, "input",
                         f"fixture:v020:{source}")["id"]
        run = reply(env, "input:discover", input_id)["run_id"]
    else:
        run = schedule(vault, revision, source)
    reply(env, "operations:work")
    assert len(pages(env, "input:discoveries", run)) == 1
    assignment = reply(env, "input:acquire", run)["assignment_id"]
    prior = None
    if family == "trace":
        if vector["steps"][0][0] == "retry-missing":
            reply(env, "operations:work")
            prior, = pages(env, "input:acquisitions", run)
            assert prior["status"] == "partial", prior
            prior = prior["result"]
            assignment = reply(env, "input:retry-missing", assignment)["assignment_id"]
        run_attempt(vault, sql, assignment, vector, deployment)
        if len(trace.segments(vector)) > 1 or any(step[0] == "settle-lost" for step in vector["steps"]):
            sql(f"UPDATE demands SET available_at=clock_timestamp() WHERE assignment_id='{assignment}'")
            reply(env, "operations:work")
    elif family == "lifecycle" and argument == "stale-grant":
        scope = scope_for(sql, assignment)
        with vault.process("operations:work", pause="acquisition-before-reserve") as worker:
            stopped(worker)
            grant = vault.submit("inspect", scope=scope)["live_grant"]
            vault.submit("revoke", scope=scope, grant=grant)
            worker.send_signal(signal.SIGCONT)
            stdout, stderr = worker.communicate(timeout=15)
            assert worker.returncode == 0, (stdout, stderr)
        expected = acquisition["wire"][vector[0]]["result"]["error"]
        vault.submit("check-grant", scope=scope, grant=grant, mutation=True, error="Stale", kind=expected)
    elif family == "ownership" and argument == "lifecycle-launch-failure":
        group = deployment / hashlib.sha256(b"notebook-input").hexdigest()
        limit = group / "pids.max"
        prior_limit = limit.read_text()
        with vault.process("operations:work", pause="acquisition-before-helper-launch") as worker:
            stopped(worker)
            try:
                limit.write_text((group / "pids.current").read_text())
                worker.send_signal(signal.SIGCONT)
                stdout, stderr = worker.communicate(timeout=15)
                assert worker.returncode == 0, (stdout, stderr)
            finally:
                limit.write_text(prior_limit)
    else:
        if family == "helper" and argument == "slow_consumer":
            delay = vector["consumer_delay_seconds"]
            before = time.monotonic()
            command(str(vault.binary), "operations:work",
                    env={**env, "STASHD_TEST_PROGRESSIVE_TIMEOUT_SECS": str(delay + 300)}, timeout=delay + 420)
            assert time.monotonic() - before >= delay
        elif family == "helper" and argument == "staged_stdout":
            command(str(vault.binary), "operations:work", env=env, timeout=180)
        elif family == "helper" and argument == "slow_consumer_regression":
            command(str(vault.binary), "operations:work", env=env, timeout=REGRESSION_DELAY_SECONDS + 60)
        else:
            reply(env, "operations:work")
        if family == "lifecycle" and argument.startswith("resume-"):
            sql(f"UPDATE demands SET available_at=clock_timestamp() WHERE assignment_id='{assignment}'")
            reply(env, "operations:work")
    status = reply(env, "operations:status", assignment)
    scope = scope_for(sql, assignment)
    if family in ("helper", "ownership"):
        group = deployment / hashlib.sha256(b"notebook-input").hexdigest()
        await_state(lambda: not (group / "cgroup.procs").read_text().strip(), timeout=25)
    if family == "trace":
        trace_result(vault, scope, status, vector, payloads(vector), prior)
    elif family == "wire":
        check_wire(vault, scope, status, vector, acquisition)
    elif family == "lifecycle":
        check_lifecycle(vault, scope, status, argument, vector, acquisition)
    elif family == "ownership":
        assert status["state"] == "failed" and status["demands"][0]["error"] == "Unknown or dropped staging resource", status
        assert not vault.submit("inspect", scope=scope)["accepted"]
        assert not list(vault.root.glob("*/*/*/inventory.json"))
    elif family == "legacy" and "-rejects-" in argument:
        assert status["state"] == "failed" and not list(vault.root.glob("*/*/*/inventory.json")), status
    else:
        assert status["state"] == "completed", status
        expected = {}
        if family == "legacy":
            sample = next(entry for entry in acquisition["wire"] if entry["method"] == "io-host.staged-writer.write")
            data = bytes(sample["params"]["bytes"])
            expected = (hashlib.sha512(data).hexdigest(), len(data))
            if not legacy:
                expected = {"page-1": expected}
        elif argument == "staged_stdout":
            length = helper["staged_stdout"]["activity_counts"][-1]
            expected = {"content": (digest_zeroes(length), length)}
        elif argument == "slow_consumer":
            length = vector["child_output_bytes"]
            expected = {"content": (digest_zeroes(length), length)}
        elif argument == "slow_consumer_regression":
            events = decisions(vault, scope)
            receipt, = [index for index, event in enumerate(events) if event["kind"] == "accept"]
            grant = next(event["grant"] for event in events if event["kind"] == "activate")
            renewals = [event["grant"] for event in events[:receipt] if event["kind"] == "renew"]
            assert len(renewals) >= 3, f"Expected at least three renewals before the receipt, saw {len(renewals)}"
            assert all(renewal == grant for renewal in renewals), "Renewal changed the grant"
            assert sum(event["kind"] == "settle-acquisition" for event in events) == 1
            expected = {"content": (digest_zeroes(REGRESSION_BYTES), REGRESSION_BYTES)}
        check_publication(vault, status["demands"][0]["result"], expected, legacy=legacy)
        if family == "helper" and argument == "child-crash-retains-output":
            terminal = vault.submit("inspect", scope=scope)["progressive_terminal"]
            evidence, = terminal["outcome"]["indeterminate"]["evidence"]
            observed = json.loads(evidence["json"])
            tag, = vector["events"][-1]["terminal"]
            assert isinstance(observed, dict) and observed["tag"] == tag, observed
            assert isinstance(observed["value"], str) and observed["value"], observed


def check_wire(vault, scope, status, indices, acquisition):
    samples = [acquisition["wire"][index] for index in indices]
    if any(not sample.get("valid", True) for sample in samples):
        assert status["state"] == "failed", status
        assert "progressive_terminal" not in vault.submit("inspect", scope=scope)
        return
    assert status["state"] == "completed", status
    expected = None
    if 8 in indices:
        receipt = acquisition["wire"][8]["result"]["ok"]
        expected = {receipt["key"]["component-key"]: (receipt["sha512"], int(receipt["size-bytes"]))}
    check_publication(vault, status["demands"][0]["result"], expected)


def check_lifecycle(vault, scope, status, name, indices, acquisition):
    sample = acquisition["wire"][indices[0]]
    facts = vault.submit("inspect", scope=scope) if name != "failure" else None
    receipt = acquisition["wire"][8]["result"]["ok"]
    digest, length = receipt["sha512"], int(receipt["size-bytes"])
    if name in ("resume-changed", "resume-unverifiable"):
        assert status["state"] == "failed", status
        assert status["demands"][0]["error"] == "External acquisition returned invalid-data", status
        assert facts["accepted"] == 1 and "progressive_terminal" not in facts
        event, = [item for item in decisions(vault, scope) if item["kind"] == "confirm-resume"]
        expected = sample["params"]["compatibility"]
        assert event["compatibility"] == {expected["tag"]: expected["value"]}
        accepted, = [item["accepted"] for item in decisions(vault, scope) if item["kind"] == "accept"]
        data = (vault.journal / "prepared" / accepted["prepared"]["id"] / "payload").read_bytes()
        assert hashlib.sha512(data).hexdigest() == digest and len(data) == length
        return
    if name == "failure":
        failure = status["demands"][0]["last_failure"]
        expected = sample["result"]["error"]
        assert failure["message"] == f"External acquisition returned {expected['tag']}", status
        assert (failure["kind"] == "retryable") == expected["value"]["retryable"], failure
        return
    if name in ("invalid-result", "stale-grant"):
        assert status["state"] != "completed" and not facts["accepted"] and "progressive_terminal" not in facts
        if name == "invalid-result":
            assert status["state"] == "failed"
        return
    assert status["state"] == "completed", status
    if name != "resume-compatible":
        assert facts["progressive_terminal"]["revision"] == int(sample["result"]["ok"]["scope-revision"])
        outcome = sample["result"]["ok"]["outcome"]
        expected = outcome if isinstance(outcome, str) else {outcome["tag"]: outcome["value"]}
        assert facts["progressive_terminal"]["outcome"] == expected
    expected = {} if name == "partial" else {receipt["key"]["component-key"]: (digest, length)}
    check_publication(vault, status["demands"][0]["result"], expected)


def label(family, argument):
    name = {"lifecycle": "wire", "ownership": "helper"}.get(family, family)
    return f"{name}:{argument}"


def run(api, patterns, binary, vault_parent, deployment, *, require_supported, skip_endurance):
    raw, acquisition, helper = fixtures(api)
    cases = [("trace", str(i), case, trace.unsupported(case)) for i, case in enumerate(acquisition["traces"])]
    cases += [("wire", name, indices, None) for name, indices in WIRE_CASES.items()]
    cases += [("lifecycle", name, indices, None) for name, indices in LIFECYCLE_CASES.items()]
    mapped = {index for indices in (*WIRE_CASES.values(), *LIFECYCLE_CASES.values()) for index in indices}
    cases += [("wire", str(i), (i,), f"no adapter for {sample['method']}")
              for i, sample in enumerate(acquisition["wire"]) if i not in mapped]
    cases += [("legacy", mode, None, None)
              for mode in (*LEGACY_HOST, "modern-success", "modern-rejects-legacy")]
    cases += [("helper", case["name"], case, None)
              for case in helper["event_order"]]
    omitted = {"contract", "event_order"}
    if skip_endurance:
        omitted.add("slow_consumer")
    cases += [("helper", group, helper[group], None) for group in helper if group not in omitted]
    cases.append(("helper", "exit-kind-with-writer", None, None))
    cases.append(("helper", "slow_consumer_regression", None, None))
    cases += [("ownership", name, None, None) for name in OWNERSHIP_CASES]
    labels = [label(family, argument) for family, argument, _, _ in cases]
    assert len(labels) == len(set(labels)), "Duplicate canonical vector labels"
    for pattern in patterns:
        if not any(fnmatchcase(name, pattern) for name in labels):
            raise ValueError(f"No canonical vector matches {pattern!r}")
    passed = skipped = failed = 0
    for family, argument, case, reason in cases:
        case_label = label(family, argument)
        if not any(fnmatchcase(case_label, pattern) for pattern in patterns):
            continue
        if reason:
            print(f"UNSUPPORTED {case_label}: {reason}", flush=True)
            skipped += 1
            continue
        adapters = {"trace": ("acquisition_trace_vectors.py",), "wire": ("acquisition_wire_vectors.py",),
                    "lifecycle": ("acquisition_wire_lifecycle.py",),
                    "helper": ("helper_vectors.py",),
                    "ownership": ("helper_ownership_vectors.py", "helper_vectors.py"), "legacy": ()}[family]
        options = {
            "vector_files": {**raw, "vector-scenario.json": json.dumps({
                "receive-limit": case.get("frame_max_bytes", 1024 * 1024) if family == "helper" and isinstance(case, dict)
                else 1024 * 1024,
            }).encode()},
            "adapters": adapters,
            "helpers": "python3,sleep",
            "contract": acquisition["legacy"]["contract"].split("@")[1]
            if family == "legacy" and argument in LEGACY_HOST else CONTRACT.split("@")[1],
        }
        print(f"RUN {case_label}" + (f": {case['name']}" if family == "trace" else ""), flush=True)
        try:
            with (
                tempfile.TemporaryDirectory(prefix=f"progressive-vector-{family}-", dir=vault_parent) as folder,
                database() as (url, sql),
            ):
                vault, revision = setup(Path(folder), url, binary, deployment, **options)
                if family == "trace" and any(step[0] == "extend" for step in case["steps"]):
                    # Core budgets the temporary pool, the initial reservation and two journal records per allocation.
                    capacity, = {args[2] for op, args, _ in case["steps"] if op == "extend"}
                    initial, = {args[1] for op, args, _ in case["steps"] if op == "reserve"}
                    vault.env["STASHD_CUSTODY_MAX_BYTES"] = str(16 * 1024**2 + 5 * 64 * 1024 + capacity - initial)
                if family == "helper" and argument == "timeout-retains-output":
                    vault.env["STASHD_TEST_HELPER_TIMEOUT_MS"] = "1500"
                with vault.authority():
                    execute(vault, revision, sql, family, argument, case, acquisition, helper, deployment)
        except Exception:
            print(f"FAIL {case_label}", flush=True)
            traceback.print_exc()
            failed += 1
            continue
        print(f"PASS {case_label}", flush=True)
        passed += 1
    print(f"Acquisition vector groups: {passed} passed, {failed} failed, {skipped} unsupported; pin {API_REVISION}", flush=True)
    if failed or not passed or (require_supported and skipped):
        raise SystemExit(1)
