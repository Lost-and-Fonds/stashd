"""Observe exact SDK and wire-peer artifacts after real custody handoff and restart."""

import argparse
import hashlib
import json
from pathlib import Path
import shutil
import signal
import tempfile

import acceptance
from acceptance import PROJECT, child, cli, database, reply, snapshot
from acquisition_acceptance import abort_uncommitted_seal
from discovery_acceptance import pages
from plugin_acceptance import copy_sdk
from publication_acceptance import object_path, php, physical, stopped_at
from custody_acceptance import Vault, reap, sha512, stopped
from filesystem_custody_cutover import decisions, prepared_path


def contract(workspace, sdk, reference, authority, legacy_binary, sql, exercise_quota):
    store, vault = workspace / "store", authority.root
    fault_binary = authority.binary
    store.mkdir(mode=0o700)
    authority.env["STASHD_PLUGIN_ROOT"] = str(store)
    env = authority.env
    cli(env, "migrate", "--force")
    installed = workspace / "sdk"
    copy_sdk(sdk, installed)
    pin = reply(env, "plugin:install", str(installed))["revision"]

    def discover(plugin, revision, source):
        configured = reply(env, "input:create-external", plugin, revision, "input", source)
        run = reply(env, "input:discover", configured["id"])["run_id"]
        reply(env, "operations:work")
        assert len(pages(env, "input:discoveries", run)) == 1
        return run

    def ledger(run):
        return sql(f"SELECT assignment_id || '/' || transaction_id FROM acquisitions WHERE run_id='{run}'").split("/")

    def archive(run, revision, data, outcome):
        row, = pages(env, "input:acquisitions", run)
        result = row["result"]
        item = result["item"]["object_id"]
        assert result["item"]["version"] == "v1"
        item_path = object_path(vault, item)
        record = json.loads((item_path / "v1/content/item.json").read_text())
        saved = record["metadata"]["stashd.external.acquisition"]
        assert saved["binding"]["revision"] == revision and saved["binding"]["run_id"] == run
        assert saved["outcome"] == outcome
        assert php(reference, vault, "item:inspect", item, "v1")["metadata"]["stashd.external.acquisition"] == saved
        physical(vault, item, "v1")
        expected = data if isinstance(data, list) else [data] if data is not None else []
        assert len(saved["artifacts"]) == len(record["pins"]) == len(expected)
        for artifact, payload in zip(saved["artifacts"], expected):
            asset = next(pin for pin in record["pins"]
                         if reply(env, "asset:inspect", pin["object_id"], pin["version"])["asset_key"] == artifact["asset_key"])
            assert asset["version"] == "v1"
            assert artifact["descriptor"]["size-bytes"] == str(len(payload))
            assert "reference" not in artifact["descriptor"]
            asset_id = asset["object_id"]
            physical(vault, asset_id, "v1")
            assert (object_path(vault, asset_id) / "v1/content/data.bin").read_bytes() == payload
            php(reference, vault, "asset:inspect", asset_id, "v1")
        assert row["status"] == ("preserved" if outcome == "complete" else "partial")
        _, transaction = ledger(run)
        events = decisions(authority, transaction)
        accepted, release = events[-2:]
        assert [event["kind"] for event in events].count("accept") == 1
        assert accepted["capture"] == {"kind": "legacy-v019", "partial": outcome != "complete"}
        assert release["kind"] == "release" and release["published"] == result
        assert not prepared_path(authority, accepted).exists()

    run = discover("minimal-input", pin, "fixture:binary")
    first = reply(env, "input:acquire", run)
    assignment, transaction = ledger(run)
    assert first["assignment_id"] == assignment
    before = set(vault.glob("*/*/*/inventory.json"))
    alternate = installed / "input.php"
    alternate.write_text(alternate.read_text().replace(r'\x80A', r'\x80B'))
    assert reply(env, "plugin:install", str(installed))["revision"] != pin
    (store / pin).rename(workspace / "offline")
    reply(env, "operations:work")
    assert reply(env, "input:admission", run)["failed"] == 1
    assert set(vault.glob("*/*/*/inventory.json")) == before
    (workspace / "offline").rename(store / pin)
    resumed = reply(env, "input:acquire", run)["assignment_id"]
    assert resumed != assignment and ledger(run) == [resumed, transaction]
    journal = vault / "extensions/stashd-transactions" / hashlib.sha256(transaction.encode()).hexdigest()
    with stopped_at(legacy_binary, env, ["operations:work"], "transaction-candidate-sealed") as worker:
        assert (journal / "custody-0").read_bytes() == b"\x00\xff\x80A"
        assert (journal / "candidate.sha512").read_text() == hashlib.sha512((journal / "candidate.json").read_bytes()).hexdigest()
        assert not (journal / "plan.json").exists() and not list(vault.glob("*/*/*/inventory.json"))
        before_rollback = snapshot(vault)
        abort_uncommitted_seal(sql, worker)
        assert snapshot(vault) == before_rollback
        assert reply(env, "input:admission", run)["settled"] == 0
    refused = cli(env, "input:reconcile-acquisition", resumed, check=False)
    assert refused.returncode != 0 and "Ambiguous legacy acquisition seal" in refused.stderr
    refused = cli(env, "vault:recover-transaction", transaction, check=False)
    assert refused.returncode != 0 and "Ambiguous legacy acquisition seal" in refused.stderr
    cli(env, "vault:retain-legacy-acquisition", transaction, (journal / "candidate.sha512").read_text(), "--quiesced")
    assert (journal.parent / "retained-legacy" / journal.name / "custody-0").read_bytes() == b"\x00\xff\x80A"
    sql(f"""
        UPDATE attempts SET lease_until=clock_timestamp() - interval '1 second'
        WHERE demand_id IN (SELECT id FROM demands WHERE assignment_id='{resumed}')
    """)
    with authority.process("operations:work", pause="acquisition-custody-accepted") as worker:
        stopped(worker)
        accepted = decisions(authority, transaction, ["activate", "revoke", "activate", "accept"])[-1]
        bundle = (prepared_path(authority, accepted) / "payload").read_bytes()
        assert bundle[-4:] == b"\x00\xff\x80A" and sha512(bundle) == accepted["accepted"]["receipt"]["evidence"]["digest"]
        assert not journal.exists() and reply(env, "input:admission", run)["settled"] == 0
        reap(worker, signal.SIGKILL)
    offline = {key: value for key, value in env.items() if key != "STASHD_PLUGIN_ROOT"}
    cli(offline, "input:reconcile-acquisition", resumed)
    archive(run, pin, b"\x00\xff\x80A", "complete")
    assert (journal / "complete.json").is_file() and not list(journal.glob("custody-[0-9]*"))
    stash = reply(env, "stash:create", "External archive")["id"]
    cli(env, "stash:input:attach", stash, sql(f"SELECT input_id FROM discovery_runs WHERE id='{run}'"))
    output = workspace / "broadcast"
    broadcast = reply(env, "broadcast:create", "filesystem", str(output))["id"]
    refused = cli(env, "stash:broadcast:select", stash, broadcast, check=False)
    assert refused.returncode != 0 and "explicit destination paths" in refused.stdout + refused.stderr
    assert sql("SELECT count(*) FROM broadcast_selections") == "0"
    print("External old SQL rollback contained; worker killed after journal acceptance; exact offline publication: passed", flush=True)

    package = workspace / "peer"
    package.mkdir()
    entry = package / "wire.php"
    shutil.copyfile(PROJECT / "tests/fixtures/discovery_peer.php", entry)
    entry.chmod(0o700)
    (package / "stashd-plugin.json").write_text(json.dumps({
        "id": "acquisition-peer", "version": "1", "contract": "stashd:plugin@0.19.0",
        "components": {"input": {"world": "input-world", "artifact": entry.name}},
    }))
    peer = reply(env, "plugin:install", str(package))["revision"]
    run = discover("acquisition-peer", peer, "acq-live-stale")
    reply(env, "input:acquire", run)
    assignment, transaction = ledger(run)
    bucket = hashlib.sha256(transaction.encode()).hexdigest()
    journals = vault / "extensions/stashd-transactions"
    journal = journals / bucket
    before = set(vault.glob("*/*/*/inventory.json"))
    with stopped_at(fault_binary, env, ["operations:work"], "custody-preparing") as stale:
        sql(f"""
            UPDATE attempts SET lease_until=clock_timestamp() - interval '1 second'
            WHERE demand_id IN (SELECT id FROM demands WHERE assignment_id='{assignment}')
        """)
        facts = authority.submit("inspect", scope=transaction)
        assert facts["accepted"] == 0 and not journal.exists()
        authority.submit("revoke", scope=transaction, grant=facts["live_grant"])
        assert set(vault.glob("*/*/*/inventory.json")) == before
        reply(env, "operations:work")
        stale.send_signal(signal.SIGCONT)
        stale.communicate(timeout=10)
        assert authority.submit("inspect", scope=transaction)["accepted"] == 1
    assert not list(journals.glob(f"{bucket}.preparing-*"))
    archive(run, peer, b"\x00\xff\x80A", "complete")
    print("Live revoked acquisition Attempt could stage privately but could not seal custody: passed", flush=True)

    before = set(vault.glob("*/*/*/inventory.json"))
    for case in ("forged", "unknown", "duplicate", "empty-deficiencies", "dropped", "invalid-byte", "error"):
        run = discover("acquisition-peer", peer, f"acq-{case}")
        reply(env, "input:acquire", run)
        reply(env, "operations:work")
        assert reply(env, "input:admission", run)["failed"] == 1, case
        if case == "invalid-byte":
            assert pages(env, "input:acquisitions", run)[0]["error"] == "Invalid WIT byte value"
        _, transaction = ledger(run)
        decisions(authority, transaction, ["activate", "revoke"])
        assert set(vault.glob("*/*/*/inventory.json")) == before
    if exercise_quota:
        run = discover("acquisition-peer", peer, "acq-quota")
        reply(env, "input:acquire", run)
        with child(env, "operations:work") as worker:
            _, stderr = worker.communicate(timeout=25)
            assert worker.returncode == 0, stderr
        error = pages(env, "input:acquisitions", run)[0]["error"]
        assert error == "External acquisition returned invalid-data", error
        _, transaction = ledger(run)
        decisions(authority, transaction, ["activate", "revoke"])
        assert set(vault.glob("*/*/*/inventory.json")) == before
        print("Frame-valid writes exhaust the staging quota; the poisoned writer admits no artifact: passed", flush=True)

    partial = {"tag": "partial", "value": [{"disposition": "unknown", "diagnostic": {
        "message": "Known gap\0", "evidence": [{"schema": "fixture", "json": '{"captured":false}'}],
    }}]}
    for case, data, outcome in (
        ("large", b"\x00\xff\x80A" + bytes([255]) * 200000, "complete"),
        ("complete-empty", None, "complete"),
        ("partial", b"\x00\xff\x80A", partial),
        ("partial-empty", None, partial),
        ("multiple", [b"\x00\xff\x80A", b"\x02\x03"], "complete"),
    ):
        run = discover("acquisition-peer", peer, f"acq-{case}")
        reply(env, "input:acquire", run)
        if case == "multiple":
            assignment, transaction = ledger(run)
            with authority.process("operations:work", pause="acquisition-custody-accepted") as worker:
                stopped(worker)
                _, accepted = decisions(authority, transaction, ["activate", "accept"])
                bundle = (prepared_path(authority, accepted) / "payload").read_bytes()
                size = int.from_bytes(bundle[8:16])
                assert bundle[:8] == b"STASHD19" and bundle[16 + size:] == b"".join(data)
                manifest = json.loads(bundle[16:16 + size])
                assert [artifact["descriptor"]["size-bytes"] for artifact in manifest["artifacts"]] == ["4", "2"]
                assert not (journals / hashlib.sha256(transaction.encode()).hexdigest()).exists()
                reap(worker, signal.SIGKILL)
            cli(offline, "input:reconcile-acquisition", assignment)
            before = snapshot(vault)
            cli(offline, "input:reconcile-acquisition", assignment)
            assert snapshot(vault) == before
        else:
            reply(env, "operations:work")
        status = reply(env, "input:admission", run)
        assert status["status"] == ("complete" if outcome == "complete" else "partial"), (
            case, status, pages(env, "input:acquisitions", run),
        )
        archive(run, peer, data, outcome)
    print("Wire peer: ranged sticky EOF, large inbound frames, opaque deficiencies, zero artifacts and whole-result rejection: passed", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("sdk", type=Path)
    parser.add_argument("php_reference", type=Path)
    parser.add_argument("fault_binary", type=Path)
    parser.add_argument("legacy_binary", type=Path)
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--exercise-quota", action="store_true", help="Use a release binary for the full 16 MiB write")
    args = parser.parse_args()
    local = PROJECT / ".local"
    local.mkdir(exist_ok=True)
    acceptance.BIN = (args.binary or args.fault_binary).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="external-acquisition-", dir=local) as folder:
        with database() as (url, sql):
            authority = Vault(Path(folder) / "vault", args.fault_binary.resolve(), url)
            with authority.authority():
                contract(Path(folder), args.sdk.resolve(), args.php_reference.resolve(),
                         authority, args.legacy_binary.resolve(), sql, args.exercise_quota)


if __name__ == "__main__":
    main()
