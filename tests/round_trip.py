"""Measure the production Filesystem round trip against the unchanged Microtext oracle."""

import argparse
import base64
from contextlib import nullcontext
import hashlib
import json
from pathlib import Path
import resource
import secrets
import shutil
import subprocess
import sys
import tempfile
from threading import Event, Thread
import time
from urllib.parse import urlsplit

import acceptance
from acceptance import PROJECT, application, database
from custody_acceptance import proof_authority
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
    print(f"{name}: {phases[name]['wall_seconds']:.3f}s", file=sys.stderr, flush=True)
    return result


def tree_rss(pid):
    seen, pending = set(), [pid]
    rss = 0
    while pending:
        pid = pending.pop()
        if pid in seen:
            continue
        seen.add(pid)
        proc = Path("/proc") / str(pid)
        try:
            for line in (proc / "status").read_text().splitlines():
                if line.startswith("VmRSS:"):
                    rss += int(line.split()[1])
                    break
            for thread in (proc / "task").iterdir():
                try:
                    pending.extend(map(int, (thread / "children").read_text().split()))
                except (FileNotFoundError, ProcessLookupError):
                    pass
        except (FileNotFoundError, ProcessLookupError):
            pass
    return rss


class Application:
    def __init__(self, vault, url, php, php_extensions):
        self.env = application(vault, url)
        self.php = php
        self.cwd = php or PROJECT
        self.prefix = [str(acceptance.BIN)]
        self.suffix = []
        self.peak = 0
        self.cpu = 0
        self.calls = 0
        self.workers = 0
        if php:
            db = urlsplit(url)
            self.env.update(
                ENVIRONMENT="testing", SIGNING_KEY=base64.b64encode(secrets.token_bytes(32)).decode(),
                STASHD_OPERATIONS_DSN=f"pgsql:host={db.hostname};port={db.port};dbname={db.path[1:]}",
                STASHD_OPERATIONS_USERNAME=db.username, STASHD_OPERATIONS_PASSWORD=db.password,
                STASHD_OPERATIONS_SCHEMA="comparison", XDEBUG_MODE="off",
            )
            self.prefix = ["/usr/bin/php", "-d", "lerd.devtools_flag=/disabled-for-comparison"]
            for extension in php_extensions:
                self.prefix.extend(["-d", f"extension={extension}"])
            self.prefix.append("tempest")
            self.suffix = ["--no-interaction"]

    def command(self, *args, timeout=300):
        before = resource.getrusage(resource.RUSAGE_CHILDREN)
        self.calls += 1
        self.workers += args[0] == "operations:work"
        with subprocess.Popen(
            [*self.prefix, *args, *self.suffix], cwd=self.cwd, env=self.env, text=True,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        ) as process:
            done = Event()
            def sample():
                while not done.is_set():
                    self.peak = max(self.peak, tree_rss(process.pid))
                    done.wait(0.05)

            sampler = Thread(target=sample)
            sampler.start()
            try:
                stdout, stderr = process.communicate(timeout=timeout)
                assert process.returncode == 0, (args, stdout[-2000:], stderr)
            finally:
                done.set()
                sampler.join()
                if process.poll() is None:
                    process.kill()
                    process.communicate()
        after = resource.getrusage(resource.RUSAGE_CHILDREN)
        self.cpu += after.ru_utime + after.ru_stime - before.ru_utime - before.ru_stime
        return stdout

    def reply(self, *args):
        return json.loads(self.command(*args))

    def report_paths(self, selection):
        if not self.php:
            return [row["path"] for row in app_pages(self, "broadcast:publication", selection)]
        after = -1
        paths = []
        while True:
            cursor = [str(after)] if after >= 0 else []
            page = self.reply("broadcast:publication", selection, *cursor)
            assert page["run"]["status"] == "complete"
            assert len(page["results"]) <= 100
            if not page["results"]:
                return paths
            for row in page["results"]:
                assert row["kind"] == "file" and row["position"] > after
                after = row["position"]
                paths.append(json.loads(row["record"])["relativePath"])


def app_pages(app, command, key):
    after = ""
    while True:
        page = app.reply(command, key, after)
        assert len(page["items"]) <= 100
        yield from page["items"]
        if not page["next"]:
            return
        assert page["next"] > after
        after = page["next"]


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


