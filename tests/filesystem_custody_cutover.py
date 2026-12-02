"""Crash real Filesystem acquisitions and independently inspect custody and OCFL."""

import argparse
import json
from pathlib import Path
import signal
import socket
import tempfile

from acceptance import PROJECT, await_state, database, run, snapshot
from acquisition_acceptance import abort_uncommitted_seal
from custody_acceptance import Vault, envelope, reap, sha512, stopped
from publication_acceptance import object_path, physical
from transaction_acceptance import journal


def call(vault, *args):
    return json.loads(vault.cli(*args).stdout)


def fixture(vault, sql, name):
    source = vault.root.parent / name
    source.mkdir()
    payload = source / "file"
    data = b"\xffcustody " + name.encode()
    payload.write_bytes(data)
    input_id = call(vault, "input:create", "filesystem", str(source))["id"]
    return schedule(vault, sql, input_id), payload, data, input_id


def schedule(vault, sql, input_id):
    discovery = call(vault, "input:discover", input_id)["run_id"]
    call(vault, "operations:work")
    assignment = call(vault, "input:acquire", discovery)["assignment_id"]
    transaction = sql(f"SELECT transaction_id FROM acquisitions WHERE assignment_id='{assignment}'")
    return assignment, transaction


def decisions(vault, scope, kinds=None):
    records = []
    previous = None
    directory = vault.journal / "scopes" / scope
    for index, path in enumerate(sorted(directory.glob("[0-9]*.json")), 1):
        record, digest = envelope(path)
        assert (record["sequence"], record["previous"], record["scope"], record["vault"]) == (
            index, previous, scope, vault.identity,
        )
        previous = digest
        records.append(record["event"])
    if kinds is not None:
        assert [decision["kind"] for decision in records] == kinds, records
    assert envelope(directory.with_name(f"{scope}.head.json"))[0] == {
        "sequence": len(records), "sha512": previous,
    }
    return records


def prepared_path(vault, accepted):
    return vault.journal / "prepared" / accepted["accepted"]["prepared"]["id"]


def accepted_bytes(vault, scope, data, outcomes=("activate", "accept")):
    accepted = decisions(vault, scope, list(outcomes))[1]
    assert accepted["capture"]["kind"] == "filesystem"
    assert accepted["accepted"]["receipt"]["key"] == {"asset": "original", "component": "data.bin"}
    assert accepted["accepted"]["receipt"]["evidence"]["digest"] == sha512(data)
    assert (prepared_path(vault, accepted) / "payload").read_bytes() == data
    return accepted


def receipt(vault, assignment):
    return call(vault, "operations:status", assignment)["demands"][0]["result"]


def preserved(vault, scope, assignment, data, accepted):
    result = receipt(vault, assignment)
    assert result["transaction_id"] == scope and result["status"] == "preserved", result
    pin = result["item"]
    item = call(vault, "item:inspect", pin["object_id"], pin["version"])
    assert item["metadata"]["stashd.custody.capture"]["receipt"] == accepted["accepted"]["receipt"]["id"]
    [asset] = item["pins"]
    for record in (pin, asset):
        physical(vault.root, record["object_id"], record["version"])
    assert (object_path(vault.root, asset["object_id"]) / asset["version"] / "content/data.bin").read_bytes() == data
    assert decisions(vault, scope, ["activate", "accept", "release"])[-1]["published"] == result
    assert not prepared_path(vault, accepted).exists()
    assert not list(journal(vault.root, scope).glob("custody-[0-9]*"))
    return result, asset


