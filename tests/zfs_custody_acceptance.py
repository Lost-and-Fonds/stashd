"""Unprivileged disposable OpenZFS proof. Never create or reconfigure a pool here."""

import argparse
import json
import os
from pathlib import Path
import tempfile

from acceptance import run
from custody_acceptance import PAYLOAD, Vault, corrupt_evidence, decision_fault, ownership_and_order
from publication_acceptance import identities, kill_at, object_path, physical


def first_asset(vault, point):
    uri = "urn:example:publication:first"
    _, asset = identities(uri, "master")
    command = ["asset:import", uri, "master", "payload", str(vault.source)]
    kill_at(vault.binary, vault.env, command, point)
    directory = object_path(vault.root, asset)
    if point != "object-renamed":
        assert not directory.exists(), f"first Object exposed at {point}"
        assert json.loads(vault.cli(*command).stdout)["version"] == "v1"
    physical(vault.root, asset, "v1")
    assert (directory / "v1/content/payload").read_bytes() == PAYLOAD


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--disposable-directory", type=Path, required=True)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--fault-binary", type=Path, required=True)
    args = parser.parse_args()
    if not __debug__ or os.geteuid() == 0:
        parser.error("run as an unprivileged account with assertions enabled")
    scratch = args.disposable_directory.resolve(strict=True)
    if scratch.stat().st_uid != os.geteuid() or scratch.stat().st_mode & 0o077:
        parser.error("use a private, service-owned scratch directory")
    binary = args.fault_binary.resolve(strict=True)
    os.umask(0o077)
    with tempfile.TemporaryDirectory(dir=scratch) as folder:
        root = Path(folder)
        vault = Vault(root / "sample", binary)
        normal = args.binary.resolve(strict=True)
        report = json.loads(run(str(normal), "custody:capabilities", env=vault.env).stdout)
        assert report["storage_support"] == "experimental" and not report["proof_mode_available"]
        assert report["backend_probe"] == "not-run" and report["operator_claim"] is None
        candidate = json.loads(vault.cli("custody:capabilities").stdout)
        assert candidate["profile"]["filesystem"] == "zfs"
        assert candidate["durability"] == "unqualified" and candidate["proof_mode_available"]
        assert candidate["profile"] == report["profile"]
        ownership_and_order(vault)
        refused = run(str(normal), "custody:serve", env=vault.env, check=False)
        assert refused.returncode and "durability profile differs" in refused.stderr, refused
        for fault, accepted in [("journal-file-sync", False), ("journal-directory-sync", True)]:
            decision_fault(Vault(root / fault, binary), fault, accepted)
        for fault in ("missing-payload", "damaged-payload", "missing-decision", "missing-scope", "contradictory-receipt"):
            corrupt_evidence(Vault(root / fault, binary), fault)
        for point in ("staged-content", "version-renamed", "root-sidecar-renamed", "object-renamed"):
            first_asset(Vault(root / point, binary), point)
        print("OpenZFS process faults and atomic first Asset passed; no deployment qualification")


if __name__ == "__main__":
    main()
