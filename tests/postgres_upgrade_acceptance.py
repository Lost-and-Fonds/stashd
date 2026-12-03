"""Rehearse dump/restore from consolidated Core on disposable PostgreSQL 18.7 to 19.0."""

import argparse
import hashlib
from pathlib import Path
import subprocess
import tempfile

import acceptance
from acceptance import application, cli, database, postgres_image, reply, snapshot
from broadcast_acceptance import drain, preserve
from custody_acceptance import Vault, proof_authority
from discovery_acceptance import pages
from plugin_capacity_acceptance import package
from publication_acceptance import object_path, physical


def pg19(tool, url, *args, data=None):
    result = subprocess.run(
        ["podman", "run", "--rm", "--pull=never", "--network=host", "-i",
         postgres_image("19.0"), tool, *args, url],
        text=True, input=data, capture_output=True, timeout=60, check=False,
    )
    assert result.returncode == 0, result.stderr
    return result.stdout


def schema(url):
    dump = pg19("pg_dump", url, "--schema-only", "--no-owner", "--no-privileges")
    # pg_dump reports both server versions and generates a random psql restriction key.
    return [line for line in dump.splitlines()
            if not line.startswith(("--", "\\restrict ", "\\unrestrict "))]


def columns(sql):
    return dict(row.split("|", 1) for row in sql("""
        SELECT quote_ident(table_name), string_agg(quote_ident(column_name), ',' ORDER BY ordinal_position)
        FROM information_schema.columns
        JOIN information_schema.tables USING (table_schema, table_name)
        WHERE table_schema = 'public' AND table_type = 'BASE TABLE'
        GROUP BY table_name ORDER BY table_name
    """).splitlines())


def rows(sql, tables):
    # Preserve the lexical representation of stored json, and compare every old column.
    return {
        table: hashlib.sha256(sql(f"""
            SELECT coalesce(string_agg(doc, E'\\n' ORDER BY doc COLLATE "C"), '')
            FROM (SELECT row_to_json(t)::text AS doc FROM (SELECT {fields} FROM {table}) t) sorted
        """).encode()).hexdigest() for table, fields in tables.items()
    }


def sequences(sql):
    names = sql("SELECT quote_ident(sequencename) FROM pg_sequences WHERE schemaname = 'public'")
    return {name: sql(f"SELECT last_value, is_called FROM {name}") for name in names.splitlines()}


