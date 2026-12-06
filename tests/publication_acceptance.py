"""Cross-check single-Object Stashd writes and crash boundaries using two Core implementations."""

import argparse
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import resource
import shutil
import signal
import subprocess
import tempfile
import uuid

from acceptance import BIN, PROJECT, application, await_state, cli, extract_reference, reply, snapshot


def php(reference, vault, *args):
    result = subprocess.run(
        ["/usr/bin/php", "-d", "extension=iconv", "tempest", *args, "--no-interaction"],
        cwd=reference, capture_output=True, text=True, timeout=15,
        env={"PATH": os.environ["PATH"], "HOME": os.environ["HOME"], "ENVIRONMENT": "testing",
             "VAULT_ROOT": str(vault)},
    )
    assert result.returncode == 0, (args, result.stdout, result.stderr)
    return json.loads(result.stdout)


def object_path(vault, object_id):
    digest = hashlib.sha256(object_id.encode()).hexdigest()
    return vault / digest[:2] / digest[2:4] / digest


def identities(uri, key):
    item = "urn:stashd:item:" + str(uuid.uuid5(uuid.NAMESPACE_URL, f"stashd:item:exact-uri-v1:{uri}"))
    preimage = json.dumps([item, key], ensure_ascii=True, separators=(",", ":")).replace("/", "\\/")
    asset = "urn:stashd:asset:" + str(uuid.uuid5(uuid.NAMESPACE_URL, "stashd:asset:exact-item-uri-key-v1:" + preimage))
    return item, asset


def physical(vault, object_id, head):
    directory = object_path(vault, object_id)
    raw = (directory / "inventory.json").read_bytes()
    digest, filename = (directory / "inventory.json.sha512").read_text().split()
    assert digest == hashlib.sha512(raw).hexdigest() and filename == "inventory.json"
    latest = json.loads(raw)
    assert latest["id"] == object_id and latest["head"] == head
    for version in latest["versions"]:
        raw = (directory / version / "inventory.json").read_bytes()
        digest, filename = (directory / version / "inventory.json.sha512").read_text().split()
        assert digest == hashlib.sha512(raw).hexdigest() and filename == "inventory.json"
        immutable = json.loads(raw)
        assert immutable["versions"][version] == latest["versions"][version]
        assert immutable["id"] == object_id and immutable["head"] == version
    for digest, paths in latest["manifest"].items():
        for path in paths:
            with (directory / path).open("rb") as file:
                assert hashlib.file_digest(file, "sha512").hexdigest() == digest
    return latest


