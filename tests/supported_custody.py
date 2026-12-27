"""Exercise the normal-build authority serving synchronized-local custody without a manifest."""

import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import select
import signal
import subprocess
import tempfile
from uuid import uuid4

from acceptance import PROJECT
from custody_acceptance import KEY, PAYLOAD, Vault, reap

DURABILITY = "synchronized-local"


class SupportedVault(Vault):
    durability = DURABILITY


@contextmanager
def served(vault):
    """Start the normal-build authority with no arguments and await its ready frame."""
    with subprocess.Popen(
        [str(vault.binary), "custody:serve"], cwd=PROJECT, env=vault.env, text=True,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    ) as process:
        try:
            assert select.select([process.stdout], [], [], 10)[0], process.args
            line = process.stdout.readline()
            assert line, process.stderr.read()
            ready = json.loads(line)
            assert ready["ready"] is True and ready["durability"] == DURABILITY, ready
            yield process
        finally:
            if process.poll() is None:
                process.kill()
            process.communicate(timeout=10)


def supported_custody(vault):
    refused = vault.cli("custody:serve", "--proof", check=False)
    assert refused.returncode != 0, refused
    assert not vault.journal.exists()

    invalid = vault.root.parent / "invalid.json"
    invalid.write_text("{}")
    refused = vault.cli("custody:serve", "--qualification", str(invalid), check=False)
    assert refused.returncode and not vault.journal.exists()
    scope = str(uuid4())
    with served(vault) as first:
        status = vault.submit("status")
        assert status["backend_probe"] == "passed" and status["operator_claim"] is None
        assert not status["uncertain"] and status["quarantined_scopes"] == 0
        grant = vault.submit("activate", **vault.activation(scope, maximum=len(PAYLOAD)))
        prepared = vault.prepare(scope, grant)
        receipt = vault.submit("accept", **vault.checkpoint(scope, grant, prepared))
        reap(first, signal.SIGTERM)
    with served(vault) as restarted:
        recovered = vault.submit("status")
        assert recovered["incarnation"] != status["incarnation"] and recovered["operator_claim"] is None
        assert recovered["recovery"]["records"] == 2 and recovered["recovery"]["payload_bytes"] == len(PAYLOAD)
        assert vault.submit("receipt", scope=scope, key=KEY) == receipt
        vault.submit("revoke", scope=scope, grant=grant, error="Stale", kind="stale-authority")
        vault.submit("renew", scope=scope, grant=grant, lease_ms=60_000, error="Stale", kind="stale-authority")
        vault.verify(scope, ["activate", "accept"])
        reap(restarted, signal.SIGTERM)
    print("Normal custody: invalid claim and proof refused, exact receipt recovered, stale grants fenced")


def unsupported_mount(binary):
    with tempfile.TemporaryDirectory(prefix="supported-custody-unsupported-", dir="/dev/shm") as volatile:
        vault = SupportedVault(Path(volatile) / "vault", binary)
        error = vault.cli("custody:serve", check=False)
        assert error.returncode != 0 and "Unsupported custody mount" in error.stderr, error
        assert not vault.journal.exists()
    print("Volatile /dev/shm Vault without a manifest: refused as an unsupported custody mount")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="Normal build without fault or proof support")
    parser.add_argument("scratch", type=Path, help="Private, service-owned disposable scratch directory")
    args = parser.parse_args()
    if not __debug__ or os.geteuid() == 0:
        parser.error("run as an unprivileged account with assertions enabled")
    scratch = args.scratch.resolve(strict=True)
    if scratch.stat().st_uid != os.geteuid() or scratch.stat().st_mode & 0o077:
        parser.error("use a private, service-owned scratch directory")
    binary = args.binary.resolve(strict=True)
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="supported-custody-", dir=scratch) as folder:
        vault = SupportedVault(Path(folder) / "vault", binary)
        reporter = json.loads(vault.cli("custody:capabilities").stdout)
        assert reporter["storage_support"] == "experimental" and reporter["operator_claim"] is None
        assert reporter["durability"] == "unqualified", reporter
        assert reporter["backend_probe"] == "not-run", reporter
        assert reporter["proof_mode_available"] is False, reporter
        assert not vault.journal.exists()
        supported_custody(vault)
    unsupported_mount(binary)
    print("Normal-build custody capabilities, supported-storage serving and unsupported storage refusal: passed")


if __name__ == "__main__":
    main()