def contract(workspace, fixture, reference, count, url, sql, php, php_extensions):
    phases = {}
    source, manifest, vault, output = [workspace / name for name in ("source", "manifest.json", "vault", "output")]
    vault.mkdir()
    app = Application(vault, url, php, php_extensions)
    reply, command = app.reply, app.command
    drain_limit = ["--limit=100"] if php else ["--limit", "100"]
    reference_args = ["--reference", reference] if count == 10000 else []
    measure(phases, "generate", lambda: oracle(fixture, "generate", "--directory", source, "--manifest", manifest, "--count", count))
    measure(phases, "verify_source", lambda: oracle(fixture, "verify", "--directory", source, "--manifest", manifest, *reference_args))
    records = json.loads(manifest.read_text())["entries"]
    expected = {row["path"]: row for row in records}
    assert len(expected) == count
    command("integration:init") if php else command("migrate", "--force")
    reply("vault:init")
    input_id = reply("input:create", "filesystem", str(source))["id"]
    broadcast = reply("broadcast:create", "filesystem", str(output))["id"]
    stash = reply("stash:create", "Microtext")["id"]
    command("stash:input:attach", stash, input_id)

    def ingest():
        run = reply("input:discover", input_id)["run_id"]
        command("operations:work", "--once", timeout=1800)
        assert reply("input:discovery", run)["coverage"]["kind"] == "exhaustive"
        while True:
            reply("input:acquire", run)
            status = reply("input:admission", run)
            assert status["outstanding"] <= 100
            command("operations:work", "--once", *drain_limit)
            status = reply("input:admission", run)
            assert status["failed"] == 0, status
            if status["status"] == "complete":
                assert status["settled"] == count
                return run

    authority = nullcontext() if php else proof_authority(acceptance.BIN, {
        **app.env, "STASHD_CUSTODY_MAX_SCOPES": str(max(512, count * 2)),
    })
    with authority:
        original = measure(phases, "first_ingest", ingest)
        assert len(list(app_pages(app, "input:discoveries", original))) == count
        membership = list(app_pages(app, "stash:items", stash))
        assert len({row["uri"] for row in membership}) == count
        archived = measure(phases, "archive_verify", lambda: canonical(vault, expected))
        measure(phases, "unchanged_ingest", ingest)
    assert membership == list(app_pages(app, "stash:items", stash))
    assert measure(phases, "archive_verify_unchanged", lambda: canonical(vault, expected)) == archived
    shutil.rmtree(source)
    assert not source.exists()

    def broadcast_run():
        selected = reply("stash:broadcast:select", stash, broadcast)
        assert selected.get("items", count) == count
        reply("broadcast:build", selected["id"])
        command("operations:work", "--once", timeout=1800)
        return selected["id"]

    def check_reports(selection):
        paths = app.report_paths(selection)
        assert len(paths) == count and set(paths) == set(expected)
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
    for name in ("first_ingest", "unchanged_ingest", "broadcast", "repeat_broadcast"):
        phase = phases[name]
        phase["items_per_second"] = round(count / phase["wall_seconds"], 3)
    return {
        "count": count, "phases": phases, "database_bytes": int(sql("SELECT pg_database_size(current_database())")),
        "vault_file_bytes": sum(stat.st_size for stat in sizes),
        "vault_allocated_file_bytes": sum(stat.st_blocks * 512 for stat in sizes),
        "vault_files": len(sizes),
        "saved_attempts": int(sql("SELECT count(*) FROM " + ("comparison.operation_attempts" if php else "attempts"))),
        "child_peak_rss_kib": resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss,
        "application_tree_sampled_peak_rss_kib": app.peak, "application_cpu_seconds": round(app.cpu, 3),
        "application_cli_calls": app.calls, "worker_cli_calls": app.workers,
        "verification": "complete",
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("count", type=int, choices=[100, 1000, 10000])
    parser.add_argument("fixture", type=Path)
    parser.add_argument("reference", type=Path)
    parser.add_argument("report", type=Path)
    parser.add_argument("--binary", type=Path, default=acceptance.BIN,
                        help="Saved Rust executable built with custody-fault-injection")
    parser.add_argument("--php-reference", type=Path, help="Isolated pinned PHP source with locked dependencies")
    parser.add_argument("--php-extension", action="append", type=Path, default=[])
    args = parser.parse_args()
    if not args.php_reference:
        acceptance.BIN = args.binary.resolve(strict=True)
    local = PROJECT / ".local"
    local.mkdir(exist_ok=True)
    assert not args.report.exists()
    with tempfile.TemporaryDirectory(prefix="measured-", dir=local) as folder:
        resources = {}
        with database(resources) as (url, sql):
            report = contract(Path(folder), args.fixture.resolve(), args.reference.resolve(), args.count, url, sql,
                              args.php_reference.resolve() if args.php_reference else None,
                              [extension.resolve(strict=True) for extension in args.php_extension])
        report["postgres"] = resources
        report["implementation"] = "php" if args.php_reference else "rust"
        if not args.php_reference:
            with acceptance.BIN.open("rb") as executable:
                report["executable_sha256"] = hashlib.file_digest(executable, "sha256").hexdigest()
    args.report.write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report), flush=True)


if __name__ == "__main__":
    main()
