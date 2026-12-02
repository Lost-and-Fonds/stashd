"""Observe exact SDK and wire-peer artifacts after real custody handoff and restart."""

import argparse
import hashlib
import json
from pathlib import Path
import shutil
import signal
import tempfile

import acceptance
from acceptance import PROJECT, application, child, cli, database, reply, snapshot
from acquisition_acceptance import abort_uncommitted_seal
from discovery_acceptance import pages
from plugin_acceptance import copy_sdk
from publication_acceptance import object_path, php, physical, stopped_at


def contract(workspace, sdk, reference, fault_binary, url, sql, exercise_quota):
    store, vault = workspace / "store", workspace / "vault"
    store.mkdir(mode=0o700)
    vault.mkdir()
    env = {**application(vault, url), "STASHD_PLUGIN_ROOT": str(store)}
    cli(env, "migrate", "--force")
    reply(env, "vault:init")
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
        if data is not None:
            asset, = record["pins"]
            assert asset["version"] == "v1"
            assert saved["artifacts"][0]["descriptor"]["size-bytes"] == str(len(data))
            assert "reference" not in saved["artifacts"][0]["descriptor"]
            asset_id = asset["object_id"]
            physical(vault, asset_id, "v1")
            assert (object_path(vault, asset_id) / "v1/content/data.bin").read_bytes() == data
            php(reference, vault, "asset:inspect", asset_id, "v1")
        else:
            assert record["pins"] == [] and saved["artifacts"] == []
        assert row["status"] == ("preserved" if outcome == "complete" else "partial")

    run = discover("minimal-input", pin, "fixture:binary")
    first = reply(env, "input:acquire", run)
    assignment, transaction = ledger(run)
    assert first["assignment_id"] == assignment
    before = snapshot(vault)
    alternate = installed / "input.php"
    alternate.write_text(alternate.read_text().replace(r'\x80A', r'\x80B'))
    assert reply(env, "plugin:install", str(installed))["revision"] != pin
    (store / pin).rename(workspace / "offline")
    reply(env, "operations:work")
    assert reply(env, "input:admission", run)["failed"] == 1 and snapshot(vault) == before
    (workspace / "offline").rename(store / pin)
    resumed = reply(env, "input:acquire", run)["assignment_id"]
    assert resumed != assignment and ledger(run) == [resumed, transaction]
    journal = vault / "extensions/stashd-transactions" / hashlib.sha256(transaction.encode()).hexdigest()
    with stopped_at(fault_binary, env, ["operations:work"], "transaction-candidate-sealed") as worker:
        assert (journal / "custody-0").read_bytes() == b"\x00\xff\x80A"
        assert (journal / "candidate.sha512").read_text() == hashlib.sha512((journal / "candidate.json").read_bytes()).hexdigest()
        assert not (journal / "plan.json").exists() and not list(vault.glob("*/*/*/inventory.json"))
        before_rollback = snapshot(vault)
        abort_uncommitted_seal(sql, worker)
        assert snapshot(vault) == before_rollback
        assert reply(env, "input:admission", run)["settled"] == 0
    sql(f"""
        UPDATE attempts SET lease_until=clock_timestamp() - interval '1 second'
        WHERE demand_id IN (SELECT id FROM demands WHERE assignment_id='{resumed}')
    """)
    offline = env.copy()
    del offline["STASHD_PLUGIN_ROOT"]
    assert reply(offline, "operations:work")["assignment_id"] == resumed
    archive(run, pin, b"\x00\xff\x80A", "complete")
    assert (journal / "complete.json").is_file() and not list(journal.glob("custody-[0-9]*"))
    stash = reply(env, "stash:create", "External archive")["id"]
    cli(env, "stash:input:attach", stash, sql(f"SELECT input_id FROM discovery_runs WHERE id='{run}'"))
    output = workspace / "broadcast"
    broadcast = reply(env, "broadcast:create", "filesystem", str(output))["id"]
    refused = cli(env, "stash:broadcast:select", stash, broadcast, check=False)
    assert refused.returncode != 0 and "explicit destination paths" in refused.stdout + refused.stderr
    assert sql("SELECT count(*) FROM broadcast_selections") == "0"
    print("External Input seal retained after aborting open SQL checkpoint; exact pin rejection and offline replay: passed", flush=True)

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
    with stopped_at(fault_binary, env, ["operations:work"], "transaction-candidate-ready") as stale:
        sql(f"""
            UPDATE attempts SET lease_until=clock_timestamp() - interval '1 second'
            WHERE demand_id IN (SELECT id FROM demands WHERE assignment_id='{assignment}')
        """)
        with stopped_at(fault_binary, env, ["operations:work"], "transaction-candidate-ready") as current:
            assert len(list(journals.glob(f"{bucket}.preparing-*"))) == 2
            assert stale.poll() is None and current.poll() is None
            stale.send_signal(signal.SIGCONT)
            _, error = stale.communicate(timeout=5)
            assert stale.returncode != 0 and "no longer has publication authority" in error
            assert not journal.exists(), "Stale Attempt sealed custody while its successor was live"
            assert set(vault.glob("*/*/*/inventory.json")) == before
            current.send_signal(signal.SIGCONT)
            _, error = current.communicate(timeout=5)
            assert current.returncode == 0, error
    assert not list(journals.glob(f"{bucket}.preparing-*"))
    archive(run, peer, b"\x00\xff\x80A", "complete")
    print("Live revoked acquisition Attempt could stage privately but could not seal custody: passed", flush=True)

    before = snapshot(vault)
    for case in ("forged", "unknown", "duplicate", "empty-deficiencies", "dropped", "invalid-byte", "error"):
        run = discover("acquisition-peer", peer, f"acq-{case}")
        reply(env, "input:acquire", run)
        reply(env, "operations:work")
        assert reply(env, "input:admission", run)["failed"] == 1, case
        if case == "invalid-byte":
            assert pages(env, "input:acquisitions", run)[0]["error"] == "Invalid WIT byte value"
        assert snapshot(vault) == before
    if exercise_quota:
        run = discover("acquisition-peer", peer, "acq-quota")
        reply(env, "input:acquire", run)
        with child(env, "operations:work") as worker:
            _, stderr = worker.communicate(timeout=25)
            assert worker.returncode == 0, stderr
        error = pages(env, "input:acquisitions", run)[0]["error"]
        assert error == "External acquisition returned invalid-data", error
        assert snapshot(vault) == before
        print("Frame-valid writes exhaust the staging quota; the poisoned writer admits no artifact: passed", flush=True)

    partial = {"tag": "partial", "value": [{"disposition": "unknown", "diagnostic": {
        "message": "Known gap\0", "evidence": [{"schema": "fixture", "json": '{"captured":false}'}],
    }}]}
    for case, data, outcome in (
        ("large", b"\x00\xff\x80A" + bytes([255]) * 200000, "complete"),
        ("complete-empty", None, "complete"),
        ("partial", b"\x00\xff\x80A", partial),
        ("partial-empty", None, partial),
    ):
        run = discover("acquisition-peer", peer, f"acq-{case}")
        reply(env, "input:acquire", run)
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
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--exercise-quota", action="store_true", help="Use a release binary for the full 16 MiB write")
    args = parser.parse_args()
    local = PROJECT / ".local"
    local.mkdir(exist_ok=True)
    if args.binary:
        acceptance.BIN = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="external-acquisition-", dir=local) as folder:
        with database() as (url, sql):
            contract(Path(folder), args.sdk.resolve(), args.php_reference.resolve(),
                     args.fault_binary.resolve(), url, sql, args.exercise_quota)


if __name__ == "__main__":
    main()