def rehearsal(workspace, baseline, target):
    source = workspace / "source"
    source.mkdir()
    payloads = {"readme.txt": b"preserved from 18\n", "λ.bin": b"\x00\xff\x80"}
    for name, content in payloads.items():
        (source / name).write_bytes(content)
    output = workspace / "broadcast"
    store = workspace / "plugins"
    store.mkdir(mode=0o700)

    acceptance.BIN = baseline
    with database(version="18.7") as (url, sql):
        vault = Vault(workspace / "vault", baseline, url)
        env = {**vault.env, "STASHD_PLUGIN_ROOT": str(store)}
        cli(env, "migrate", "--force")
        input_id = reply(env, "input:create", "filesystem", str(source))["id"]
        with vault.authority():
            run = preserve(env, input_id)
        stash = reply(env, "stash:create", "Reader's stash λ")["id"]
        cli(env, "stash:input:attach", stash, input_id)
        destination = reply(env, "broadcast:create", "filesystem", str(output))["id"]
        selection = reply(env, "stash:broadcast:select", stash, destination)["id"]
        broadcast = reply(env, "broadcast:build", selection)["assignment_id"]
        drain(env)
        assert reply(env, "broadcast:publication", selection)["status"] == "complete"
        assert {name: (output / name).read_bytes() for name in payloads} == payloads
        expected = {row["observation"]["relative_path"]: row["item_uri"]
                    for row in pages(env, "input:discoveries", run)}
        [first, second] = list(pages(env, "stash:items", stash))
        queued = reply(env, "vault:request-inspection", first["object_id"], "--interactive")["assignment_id"]
        paused = reply(env, "vault:request-inspection", second["object_id"])["assignment_id"]
        cli(env, "operations:pause", paused)
        pin = package(workspace, "upgrade-peer", env)
        external = reply(env, "input:create-external", "upgrade-peer", pin, "input", "distinct-work")["id"]
        external_work = reply(env, "input:discover", external)
        external_run = external_work["run_id"]
        # Admit the external Run alongside queued fixity; preserve both without draining them.
        sql("INSERT INTO provider_cooldowns VALUES ('https://migration.example', '2030-01-01 00:00:00+00')")
        assert reply(env, "vault:rebuild-projection")["items"] == len(payloads)
        tables = columns(sql)
        saved, sequence_state = rows(sql, tables), sequences(sql)
        expected_schema = schema(url)
        dump = pg19("pg_dump", url, "--no-owner", "--no-privileges")

    archive = snapshot(vault.root)
    for name in payloads:
        (source / name).unlink()

    acceptance.BIN = target
    with database(version="19.0") as (url, sql):
        pg19("psql", url, "-Xq", "--set=ON_ERROR_STOP=1", "--single-transaction", data=dump)
        assert schema(url) == expected_schema
        assert rows(sql, tables) == saved
        assert sequences(sql) == sequence_state
        env = {**application(vault.root, url), "STASHD_PLUGIN_ROOT": str(store)}
        cli(env, "migrate", "--force")
        assert rows(sql, {table: fields for table, fields in tables.items() if table != "migrations"}) == {
            table: digest for table, digest in saved.items() if table != "migrations"
        }
        assert sql("SELECT last_value, is_called FROM operation_claim_turn") == sequence_state["operation_claim_turn"]
        assert reply(env, "operations:status", paused)["state"] == "paused"
        assert reply(env, "input:discovery", external_run)["status"] == "running"
        resumed = {reply(env, "operations:work")["assignment_id"] for _ in range(2)}
        assert resumed == {queued, external_work["assignment_id"]}
        assert reply(env, "operations:status", queued)["state"] == "completed"
        assert reply(env, "input:discovery", external_run)["status"] == "finished"
        assert reply(env, "broadcast:build", selection)["assignment_id"] == broadcast

        projection = {table: fields for table, fields in tables.items() if table.startswith("archive_")}
        sql("TRUNCATE archive_items, archive_pins, archive_incidents")
        assert reply(env, "vault:rebuild-projection") == {
            "vault_id": vault.identity, "items": len(payloads), "incidents": 0,
        }
        assert rows(sql, projection) == {table: saved[table] for table in projection}

    with database(version="19.0") as (url, _):
        env = application(vault.root, url)
        cli(env, "migrate", "--force")
        with proof_authority(target, env):
            assert reply(env, "input:restore-filesystem", input_id, str(source))["id"] == input_id
        stash = reply(env, "stash:create", "Reconstructed")["id"]
        cli(env, "stash:input:attach", stash, input_id)
        assert {member["uri"] for member in pages(env, "stash:items", stash)} == set(expected.values())
        for member in pages(env, "stash:items", stash):
            physical(vault.root, member["object_id"], "v1")
            item = reply(env, "item:inspect", member["object_id"], "v1")
            [pin] = item["pins"]
            name = item["metadata"]["stashd.filesystem.source"]["path"]
            assert pin["version"] == "v1"
            physical(vault.root, pin["object_id"], "v1")
            assert (object_path(vault.root, pin["object_id"]) / "v1/content/data.bin").read_bytes() == payloads[name]
        rebuilt = snapshot(vault.root)
        # Restarting the authority must rotate its fencing incarnation.
        changed = {name for name in rebuilt.keys() | archive.keys()
                   if rebuilt.get(name) != archive.get(name)}
        assert rebuilt.keys() == archive.keys() and changed == {"extensions/stashd-custody/incarnation.json"}, changed
    print(f"18.7 → 19.0: schema, {len(tables)} tables and {len(sequence_state)} sequences matched; "
          "queued work resumed, archived bytes and Input identities reconstructed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path, help="e6a610b binary built with custody-fault-injection")
    parser.add_argument("binary", type=Path, help="current binary built with custody-fault-injection")
    args = parser.parse_args()
    local = acceptance.PROJECT / ".local"
    local.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="stashd-pg19-rehearsal-", dir=local) as folder:
        rehearsal(Path(folder), args.baseline.resolve(strict=True), args.binary.resolve(strict=True))
