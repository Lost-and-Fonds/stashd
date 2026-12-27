"""Drive real Core authority and worker processes; verify the disk independently."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager
import hashlib
import json
import os
from pathlib import Path
import resource
import select
import shutil
import signal
import socket
import subprocess
import tempfile
import time
from uuid import UUID, uuid4, uuid5

from acceptance import PROJECT, application, await_state, database, run


KEY = {"asset": "book", "component": "pages/1"}
BINDING = {"item": "urn:example:custody:item", "producer": "fixture/input", "source": "generation-1"}
PAYLOAD = b"\x00\xffcustody fixture\n"
PROOF = "process-crash-proof"


def encoded(value):
    return json.dumps(value, ensure_ascii=True, separators=(",", ":"))


def sha512(data):
    return hashlib.sha512(data).hexdigest()


def envelope(path):
    outer = json.loads(path.read_bytes())
    assert set(outer) == {"sha512", "body"}
    assert outer["sha512"] == sha512(outer["body"].encode())
    assert path.stat().st_mode & 0o277 == 0
    return json.loads(outer["body"]), outer["sha512"]


def stopped(process):
    def is_stopped():
        if process.poll() is not None:
            raise AssertionError((process.args, process.communicate()))
        return "\nState:\tT" in Path(f"/proc/{process.pid}/status").read_text()
    await_state(is_stopped)


def reap(process, sig):
    process.send_signal(sig)
    out, err = process.communicate(timeout=10)
    assert process.returncode == (-sig if sig == signal.SIGKILL else 0), (process.args, out, err)


@contextmanager
def fault_process(binary, env, *args, pause=None, fail=None):
    env = env.copy()
    if pause:
        env["STASHD_PUBLICATION_PAUSE"] = pause
    if fail:
        env["STASHD_CUSTODY_FAIL"] = fail
    with subprocess.Popen(
        [str(binary), *args], cwd=PROJECT, env=env, text=True,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    ) as process:
        try:
            yield process
        finally:
            if process.poll() is None:
                process.kill()
            process.communicate(timeout=10)


@contextmanager
def proof_authority(binary, env, *, pause=None, fail=None, starting=False):
    with fault_process(binary, env, "custody:serve", "--proof", pause=pause, fail=fail) as process:
        if not starting:
            assert select.select([process.stdout], [], [], 10)[0], process.args
            line = process.stdout.readline()
            assert line, process.stderr.read()
            assert json.loads(line) == {"ready": True, "durability": PROOF}
        yield process
        if process.poll() is None:
            reap(process, signal.SIGTERM)


class Vault:
    durability = PROOF

    def __init__(self, folder, binary, url=None):
        self.root = folder
        self.root.mkdir(mode=0o700)
        self.env = application(self.root, url)
        if os.environ.get("STASHD_TEST_CUSTODY_LOOP") == "1":
            self.env["STASHD_TEST_CUSTODY_LOOP"] = "1"
        self.binary = binary
        self.identity = json.loads(self.cli("vault:init").stdout)["identifier"]
        self.journal = self.root / "extensions/stashd-custody"
        self.source = self.root.parent / f"{self.root.name}.source"
        self.source.write_bytes(PAYLOAD)

    def cli(self, *args, check=True, extra=None):
        return run(str(self.binary), *args, env={**self.env, **(extra or {})}, check=check)

    def process(self, *args, pause=None, fail=None):
        return fault_process(self.binary, self.env, *args, pause=pause, fail=fail)

    def authority(self, *, pause=None, fail=None, starting=False):
        return proof_authority(self.binary, self.env, pause=pause, fail=fail, starting=starting)

    def submit(self, op, *, error=None, kind=None, **params):
        result = self.cli("custody:request", encoded({"op": op, **params}))
        reply = json.loads(result.stdout)
        assert reply["durability"] == self.durability, reply
        if error:
            assert error in reply["error"] and "ok" not in reply, reply
            if kind:
                assert reply["failure"]["kind"] == kind, reply
        else:
            assert "error" not in reply, reply
            return reply["ok"]

    def activation(self, scope, epoch=0, lease=60_000, maximum=4096):
        return dict(scope=scope, binding=BINDING, attempt=str(uuid4()), expected_epoch=epoch,
                    lease_ms=lease, maximum_bytes=maximum)

    def prepare_args(self, scope, grant, key=KEY):
        return ("custody:prepare", encoded({"scope": scope, "grant": grant, "key": key}), str(self.source))

    def prepare(self, scope, grant, key=KEY):
        return json.loads(self.cli(*self.prepare_args(scope, grant, key)).stdout)

    def checkpoint(self, scope, grant, prepared, continuation="keep"):
        return dict(scope=scope, grant=grant, prepared=prepared["id"], continuation=continuation)

    def verify(self, scope, kinds, *, unheaded=False):
        records = []
        previous = None
        for sequence, path in enumerate(sorted((self.journal / "scopes" / scope).glob("[0-9]*.json")), 1):
            record, digest = envelope(path)
            assert path.name == f"{sequence:020d}.json"
            assert (record["format"], record["vault"], record["scope"], record["sequence"], record["previous"]) == (
                1, self.identity, scope, sequence, previous,
            )
            event = record["event"]
            if event["kind"] == "accept":
                accepted = event["accepted"]
                prepared = accepted["prepared"]
                payload = self.journal / "prepared" / prepared["id"] / "payload"
                assert payload.read_bytes() == PAYLOAD and payload.stat().st_mode & 0o277 == 0
                assert json.loads(payload.with_name("prepared.json").read_bytes()) == prepared
                receipt = accepted["receipt"]
                assert receipt["id"] == str(uuid5(UUID(scope), encoded(receipt["key"])))
                assert receipt["evidence"] == prepared["evidence"] == {
                    "size": len(PAYLOAD), "algorithm": "sha512", "digest": sha512(PAYLOAD),
                }
                assert receipt["sequence"] == sequence
                assert record["writer"] == prepared["request"]["grant"]["incarnation"]
            elif "grant" in event:
                assert record["writer"] == event["grant"]["incarnation"]
            records.append((event, digest))
            previous = digest
        assert [event["kind"] for event, _ in records] == kinds, records
        if records:
            head, _ = envelope(self.journal / "scopes" / f"{scope}.head.json")
            count = len(records) - int(unheaded)
            assert head == {"sequence": count, "sha512": records[count - 1][1]}, head
        assert not list(self.root.glob("*/*/*/inventory.json"))
        return [event for event, _ in records]


def ownership_and_order(vault):
    scope = str(uuid4())
    with vault.authority() as owner:
        lock = vault.journal / "authority.lock"
        inode = lock.stat().st_ino
        competitor = vault.cli("custody:serve", "--proof", check=False)
        assert competitor.returncode != 0 and "exclusive custody authority" in competitor.stderr
        assert lock.stat().st_ino == inode and owner.poll() is None

        with ThreadPoolExecutor(max_workers=2) as pool:
            offers = [vault.activation(scope, maximum=len(PAYLOAD)) for _ in range(2)]
            outcomes = list(pool.map(lambda offer: json.loads(vault.cli(
                "custody:request", encoded({"op": "activate", **offer}),
            ).stdout), offers))
        [winner] = [outcome["ok"] for outcome in outcomes if "ok" in outcome]
        [loser] = [outcome["error"] for outcome in outcomes if "error" in outcome]
        assert winner["epoch"] == 1 and "live grant" in loser
        offer = next(offer for offer in offers if offer["attempt"] == winner["attempt"])
        assert vault.submit("activate", **offer) == winner
        vault.submit("renew", scope=scope, grant=winner, lease_ms=60_000)
        first = vault.prepare(scope, winner)
        competing = vault.prepare(scope, winner)
        checkpoint = vault.checkpoint(scope, winner, first, {"set": "after-page-1"})
        receipt = vault.submit("accept", **checkpoint)
        assert vault.submit("accept", **checkpoint) == receipt
        vault.submit("accept", error="different checkpoint", **vault.checkpoint(scope, winner, competing))
        vault.submit("accept", error="different checkpoint", **(checkpoint | {"continuation": "clear"}))
        vault.submit("cancel", scope=scope, expected_epoch=1)
        vault.submit("cancel", scope=scope, expected_epoch=1)
        vault.submit("accept", error="cancelled", **checkpoint)
        assert vault.submit("receipt", scope=scope, key=KEY) == receipt
        assert vault.submit("collect") == {"removed": 1}
        assert not (vault.journal / "prepared" / competing["id"]).exists()
        assert vault.verify(scope, ["activate", "renew", "accept", "cancel"])[2]["accepted"]["receipt"] == receipt

        incompatible = vault.activation(scope, epoch=1) | {"binding": BINDING | {"source": "generation-2"}}
        vault.submit("activate", **incompatible, error="binding or epoch")
        successor = vault.submit("activate", **vault.activation(scope, epoch=1))
        prepared = vault.prepare(scope, successor)
        vault.submit("accept", error="different checkpoint", **vault.checkpoint(scope, successor, prepared))
        vault.submit("cancel", scope=scope, expected_epoch=1, error="Stale")
        vault.submit("renew", scope=scope, grant=winner, lease_ms=60_000, error="Stale")
        vault.submit("revoke", scope=scope, grant=successor)
        vault.submit("revoke", scope=scope, grant=successor)
        vault.submit("renew", scope=scope, grant=successor, lease_ms=60_000, error="Stale")
        final = vault.submit("activate", **vault.activation(scope, epoch=2))
        settlement = dict(scope=scope, grant=final, watermark=receipt["sequence"], outcome="complete")
        vault.submit("settle", **(settlement | {"watermark": receipt["sequence"] - 1}), error="watermark")
        settled = vault.submit("settle", **settlement)
        assert settled == {"watermark": receipt["sequence"], "outcome": "complete"}
        # A separate executor exits unsuccessfully after settlement.
        assert vault.cli(*vault.prepare_args(scope, final), check=False).returncode != 0
        assert vault.submit("settle", **settlement) == settled
        assert vault.submit("inspect", scope=scope)["continuation"] is None
    with vault.authority():
        assert lock.stat().st_ino == inode
        recovered = vault.submit("inspect", scope=scope)
        assert (recovered["accepted"], recovered["epoch"], recovered["live_grant"], recovered["settlement"]) == (
            1, 3, None, settled,
        )
        assert vault.submit("receipt", scope=scope, key=KEY) == receipt
        assert vault.submit("collect") == {"removed": 1}
        vault.verify(scope, ["activate", "renew", "accept", "cancel", "activate", "revoke", "activate", "settle"])
    print("Ownership, competing grants, renewal, exact/conflicting replay, cancellation after acceptance, revocation and settlement: passed")


def stale_and_cleanup(vault):
    scope = str(uuid4())
    with vault.authority():
        tiny = str(uuid4())
        budget = vault.submit("activate", **vault.activation(tiny, maximum=2))
        overflow = vault.cli(*vault.prepare_args(tiny, budget), check=False)
        assert overflow.returncode != 0 and "byte allowance" in overflow.stderr
        [bounded] = (vault.journal / "prepared").glob(".partial-*/payload")
        assert bounded.read_bytes() == PAYLOAD[:2]
        assert vault.submit("collect") == {"removed": 1}

        grant = vault.submit("activate", **vault.activation(scope, lease=2_000))
        with vault.process(*vault.prepare_args(scope, grant), pause="custody-preparing") as old:
            stopped(old)
            assert list((vault.journal / "prepared").glob(".partial-*"))
            vault.submit("collect", error="temporarily unavailable")
            await_state(lambda: vault.submit("inspect", scope=scope)["live_grant"] is None)
            successor = vault.submit("activate", **vault.activation(scope, epoch=1))
            assert successor["epoch"] == 2 and old.poll() is None
            assert vault.cli(*vault.prepare_args(scope, grant), check=False).returncode != 0
            old.send_signal(signal.SIGCONT)
            out, err = old.communicate(timeout=10)
            assert old.returncode == 0, err
            finished = json.loads(out)
        vault.submit("accept", error="Stale", **vault.checkpoint(scope, grant, finished))
        vault.submit("accept", error="different custody grant", **vault.checkpoint(scope, successor, finished))

        for pause in ("custody-preparing", "custody-prepared"):
            with vault.process(*vault.prepare_args(scope, successor), pause=pause) as worker:
                stopped(worker)
                reap(worker, signal.SIGKILL)
        failed = vault.cli(*vault.prepare_args(scope, successor), extra={"STASHD_CUSTODY_FAIL": "payload-sync"}, check=False)
        assert failed.returncode != 0 and "Injected payload-sync failure" in failed.stderr
        assert sum(path.name.startswith(".partial-") for path in (vault.journal / "prepared").iterdir()) == 2
        assert vault.submit("collect") == {"removed": 3}

        prepared = vault.prepare(scope, successor)
        vault.submit("cancel", scope=scope, expected_epoch=2)
        vault.submit("accept", error="cancelled", **vault.checkpoint(scope, successor, prepared))
        assert vault.submit("receipt", scope=scope, key=KEY) is None
        vault.verify(scope, ["activate", "activate", "cancel"])
    with vault.authority():
        assert vault.submit("collect") == {"removed": 2}
        assert not list((vault.journal / "prepared").iterdir())
    print("Live preparation/cleanup race, expiry and takeover, stale submissions, worker deaths, payload sync failure and pre-accept cancellation: passed")


def decision_fault(vault, fault, accepted, *, pause=False):
    scope = str(uuid4())
    kwargs = {"pause" if pause else "fail": fault}
    with vault.authority(**kwargs) as owner:
        grant = vault.submit("activate", **vault.activation(scope))
        prepared = vault.prepare(scope, grant)
        pending = vault.prepare(scope, grant)
        with vault.process(*vault.prepare_args(scope, grant), pause="custody-preparing") as worker:
            stopped(worker)
            reap(worker, signal.SIGKILL)
        request = {"op": "accept", **vault.checkpoint(scope, grant, prepared, {"set": "saved"})}
        if pause:
            with vault.process("custody:request", encoded(request)) as client:
                stopped(owner)
                assert client.poll() is None
                kinds = ["activate"] + (["accept"] if accepted else [])
                vault.verify(scope, kinds, unheaded=fault == "custody-decision-installed")
                reap(owner, signal.SIGKILL)
                out, err = client.communicate(timeout=10)
                assert client.returncode != 0 and not out and "frame" in err
        else:
            vault.submit("accept", error="outcome uncertain", **{k: v for k, v in request.items() if k != "op"})
            assert vault.submit("status")["uncertain"]
            vault.submit("collect", error="uncertain", kind="uncertain")
            vault.submit("inspect", scope=scope, error="uncertain")
            vault.verify(scope, ["activate"] + (["accept"] if accepted else []), unheaded=accepted)
    with vault.authority(pause="custody-startup-before-invalidation", starting=True) as recovering:
        stopped(recovering)
        competitor = vault.cli("custody:serve", "--proof", check=False)
        assert competitor.returncode != 0 and "exclusive custody authority" in competitor.stderr
        collect = vault.cli("custody:request", '{"op":"collect"}', check=False)
        assert collect.returncode != 0
        assert (vault.journal / "prepared" / pending["id"]).is_dir()
        reap(recovering, signal.SIGKILL)
    with vault.authority():
        route = vault.submit("inspect", scope=scope)
        assert route["live_grant"] is None and route["last_active_grant"] == grant
        assert not vault.submit("status")["uncertain"]
        assert route["accepted"] == int(accepted)
        assert route["continuation"] == ("saved" if accepted else None)
        assert vault.submit("collect") == {"removed": 2 if accepted else 3}
        events = vault.verify(scope, ["activate"] + (["accept"] if accepted else []))
        receipt = vault.submit("receipt", scope=scope, key=KEY)
        assert receipt == (events[-1]["accepted"]["receipt"] if accepted else None)
        vault.submit("accept", error="Stale", **vault.checkpoint(scope, grant, prepared))
    print(f"{fault}: {'accepted prefix recovered' if accepted else 'no acceptance recovered'}, obsolete grant fenced and cleanup verified")


def cancel_during_verification(vault):
    scope = str(uuid4())
    path = vault.root.parent / "verify.sock"
    vault.env["STASHD_CUSTODY_VERIFICATION_GATE"] = str(path)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as gate:
        gate.bind(str(path))
        gate.listen(1)
        gate.settimeout(5)
        with vault.authority():
            grant = vault.submit("activate", **vault.activation(scope))
            prepared = vault.prepare(scope, grant)
            command = {"op": "accept", **vault.checkpoint(scope, grant, prepared)}
            with vault.process("custody:request", encoded(command)) as worker:
                waiting, _ = gate.accept()
                with waiting:
                    vault.submit("collect", error="temporarily unavailable")
                    vault.submit("cancel", scope=scope, expected_epoch=1)
                    vault.verify(scope, ["activate", "cancel"])
                    waiting.sendall(b"x")
                    out, err = worker.communicate(timeout=5)
                    assert worker.returncode == 0, err
                    assert "cancelled" in json.loads(out)["error"]
            assert vault.submit("receipt", scope=scope, key=KEY) is None
            assert vault.submit("collect") == {"removed": 1}
            vault.verify(scope, ["activate", "cancel"])
    print("Verified payload paused outside serialized decision; cleanup blocked, cancellation won and final grant check refused acceptance")


def lost_reply_to_live_authority(vault):
    scope = str(uuid4())
    with vault.authority(pause="custody-before-reply") as owner:
        grant = vault.submit("activate", **vault.activation(scope))
        prepared = vault.prepare(scope, grant)
        checkpoint = vault.checkpoint(scope, grant, prepared, {"set": "known"})
        with vault.process("custody:request", encoded({"op": "accept", **checkpoint})) as client:
            stopped(owner)
            assert client.poll() is None
            _, event = vault.verify(scope, ["activate", "accept"])
            reap(client, signal.SIGKILL)
        owner.send_signal(signal.SIGCONT)
        assert vault.submit("accept", **checkpoint) == event["accepted"]["receipt"]
        assert vault.submit("inspect", scope=scope)["continuation"] == "known"
        vault.verify(scope, ["activate", "accept"])
    with vault.authority(pause="custody-startup-invalidated", starting=True) as recovering:
        stopped(recovering)
        incarnation, _ = envelope(vault.journal / "incarnation.json")
        assert incarnation["id"] != grant["incarnation"]
        assert vault.cli("custody:request", '{"op":"status"}', check=False).returncode != 0
        reap(recovering, signal.SIGKILL)
    with vault.authority():
        assert vault.submit("status")["incarnation"] != incarnation["id"]
        assert vault.submit("inspect", scope=scope)["live_grant"] is None
        assert vault.submit("receipt", scope=scope, key=KEY) == event["accepted"]["receipt"]
    print("Client died before reply; exact replay returned original receipt under live grant. Restart during invalidation preserved it.")


def corrupt_evidence(vault, fault):
    scope = str(uuid4())
    with vault.authority():
        grant = vault.submit("activate", **vault.activation(scope))
        prepared = vault.prepare(scope, grant)
        vault.submit("accept", **vault.checkpoint(scope, grant, prepared))
        vault.verify(scope, ["activate", "accept"])
    directory = vault.journal / "prepared" / prepared["id"]
    payload = directory / "payload"
    record = vault.journal / "scopes" / scope / "00000000000000000002.json"
    if fault == "missing-payload":
        payload.unlink()
    elif fault == "damaged-payload":
        payload.chmod(0o600)
        payload.write_bytes(bytes(len(PAYLOAD)))
        payload.chmod(0o400)
    elif fault == "missing-decision":
        record.unlink()
    elif fault == "missing-scope":
        shutil.rmtree(record.parent)
    else:
        body, _ = envelope(record)
        body["event"]["accepted"]["receipt"]["id"] = str(uuid4())
        body = encoded(body)
        record.chmod(0o600)
        record.write_text(encoded({"body": body, "sha512": sha512(body.encode())}))
        record.chmod(0o400)
        head = vault.journal / "scopes" / f"{scope}.head.json"
        head.chmod(0o600)
        body = encoded({"sequence": 2, "sha512": sha512(body.encode())})
        head.write_text(encoded({"body": body, "sha512": sha512(body.encode())}))
        head.chmod(0o400)
    with vault.authority():
        assert vault.submit("status")["quarantined_scopes"] == 1
        vault.submit("inspect", scope=scope, error="quarantined", kind="integrity")
        vault.submit("activate", **vault.activation(scope, epoch=1), error="quarantined")
        vault.submit("collect", error="accepted prefix")
        assert directory.exists()
        assert vault.submit("activate", **vault.activation(str(uuid4())))["epoch"] == 1
    print(f"{fault}: scope quarantined; cleanup refused and other scope remained available")


def without_sql(folder, binary):
    with ExitStack() as processes:
        with database() as (url, sql):
            assert sql("SELECT 1") == "1"
            vault = Vault(folder, binary, url)
            scope = str(uuid4())
            owner = processes.enter_context(vault.authority())
            grant = vault.submit("activate", **vault.activation(scope))
        assert run("psql", url, "-c", "SELECT 1", check=False).returncode != 0
        assert owner.poll() is None
        prepared = vault.prepare(scope, grant)
        receipt = vault.submit("accept", **vault.checkpoint(scope, grant, prepared))
        vault.submit("settle", scope=scope, grant=grant, watermark=receipt["sequence"], outcome="complete")
        vault.verify(scope, ["activate", "accept", "settle"])
    with vault.authority():
        assert vault.submit("receipt", scope=scope, key=KEY) == receipt
        assert vault.submit("inspect", scope=scope)["settlement"]["watermark"] == receipt["sequence"]
    print("PostgreSQL stopped underneath live authority; accepted, settled and recovered with PostgreSQL unreachable")


def aggregate_limits(vault, byte_limit=False):
    scope = str(uuid4())
    if byte_limit:
        vault.env["STASHD_CUSTODY_MAX_BYTES"] = str(2 * (131072 + len(PAYLOAD)))
    else:
        vault.env["STASHD_CUSTODY_MAX_ENTRIES"] = "2"
    with vault.authority():
        grant = vault.submit("activate", **vault.activation(scope))
        with ThreadPoolExecutor(max_workers=6) as pool:
            responses = list(pool.map(lambda _: vault.cli(*vault.prepare_args(scope, grant), check=False), range(6)))
        staged = [json.loads(result.stdout) for result in responses if result.returncode == 0]
        assert len(staged) == 2
        limit = "byte limit" if byte_limit else "entry limit"
        assert all(limit in result.stderr for result in responses if result.returncode != 0)
        receipt = vault.submit("accept", **vault.checkpoint(scope, grant, staged[0]))
        vault.submit("cancel", scope=scope, expected_epoch=1)
        # An older installation may already exceed the new limit.
        for _ in range(140):
            (vault.journal / "prepared" / f".partial-{uuid4()}").mkdir(mode=0o700)
        assert vault.submit("collect") == {"removed": 128}
        assert vault.submit("collect") == {"removed": 13}
        assert vault.submit("collect") == {"removed": 0}
        assert vault.submit("receipt", scope=scope, key=KEY) == receipt
        assert len(list((vault.journal / "prepared").iterdir())) == 1
        successor = vault.submit("activate", **vault.activation(scope, epoch=1))
        vault.prepare(scope, successor)
        vault.verify(scope, ["activate", "accept", "cancel", "activate"])
    print(f"Aggregate {limit}: six independent preparations contended; bounded collection retained accepted bytes")


def control_under_saturation(vault):
    path = vault.root.parent / "saturation-gate.sock"
    vault.env["STASHD_CUSTODY_VERIFICATION_GATE"] = str(path)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as gate, ExitStack() as stack:
        gate.bind(str(path))
        gate.listen(2)
        gate.settimeout(5)
        stack.enter_context(vault.authority())
        pending = []
        for _ in range(2):
            scope = str(uuid4())
            grant = vault.submit("activate", **vault.activation(scope))
            prepared = vault.prepare(scope, grant)
            command = {"op": "accept", **vault.checkpoint(scope, grant, prepared)}
            process = stack.enter_context(vault.process("custody:request", encoded(command)))
            waiting = stack.enter_context(gate.accept()[0])
            pending.append((scope, grant, process, waiting))
        measurements = []
        for scope, grant, _, _ in pending:
            for op, params in [
                ("status", {}),
                ("renew", {"scope": scope, "grant": grant, "lease_ms": 60_000}),
                ("cancel", {"scope": scope, "expected_epoch": 1}),
            ]:
                start = time.perf_counter()
                vault.submit(op, **params)
                measurements.append((time.perf_counter() - start) * 1000)
        assert max(measurements) < 2000, measurements
        for scope, grant, process, waiting in pending:
            waiting.sendall(b"x")
            out, err = process.communicate(timeout=5)
            assert process.returncode == 0, err
            assert json.loads(out)["failure"]["kind"] == "cancelled"
            vault.verify(scope, ["activate", "renew", "cancel"])
        print(f"Two verification slots saturated; status, renew and cancel took {min(measurements):.1f}–{max(measurements):.1f} ms including CLI startup")


def bounded_descriptors(vault):
    scopes = [str(uuid4()) for _ in range(64)]
    prior = resource.getrlimit(resource.RLIMIT_NOFILE)
    resource.setrlimit(resource.RLIMIT_NOFILE, (40, prior[1]))
    try:
        with vault.authority() as authority:
            for scope in scopes:
                vault.submit("activate", **vault.activation(scope))
            assert len(list(Path(f"/proc/{authority.pid}/fd").iterdir())) < 40
        with vault.authority():
            status = vault.submit("status")
            assert status["recovery"]["scopes"] == len(scopes) and status["quarantined_scopes"] == 0
            for scope in (scopes[0], scopes[-1]):
                assert vault.submit("inspect", scope=scope)["epoch"] == 1
    finally:
        resource.setrlimit(resource.RLIMIT_NOFILE, prior)
    print("64 scopes admitted and replayed with a 40-descriptor limit")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fault_binary", type=Path)
    parser.add_argument("--binary", type=Path, required=True, help="Build without fault/proof support")
    args = parser.parse_args()
    binary = args.fault_binary.resolve()
    with tempfile.TemporaryDirectory(prefix="custody-", dir=PROJECT / ".local") as name:
        root = Path(name)
        vault = Vault(root / "ordering", binary)
        reporter = json.loads(vault.cli("custody:capabilities").stdout)
        assert reporter["durability"] == "unqualified" and reporter["proof_mode_available"]
        assert vault.cli("custody:serve", check=False).returncode != 0
        normal = run(str(args.binary.resolve()), "custody:serve", "--proof", env=vault.env, check=False)
        assert normal.returncode != 0 and "qualification" in normal.stderr
        qualification = root / "mismatched-qualification.json"
        evidence = {"process_crash": "fixture", "simulated_storage_failure": "fixture",
                    "abrupt_host_restart": "fixture"}
        qualification.write_text(encoded({"profile": reporter["profile"] | {"host": "wrong"}, **evidence}))
        qualification.chmod(0o600)
        assert "does not match" in vault.cli("custody:serve", "--qualification", str(qualification), check=False).stderr
        qualification.write_text(encoded({"profile": reporter["profile"], "restart_evidence": "legacy fixture"}))
        assert vault.cli("custody:serve", "--qualification", str(qualification), check=False).returncode != 0
        qualification.write_text(encoded({"profile": reporter["profile"], **evidence}))
        assert "Fault-injection builds cannot serve qualified" in vault.cli(
            "custody:serve", "--qualification", str(qualification), check=False,
        ).stderr
        assert not vault.journal.exists()
        refused = vault.cli("custody:serve", "--proof", check=False, extra={"STASHD_CUSTODY_VERIFICATIONS": "0"})
        assert refused.returncode != 0 and "STASHD_CUSTODY_VERIFICATIONS" in refused.stderr
        assert not vault.journal.exists()
        shared = Vault(root / "shared-metadata", binary)
        (shared.root / "identity.json").chmod(0o664)
        refused = shared.cli("custody:serve", "--proof", check=False)
        assert refused.returncode != 0 and "confined to the service account" in refused.stderr
        with tempfile.TemporaryDirectory(prefix="custody-unsupported-", dir="/dev/shm") as volatile:
            unsupported = Vault(Path(volatile) / "vault", binary)
            error = unsupported.cli("custody:serve", "--proof", check=False)
            assert error.returncode != 0 and "Unsupported custody mount" in error.stderr
            assert not unsupported.journal.exists()
        print("Implicit fault mode, mismatched claims, proof-disabled and volatile storage startup: refused")

        ownership_and_order(vault)
        error = run(str(args.binary.resolve()), "custody:serve", env=vault.env, check=False)
        assert error.returncode != 0 and "durability profile differs" in error.stderr
        qualification.write_text(encoded({"profile": reporter["profile"], **evidence}))
        error = run(str(args.binary.resolve()), "custody:serve", "--qualification", str(qualification),
                    env=vault.env, check=False)
        assert error.returncode != 0 and "durability profile differs" in error.stderr
        stale_and_cleanup(Vault(root / "stale", binary))
        limited = Vault(root / "scope-limit", binary)
        limited.env["STASHD_CUSTODY_MAX_SCOPES"] = "2"
        scopes = [str(uuid4()), str(uuid4())]
        with limited.authority():
            for scope in scopes:
                limited.submit("activate", **limited.activation(scope))
            limited.submit("activate", **limited.activation(str(uuid4())), error="scope limit", kind="capacity")
        limited.env["STASHD_CUSTODY_MAX_SCOPES"] = "1"
        with limited.authority():
            for scope in scopes:
                assert limited.submit("inspect", scope=scope)["epoch"] == 1
        aggregate_limits(Vault(root / "entry-limit", binary))
        aggregate_limits(Vault(root / "byte-limit", binary), byte_limit=True)
        bounded_descriptors(Vault(root / "descriptor-limit", binary))
        control_under_saturation(Vault(root / "saturated", binary))
        cancel_during_verification(Vault(root / "verification-race", binary))
        lost_reply_to_live_authority(Vault(root / "client-loss", binary))
        for fault, accepted, pause in (
            ("journal-file-sync", False, False),
            ("journal-directory-sync", True, False),
            ("custody-decision-staged", False, True),
            ("custody-decision-installed", True, True),
            ("custody-before-reply", True, True),
        ):
            decision_fault(Vault(root / fault, binary), fault, accepted, pause=pause)
        for fault in ("missing-payload", "damaged-payload", "missing-decision", "missing-scope", "contradictory-receipt"):
            corrupt_evidence(Vault(root / fault, binary), fault)
        without_sql(root / "postgres-loss", binary)


if __name__ == "__main__":
    main()