def restart_fault(vault, sql, point):
    (assignment, scope), source, data, _ = fixture(vault, sql, point)
    with vault.authority(pause=point) as authority, vault.process("operations:work") as worker:
        stopped(authority)
        if point == "custody-release-unlinked":
            accepted = decisions(vault, scope, ["activate", "accept", "release"])[1]
            assert list((vault.journal / "prepared").glob(".discard-*"))
        else:
            outcomes = ("activate", "accept", "release") if point == "custody-release-authorized" else ("activate", "accept")
            accepted = accepted_bytes(vault, scope, data, outcomes)
        assert receipt(vault, assignment) is None
        if point == "transaction-asset-verified":
            assert len(list(vault.root.glob("*/*/*/inventory.json"))) >= 1
            assert not (journal(vault.root, scope) / "complete.json").exists()
        source.unlink()
        reap(authority, signal.SIGKILL)
        worker.communicate(timeout=15)
    with vault.authority():
        vault.cli("input:reconcile-acquisition", assignment)
        result, _ = preserved(vault, scope, assignment, data, accepted)
        before = snapshot(vault.root)
        vault.cli("input:reconcile-acquisition", assignment)
        assert result == receipt(vault, assignment) and before == snapshot(vault.root)
    print(f"{point}: source-offline recovery to one exact publication and release")


def cancel_and_source_change(vault, sql):
    (assignment, scope), source, _, _ = fixture(vault, sql, "source-modified")
    with vault.authority(), vault.process("operations:work", pause="custody-preparing") as worker:
        stopped(worker)
        source.write_bytes(b"changed plus more bytes")
        worker.send_signal(signal.SIGCONT)
        worker.communicate(timeout=10)
        assert receipt(vault, assignment) is None
        decisions(vault, scope, ["activate", "revoke"])
        assert vault.submit("inspect", scope=scope)["accepted"] == 0

    (assignment, scope), _, _, input_id = fixture(vault, sql, "cancel-before")
    path = vault.root.parent / "cancel-gate"
    vault.env["STASHD_CUSTODY_VERIFICATION_GATE"] = str(path)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as gate:
        gate.bind(str(path))
        gate.listen()
        gate.settimeout(10)
        with vault.authority(), vault.process("operations:work") as worker, gate.accept()[0] as verifying:
            vault.cli("operations:cancel", assignment)
            assert call(vault, "operations:status", assignment)["state"] == "cancelled"
            assert worker.poll() is None
            verifying.sendall(b"x")
            worker.communicate(timeout=10)
            decisions(vault, scope, ["activate", "stop"])
            assert not journal(vault.root, scope).exists()
    vault.env.pop("STASHD_CUSTODY_VERIFICATION_GATE")
    discovery = sql(f"SELECT run_id FROM acquisitions WHERE assignment_id='{assignment}'")
    status = call(vault, "input:admission", discovery)
    assert status["status"] == "cancelled" and status["cancelled"] == 1 and status["outstanding"] == 0
    assert call(vault, "input:acquisitions", discovery)["items"][0]["status"] == "cancelled"
    with vault.authority():
        followup, next_scope = schedule(vault, sql, input_id)
        assert followup != assignment and next_scope != scope
        call(vault, "operations:work")
        assert receipt(vault, followup)["status"] == "preserved"

    (assignment, scope), source, data, _ = fixture(vault, sql, "cancel-after")
    with vault.authority(), vault.process("operations:work", pause="acquisition-custody-accepted") as worker:
        stopped(worker)
        accepted = accepted_bytes(vault, scope, data)
        source.unlink()
        vault.cli("operations:cancel", assignment)
        assert call(vault, "operations:status", assignment)["state"] == "completed"
        reap(worker, signal.SIGKILL)
        preserved(vault, scope, assignment, data, accepted)
    print("Source modification rejected; cancellation wins before acceptance and preserves settled capture afterwards")


