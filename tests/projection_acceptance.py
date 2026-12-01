"""Prove disposable PostgreSQL projections can be reconstructed from Vault bytes."""

import argparse
import hashlib
import json
from pathlib import Path
import shutil
import tempfile

from acceptance import PROJECT, application, cli, database, extract_reference, reply, snapshot
from publication_acceptance import object_path


def project(root, url, sql):
    env = application(root, url)
    cli(env, "migrate", "--force")
    return reply(env, "vault:rebuild-projection")


def contract(workspace, php_vault):
    root = workspace / "projection"
    shutil.copytree(php_vault, root)
    source = workspace / "extra.bin"
    source.write_bytes(b"healthy and independent")
    uri = "urn:example:projection:unrelated"
    archive = application(root)
    asset = reply(archive, "asset:import", uri, "source", "asset.bin", str(source))
    pins = [{"object_id": asset["object_id"], "version": asset["version"]}]
    healthy = reply(archive, "item:commit", uri, '{"decimal":1.0,"unicode":"λ"}', json.dumps(pins))["object_id"]
    expected = "urn:stashd:item:95fa2be0-d0a5-50d4-a20e-34c5f377ac68"
    before = snapshot(root)

    # The only producer of these SQL rows is the verified on-disk history.
    with database() as (url, sql):
        report = project(root, url, sql)
        assert report["items"] == 3 and report["incidents"] == 0
        assert sql("select count(*) from archive_pins") == "5"
        assert sql(f"select metadata::text from archive_items where object_id='{healthy}'") == '{"decimal":1.0,"unicode":"λ"}'
        assert snapshot(root) == before

    with database() as (url, sql):
        report = project(root, url, sql)
        assert report["items"] == 3 and report["incidents"] == 0
        baseline = sql("select md5(string_agg(md5(a::text), ',' order by object_id,version)) from archive_items a")
        # Force a native SQL failure after the deletes, then prove old state survived.
        sql("""
            CREATE FUNCTION reject_projection() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN RAISE EXCEPTION 'projection write rejected'; END $$;
            CREATE TRIGGER reject_projection BEFORE INSERT ON archive_items
            FOR EACH ROW EXECUTE FUNCTION reject_projection();
        """)
        env = application(root, url)
        denied = cli(env, "vault:rebuild-projection", check=False)
        assert denied.returncode != 0 and "projection write rejected" in denied.stderr + denied.stdout
        assert sql("select md5(string_agg(md5(a::text), ',' order by object_id,version)) from archive_items a") == baseline
        assert sql("select count(*) from archive_pins") == "5"
        sql("DROP TRIGGER reject_projection ON archive_items")

        # A symlink in storage is an unsafe/incomplete scan. It cannot clear rows.
        unreadable = root / "untrusted"
        unreadable.symlink_to(workspace)
        denied = cli(env, "vault:rebuild-projection", check=False)
        assert denied.returncode != 0 and "Unexpected symlink during Vault scan" in denied.stderr + denied.stdout
        assert sql("select count(*) from archive_items") == "3"
        unreadable.unlink()

        history = reply(archive, "item:inspect", expected, "v2")
        dependency = history["pins"][-1]["object_id"]
        file = object_path(root, dependency) / "v2/content/data.bin"
        assert file.is_file()
        file.write_bytes(b"damaged latest payload; well-formed older versions still exist")
        unidentified = root / "fe/12" / hashlib.sha256(b"unidentifiable").hexdigest()
        unidentified.mkdir(parents=True)
        (unidentified / "0=ocfl_object_1.1").write_text("ocfl_object_1.1\n")
        (unidentified / "inventory.json").write_text("invalid-json")
        damaged = snapshot(root)
        report = reply(env, "vault:rebuild-projection")
        assert report["items"] == 1 and report["incidents"] == 2
        assert sql("select object_id from archive_items") == healthy
        assert sql("select item_id from archive_pins") == healthy
        assert sql(f"select dependency_id from archive_incidents where object_id='{expected}'") == dependency
        assert sql("select count(*) from archive_incidents where object_id is null") == "1"
        assert snapshot(root) == damaged
    print("Fresh PostgreSQL rebuild, incident isolation, scan failure and atomic SQL rollback: passed", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("php_evidence", type=Path)
    args = parser.parse_args()
    local = PROJECT / ".local"
    local.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="projection-", dir=local) as folder:
        workspace = Path(folder)
        contract(workspace, extract_reference(args.php_evidence, workspace))


if __name__ == "__main__":
    main()
