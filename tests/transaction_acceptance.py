"""Recover real PHP-sealed preservation journals, checking independent OCFL and PHP reads."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile

from acceptance import PROJECT, application, await_state, cli, extract_reference, reply, snapshot
from publication_acceptance import identities, object_path, physical


ID = "independent-3534a4c"
ITEM = "urn:stashd:item:95fa2be0-d0a5-50d4-a20e-34c5f377ac68"


def journal(root, transaction=ID):
    return root / "extensions/stashd-transactions" / hashlib.sha256(transaction.encode()).hexdigest()


def php_validate(core, adapter, root, transaction, operation="recover"):
    request = json.dumps({"root": str(root), "transaction_id": transaction, "operation": operation})
    result = subprocess.run(
        ["/usr/bin/php", "-d", "extension=iconv", "-r",
         'require "vendor/autoload.php"; $call = require $argv[1]; '
         'echo json_encode($call(json_decode($argv[2], true, flags: JSON_THROW_ON_ERROR), static function () {}));',
         str(adapter), request],
        cwd=core, text=True, capture_output=True, timeout=15,
        env={"PATH": os.environ["PATH"], "HOME": os.environ["HOME"], "ENVIRONMENT": "testing"},
    )
    assert result.returncode == 0, (result.stdout, result.stderr)
    return json.loads(result.stdout)


def verify_completion(root, php_core, adapter, transaction=ID, version="v1"):
    env = application(root)
    actual = reply(env, "vault:recover-transaction", transaction)
    assert actual == {"status": "complete", "transaction_id": transaction, "item": {"object_id": ITEM, "version": version}}
    plan = json.loads((journal(root, transaction) / "plan.json").read_bytes())
    completion = json.loads((journal(root, transaction) / "complete.json").read_bytes())
    assert hashlib.sha512(completion["json"].encode()).hexdigest() == completion["sha512"]
    assert json.loads(completion["json"]) == actual
    record = reply(env, "item:inspect", ITEM, version)
    assert record["transaction"] == {
        "id": transaction,
        "candidate": (journal(root, transaction) / "candidate.sha512").read_text(),
        "plan": plan["sha512"],
    }
    assert record["pins"] == json.loads(plan["json"])["pins"]
    physical(root, ITEM, version)
    before = snapshot(root)
    assert php_validate(php_core, adapter, root, transaction) == actual
    assert reply(env, "vault:recover-transaction", transaction) == actual
    assert snapshot(root) == before


def contract(workspace, evidence, php_core, adapter, fault_binary):
    interrupted = extract_reference(evidence, workspace, "commit-crash")
    existing_plan = journal(interrupted) / "plan.json"
    current = json.loads(json.loads(existing_plan.read_text())["json"])
    master = current["assets"]["master"]["object_id"]
    sidecar = current["assets"]["sidecar"]["object_id"]
    assert object_path(interrupted, master).is_dir()
    assert not object_path(interrupted, sidecar).exists()

    for point in ("transaction-asset-verified", "transaction-item-published", "transaction-complete"):
        copy = workspace / point
        shutil.copytree(interrupted, copy)
        first = snapshot(object_path(copy, master))
        env = {**application(copy), "STASHD_PUBLICATION_PAUSE": point}
        with subprocess.Popen(
            [str(fault_binary), "vault:recover-transaction", ID], cwd=PROJECT, env=env,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        ) as process:
            try:
                await_state(lambda: "\nState:\tT" in Path(f"/proc/{process.pid}/status").read_text())
                process.kill()
                assert process.wait(timeout=5) == -signal.SIGKILL
            finally:
                if process.poll() is None:
                    process.kill()
                process.communicate(timeout=5)
        assert object_path(copy, sidecar).is_dir()
        assert object_path(copy, ITEM).exists() == (point != "transaction-asset-verified")
        assert (journal(copy) / "complete.json").exists() == (point == "transaction-complete")
        verify_completion(copy, php_core, adapter)
        assert snapshot(object_path(copy, master)) == first
        assert physical(copy, master, "v1")["versions"].keys() == {"v1"}
        assert physical(copy, sidecar, "v1")["versions"].keys() == {"v1"}

    release_root = workspace / "transaction-complete"
    extra = journal(release_root) / "unrelated"
    extra.write_bytes(b"must survive release")
    with subprocess.Popen(
        [str(fault_binary), "vault:release-custody", ID], cwd=PROJECT,
        env={**application(release_root), "STASHD_PUBLICATION_PAUSE": "transaction-custody-unlinked"},
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    ) as process:
        try:
            await_state(lambda: "\nState:\tT" in Path(f"/proc/{process.pid}/status").read_text())
            assert (journal(release_root) / "custody-release.json").is_file()
            assert not (journal(release_root) / "custody-0").exists()
            assert (journal(release_root) / "custody-1").is_file()
            process.kill()
            assert process.wait(timeout=5) == -signal.SIGKILL
        finally:
            if process.poll() is None:
                process.kill()
            process.communicate(timeout=5)
    release_env = application(release_root)
    receipt = reply(release_env, "vault:release-custody", ID)
    assert receipt["status"] == "released" and not (journal(release_root) / "custody-1").exists()
    kept = snapshot(release_root)
    assert php_validate(php_core, adapter, release_root, ID, "custody.release") == receipt
    assert reply(release_env, "vault:release-custody", ID) == receipt
    assert snapshot(release_root) == kept and extra.read_bytes() == b"must survive release"

    damaged = workspace / "damaged"
    shutil.copytree(interrupted, damaged)
    (journal(damaged) / "custody-1").write_bytes(b"not the accepted bytes")
    before = snapshot(damaged)
    fail = cli(application(damaged), "vault:recover-transaction", ID, check=False)
    assert fail.returncode != 0 and "Custody bytes differ" in fail.stdout + fail.stderr
    assert snapshot(damaged) == before and not object_path(damaged, ITEM).exists()

    (journal(damaged) / "plan.json").unlink()
    before = snapshot(damaged)
    fail = cli(application(damaged), "vault:recover-transaction", ID, check=False)
    assert fail.returncode != 0 and "lost its immutable plan" in fail.stdout + fail.stderr
    assert snapshot(damaged) == before

    released = extract_reference(evidence, workspace, "released")
    assert not (journal(released) / "custody-0").exists()
    verify_completion(released, php_core, adapter)
    lost_ack = extract_reference(evidence, workspace, "lost-ack")
    verify_completion(lost_ack, php_core, adapter, "independent-lost-ack", "v2")
    print("Real PHP transaction journals recovered by Rust at three crash boundaries; PHP independently replays Rust recovery", flush=True)


def audited(vault):
    before = snapshot(vault)
    rows = [json.loads(line) for line in cli(application(vault), "vault:audit-transactions").stdout.splitlines()]
    assert snapshot(vault) == before
    assert len({row["directory"] for row in rows}) == len(rows)
    return {row["directory"]: row for row in rows}


def fresh_transaction(workspace, php_core, adapter, fault_binary):
    root = workspace / "fresh-transaction"
    root.mkdir()
    env = application(root)
    reply(env, "vault:init")
    assert audited(root) == {}
    uri, tx = "urn:example:transaction:new", "rust-transaction-λ"
    item, asset = identities(uri, "master")
    source = workspace / "producer-original"
    source.write_bytes(b"immutable\x00custody")
    outputs = json.dumps({"master": str(source)})
    metadata = '{"distance":1.0, "zero":0, "nested":{"λ":2.0},"ref":"https://example.test/a","small":1e-7,"big":1e20}'
    prepare = ["vault:prepare-transaction", tx, uri, outputs, "--metadata", metadata]
    seal = reply(env, *prepare)
    assert seal["status"] == "sealed" and seal == reply(env, *prepare)
    assert not object_path(root, item).exists() and not object_path(root, asset).exists()
    source.write_bytes(b"changed")
    denied = cli(env, *prepare, check=False)
    assert denied.returncode != 0 and "different input" in denied.stdout + denied.stderr
    source.unlink()
    assert (journal(root, tx) / "custody-0").read_bytes() == b"immutable\x00custody"
    stale = "stale-competitor"
    assert reply(env, "vault:prepare-transaction", stale, uri, "{}", "--metadata", '{"stale":true}')["status"] == "sealed"
    assert set(row["state"] for row in audited(root).values()) == {"sealed"}

    with subprocess.Popen(
        [str(fault_binary), "vault:recover-transaction", tx], cwd=PROJECT,
        env={**env, "STASHD_PUBLICATION_PAUSE": "transaction-plan-saved"},
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    ) as process:
        try:
            await_state(lambda: "\nState:\tT" in Path(f"/proc/{process.pid}/status").read_text())
            assert (journal(root, tx) / "plan.json").is_file()
            assert not object_path(root, asset).exists()
            process.kill()
            assert process.wait(timeout=5) == -signal.SIGKILL
        finally:
            if process.poll() is None:
                process.kill()
            process.communicate(timeout=5)

    assert audited(root)[journal(root, tx).name]["state"] == "planned"
    complete = reply(env, "vault:recover-transaction", tx)
    assert complete == {"status":"complete", "transaction_id":tx, "item":{"object_id":item,"version":"v1"}}
    assert php_validate(php_core, adapter, root, tx) == complete
    plan = json.loads((journal(root, tx) / "plan.json").read_bytes())
    assert '"distance":1.0' in plan["json"] and '"zero":0' in plan["json"]
    assert '"small":1.0e-7' in plan["json"] and '"big":1.0e+20' in plan["json"]
    assert reply(env, "item:inspect", item)["metadata"] == json.loads(metadata)
    assert (object_path(root, asset) / "v1/content/data.bin").read_bytes() == b"immutable\x00custody"
    evidence = audited(root)
    assert evidence[journal(root, tx).name]["state"] == "complete"
    assert evidence[journal(root, stale).name]["state"] == "unverified"
    assert "different Item predecessor" in evidence[journal(root, stale).name]["reason"]
    archived = snapshot(root)
    denied = cli(env, "vault:recover-transaction", stale, check=False)
    assert denied.returncode != 0 and "predecessor changed" in denied.stdout + denied.stderr
    assert snapshot(root) == archived
    custody = journal(root, tx) / "custody-0"
    custody.write_bytes(b"ambiguous custody retained")
    archived = snapshot(root)
    denied = cli(env, "vault:release-custody", tx, check=False)
    assert denied.returncode != 0 and "Custody bytes differ" in denied.stdout + denied.stderr
    assert snapshot(root) == archived
    unowned = journal(root, tx).parent / ("f" * 64)
    unowned.mkdir()
    (unowned / "candidate.json").write_text("{damaged")
    evidence = audited(root)
    assert len(evidence) == 3 and all(row["state"] == "unverified" for row in evidence.values())
    assert "Custody bytes differ" in evidence[journal(root, tx).name]["reason"]
    print("Rust custody sealing, restart from a durable new plan, exact numeric types and PHP replay: passed", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("php_evidence", type=Path)
    parser.add_argument("php_core", type=Path)
    parser.add_argument("php_adapter", type=Path)
    parser.add_argument("fault_binary", type=Path)
    args = parser.parse_args()
    local = PROJECT / ".local"
    local.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="transaction-", dir=local) as folder:
        contract(
            Path(folder), args.php_evidence, args.php_core.resolve(),
            args.php_adapter.resolve(), args.fault_binary.resolve(),
        )
        fresh_transaction(Path(folder), args.php_core.resolve(), args.php_adapter.resolve(), args.fault_binary.resolve())


if __name__ == "__main__":
    main()