def interop(workspace, php_core, existing):
    vault = workspace / "rust-written"
    vault.mkdir()
    env = application(vault)
    reply(env, "vault:init")
    uri = "urn:example:publication:Abc%2Fdef"
    key = "fôlder/a𝄞"
    item, asset = identities(uri, key)
    source = workspace / "first"
    source.write_bytes(b"\x00independent snapshot\n")
    metadata = {"name": "bilingual", "decimal": 1.0, "map": {"0": "zero", "2": "two"}}
    args = ["asset:import", uri, key, "files/first.bin", str(source)]
    first = reply(env, *args)
    assert first["object_id"] == asset and first["item_object_id"] == item and first["version"] == "v1"
    assert php(php_core, vault, "asset:inspect", asset, "v1")["files"] == first["files"]
    pins = [{"object_id": asset, "version": "v1"}]
    assert reply(env, "item:commit", uri, json.dumps(metadata), json.dumps(pins)) == {"object_id": item, "version": "v1"}
    php_item = php(php_core, vault, "item:inspect", item, "v1")
    assert php_item["uri"] == uri and php_item["pins"] == pins and php_item["metadata"] == metadata, php_item
    assert physical(vault, item, "v1")["versions"].keys() == {"v1"}
    archived = object_path(vault, asset)
    immutable_v1 = snapshot(archived / "v1")

    source.write_bytes(b"second file")
    second = php(php_core, vault, "asset:import", uri, key, "files/second.bin", str(source))
    assert second["object_id"] == asset and second["version"] == "v2"
    assert reply(env, "asset:inspect", asset, "v2")["files"] == second["files"]
    exported = workspace / "bytes"
    assert reply(env, "asset:export", asset, "v1", "files/first.bin", str(exported))["size"] == 22
    assert exported.read_bytes() == b"\x00independent snapshot\n"
    assert cli(env, "asset:export", asset, "v2", "files/second.bin", str(exported), check=False).returncode != 0
    assert cli(env, "asset:export", asset, "v2", "files/first.bin", str(workspace / "missing"), check=False).returncode != 0
    assert snapshot(archived / "v1") == immutable_v1
    assert reply(env, "asset:inspect", asset, "v1")["files"] == first["files"]
    assert physical(vault, asset, "v2")["versions"].keys() == {"v1", "v2"}

    before = snapshot(vault)
    wrong_item = cli(env, "item:commit", "urn:example:wrong", "{}", json.dumps(pins), check=False)
    assert wrong_item.returncode != 0 and "different Item" in wrong_item.stderr + wrong_item.stdout
    assert cli(env, "item:commit", uri, "{}", json.dumps(pins * 2), check=False).returncode != 0
    assert cli(env, "asset:import", uri, key, ".stashd/control", str(source), check=False).returncode != 0
    symlink = workspace / "symlink"
    symlink.symlink_to(source)
    assert cli(env, "asset:import", uri, key, "regular", str(symlink), check=False).returncode != 0
    assert snapshot(vault) == before

    # The published PHP fixture already contains actual captured v1/v2 histories
    # and a transaction-annotated record. Append without rewriting those bytes.
    old = workspace / "php-copy"
    shutil.copytree(existing, old)
    env = application(old)
    item = "urn:stashd:item:95fa2be0-d0a5-50d4-a20e-34c5f377ac68"
    archived_item = reply(env, "item:inspect", item, "v2")
    pin = archived_item["pins"][-1]
    archived_asset = reply(env, "asset:inspect", pin["object_id"], pin["version"])
    assert archived_item["uri"] == archived_asset["item_uri"] and "transaction" in archived_item
    root = object_path(old, pin["object_id"])
    immutable = {v: snapshot(root / v) for v in ("v1", "v2")}
    added = reply(
        env, "asset:import", archived_asset["item_uri"], archived_asset["asset_key"], "data.bin", str(source),
    )
    assert added["version"] == "v3" and added["object_id"] == pin["object_id"]
    assert php(php_core, old, "asset:inspect", added["object_id"], "v3")["files"] == added["files"]
    for version, prior in immutable.items():
        assert snapshot(root / version) == prior
    assert reply(env, "item:inspect", item, "v2") == archived_item
    print("PHP↔Rust publication, identity preimages, history, verified pins and rejection checks: passed", flush=True)


@contextmanager
def stopped_at(fault_binary, env, command, point):
    with subprocess.Popen(
        [str(fault_binary), *command], cwd=PROJECT, env={**env, "STASHD_PUBLICATION_PAUSE": point},
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    ) as process:
        def stopped():
            if process.poll() is not None:
                raise AssertionError((point, process.communicate()))
            return "\nState:\tT" in Path(f"/proc/{process.pid}/status").read_text()

        try:
            await_state(stopped)
            assert process.poll() is None
            yield process
        finally:
            if process.poll() is None:
                process.kill()
            process.communicate(timeout=5)


def kill_at(fault_binary, env, command, point):
    with stopped_at(fault_binary, env, command, point) as process:
        process.kill()
        assert process.wait(timeout=5) == -signal.SIGKILL


def first_publication_contract(workspace, php_core, fault_binary):
    uri = "urn:example:publication:first"
    item, asset = identities(uri, "master")
    source = workspace / "first-publication-bytes"
    source.write_bytes(b"first exact bytes")
    for command, object_id in [
        (["asset:import", uri, "master", "payload", str(source)], asset),
        (["item:commit", uri, '{"label":"first"}'], item),
    ]:
        for point in ("staged-content", "version-renamed", "root-sidecar-renamed", "object-renamed"):
            with tempfile.TemporaryDirectory(dir=workspace) as folder:
                vault = Path(folder)
                env = application(vault)
                reply(env, "vault:init")
                kill_at(fault_binary, env, command, point)
                directory = object_path(vault, object_id)
                if point == "object-renamed":
                    before = snapshot(directory)
                    physical(vault, object_id, "v1")
                    assert snapshot(directory) == before
                else:
                    assert not directory.exists(), f"first Object exposed at {point}"
                    assert cli(env, "vault:inspect-object", object_id, check=False).returncode != 0
                    assert reply(env, *command)["version"] == "v1"
                    staged = vault / "extensions/stashd-transactions/first-publication"
                    assert not list(staged.iterdir())
                inventory = physical(vault, object_id, "v1")
                assert set(inventory["versions"]) == {"v1"}
                if object_id == asset:
                    assert (directory / "v1/content/payload").read_bytes() == source.read_bytes()
                    php(php_core, vault, "asset:inspect", object_id, "v1")
                else:
                    assert php(php_core, vault, "item:inspect", object_id, "v1")["metadata"] == {"label": "first"}
    print("First Asset and Item appear only with complete v1; killed private staging is retryable: passed", flush=True)