def rollback_projection(vault, sql, container):
    (assignment, scope), source, data, input_id = fixture(vault, sql, "projection-gap")
    with vault.authority(), vault.process("operations:work", pause="acquisition-custody-accepted") as worker:
        stopped(worker)
        source.unlink()
        accepted = accepted_bytes(vault, scope, data)
        run("podman", "pause", container)
        try:
            worker.send_signal(signal.SIGCONT)
            await_state(lambda: (journal(vault.root, scope) / "custody-release.json").exists()
                        and not prepared_path(vault, accepted).exists())
            reap(worker, signal.SIGKILL)
        finally:
            run("podman", "unpause", container)
        assert receipt(vault, assignment) is None
        vault.cli("input:reconcile-acquisition", assignment)
        item, asset = preserved(vault, scope, assignment, data, accepted)
        source.write_bytes(data)
        unchanged, second = schedule(vault, sql, input_id)
        call(vault, "operations:work")
        assert receipt(vault, unchanged)["status"] == "unchanged"
        assert receipt(vault, unchanged)["item"] == item["item"] and not journal(vault.root, second).exists()
        source.write_bytes(b"next generation")
        changed, third = schedule(vault, sql, input_id)
        call(vault, "operations:work")
        current = receipt(vault, changed)
        assert current["item"]["object_id"] == item["item"]["object_id"]
        assert current["item"]["version"] == "v2" and current["transaction_id"] == third
        assert (object_path(vault.root, asset["object_id"]) / "v1/content/data.bin").read_bytes() == data
        assert call(vault, "item:inspect", item["item"]["object_id"], "v1")["pins"] == [asset]
    print("Publication during PostgreSQL outage, rebuild, unchanged rescan and historical exact pins: passed")


def stale_and_damaged(vault, sql):
    (assignment, scope), _, data, _ = fixture(vault, sql, "stale-worker")
    with vault.authority() as authority, vault.process("operations:work", pause="custody-preparing") as old:
        stopped(old)
        reap(authority, signal.SIGKILL)
        sql(f"""UPDATE attempts SET lease_until=clock_timestamp() - interval '1 second'
                WHERE demand_id IN (SELECT id FROM demands WHERE assignment_id='{assignment}')""")
        with vault.authority():
            call(vault, "operations:work")
            old.send_signal(signal.SIGCONT)
            old.communicate(timeout=15)
            records = decisions(vault, scope, ["activate","activate","accept","release"])
            assert records[2]["accepted"]["prepared"]["request"]["grant"]["epoch"] == 2
            item = receipt(vault, assignment)["item"]
            [pin] = call(vault, "item:inspect", item["object_id"], item["version"])["pins"]
            assert (object_path(vault.root, pin["object_id"]) / "v1/content/data.bin").read_bytes() == data
            assert vault.submit("collect")["removed"] >= 1
            assert not list((vault.journal / "prepared").iterdir())

    (assignment, scope), _, data, _ = fixture(vault, sql, "damaged-retained")
    with vault.authority(), vault.process("operations:work", pause="acquisition-custody-accepted") as worker:
        stopped(worker)
        accepted = accepted_bytes(vault, scope, data)
        reap(worker, signal.SIGKILL)
    (prepared_path(vault, accepted) / "payload").unlink()
    with vault.authority():
        vault.submit("inspect", scope=scope, error="quarantined", kind="integrity")
        refusal = vault.cli("input:reconcile-acquisition", assignment, check=False)
        assert refusal.returncode != 0 and receipt(vault, assignment) is None
        assert not journal(vault.root, scope).exists()
    print("A live old Attempt could not alter successor custody; missing accepted bytes quarantined without publication")


def release_refusals(vault, sql):
    (assignment, scope), source, data, _ = fixture(vault, sql, "archive-sync-failure")
    with vault.authority(fail="archive-sync-before-release"):
        call(vault, "operations:work")
        accepted = accepted_bytes(vault, scope, data)
        assert (journal(vault.root, scope) / "complete.json").exists()
        assert receipt(vault, assignment) is None
        refused = vault.cli("vault:release-custody", scope, check=False)
        assert refused.returncode != 0 and "must go through Vault custody" in refused.stderr
        assert not (journal(vault.root, scope) / "custody-release.json").exists()
        source.unlink()
    with vault.authority():
        vault.cli("input:reconcile-acquisition", assignment)
        _, pin = preserved(vault, scope, assignment, data, accepted)
    (object_path(vault.root, pin["object_id"]) / pin["version"] / "content/data.bin").write_bytes(b"damaged archive")
    with vault.authority():
        vault.submit("inspect", scope=scope, error="quarantined", kind="integrity")
        assert vault.cli("input:reconcile-acquisition", assignment, check=False).returncode != 0
    print("Archive sync failure withheld release; damaged exact replacement quarantined on replay")


