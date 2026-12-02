"""Restore stable Filesystem Item identities in a real replacement database."""

import argparse
import json
from pathlib import Path
import shutil
import signal
import tempfile
import uuid

import acceptance
from acceptance import PROJECT, application, cli, database, reply, snapshot
from broadcast_acceptance import drain, preserve
from custody_acceptance import Vault, envelope, proof_authority, reap, stopped
from discovery_acceptance import pages
from publication_acceptance import object_path, physical
from round_trip import Application
from transaction_acceptance import journal


def contract(workspace, authority):
    vault, source = authority.root, workspace / "source"
    source.mkdir()
    contents = {"one": b"already archived", "two": b"recoverable custody"}
    (source / "one").write_bytes(contents["one"])
    with database() as (url, sql):
        env = authority.env = application(vault, url)
        cli(env, "migrate", "--force")
        input_id = reply(env, "input:create", "filesystem", str(source))["id"]
        preserve(env, input_id)
        (source / "two").write_bytes(contents["two"])
        run = reply(env, "input:discover", input_id)["run_id"]
        drain(env)
        reply(env, "input:acquire", run)
        expected = {row["observation"]["relative_path"]: row["item_uri"]
                    for row in pages(env, "input:discoveries", run)}
        tx, assignment = sql(f"""
            SELECT c.transaction_id, c.assignment_id FROM acquisitions c
            JOIN discovery_items i USING(run_id,source_id)
            WHERE c.run_id='{run}' AND i.observation->>'relative_path'='two'
        """).split("|")
        sql(f"UPDATE assignments SET priority=1 WHERE id='{assignment}'")
        with authority.process("operations:work", pause="acquisition-custody-accepted") as worker:
            stopped(worker)
            records = sorted((authority.journal / "scopes" / tx).glob("[0-9]*.json"))
            accepted = envelope(records[-1])[0]["event"]["accepted"]
            retained = authority.journal / "prepared" / accepted["prepared"]["id"] / "payload"
            assert retained.read_bytes() == contents["two"]
            assert not journal(vault, tx).exists()
            reap(worker, signal.SIGKILL)

    (source / "two").unlink()
    unrelated = str(uuid.uuid4())
    other_input = str(uuid.uuid4())
    unattached = str(uuid.uuid4())
    metadata = {"stashd.filesystem.source": {"version": 1, "input_id": other_input,
                "path": "one", "root": str(source), "outcome": "complete"}}
    reply(env, "vault:prepare-transaction", unrelated, f"urn:uuid:{unattached}",
          json.dumps({"original": str(source / "one")}), "--metadata", json.dumps(metadata))
    unrelated_bytes = snapshot(journal(vault, unrelated))
    saved = retained.with_name("payload.test-backup")

    # The old database/container is gone. No operational identities are copied.
    with database() as (url, sql):
        env = application(vault, url)
        cli(env, "migrate", "--force")
        restore = ("input:restore-filesystem", input_id, str(source))
        retained.rename(saved)
        failed = cli(env, *restore, check=False)
        assert failed.returncode != 0
        assert sql("SELECT count(*) FROM inputs") == "0"
        assert not (journal(vault, tx) / "plan.json").exists()
        saved.rename(retained)

        sql("""
            CREATE FUNCTION refuse_restored_claim() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN RAISE EXCEPTION 'restore acceptance fault'; END $$;
            CREATE CONSTRAINT TRIGGER refuse_restored_claim AFTER INSERT ON catalogue_sources
            DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION refuse_restored_claim();
        """)
        fault = cli(env, *restore, check=False)
        assert fault.returncode != 0 and "restore acceptance fault" in fault.stderr + fault.stdout
        assert sql("SELECT count(*) FROM inputs") == sql("SELECT count(*) FROM catalogue_sources") == "0"
        assert (journal(vault, tx) / "complete.json").exists()
        assert not retained.exists()
        assert snapshot(journal(vault, unrelated)) == unrelated_bytes
        sql("DROP TRIGGER refuse_restored_claim ON catalogue_sources")
        before = snapshot(vault)
        assert reply(env, *restore)["id"] == input_id
        assert snapshot(vault) == before

        stash = reply(env, "stash:create", "Restored")["id"]
        cli(env, "stash:input:attach", stash, input_id)
        members = {row["uri"]: row["object_id"] for row in pages(env, "stash:items", stash)}
        assert set(members) == set(expected.values())
        for path, uri in expected.items():
            object_id = members[uri]
            physical(vault, object_id, "v1")
            record = reply(env, "item:inspect", object_id, "v1")
            assert record["metadata"]["stashd.filesystem.source"]["path"] == path
            [pin] = record["pins"]
            physical(vault, pin["object_id"], "v1")
            assert (object_path(vault, pin["object_id"]) / "v1/content/data.bin").read_bytes() == contents[path]
            (source / path).write_bytes(contents[path])
        run = preserve(env, input_id)
        assert {r["status"] for r in pages(env, "input:acquisitions", run)} == {"unchanged"}
        assert {key: value for key, value in snapshot(vault).items() if "stashd-custody" not in str(key)} == {
            key: value for key, value in before.items() if "stashd-custody" not in str(key)}

        # Two independently committed records claiming the same path cannot be merged.
        conflict_root = workspace / "conflict"
        conflict_root.mkdir()
        conflict_id = str(uuid.uuid4())
        metadata["stashd.filesystem.source"]["input_id"] = conflict_id
        metadata["stashd.filesystem.source"]["root"] = str(conflict_root)
        for _ in range(2):
            reply(env, "item:commit", f"urn:uuid:{uuid.uuid4()}", json.dumps(metadata))
        unchanged = snapshot(vault)
        conflict = cli(env, "input:restore-filesystem", conflict_id, str(conflict_root), check=False)
        assert conflict.returncode != 0 and "Conflicting canonical claims" in conflict.stderr + conflict.stdout
        assert sql("SELECT count(*) FROM inputs") == "1"
        assert snapshot(vault) == unchanged
        assert snapshot(journal(vault, unrelated)) == unrelated_bytes
    print("Replacement PostgreSQL reclaimed exact Filesystem Item identities, replayed only relevant custody, and rejected corruption and ambiguous claims", flush=True)