def first_publication_storage_failure(workspace, fault_binary):
    vault = workspace / "write-limit"
    vault.mkdir()
    env = application(vault)
    reply(env, "vault:init")
    uri = "urn:example:publication:write-limit"
    item, _ = identities(uri, "unused")
    directory = object_path(vault, item)
    command = ["item:commit", uri, '{"label":"write limit"}']
    with subprocess.Popen(
        [str(fault_binary), *command], cwd=PROJECT,
        env={**env, "STASHD_PUBLICATION_PAUSE": "staged-content"},
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    ) as process:
        try:
            status = Path(f"/proc/{process.pid}/status")
            await_state(lambda: "\nState:\tT" in status.read_text())
            # Earlier content writes succeeded. Force the kernel to truncate the
            # next inventory write and reject completion, inside the real writer.
            resource.prlimit(process.pid, resource.RLIMIT_FSIZE, (256, 256))
            resource.prlimit(process.pid, resource.RLIMIT_CORE, (0, 0))
            process.send_signal(signal.SIGCONT)
            assert process.wait(timeout=5) == -signal.SIGXFSZ
        finally:
            if process.poll() is None:
                process.kill()
            process.communicate(timeout=5)
    pending = vault / "extensions/stashd-transactions/first-publication/pending"
    partial = list(pending.glob("v1.tmp-*/inventory.json"))
    assert len(partial) == 1 and partial[0].stat().st_size == 256
    assert not directory.exists()
    assert reply(env, *command)["version"] == "v1"
    physical(vault, item, "v1")
    assert not pending.exists()
    print("Kernel short inventory write was physically observed, remained private, and permitted retry: passed", flush=True)


def crash_contract(workspace, fault_binary):
    template = workspace / "crash-template"
    template.mkdir()
    uri = "urn:example:publication:crash"
    item, asset = identities(uri, "master")
    source = workspace / "asset"
    source.write_bytes(b"before")
    env = application(template)
    reply(env, "vault:init")
    args = ["asset:import", uri, "master", "payload", str(source)]
    assert reply(env, *args)["version"] == "v1"
    assert reply(env, "item:commit", uri)["version"] == "v1"
    source.write_bytes(b"after")

    for command, object_id in [(args, asset), (["item:commit", uri, '{"label":"after"}'], item)]:
        for point in (
            "staged-content", "staged-inventory", "version-renamed", "root-inventory-staged",
            "root-inventory-renamed", "root-sidecar-staged", "root-sidecar-renamed",
        ):
            vault = workspace / "crash-case"
            shutil.copytree(template, vault)
            env = application(vault)
            directory = object_path(vault, object_id)
            prior = snapshot(directory / "v1")
            kill_at(fault_binary, env, command, point)
            evidence = snapshot(vault)
            result = reply(env, "vault:inspect-object", object_id)
            assert snapshot(directory / "v1") == prior
            if point == "root-sidecar-renamed":
                assert result["head"] == "v2" and result["issues"] == []
                physical(vault, object_id, "v2")
            else:
                assert result["head"] == "v1" and result["issues"]
                rejected = cli(env, *command, check=False)
                assert rejected.returncode != 0 and "requires reconciliation" in rejected.stderr + rejected.stdout
            assert snapshot(vault) == evidence
            shutil.rmtree(vault)
    print("14 real SIGKILL cases at Asset and Item publication boundaries: passed", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("php_evidence", type=Path)
    parser.add_argument("php_core", type=Path, help="Isolated Core dev baseline with Composer dependencies")
    parser.add_argument("fault_binary", type=Path, help="Binary built with publication-fault-injection")
    args = parser.parse_args()
    assert args.fault_binary.resolve() != BIN
    local = PROJECT / ".local"
    local.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="publication-", dir=local) as folder:
        workspace = Path(folder)
        existing = extract_reference(args.php_evidence, workspace)
        interop(workspace, args.php_core.resolve(), existing)
        first_publication_contract(workspace, args.php_core.resolve(), args.fault_binary.resolve())
        first_publication_storage_failure(workspace, args.fault_binary.resolve())
        crash_contract(workspace, args.fault_binary.resolve())


if __name__ == "__main__":
    main()
