"""Measure the production Filesystem round trip against the unchanged Microtext oracle."""

import argparse
import hashlib
import json
from pathlib import Path
import resource
import shutil
import subprocess
import tempfile
import time

import acceptance
from acceptance import PROJECT, application, database, reply
from discovery_acceptance import pages
from publication_acceptance import physical


def measure(phases, name, call):
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    started = time.monotonic()
    result = call()
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    phases[name] = {
        "wall_seconds": round(time.monotonic() - started, 3),
        "cpu_seconds": round(after.ru_utime + after.ru_stime - before.ru_utime - before.ru_stime, 3),
    }
    return result


def command(env, *args, timeout=150):
    result = subprocess.run(
        [str(acceptance.BIN), *args], cwd=PROJECT, env=env, capture_output=True, text=True, timeout=timeout,
    )
    assert result.returncode == 0, (args, result.stdout[-2000:], result.stderr)
    return result.stdout


def oracle(tool, *args, check=True):
    process = subprocess.run(
        ["python3", "-B", str(tool), *map(str, args)], cwd=PROJECT,
        capture_output=True, text=True, timeout=120,
    )
    assert (process.returncode == 0) == check, (process.stdout, process.stderr)
    return process.stdout + process.stderr


def canonical(root, expectations):
    objects = list(root.glob("*/*/*/inventory.json"))
    assert len(objects) == 2 * len(expectations)
    assets = set()
    fingerprints = {}
    seen = set()
    for inventory in objects:
        raw = inventory.read_bytes()
        obj = json.loads(raw)
        assert obj["head"] == "v1" and len(obj["versions"]) == 1
        fingerprints[obj["id"]] = hashlib.sha512(raw).hexdigest()
        physical(root, obj["id"], "v1")
        if obj["id"].startswith("urn:stashd:asset:"):
            assets.add(obj["id"])
            continue
        record = json.loads((inventory.parent / "v1/content/item.json").read_bytes())
        assert record["object_id"] == obj["id"]
        path = record["metadata"]["stashd.filesystem.source"]["path"]
        assert path not in seen and len(record["pins"]) == 1
        seen.add(path)
        pin = record["pins"][0]
        assert pin["version"] == "v1"
        file = expectations[path]
        asset = physical(root, pin["object_id"], "v1")
        asset_path = next(p for paths in asset["manifest"].values() for p in paths if p.endswith("/data.bin"))
        hashed = hashlib.sha256(pin["object_id"].encode()).hexdigest()
        asset_root = root / hashed[:2] / hashed[2:4] / hashed / "v1/content/.stashd/asset.json"
        details = json.loads(asset_root.read_bytes())
        assert details["item_object_id"] == obj["id"]
        data = (asset_root.parents[3] / asset_path).read_bytes()
        assert len(data) == file["bytes"] and hashlib.sha256(data).hexdigest() == file["sha256"]
    assert seen == set(expectations) and len(assets) == len(expectations)
    return fingerprints


def contract(workspace, fixture, reference, count, url, sql):
    phases = {}
    source, manifest, vault, output = [workspace / name for name in ("source", "manifest.json", "vault", "output")]
    vault.mkdir()
    env = application(vault, url)
    reference_args = ["--reference", reference] if count == 10000 else []
    measure(phases, "generate", lambda: oracle(fixture, "generate", "--directory", source, "--manifest", manifest, "--count", count))
    measure(phases, "verify_source", lambda: oracle(fixture, "verify", "--directory", source, "--manifest", manifest, *reference_args))
    records = json.loads(manifest.read_text())["entries"]
    expected = {row["path"]: row for row in records}
    assert len(expected) == count
    command(env, "migrate", "--force")
    reply(env, "vault:init")
    input_id = reply(env, "input:create", "filesystem", str(source))["id"]
    broadcast = reply(env, "broadcast:create", "filesystem", str(output))["id"]
    stash = reply(env, "stash:create", "Microtext")["id"]
    command(env, "stash:input:attach", stash, input_id)

    def ingest():
        run = reply(env, "input:discover", input_id)["run_id"]
        command(env, "operations:work", "--once")
        assert reply(env, "input:discovery", run)["coverage"]["kind"] == "exhaustive"
        while True:
            reply(env, "input:acquire", run)
            status = reply(env, "input:admission", run)
            assert status["outstanding"] <= 100
            command(env, "operations:work", "--limit", "100")
            status = reply(env, "input:admission", run)
            assert status["failed"] == 0, status
            if status["status"] == "complete":
                assert status["settled"] == count
                return run

    original = measure(phases, "first_ingest", ingest)
    assert len(pages(env, "input:discoveries", original)) == count
    membership = pages(env, "stash:items", stash)
    assert len({row["uri"] for row in membership}) == count
    archived = measure(phases, "archive_verify", lambda: canonical(vault, expected))
    measure(phases, "unchanged_ingest", ingest)
    assert membership == pages(env, "stash:items", stash)
    assert measure(phases, "archive_verify_unchanged", lambda: canonical(vault, expected)) == archived
    shutil.rmtree(source)
    assert not source.exists()

    def broadcast_run():
        selected = reply(env, "stash:broadcast:select", stash, broadcast)
        assert selected["items"] == count
        reply(env, "broadcast:build", selected["id"])
        command(env, "operations:work", "--once", timeout=300)
        return selected["id"]

    def check_reports(selection):
        reports = pages(env, "broadcast:publication", selection)
        assert len(reports) == count and {r["path"] for r in reports} == set(expected)
        oracle(fixture, "verify", "--directory", output, "--manifest", manifest, *reference_args)
        return {path: (output / path).stat().st_ino for path in expected}

    first = measure(phases, "broadcast", broadcast_run)
    inodes = measure(phases, "verify_broadcast", lambda: check_reports(first))
    repeat = measure(phases, "repeat_broadcast", broadcast_run)
    assert measure(phases, "verify_repeat", lambda: check_reports(repeat)) == inodes
    (output / next(iter(expected))).write_bytes(b"independent negative control")
    error = oracle(fixture, "verify", "--directory", output, "--manifest", manifest, *reference_args, check=False)
    assert "content/size mismatch" in error
    sizes = [entry.stat() for entry in vault.rglob("*") if entry.is_file()]
    return {
        "count": count, "phases": phases, "database_bytes": int(sql("SELECT pg_database_size(current_database())")),
        "vault_file_bytes": sum(stat.st_size for stat in sizes),
        "vault_allocated_file_bytes": sum(stat.st_blocks * 512 for stat in sizes),
        "vault_files": len(sizes), "saved_attempts": int(sql("SELECT count(*) FROM attempts")),
        "child_peak_rss_kib": resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss,
        "verification": "complete",
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("count", type=int, choices=[100, 1000, 10000])
    parser.add_argument("fixture", type=Path)
    parser.add_argument("reference", type=Path)
    parser.add_argument("report", type=Path)
    parser.add_argument("--binary", type=Path, default=acceptance.BIN,
                        help="Use a saved executable so rebuilds cannot affect the measurement")
    args = parser.parse_args()
    acceptance.BIN = args.binary.resolve(strict=True)
    local = PROJECT / ".local"
    local.mkdir(exist_ok=True)
    assert not args.report.exists()
    with tempfile.TemporaryDirectory(prefix="measured-", dir=local) as folder:
        with database() as (url, sql):
            report = contract(Path(folder), args.fixture.resolve(), args.reference.resolve(), args.count, url, sql)
    args.report.write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report), flush=True)


if __name__ == "__main__":
    main()