def legacy_rollback(vault, sql, legacy):
    (assignment, scope), _, data, _ = fixture(vault, sql, "legacy-seal")
    current = vault.binary
    vault.binary = legacy
    try:
        with vault.process("operations:work", pause="transaction-candidate-sealed") as worker:
            stopped(worker)
            sealed = journal(vault.root, scope)
            assert (sealed / "custody-0").read_bytes() == data
            digest = (sealed / "candidate.sha512").read_text()
            assert digest == sha512((sealed / "candidate.json").read_bytes())
            abort_uncommitted_seal(sql, worker)
    finally:
        vault.binary = current
    with vault.authority():
        refuse = vault.cli("input:reconcile-acquisition", assignment, check=False)
        assert refuse.returncode != 0 and "Ambiguous legacy acquisition seal" in refuse.stderr
        refuse = vault.cli("vault:recover-transaction", scope, check=False)
        assert refuse.returncode != 0 and "Ambiguous legacy acquisition seal" in refuse.stderr
        assert (sealed / "custody-0").read_bytes() == data and not (sealed / "plan.json").exists()
        audit = [json.loads(line) for line in vault.cli("vault:audit-transactions").stdout.splitlines()]
        assert any(row.get("transaction_id") == scope and row["state"] == "ambiguous_legacy_acquisition"
                   and row["candidate_sha512"] == digest for row in audit)
        vault.cli("vault:retain-legacy-acquisition", scope, digest, "--quiesced")
        retained = sealed.parent / "retained-legacy" / sealed.name
        assert (retained / "custody-0").read_bytes() == data
        sql(f"""UPDATE attempts SET lease_until=clock_timestamp() - interval '1 second'
                WHERE demand_id IN (SELECT id FROM demands WHERE assignment_id='{assignment}')""")
        assert call(vault, "operations:work")["assignment_id"] == assignment
        events = decisions(vault, scope, ["activate", "accept", "release"])
        preserved(vault, scope, assignment, data, events[1])
        assert (retained / "custody-0").read_bytes() == data
        audit = [json.loads(line) for line in vault.cli("vault:audit-transactions").stdout.splitlines()]
        assert any(row.get("transaction_id") == scope and row["state"] == "retained_legacy"
                   and row["candidate_sha512"] == digest for row in audit)
    print("Old SQL rollback reproduced; replacement contained the exact seal, retained it, and recaptured with a grant")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("legacy_binary", type=Path)
    args = parser.parse_args()
    lifecycle = {}
    with tempfile.TemporaryDirectory(prefix="filesystem-cutover-", dir=PROJECT / ".local") as folder:
        with database(lifecycle=lifecycle) as (url, sql):
            vault = Vault(Path(folder) / "vault", args.binary.resolve(), url)
            vault.cli("migrate", "--force")
            for point in ("custody-before-reply", "transaction-asset-verified", "transaction-item-published",
                          "custody-before-release-authorization", "custody-release-authorized", "custody-release-unlinked"):
                restart_fault(vault, sql, point)
            cancel_and_source_change(vault, sql)
            rollback_projection(vault, sql, lifecycle["container"])
            legacy_rollback(vault, sql, args.legacy_binary.resolve())
            stale_and_damaged(vault, sql)
            release_refusals(vault, sql)


if __name__ == "__main__":
    main()