def pinned_php_restore(workspace, reference, extensions):
    vault, root = workspace / "php-vault", workspace / "disposable-source"
    vault.mkdir(mode=0o700)
    root.mkdir()
    data = b"\x00PHP archival migration\xff\n"
    (root / "sample.bin").write_bytes(data)
    # Tempest may write its local cache. Keep this copy separate from any other run.
    copy = workspace / "php"
    shutil.copytree(reference, copy, symlinks=True)
    with database() as (url, sql):
        php = Application(vault, url, copy, extensions)
        php.command("integration:init")
        php.reply("vault:init")
        identity = json.loads((vault / "identity.json").read_text())["identifier"]
        input_id = php.reply("input:create", "filesystem", str(root))["id"]
        run = php.reply("input:discover", input_id)["run_id"]
        php.command("operations:work", "--once")
        php.reply("input:acquire", run)
        php.command("operations:work", "--once")
        assert php.reply("input:admission", run)["settled"] == 1
        source, uri = sql(f"""
            SELECT source_id, item_uri FROM comparison.acquisition_sources WHERE input_id='{input_id}'
        """).split("|")
    # The old writer is stopped; enforce the new writer's confinement on
    # the historical shared extension directory before starting custody.
    extension_dir = vault / "extensions"
    extension_dir.chmod(extension_dir.stat().st_mode & 0o755)
    archived = snapshot(vault)
    with database() as (url, sql):
        env = application(vault, url)
        cli(env, "migrate", "--force")
        assert reply(env, "vault:identity")["identifier"] == identity
        assert reply(env, "input:restore-filesystem", input_id, str(root))["id"] == input_id
        saved = sql(f"SELECT source_id, item_uri FROM catalogue_sources WHERE input_id='{input_id}'")
        assert saved == f"{source}|{uri}"
        with proof_authority(acceptance.BIN, env):
            run = preserve(env, input_id)
        row, = pages(env, "input:acquisitions", run)
        assert row["status"] == "unchanged" and row["source_id"] == source
        item = row["result"]["item"]["object_id"]
        physical(vault, item, "v1")
        pin = row["result"]["pin"]["object_id"]
        physical(vault, pin, "v1")
        assert (object_path(vault, pin) / "v1/content/data.bin").read_bytes() == data
        assert {key: value for key, value in snapshot(vault).items() if "stashd-custody" not in str(key)} == archived
    print("The pinned PHP writer's real Vault restored its original Input, source and Item into clean Rust SQL: passed", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fault_binary", type=Path)
    parser.add_argument("--php-reference", type=Path)
    parser.add_argument("--php-extension", action="append", type=Path, default=[])
    args = parser.parse_args()
    acceptance.BIN = args.fault_binary.resolve()
    local = PROJECT / ".local"
    local.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="filesystem-restore-", dir=local) as folder:
        authority = Vault(Path(folder) / "vault", acceptance.BIN)
        with authority.authority():
            contract(Path(folder), authority)
        if args.php_reference:
            pinned_php_restore(Path(folder), args.php_reference.resolve(),
                               [extension.resolve(strict=True) for extension in args.php_extension])


if __name__ == "__main__":
    main()
